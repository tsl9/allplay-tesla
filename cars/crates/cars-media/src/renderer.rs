// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/AudioRenderer.kt).

use std::collections::HashMap;
use std::sync::Arc;

use cars_airplay::buffered_audio::BufferedAudioStream;
use cars_airplay::{AudioCodecKind, AudioFormat, AudioStreamId};
use cars_core::{Closeable, Diag};
use parking_lot::Mutex;

use crate::PcmLineFactory;
use crate::buffered_output::BufferedMusicOutput;
use crate::ducking::MediaDucking;
use crate::output::{AudioOutput, Clock, GainSource, MEDIA_AUDIO_TYPE, POLL_MILLIS};
use crate::realtime_output::{RealtimeAudioOutput, StartFadeSource};
use crate::volume::{StartFade, nano_time};

pub type Changed = Arc<dyn Fn() + Send + Sync>;

/// The alternate audio stream (AirPlaySession.STREAM_TYPE_ALT_AUDIO): short sounds, prompts and notifications.
pub const ALT_AUDIO: i32 = 101;

/// Plays CarPlay audio streams, one line per [AudioStreamId]; the mixer mixes the lines.
///
/// [RealtimeAudioOutput] keeps latency low for ordinary music, calls, Siri, and navigation prompts. Type 103 uses
/// [BufferedMusicOutput], which preserves prefetched music and follows upstream's start anchor. Each output owns a
/// decoder and a device writer; both share the app's volume and navigation ducking.
///
/// Outputs are started, fed, faded and closed outside the stream table's lock, so `changed` may call back into the
/// renderer from any thread.
pub struct AudioRenderer {
    log: Diag,
    line_factory: Arc<dyn PcmLineFactory>,
    clock: Clock,
    poll_millis: u64,
    volume: GainSource,
    start_fade: StartFadeSource,
    changed: Changed,
    alt_volume: GainSource,
    streams: Mutex<HashMap<AudioStreamId, Arc<dyn AudioOutput>>>,
    ducking: Arc<MediaDucking>,
}

impl AudioRenderer {
    pub fn new(log: Diag, line_factory: Arc<dyn PcmLineFactory>) -> Self {
        Self {
            ducking: Arc::new(MediaDucking::new(log.clone())),
            log,
            line_factory,
            clock: Arc::new(nano_time),
            poll_millis: POLL_MILLIS,
            volume: Arc::new(|| 1.0),
            start_fade: Arc::new(|| StartFade::NONE),
            changed: Arc::new(|| {}),
            alt_volume: Arc::new(|| 1.0),
            streams: Mutex::new(HashMap::new()),
        }
    }

    /// Monotonic signed nanoseconds shared by every output, the ducking and the fades.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_poll_millis(mut self, poll_millis: u64) -> Self {
        self.poll_millis = poll_millis;
        self
    }

    /// The app's volume ([crate::volume::Volume::gain]), read for every block written.
    pub fn with_volume(mut self, volume: GainSource) -> Self {
        self.volume = volume;
        self
    }

    /// How a music stream starts, read as each one starts playing.
    pub fn with_start_fade(mut self, start_fade: StartFadeSource) -> Self {
        self.start_fade = start_fade;
        self
    }

    pub fn with_changed(mut self, changed: Changed) -> Self {
        self.changed = changed;
        self
    }

    /// The alternate stream's own volume (audio.alt.volume) over the app's: notification sounds, prompts and taps.
    pub fn with_alt_volume(mut self, alt_volume: GainSource) -> Self {
        self.alt_volume = alt_volume;
        self
    }

    pub fn start(&self, id: &AudioStreamId, format: &AudioFormat) {
        let previous = self.streams.lock().remove(id);
        if let Some(previous) = previous {
            previous.close();
        }
        self.end_duck(id, "started");
        let supported = (1..=2).contains(&format.channels) && format.sample_rate > 0;
        if !supported {
            (self.log)(&format!(
                "audio {}: {} with {} channels at {} Hz is not supported; dropped",
                id.audio_type,
                codec_name(format.codec),
                format.channels,
                format.sample_rate
            ));
            return;
        }
        let output: Arc<dyn AudioOutput> = if id.stream_type == BufferedAudioStream::STREAM_TYPE {
            Arc::new(BufferedMusicOutput::new(
                format.clone(),
                self.line_factory.clone(),
                self.clock.clone(),
                self.volume.clone(),
                self.ducking.clone(),
                self.log.clone(),
                self.changed.clone(),
            ))
        } else {
            let gain: GainSource = if id.stream_type == ALT_AUDIO {
                let volume = self.volume.clone();
                let alt_volume = self.alt_volume.clone();
                Arc::new(move || volume() * alt_volume())
            } else {
                self.volume.clone()
            };
            Arc::new(RealtimeAudioOutput::new(
                id.clone(),
                format.clone(),
                self.log.clone(),
                self.line_factory.clone(),
                self.clock.clone(),
                self.poll_millis,
                gain,
                self.start_fade.clone(),
                self.ducking.clone(),
                self.changed.clone(),
            ))
        };
        let displaced = self.streams.lock().insert(id.clone(), output.clone());
        if let Some(displaced) = displaced {
            displaced.close();
        }
        output.start();
        (self.changed)();
    }

    pub fn push(&self, id: &AudioStreamId, rtp: Vec<u8>, sample: i32) {
        let output = self.streams.lock().get(id).cloned();
        if let Some(output) = output {
            output.push(rtp, sample);
        }
    }

    /// Fades every playing stream out as long as the music fades in (audio.start.fade.ms), for a reconnect or a close
    /// that ends the session gracefully, which takes seconds. Streams started afterwards play at full volume.
    pub fn fade_out(&self) {
        self.fade_out_over((self.start_fade)().fade_millis);
    }

    pub fn fade_out_over(&self, duration_millis: i64) {
        let now = (self.clock)();
        let duration_ns = duration_millis.saturating_mul(1_000_000);
        for output in self.outputs() {
            output.fade_out(now, duration_ns);
        }
    }

    /// duckAudio: lowers the media streams to `level` over `ramp_millis` while a navigation prompt plays; the prompt,
    /// calls and Siri keep their volume. A media stream that starts or stops meanwhile ends the duck, so no music
    /// starts ducked.
    pub fn duck(&self, level: f32, ramp_millis: i64) {
        self.ducking
            .duck(level, ramp_millis.saturating_mul(1_000_000), (self.clock)());
        (self.log)(&format!("audio media: ducked to {level:?} over {ramp_millis} ms"));
    }

    /// unduckAudio: the media streams back to full volume over `ramp_millis`.
    pub fn unduck(&self, ramp_millis: i64) {
        self.ducking
            .unduck(ramp_millis.saturating_mul(1_000_000), (self.clock)());
        (self.log)(&format!("audio media: unducked over {ramp_millis} ms"));
    }

    pub fn ducked(&self) -> bool {
        self.ducking.ducked()
    }

    fn end_duck(&self, id: &AudioStreamId, what: &str) {
        if id.audio_type == MEDIA_AUDIO_TYPE && self.ducking.reset() {
            (self.log)(&format!("audio media: stream {what} while ducked; back to full volume"));
        }
    }

    pub fn stop(&self, id: &AudioStreamId) {
        let output = self.streams.lock().remove(id);
        if let Some(output) = output {
            output.close();
        }
        self.end_duck(id, "stopped");
        (self.changed)();
    }

    /// Actual music output, independent of the mode requested for the next connection.
    pub fn music_stream(&self) -> &'static str {
        let streams = self.streams.lock();
        let mut ids = streams
            .iter()
            .filter(|(id, output)| id.audio_type == MEDIA_AUDIO_TYPE && output.active())
            .map(|(id, _)| id.stream_type)
            .peekable();
        if ids.peek().is_none() {
            "none"
        } else if ids.any(|stream_type| stream_type == BufferedAudioStream::STREAM_TYPE) {
            "buffered"
        } else {
            "standard"
        }
    }

    pub fn is_playing(&self, id: &AudioStreamId) -> bool {
        self.streams.lock().contains_key(id)
    }

    /// Packets `id` refused as older than its playhead or because its queue was full.
    pub fn dropped_packets(&self, id: &AudioStreamId) -> i32 {
        let output = self.streams.lock().get(id).cloned();
        output.map_or(0, |output| output.dropped())
    }

    fn outputs(&self) -> Vec<Arc<dyn AudioOutput>> {
        self.streams.lock().values().cloned().collect()
    }
}

impl Closeable for AudioRenderer {
    fn close(&self) {
        let ids: Vec<AudioStreamId> = self.streams.lock().keys().cloned().collect();
        for id in ids {
            self.stop(&id);
        }
    }
}

fn codec_name(codec: AudioCodecKind) -> &'static str {
    match codec {
        AudioCodecKind::AacLc => "AAC_LC",
        AudioCodecKind::Opus => "OPUS",
        AudioCodecKind::Lpcm => "LPCM",
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use crate::{MediaError, PcmLine, PcmLineFactory};

    pub(crate) struct Lines<F>(pub(crate) F);

    impl<F: Fn(u32, u16, u32) -> Arc<dyn PcmLine> + Send + Sync> PcmLineFactory for Lines<F> {
        fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
            Ok((self.0)(sample_rate, channels, buffer_millis))
        }
    }

    pub(crate) fn lines(
        open: impl Fn(u32, u16, u32) -> Arc<dyn PcmLine> + Send + Sync + 'static,
    ) -> Arc<dyn PcmLineFactory> {
        Arc::new(Lines(open))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::time::Duration;

    use cars_airplay::AudioCodecKind;
    use crossbeam_channel::bounded;

    use super::test_support::lines;
    use super::*;
    use crate::PcmLine;
    use crate::output::test_support::{RecordingLine, await_true, constant_ten_ms, packet};
    use crate::pcm_decoders::AacPcmDecoder;
    use crate::{MediaError, PcmDecoder};

    const MS: i64 = 1_000_000;

    /// ADTS frames from FFmpeg's AAC encoder (96 kb/s) of a 440 Hz sine, as in pcm_decoders' tests.
    const AAC_44100_STEREO: &[&str] = &[
        "fff1508014bffcde02004c61766336332e32342e3130300042589fffffffe000055b311c2f0419af555c71f522ee4924968dcb492222033b3b3d3aafe1fb504848495cd2532348cec0c6c18181818181818d83030303220606366c181912206366c181819122446cd9b06448914b29b372cb2c008402b084215ad4054405484056a8420ad6b084215ad484056b08420ad4056a8420ad4056b084215ad4400007c1f2000007",
        "fff150800d1ffc2149eefffff456608e03658921afa9c69c6bfbbae1ae3561bfc49cbd618ccd2c5d5f9e0cd2aa07ce263fce7ea7f39fa9fcdea202230088f388bc07eecd9e11fd0df7789d04eb8ff094bfac678b9e89e2fa5084c413041ac107c00130000741d0e0",
        "fff15080139ffc217c4ffffffff000024ed4c3250c81073dfa7d74a58b5dac2492e4922490146e5e61fd2facffa7b87f4bc6368c1207768ac7c2f9afeb6ce870ec2d3e4f261209d38e38b327dfdf41fe3e1b4fbfbe83fc7c369f7f784ff1f0d8f7f72793f8997c43c24a05308c004a0065f114c265c03099700c265c030997018b0997c462c24a004a004a0065c02665c057092800003e0f90000038",
        "fff15080105ffc211c4ffffffff00002148963240d01cdbf6fe1d7fb5deb5d092ee4924492240fa51420e68c996c6ed780a28a28a28a28a28a28a362289b0d9b23b363f944f86b35ebd736bd7af5ebd7af5ebd7af5835eb986bd7af58d7af5ebd7af5b5ebd7af5ebd7af580d7af5ebd7335ebd7af5eb9ebd7ad30000f83e400000e0",
        "fff15080105ffc211c4ffffffff000021887642b8941cc67ff59ffbaf5ad6ae0b972449244883e53ce6293d5704a84685fa64f3cf3cf3cf3cf3cf3cf3cf3cea02750501f2e657cbe5c47cb8c517ca28a288800228800228a220228a28a2211451451445145145145145a806ad50d41ab56ad5ab5421001ab542b00001f07c800001c",
        "fff1508012bffc211c4ffffffff000021d8962679381c5faffb38ffcaf56bbb5b4649249244903b3b4930694df96b3ef741f10926926926926919d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9dbe5c40f94e07ca7501cd3ce04f3cea0279e75013cf3cf3813cf3cf3ce279e79e79e73cf3cf3cf3cf3ce700002751d40013cf3cf3ce713cf3cf3cf3ce001f07c800001c",
    ];

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    }

    fn aac_units() -> Vec<Vec<u8>> {
        AAC_44100_STEREO.iter().map(|frame| hex(frame)[7..].to_vec()).collect()
    }

    fn id(stream_type: i32, audio_type: &str) -> AudioStreamId {
        AudioStreamId {
            stream_type,
            audio_type: audio_type.to_owned(),
        }
    }

    fn format(
        codec: AudioCodecKind,
        sample_rate: u32,
        channels: u16,
        payload_type: i32,
        audio_type: &str,
    ) -> AudioFormat {
        let mut format = AudioFormat::new(codec, sample_rate, channels, payload_type);
        format.audio_type = audio_type.to_owned();
        format
    }

    fn lpcm(sample_rate: u32, channels: u16, audio_type: &str) -> AudioFormat {
        format(AudioCodecKind::Lpcm, sample_rate, channels, 96, audio_type)
    }

    fn logs() -> (Arc<Mutex<Vec<String>>>, Diag) {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        (logs, Arc::new(move |text: &str| sink.lock().push(text.to_owned())))
    }

    fn manual_clock() -> (Arc<AtomicI64>, Clock) {
        let clock = Arc::new(AtomicI64::new(1));
        let reader = clock.clone();
        (clock, Arc::new(move || reader.load(Ordering::SeqCst)))
    }

    fn one_line(line: &Arc<RecordingLine>) -> Arc<dyn PcmLineFactory> {
        let line = line.clone();
        lines(move |_, _, _| line.clone() as Arc<dyn PcmLine>)
    }

    type ByChannels = Arc<Mutex<HashMap<u16, Arc<RecordingLine>>>>;

    fn line_per_channels() -> (ByChannels, Arc<dyn PcmLineFactory>) {
        let made: ByChannels = Arc::new(Mutex::new(HashMap::new()));
        let record = made.clone();
        let factory = lines(move |_, channels, _| {
            let line = Arc::new(RecordingLine::default());
            record.lock().insert(channels, line.clone());
            line as Arc<dyn PcmLine>
        });
        (made, factory)
    }

    fn size_of(lines: &ByChannels, channels: u16) -> usize {
        lines.lock().get(&channels).map_or(0, |line| line.size())
    }

    fn samples_of(lines: &ByChannels, channels: u16) -> Vec<i16> {
        lines
            .lock()
            .get(&channels)
            .map(|line| line.samples())
            .unwrap_or_default()
    }

    fn push_ten_ms(renderer: &AudioRenderer, id: &AudioStreamId, channels: usize, from: i32, count: i32) {
        for at in from..from + count {
            renderer.push(id, packet(at * 480, &constant_ten_ms(channels)), at * 480);
        }
    }

    // Not ported: "a call stream feeds its echo reference with what it writes" (echo cancellation is left out).
    #[test]
    fn undecodable_stream_is_dropped_without_throwing() {
        let (logs, log) = logs();
        let renderer = AudioRenderer::new(
            log,
            lines(|_, _, _| Arc::new(RecordingLine::default()) as Arc<dyn PcmLine>),
        );
        let id = id(101, "media");
        renderer.start(&id, &format(AudioCodecKind::Opus, 48_000, 6, 96, "media"));
        renderer.push(&id, packet(0, &[0; 8]), 0);
        renderer.stop(&id);
        assert_eq!(logs.lock().len(), 1, "{:?}", logs.lock());
        assert_eq!(
            logs.lock()[0],
            "audio media: OPUS with 6 channels at 48000 Hz is not supported; dropped"
        );
        renderer.close();
    }

    #[test]
    fn a_stream_without_a_rate_is_dropped() {
        let (logs, log) = logs();
        let renderer = AudioRenderer::new(
            log,
            lines(|_, _, _| Arc::new(RecordingLine::default()) as Arc<dyn PcmLine>),
        );
        let id = id(100, "alert");
        renderer.start(&id, &lpcm(0, 2, "alert"));
        renderer.start(&id, &lpcm(48_000, 0, "alert"));
        assert_eq!(renderer.music_stream(), "none");
        assert_eq!(logs.lock().len(), 2);
        renderer.close();
    }

    // symphonia reads 64 bytes of 0xff as an END element and decodes them without error, so the corrupt packet here
    // is a channel pair element whose ics_info sets the reserved bit.
    #[test]
    fn a_corrupt_packet_between_good_ones_costs_only_its_own_audio() {
        let units = aac_units();
        assert_eq!(units.len(), 6);
        let mut corrupt = vec![0x20_u8];
        corrupt.extend([0xff; 63]);
        let mut decoder = AacPcmDecoder::new(44_100, 2).unwrap();
        assert!(matches!(decoder.decode(&corrupt), Err(MediaError::Decode(_))));

        let line = Arc::new(RecordingLine::default());
        let (logs, log) = logs();
        let renderer = AudioRenderer::new(log, one_line(&line));
        let id = id(101, "media");
        renderer.start(&id, &format(AudioCodecKind::AacLc, 44_100, 2, 96, "media"));
        let mut packets: Vec<Vec<u8>> = units[..3].to_vec();
        packets.push(corrupt);
        packets.extend(units[3..].iter().cloned());
        for (index, payload) in packets.iter().enumerate() {
            let sample = index as i32 * 1024;
            renderer.push(&id, packet(sample, payload), sample);
        }

        await_true("audio after the corrupt packet", || line.size() == 6 * 1024 * 2);
        await_true("the decode error noted", || {
            logs.lock().iter().any(|text| text.contains("decode errors"))
        });
        assert!(!logs.lock().iter().any(|text| text.contains("stopped")));
        renderer.close();
    }

    #[test]
    fn the_alternate_volume_lowers_stream_101_and_leaves_the_music() {
        let (made, factory) = line_per_channels();
        let renderer = AudioRenderer::new(no_log(), factory)
            .with_poll_millis(5)
            .with_alt_volume(Arc::new(|| 0.5));
        let media = id(102, "media");
        let alt = id(101, "default");
        renderer.start(&media, &lpcm(48_000, 2, "media"));
        renderer.start(&alt, &lpcm(48_000, 1, "default"));

        push_ten_ms(&renderer, &media, 2, 0, 6);
        push_ten_ms(&renderer, &alt, 1, 0, 4);
        await_true("playback", || {
            size_of(&made, 2) == 6 * 480 * 2 && size_of(&made, 1) == 4 * 480
        });

        assert!(samples_of(&made, 2).iter().all(|&s| s == 0x1000));
        assert!(samples_of(&made, 1).iter().all(|&s| s == 0x0800));
        renderer.close();
    }

    fn no_log() -> Diag {
        Arc::new(|_: &str| {})
    }

    #[test]
    fn a_duck_lowers_the_media_streams_only() {
        let (made, factory) = line_per_channels();
        let (clock, reader) = manual_clock();
        let renderer = AudioRenderer::new(no_log(), factory)
            .with_clock(reader)
            .with_poll_millis(5);
        let media = id(102, "media");
        let prompt = id(101, "alert");
        renderer.start(&media, &lpcm(48_000, 2, "media"));
        renderer.start(&prompt, &lpcm(48_000, 1, "alert"));

        renderer.duck(0.5, 20);
        clock.fetch_add(100 * MS, Ordering::SeqCst);
        push_ten_ms(&renderer, &media, 2, 0, 6);
        push_ten_ms(&renderer, &prompt, 1, 0, 4);
        await_true("playback", || {
            size_of(&made, 2) == 6 * 480 * 2 && size_of(&made, 1) == 4 * 480
        });

        assert!(samples_of(&made, 2).iter().all(|&s| s == 0x0800));
        assert!(samples_of(&made, 1).iter().all(|&s| s == 0x1000));
        renderer.close();
    }

    #[test]
    fn an_unduck_brings_the_media_back_to_full_volume() {
        let line = Arc::new(RecordingLine::default());
        let (clock, reader) = manual_clock();
        let renderer = AudioRenderer::new(no_log(), one_line(&line))
            .with_clock(reader)
            .with_poll_millis(5);
        let media = id(102, "media");
        renderer.start(&media, &lpcm(48_000, 2, "media"));
        renderer.duck(0.5, 20);

        renderer.unduck(20);
        clock.fetch_add(100 * MS, Ordering::SeqCst);
        push_ten_ms(&renderer, &media, 2, 0, 6);
        await_true("playback", || line.size() == 6 * 480 * 2);

        assert!(line.samples().iter().all(|&s| s == 0x1000));
        renderer.close();
    }

    #[test]
    fn a_media_stream_started_while_ducked_plays_at_full_volume() {
        let line = Arc::new(RecordingLine::default());
        let (clock, reader) = manual_clock();
        let (logs, log) = logs();
        let renderer = AudioRenderer::new(log, one_line(&line))
            .with_clock(reader)
            .with_poll_millis(5);
        let media = id(102, "media");
        renderer.duck(0.5, 20);
        clock.fetch_add(100 * MS, Ordering::SeqCst);

        renderer.start(&media, &lpcm(48_000, 2, "media"));
        push_ten_ms(&renderer, &media, 2, 0, 6);
        await_true("playback", || line.size() == 6 * 480 * 2);

        assert!(line.samples().iter().all(|&s| s == 0x1000));
        assert!(
            logs.lock().iter().any(|text| text.contains("full volume")),
            "{:?}",
            logs.lock()
        );
        assert!(
            logs.lock()
                .iter()
                .any(|text| text == "audio media: ducked to 0.5 over 20 ms")
        );
        renderer.close();
    }

    #[test]
    fn a_media_stream_stopped_while_ducked_ends_the_duck() {
        let renderer = AudioRenderer::new(
            no_log(),
            lines(|_, _, _| Arc::new(RecordingLine::default()) as Arc<dyn PcmLine>),
        );
        let media = id(102, "media");
        let prompt = id(101, "alert");
        renderer.start(&media, &lpcm(48_000, 2, "media"));
        renderer.start(&prompt, &lpcm(48_000, 1, "alert"));
        renderer.duck(0.5, 20);

        renderer.stop(&prompt);
        assert!(renderer.ducked(), "the prompt's own stream ending leaves the duck");
        renderer.stop(&media);

        assert!(!renderer.ducked());
        renderer.close();
    }

    #[test]
    fn late_packet_older_than_playhead_dropped() {
        let line = Arc::new(RecordingLine::default());
        let renderer = AudioRenderer::new(no_log(), one_line(&line));
        let id = id(101, "media");
        renderer.start(&id, &lpcm(44_100, 2, "media"));
        let body = [0_u8; 8];
        renderer.push(&id, packet(0, &body), 0);
        renderer.push(&id, packet(4800, &body), 4800);
        renderer.push(&id, packet(960, &body), 960);
        assert_eq!(renderer.dropped_packets(&id), 1);
        renderer.close();
        assert!(line.is_closed());
    }

    #[test]
    fn playback_starts_after_the_jitter_buffer_fills() {
        let line = Arc::new(RecordingLine::default());
        let renderer = AudioRenderer::new(no_log(), one_line(&line));
        let id = id(100, "alert");
        renderer.start(&id, &lpcm(48_000, 2, "alert"));
        let ten_ms = [0_u8; 480 * 4];
        for at in 0..3 {
            renderer.push(&id, packet(at * 480, &ten_ms), at * 480);
        }
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(line.size(), 0);
        renderer.push(&id, packet(3 * 480, &ten_ms), 3 * 480);
        await_true("playback", || line.size() == 4 * 480 * 2);
        renderer.stop(&id);
        assert!(line.is_closed());
    }

    fn alert_renderer(line: &Arc<RecordingLine>, clock: Clock, log: Diag) -> AudioRenderer {
        AudioRenderer::new(log, one_line(line))
            .with_clock(clock)
            .with_poll_millis(5)
    }

    #[test]
    fn starved_line_rebuffers_before_writing_again() {
        let line = Arc::new(RecordingLine::default());
        let (clock, reader) = manual_clock();
        let (logs, log) = logs();
        let renderer = alert_renderer(&line, reader, log);
        let alert = id(100, "alert");
        let ten_ms = [0_u8; 480 * 4];
        renderer.start(&alert, &lpcm(48_000, 2, "alert"));
        for at in 0..4 {
            renderer.push(&alert, packet(at * 480, &ten_ms), at * 480);
        }
        await_true("first playback", || line.size() == 4 * 480 * 2);
        clock.fetch_add(1_000 * MS, Ordering::SeqCst);
        renderer.push(&alert, packet(4 * 480, &ten_ms), 4 * 480);
        await_true("underrun noticed", || {
            logs.lock().iter().any(|text| text.contains("underrun"))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(line.size(), 4 * 480 * 2);
        for at in 5..8 {
            renderer.push(&alert, packet(at * 480, &ten_ms), at * 480);
        }
        await_true("playback after rebuffer", || line.size() == 8 * 480 * 2);
        renderer.close();
    }

    struct GatedLines {
        opened: crossbeam_channel::Receiver<()>,
        line: Arc<RecordingLine>,
    }

    impl PcmLineFactory for GatedLines {
        fn open(&self, _: u32, _: u16, _: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
            let _ = self.opened.recv_timeout(Duration::from_secs(5));
            Ok(self.line.clone())
        }
    }

    #[test]
    fn burst_far_beyond_the_target_sheds_the_oldest_audio() {
        let line = Arc::new(RecordingLine::default());
        let (_clock, reader) = manual_clock();
        let (logs, log) = logs();
        let (open, opened) = bounded::<()>(1);
        let renderer = AudioRenderer::new(
            log,
            Arc::new(GatedLines {
                opened,
                line: line.clone(),
            }),
        )
        .with_clock(reader)
        .with_poll_millis(5);
        let alert = id(100, "alert");
        let ten_ms = [0_u8; 480 * 4];
        renderer.start(&alert, &lpcm(48_000, 2, "alert"));
        for at in 0..200 {
            renderer.push(&alert, packet(at * 480, &ten_ms), at * 480);
        }
        let dropped = renderer.dropped_packets(&alert);
        assert!((90..=110).contains(&dropped), "dropped {dropped}");
        assert!(logs.lock().iter().any(|text| text.contains("shed")));
        open.send(()).unwrap();
        let expected = (200 - dropped as usize) * 480 * 2;
        await_true("newest audio played", || line.size() == expected);
        renderer.close();
    }

    #[test]
    fn a_faded_stream_writes_silence() {
        let line = Arc::new(RecordingLine::default());
        let renderer = AudioRenderer::new(no_log(), one_line(&line));
        let id = id(100, "alert");
        renderer.start(&id, &format(AudioCodecKind::Lpcm, 48_000, 1, 100, "alert"));
        push_ten_ms(&renderer, &id, 1, 0, 4);
        await_true("playback", || line.size() == 4 * 480);

        renderer.fade_out_over(1);
        std::thread::sleep(Duration::from_millis(20));
        push_ten_ms(&renderer, &id, 1, 4, 1);
        await_true("the faded packet", || line.size() == 5 * 480);

        assert!(line.samples()[4 * 480..].iter().all(|&s| s == 0));
        renderer.stop(&id);
    }

    #[test]
    fn a_fade_out_lasts_as_long_as_the_musics_fade_in() {
        let line = Arc::new(RecordingLine::default());
        let (clock, reader) = manual_clock();
        let renderer = AudioRenderer::new(no_log(), one_line(&line))
            .with_clock(reader)
            .with_poll_millis(5)
            .with_start_fade(Arc::new(|| StartFade::new(1000, 100)));
        let id = id(100, "alert");
        renderer.start(&id, &lpcm(48_000, 1, "alert"));
        push_ten_ms(&renderer, &id, 1, 0, 4);
        await_true("playback", || line.size() == 4 * 480);

        renderer.fade_out();
        clock.fetch_add(50 * MS, Ordering::SeqCst);
        push_ten_ms(&renderer, &id, 1, 4, 4);
        await_true("the packets half way through the fade", || line.size() == 8 * 480);

        let faded = line.samples()[4 * 480..].to_vec();
        assert!(faded.iter().all(|&s| (0x07f0..=0x0810).contains(&s)), "{faded:?}");
        renderer.close();
    }

    #[test]
    fn the_apps_volume_scales_what_a_stream_writes() {
        let line = Arc::new(RecordingLine::default());
        let renderer = AudioRenderer::new(no_log(), one_line(&line)).with_volume(Arc::new(|| 0.5));
        let id = id(100, "alert");
        renderer.start(&id, &format(AudioCodecKind::Lpcm, 48_000, 1, 100, "alert"));
        push_ten_ms(&renderer, &id, 1, 0, 4);
        await_true("playback", || line.size() == 4 * 480);

        assert!(line.samples().iter().all(|&s| s == 0x0800));
        renderer.stop(&id);
    }

    #[test]
    fn a_media_stream_starts_silent_and_fades_in_a_prompt_at_once() {
        let (made, factory) = line_per_channels();
        let (clock, reader) = manual_clock();
        let (logs, log) = logs();
        let renderer = AudioRenderer::new(log, factory)
            .with_clock(reader)
            .with_poll_millis(5)
            .with_start_fade(Arc::new(|| StartFade::new(100, 50)));
        let media = id(102, "media");
        let prompt = id(101, "alert");
        renderer.start(&media, &lpcm(48_000, 2, "media"));
        renderer.start(&prompt, &lpcm(48_000, 1, "alert"));

        push_ten_ms(&renderer, &media, 2, 0, 6);
        push_ten_ms(&renderer, &prompt, 1, 0, 4);
        await_true("the first music", || {
            size_of(&made, 2) == 6 * 480 * 2 && size_of(&made, 1) == 4 * 480
        });
        clock.fetch_add(200 * MS, Ordering::SeqCst);
        push_ten_ms(&renderer, &media, 2, 6, 6);
        await_true("the music after the fade", || size_of(&made, 2) == 12 * 480 * 2);

        let music = samples_of(&made, 2);
        assert!(music[..6 * 480 * 2].iter().all(|&s| s == 0));
        assert!(music[6 * 480 * 2..].iter().all(|&s| s == 0x1000));
        assert!(samples_of(&made, 1).iter().all(|&s| s == 0x1000));
        assert!(
            logs.lock()
                .iter()
                .any(|text| text.contains("underrun 200 ms after the stream started")),
            "{:?}",
            logs.lock()
        );
        renderer.close();
    }

    #[test]
    fn music_stream_names_the_playing_media_output() {
        let (made, factory) = line_per_channels();
        let renderer = AudioRenderer::new(no_log(), factory);
        let standard = id(102, "media");
        let buffered = id(BufferedAudioStream::STREAM_TYPE, "media");
        let prompt = id(101, "alert");
        assert_eq!(renderer.music_stream(), "none");
        renderer.start(&prompt, &lpcm(48_000, 1, "alert"));
        assert_eq!(renderer.music_stream(), "none");
        renderer.start(&standard, &lpcm(48_000, 2, "media"));
        assert_eq!(renderer.music_stream(), "standard");
        renderer.start(&buffered, &format(AudioCodecKind::Lpcm, 48_000, 2, 103, "media"));
        assert_eq!(renderer.music_stream(), "buffered");
        renderer.stop(&buffered);
        assert_eq!(renderer.music_stream(), "standard");
        renderer.stop(&standard);
        assert_eq!(renderer.music_stream(), "none");
        renderer.close();
        drop(made);
    }

    #[test]
    fn pause_before_the_audible_anchor_discards_the_old_output() {
        let line = Arc::new(RecordingLine::default());
        let renderer = AudioRenderer::new(no_log(), one_line(&line)).with_clock(Arc::new(|| 0));
        let id = id(BufferedAudioStream::STREAM_TYPE, "media");
        renderer.start(&id, &format(AudioCodecKind::Lpcm, 48_000, 2, 103, "media"));
        renderer.push(&id, packet(0, &constant_ten_ms(2)), 0);
        renderer.stop(&id);
        assert_eq!(line.size(), 0);
        assert_eq!(renderer.music_stream(), "none");
        renderer.close();
    }

    #[test]
    fn buffered_output_obeys_volume_ducking_and_fade_without_changing_prompt_state() {
        let (clock, reader) = manual_clock();
        let made: Arc<Mutex<Vec<Arc<RecordingLine>>>> = Arc::new(Mutex::new(Vec::new()));
        let record = made.clone();
        let factory = lines(move |_, _, _| {
            let line = Arc::new(RecordingLine::default());
            record.lock().push(line.clone());
            line as Arc<dyn PcmLine>
        });
        let renderer = AudioRenderer::new(no_log(), factory)
            .with_clock(reader)
            .with_volume(Arc::new(|| 0.5));
        let id = id(BufferedAudioStream::STREAM_TYPE, "media");
        let prompt = AudioStreamId {
            stream_type: 100,
            audio_type: "default".to_owned(),
        };
        let music = format(AudioCodecKind::Lpcm, 48_000, 2, 103, "media");
        assert_eq!(renderer.music_stream(), "none");
        renderer.start(&id, &music);
        await_true("music line", || made.lock().len() == 1);
        let mut prompt_format = music.clone();
        prompt_format.audio_type = "default".to_owned();
        renderer.start(&prompt, &prompt_format);
        await_true("prompt line", || made.lock().len() == 2);
        assert_eq!(renderer.music_stream(), "buffered");
        let music_line = made.lock()[0].clone();
        let prompt_line = made.lock()[1].clone();
        renderer.duck(0.5, 0);
        clock.fetch_add(400 * MS, Ordering::SeqCst);
        renderer.push(&id, packet(0, &constant_ten_ms(2)), 0);
        await_true("ducked music", || music_line.size() > 0);
        assert!(music_line.samples().iter().all(|&s| s == 0x400));
        renderer.unduck(0);
        renderer.fade_out_over(10);
        clock.fetch_add(20 * MS, Ordering::SeqCst);
        renderer.push(&id, packet(480, &constant_ten_ms(2)), 480);
        await_true("faded music", || music_line.size() == 480 * 2 * 2);
        assert!(music_line.samples()[480 * 2..].iter().all(|&s| s == 0));
        renderer.stop(&id);
        assert_eq!(renderer.music_stream(), "none");
        assert!(!prompt_line.is_closed());
        renderer.close();
    }

    #[test]
    fn changed_may_call_back_into_the_renderer() {
        let renderer: Arc<Mutex<Option<Arc<AudioRenderer>>>> = Arc::new(Mutex::new(None));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (back, record, count) = (renderer.clone(), seen.clone(), calls.clone());
        let built = Arc::new(
            AudioRenderer::new(
                no_log(),
                lines(|_, _, _| Arc::new(RecordingLine::default()) as Arc<dyn PcmLine>),
            )
            .with_changed(Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                let renderer = back.lock().clone();
                if let Some(renderer) = renderer {
                    record.lock().push(renderer.music_stream());
                    renderer.fade_out_over(0);
                    renderer.dropped_packets(&AudioStreamId {
                        stream_type: 102,
                        audio_type: "media".to_owned(),
                    });
                }
            })),
        );
        *renderer.lock() = Some(built.clone());
        let media = id(102, "media");
        built.start(&media, &lpcm(48_000, 2, "media"));
        built.stop(&media);
        built.close();
        *renderer.lock() = None;
        let seen = seen.lock().clone();
        assert_eq!(seen.first(), Some(&"standard"), "{seen:?}");
        assert_eq!(seen.last(), Some(&"none"), "{seen:?}");
        assert!(calls.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn a_restarted_stream_closes_its_old_output() {
        let made: Arc<Mutex<Vec<Arc<RecordingLine>>>> = Arc::new(Mutex::new(Vec::new()));
        let record = made.clone();
        let renderer = AudioRenderer::new(
            no_log(),
            lines(move |_, _, _| {
                let line = Arc::new(RecordingLine::default());
                record.lock().push(line.clone());
                line as Arc<dyn PcmLine>
            }),
        )
        .with_poll_millis(5);
        let alert = id(100, "alert");
        renderer.start(&alert, &lpcm(48_000, 1, "alert"));
        push_ten_ms(&renderer, &alert, 1, 0, 4);
        await_true("first line", || {
            made.lock().first().is_some_and(|line| line.size() == 4 * 480)
        });
        renderer.start(&alert, &lpcm(48_000, 1, "alert"));
        assert!(made.lock()[0].is_closed());
        renderer.close();
    }
}
