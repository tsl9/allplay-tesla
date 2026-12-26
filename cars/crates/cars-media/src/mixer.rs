// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/PcmLines.kt, io/github/numberonebot/chairplay/media/AudioDevices.kt, io/github/numberonebot/chairplay/media/DefaultAudioDevices.kt).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use parking_lot::Mutex;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters, WindowFunction};

use crate::lines::{RingLine, buffer_frames, check_format};
use crate::{MediaError, PcmLine, PcmLineFactory};

pub const MAX_LINES: usize = 32;
const RESAMPLER_CHUNK_FRAMES: usize = 128;
const SINC_LEN: usize = 64;
const MIX_BLOCK_FRAMES: usize = 1024;
const MAX_SAMPLE: f32 = 32767.0 / 32768.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Starts and pauses whatever drives [MixEngine::render]: the cpal stream, or a fake in tests.
pub trait OutputControl: Send + Sync {
    fn play(&self) -> Result<(), MediaError>;
    fn pause(&self) -> Result<(), MediaError>;
}

struct LineSlot {
    line: Arc<RingLine>,
    channels: usize,
    resampler: Option<Async<f32>>,
    input: Vec<f32>,
    output: Vec<f32>,
    output_capacity: usize,
    out_pos: usize,
    out_len: usize,
    flushes: u64,
}

impl LineSlot {
    fn new(line: Arc<RingLine>, device_rate: u32) -> Result<Self, MediaError> {
        let channels = usize::from(line.channels());
        let (resampler, input_frames, output_frames) = if line.sample_rate() == device_rate {
            (None, 0, RESAMPLER_CHUNK_FRAMES)
        } else {
            let ratio = f64::from(device_rate) / f64::from(line.sample_rate());
            let parameters = SincInterpolationParameters::new(SINC_LEN, WindowFunction::BlackmanHarris2);
            let resampler = Async::<f32>::new_sinc(
                ratio,
                1.0,
                &parameters,
                RESAMPLER_CHUNK_FRAMES,
                channels,
                FixedAsync::Output,
            )
            .map_err(|error| {
                MediaError::Unsupported(format!(
                    "resampling {} Hz to {device_rate} Hz: {error}",
                    line.sample_rate()
                ))
            })?;
            let input_frames = resampler.input_frames_max();
            let output_frames = resampler.output_frames_max();
            (Some(resampler), input_frames, output_frames)
        };
        let flushes = line.flushes();
        Ok(Self {
            line,
            channels,
            resampler,
            input: vec![0.0; input_frames * channels],
            output: vec![0.0; output_frames * channels],
            output_capacity: output_frames,
            out_pos: 0,
            out_len: 0,
            flushes,
        })
    }

    fn refill(&mut self, wanted: usize) -> bool {
        self.out_pos = 0;
        self.out_len = 0;
        let Some(resampler) = self.resampler.as_mut() else {
            self.out_len = self
                .line
                .read_into(&mut self.output, wanted.min(RESAMPLER_CHUNK_FRAMES));
            return self.out_len > 0;
        };
        let needed = resampler.input_frames_next();
        let got = self.line.read_into(&mut self.input, needed);
        if got == 0 {
            return false;
        }
        let input_frames = self.input.len() / self.channels;
        let Ok(input) = InterleavedSlice::new(&self.input[..], self.channels, input_frames) else {
            return false;
        };
        let Ok(mut output) = InterleavedSlice::new_mut(&mut self.output[..], self.channels, self.output_capacity)
        else {
            return false;
        };
        let partial = Indexing {
            partial_len: Some(got),
            ..Indexing::default()
        };
        let indexing = if got < needed { Some(&partial) } else { None };
        match resampler.process_into_buffer(&input, &mut output, indexing) {
            Ok((_, produced)) => {
                self.out_len = produced;
                produced > 0
            }
            Err(_) => false,
        }
    }

    fn add_into(&mut self, mix: &mut [f32], frames: usize, device_channels: usize) -> usize {
        let flushes = self.line.flushes();
        if flushes != self.flushes {
            self.flushes = flushes;
            self.out_pos = 0;
            self.out_len = 0;
            if let Some(resampler) = self.resampler.as_mut() {
                resampler.reset();
            }
        }
        let mut done = 0;
        while done < frames {
            if self.out_pos >= self.out_len && !self.refill(frames - done) {
                return done;
            }
            let take = (frames - done).min(self.out_len - self.out_pos);
            let source = self.output.chunks_exact(self.channels).skip(self.out_pos).take(take);
            let target = mix.chunks_exact_mut(device_channels).skip(done);
            for (from, to) in source.zip(target) {
                add_frame(from, to);
            }
            self.out_pos += take;
            done += take;
        }
        done
    }
}

fn add_frame(from: &[f32], to: &mut [f32]) {
    match (from, to) {
        ([mono], [out]) => *out += mono,
        ([mono], [left, right, ..]) => {
            *left += mono;
            *right += mono;
        }
        ([left, right], [out]) => *out += (left + right) / 2.0,
        ([left, right], [out_left, out_right, ..]) => {
            *out_left += left;
            *out_right += right;
        }
        _ => {}
    }
}

/// The mixer's audio-callback half: owns the lines' resamplers and renders their sum in the device format.
pub struct MixEngine {
    format: DeviceFormat,
    slots: Vec<LineSlot>,
    incoming: Receiver<LineSlot>,
    retired: Sender<LineSlot>,
    mix: Vec<f32>,
    sounded: Arc<AtomicBool>,
}

impl MixEngine {
    pub fn format(&self) -> DeviceFormat {
        self.format
    }

    /// Fills `out` with interleaved frames in the device format, -1.0..1.0.
    pub fn render(&mut self, out: &mut [f32]) {
        self.render_into(out);
    }

    pub fn render_into<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T]) {
        self.update_slots();
        let channels = usize::from(self.format.channels.max(1));
        let whole = out.len() / channels * channels;
        let (frames_out, rest) = out.split_at_mut(whole);
        rest.fill(T::EQUILIBRIUM);
        for block in frames_out.chunks_mut(MIX_BLOCK_FRAMES * channels) {
            let frames = block.len() / channels;
            let mix = &mut self.mix[..block.len()];
            mix.fill(0.0);
            let mut sounded = false;
            for slot in &mut self.slots {
                sounded |= slot.add_into(mix, frames, channels) > 0;
            }
            if sounded && !self.sounded.load(Ordering::Relaxed) {
                self.sounded.store(true, Ordering::Relaxed);
            }
            for (sample, mixed) in block.iter_mut().zip(mix.iter()) {
                *sample = T::from_sample(mixed.clamp(-1.0, MAX_SAMPLE));
            }
        }
    }

    fn update_slots(&mut self) {
        while self.slots.len() < MAX_LINES {
            match self.incoming.try_recv() {
                Ok(slot) => self.slots.push(slot),
                Err(_) => break,
            }
        }
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].line.is_closed() {
                let slot = self.slots.swap_remove(index);
                if let Err(TrySendError::Full(slot) | TrySendError::Disconnected(slot)) = self.retired.try_send(slot) {
                    drop(slot);
                }
            } else {
                index += 1;
            }
        }
    }
}

struct MixerShared {
    format: DeviceFormat,
    incoming: Sender<LineSlot>,
    retired: Receiver<LineSlot>,
    lines: Mutex<Vec<Arc<RingLine>>>,
    output: Box<dyn OutputControl>,
    sounded: Arc<AtomicBool>,
}

impl MixerShared {
    fn drain_retired(&self) {
        while self.retired.try_recv().is_ok() {}
    }

    fn line_closed(&self, line: &Arc<RingLine>) {
        {
            let mut lines = self.lines.lock();
            let before = lines.len();
            lines.retain(|open| !Arc::ptr_eq(open, line));
            if before > 0
                && lines.is_empty()
                && let Err(error) = self.output.pause()
            {
                tracing::warn!("pausing the audio output failed: {error}");
            }
        }
        self.drain_retired();
    }
}

impl Drop for MixerShared {
    fn drop(&mut self) {
        let lines = std::mem::take(&mut *self.lines.lock());
        for line in lines {
            line.close();
        }
    }
}

/// Mixes any number of [PcmLine]s into one output; the output plays while at least one line is open.
pub struct Mixer {
    shared: Arc<MixerShared>,
}

impl Mixer {
    /// `start` receives the engine to drive from the device callback and returns the control for that device.
    pub fn build(
        format: DeviceFormat,
        start: impl FnOnce(MixEngine) -> Result<Box<dyn OutputControl>, MediaError>,
    ) -> Result<Self, MediaError> {
        check_format(format.sample_rate, 1)?;
        if format.channels == 0 {
            return Err(MediaError::InvalidArgument("device with 0 channels".to_string()));
        }
        let (incoming_tx, incoming_rx) = bounded(MAX_LINES);
        let (retired_tx, retired_rx) = bounded(MAX_LINES * 2);
        let sounded = Arc::new(AtomicBool::new(false));
        let engine = MixEngine {
            format,
            slots: Vec::with_capacity(MAX_LINES),
            incoming: incoming_rx,
            retired: retired_tx,
            mix: vec![0.0; MIX_BLOCK_FRAMES * usize::from(format.channels)],
            sounded: sounded.clone(),
        };
        let output = start(engine)?;
        Ok(Self {
            shared: Arc::new(MixerShared {
                format,
                incoming: incoming_tx,
                retired: retired_rx,
                lines: Mutex::new(Vec::new()),
                output,
                sounded,
            }),
        })
    }

    pub fn format(&self) -> DeviceFormat {
        self.shared.format
    }

    pub fn open_lines(&self) -> usize {
        self.shared.lines.lock().len()
    }
}

impl PcmLineFactory for Mixer {
    fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        check_format(sample_rate, channels)?;
        self.shared.drain_retired();
        let line = Arc::new(RingLine::new(
            sample_rate,
            channels,
            buffer_frames(sample_rate, buffer_millis),
        ));
        let slot = LineSlot::new(line.clone(), self.shared.format.sample_rate)?;
        let started = {
            let mut lines = self.shared.lines.lock();
            if lines.len() >= MAX_LINES {
                return Err(MediaError::IllegalState(format!("{MAX_LINES} lines are open already")));
            }
            if self.shared.incoming.try_send(slot).is_err() {
                return Err(MediaError::IllegalState(
                    "the mixer has not taken earlier lines yet".to_string(),
                ));
            }
            let started = if lines.is_empty() {
                self.shared.sounded.store(false, Ordering::Relaxed);
                self.shared.output.play()
            } else {
                Ok(())
            };
            if started.is_ok() {
                lines.push(line.clone());
            }
            started
        };
        if let Err(error) = started {
            line.close();
            return Err(error);
        }
        let shared: Weak<MixerShared> = Arc::downgrade(&self.shared);
        let closing = Arc::downgrade(&line);
        line.set_on_close(Box::new(move || {
            if let (Some(shared), Some(line)) = (shared.upgrade(), closing.upgrade()) {
                shared.line_closed(&line);
            }
        }));
        Ok(line)
    }
}

struct CpalOutput {
    stream: cpal::Stream,
}

impl OutputControl for CpalOutput {
    fn play(&self) -> Result<(), MediaError> {
        self.stream
            .play()
            .map_err(|error| MediaError::Device(error.to_string()))
    }

    fn pause(&self) -> Result<(), MediaError> {
        self.stream
            .pause()
            .map_err(|error| MediaError::Device(error.to_string()))
    }
}

/// The [Mixer] on one cpal output stream, in the device's own rate, channel count and sample format.
pub struct CpalMixer {
    mixer: Mixer,
    device_name: String,
}

impl CpalMixer {
    /// Opens the output device named `device` exactly (see [AudioDevices::output]), or the default one for None.
    pub fn open_device(device: Option<&str>) -> Result<Self, MediaError> {
        let host = cpal::default_host();
        let device = match device {
            None => host
                .default_output_device()
                .ok_or_else(|| MediaError::Device("no default audio output device".to_string()))?,
            Some(name) => host
                .output_devices()
                .map_err(|error| MediaError::Device(error.to_string()))?
                .find(|candidate| device_name(candidate) == name)
                .ok_or_else(|| MediaError::Device(format!("no audio output device named \"{name}\"")))?,
        };
        let device_name = device_name(&device);
        let config = device
            .default_output_config()
            .map_err(|error| MediaError::Device(error.to_string()))?;
        let format = DeviceFormat {
            sample_rate: config.sample_rate(),
            channels: config.channels(),
        };
        let sample_format = config.sample_format();
        let stream_config = config.config();
        let mixer = Mixer::build(format, |engine| {
            let stream = match sample_format {
                SampleFormat::I8 => build_stream::<i8>(&device, stream_config, engine),
                SampleFormat::I16 => build_stream::<i16>(&device, stream_config, engine),
                SampleFormat::I32 => build_stream::<i32>(&device, stream_config, engine),
                SampleFormat::I64 => build_stream::<i64>(&device, stream_config, engine),
                SampleFormat::U8 => build_stream::<u8>(&device, stream_config, engine),
                SampleFormat::U16 => build_stream::<u16>(&device, stream_config, engine),
                SampleFormat::U32 => build_stream::<u32>(&device, stream_config, engine),
                SampleFormat::U64 => build_stream::<u64>(&device, stream_config, engine),
                SampleFormat::F32 => build_stream::<f32>(&device, stream_config, engine),
                SampleFormat::F64 => build_stream::<f64>(&device, stream_config, engine),
                other => Err(MediaError::Unsupported(format!("audio output sample format {other}"))),
            }?;
            Ok(Box::new(CpalOutput { stream }) as Box<dyn OutputControl>)
        })?;
        tracing::info!(
            "audio output on {device_name}: {} Hz, {} channels, {sample_format}",
            format.sample_rate,
            format.channels
        );
        Ok(Self { mixer, device_name })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn format(&self) -> DeviceFormat {
        self.mixer.format()
    }

    pub fn open_lines(&self) -> usize {
        self.mixer.open_lines()
    }
}

impl PcmLineFactory for CpalMixer {
    fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        self.mixer.open(sample_rate, channels, buffer_millis)
    }
}

fn build_stream<T: SizedSample + FromSample<f32> + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut engine: MixEngine,
) -> Result<cpal::Stream, MediaError> {
    let sounded = engine.sounded.clone();
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| engine.render_into(data),
            move |error| {
                if is_startup_xrun(error.kind(), sounded.load(Ordering::Relaxed)) {
                    tracing::debug!("audio output overran while the device started, before any line sounded");
                } else {
                    tracing::warn!("audio output stream error: {error}");
                }
            },
            None,
        )
        .map_err(|error| MediaError::Device(error.to_string()))
}

/// CoreAudio reports `kAudioDeviceProcessorOverload` as an xrun when an idle device wakes late for its first IO
/// cycles, before the render callback has run once; nothing audible can be lost until a line has sounded.
fn is_startup_xrun(kind: ErrorKind, sounded: bool) -> bool {
    kind == ErrorKind::Xrun && !sounded
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| device.to_string())
}

/// The names of the devices the system plays and records with by default, as its sound settings show them; None for none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultAudioDevices {
    pub output: Option<String>,
    pub input: Option<String>,
}

impl DefaultAudioDevices {
    pub fn query() -> Self {
        let host = cpal::default_host();
        Self {
            output: host.default_output_device().map(|device| device_name(&device)),
            input: host.default_input_device().map(|device| device_name(&device)),
        }
    }
}

/// The device name `setting` picks among `names` for `key` (audio.output or audio.input): None for the system
/// default (blank or "default"), else the name it equals or the single one containing it, ignoring case.
pub fn match_device(key: &str, setting: Option<&str>, names: &[String]) -> Result<Option<String>, MediaError> {
    let Some(wanted) = setting.map(str::trim).filter(|wanted| !wanted.is_empty()) else {
        return Ok(None);
    };
    if wanted.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    let lowered = wanted.to_lowercase();
    if let Some(name) = names.iter().find(|name| name.to_lowercase() == lowered) {
        return Ok(Some(name.clone()));
    }
    let matches: Vec<&String> = names
        .iter()
        .filter(|name| name.to_lowercase().contains(&lowered))
        .collect();
    match matches.as_slice() {
        [] => Err(MediaError::InvalidArgument(format!(
            "{key}: no device matches \"{wanted}\"; devices: {}",
            names.join(" | ")
        ))),
        [single] => Ok(Some((*single).clone())),
        several => Err(MediaError::InvalidArgument(format!(
            "{key}: \"{wanted}\" matches several devices: {}",
            several.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(" | ")
        ))),
    }
}

/// [match_device], but a device that is gone, or a name several devices share, gives way to the system default
/// (None) with `warn` saying so: an unplugged headset or USB card named in the settings must not stop the start.
pub fn match_device_or_default(
    key: &str,
    setting: Option<&str>,
    names: &[String],
    warn: &mut dyn FnMut(&str),
) -> Option<String> {
    match match_device(key, setting, names) {
        Ok(name) => name,
        Err(error) => {
            warn(&format!("{error}; using the system default"));
            None
        }
    }
}

/// The system's devices that play or record, by name.
pub struct AudioDevices;

impl AudioDevices {
    pub fn outputs() -> Vec<String> {
        cpal::default_host()
            .output_devices()
            .map(|devices| devices.map(|device| device_name(&device)).collect())
            .unwrap_or_default()
    }

    pub fn inputs() -> Vec<String> {
        cpal::default_host()
            .input_devices()
            .map(|devices| devices.map(|device| device_name(&device)).collect())
            .unwrap_or_default()
    }

    /// The device name for `setting`, or None for the system default, which also stands in for one that is gone.
    pub fn output(setting: Option<&str>, warn: &mut dyn FnMut(&str)) -> Option<String> {
        match_device_or_default("audio.output", setting, &Self::outputs(), warn)
    }

    pub fn input(setting: Option<&str>, warn: &mut dyn FnMut(&str)) -> Option<String> {
        match_device_or_default("audio.input", setting, &Self::inputs(), warn)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[derive(Default)]
    struct FakeOutput {
        plays: AtomicUsize,
        pauses: AtomicUsize,
    }

    impl OutputControl for Arc<FakeOutput> {
        fn play(&self) -> Result<(), MediaError> {
            self.plays.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn pause(&self) -> Result<(), MediaError> {
            self.pauses.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    const DEVICE: DeviceFormat = DeviceFormat {
        sample_rate: 48_000,
        channels: 2,
    };

    fn fake_mixer(format: DeviceFormat) -> (Mixer, MixEngine, Arc<FakeOutput>) {
        let output = Arc::new(FakeOutput::default());
        let control = output.clone();
        let mut engine = None;
        let mixer = Mixer::build(format, |built| {
            engine = Some(built);
            Ok(Box::new(control) as Box<dyn OutputControl>)
        })
        .unwrap();
        (mixer, engine.unwrap(), output)
    }

    fn constant(value: i16, frames: usize, channels: usize) -> Vec<i16> {
        vec![value; frames * channels]
    }

    fn render_frames(engine: &mut MixEngine, frames: usize, callback_frames: usize) -> Vec<f32> {
        let channels = usize::from(engine.format().channels);
        let mut out = vec![0.0; frames * channels];
        for chunk in out.chunks_mut(callback_frames * channels) {
            engine.render(chunk);
        }
        out
    }

    fn frames_above(out: &[f32], channel: usize, channels: usize, level: f32) -> usize {
        out.chunks_exact(channels)
            .filter(|frame| frame[channel] > level)
            .count()
    }

    #[test]
    fn lines_at_44100_stereo_and_16000_mono_mix_into_48000_stereo_with_the_right_durations() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let music = mixer.open(44_100, 2, 1000).unwrap();
        let voice = mixer.open(16_000, 1, 1000).unwrap();
        music.write(&constant(8192, 22_050, 2));
        voice.write(&constant(4096, 4_000, 1));
        assert_eq!(music.pending_frames(), 22_050);
        assert_eq!(voice.pending_frames(), 4_000);

        let out = render_frames(&mut engine, 48_000, 480);

        assert_eq!(music.pending_frames(), 0);
        assert_eq!(voice.pending_frames(), 0);
        assert_eq!(music.played_frames(), 22_050);
        assert_eq!(voice.played_frames(), 4_000);
        let both = (8192.0 + 4096.0) / 32768.0;
        let music_only = 8192.0 / 32768.0;
        for channel in 0..2 {
            let loud = frames_above(&out, channel, 2, (both + music_only) / 2.0);
            let any = frames_above(&out, channel, 2, music_only / 2.0);
            assert!(
                loud.abs_diff(12_000) < 200,
                "channel {channel}: both lines for {loud} frames"
            );
            assert!(any.abs_diff(24_000) < 200, "channel {channel}: sound for {any} frames");
        }
        let steady = &out[2 * 6_000..2 * 6_001];
        assert!(
            (steady[0] - both).abs() < 0.01 && (steady[1] - both).abs() < 0.01,
            "{steady:?}"
        );
        let later = &out[2 * 18_000..2 * 18_001];
        assert!((later[0] - music_only).abs() < 0.01, "{later:?}");
        assert!(out[2 * 30_000..].iter().all(|sample| sample.abs() < 0.001));
    }

    #[test]
    fn a_line_at_the_device_rate_passes_through_unchanged() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let line = mixer.open(48_000, 2, 100).unwrap();
        let pcm: Vec<i16> = (0..960).map(|i| (i * 30 - 14_000) as i16).collect();
        line.write(&pcm);
        let out = render_frames(&mut engine, 480, 64);
        let got: Vec<i16> = out.iter().map(|s| (s * 32768.0).round() as i16).collect();
        assert_eq!(got, pcm);
    }

    #[test]
    fn mono_device_gets_stereo_lines_averaged_and_mono_lines_as_is() {
        let (mixer, mut engine, _) = fake_mixer(DeviceFormat {
            sample_rate: 48_000,
            channels: 1,
        });
        let stereo = mixer.open(48_000, 2, 100).unwrap();
        stereo.write(&[1000, 3000, 1000, 3000]);
        let mono = mixer.open(48_000, 1, 100).unwrap();
        mono.write(&[500, 500]);
        let out = render_frames(&mut engine, 2, 2);
        assert_eq!(out, vec![2500.0 / 32768.0, 2500.0 / 32768.0]);
    }

    #[test]
    fn wide_device_gets_lines_in_its_first_two_channels() {
        let (mixer, mut engine, _) = fake_mixer(DeviceFormat {
            sample_rate: 48_000,
            channels: 4,
        });
        let mono = mixer.open(48_000, 1, 100).unwrap();
        mono.write(&[16_384]);
        let out = render_frames(&mut engine, 1, 1);
        assert_eq!(out, vec![0.5, 0.5, 0.0, 0.0]);
    }

    #[test]
    fn the_sum_saturates() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let a = mixer.open(48_000, 2, 100).unwrap();
        let b = mixer.open(48_000, 2, 100).unwrap();
        a.write(&[30_000, -30_000]);
        b.write(&[30_000, -30_000]);
        let mut out = [0i16; 2];
        engine.render_into(&mut out);
        assert_eq!(out, [i16::MAX, i16::MIN]);
    }

    #[test]
    fn write_blocks_while_the_line_is_full_and_resumes_as_it_plays() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let line = mixer.open(48_000, 2, 100).unwrap();
        let writer = {
            let line = line.clone();
            thread::spawn(move || line.write(&constant(100, 9_600, 2)))
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while line.pending_frames() < 4_800 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(30));
        assert!(!writer.is_finished());
        assert_eq!(line.pending_frames(), 4_800);

        render_frames(&mut engine, 4_800, 500);
        writer.join().unwrap();
        assert_eq!(line.pending_frames(), 4_800);
        assert_eq!(line.played_frames(), 4_800);
    }

    #[test]
    fn flush_empties_the_line_and_what_the_engine_holds() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let line = mixer.open(44_100, 2, 500).unwrap();
        line.write(&constant(10_000, 4_410, 2));
        render_frames(&mut engine, 480, 480);
        let played = line.played_frames();
        assert!(played > 0);
        line.flush();
        assert_eq!(line.pending_frames(), 0);
        assert_eq!(line.played_frames(), played);
        let out = render_frames(&mut engine, 480, 480);
        assert!(out.iter().all(|sample| *sample == 0.0));
        assert_eq!(line.played_frames(), played);
    }

    #[test]
    fn pending_and_played_add_up_to_what_was_written() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let line = mixer.open(16_000, 1, 1000).unwrap();
        let mut written = 0;
        for round in 0..20 {
            let frames = 300 + round * 17;
            line.write(&constant(1000, frames, 1));
            written += frames as u64;
            render_frames(&mut engine, 333, 111);
            assert_eq!(line.pending_frames() + line.played_frames(), written);
        }
    }

    #[test]
    fn the_output_plays_with_the_first_line_and_pauses_after_the_last() {
        let (mixer, mut engine, output) = fake_mixer(DEVICE);
        assert_eq!(output.plays.load(Ordering::SeqCst), 0);
        let a = mixer.open(48_000, 2, 100).unwrap();
        assert_eq!(output.plays.load(Ordering::SeqCst), 1);
        let b = mixer.open(16_000, 1, 100).unwrap();
        assert_eq!(output.plays.load(Ordering::SeqCst), 1);
        assert_eq!(mixer.open_lines(), 2);
        a.close();
        assert_eq!(output.pauses.load(Ordering::SeqCst), 0);
        b.close();
        b.close();
        assert_eq!(output.pauses.load(Ordering::SeqCst), 1);
        assert_eq!(mixer.open_lines(), 0);
        render_frames(&mut engine, 10, 10);
        assert!(engine.slots.is_empty());
        let c = mixer.open(48_000, 2, 100).unwrap();
        assert_eq!(output.plays.load(Ordering::SeqCst), 2);
        c.write(&[1, 1]);
        render_frames(&mut engine, 1, 1);
        assert_eq!(c.played_frames(), 1);
    }

    #[test]
    fn the_output_has_sounded_once_a_line_played_since_it_last_started() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let sounded = || mixer.shared.sounded.load(Ordering::Relaxed);
        let first = mixer.open(48_000, 2, 100).unwrap();
        render_frames(&mut engine, 512, 512);
        assert!(!sounded());
        first.write(&[0, 0]);
        render_frames(&mut engine, 512, 512);
        assert!(sounded());
        first.close();
        let second = mixer.open(48_000, 2, 100).unwrap();
        assert!(!sounded());
        render_frames(&mut engine, 512, 512);
        assert!(!sounded());
        second.write(&[100, 100]);
        render_frames(&mut engine, 512, 512);
        assert!(sounded());
    }

    #[test]
    fn only_an_xrun_before_any_line_sounded_is_the_device_starting() {
        assert!(is_startup_xrun(ErrorKind::Xrun, false));
        assert!(!is_startup_xrun(ErrorKind::Xrun, true));
        assert!(!is_startup_xrun(ErrorKind::DeviceNotAvailable, false));
    }

    #[test]
    fn a_closed_line_stops_sounding_and_stops_blocking() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let line = mixer.open(48_000, 2, 10).unwrap();
        line.write(&constant(5000, 480, 2));
        line.close();
        let out = render_frames(&mut engine, 480, 480);
        assert!(out.iter().all(|sample| *sample == 0.0));
        let start = Instant::now();
        line.write(&constant(5000, 4800, 2));
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn dropping_the_mixer_closes_its_lines() {
        let (mixer, _engine, _) = fake_mixer(DEVICE);
        let line = mixer.open(48_000, 2, 10).unwrap();
        drop(mixer);
        let start = Instant::now();
        line.write(&constant(0, 4800, 2));
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn at_most_max_lines_are_open() {
        let (mixer, mut engine, _) = fake_mixer(DEVICE);
        let mut lines = Vec::new();
        for _ in 0..MAX_LINES {
            lines.push(mixer.open(48_000, 2, 10).unwrap());
        }
        assert!(matches!(mixer.open(48_000, 2, 10), Err(MediaError::IllegalState(_))));
        lines.pop().unwrap().close();
        render_frames(&mut engine, 1, 1);
        assert!(mixer.open(48_000, 2, 10).is_ok());
    }

    #[test]
    fn a_failed_start_closes_the_line() {
        struct Broken;
        impl OutputControl for Broken {
            fn play(&self) -> Result<(), MediaError> {
                Err(MediaError::Device("gone".to_string()))
            }
            fn pause(&self) -> Result<(), MediaError> {
                Ok(())
            }
        }
        let mut engine = None;
        let mixer = Mixer::build(DEVICE, |built| {
            engine = Some(built);
            Ok(Box::new(Broken) as Box<dyn OutputControl>)
        })
        .unwrap();
        assert!(matches!(mixer.open(48_000, 2, 10), Err(MediaError::Device(_))));
        assert_eq!(mixer.open_lines(), 0);
    }

    fn outputs() -> Vec<String> {
        [
            "Primary Sound Driver",
            "Speakers (Realtek(R) Audio)",
            "LG ULTRAGEAR+ (NVIDIA High Defi",
            "SPDIF Interface (4- FX-AUDIO-DA",
        ]
        .iter()
        .map(|name| name.to_string())
        .collect()
    }

    #[test]
    fn default_or_blank_keeps_the_system_default_device() {
        assert_eq!(match_device("audio.output", Some("default"), &outputs()).unwrap(), None);
        assert_eq!(match_device("audio.output", Some("  "), &outputs()).unwrap(), None);
        assert_eq!(match_device("audio.output", None, &outputs()).unwrap(), None);
    }

    #[test]
    fn a_device_is_found_by_its_whole_name_or_a_part_of_it_in_any_case() {
        let found = |setting| match_device("audio.output", Some(setting), &outputs()).unwrap();
        assert_eq!(
            found("speakers (realtek(r) audio)").as_deref(),
            Some("Speakers (Realtek(R) Audio)")
        );
        assert_eq!(found("ultragear").as_deref(), Some("LG ULTRAGEAR+ (NVIDIA High Defi"));
        assert_eq!(found("FX-AUDIO").as_deref(), Some("SPDIF Interface (4- FX-AUDIO-DA"));
    }

    #[test]
    fn a_device_that_is_gone_gives_way_to_the_system_default_with_a_warning() {
        let mut warnings = Vec::new();
        let mut warn = |message: &str| warnings.push(message.to_string());
        assert_eq!(
            match_device_or_default("audio.output", Some("Headset"), &outputs(), &mut warn),
            None
        );
        assert_eq!(
            match_device_or_default("audio.output", Some("speakers"), &outputs(), &mut warn).as_deref(),
            Some("Speakers (Realtek(R) Audio)")
        );
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn no_match_or_several_matches_are_refused_with_the_devices_listed() {
        let Err(MediaError::InvalidArgument(none)) = match_device("audio.input", Some("headset"), &outputs()) else {
            panic!("expected a refusal");
        };
        assert!(
            none.contains("audio.input") && none.contains("Speakers (Realtek(R) Audio)"),
            "{none}"
        );
        let Err(MediaError::InvalidArgument(several)) = match_device("audio.output", Some("("), &outputs()) else {
            panic!("expected a refusal");
        };
        assert!(several.contains("audio.output"), "{several}");
    }

    #[test]
    #[ignore = "plays a tone on the default output device"]
    fn plays_a_one_second_tone_on_the_default_device() {
        let mixer = CpalMixer::open_device(None).unwrap();
        println!("playing on {} at {:?}", mixer.device_name(), mixer.format());
        let line = mixer.open(44_100, 2, 200).unwrap();
        let tone: Vec<i16> = (0..44_100)
            .flat_map(|i| {
                let sample = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 6000.0) as i16;
                [sample, sample]
            })
            .collect();
        let start = Instant::now();
        line.write(&tone);
        while line.pending_frames() > 0 && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(10));
        }
        let elapsed = start.elapsed();
        assert_eq!(line.played_frames(), 44_100);
        assert!(
            elapsed >= Duration::from_millis(900) && elapsed < Duration::from_secs(3),
            "{elapsed:?}"
        );
        line.close();
        assert_eq!(mixer.open_lines(), 0);
    }
}
