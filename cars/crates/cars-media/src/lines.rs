// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/PcmLines.kt, io/github/numberonebot/chairplay/media/AudioDevices.kt, io/github/numberonebot/chairplay/media/DefaultAudioDevices.kt).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::{MediaError, PcmLine, PcmLineFactory};

const MIN_WAIT_MILLIS: u64 = 1;
const MAX_WAIT_MILLIS: u64 = 10;

pub(crate) fn check_format(sample_rate: u32, channels: u16) -> Result<(), MediaError> {
    if sample_rate == 0 {
        return Err(MediaError::InvalidArgument(format!("sample rate {sample_rate}")));
    }
    if channels != 1 && channels != 2 {
        return Err(MediaError::InvalidArgument(format!(
            "{channels} channels; lines are mono or stereo"
        )));
    }
    Ok(())
}

pub(crate) fn buffer_frames(sample_rate: u32, buffer_millis: u32) -> u64 {
    (u64::from(sample_rate) * u64::from(buffer_millis) / 1000).max(1)
}

fn wait_for_frames(frames: u64, sample_rate: u32) -> Duration {
    let millis = frames.saturating_mul(1000) / u64::from(sample_rate.max(1));
    Duration::from_millis(millis.clamp(MIN_WAIT_MILLIS, MAX_WAIT_MILLIS))
}

/// A line on the mixer: a ring of interleaved 16-bit samples at the line's own rate and channel count.
///
/// One writer at a time (writers are serialized by a lock) and one reader, the mixer's audio callback, which
/// never blocks: positions are atomics and the reader commits what it took with a compare-and-swap, so a
/// flush that races with it wins and the reader drops what it read.
pub struct RingLine {
    sample_rate: u32,
    channels: u16,
    capacity_frames: u64,
    samples: Box<[AtomicI16]>,
    written: AtomicU64,
    read: AtomicU64,
    played: AtomicU64,
    flushes: AtomicU64,
    closed: AtomicBool,
    writer: Mutex<()>,
    wake: Condvar,
    on_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl RingLine {
    pub(crate) fn new(sample_rate: u32, channels: u16, capacity_frames: u64) -> Self {
        let capacity_frames = capacity_frames.max(1);
        let len = capacity_frames as usize * usize::from(channels);
        Self {
            sample_rate,
            channels,
            capacity_frames,
            samples: (0..len).map(|_| AtomicI16::new(0)).collect(),
            written: AtomicU64::new(0),
            read: AtomicU64::new(0),
            played: AtomicU64::new(0),
            flushes: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            writer: Mutex::new(()),
            wake: Condvar::new(),
            on_close: Mutex::new(None),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn capacity_frames(&self) -> u64 {
        self.capacity_frames
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn set_on_close(&self, on_close: Box<dyn FnOnce() + Send>) {
        *self.on_close.lock() = Some(on_close);
    }

    pub(crate) fn flushes(&self) -> u64 {
        self.flushes.load(Ordering::Acquire)
    }

    fn slot(&self, sample_index: u64) -> Option<&AtomicI16> {
        let len = self.samples.len() as u64;
        if len == 0 {
            return None;
        }
        usize::try_from(sample_index % len)
            .ok()
            .and_then(|i| self.samples.get(i))
    }

    /// Takes up to `max_frames` queued frames into `dst` as samples scaled to -1.0..1.0, without blocking.
    pub(crate) fn read_into(&self, dst: &mut [f32], max_frames: usize) -> usize {
        let channels = usize::from(self.channels);
        let read = self.read.load(Ordering::Acquire);
        let written = self.written.load(Ordering::Acquire);
        let available = usize::try_from(written.saturating_sub(read)).unwrap_or(usize::MAX);
        let frames = available.min(max_frames).min(dst.len() / channels);
        if frames == 0 {
            return 0;
        }
        let first = read * channels as u64;
        for (offset, out) in dst.iter_mut().take(frames * channels).enumerate() {
            let sample = self
                .slot(first + offset as u64)
                .map_or(0, |s| s.load(Ordering::Relaxed));
            *out = f32::from(sample) / 32768.0;
        }
        let taken = frames as u64;
        if self
            .read
            .compare_exchange(read, read + taken, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return 0;
        }
        self.played.fetch_add(taken, Ordering::AcqRel);
        frames
    }
}

impl PcmLine for RingLine {
    fn write(&self, pcm: &[i16]) {
        let channels = usize::from(self.channels);
        let total = (pcm.len() / channels) as u64;
        let mut done = 0u64;
        let mut guard = self.writer.lock();
        while done < total {
            if self.is_closed() {
                return;
            }
            let written = self.written.load(Ordering::Relaxed);
            let read = self.read.load(Ordering::Acquire);
            let free = self.capacity_frames.saturating_sub(written.saturating_sub(read));
            if free == 0 {
                let missing = (total - done).min(self.capacity_frames);
                self.wake
                    .wait_for(&mut guard, wait_for_frames(missing, self.sample_rate));
                continue;
            }
            let frames = free.min(total - done);
            let source = pcm
                .iter()
                .skip(done as usize * channels)
                .take(frames as usize * channels);
            let first = written * channels as u64;
            for (offset, sample) in source.enumerate() {
                if let Some(slot) = self.slot(first + offset as u64) {
                    slot.store(*sample, Ordering::Relaxed);
                }
            }
            self.written.store(written + frames, Ordering::Release);
            done += frames;
        }
    }

    fn pending_frames(&self) -> u64 {
        let read = self.read.load(Ordering::Acquire);
        self.written.load(Ordering::Acquire).saturating_sub(read)
    }

    fn played_frames(&self) -> u64 {
        self.played.load(Ordering::Acquire)
    }

    fn flush(&self) {
        let _guard = self.writer.lock();
        self.read.store(self.written.load(Ordering::Acquire), Ordering::Release);
        self.flushes.fetch_add(1, Ordering::AcqRel);
        self.wake.notify_all();
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.wake.notify_all();
        let on_close = self.on_close.lock().take();
        if let Some(on_close) = on_close {
            on_close();
        }
    }
}

/// Lines that play nowhere: each one drains at its own rate in real time, so writers are paced as by a device.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullLineFactory;

impl PcmLineFactory for NullLineFactory {
    fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        check_format(sample_rate, channels)?;
        Ok(Arc::new(NullLine::new(
            sample_rate,
            channels,
            buffer_frames(sample_rate, buffer_millis),
        )))
    }
}

pub struct NullLine {
    sample_rate: u32,
    channels: u16,
    capacity_frames: u64,
    state: Mutex<NullState>,
    wake: Condvar,
}

struct NullState {
    queued: u64,
    played: u64,
    since: Instant,
    closed: bool,
}

impl NullState {
    fn advance(&mut self, sample_rate: u32, now: Instant) {
        if self.queued == 0 {
            self.since = now;
            return;
        }
        let elapsed = now.saturating_duration_since(self.since).as_nanos();
        let due = u64::try_from(elapsed * u128::from(sample_rate) / 1_000_000_000).unwrap_or(u64::MAX);
        let frames = due.min(self.queued);
        self.queued -= frames;
        self.played += frames;
        if self.queued == 0 {
            self.since = now;
        } else {
            let nanos = u128::from(frames) * 1_000_000_000 / u128::from(sample_rate);
            self.since += Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        }
    }
}

impl NullLine {
    pub fn new(sample_rate: u32, channels: u16, capacity_frames: u64) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            channels: channels.max(1),
            capacity_frames: capacity_frames.max(1),
            state: Mutex::new(NullState {
                queued: 0,
                played: 0,
                since: Instant::now(),
                closed: false,
            }),
            wake: Condvar::new(),
        }
    }

    fn locked(&self) -> parking_lot::MutexGuard<'_, NullState> {
        let mut state = self.state.lock();
        state.advance(self.sample_rate, Instant::now());
        state
    }
}

impl PcmLine for NullLine {
    fn write(&self, pcm: &[i16]) {
        let mut remaining = (pcm.len() / usize::from(self.channels)) as u64;
        let mut state = self.locked();
        while remaining > 0 && !state.closed {
            let free = self.capacity_frames.saturating_sub(state.queued);
            if free == 0 {
                let missing = remaining.min(self.capacity_frames);
                self.wake
                    .wait_for(&mut state, wait_for_frames(missing, self.sample_rate));
                state.advance(self.sample_rate, Instant::now());
                continue;
            }
            let frames = free.min(remaining);
            state.queued += frames;
            remaining -= frames;
        }
    }

    fn pending_frames(&self) -> u64 {
        self.locked().queued
    }

    fn played_frames(&self) -> u64 {
        self.locked().played
    }

    fn flush(&self) {
        let mut state = self.locked();
        state.queued = 0;
        self.wake.notify_all();
    }

    fn close(&self) {
        let mut state = self.locked();
        state.closed = true;
        self.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn drain(line: &RingLine, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames * usize::from(line.channels())];
        let got = line.read_into(&mut out, frames);
        out.truncate(got * usize::from(line.channels()));
        out
    }

    #[test]
    fn ring_keeps_order_across_the_wrap() {
        let line = RingLine::new(48_000, 2, 4);
        line.write(&[1, 2, 3, 4, 5, 6]);
        assert_eq!(drain(&line, 2).len(), 4);
        line.write(&[7, 8, 9, 10, 11, 12]);
        assert_eq!(line.pending_frames(), 4);
        let out = drain(&line, 8);
        let samples: Vec<i16> = out.iter().map(|s| (s * 32768.0) as i16).collect();
        assert_eq!(samples, vec![5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(line.played_frames(), 6);
        assert_eq!(line.pending_frames(), 0);
    }

    #[test]
    fn a_partial_frame_is_not_written() {
        let line = RingLine::new(16_000, 2, 10);
        line.write(&[1, 2, 3]);
        assert_eq!(line.pending_frames(), 1);
    }

    #[test]
    fn flush_drops_what_is_queued_and_keeps_played() {
        let line = RingLine::new(16_000, 1, 100);
        line.write(&[1; 60]);
        drain(&line, 10);
        line.flush();
        assert_eq!(line.pending_frames(), 0);
        assert_eq!(line.played_frames(), 10);
        assert_eq!(line.flushes(), 1);
        assert!(drain(&line, 10).is_empty());
    }

    #[test]
    fn close_releases_a_blocked_writer_and_runs_the_hook_once() {
        let line = Arc::new(RingLine::new(16_000, 1, 10));
        let hooks = Arc::new(AtomicU64::new(0));
        let counter = hooks.clone();
        line.set_on_close(Box::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let writer = {
            let line = line.clone();
            thread::spawn(move || line.write(&[0; 100]))
        };
        thread::sleep(Duration::from_millis(30));
        assert!(!writer.is_finished());
        line.close();
        line.close();
        writer.join().unwrap();
        assert_eq!(hooks.load(Ordering::SeqCst), 1);
        assert!(line.is_closed());
    }

    #[test]
    fn null_line_drains_in_real_time() {
        let line = NullLineFactory.open(1000, 1, 50).unwrap();
        let start = Instant::now();
        line.write(&[0; 100]);
        let blocked = start.elapsed();
        assert!(blocked >= Duration::from_millis(40), "write returned after {blocked:?}");
        assert!(line.pending_frames() <= 50);
        assert_eq!(line.pending_frames() + line.played_frames(), 100);
        let deadline = Instant::now() + Duration::from_secs(2);
        while line.pending_frames() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(line.played_frames(), 100);
        assert!(start.elapsed() >= Duration::from_millis(90));
    }

    #[test]
    fn null_line_flush_and_close() {
        let line = NullLineFactory.open(1000, 2, 1000).unwrap();
        line.write(&[0; 400]);
        assert!(line.pending_frames() > 150);
        line.flush();
        assert_eq!(line.pending_frames(), 0);
        line.close();
        let start = Instant::now();
        line.write(&[0; 10_000]);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn formats_other_than_mono_and_stereo_are_refused() {
        assert!(matches!(
            NullLineFactory.open(48_000, 6, 100),
            Err(MediaError::InvalidArgument(_))
        ));
        assert!(matches!(
            NullLineFactory.open(0, 2, 100),
            Err(MediaError::InvalidArgument(_))
        ));
    }
}
