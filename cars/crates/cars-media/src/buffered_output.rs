// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/BufferedMusicOutput.kt).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cars_airplay::AudioFormat;
use cars_airplay::buffered_audio::BufferedAudioStream;
use cars_core::Diag;
use parking_lot::Mutex;

use crate::ducking::{MediaDucking, ramp_samples};
use crate::output::{
    AudioOutput, Clock, GainSource, JOIN_MILLIS, LINE_HEADROOM_MS, PacketQueue, error_name, join_within,
};
use crate::pcm_decoders::{audio_payload, pcm_decoder};
use crate::volume::{NO_FADE, fade_gain};
use crate::{MediaError, PcmLine, PcmLineFactory};

/// More than upstream's one-second lead at every supported AAC rate. Never block its control lock.
const QUEUE_PACKETS: usize = 128;

struct Shared {
    format: AudioFormat,
    line_factory: Arc<dyn PcmLineFactory>,
    clock: Clock,
    volume: GainSource,
    ducking: Arc<MediaDucking>,
    log: Diag,
    changed: Arc<dyn Fn() + Send + Sync>,
    active: AtomicBool,
    dropped: AtomicI32,
    queue: PacketQueue<Vec<u8>>,
    begins_at: i64,
    line: Mutex<Option<Arc<dyn PcmLine>>>,
    fade_start_ns: AtomicI64,
    fade_ns: AtomicI64,
}

/// Upstream owns the encrypted preload, pause/seek position, and one-second delivery lead. This worker decodes that
/// lead without realtime latency shedding or startup muting. The first sample waits for upstream's audible anchor; the
/// output device then paces PCM. No APAC or platform-specific codec is used.
pub struct BufferedMusicOutput {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl BufferedMusicOutput {
    pub fn new(
        format: AudioFormat,
        line_factory: Arc<dyn PcmLineFactory>,
        clock: Clock,
        volume: GainSource,
        ducking: Arc<MediaDucking>,
        log: Diag,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let begins_at = clock() + BufferedAudioStream::START_LATENCY_MILLIS * 1_000_000;
        Self {
            shared: Arc::new(Shared {
                format,
                line_factory,
                clock,
                volume,
                ducking,
                log,
                changed,
                active: AtomicBool::new(true),
                dropped: AtomicI32::new(0),
                queue: PacketQueue::new(QUEUE_PACKETS),
                begins_at,
                line: Mutex::new(None),
                fade_start_ns: AtomicI64::new(NO_FADE),
                fade_ns: AtomicI64::new(0),
            }),
            thread: Mutex::new(None),
        }
    }
}

impl AudioOutput for BufferedMusicOutput {
    fn active(&self) -> bool {
        self.shared.active.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> i32 {
        self.shared.dropped.load(Ordering::SeqCst)
    }

    fn start(&self) {
        let mut thread = self.thread.lock();
        if thread.is_some() {
            return;
        }
        let shared = self.shared.clone();
        match std::thread::Builder::new()
            .name("audio-media-buffered".to_owned())
            .spawn(move || shared.run())
        {
            Ok(handle) => *thread = Some(handle),
            Err(error) => {
                (self.shared.log)(&format!("audio media: buffered output stopped after Io: {error}"));
                self.shared.active.store(false, Ordering::SeqCst);
                (self.shared.changed)();
            }
        }
    }

    fn push(&self, rtp: Vec<u8>, _sample: i32) {
        if !self.active() {
            return;
        }
        if !self.shared.queue.offer(rtp) {
            (self.shared.log)("audio media: buffered output stalled; reconnect to resume");
            self.close();
        }
    }

    fn fade_out(&self, start_ns: i64, duration_ns: i64) {
        self.shared.fade_ns.store(duration_ns, Ordering::SeqCst);
        self.shared.fade_start_ns.store(start_ns, Ordering::SeqCst);
    }

    fn close(&self) {
        let shared = &self.shared;
        shared.active.store(false, Ordering::SeqCst);
        shared.close_line();
        shared.queue.wake();
        let handle = self.thread.lock().take();
        if let Some(handle) = handle {
            join_within(handle, JOIN_MILLIS);
        }
        shared.queue.clear();
        (shared.changed)();
    }
}

impl Drop for BufferedMusicOutput {
    fn drop(&mut self) {
        self.shared.active.store(false, Ordering::SeqCst);
        self.shared.close_line();
        self.shared.queue.wake();
    }
}

impl Shared {
    fn running(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn run(&self) {
        if let Err(error) = self.work()
            && self.running()
        {
            (self.log)(&format!(
                "audio media: buffered output stopped after {}: {error}",
                error_name(&error)
            ));
        }
        self.active.store(false, Ordering::SeqCst);
        self.close_line();
        self.queue.clear();
        (self.changed)();
    }

    fn work(&self) -> Result<(), MediaError> {
        let mut decoder = pcm_decoder(&self.format)?;
        let opened = self
            .line_factory
            .open(self.format.sample_rate, self.format.channels, LINE_HEADROOM_MS)?;
        {
            let mut line = self.line.lock();
            if !self.running() {
                opened.close();
                return Ok(());
            }
            *line = Some(opened.clone());
        }
        let samples_per_second = i64::from(self.format.sample_rate) * i64::from(self.format.channels);
        while self.running() {
            let Some(packet) = self.queue.poll(Duration::from_millis(100)) else {
                continue;
            };
            let mut pcm = decoder.decode(audio_payload(&packet, self.format.codec))?;
            if pcm.is_empty() {
                continue;
            }
            while self.running() && (self.clock)() < self.begins_at {
                std::thread::sleep(Duration::from_millis(5));
            }
            if !self.running() {
                break;
            }
            let now = (self.clock)();
            let end = now + pcm.len() as i64 * 1_000_000_000 / samples_per_second;
            let gain = (self.volume)();
            let fade_start_ns = self.fade_start_ns.load(Ordering::SeqCst);
            let fade_ns = self.fade_ns.load(Ordering::SeqCst);
            let from = gain * self.ducking.gain(now) * fade_gain(fade_start_ns, now, fade_ns);
            let to = gain * self.ducking.gain(end) * fade_gain(fade_start_ns, end, fade_ns);
            if from < 1.0 || to < 1.0 {
                ramp_samples(&mut pcm, self.format.channels, from, to);
            }
            if !self.running() {
                return Ok(());
            }
            opened.write(&pcm);
        }
        Ok(())
    }

    fn close_line(&self) {
        let opened = self.line.lock().take();
        if let Some(opened) = opened {
            opened.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar as StdCondvar;
    use std::sync::Mutex as StdMutex;
    use std::time::Instant;

    use cars_airplay::AudioCodecKind;

    use super::*;
    use crate::output::test_support::{LineHandOut, RecordingLine, await_true, constant_ten_ms, packet};

    struct Rig {
        clock: Arc<AtomicI64>,
        ducking: Arc<MediaDucking>,
        output: BufferedMusicOutput,
    }

    fn format() -> AudioFormat {
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 2, 103);
        format.audio_type = "media".to_owned();
        format
    }

    fn rig(line: Arc<dyn PcmLine>, volume: f32) -> Rig {
        let clock = Arc::new(AtomicI64::new(1));
        let reader = clock.clone();
        let ducking = Arc::new(MediaDucking::default());
        let output = BufferedMusicOutput::new(
            format(),
            LineHandOut::of(line),
            Arc::new(move || reader.load(Ordering::SeqCst)),
            Arc::new(move || volume),
            ducking.clone(),
            cars_core::no_diag(),
            Arc::new(|| {}),
        );
        Rig { clock, ducking, output }
    }

    fn push_ten_ms(rig: &Rig, index: i32) {
        rig.output.push(packet(index * 480, &constant_ten_ms(2)), index * 480);
    }

    #[test]
    fn preloaded_music_is_not_shed_as_realtime_latency() {
        let line = Arc::new(RecordingLine::default());
        let rig = rig(line.clone(), 1.0);
        rig.output.start();
        let pcm = [constant_ten_ms(2), constant_ten_ms(2)].concat();
        let pcm_samples = pcm.len() / 2;

        for index in 0..80 {
            rig.output.push(packet(index * 960, &pcm), index * 960);
        }
        rig.clock.fetch_add(400_000_000, Ordering::SeqCst);

        await_true("all prefetched music", || line.size() == pcm_samples * 80);
        assert_eq!(rig.output.dropped(), 0);
        rig.output.close();
    }

    #[test]
    fn pause_before_the_audible_anchor_discards_the_old_output() {
        let line = Arc::new(RecordingLine::default());
        let rig = rig(line.clone(), 1.0);
        rig.output.start();
        rig.output.push(packet(0, &constant_ten_ms(2)), 0);

        rig.output.close();

        assert_eq!(line.size(), 0);
        assert!(!rig.output.active());
    }

    #[test]
    fn buffered_output_obeys_volume_ducking_and_fade() {
        let line = Arc::new(RecordingLine::default());
        let rig = rig(line.clone(), 0.5);
        rig.output.start();
        rig.ducking.duck(0.5, 0, 1);
        rig.clock.fetch_add(400_000_000, Ordering::SeqCst);

        push_ten_ms(&rig, 0);

        await_true("ducked music", || line.size() > 0);
        assert!(line.samples().iter().all(|sample| *sample == 0x400));
        rig.ducking.unduck(0, rig.clock.load(Ordering::SeqCst));
        rig.output.fade_out(rig.clock.load(Ordering::SeqCst), 10_000_000);
        rig.clock.fetch_add(20_000_000, Ordering::SeqCst);
        push_ten_ms(&rig, 1);
        let block = constant_ten_ms(2).len() / 2;
        await_true("faded music", || line.size() == block * 2);
        let samples = line.samples();
        assert!(samples[samples.len() - block..].iter().all(|sample| *sample == 0));
        rig.output.close();
    }

    #[test]
    fn buffered_starts_on_the_upstream_anchor_without_muting_the_beginning() {
        let line = Arc::new(RecordingLine::default());
        let rig = rig(line.clone(), 1.0);
        rig.output.start();

        for index in 0..10 {
            push_ten_ms(&rig, index);
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(line.size(), 0);
        rig.clock.fetch_add(400_000_000, Ordering::SeqCst);

        await_true("buffered PCM", || line.size() == 10 * 480 * 2);
        assert!(line.samples().iter().all(|sample| *sample == 0x1000));
        rig.output.close();
        assert!(line.is_closed());
    }

    struct BlockingLine {
        writing: (StdMutex<bool>, StdCondvar),
        released: (StdMutex<bool>, StdCondvar),
    }

    impl BlockingLine {
        fn wait_for(flag: &(StdMutex<bool>, StdCondvar), timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            let Ok(mut set) = flag.0.lock() else {
                return false;
            };
            while !*set {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                match flag.1.wait_timeout(set, left) {
                    Ok((guard, _)) => set = guard,
                    Err(_) => return false,
                }
            }
            true
        }

        fn raise(flag: &(StdMutex<bool>, StdCondvar)) {
            if let Ok(mut set) = flag.0.lock() {
                *set = true;
            }
            flag.1.notify_all();
        }
    }

    impl PcmLine for BlockingLine {
        fn write(&self, _pcm: &[i16]) {
            Self::raise(&self.writing);
            Self::wait_for(&self.released, Duration::from_secs(10));
        }

        fn pending_frames(&self) -> u64 {
            0
        }

        fn played_frames(&self) -> u64 {
            0
        }

        fn flush(&self) {}

        fn close(&self) {
            Self::raise(&self.released);
        }
    }

    #[test]
    fn stopping_buffered_playback_closes_a_blocked_line_before_returning() {
        let line = Arc::new(BlockingLine {
            writing: (StdMutex::new(false), StdCondvar::new()),
            released: (StdMutex::new(false), StdCondvar::new()),
        });
        let rig = rig(line.clone(), 1.0);
        rig.output.start();
        for index in 0..10 {
            push_ten_ms(&rig, index);
        }
        rig.clock.fetch_add(400_000_000, Ordering::SeqCst);
        assert!(BlockingLine::wait_for(&line.writing, Duration::from_secs(3)));

        let started = Instant::now();
        rig.output.close();

        assert!(*line.released.0.lock().map(|set| *set).as_ref().unwrap_or(&false));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_full_queue_stops_the_output_and_says_so() {
        let line = Arc::new(RecordingLine::default());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let output = BufferedMusicOutput::new(
            format(),
            LineHandOut::of(line.clone()),
            Arc::new(|| 0),
            Arc::new(|| 1.0),
            Arc::new(MediaDucking::default()),
            Arc::new(move |text: &str| sink.lock().push(text.to_owned())),
            Arc::new(|| {}),
        );

        for index in 0..=QUEUE_PACKETS as i32 {
            output.push(packet(index, &[0, 0]), index);
        }

        assert!(!output.active());
        assert_eq!(
            *logs.lock(),
            vec!["audio media: buffered output stalled; reconnect to resume".to_owned()]
        );
    }
}
