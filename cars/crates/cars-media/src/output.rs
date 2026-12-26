// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/AudioOutput.kt).

use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type GainSource = Arc<dyn Fn() -> f32 + Send + Sync>;

pub const MEDIA_AUDIO_TYPE: &str = "media";
pub const BUFFER_TAIL_WAIT_NS: i64 = 500_000_000;
pub const SHED_ABOVE_NS: i64 = 1_500_000_000;
/// MediaPacketLagGuard.MAX_VALID_SPAN_SECONDS: a bigger jump is the iPhone restarting its clock.
pub const MAX_VALID_SPAN_NS: i64 = 16_000_000_000;
pub const SHED_TO_NS: i64 = 500_000_000;
pub const DIAGNOSTIC_INTERVAL_NS: i64 = 10_000_000_000;
pub const EARLY_MILLIS: i64 = 10_000;
pub const MEDIA_JITTER_MS: u32 = 60;
pub const JITTER_MS: u32 = 40;
pub const LINE_HEADROOM_MS: u32 = 140;
pub const MAX_QUEUED_PACKETS: usize = 256;
pub const POLL_MILLIS: u64 = 100;
pub const JOIN_MILLIS: u64 = 2000;
/// A timestamp further behind than this is the iPhone restarting its clock at a track boundary.
pub const RESTART_SECONDS: i32 = 2;

pub trait AudioOutput: Send + Sync {
    fn active(&self) -> bool;
    fn dropped(&self) -> i32;
    fn start(&self);
    fn push(&self, rtp: Vec<u8>, sample: i32);
    fn fade_out(&self, start_ns: i64, duration_ns: i64);
    fn close(&self);
}

pub(crate) struct PacketQueue<T> {
    capacity: usize,
    items: Mutex<VecDeque<T>>,
    ready: Condvar,
}

impl<T> PacketQueue<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            items: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
        }
    }

    pub(crate) fn offer(&self, item: T) -> bool {
        let mut items = self.items.lock();
        if items.len() >= self.capacity {
            return false;
        }
        items.push_back(item);
        self.ready.notify_one();
        true
    }

    pub(crate) fn poll(&self, timeout: Duration) -> Option<T> {
        let mut items = self.items.lock();
        if items.is_empty() {
            self.ready.wait_for(&mut items, timeout);
        }
        items.pop_front()
    }

    pub(crate) fn peek_map<R>(&self, read: impl FnOnce(&T) -> R) -> Option<R> {
        self.items.lock().front().map(read)
    }

    pub(crate) fn pop_while(&self, drop_it: impl Fn(&T) -> bool) -> usize {
        let mut items = self.items.lock();
        let mut removed = 0;
        while items.front().is_some_and(&drop_it) {
            items.pop_front();
            removed += 1;
        }
        removed
    }

    pub(crate) fn clear(&self) {
        self.items.lock().clear();
    }

    pub(crate) fn wake(&self) {
        let _items = self.items.lock();
        self.ready.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.items.lock().len()
    }
}

pub(crate) fn join_within(handle: JoinHandle<()>, millis: u64) {
    if handle.thread().id() == std::thread::current().id() {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(millis);
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

pub(crate) fn error_name(error: &crate::MediaError) -> &'static str {
    match error {
        crate::MediaError::Decode(_) => "Decode",
        crate::MediaError::Device(_) => "Device",
        crate::MediaError::Unsupported(_) => "Unsupported",
        crate::MediaError::InvalidArgument(_) => "InvalidArgument",
        crate::MediaError::IllegalState(_) => "IllegalState",
        crate::MediaError::Io(_) => "Io",
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;

    use crate::{MediaError, PcmLine, PcmLineFactory};

    #[derive(Default)]
    pub(crate) struct RecordingLine {
        pub(crate) written: Mutex<Vec<i16>>,
        pub(crate) closed: AtomicBool,
        pub(crate) played: AtomicU64,
    }

    impl RecordingLine {
        pub(crate) fn size(&self) -> usize {
            self.written.lock().len()
        }

        pub(crate) fn samples(&self) -> Vec<i16> {
            self.written.lock().clone()
        }

        pub(crate) fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
    }

    impl PcmLine for RecordingLine {
        fn write(&self, pcm: &[i16]) {
            self.written.lock().extend_from_slice(pcm);
        }

        fn pending_frames(&self) -> u64 {
            0
        }

        fn played_frames(&self) -> u64 {
            self.played.load(Ordering::SeqCst)
        }

        fn flush(&self) {}

        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) struct LineHandOut {
        pub(crate) opened: Mutex<Vec<(u32, u16, u32)>>,
        line: Arc<dyn PcmLine>,
    }

    impl LineHandOut {
        pub(crate) fn of(line: Arc<dyn PcmLine>) -> Arc<Self> {
            Arc::new(Self {
                opened: Mutex::new(Vec::new()),
                line,
            })
        }
    }

    impl PcmLineFactory for LineHandOut {
        fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
            self.opened.lock().push((sample_rate, channels, buffer_millis));
            Ok(self.line.clone())
        }
    }

    pub(crate) fn header(sample: i32) -> Vec<u8> {
        let mut rtp = vec![0_u8; 12];
        rtp[0] = 0x80;
        rtp[4..8].copy_from_slice(&sample.to_be_bytes());
        rtp
    }

    pub(crate) fn packet(sample: i32, payload: &[u8]) -> Vec<u8> {
        let mut rtp = header(sample);
        rtp.extend_from_slice(payload);
        rtp
    }

    pub(crate) fn constant_ten_ms(channels: usize) -> Vec<u8> {
        (0..480 * 2 * channels)
            .map(|at| if at % 2 == 0 { 0x10 } else { 0 })
            .collect()
    }

    pub(crate) fn await_true(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_refuses_and_keeps_order() {
        let queue = PacketQueue::new(2);
        assert!(queue.offer(1));
        assert!(queue.offer(2));
        assert!(!queue.offer(3));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.poll(Duration::from_millis(1)), Some(1));
        assert_eq!(queue.poll(Duration::from_millis(1)), Some(2));
        assert_eq!(queue.poll(Duration::from_millis(1)), None);
    }

    #[test]
    fn items_are_removed_from_the_front_while_the_test_holds() {
        let queue = PacketQueue::new(8);
        for item in 0..6 {
            assert!(queue.offer(item));
        }
        assert_eq!(queue.pop_while(|item| *item < 4), 4);
        assert_eq!(queue.peek_map(|item| *item), Some(4));
    }

    #[test]
    fn a_wake_ends_a_wait_early() {
        let queue = Arc::new(PacketQueue::<i32>::new(1));
        let waiting = queue.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || waiting.poll(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(50));
        queue.wake();
        assert_eq!(waiter.join().ok().flatten(), None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
