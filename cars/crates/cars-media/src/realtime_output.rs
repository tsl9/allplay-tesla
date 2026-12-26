// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/RealtimeAudioOutput.kt).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cars_airplay::{AudioFormat, AudioStreamId};
use cars_core::Diag;
use parking_lot::Mutex;

use crate::ducking::{MediaDucking, ramp_samples};
use crate::output::{
    AudioOutput, BUFFER_TAIL_WAIT_NS, Clock, DIAGNOSTIC_INTERVAL_NS, EARLY_MILLIS, GainSource, JITTER_MS, JOIN_MILLIS,
    LINE_HEADROOM_MS, MAX_QUEUED_PACKETS, MAX_VALID_SPAN_NS, MEDIA_AUDIO_TYPE, MEDIA_JITTER_MS, PacketQueue,
    RESTART_SECONDS, SHED_ABOVE_NS, SHED_TO_NS, error_name, join_within,
};
use crate::pcm_decoders::{audio_payload, pcm_decoder};
use crate::volume::{NO_FADE, StartFade, fade_gain};
use crate::{MediaError, PcmLine, PcmLineFactory};

pub type StartFadeSource = Arc<dyn Fn() -> StartFade + Send + Sync>;

struct QueuedPacket {
    rtp: Vec<u8>,
    sample: i32,
}

#[derive(Default)]
struct Notes {
    counts: HashMap<String, i32>,
    last_logged: HashMap<String, i64>,
}

struct Shared {
    id: AudioStreamId,
    format: AudioFormat,
    log: Diag,
    line_factory: Arc<dyn PcmLineFactory>,
    clock: Clock,
    poll_millis: u64,
    volume: GainSource,
    start_fade: StartFadeSource,
    ducking: Arc<MediaDucking>,
    changed: Arc<dyn Fn() + Send + Sync>,
    dropped: AtomicI32,
    notes: Mutex<Notes>,
    queue: PacketQueue<QueuedPacket>,
    line: Mutex<Option<Arc<dyn PcmLine>>>,
    active: AtomicBool,
    playhead: Mutex<Option<i32>>,
    fade_start_ns: AtomicI64,
    fade_ns: AtomicI64,
    media: bool,
    jitter_samples: usize,
}

pub struct RealtimeAudioOutput {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl RealtimeAudioOutput {
    pub fn new(
        id: AudioStreamId,
        format: AudioFormat,
        log: Diag,
        line_factory: Arc<dyn PcmLineFactory>,
        clock: Clock,
        poll_millis: u64,
        volume: GainSource,
        start_fade: StartFadeSource,
        ducking: Arc<MediaDucking>,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let media = id.audio_type == MEDIA_AUDIO_TYPE;
        let jitter_ms = if media { MEDIA_JITTER_MS } else { JITTER_MS };
        let jitter_samples =
            (u64::from(format.sample_rate) * u64::from(format.channels) * u64::from(jitter_ms) / 1000) as usize;
        Self {
            shared: Arc::new(Shared {
                id,
                format,
                log,
                line_factory,
                clock,
                poll_millis,
                volume,
                start_fade,
                ducking,
                changed,
                dropped: AtomicI32::new(0),
                notes: Mutex::new(Notes::default()),
                queue: PacketQueue::new(MAX_QUEUED_PACKETS),
                line: Mutex::new(None),
                active: AtomicBool::new(true),
                playhead: Mutex::new(None),
                fade_start_ns: AtomicI64::new(NO_FADE),
                fade_ns: AtomicI64::new(0),
                media,
                jitter_samples,
            }),
            thread: Mutex::new(None),
        }
    }
}

impl AudioOutput for RealtimeAudioOutput {
    fn active(&self) -> bool {
        self.shared.active.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> i32 {
        self.shared.dropped.load(Ordering::SeqCst)
    }

    fn start(&self) {
        let mut thread = self.thread.lock();
        if thread.is_some() || !self.active() {
            return;
        }
        let shared = self.shared.clone();
        let name = format!("audio-{}-{}", shared.id.audio_type, shared.id.stream_type);
        match std::thread::Builder::new().name(name).spawn(move || shared.run()) {
            Ok(handle) => *thread = Some(handle),
            Err(error) => {
                (self.shared.log)(&format!(
                    "audio {}: stopped after Io: {error}",
                    self.shared.id.audio_type
                ));
                self.shared.active.store(false, Ordering::SeqCst);
                (self.shared.changed)();
            }
        }
    }

    /// Stream thread. Newer than or equal to the playhead is accepted; the iPhone's clock restarting is not "late".
    fn push(&self, rtp: Vec<u8>, sample: i32) {
        let shared = &self.shared;
        {
            let mut playhead = shared.playhead.lock();
            let behind = playhead.map_or(0, |head| head.wrapping_sub(sample));
            if (1..=shared.format.rtp_clock_rate as i32 * RESTART_SECONDS).contains(&behind) {
                drop(playhead);
                shared.dropped.fetch_add(1, Ordering::SeqCst);
                shared.note("late packets dropped", 1);
                return;
            }
            *playhead = Some(sample);
        }
        if !shared.queue.offer(QueuedPacket { rtp, sample }) {
            shared.dropped.fetch_add(1, Ordering::SeqCst);
            shared.note("packets dropped, queue full", 1);
        }
        shared.shed_excess(sample);
    }

    fn fade_out(&self, start_ns: i64, duration_ns: i64) {
        self.shared.fade_ns.store(duration_ns, Ordering::SeqCst);
        self.shared.fade_start_ns.store(start_ns, Ordering::SeqCst);
    }

    fn close(&self) {
        self.shared.stop();
        let handle = self.thread.lock().take();
        if let Some(handle) = handle {
            join_within(handle, JOIN_MILLIS);
        }
    }
}

impl Drop for RealtimeAudioOutput {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

struct Playback {
    playing: bool,
    played_until: i64,
    last_packet_at: i64,
    started_at: Option<i64>,
    start: StartFade,
}

impl Shared {
    fn running(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn nanos_of(&self, samples: usize) -> i64 {
        samples as i64 * 1_000_000_000 / (i64::from(self.format.sample_rate) * i64::from(self.format.channels))
    }

    fn span_nanos(&self, oldest: i32, newest: i32) -> i64 {
        i64::from(newest.wrapping_sub(oldest)) * 1_000_000_000 / i64::from(self.format.rtp_clock_rate)
    }

    /// Stream thread. A burst after a stall would otherwise stay queued as latency for good.
    fn shed_excess(&self, newest: i32) {
        let Some(oldest) = self.queue.peek_map(|packet| packet.sample) else {
            return;
        };
        let span = self.span_nanos(oldest, newest);
        if !(SHED_ABOVE_NS..=MAX_VALID_SPAN_NS).contains(&span) {
            return;
        }
        let shed = self
            .queue
            .pop_while(|packet| self.span_nanos(packet.sample, newest) > SHED_TO_NS);
        self.dropped.fetch_add(shed as i32, Ordering::SeqCst);
        self.note(
            &format!("queued audio shed to {} ms", SHED_TO_NS / 1_000_000),
            shed as i32,
        );
    }

    fn note(&self, what: &str, n: i32) {
        let mut notes = self.notes.lock();
        let total = notes.counts.get(what).copied().unwrap_or(0) + n;
        notes.counts.insert(what.to_owned(), total);
        let now = (self.clock)();
        if let Some(last) = notes.last_logged.get(what)
            && now.wrapping_sub(*last) < DIAGNOSTIC_INTERVAL_NS
        {
            return;
        }
        notes.last_logged.insert(what.to_owned(), now);
        (self.log)(&format!("audio {}: {what} (total {total})", self.id.audio_type));
    }

    fn close_line(&self) {
        let line = self.line.lock().take();
        if let Some(line) = line {
            line.close();
        }
    }

    fn stop(&self) {
        self.active.store(false, Ordering::SeqCst);
        self.close_line();
        self.queue.wake();
    }

    fn run(&self) {
        if let Err(error) = self.work()
            && self.running()
        {
            (self.log)(&format!(
                "audio {}: stopped after {}: {error}",
                self.id.audio_type,
                error_name(&error)
            ));
        }
        self.active.store(false, Ordering::SeqCst);
        self.close_line();
        (self.changed)();
    }

    fn work(&self) -> Result<(), MediaError> {
        let mut decoder = pcm_decoder(&self.format)?;
        let jitter_ms = if self.media { MEDIA_JITTER_MS } else { JITTER_MS };
        let opened = self.line_factory.open(
            self.format.sample_rate,
            self.format.channels,
            jitter_ms + LINE_HEADROOM_MS,
        )?;
        {
            let mut line = self.line.lock();
            if !self.running() {
                drop(line);
                opened.close();
                return Ok(());
            }
            *line = Some(opened.clone());
        }
        let mut held: Vec<i16> = Vec::new();
        let mut state = Playback {
            playing: false,
            played_until: 0,
            last_packet_at: (self.clock)(),
            started_at: None,
            start: StartFade::NONE,
        };
        while self.running() {
            let packet = self.queue.poll(Duration::from_millis(self.poll_millis));
            let now = (self.clock)();
            if state.playing && now > state.played_until {
                state.playing = false;
                self.note("underrun, rebuffering", 1);
                if let Some(early) = state
                    .started_at
                    .map(|started| now.wrapping_sub(started) / 1_000_000)
                    .filter(|early| *early < EARLY_MILLIS)
                {
                    (self.log)(&format!(
                        "audio {}: underrun {early} ms after the stream started",
                        self.id.audio_type
                    ));
                }
            }
            let Some(packet) = packet else {
                if !state.playing && !held.is_empty() && now.wrapping_sub(state.last_packet_at) >= BUFFER_TAIL_WAIT_NS {
                    self.play(&mut state, &opened, &mut held);
                    held.clear();
                }
                continue;
            };
            state.last_packet_at = now;
            let pcm = match decoder.decode(audio_payload(&packet.rtp, self.format.codec)) {
                Ok(pcm) => pcm,
                Err(_) => {
                    self.note("decode errors", 1);
                    continue;
                }
            };
            if pcm.is_empty() {
                continue;
            }
            if state.playing {
                let mut pcm = pcm;
                self.play(&mut state, &opened, &mut pcm);
                continue;
            }
            held.extend_from_slice(&pcm);
            if held.len() >= self.jitter_samples {
                self.play(&mut state, &opened, &mut held);
                held.clear();
            }
        }
        Ok(())
    }

    fn play(&self, state: &mut Playback, opened: &Arc<dyn PcmLine>, pcm: &mut [i16]) {
        let now = (self.clock)();
        let began = match state.started_at {
            Some(began) => began,
            None => {
                state.started_at = Some(now);
                if self.media {
                    state.start = (self.start_fade)();
                }
                now
            }
        };
        let gain = fade_gain(
            self.fade_start_ns.load(Ordering::SeqCst),
            now,
            self.fade_ns.load(Ordering::SeqCst),
        ) * (self.volume)();
        let end = now + self.nanos_of(pcm.len());
        let start_gain = (if self.media {
            gain * self.ducking.gain(now)
        } else {
            gain
        }) * state.start.gain(now.wrapping_sub(began));
        let end_gain = (if self.media {
            gain * self.ducking.gain(end)
        } else {
            gain
        }) * state.start.gain(end.wrapping_sub(began));
        if start_gain < 1.0 || end_gain < 1.0 {
            ramp_samples(pcm, self.format.channels, start_gain, end_gain);
        }
        opened.write(pcm);
        state.played_until = state.played_until.max((self.clock)()) + self.nanos_of(pcm.len());
        state.playing = true;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;

    use cars_airplay::AudioCodecKind;

    use super::*;
    use crate::output::test_support::{LineHandOut, RecordingLine, await_true, constant_ten_ms, packet};

    const FRAMES_2S: usize = 96_000;

    struct Rig {
        clock: Arc<AtomicI64>,
        line: Arc<RecordingLine>,
        factory: Arc<LineHandOut>,
        ducking: Arc<MediaDucking>,
        logs: Arc<Mutex<Vec<String>>>,
        output: RealtimeAudioOutput,
    }

    fn rig(audio_type: &str, start_fade: StartFade) -> Rig {
        let clock = Arc::new(AtomicI64::new(0));
        let line = Arc::new(RecordingLine::default());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let log: Diag = Arc::new(move |text: &str| sink.lock().push(text.to_owned()));
        let ducking = Arc::new(MediaDucking::new(log.clone()));
        let reader = clock.clone();
        let mut format = AudioFormat::new(AudioCodecKind::Lpcm, 48_000, 2, 96);
        format.audio_type = audio_type.to_owned();
        let factory = LineHandOut::of(line.clone());
        let output = RealtimeAudioOutput::new(
            AudioStreamId {
                stream_type: 96,
                audio_type: audio_type.to_owned(),
            },
            format,
            log,
            factory.clone(),
            Arc::new(move || reader.load(Ordering::SeqCst)),
            5,
            Arc::new(|| 1.0),
            Arc::new(move || start_fade),
            ducking.clone(),
            Arc::new(|| {}),
        );
        Rig {
            clock,
            line,
            factory,
            ducking,
            logs,
            output,
        }
    }

    fn feed_two_seconds(rig: &Rig) {
        let pcm = constant_ten_ms(2);
        for index in 0..200_i32 {
            rig.clock.store(i64::from(index) * 10_000_000, Ordering::SeqCst);
            rig.output.push(packet(index * 480, &pcm), index * 480);
            if index >= 5 {
                let expected = (index as usize + 1) * 480 * 2;
                await_true("the block", || rig.line.size() >= expected);
            }
        }
    }

    #[test]
    fn close_releases_a_worker_blocked_on_a_stalled_line() {
        #[derive(Default)]
        struct StalledLine {
            entered: AtomicBool,
            closed: Mutex<bool>,
            writable: parking_lot::Condvar,
        }

        impl PcmLine for StalledLine {
            fn write(&self, _pcm: &[i16]) {
                let mut closed = self.closed.lock();
                self.entered.store(true, Ordering::SeqCst);
                while !*closed {
                    self.writable.wait(&mut closed);
                }
            }

            fn pending_frames(&self) -> u64 {
                0
            }

            fn played_frames(&self) -> u64 {
                0
            }

            fn flush(&self) {}

            fn close(&self) {
                *self.closed.lock() = true;
                self.writable.notify_all();
            }
        }

        let line = Arc::new(StalledLine::default());
        let mut rig = rig("media", StartFade::NONE);
        Arc::get_mut(&mut rig.output.shared).unwrap().line_factory = LineHandOut::of(line.clone());
        rig.output.start();
        let pcm = constant_ten_ms(2);
        for index in 0..6 {
            rig.output.push(packet(index * 480, &pcm), index * 480);
        }
        await_true("the blocked write", || line.entered.load(Ordering::SeqCst));

        rig.output.close();
        let closed = *line.closed.lock();
        line.close();

        assert!(closed, "output close must release the stalled line");
        assert_eq!(Arc::strong_count(&rig.output.shared), 1, "the worker must exit");
    }

    #[test]
    fn two_seconds_of_lpcm_reach_the_line_whole() {
        let rig = rig("media", StartFade::NONE);
        rig.output.start();

        feed_two_seconds(&rig);

        assert_eq!(rig.line.size(), FRAMES_2S * 2);
        assert!(rig.line.samples().iter().all(|sample| *sample == 0x1000));
        assert_eq!(rig.output.dropped(), 0);
        rig.output.close();
        assert!(rig.line.is_closed());
        assert!(!rig.output.active());
    }

    #[test]
    fn a_duck_ramp_runs_through_the_blocks() {
        let rig = rig("media", StartFade::NONE);
        rig.ducking.duck(0.25, 2_000_000_000, 0);
        rig.output.start();

        feed_two_seconds(&rig);

        let samples = rig.line.samples();
        assert_eq!(samples.len(), FRAMES_2S * 2);
        let full = f32::from(0x1000_i16);
        let at = |frame: usize| f32::from(samples[frame * 2]) / full;
        assert!((0.97..1.0).contains(&at(0)), "started at {}", at(0));
        assert!((at(48_000) - 0.625).abs() < 0.005, "half way at {}", at(48_000));
        assert!(
            (at(FRAMES_2S - 1) - 0.25).abs() < 0.02,
            "ended at {}",
            at(FRAMES_2S - 1)
        );
        rig.output.close();
    }

    #[test]
    fn a_prompt_is_not_ducked() {
        let rig = rig("default", StartFade::NONE);
        rig.ducking.duck(0.25, 0, 0);
        rig.output.start();

        feed_two_seconds(&rig);

        assert!(rig.line.samples().iter().all(|sample| *sample == 0x1000));
        rig.output.close();
    }

    #[test]
    fn a_late_packet_is_dropped_and_a_restarted_clock_is_not() {
        let rig = rig("media", StartFade::NONE);
        let pcm = constant_ten_ms(2);
        rig.output.push(packet(500_000, &pcm), 500_000);
        rig.output.push(packet(499_000, &pcm), 499_000);
        assert_eq!(rig.output.dropped(), 1);
        rig.output.push(packet(0, &pcm), 0);
        assert_eq!(rig.output.dropped(), 1);
        assert_eq!(
            rig.logs
                .lock()
                .iter()
                .filter(|line| line.contains("late packets dropped"))
                .count(),
            1
        );
    }

    #[test]
    fn a_fade_out_silences_the_blocks_after_it() {
        let rig = rig("media", StartFade::NONE);
        let pcm = constant_ten_ms(2);
        rig.output.start();
        for index in 0..6_i32 {
            rig.output.push(packet(index * 480, &pcm), index * 480);
        }
        await_true("the first block", || rig.line.size() == 6 * 480 * 2);
        rig.output.fade_out(0, 10_000_000);
        rig.clock.store(20_000_000, Ordering::SeqCst);
        rig.output.push(packet(6 * 480, &pcm), 6 * 480);
        await_true("the faded block", || rig.line.size() == 7 * 480 * 2);

        let samples = rig.line.samples();
        assert!(samples[samples.len() - 960..].iter().all(|sample| *sample == 0));
        rig.output.close();
    }

    #[test]
    fn a_short_final_burst_plays_after_the_tail_wait() {
        let rig = rig("media", StartFade::NONE);
        let pcm = constant_ten_ms(2);
        rig.output.start();
        rig.output.push(packet(0, &pcm), 0);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rig.line.size(), 0);

        rig.clock.store(BUFFER_TAIL_WAIT_NS, Ordering::SeqCst);

        await_true("the tail", || rig.line.size() == 480 * 2);
        rig.output.close();
    }

    #[test]
    fn a_music_stream_starts_silent_then_rises() {
        let rig = rig("media", StartFade::new(10, 20));
        let pcm = constant_ten_ms(2);
        rig.output.start();
        for index in 0..6_i32 {
            rig.output.push(packet(index * 480, &pcm), index * 480);
        }
        await_true("the first block", || rig.line.size() == 6 * 480 * 2);

        let samples = rig.line.samples();
        assert_eq!(samples[0], 0);
        let last = *samples.last().unwrap_or(&0);
        assert!(last > 0 && last < 0x1000, "rising: {last}");
        rig.output.close();
    }

    #[test]
    fn the_line_is_opened_with_the_jitter_and_headroom() {
        let media = rig("media", StartFade::NONE);
        media.output.start();
        await_true("the line", || !media.factory.opened.lock().is_empty());
        assert_eq!(*media.factory.opened.lock(), vec![(48_000, 2, 60 + 140)]);
        media.output.close();

        let prompt = rig("default", StartFade::NONE);
        prompt.output.start();
        await_true("the line", || !prompt.factory.opened.lock().is_empty());
        assert_eq!(*prompt.factory.opened.lock(), vec![(48_000, 2, 40 + 140)]);
        prompt.output.close();
    }

    #[test]
    fn a_decoder_that_cannot_be_made_silences_this_stream_only() {
        let line = Arc::new(RecordingLine::default());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let changed = Arc::new(AtomicI32::new(0));
        let counted = changed.clone();
        let mut format = AudioFormat::new(AudioCodecKind::Opus, 48_000, 3, 96);
        format.audio_type = "default".to_owned();
        let output = RealtimeAudioOutput::new(
            AudioStreamId {
                stream_type: 96,
                audio_type: "default".to_owned(),
            },
            format,
            Arc::new(move |text: &str| sink.lock().push(text.to_owned())),
            LineHandOut::of(line.clone()),
            Arc::new(|| 0),
            5,
            Arc::new(|| 1.0),
            Arc::new(|| StartFade::NONE),
            Arc::new(MediaDucking::default()),
            Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        );

        output.start();

        await_true("the stream to stop", || !output.active());
        assert_eq!(changed.load(Ordering::SeqCst), 1);
        assert!(
            logs.lock()
                .iter()
                .any(|text| text.starts_with("audio default: stopped after"))
        );
        output.close();
    }
}
