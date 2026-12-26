// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayMediaSink.kt).

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cars_airplay::{AudioFormat, AudioStreamId, MediaSink, MicrophoneConfig, MicrophoneUplink, VideoCodec};
use cars_core::{Closeable, Diag};
use cars_plist::Dict;
use parking_lot::Mutex;

use crate::codec_support::{avc_parameter_sets, hevc_codec_specific_data};
use crate::ducking::{DuckSetting, duck_request};
use crate::microphone::{MicrophoneOpener, MicrophoneSender};
use crate::renderer::AudioRenderer;
use crate::video::screens::ScreenDecoders;
use crate::voice_streams::{VoiceListener, VoiceStreams};
use crate::{MediaError, PcmLineFactory, ScreenKind, VideoOutput};

pub type DuckSettingSource = Arc<dyn Fn() -> DuckSetting + Send + Sync>;
pub type DuckListener = Arc<dyn Fn(bool) + Send + Sync>;

/// The screen stream types CarPlayMediaEngine uses for the main display and the altscreen (cluster).
const MAIN_SCREEN: i32 = 110;
const ALT_SCREEN: i32 = 111;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// A microphone stream shares its id with the sound stream of its type: kept apart in the voice streams.
#[derive(Clone, PartialEq, Eq, Hash)]
enum VoiceStream {
    Sound(AudioStreamId),
    Microphone(AudioStreamId),
}

/// What CarPlay's media engine hands the car: its two screen streams go to the screens (stream type 110 the main
/// screen, 111 the AltScreen, the car's instrument cluster), each configuration made Annex B parameter sets first.
///
/// Audio goes to the renderer, which decodes and plays each stream on its own thread. A microphone stream gets one
/// [MicrophoneSender] from the opener, over the uplink of the session that set it up, until the iPhone stops it;
/// without an opener there is no uplink. The music ducks under navigation prompts when the iPhone asks
/// ([MediaSink::on_audio_duck]).
pub struct CarPlayMediaSink {
    closed: AtomicBool,
    screens: ScreenDecoders,
    audio: Arc<AudioRenderer>,
    log: Diag,
    microphone: Mutex<Option<MicrophoneOpener>>,
    duck_setting: DuckSettingSource,
    voices: VoiceStreams<VoiceStream>,
    /// Stops seen per stream, so a start whose voice listener stopped the stream reentrantly opens nothing after.
    stops: Mutex<HashMap<VoiceStream, u64>>,
    microphones: Mutex<HashMap<AudioStreamId, Arc<MicrophoneSender>>>,
    /// Each screen's codec, which tells how to read its configuration (avcC or hvcC).
    codecs: Mutex<HashMap<ScreenKind, VideoCodec>>,
    on_ducked: Mutex<DuckListener>,
    main_screen_dump: Option<Mutex<std::fs::File>>,
}

impl CarPlayMediaSink {
    /// Both screens on `video` with the build's decoders, and the audio on `lines`; microphone streams capture through
    /// `microphone` (or [Self::set_microphone]).
    pub fn new(
        video: Arc<dyn VideoOutput>,
        lines: Arc<dyn PcmLineFactory>,
        microphone: Option<MicrophoneOpener>,
        log: Diag,
    ) -> Result<Arc<Self>, MediaError> {
        let screens = ScreenDecoders::new(
            video,
            &[ScreenKind::Main, ScreenKind::Cluster],
            log.clone(),
            Arc::new(|| true),
        )?;
        let audio = Arc::new(AudioRenderer::new(log.clone(), lines));
        Ok(Arc::new(
            Self::with_parts(screens, audio, log).with_microphone(microphone),
        ))
    }

    pub fn with_parts(screens: ScreenDecoders, audio: Arc<AudioRenderer>, log: Diag) -> Self {
        Self {
            closed: AtomicBool::new(false),
            screens,
            audio,
            log,
            microphone: Mutex::new(None),
            duck_setting: Arc::new(DuckSetting::default),
            voices: VoiceStreams::new(Arc::new(|_| {})),
            stops: Mutex::new(HashMap::new()),
            microphones: Mutex::new(HashMap::new()),
            codecs: Mutex::new(HashMap::new()),
            on_ducked: Mutex::new(Arc::new(|_| {})),
            main_screen_dump: open_main_screen_dump(),
        }
    }

    pub fn with_microphone(self, microphone: Option<MicrophoneOpener>) -> Self {
        *self.microphone.lock() = microphone;
        self
    }

    /// audio.duck.*: how low a navigation prompt puts the music, read at each prompt.
    pub fn with_duck_setting(mut self, duck_setting: DuckSettingSource) -> Self {
        self.duck_setting = duck_setting;
        self
    }

    /// Hears Siri or a call start and end.
    pub fn with_voice(mut self, voice: VoiceListener) -> Self {
        self.voices = VoiceStreams::new(voice);
        self
    }

    /// The uplink opener for microphone streams started from now on; None means no uplink.
    pub fn set_microphone(&self, microphone: Option<MicrophoneOpener>) {
        *self.microphone.lock() = microphone;
    }

    /// Hears each duck and unduck after the music has made way: the window's flash and coming forward.
    pub fn set_on_ducked(&self, on_ducked: DuckListener) {
        *self.on_ducked.lock() = on_ducked;
    }

    pub fn screens(&self) -> &ScreenDecoders {
        &self.screens
    }

    pub fn audio(&self) -> &Arc<AudioRenderer> {
        &self.audio
    }

    /// Asks the iPhone for a keyframe of `screen`, as a decoder that rejected a packet does: at most once a second.
    pub fn keyframe(&self, screen: ScreenKind) {
        self.screens.request_keyframe(screen);
    }

    /// Fades the sound out as long as the music fades in, for a reconnect or a close: the graceful end of the session
    /// waits seconds for the iPhone. The next session's streams play at full volume.
    pub fn fade_out(&self) {
        self.audio.fade_out();
    }

    fn dump(&self, screen: ScreenKind, annex_b: &[u8]) {
        if screen != ScreenKind::Main {
            return;
        }
        if let Some(file) = &self.main_screen_dump {
            use std::io::Write;
            if let Err(error) = file.lock().write_all(annex_b) {
                (self.log)(&format!("video dump: {error}"));
            }
        }
    }

    fn stops_of(&self, stream: &VoiceStream) -> u64 {
        self.stops.lock().get(stream).copied().unwrap_or(0)
    }

    /// Counts the voice in; false when its listener stopped the stream meanwhile, which leaves nothing to start.
    fn voice_started(&self, stream: VoiceStream, audio_type: &str) -> bool {
        let stops = self.stops_of(&stream);
        self.voices.started(stream.clone(), audio_type);
        self.stops_of(&stream) == stops
    }

    fn voice_stopped(&self, stream: VoiceStream) {
        *self.stops.lock().entry(stream.clone()).or_default() += 1;
        self.voices.stopped(&stream);
    }
}

impl MediaSink for CarPlayMediaSink {
    fn on_video_codec(&self, stream_type: i32, codec: VideoCodec) {
        let Some(screen) = screen(stream_type) else {
            return;
        };
        self.codecs.lock().insert(screen, codec);
        self.screens.select_codec(screen, codec);
    }

    fn on_video_config(&self, stream_type: i32, codec_data: &[u8]) {
        let Some(screen) = screen(stream_type) else {
            return;
        };
        let codec = self.codecs.lock().get(&screen).copied().unwrap_or(VideoCodec::H264);
        let parameter_sets = annex_b_parameter_sets(codec_data, codec);
        self.dump(screen, &parameter_sets);
        self.screens.configure(screen, &parameter_sets);
    }

    // CarPlayMediaEngine hands the frames over as Annex B already.
    fn on_video_frame(&self, stream_type: i32, annex_b: Vec<u8>, sender_nanos: u64, _arrival_nanos: u64) {
        if let Some(screen) = screen(stream_type) {
            self.dump(screen, &annex_b);
            self.screens.decode(screen, annex_b, sender_nanos);
        }
    }

    fn set_video_recovery_handler(&self, stream_type: i32, handler: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(screen) = screen(stream_type) {
            self.screens.set_recovery_handler(screen, handler);
        }
    }

    fn set_video_diagnostic_handler(&self, stream_type: i32, handler: Option<Diag>) {
        if let Some(screen) = screen(stream_type) {
            self.screens.set_diagnostic_handler(screen, handler);
        }
    }

    fn on_screen_stream_active(&self, stream_type: i32, active: bool) {
        if let Some(screen) = screen(stream_type) {
            self.screens.active(screen, active);
        }
    }

    fn on_audio_started(&self, id: &AudioStreamId, format: &AudioFormat, _first_sample: u32) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let started = self.voice_started(VoiceStream::Sound(id.clone()), &format.audio_type);
        if started && !self.closed.load(Ordering::SeqCst) {
            self.audio.start(id, format);
        }
        if self.closed.load(Ordering::SeqCst) {
            self.on_audio_stopped(id);
        }
    }

    // RTP timestamps are 32 bits on the wire; the renderer compares them as the Kotlin's signed Int.
    fn on_audio_rtp(&self, id: &AudioStreamId, _format: &AudioFormat, rtp: &[u8], sample: u32) {
        self.audio.push(id, rtp.to_vec(), sample as i32);
    }

    fn on_audio_stopped(&self, id: &AudioStreamId) {
        self.voice_stopped(VoiceStream::Sound(id.clone()));
        self.audio.stop(id);
    }

    // The engine calls this on the downlink thread: a missing device only costs this stream its uplink.
    fn on_microphone_started(&self, id: &AudioStreamId, config: &MicrophoneConfig, uplink: &MicrophoneUplink) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        // Siri listening has its microphone stream alone; counted before a device can fail to open.
        if !self.voice_started(VoiceStream::Microphone(id.clone()), &config.audio_type) {
            return;
        }
        if self.closed.load(Ordering::SeqCst) {
            self.on_microphone_stopped(id);
            return;
        }
        let previous = self.microphones.lock().remove(id);
        if let Some(previous) = previous {
            previous.close();
        }
        let opener = self.microphone.lock().clone();
        let Some(sender) = opener.and_then(|open| open(config, uplink, &self.log)) else {
            return;
        };
        let sender = Arc::new(sender);
        let displaced = {
            let mut microphones = self.microphones.lock();
            if self.closed.load(Ordering::SeqCst) {
                drop(microphones);
                sender.close();
                return;
            }
            microphones.insert(id.clone(), sender.clone())
        };
        if let Some(displaced) = displaced {
            displaced.close();
        }
        sender.start();
        if self.closed.load(Ordering::SeqCst) {
            sender.close();
        }
    }

    fn on_microphone_stopped(&self, id: &AudioStreamId) {
        self.voice_stopped(VoiceStream::Microphone(id.clone()));
        let sender = self.microphones.lock().remove(id);
        if let Some(sender) = sender {
            sender.close();
        }
    }

    /// duckAudio and unduckAudio: the music makes way for a navigation prompt, as long as the prompt lasts.
    fn on_audio_duck(&self, ducked: bool, params: &Dict) {
        let request = duck_request(params, &(self.duck_setting)());
        if ducked {
            self.audio.duck(request.level, request.ramp_millis);
        } else {
            self.audio.unduck(request.ramp_millis);
        }
        let on_ducked = self.on_ducked.lock().clone();
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| on_ducked(ducked))) {
            (self.log)(&format!("duck alert failed: {}", panic_text(panic.as_ref())));
        }
    }
}

impl Closeable for CarPlayMediaSink {
    /// Stops the screens (and their pictures), then the microphones and the sound.
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.screens.close();
        let microphones: Vec<AudioStreamId> = self.microphones.lock().keys().cloned().collect();
        for id in microphones {
            self.on_microphone_stopped(&id);
        }
        self.audio.close();
        self.voices.clear();
    }
}

fn screen(stream_type: i32) -> Option<ScreenKind> {
    match stream_type {
        MAIN_SCREEN => Some(ScreenKind::Main),
        ALT_SCREEN => Some(ScreenKind::Cluster),
        _ => None,
    }
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "panic".to_owned()
    }
}

/// CARS_DUMP_H264 names a file that receives the main screen's Annex B elementary stream exactly as it is handed to
/// the decoder, parameter sets included, for offline checks with ffprobe or ffmpeg.
fn open_main_screen_dump() -> Option<Mutex<std::fs::File>> {
    let path = std::env::var_os("CARS_DUMP_H264")?;
    match std::fs::File::create(&path) {
        Ok(file) => Some(Mutex::new(file)),
        Err(error) => {
            tracing::warn!("cannot create the video dump {}: {error}", path.to_string_lossy());
            None
        }
    }
}

/// A CarPlay screen configuration (`codec_data`: an AVCDecoderConfigurationRecord, avcC, or an HEVC one, hvcC) as the
/// Annex B parameter sets a decoder takes: H.264's first SPS and PPS, HEVC's VPS, SPS and PPS. Empty when it holds
/// none.
pub fn annex_b_parameter_sets(codec_data: &[u8], codec: VideoCodec) -> Vec<u8> {
    match codec {
        VideoCodec::H264 => {
            let (sps, pps) = avc_parameter_sets(codec_data);
            if sps.is_empty() || pps.is_empty() {
                return Vec::new();
            }
            let mut sets = Vec::with_capacity(2 * START_CODE.len() + sps.len() + pps.len());
            sets.extend_from_slice(&START_CODE);
            sets.extend_from_slice(&sps);
            sets.extend_from_slice(&START_CODE);
            sets.extend_from_slice(&pps);
            sets
        }
        VideoCodec::H265 => hevc_codec_specific_data(codec_data),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use cars_airplay::AudioCodecKind;
    use cars_core::net::ScopedAddress;
    use cars_plist::Value;

    use super::*;
    use crate::output::test_support::{RecordingLine, await_true, constant_ten_ms, packet};
    use crate::renderer::test_support::lines;
    use crate::video::nal::fixtures::{avc_frame, avc_parameter_sets, hevc_parameter_sets, read};
    use crate::video::screens::DecoderFactory;
    use crate::{ColorSpace, PcmLine, PixelFormat, VideoDecoder, VideoFrame};

    type Events = Arc<Mutex<Vec<String>>>;

    #[derive(Default)]
    struct RecordingOutput {
        events: Mutex<Vec<String>>,
        frames: Mutex<Vec<(ScreenKind, u32, u32)>>,
    }

    impl RecordingOutput {
        fn events(&self) -> Vec<String> {
            self.events.lock().clone()
        }

        fn frames(&self, screen: ScreenKind) -> usize {
            self.frames.lock().iter().filter(|(kind, _, _)| *kind == screen).count()
        }
    }

    impl VideoOutput for RecordingOutput {
        fn present(&self, screen: ScreenKind, frame: VideoFrame) {
            self.events
                .lock()
                .push(format!("frame {screen:?} {}x{}", frame.width, frame.height));
            self.frames.lock().push((screen, frame.width, frame.height));
        }

        fn active(&self, screen: ScreenKind, active: bool) {
            self.events.lock().push(format!("active {screen:?} {active}"));
        }
    }

    struct FakeDecoder {
        has_reference: bool,
        events: Events,
    }

    impl VideoDecoder for FakeDecoder {
        fn configure(&mut self, _codec: VideoCodec, parameter_sets: &[u8]) -> Result<(), MediaError> {
            self.events
                .lock()
                .push(format!("configure {}", parameter_sets.starts_with(&START_CODE)));
            Ok(())
        }

        fn decode(&mut self, annex_b: &[u8]) -> Result<Vec<VideoFrame>, MediaError> {
            match annex_b.get(4).map(|header| header & 31) {
                Some(5) => self.has_reference = true,
                Some(1) if self.has_reference => {}
                _ => return Err(MediaError::Decode("rejected".to_owned())),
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

    impl Drop for FakeDecoder {
        fn drop(&mut self) {
            self.events.lock().push("decoder closed".to_owned());
        }
    }

    const IDR: [u8; 6] = [0, 0, 0, 1, 0x65, 0x88];
    const P: [u8; 6] = [0, 0, 0, 1, 0x41, 0x9a];

    fn silent_renderer() -> Arc<AudioRenderer> {
        Arc::new(AudioRenderer::new(
            Arc::new(|_: &str| {}),
            lines(|_, _, _| Arc::new(RecordingLine::default()) as Arc<dyn PcmLine>),
        ))
    }

    fn fake_factory(events: &Events) -> DecoderFactory {
        let events = events.clone();
        Arc::new(move |_codec, _log| {
            Ok(Box::new(FakeDecoder {
                has_reference: false,
                events: events.clone(),
            }) as Box<dyn VideoDecoder>)
        })
    }

    struct Rig {
        output: Arc<RecordingOutput>,
        sink: Arc<CarPlayMediaSink>,
        events: Events,
    }

    fn rig_with(factory: Option<DecoderFactory>, audio: Arc<AudioRenderer>, log: Diag) -> Rig {
        let output = Arc::new(RecordingOutput::default());
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let kinds = [ScreenKind::Main, ScreenKind::Cluster];
        let video = output.clone() as Arc<dyn VideoOutput>;
        let screens = match factory {
            Some(factory) => ScreenDecoders::with_factory(video, &kinds, factory, log.clone()),
            None => ScreenDecoders::new(video, &kinds, log.clone(), Arc::new(|| false)),
        }
        .unwrap();
        Rig {
            output,
            sink: Arc::new(CarPlayMediaSink::with_parts(screens, audio, log)),
            events,
        }
    }

    fn fake_rig() -> Rig {
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let mut rig = rig_with(Some(fake_factory(&events)), silent_renderer(), Arc::new(|_: &str| {}));
        rig.events = events;
        rig
    }

    fn real_rig() -> Rig {
        rig_with(None, silent_renderer(), Arc::new(|_: &str| {}))
    }

    fn counting() -> (Arc<AtomicUsize>, Arc<dyn Fn() + Send + Sync>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        (
            count,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn the_h264_fixtures_reach_the_video_output() {
        let rig = real_rig();
        rig.sink.on_screen_stream_active(110, true);
        rig.sink.on_video_codec(110, VideoCodec::H264);
        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        for index in 0..3 {
            rig.sink.on_video_frame(110, avc_frame(index), 0, 0);
        }
        await_true("three pictures", || rig.output.frames(ScreenKind::Main) == 3);
        assert!(
            rig.output
                .frames
                .lock()
                .iter()
                .all(|frame| *frame == (ScreenKind::Main, 320, 240))
        );
        rig.sink.close();
    }

    #[test]
    fn a_configuration_is_annex_b_before_the_decoder_sees_it() {
        assert_eq!(
            annex_b_parameter_sets(&read("h264/avcC.bin"), VideoCodec::H264),
            avc_parameter_sets()
        );
        assert!(annex_b_parameter_sets(&read("hevc/hvcC.bin"), VideoCodec::H265).starts_with(&hevc_parameter_sets()));
        assert!(annex_b_parameter_sets(&[1, 2, 3], VideoCodec::H264).is_empty());
        assert!(annex_b_parameter_sets(&[1, 2, 3], VideoCodec::H265).is_empty());

        let rig = fake_rig();
        rig.sink.on_video_codec(110, VideoCodec::H264);
        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        rig.sink.on_video_frame(110, IDR.to_vec(), 0, 0);
        await_true("a picture", || rig.output.frames(ScreenKind::Main) == 1);
        assert!(rig.events.lock().contains(&"configure true".to_owned()));
        rig.sink.close();
    }

    #[test]
    fn streams_of_other_types_are_ignored() {
        let rig = fake_rig();
        rig.sink.on_screen_stream_active(112, true);
        rig.sink.on_video_codec(112, VideoCodec::H264);
        rig.sink.on_video_config(112, &read("h264/avcC.bin"));
        rig.sink.on_video_frame(112, IDR.to_vec(), 0, 0);
        std::thread::sleep(Duration::from_millis(100));
        assert!(rig.output.events().is_empty());
        rig.sink.close();
    }

    #[test]
    fn recovery_handler_that_ends_the_stream_does_not_free_the_decoder_mid_decode() {
        let rig = fake_rig();
        let sink = Arc::downgrade(&rig.sink);
        let (done, handler_done) = crossbeam_channel::bounded::<std::thread::ThreadId>(1);
        rig.sink.set_video_recovery_handler(
            110,
            Some(Arc::new(move || {
                if let Some(sink) = sink.upgrade() {
                    // What a failed forceKeyFrame send does: the session closes and stops the stream.
                    sink.on_screen_stream_active(110, false);
                }
                let _ = done.try_send(std::thread::current().id());
            })),
        );
        rig.sink.on_video_codec(110, VideoCodec::H264);
        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        rig.sink
            .on_video_frame(110, vec![0, 0, 0, 1, 0x61, 0, 0, 0, 3, 0x7f, 1], 0, 0);
        let thread = handler_done
            .recv_timeout(Duration::from_secs(5))
            .expect("recovery was never requested");
        assert_ne!(
            thread,
            std::thread::current().id(),
            "recovery ran on the calling thread"
        );
        rig.sink.on_video_frame(110, IDR.to_vec(), 0, 0);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(rig.output.frames(ScreenKind::Main), 0);
        rig.sink.close();
    }

    #[test]
    fn the_same_configuration_again_keeps_the_decoder() {
        let rig = real_rig();
        let (asked, handler) = counting();
        rig.sink.set_video_recovery_handler(110, Some(handler));
        rig.sink.on_video_codec(110, VideoCodec::H264);
        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        rig.sink.on_video_frame(110, avc_frame(0), 0, 0);

        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        rig.sink.on_video_frame(110, avc_frame(1), 0, 0);
        await_true("two pictures", || rig.output.frames(ScreenKind::Main) == 2);
        rig.sink.close();

        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_altscreen_stream_set_up_is_reported_once_at_its_first_picture() {
        let rig = fake_rig();
        let (reported, handler) = counting();
        rig.sink.screens().set_on_cluster_stream(Some(handler));
        rig.sink.on_video_codec(111, VideoCodec::H264);
        rig.sink.on_video_config(111, &read("h264/avcC.bin"));

        rig.sink.on_video_frame(111, IDR.to_vec(), 0, 0);
        await_true("a picture", || rig.output.frames(ScreenKind::Cluster) == 1);
        rig.sink.on_screen_stream_active(111, true);
        rig.sink.on_video_frame(111, P.to_vec(), 0, 0);
        rig.sink.on_video_frame(111, P.to_vec(), 0, 0);
        await_true("three pictures", || rig.output.frames(ScreenKind::Cluster) == 3);
        assert_eq!(reported.load(Ordering::SeqCst), 1);

        rig.sink.on_screen_stream_active(111, true);
        rig.sink.on_video_frame(111, P.to_vec(), 0, 0);
        await_true("four pictures", || rig.output.frames(ScreenKind::Cluster) == 4);
        assert_eq!(reported.load(Ordering::SeqCst), 2);
        rig.sink.close();
    }

    #[test]
    fn the_output_sees_the_stream_and_its_pictures_and_no_picture_after_the_stop() {
        let rig = real_rig();
        rig.sink.on_screen_stream_active(110, true);
        rig.sink.on_video_codec(110, VideoCodec::H264);
        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        rig.sink.on_video_frame(110, avc_frame(0), 0, 0);
        rig.sink.on_video_frame(110, avc_frame(1), 0, 0);
        await_true("pictures", || rig.output.frames(ScreenKind::Main) == 2);
        rig.sink.on_screen_stream_active(110, false);
        rig.sink.on_video_frame(110, avc_frame(1), 0, 0);
        std::thread::sleep(Duration::from_millis(100));
        rig.sink.close();

        let events = rig.output.events();
        assert_eq!(events.first().map(String::as_str), Some("active Main true"));
        assert!(
            events.iter().any(|event| event.starts_with("frame Main ")),
            "{events:?}"
        );
        assert_eq!(
            events.last().map(String::as_str),
            Some("active Main false"),
            "{events:?}"
        );
        assert_eq!(events.iter().filter(|event| *event == "active Main false").count(), 1);
    }

    #[test]
    fn a_keyframe_request_reaches_the_main_screens_recovery_handler_once_a_second() {
        let rig = fake_rig();
        let (asked, handler) = counting();
        rig.sink.set_video_recovery_handler(110, Some(handler));
        rig.sink.keyframe(ScreenKind::Main);
        await_true("a request", || asked.load(Ordering::SeqCst) == 1);
        rig.sink.keyframe(ScreenKind::Main);
        rig.sink.keyframe(ScreenKind::Main);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        rig.sink.close();
    }

    #[test]
    fn a_prompt_ducks_the_music_to_the_level_set() {
        let line = Arc::new(RecordingLine::default());
        let clock = Arc::new(AtomicI64::new(1));
        let reader = clock.clone();
        let handed = line.clone();
        let renderer = Arc::new(
            AudioRenderer::new(
                Arc::new(|_: &str| {}),
                lines(move |_, _, _| handed.clone() as Arc<dyn PcmLine>),
            )
            .with_clock(Arc::new(move || reader.load(Ordering::SeqCst)))
            .with_poll_millis(5),
        );
        let rig = rig_with(
            Some(fake_factory(&Events::default())),
            renderer.clone(),
            Arc::new(|_: &str| {}),
        );
        let sink = Arc::into_inner(rig.sink)
            .unwrap()
            .with_duck_setting(Arc::new(|| DuckSetting {
                level: 0.5,
                i_phone_first: false,
            }));
        let media = AudioStreamId {
            stream_type: 102,
            audio_type: "media".to_owned(),
        };
        renderer.start(&media, &AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 2, 96));

        let mut params = Dict::new();
        params.insert("volume".to_owned(), Value::Real(0.1));
        sink.on_audio_duck(true, &params);
        clock.fetch_add(1_000_000_000, Ordering::SeqCst);
        for n in 0..6 {
            let mut rtp = vec![0x80_u8];
            rtp.extend([0; 11]);
            rtp.extend(constant_ten_ms(2));
            renderer.push(&media, rtp, n * 480);
        }
        await_true("playback", || line.size() == 6 * 480 * 2);

        let samples = line.samples();
        assert!(samples.iter().all(|&s| s == 0x0800), "{:?}", {
            let mut distinct = samples.clone();
            distinct.dedup();
            distinct
        });
        sink.close();
    }

    #[test]
    fn a_duck_listener_hears_each_turn_and_its_failure_is_logged() {
        let logs: Events = Arc::new(Mutex::new(Vec::new()));
        let record = logs.clone();
        let rig = rig_with(
            Some(fake_factory(&Events::default())),
            silent_renderer(),
            Arc::new(move |text: &str| record.lock().push(text.to_owned())),
        );
        let heard = Arc::new(Mutex::new(Vec::new()));
        let seen = heard.clone();
        rig.sink.set_on_ducked(Arc::new(move |ducked| {
            seen.lock().push(ducked);
            assert!(ducked, "no unduck alert");
        }));
        rig.sink.on_audio_duck(true, &Dict::new());
        assert!(rig.sink.audio().ducked());
        rig.sink.on_audio_duck(false, &Dict::new());
        assert!(!rig.sink.audio().ducked());
        assert_eq!(*heard.lock(), vec![true, false]);
        assert_eq!(
            logs.lock()
                .iter()
                .filter(|text| *text == "duck alert failed: no unduck alert")
                .count(),
            1,
            "{:?}",
            logs.lock()
        );
        rig.sink.close();
    }

    #[test]
    fn rtp_timestamps_past_i32_max_keep_playing_across_the_wrap() {
        let line = Arc::new(RecordingLine::default());
        let handed = line.clone();
        let renderer = Arc::new(
            AudioRenderer::new(
                Arc::new(|_: &str| {}),
                lines(move |_, _, _| handed.clone() as Arc<dyn PcmLine>),
            )
            .with_poll_millis(5),
        );
        let rig = rig_with(
            Some(fake_factory(&Events::default())),
            renderer.clone(),
            Arc::new(|_: &str| {}),
        );
        let id = AudioStreamId {
            stream_type: 100,
            audio_type: "alert".to_owned(),
        };
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 1, 96);
        format.audio_type = "alert".to_owned();
        let first = u32::MAX - 2 * 480 + 1;
        rig.sink.on_audio_started(&id, &format, first);
        for n in 0..4_u32 {
            let sample = first.wrapping_add(n * 480);
            rig.sink
                .on_audio_rtp(&id, &format, &packet(sample as i32, &constant_ten_ms(1)), sample);
        }
        await_true("playback across the wrap", || line.size() == 4 * 480);
        assert_eq!(renderer.dropped_packets(&id), 0);
        rig.sink.close();
    }

    #[test]
    fn calls_and_siri_turn_the_voice_on_through_sound_and_microphone() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let record = heard.clone();
        let rig = fake_rig();
        let sink = Arc::into_inner(rig.sink)
            .unwrap()
            .with_voice(Arc::new(move |on| record.lock().push(on)));
        let call = AudioStreamId {
            stream_type: 100,
            audio_type: "telephony".to_owned(),
        };
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 16_000, 1, 96);
        format.audio_type = "telephony".to_owned();
        sink.on_audio_started(&call, &format, 0);
        sink.on_microphone_started(&call, &microphone_config("telephony"), &uplink());
        sink.on_audio_stopped(&call);
        assert_eq!(*heard.lock(), vec![true]);
        sink.on_microphone_stopped(&call);
        assert_eq!(*heard.lock(), vec![true, false]);
        sink.close();
    }

    fn microphone_config(audio_type: &str) -> MicrophoneConfig {
        MicrophoneConfig::new(audio_type, 16_000, 1, 96, 20, vec![0; 32])
    }

    fn uplink() -> MicrophoneUplink {
        MicrophoneUplink::new(
            cars_core::net::OsNetStack::shared(),
            ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            7000,
        )
    }

    fn fake_opener(events: &Events) -> MicrophoneOpener {
        let events = events.clone();
        let opened = Arc::new(AtomicUsize::new(0));
        Arc::new(
            move |config: &MicrophoneConfig, _uplink: &MicrophoneUplink, _log: &Diag| {
                let n = opened.fetch_add(1, Ordering::SeqCst) + 1;
                events.lock().push(format!("open {n} {}", config.audio_type));
                let released = Arc::new(AtomicBool::new(false));
                let (capturing, ended, said) = (events.clone(), released.clone(), Arc::new(AtomicBool::new(false)));
                let releasing = events.clone();
                let sender = MicrophoneSender::new(
                    config.clone(),
                    move || {
                        if !said.swap(true, Ordering::SeqCst) {
                            capturing.lock().push(format!("capture {n}"));
                        }
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while !ended.load(Ordering::SeqCst) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        None
                    },
                    |_: &[u8]| Ok(()),
                )
                .with_release(move || {
                    if !released.swap(true, Ordering::SeqCst) {
                        releasing.lock().push(format!("release {n}"));
                    }
                });
                Some(sender)
            },
        )
    }

    #[test]
    fn a_microphone_restarted_closes_the_old_uplink_then_opens_and_starts_the_new() {
        let rig = fake_rig();
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        rig.sink.set_microphone(Some(fake_opener(&events)));
        let siri = AudioStreamId {
            stream_type: 100,
            audio_type: "speechRecognition".to_owned(),
        };
        rig.sink
            .on_microphone_started(&siri, &microphone_config("speechRecognition"), &uplink());
        await_true("first capture", || events.lock().contains(&"capture 1".to_owned()));
        rig.sink
            .on_microphone_started(&siri, &microphone_config("speechRecognition"), &uplink());
        await_true("second capture", || events.lock().contains(&"capture 2".to_owned()));
        rig.sink.on_microphone_stopped(&siri);
        assert_eq!(
            *events.lock(),
            vec![
                "open 1 speechRecognition",
                "capture 1",
                "release 1",
                "open 2 speechRecognition",
                "capture 2",
                "release 2",
            ]
        );
        rig.sink.close();
    }

    #[test]
    fn without_an_opener_a_microphone_stream_has_no_uplink() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let record = heard.clone();
        let rig = fake_rig();
        let sink = Arc::into_inner(rig.sink)
            .unwrap()
            .with_voice(Arc::new(move |on| record.lock().push(on)));
        let siri = AudioStreamId {
            stream_type: 100,
            audio_type: "speechRecognition".to_owned(),
        };
        sink.on_microphone_started(&siri, &microphone_config("speechRecognition"), &uplink());
        assert!(sink.microphones.lock().is_empty());
        assert_eq!(*heard.lock(), vec![true]);
        sink.on_microphone_stopped(&siri);
        assert_eq!(*heard.lock(), vec![true, false]);

        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let opener = fake_opener(&events);
        sink.set_microphone(Some(Arc::new(
            move |config: &MicrophoneConfig, uplink: &MicrophoneUplink, log: &Diag| {
                opener(config, uplink, log);
                None
            },
        )));
        sink.on_microphone_started(&siri, &microphone_config("speechRecognition"), &uplink());
        assert!(sink.microphones.lock().is_empty());
        sink.close();
    }

    #[test]
    fn a_voice_listener_that_stops_the_stream_it_heard_start_leaves_no_renderer_or_uplink() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let slot: Arc<Mutex<Option<std::sync::Weak<CarPlayMediaSink>>>> = Arc::new(Mutex::new(None));
        let call = AudioStreamId {
            stream_type: 100,
            audio_type: "telephony".to_owned(),
        };
        let (record, back, stopping) = (heard.clone(), slot.clone(), call.clone());
        let sink = Arc::new(
            Arc::into_inner(fake_rig().sink)
                .unwrap()
                .with_voice(Arc::new(move |on| {
                    record.lock().push(on);
                    let sink = back.lock().clone().and_then(|sink| sink.upgrade());
                    if on && let Some(sink) = sink {
                        sink.on_audio_stopped(&stopping);
                        sink.on_microphone_stopped(&stopping);
                    }
                })),
        );
        *slot.lock() = Some(Arc::downgrade(&sink));
        let events = Events::default();
        sink.set_microphone(Some(fake_opener(&events)));
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 16_000, 1, 96);
        format.audio_type = "telephony".to_owned();

        sink.on_audio_started(&call, &format, 0);
        assert!(!sink.audio().is_playing(&call));
        sink.on_microphone_started(&call, &microphone_config("telephony"), &uplink());
        assert!(sink.microphones.lock().is_empty());
        assert!(events.lock().is_empty());
        assert_eq!(*heard.lock(), vec![true, false, true, false]);

        sink.on_audio_started(&call, &format, 0);
        assert!(!sink.audio().is_playing(&call));
        *slot.lock() = None;
        sink.on_audio_started(&call, &format, 0);
        assert!(sink.audio().is_playing(&call));
        sink.close();
    }

    struct ClosingLine {
        events: Events,
    }

    impl PcmLine for ClosingLine {
        fn write(&self, _pcm: &[i16]) {}

        fn pending_frames(&self) -> u64 {
            0
        }

        fn played_frames(&self) -> u64 {
            0
        }

        fn flush(&self) {}

        fn close(&self) {
            self.events.lock().push("line closed".to_owned());
        }
    }

    #[test]
    fn close_stops_the_screens_then_the_microphones_then_the_sound() {
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let line_events = events.clone();
        let renderer = Arc::new(
            AudioRenderer::new(
                Arc::new(|_: &str| {}),
                lines(move |_, _, _| {
                    line_events.lock().push("line opened".to_owned());
                    Arc::new(ClosingLine {
                        events: line_events.clone(),
                    }) as Arc<dyn PcmLine>
                }),
            )
            .with_poll_millis(5),
        );
        let rig = rig_with(Some(fake_factory(&events)), renderer, Arc::new(|_: &str| {}));
        rig.sink.set_microphone(Some(fake_opener(&events)));
        rig.sink.on_video_codec(110, VideoCodec::H264);
        rig.sink.on_video_config(110, &read("h264/avcC.bin"));
        rig.sink.on_video_frame(110, IDR.to_vec(), 0, 0);
        await_true("a picture", || rig.output.frames(ScreenKind::Main) == 1);
        let call = AudioStreamId {
            stream_type: 100,
            audio_type: "telephony".to_owned(),
        };
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 16_000, 1, 96);
        format.audio_type = "telephony".to_owned();
        rig.sink.on_audio_started(&call, &format, 0);
        for n in 0..8 {
            rig.sink
                .on_audio_rtp(&call, &format, &packet(n * 160, &[0x10; 320]), (n * 160) as u32);
        }
        rig.sink
            .on_microphone_started(&call, &microphone_config("telephony"), &uplink());
        await_true("the line and the capture", || {
            let events = events.lock();
            events.iter().any(|event| event == "line opened") && events.iter().any(|event| event == "capture 1")
        });
        events.lock().clear();

        rig.sink.close();
        let order: Vec<String> = events
            .lock()
            .iter()
            .filter(|event| ["decoder closed", "release 1", "line closed"].contains(&event.as_str()))
            .cloned()
            .collect();
        assert_eq!(order.first().map(String::as_str), Some("decoder closed"), "{order:?}");
        let release = order.iter().position(|event| event == "release 1");
        let line = order.iter().position(|event| event == "line closed");
        assert!(release.is_some() && line.is_some() && release < line, "{order:?}");
    }

    #[test]
    fn close_during_microphone_open_rejects_the_sender_and_late_starts() {
        let rig = fake_rig();
        let events = Events::default();
        let opener = fake_opener(&events);
        let sink = Arc::downgrade(&rig.sink);
        rig.sink.set_microphone(Some(Arc::new(move |config, uplink, log| {
            let sender = opener(config, uplink, log);
            sink.upgrade().unwrap().close();
            sender
        })));
        let microphone = AudioStreamId {
            stream_type: 100,
            audio_type: "speechRecognition".to_owned(),
        };
        let config = microphone_config("speechRecognition");
        rig.sink.on_microphone_started(&microphone, &config, &uplink());
        rig.sink.on_microphone_started(&microphone, &config, &uplink());

        let music = AudioStreamId {
            stream_type: 100,
            audio_type: "media".to_owned(),
        };
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 1, 96);
        format.audio_type = "media".to_owned();
        rig.sink.on_audio_started(&music, &format, 0);

        assert_eq!(rig.sink.audio.music_stream(), "none");
        assert!(rig.sink.microphones.lock().is_empty());
        assert_eq!(*events.lock(), ["open 1 speechRecognition", "release 1"]);
    }

    #[test]
    fn fade_out_fades_every_stream() {
        let line = Arc::new(RecordingLine::default());
        let handed = line.clone();
        let renderer = Arc::new(
            AudioRenderer::new(
                Arc::new(|_: &str| {}),
                lines(move |_, _, _| handed.clone() as Arc<dyn PcmLine>),
            )
            .with_start_fade(Arc::new(|| crate::volume::StartFade::new(0, 1))),
        );
        let rig = rig_with(Some(fake_factory(&Events::default())), renderer, Arc::new(|_: &str| {}));
        let id = AudioStreamId {
            stream_type: 100,
            audio_type: "alert".to_owned(),
        };
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 1, 96);
        format.audio_type = "alert".to_owned();
        rig.sink.on_audio_started(&id, &format, 0);
        for n in 0..4 {
            rig.sink
                .on_audio_rtp(&id, &format, &packet(n * 480, &constant_ten_ms(1)), (n * 480) as u32);
        }
        await_true("playback", || line.size() == 4 * 480);
        rig.sink.fade_out();
        std::thread::sleep(Duration::from_millis(20));
        rig.sink
            .on_audio_rtp(&id, &format, &packet(4 * 480, &constant_ten_ms(1)), 4 * 480);
        await_true("the faded packet", || line.size() == 5 * 480);
        assert!(line.samples()[4 * 480..].iter().all(|&s| s == 0));
        rig.sink.close();
    }
}
