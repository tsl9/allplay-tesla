// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/ScreenDecoders.kt).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use cars_airplay::VideoCodec;
use cars_core::time::nano_time;
use cars_core::{Closeable, DEBUG_MARK, Diag};
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError};
use parking_lot::Mutex;

use super::VideoDecoder;
use super::nal::is_random_access;
use crate::{MediaError, ScreenKind, VideoOutput};

const FIRST_FRAME: &str = "first frame rendered";
const RECOVERY_INTERVAL_NANOS: u64 = 1_000_000_000;
pub const QUEUE_CAPACITY: usize = 30;
const POLL_MILLIS: u64 = 100;

pub type DecoderFactory = Arc<dyn Fn(VideoCodec, Diag) -> Result<Box<dyn VideoDecoder>, MediaError> + Send + Sync>;
pub type RecoveryHandler = Arc<dyn Fn() + Send + Sync>;

/// Whether this build decodes HEVC, so the session may advertise it.
#[cfg(feature = "ffmpeg")]
pub fn supports_hevc() -> bool {
    super::ffmpeg::has_decoder(VideoCodec::H265)
}

/// Whether this build decodes HEVC, so the session may advertise it.
#[cfg(not(feature = "ffmpeg"))]
pub fn supports_hevc() -> bool {
    false
}

/// FFmpeg for both codecs, trying the platform's GPU decoding while `hardware_decoding` says so.
#[cfg(feature = "ffmpeg")]
pub fn default_decoder_factory(hardware_decoding: Arc<dyn Fn() -> bool + Send + Sync>) -> DecoderFactory {
    use super::ffmpeg::{FfmpegDecoder, HardwareVideo};
    Arc::new(move |codec, log| {
        let decoder = FfmpegDecoder::new(codec, hardware_decoding(), HardwareVideo::current(), log)?;
        Ok(Box::new(decoder) as Box<dyn VideoDecoder>)
    })
}

/// OpenH264 for H.264; this build has no HEVC decoder.
#[cfg(not(feature = "ffmpeg"))]
pub fn default_decoder_factory(hardware_decoding: Arc<dyn Fn() -> bool + Send + Sync>) -> DecoderFactory {
    use super::openh264::Openh264Decoder;
    drop(hardware_decoding);
    Arc::new(|codec, _log| match codec {
        VideoCodec::H264 => Ok(Box::new(Openh264Decoder::new()) as Box<dyn VideoDecoder>),
        VideoCodec::H265 => Err(MediaError::Unsupported("this build has no HEVC decoder".to_string())),
    })
}

/// Shows a phone's screens on `output`: the main screen, and the car's instrument cluster when it is one of the screens
/// this was made for (a screen without one is ignored). Each screen's Annex B data is queued to that screen's decode
/// thread, and each picture goes to `output`.
pub struct ScreenDecoders {
    inner: Arc<Inner>,
}

struct Inner {
    output: Arc<dyn VideoOutput>,
    factory: DecoderFactory,
    log: Diag,
    screens: HashMap<ScreenKind, Screen>,
    diagnostic_handlers: Mutex<HashMap<ScreenKind, Diag>>,
    recovery_handlers: Mutex<HashMap<ScreenKind, RecoveryHandler>>,
    // The handler sends a command, and a failed send closes the session, which stops this stream and closes the
    // decoder. Run on the decode path that would free the decoder under its own feet, so requests go to a thread of
    // their own.
    recovery: Sender<ScreenKind>,
    on_cluster_stream: Mutex<Option<RecoveryHandler>>,
    cluster_set_up: AtomicBool,
    closed: AtomicBool,
}

enum Work {
    SelectCodec(VideoCodec),
    Configure(Vec<u8>),
    Decode {
        annex_b: Vec<u8>,
        sender_nanos: u64,
        after_loss: bool,
    },
}

struct Job {
    epoch: u64,
    work: Work,
}

struct Screen {
    kind: ScreenKind,
    name: &'static str,
    jobs: Sender<Job>,
    state: Mutex<ScreenState>,
    /// Moves on at each stop, under `state`'s lock, so work queued before the stop is dropped.
    epoch: AtomicU64,
    lost: AtomicBool,
    last_recovery_nanos: Mutex<u64>,
    first_frame_pending: AtomicBool,
}

struct ScreenState {
    decoder: Option<Box<dyn VideoDecoder>>,
    codec: VideoCodec,
    /// The running decoder's configuration; a new codec or a stop closes the decoder, so it counts only with one.
    configured: Option<Vec<u8>>,
    waiting_for_keyframe: bool,
    keyframe_asked: bool,
}

impl ScreenDecoders {
    pub fn new(
        output: Arc<dyn VideoOutput>,
        screens: &[ScreenKind],
        log: Diag,
        hardware_decoding: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, MediaError> {
        Self::with_factory(output, screens, default_decoder_factory(hardware_decoding), log)
    }

    pub fn with_factory(
        output: Arc<dyn VideoOutput>,
        screens: &[ScreenKind],
        factory: DecoderFactory,
        log: Diag,
    ) -> Result<Self, MediaError> {
        let (recovery, recovery_jobs) = crossbeam_channel::unbounded();
        let mut queues = Vec::new();
        let mut map = HashMap::new();
        for &kind in screens {
            if map.contains_key(&kind) {
                continue;
            }
            let (jobs, receiver) = crossbeam_channel::bounded(QUEUE_CAPACITY);
            map.insert(kind, Screen::new(kind, jobs));
            queues.push((kind, receiver));
        }
        let inner = Arc::new(Inner {
            output,
            factory,
            log,
            screens: map,
            diagnostic_handlers: Mutex::new(HashMap::new()),
            recovery_handlers: Mutex::new(HashMap::new()),
            recovery,
            on_cluster_stream: Mutex::new(None),
            cluster_set_up: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        let decoders = Self { inner };
        let worker = Arc::clone(&decoders.inner);
        std::thread::Builder::new()
            .name("video-recovery".to_string())
            .spawn(move || worker.run_recovery(&recovery_jobs))?;
        for (kind, receiver) in queues {
            let worker = Arc::clone(&decoders.inner);
            std::thread::Builder::new()
                .name(format!("video-decode-{}", screen_name(kind)))
                .spawn(move || worker.run_decode(kind, &receiver))?;
        }
        Ok(decoders)
    }

    /// Runs after the first picture of a cluster stream newly set up is presented.
    pub fn set_on_cluster_stream(&self, handler: Option<RecoveryHandler>) {
        *self.inner.on_cluster_stream.lock() = handler;
    }

    pub fn request_keyframe(&self, screen: ScreenKind) {
        self.inner.request_keyframe(screen);
    }

    /// The codec of `screen`'s stream; a new one closes the decoder until the next configuration.
    pub fn select_codec(&self, screen: ScreenKind, codec: VideoCodec) {
        self.inner.enqueue_control(screen, Work::SelectCodec(codec));
    }

    pub fn configure(&self, screen: ScreenKind, annex_b_parameter_sets: &[u8]) {
        self.inner
            .enqueue_control(screen, Work::Configure(annex_b_parameter_sets.to_vec()));
    }

    /// Queues one Annex B access unit; on a full queue it is dropped and the phone asked for a keyframe.
    pub fn decode(&self, screen: ScreenKind, annex_b: Vec<u8>, sender_nanos: u64) {
        self.inner.enqueue_decode(screen, annex_b, sender_nanos);
    }

    /// Hears "first frame rendered" once the first picture of each configuration is presented.
    pub fn set_diagnostic_handler(&self, screen: ScreenKind, handler: Option<Diag>) {
        let mut handlers = self.inner.diagnostic_handlers.lock();
        match handler {
            Some(handler) => handlers.insert(screen, handler),
            None => handlers.remove(&screen),
        };
    }

    pub fn set_recovery_handler(&self, screen: ScreenKind, handler: Option<RecoveryHandler>) {
        let mut handlers = self.inner.recovery_handlers.lock();
        match handler {
            Some(handler) => handlers.insert(screen, handler),
            None => handlers.remove(&screen),
        };
    }

    /// `screen`'s stream started or stopped; a stop closes its decoder and forgets its handlers.
    pub fn active(&self, screen: ScreenKind, on: bool) {
        let inner = &self.inner;
        let Some(decoding) = inner.screens.get(&screen) else {
            return;
        };
        if on {
            if screen == ScreenKind::Cluster {
                inner.cluster_set_up.store(true, Ordering::SeqCst);
            }
            inner.output.active(screen, true);
            return;
        }
        inner.diagnostic_handlers.lock().remove(&screen);
        inner.recovery_handlers.lock().remove(&screen);
        decoding.stop();
        // After the decoder closed, so no picture of this stream follows the stop.
        inner.output.active(screen, false);
    }
}

impl Closeable for ScreenDecoders {
    /// Stops the decoders; no picture is presented after it returns.
    fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        for screen in self.inner.screens.values() {
            screen.stop();
        }
    }
}

impl Drop for ScreenDecoders {
    fn drop(&mut self) {
        self.close();
    }
}

fn screen_name(kind: ScreenKind) -> &'static str {
    match kind {
        ScreenKind::Main => "main",
        ScreenKind::Cluster => "cluster",
    }
}

impl Screen {
    fn new(kind: ScreenKind, jobs: Sender<Job>) -> Self {
        Self {
            kind,
            name: screen_name(kind),
            jobs,
            state: Mutex::new(ScreenState {
                decoder: None,
                codec: VideoCodec::H264,
                configured: None,
                waiting_for_keyframe: false,
                keyframe_asked: false,
            }),
            epoch: AtomicU64::new(0),
            lost: AtomicBool::new(false),
            last_recovery_nanos: Mutex::new(0),
            first_frame_pending: AtomicBool::new(false),
        }
    }

    fn stop(&self) {
        let mut state = self.state.lock();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        state.decoder = None;
        state.configured = None;
    }
}

impl Inner {
    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn enqueue_control(&self, kind: ScreenKind, mut work: Work) {
        let Some(screen) = self.screens.get(&kind) else {
            return;
        };
        loop {
            if self.closed() {
                return;
            }
            let job = Job {
                epoch: screen.epoch.load(Ordering::SeqCst),
                work,
            };
            match screen.jobs.send_timeout(job, Duration::from_millis(POLL_MILLIS)) {
                Ok(()) | Err(SendTimeoutError::Disconnected(_)) => return,
                Err(SendTimeoutError::Timeout(job)) => work = job.work,
            }
        }
    }

    fn enqueue_decode(&self, kind: ScreenKind, annex_b: Vec<u8>, sender_nanos: u64) {
        let Some(screen) = self.screens.get(&kind) else {
            return;
        };
        if self.closed() {
            return;
        }
        let after_loss = screen.lost.swap(false, Ordering::SeqCst);
        let job = Job {
            epoch: screen.epoch.load(Ordering::SeqCst),
            work: Work::Decode {
                annex_b,
                sender_nanos,
                after_loss,
            },
        };
        match screen.jobs.try_send(job) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                screen.lost.store(true, Ordering::SeqCst);
                if !after_loss {
                    self.recover(screen, "decode queue full; dropping frames until a keyframe");
                }
            }
        }
    }

    fn run_decode(&self, kind: ScreenKind, jobs: &Receiver<Job>) {
        let Some(screen) = self.screens.get(&kind) else {
            return;
        };
        loop {
            match jobs.recv_timeout(Duration::from_millis(POLL_MILLIS)) {
                Ok(job) => {
                    if self.closed() {
                        return;
                    }
                    self.run_job(screen, job);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.closed() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn run_job(&self, screen: &Screen, job: Job) {
        let presented = {
            let mut state = screen.state.lock();
            if job.epoch != screen.epoch.load(Ordering::SeqCst) {
                return;
            }
            match job.work {
                Work::SelectCodec(codec) => {
                    self.select_codec(screen, &mut state, codec);
                    false
                }
                Work::Configure(parameter_sets) => {
                    self.configure(screen, &mut state, parameter_sets);
                    false
                }
                Work::Decode {
                    annex_b,
                    sender_nanos,
                    after_loss,
                } => self.decode(screen, &mut state, &annex_b, sender_nanos, after_loss),
            }
        };
        if presented {
            self.frame_shown(screen);
        }
    }

    fn select_codec(&self, screen: &Screen, state: &mut ScreenState, codec: VideoCodec) {
        let mark = if state.codec == codec && state.decoder.is_some() {
            DEBUG_MARK
        } else {
            ""
        };
        if state.codec != codec {
            state.decoder = None;
            state.configured = None;
            state.codec = codec;
        }
        (self.log)(&format!("{mark}video codec {codec:?} of screen {}", screen.name));
    }

    /// A configuration starts a stream, so it starts a fresh decoder and awaits that stream's first picture. The same
    /// one again keeps the decoder: at 1920x1080 the iPhone can repeat it right after the keyframe and send no new
    /// keyframe, which a fresh decoder would wait for.
    fn configure(&self, screen: &Screen, state: &mut ScreenState, parameter_sets: Vec<u8>) {
        if state.decoder.is_some() && state.configured.as_deref() == Some(parameter_sets.as_slice()) {
            (self.log)(&format!(
                "{DEBUG_MARK}video screen {}: configuration unchanged; keeping the decoder",
                screen.name
            ));
            return;
        }
        state.decoder = None;
        let name = screen.name;
        let parent = Arc::clone(&self.log);
        let log: Diag = Arc::new(move |message| parent(&format!("video screen {name}: {message}")));
        let codec = state.codec;
        let decoder = (self.factory)(codec, Arc::clone(&log)).and_then(|mut decoder| {
            decoder.configure(codec, &parameter_sets)?;
            Ok(decoder)
        });
        match decoder {
            Ok(decoder) => {
                state.decoder = Some(decoder);
                state.configured = Some(parameter_sets);
                // Frames before the configuration's keyframe refer to pictures this decoder never had.
                state.waiting_for_keyframe = true;
                state.keyframe_asked = false;
                screen.first_frame_pending.store(true, Ordering::SeqCst);
            }
            Err(error) => {
                state.configured = None;
                log(&format!("cannot start the {codec:?} decoder: {error}"));
            }
        }
    }

    fn decode(
        &self,
        screen: &Screen,
        state: &mut ScreenState,
        annex_b: &[u8],
        sender_nanos: u64,
        after_loss: bool,
    ) -> bool {
        if state.decoder.is_none() {
            return false;
        }
        if after_loss {
            state.waiting_for_keyframe = true;
            state.keyframe_asked = false;
        }
        if state.waiting_for_keyframe {
            if !is_random_access(annex_b, state.codec) {
                // The decoder would drop it too, silently: the screen stays frozen unless the phone is asked. Asked
                // again each time the limit allows, since a request inside the limit is not sent and the keyframe
                // answering one can itself be dropped on a full queue.
                if !std::mem::replace(&mut state.keyframe_asked, true) {
                    (self.log)(&format!("video decoder ({}): waiting for a keyframe", screen.name));
                }
                self.request_keyframe(screen.kind);
                return false;
            }
            state.waiting_for_keyframe = false;
        }
        let Some(decoder) = state.decoder.as_mut() else {
            return false;
        };
        match decoder.decode(annex_b) {
            Ok(frames) => {
                let presented = !frames.is_empty();
                for mut frame in frames {
                    frame.sender_nanos = sender_nanos;
                    self.output.present(screen.kind, frame);
                }
                presented
            }
            Err(error) => {
                self.recover(screen, &error.to_string());
                false
            }
        }
    }

    fn frame_shown(&self, screen: &Screen) {
        if screen.first_frame_pending.swap(false, Ordering::SeqCst) {
            let handler = self.diagnostic_handlers.lock().get(&screen.kind).cloned();
            if let Some(handler) = handler {
                handler(FIRST_FRAME);
            }
        }
        // Once per stream set up, not per decoder configuration: the phone may configure one again as asked for a
        // view, and the view asked for again would loop.
        if screen.kind == ScreenKind::Cluster && self.cluster_set_up.swap(false, Ordering::SeqCst) {
            let handler = self.on_cluster_stream.lock().clone();
            if let Some(handler) = handler {
                handler();
            }
        }
    }

    fn recover(&self, screen: &Screen, reason: &str) {
        (self.log)(&format!("video decoder ({}): {reason}", screen.name));
        self.request_keyframe(screen.kind);
    }

    fn request_keyframe(&self, kind: ScreenKind) {
        let Some(screen) = self.screens.get(&kind) else {
            return;
        };
        if self.closed() {
            return;
        }
        {
            let mut last = screen.last_recovery_nanos.lock();
            let now = nano_time();
            if *last != 0 && now.saturating_sub(*last) < RECOVERY_INTERVAL_NANOS {
                return;
            }
            *last = now;
        }
        let _ = self.recovery.send(kind);
    }

    fn run_recovery(&self, requests: &Receiver<ScreenKind>) {
        loop {
            match requests.recv_timeout(Duration::from_millis(POLL_MILLIS)) {
                Ok(kind) => {
                    if self.closed() {
                        return;
                    }
                    let handler = self.recovery_handlers.lock().get(&kind).cloned();
                    if let Some(handler) = handler {
                        handler();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.closed() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::super::nal::fixtures::*;
    use super::super::{ColorSpace, PixelFormat, VideoFrame};
    use super::*;

    #[derive(Default)]
    struct RecordingOutput {
        events: Mutex<Vec<String>>,
        frames: Mutex<Vec<(ScreenKind, VideoFrame)>>,
    }

    impl RecordingOutput {
        fn events(&self) -> Vec<String> {
            self.events.lock().clone()
        }

        fn count(&self, event: &str) -> usize {
            self.events.lock().iter().filter(|e| *e == event).count()
        }
    }

    impl VideoOutput for RecordingOutput {
        fn present(&self, screen: ScreenKind, frame: VideoFrame) {
            self.events.lock().push(format!("frame {screen:?}"));
            self.frames.lock().push((screen, frame));
        }

        fn active(&self, screen: ScreenKind, active: bool) {
            self.events.lock().push(format!("active {screen:?} {active}"));
        }
    }

    struct FakeDecoder {
        gate: Option<Receiver<()>>,
        has_reference: bool,
    }

    impl VideoDecoder for FakeDecoder {
        fn configure(&mut self, _codec: VideoCodec, _parameter_sets: &[u8]) -> Result<(), MediaError> {
            Ok(())
        }

        fn decode(&mut self, annex_b: &[u8]) -> Result<Vec<VideoFrame>, MediaError> {
            if let Some(gate) = &self.gate {
                let _ = gate.recv_timeout(Duration::from_secs(5));
            }
            match annex_b.get(4).map(|header| header & 31) {
                Some(5) => self.has_reference = true,
                Some(1) if self.has_reference => {}
                _ => return Err(MediaError::Decode("rejected".to_string())),
            }
            Ok(vec![VideoFrame {
                width: 2,
                height: 2,
                format: PixelFormat::I420,
                planes: vec![vec![0; 4], vec![0], vec![0]],
                strides: vec![2, 1, 1],
                sender_nanos: 0,
                color: ColorSpace::default(),
            }])
        }
    }

    const IDR: [u8; 6] = [0, 0, 0, 1, 0x65, 0x88];
    const P: [u8; 6] = [0, 0, 0, 1, 0x41, 0x9a];
    const BAD: [u8; 6] = [0, 0, 0, 1, 0x7f, 0x00];

    struct Fixture {
        output: Arc<RecordingOutput>,
        screens: ScreenDecoders,
        created: Arc<AtomicUsize>,
    }

    fn fixture_with(kinds: &[ScreenKind], gate: Option<Receiver<()>>) -> Fixture {
        let output = Arc::new(RecordingOutput::default());
        let created = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&created);
        let factory: DecoderFactory = Arc::new(move |_codec, _log| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeDecoder {
                gate: gate.clone(),
                has_reference: false,
            }) as Box<dyn VideoDecoder>)
        });
        let screens = ScreenDecoders::with_factory(
            Arc::clone(&output) as Arc<dyn VideoOutput>,
            kinds,
            factory,
            cars_core::no_diag(),
        )
        .unwrap();
        Fixture {
            output,
            screens,
            created,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(&[ScreenKind::Main, ScreenKind::Cluster], None)
    }

    fn eventually(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn settle(fixture: &Fixture, screen: ScreenKind) {
        let before = fixture.output.count(&format!("frame {screen:?}"));
        fixture.screens.decode(screen, IDR.to_vec(), 0);
        eventually("the queue to drain", || {
            fixture.output.count(&format!("frame {screen:?}")) > before
        });
    }

    fn start(fixture: &Fixture, screen: ScreenKind) {
        fixture.screens.select_codec(screen, VideoCodec::H264);
        fixture.screens.configure(screen, &[0, 0, 0, 1, 0x67]);
        fixture.screens.decode(screen, IDR.to_vec(), 0);
    }

    fn counting_handler() -> (Arc<AtomicUsize>, RecoveryHandler) {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        (
            count,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn a_repeated_configuration_logs_at_debug() {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        let factory: DecoderFactory = Arc::new(|_codec, _log| {
            Ok(Box::new(FakeDecoder {
                gate: None,
                has_reference: false,
            }) as Box<dyn VideoDecoder>)
        });
        let output = Arc::new(RecordingOutput::default());
        let screens = ScreenDecoders::with_factory(
            Arc::clone(&output) as Arc<dyn VideoOutput>,
            &[ScreenKind::Main],
            factory,
            Arc::new(move |line: &str| sink.lock().push(line.to_owned())),
        )
        .unwrap();
        for _ in 0..2 {
            screens.select_codec(ScreenKind::Main, VideoCodec::H264);
            screens.configure(ScreenKind::Main, &[0, 0, 0, 1, 0x67]);
        }
        screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        eventually("a frame", || output.count("frame Main") == 1);
        screens.close();
        let lines = lines.lock();
        let codec = |line: &&String| line.ends_with("video codec H264 of screen main");
        assert_eq!(
            lines.iter().filter(codec).map(String::as_str).collect::<Vec<_>>(),
            [
                "video codec H264 of screen main",
                "DEBUG video codec H264 of screen main"
            ]
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("configuration unchanged"))
                .collect::<Vec<_>>(),
            ["DEBUG video screen main: configuration unchanged; keeping the decoder"]
        );
    }

    #[test]
    fn a_new_codec_closes_the_decoder() {
        let f = fixture();
        start(&f, ScreenKind::Main);
        f.screens.select_codec(ScreenKind::Main, VideoCodec::H264);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("two frames", || f.output.count("frame Main") == 2);

        f.screens.select_codec(ScreenKind::Main, VideoCodec::H265);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        f.screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        std::thread::sleep(Duration::from_millis(200));
        f.screens.close();
        assert_eq!(f.output.count("frame Main"), 2);
    }

    #[test]
    fn keyframe_requests_are_at_most_one_a_second() {
        let f = fixture();
        let (asked, handler) = counting_handler();
        f.screens.set_recovery_handler(ScreenKind::Main, Some(handler));
        let (cluster_asked, cluster_handler) = counting_handler();
        f.screens
            .set_recovery_handler(ScreenKind::Cluster, Some(cluster_handler));
        f.screens.select_codec(ScreenKind::Main, VideoCodec::H264);
        f.screens.configure(ScreenKind::Main, &[1]);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("the first request", || asked.load(Ordering::SeqCst) == 1);
        for _ in 0..3 {
            f.screens.request_keyframe(ScreenKind::Main);
        }
        f.screens.select_codec(ScreenKind::Cluster, VideoCodec::H264);
        f.screens.configure(ScreenKind::Cluster, &[1]);
        f.screens.decode(ScreenKind::Cluster, P.to_vec(), 0);
        eventually("the cluster's request despite the main screen's limit", || {
            cluster_asked.load(Ordering::SeqCst) == 1
        });
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        std::thread::sleep(Duration::from_millis(1_000));
        f.screens.request_keyframe(ScreenKind::Main);
        eventually("the second request", || asked.load(Ordering::SeqCst) == 2);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        f.screens.close();
    }

    #[test]
    fn frames_before_the_first_keyframe_ask_for_one_once_and_are_dropped() {
        let f = fixture();
        let (asked, handler) = counting_handler();
        f.screens.set_recovery_handler(ScreenKind::Main, Some(handler));
        f.screens.configure(ScreenKind::Main, &[1]);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        settle(&f, ScreenKind::Main);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        settle(&f, ScreenKind::Main);
        assert_eq!(f.output.count("frame Main"), 3);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_keyframe_still_missing_is_asked_for_again_once_the_limit_allows() {
        let f = fixture();
        let (asked, handler) = counting_handler();
        f.screens.set_recovery_handler(ScreenKind::Main, Some(handler));
        f.screens.request_keyframe(ScreenKind::Main);
        eventually("the first request", || asked.load(Ordering::SeqCst) == 1);
        f.screens.configure(ScreenKind::Main, &[1]);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        std::thread::sleep(Duration::from_millis(1_000));
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("a second request", || asked.load(Ordering::SeqCst) == 2);
        settle(&f, ScreenKind::Main);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("the stream to recover", || f.output.count("frame Main") == 2);
        f.screens.close();
    }

    #[test]
    fn a_rejected_packet_asks_for_a_keyframe_and_the_stream_recovers() {
        let f = fixture();
        let (asked, handler) = counting_handler();
        f.screens.set_recovery_handler(ScreenKind::Main, Some(handler));
        start(&f, ScreenKind::Main);
        eventually("the first frame", || f.output.count("frame Main") == 1);
        assert_eq!(asked.load(Ordering::SeqCst), 0);

        f.screens.decode(ScreenKind::Main, BAD.to_vec(), 0);
        eventually("a keyframe request", || asked.load(Ordering::SeqCst) == 1);
        f.screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("the stream to recover", || f.output.count("frame Main") == 3);
        assert_eq!(f.created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn nothing_is_presented_after_close() {
        let f = fixture();
        start(&f, ScreenKind::Main);
        eventually("the first frame", || f.output.count("frame Main") == 1);
        for _ in 0..10 {
            f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        }
        f.screens.close();
        let after_close = f.output.count("frame Main");
        f.screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        f.screens.configure(ScreenKind::Main, &[2]);
        f.screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(f.output.count("frame Main"), after_close);
    }

    #[test]
    fn a_stopped_stream_presents_nothing_more() {
        let f = fixture();
        f.screens.active(ScreenKind::Main, true);
        start(&f, ScreenKind::Main);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("two frames", || f.output.count("frame Main") == 2);
        f.screens.active(ScreenKind::Main, false);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            f.output.events(),
            vec!["active Main true", "frame Main", "frame Main", "active Main false"]
        );
        f.screens.close();
    }

    #[test]
    fn first_frame_rendered_is_reported_once_per_configuration() {
        let f = fixture();
        let heard = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&heard);
        f.screens.set_diagnostic_handler(
            ScreenKind::Main,
            Some(Arc::new(move |m| sink.lock().push(m.to_string()))),
        );
        start(&f, ScreenKind::Main);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("three frames", || f.output.count("frame Main") == 3);
        assert_eq!(*heard.lock(), vec!["first frame rendered"]);

        f.screens.configure(ScreenKind::Main, &[0, 0, 0, 1, 0x67]);
        settle(&f, ScreenKind::Main);
        assert_eq!(heard.lock().len(), 1);
        assert_eq!(f.created.load(Ordering::SeqCst), 1);

        f.screens.configure(ScreenKind::Main, &[0, 0, 0, 1, 0x67, 0x01]);
        settle(&f, ScreenKind::Main);
        settle(&f, ScreenKind::Main);
        assert_eq!(*heard.lock(), vec!["first frame rendered", "first frame rendered"]);
        assert_eq!(f.created.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_full_queue_drops_frames_asks_for_a_keyframe_and_waits_for_one() {
        let (open, gate) = crossbeam_channel::unbounded();
        let f = fixture_with(&[ScreenKind::Main], Some(gate));
        let (asked, handler) = counting_handler();
        f.screens.set_recovery_handler(ScreenKind::Main, Some(handler));
        f.screens.configure(ScreenKind::Main, &[1]);
        f.screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        eventually("the decoder to block", || {
            f.screens.inner.screens[&ScreenKind::Main].jobs.is_empty()
        });
        for _ in 0..QUEUE_CAPACITY + 5 {
            f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        }
        eventually("a keyframe request", || asked.load(Ordering::SeqCst) == 1);
        for _ in 0..QUEUE_CAPACITY + 3 {
            open.send(()).unwrap();
        }
        eventually("the queued frames", || {
            f.output.count("frame Main") == QUEUE_CAPACITY + 1
        });
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        f.screens.decode(ScreenKind::Main, IDR.to_vec(), 0);
        f.screens.decode(ScreenKind::Main, P.to_vec(), 0);
        eventually("the keyframe after the loss", || {
            f.output.count("frame Main") == QUEUE_CAPACITY + 3
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(f.output.count("frame Main"), QUEUE_CAPACITY + 3);
        f.screens.close();
    }

    #[test]
    fn cluster_first_frame_sets_up_the_cluster_once_per_stream() {
        let f = fixture();
        let (reported, handler) = counting_handler();
        f.screens.set_on_cluster_stream(Some(handler));
        start(&f, ScreenKind::Cluster);
        eventually("a cluster frame", || f.output.count("frame Cluster") == 1);
        f.screens.active(ScreenKind::Cluster, true);
        settle(&f, ScreenKind::Cluster);
        settle(&f, ScreenKind::Cluster);
        start(&f, ScreenKind::Main);
        f.screens.active(ScreenKind::Main, true);
        settle(&f, ScreenKind::Main);
        assert_eq!(reported.load(Ordering::SeqCst), 1);

        f.screens.active(ScreenKind::Cluster, true);
        settle(&f, ScreenKind::Cluster);
        assert_eq!(reported.load(Ordering::SeqCst), 2);
        f.screens.close();
    }

    #[test]
    fn a_screen_not_set_up_is_ignored() {
        let f = fixture_with(&[ScreenKind::Main], None);
        let (asked, handler) = counting_handler();
        f.screens.set_recovery_handler(ScreenKind::Cluster, Some(handler));
        f.screens.active(ScreenKind::Cluster, true);
        start(&f, ScreenKind::Cluster);
        f.screens.request_keyframe(ScreenKind::Cluster);
        std::thread::sleep(Duration::from_millis(200));
        f.screens.close();
        assert!(f.output.events().is_empty());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(f.created.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_default_decoders_show_the_h264_fixture() {
        let output = Arc::new(RecordingOutput::default());
        let screens = ScreenDecoders::new(
            Arc::clone(&output) as Arc<dyn VideoOutput>,
            &[ScreenKind::Main],
            cars_core::no_diag(),
            Arc::new(|| false),
        )
        .unwrap();
        let heard = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&heard);
        screens.set_diagnostic_handler(
            ScreenKind::Main,
            Some(Arc::new(move |m| {
                if m == FIRST_FRAME {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            })),
        );
        screens.select_codec(ScreenKind::Main, VideoCodec::H264);
        screens.configure(ScreenKind::Main, &avc_parameter_sets());
        for index in 0..3 {
            screens.decode(ScreenKind::Main, avc_frame(index), 7 + index as u64);
        }
        eventually("three pictures", || output.count("frame Main") == 3);
        screens.close();
        let frames = output.frames.lock();
        for (index, (_, frame)) in frames.iter().enumerate() {
            assert_eq!((frame.width, frame.height), (320, 240));
            assert_eq!(frame.sender_nanos, 7 + index as u64);
        }
        assert_eq!(heard.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn both_screens_decode_hevc_and_can_switch_back_to_avc() {
        let output = Arc::new(RecordingOutput::default());
        let screens = ScreenDecoders::new(
            Arc::clone(&output) as Arc<dyn VideoOutput>,
            &[ScreenKind::Main, ScreenKind::Cluster],
            cars_core::no_diag(),
            Arc::new(|| false),
        )
        .unwrap();
        for screen in [ScreenKind::Main, ScreenKind::Cluster] {
            for codec in [VideoCodec::H265, VideoCodec::H264, VideoCodec::H265] {
                let hevc = codec == VideoCodec::H265;
                screens.select_codec(screen, codec);
                screens.configure(
                    screen,
                    &if hevc {
                        hevc_parameter_sets()
                    } else {
                        avc_parameter_sets()
                    },
                );
                for index in 0..3 {
                    output.frames.lock().clear();
                    screens.decode(screen, if hevc { hevc_frame(index) } else { avc_frame(index) }, 0);
                    eventually("a picture", || output.frames.lock().len() == 1);
                    let frames = output.frames.lock();
                    let (kind, frame) = &frames[0];
                    assert_eq!(*kind, screen);
                    assert_eq!((frame.width, frame.height), (320, 240), "{codec:?} frame {index}");
                    if hevc {
                        assert!(frame.planes[0][0].abs_diff(81) <= 3);
                        assert!(frame.planes[1][0].abs_diff(90) <= 3);
                        assert!(frame.planes[2][0].abs_diff(240) <= 3);
                    }
                }
            }
        }
        screens.close();
    }

    #[cfg(not(feature = "ffmpeg"))]
    #[test]
    fn hevc_is_not_advertised_without_ffmpeg() {
        assert!(!supports_hevc());
    }
}
