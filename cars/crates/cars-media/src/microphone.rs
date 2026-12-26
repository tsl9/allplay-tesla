// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/media/MicrophoneCaptureStats.kt) and ChairPlay (io/github/numberonebot/chairplay/media/MicrophoneSender.kt).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use cars_airplay::microphone::{MicrophoneCounters, MicrophonePacketizer};
use cars_airplay::{AudioCodecKind, MicrophoneConfig, MicrophoneUplink};
use cars_core::net::UdpSock;
use cars_core::{Closeable, Diag};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use parking_lot::Mutex;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction};

use crate::opus_encoder::OpusFrameEncoder;
use crate::{MediaError, MicrophoneSource};

pub type Capture = Box<dyn FnMut() -> Option<Vec<u8>> + Send>;
pub type SendPacket = Box<dyn FnMut(&[u8]) -> std::io::Result<()> + Send>;
pub type Encode = Box<dyn FnMut(&[u8]) -> Vec<Vec<u8>> + Send>;
pub type Release = Arc<dyn Fn() + Send + Sync>;
pub type FailureHandler = Arc<dyn Fn(&MediaError) + Send + Sync>;

/// Opens the uplink for one microphone stream, or returns None after logging why not. The caller starts and
/// closes the sender it gets.
pub type MicrophoneOpener =
    Arc<dyn Fn(&MicrophoneConfig, &MicrophoneUplink, &Diag) -> Option<MicrophoneSender> + Send + Sync>;

/// Capture-thread counters. Never holds PCM, encoded packets, keys or the endpoint.
#[derive(Debug, Default)]
pub struct MicrophoneStats {
    frames: AtomicU64,
    encoded_frames: AtomicU64,
    empty_encoded_frames: AtomicU64,
    udp_sent: AtomicU64,
    send_errors: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicrophoneCounts {
    pub frames: u64,
    pub encoded_frames: u64,
    pub empty_encoded_frames: u64,
    pub udp_sent: u64,
    pub send_errors: u64,
}

impl MicrophoneStats {
    pub fn counts(&self) -> MicrophoneCounts {
        MicrophoneCounts {
            frames: self.frames.load(Ordering::Relaxed),
            encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
            empty_encoded_frames: self.empty_encoded_frames.load(Ordering::Relaxed),
            udp_sent: self.udp_sent.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
        }
    }
}

struct PumpParts {
    capture: Capture,
    send: SendPacket,
    encode: Encode,
}

struct Worker {
    handle: JoinHandle<()>,
    done: Receiver<()>,
}

/// Seals each captured frame the way MicrophoneUplink does on Android (big-endian PCM body, or the Opus packets
/// `encode` makes of it, one [MicrophoneCounters] per stream) and hands the packet to `send`. `capture` blocks
/// until a whole frame of `config.frame_bytes()` little-endian PCM is ready and returns None when capture has
/// ended; both are injected so tests never touch a sound device or a socket. `release` frees the device and
/// socket; it must be idempotent and unblock a pending `capture`, and runs when the loop ends or on close.
pub struct MicrophoneSender {
    config: Arc<MicrophoneConfig>,
    parts: Mutex<Option<PumpParts>>,
    release: Release,
    on_failure: FailureHandler,
    log: Diag,
    running: Arc<AtomicBool>,
    stats: Arc<MicrophoneStats>,
    worker: Mutex<Option<Worker>>,
}

impl MicrophoneSender {
    pub const JOIN_MILLIS: u64 = 1_000;

    pub fn new(
        config: MicrophoneConfig,
        capture: impl FnMut() -> Option<Vec<u8>> + Send + 'static,
        send: impl FnMut(&[u8]) -> std::io::Result<()> + Send + 'static,
    ) -> Self {
        Self {
            config: Arc::new(config),
            parts: Mutex::new(Some(PumpParts {
                capture: Box::new(capture),
                send: Box::new(send),
                encode: Box::new(|_| Vec::new()),
            })),
            release: Arc::new(|| {}),
            on_failure: Arc::new(|_| {}),
            log: Arc::new(|_| {}),
            running: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(MicrophoneStats::default()),
            worker: Mutex::new(None),
        }
    }

    pub fn with_release(mut self, release: impl Fn() + Send + Sync + 'static) -> Self {
        self.release = Arc::new(release);
        self
    }

    pub fn with_on_failure(mut self, on_failure: impl Fn(&MediaError) + Send + Sync + 'static) -> Self {
        self.on_failure = Arc::new(on_failure);
        self
    }

    /// Turns a captured frame into Opus packets; used only when the iPhone chose Opus for this stream.
    pub fn with_encode(self, encode: impl FnMut(&[u8]) -> Vec<Vec<u8>> + Send + 'static) -> Self {
        if let Some(parts) = self.parts.lock().as_mut() {
            parts.encode = Box::new(encode);
        }
        self
    }

    pub fn with_log(mut self, log: Diag) -> Self {
        self.log = log;
        self
    }

    pub fn config(&self) -> &MicrophoneConfig {
        &self.config
    }

    pub fn stats(&self) -> MicrophoneCounts {
        self.stats.counts()
    }

    pub fn start(&self) {
        let mut worker = self.worker.lock();
        if worker.is_some() {
            return;
        }
        let Some(parts) = self.parts.lock().take() else {
            return;
        };
        self.running.store(true, Ordering::SeqCst);
        let (done_tx, done_rx) = bounded::<()>(0);
        let pump = Pump {
            config: self.config.clone(),
            release: self.release.clone(),
            on_failure: self.on_failure.clone(),
            log: self.log.clone(),
            running: self.running.clone(),
            stats: self.stats.clone(),
            _done: done_tx,
        };
        let spawned = std::thread::Builder::new()
            .name("microphone-uplink".to_owned())
            .spawn(move || pump.run(parts));
        match spawned {
            Ok(handle) => {
                *worker = Some(Worker { handle, done: done_rx });
            }
            Err(error) => {
                self.running.store(false, Ordering::SeqCst);
                (self.release)();
                (self.on_failure)(&MediaError::Io(error));
            }
        }
    }

    fn worker_thread(&self) -> Option<(ThreadId, Receiver<()>)> {
        self.worker
            .lock()
            .as_ref()
            .map(|worker| (worker.handle.thread().id(), worker.done.clone()))
    }
}

impl Closeable for MicrophoneSender {
    fn close(&self) {
        self.running.store(false, Ordering::SeqCst);
        (self.release)();
        if let Some((thread, done)) = self.worker_thread()
            && thread != std::thread::current().id()
        {
            let _ = done.recv_timeout(Duration::from_millis(Self::JOIN_MILLIS));
        }
    }
}

impl Drop for MicrophoneSender {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        (self.release)();
    }
}

struct Pump {
    config: Arc<MicrophoneConfig>,
    release: Release,
    on_failure: FailureHandler,
    log: Diag,
    running: Arc<AtomicBool>,
    stats: Arc<MicrophoneStats>,
    _done: Sender<()>,
}

impl Pump {
    fn run(self, mut parts: PumpParts) {
        let result = self.pump(&mut parts);
        if let Err(error) = result
            && self.running.load(Ordering::SeqCst)
        {
            // A failure after close() is just the device or socket being torn down under the loop.
            (self.on_failure)(&error);
        }
        self.running.store(false, Ordering::SeqCst);
        (self.release)();
        self.report_end();
    }

    fn pump(&self, parts: &mut PumpParts) -> Result<(), MediaError> {
        let config = &*self.config;
        let mut counters = MicrophoneCounters::default();
        while self.running.load(Ordering::SeqCst) {
            let Some(frame) = (parts.capture)() else {
                break;
            };
            self.stats.frames.fetch_add(1, Ordering::Relaxed);
            // As MicrophoneUplink.sendFrame: an Opus frame the encoder dropped sends nothing.
            let bodies = if config.codec == AudioCodecKind::Opus {
                let bodies = (parts.encode)(&frame);
                self.stats.encoded_frames.fetch_add(1, Ordering::Relaxed);
                if bodies.is_empty() {
                    self.stats.empty_encoded_frames.fetch_add(1, Ordering::Relaxed);
                }
                bodies
            } else {
                vec![MicrophonePacketizer::to_wire_pcm(&frame)]
            };
            for body in bodies {
                let packet = MicrophonePacketizer::seal_packet(
                    &config.key,
                    config.payload_type,
                    &mut counters,
                    &body,
                    config.rtp_samples_per_packet(),
                )
                .map_err(|error| MediaError::IllegalState(error.to_string()))?;
                if let Err(error) = (parts.send)(&packet) {
                    self.stats.send_errors.fetch_add(1, Ordering::Relaxed);
                    return Err(MediaError::Io(error));
                }
                if self.stats.udp_sent.fetch_add(1, Ordering::Relaxed) == 0 {
                    (self.log)(&format!(
                        "Microphone: first packet type={} codec={:?} rate={} channels={} clock={} bytes={}",
                        config.audio_type,
                        config.codec,
                        config.sample_rate,
                        config.channels,
                        config.rtp_clock_rate(),
                        packet.len()
                    ));
                }
            }
        }
        Ok(())
    }

    fn report_end(&self) {
        let counts = self.stats.counts();
        (self.log)(&format!(
            "Microphone: stats type={} codec={:?} frames={} encodedFrames={} emptyEncodedFrames={} udpSent={} \
             sendErrors={} ended=true",
            self.config.audio_type,
            self.config.codec,
            counts.frames,
            counts.encoded_frames,
            counts.empty_encoded_frames,
            counts.udp_sent,
            counts.send_errors
        ));
    }
}

const LINE_BUFFER_FRAMES: usize = 4;
const CAPTURE_POLL_MILLIS: u64 = 100;
/// Upstream CarPlayMediaEngine chooses the bitrate from the negotiated Opus rate.
const DEFAULT_OPUS_BITRATE: u32 = 48_000;
const OPUS_FRAME_MILLIS: u32 = 20;

/// Opens `source` at the rate the iPhone asked for and a socket on the uplink's network to its destination, or
/// returns None after logging why not. A device that cannot open fails this stream and leaves the session running.
pub fn open_microphone_sender(
    config: &MicrophoneConfig,
    uplink: &MicrophoneUplink,
    log: &Diag,
    source: &dyn MicrophoneSource,
) -> Option<MicrophoneSender> {
    open_microphone_sender_from(config, uplink, log, source, &[SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)])
}

/// Use only the local endpoints assigned to the application's dedicated interface.
pub fn open_microphone_sender_from(
    config: &MicrophoneConfig, uplink: &MicrophoneUplink, log: &Diag,
    source: &dyn MicrophoneSource, local: &[SocketAddr],
) -> Option<MicrophoneSender> {
    let socket: Arc<dyn UdpSock> = match local.iter().find_map(|&addr|uplink.net().udp_bind(addr).ok()) {
        Some(socket) => Arc::from(socket),
        None => {
            log("microphone: no local socket");
            return None;
        }
    };
    let encoder = if config.codec == AudioCodecKind::Opus {
        let report = log.clone();
        let handler = Arc::new(move |message: &str, error: &str| report(&format!("microphone: {message}: {error}")));
        match OpusFrameEncoder::with_error_handler(config.bitrate.unwrap_or(DEFAULT_OPUS_BITRATE), handler) {
            Ok(encoder) => Some(Arc::new(Mutex::new(Some(encoder)))),
            Err(error) => {
                socket.close();
                log(&format!("microphone: Opus encoder is unavailable: {error}"));
                return None;
            }
        }
    } else {
        None
    };

    let (frames_tx, frames_rx) = bounded::<Vec<u8>>(LINE_BUFFER_FRAMES);
    let frame_millis = if config.codec == AudioCodecKind::Opus {
        OPUS_FRAME_MILLIS
    } else {
        config.frame_millis
    };
    let overruns = Arc::new(AtomicU64::new(0));
    let counted = overruns.clone();
    let on_frame = Box::new(move |pcm: &[i16]| {
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for sample in pcm {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        if let Err(TrySendError::Full(_)) = frames_tx.try_send(bytes) {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });
    let capture_handle = match source.start(config.sample_rate, config.channels, frame_millis, on_frame) {
        Ok(handle) => handle,
        Err(error) => {
            socket.close();
            log(&format!("microphone: cannot open input: {error}"));
            return None;
        }
    };

    let released = Arc::new(AtomicBool::new(false));
    let capture_released = released.clone();
    let capture = move || {
        loop {
            if capture_released.load(Ordering::SeqCst) {
                return None;
            }
            match frames_rx.recv_timeout(Duration::from_millis(CAPTURE_POLL_MILLIS)) {
                Ok(frame) => return Some(frame),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
    };
    let destination = uplink.destination();
    let send_socket = socket.clone();
    let send = move |packet: &[u8]| send_socket.send_to(packet, destination).map(|_| ());
    let release_encoder = encoder.clone();
    let release_log = log.clone();
    let capture_handle = Mutex::new(Some(capture_handle));
    let release = move || {
        if released.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(handle) = capture_handle.lock().take() {
            handle.close();
        }
        socket.close();
        if let Some(encoder) = release_encoder.as_ref()
            && let Some(mut encoder) = encoder.lock().take()
        {
            encoder.close();
        }
        let dropped = overruns.load(Ordering::Relaxed);
        if dropped > 0 {
            release_log(&format!(
                "microphone: {dropped} captured frames dropped while the uplink was behind"
            ));
        }
    };
    let failure_log = log.clone();
    let mut sender = MicrophoneSender::new(config.clone(), capture, send)
        .with_release(release)
        .with_on_failure(move |error| failure_log(&format!("microphone: uplink ended: {error}")))
        .with_log(log.clone());
    if let Some(encoder) = encoder {
        sender = sender.with_encode(move |pcm| {
            encoder
                .lock()
                .as_mut()
                .map(|encoder| encoder.encode(pcm))
                .unwrap_or_default()
        });
    }
    Some(sender)
}

/// The [MicrophoneOpener] the media sink uses: capture from `source`, packets over each stream's own uplink.
pub fn microphone_opener(source: Arc<dyn MicrophoneSource>) -> MicrophoneOpener {
    Arc::new(move |config, uplink, log| open_microphone_sender(config, uplink, log, source.as_ref()))
}

const RESAMPLER_CHUNK_FRAMES: usize = 256;
const SINC_LEN: usize = 64;

/// Turns device audio (interleaved f32 at the device's rate and channel count) into exact frames of i16 at the
/// requested rate and channel count.
pub struct CaptureConverter {
    device_channels: usize,
    channels: usize,
    resampler: Option<Async<f32>>,
    pending: Vec<f32>,
    resampled: Vec<f32>,
    resampled_capacity: usize,
    frame: Vec<i16>,
    frame_samples: usize,
    on_frame: Box<dyn FnMut(&[i16]) + Send>,
}

impl CaptureConverter {
    pub fn new(
        device_rate: u32,
        device_channels: u16,
        sample_rate: u32,
        channels: u16,
        frame_millis: u32,
        on_frame: Box<dyn FnMut(&[i16]) + Send>,
    ) -> Result<Self, MediaError> {
        if device_rate == 0 || device_channels == 0 || sample_rate == 0 || channels == 0 || frame_millis == 0 {
            return Err(MediaError::InvalidArgument(format!(
                "microphone format {sample_rate} Hz x{channels} {frame_millis} ms from {device_rate} Hz x{device_channels}"
            )));
        }
        let channel_count = usize::from(channels);
        let frame_frames = (u64::from(sample_rate) * u64::from(frame_millis) / 1000).max(1);
        let frame_samples = usize::try_from(frame_frames)
            .unwrap_or(usize::MAX)
            .saturating_mul(channel_count);
        let (resampler, resampled_capacity) = if device_rate == sample_rate {
            (None, 0)
        } else {
            let ratio = f64::from(sample_rate) / f64::from(device_rate);
            let parameters = SincInterpolationParameters::new(SINC_LEN, WindowFunction::BlackmanHarris2);
            let resampler = Async::<f32>::new_sinc(
                ratio,
                1.0,
                &parameters,
                RESAMPLER_CHUNK_FRAMES,
                channel_count,
                FixedAsync::Input,
            )
            .map_err(|error| {
                MediaError::Unsupported(format!("resampling {device_rate} Hz to {sample_rate} Hz: {error}"))
            })?;
            let capacity = resampler.output_frames_max();
            (Some(resampler), capacity)
        };
        Ok(Self {
            device_channels: usize::from(device_channels),
            channels: channel_count,
            resampler,
            pending: Vec::with_capacity(RESAMPLER_CHUNK_FRAMES * channel_count * 8),
            resampled: vec![0.0; resampled_capacity * channel_count],
            resampled_capacity,
            frame: Vec::with_capacity(frame_samples),
            frame_samples,
            on_frame,
        })
    }

    pub fn push(&mut self, device: &[f32]) {
        for frame in device.chunks_exact(self.device_channels) {
            if self.channels == 1 {
                let sum: f32 = frame.iter().sum();
                self.pending.push(sum / self.device_channels as f32);
            } else {
                let last = self.device_channels - 1;
                for channel in 0..self.channels {
                    self.pending.push(frame.get(channel.min(last)).copied().unwrap_or(0.0));
                }
            }
        }
        if self.resampler.is_none() {
            let pending = std::mem::take(&mut self.pending);
            self.emit(&pending);
            self.pending = pending;
            self.pending.clear();
            return;
        }
        self.resample();
    }

    fn resample(&mut self) {
        let channels = self.channels;
        loop {
            let Some(resampler) = self.resampler.as_mut() else {
                return;
            };
            let needed = resampler.input_frames_next();
            if self.pending.len() < needed * channels {
                return;
            }
            let Some(chunk) = self.pending.get(..needed * channels) else {
                return;
            };
            let Ok(input) = InterleavedSlice::new(chunk, channels, needed) else {
                return;
            };
            let Ok(mut output) = InterleavedSlice::new_mut(&mut self.resampled[..], channels, self.resampled_capacity)
            else {
                return;
            };
            let Ok((consumed, produced)) = resampler.process_into_buffer(&input, &mut output, None) else {
                self.pending.clear();
                return;
            };
            let resampled = std::mem::take(&mut self.resampled);
            if let Some(samples) = resampled.get(..produced * channels) {
                self.emit(samples);
            }
            self.resampled = resampled;
            self.pending.drain(..(consumed * channels).min(self.pending.len()));
            if consumed == 0 {
                return;
            }
        }
    }

    fn emit(&mut self, samples: &[f32]) {
        for sample in samples {
            let scaled = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            self.frame.push(scaled);
            if self.frame.len() == self.frame_samples {
                (self.on_frame)(&self.frame);
                self.frame.clear();
            }
        }
    }
}

struct CpalCapture {
    stream: Mutex<Option<cpal::Stream>>,
}

impl Closeable for CpalCapture {
    fn close(&self) {
        if let Some(stream) = self.stream.lock().take() {
            let _ = stream.pause();
        }
    }
}

/// [MicrophoneSource] on a cpal input stream of the chosen or the default device, resampled to the requested
/// rate, downmixed to the requested channels and cut into exact frames. No echo cancellation.
#[derive(Clone, Debug, Default)]
pub struct CpalMicrophone {
    device: Option<String>,
}

impl CpalMicrophone {
    /// `device` is a name exactly as [crate::mixer::AudioDevices::inputs] lists it, or None for the default one.
    pub fn new(device: Option<String>) -> Self {
        Self { device }
    }

    fn open_device(&self) -> Result<cpal::Device, MediaError> {
        let host = cpal::default_host();
        match self.device.as_deref() {
            None => host
                .default_input_device()
                .ok_or_else(|| MediaError::Device("no default audio input device".to_owned())),
            Some(name) => host
                .input_devices()
                .map_err(|error| MediaError::Device(error.to_string()))?
                .find(|candidate| device_name(candidate) == name)
                .ok_or_else(|| MediaError::Device(format!("no audio input device named \"{name}\""))),
        }
    }
}

impl MicrophoneSource for CpalMicrophone {
    fn start(
        &self,
        sample_rate: u32,
        channels: u16,
        frame_millis: u32,
        on_frame: Box<dyn FnMut(&[i16]) + Send>,
    ) -> Result<Box<dyn Closeable>, MediaError> {
        let device = self.open_device()?;
        let supported = device
            .default_input_config()
            .map_err(|error| MediaError::Device(error.to_string()))?;
        let converter = CaptureConverter::new(
            supported.sample_rate(),
            supported.channels(),
            sample_rate,
            channels,
            frame_millis,
            on_frame,
        )?;
        let sample_format = supported.sample_format();
        let config = supported.config();
        let stream = match sample_format {
            SampleFormat::I8 => build_input::<i8>(&device, config, converter),
            SampleFormat::I16 => build_input::<i16>(&device, config, converter),
            SampleFormat::I32 => build_input::<i32>(&device, config, converter),
            SampleFormat::I64 => build_input::<i64>(&device, config, converter),
            SampleFormat::U8 => build_input::<u8>(&device, config, converter),
            SampleFormat::U16 => build_input::<u16>(&device, config, converter),
            SampleFormat::U32 => build_input::<u32>(&device, config, converter),
            SampleFormat::U64 => build_input::<u64>(&device, config, converter),
            SampleFormat::F32 => build_input::<f32>(&device, config, converter),
            SampleFormat::F64 => build_input::<f64>(&device, config, converter),
            other => Err(MediaError::Unsupported(format!("audio input sample format {other}"))),
        }?;
        stream.play().map_err(|error| MediaError::Device(error.to_string()))?;
        tracing::info!(
            "microphone on {}: device {} Hz x{} {sample_format}, stream {sample_rate} Hz x{channels} {frame_millis} ms",
            device_name(&device),
            supported.sample_rate(),
            supported.channels()
        );
        Ok(Box::new(CpalCapture {
            stream: Mutex::new(Some(stream)),
        }))
    }
}

fn build_input<T: SizedSample + Send + 'static>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut converter: CaptureConverter,
) -> Result<cpal::Stream, MediaError>
where
    f32: FromSample<T>,
{
    let mut scratch: Vec<f32> = Vec::with_capacity(16_384);
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                scratch.clear();
                scratch.extend(data.iter().map(|sample| <f32 as FromSample<T>>::from_sample_(*sample)));
                converter.push(&scratch);
            },
            |error| tracing::warn!("microphone input stream error: {error}"),
            None,
        )
        .map_err(|error| MediaError::Device(error.to_string()))
}

fn device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|description| description.name().to_string())
        .unwrap_or_else(|_| device.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;

    use cars_airplay::audio_stream::{AudioStream, AudioStreamListener};
    use cars_core::net::{OsNetStack, ScopedAddress};
    use crossbeam_channel::unbounded;

    use super::*;

    fn loopback(port: u16) -> MicrophoneUplink {
        MicrophoneUplink::new(
            Arc::new(OsNetStack::new()),
            ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            port,
        )
    }

    fn config() -> MicrophoneConfig {
        MicrophoneConfig {
            audio_type: "speechRecognition".to_owned(),
            sample_rate: 16_000,
            channels: 1,
            payload_type: 103,
            frame_millis: 20,
            key: (0..32u8).collect(),
            codec: AudioCodecKind::Lpcm,
            bitrate: None,
            opus_clock_rate: MicrophoneConfig::OPUS_CAPTURE_RATE,
        }
    }

    fn samples(config: &MicrophoneConfig) -> u32 {
        config.sample_rate * config.frame_millis / 1000
    }

    fn frame(seed: u8) -> Vec<u8> {
        let length = samples(&config()) as usize * 2;
        (0..length)
            .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
            .collect()
    }

    fn queue(frames: Vec<Vec<u8>>) -> impl FnMut() -> Option<Vec<u8>> + Send + 'static {
        let mut queue = VecDeque::from(frames);
        move || queue.pop_front()
    }

    fn sink() -> (
        impl FnMut(&[u8]) -> std::io::Result<()> + Send + 'static,
        Receiver<Vec<u8>>,
    ) {
        let (tx, rx) = unbounded();
        (
            move |packet: &[u8]| {
                let _ = tx.send(packet.to_vec());
                Ok(())
            },
            rx,
        )
    }

    fn poll(rx: &Receiver<Vec<u8>>) -> Vec<u8> {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    #[test]
    fn sends_sealed_pcm_frames_at_frame_cadence() {
        let config = config();
        let frames: Vec<Vec<u8>> = (1..=3).map(frame).collect();
        let (send, sent) = sink();
        let sender = MicrophoneSender::new(config.clone(), queue(frames.clone()), send);
        sender.start();
        let packets: Vec<Vec<u8>> = (0..3).map(|_| poll(&sent)).collect();
        sender.close();

        let mut counters = MicrophoneCounters::default();
        for (index, frame) in frames.iter().enumerate() {
            let expected = MicrophonePacketizer::seal_packet(
                &config.key,
                config.payload_type,
                &mut counters,
                &MicrophonePacketizer::to_wire_pcm(frame),
                samples(&config),
            )
            .unwrap();
            assert_eq!(expected, packets[index], "packet {index}");
        }
        assert_eq!(3 * samples(&config), counters.timestamp);
    }

    // Siri at audioFormat 0x20000000: 48 kHz capture, Opus bodies, timestamps on the 24 kHz clock.
    #[test]
    fn sends_opus_bodies_stepped_on_the_negotiated_clock() {
        let opus = MicrophoneConfig {
            sample_rate: 48_000,
            codec: AudioCodecKind::Opus,
            opus_clock_rate: 24_000,
            ..config()
        };
        let frames: Vec<Vec<u8>> = (1..=3u8)
            .map(|seed| (0..opus.frame_bytes()).map(|b| (b as u8).wrapping_add(seed)).collect())
            .collect();
        let encoded = |pcm: &[u8]| vec![vec![0x78, pcm[0]]];
        let (send, sent) = sink();
        let sender = MicrophoneSender::new(opus.clone(), queue(frames.clone()), send).with_encode(encoded);
        sender.start();
        let packets: Vec<Vec<u8>> = (0..3).map(|_| poll(&sent)).collect();
        sender.close();

        let mut counters = MicrophoneCounters::default();
        for (index, frame) in frames.iter().enumerate() {
            let expected =
                MicrophonePacketizer::seal_packet(&opus.key, opus.payload_type, &mut counters, &encoded(frame)[0], 480)
                    .unwrap();
            assert_eq!(expected, packets[index], "packet {index}");
        }
        assert_eq!(3 * 480, counters.timestamp);
    }

    #[test]
    fn close_unblocks_a_capture_that_is_waiting_and_releases_once_the_loop_ends() {
        let (in_capture_tx, in_capture_rx) = bounded::<()>(1);
        let (gate_tx, gate_rx) = bounded::<()>(1);
        let released = Arc::new(AtomicUsize::new(0));
        let counted = released.clone();
        let sender = MicrophoneSender::new(
            config(),
            move || {
                let _ = in_capture_tx.try_send(());
                let _ = gate_rx.recv();
                None
            },
            |_: &[u8]| Ok(()),
        )
        .with_release(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = gate_tx.try_send(());
        });
        sender.start();
        in_capture_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        sender.close();
        assert!(released.load(Ordering::SeqCst) >= 1, "release ran");
    }

    #[test]
    fn a_failing_send_ends_the_uplink_and_reports_it() {
        let (failure_tx, failure_rx) = unbounded::<String>();
        let sender = MicrophoneSender::new(
            config(),
            || Some(frame(1)),
            |_: &[u8]| Err(std::io::Error::other("socket closed")),
        )
        .with_on_failure(move |error| {
            let _ = failure_tx.send(error.to_string());
        });
        sender.start();
        assert_eq!(
            "socket closed",
            failure_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        );
        sender.close();
        assert_eq!(1, sender.stats().send_errors);
    }

    #[test]
    fn the_first_packet_is_reported_once_and_the_end_with_its_counts() {
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = logs.clone();
        let (send, sent) = sink();
        let sender = MicrophoneSender::new(config(), queue((1..=3).map(frame).collect()), send)
            .with_log(Arc::new(move |message: &str| recorded.lock().push(message.to_owned())));
        sender.start();
        for _ in 0..3 {
            poll(&sent);
        }
        sender.close();
        let logs = logs.lock();
        let first: Vec<&String> = logs.iter().filter(|line| line.contains("first packet")).collect();
        assert_eq!(1, first.len(), "{logs:?}");
        assert!(first[0].contains("type=speechRecognition"), "{}", first[0]);
        assert!(
            logs.iter()
                .any(|line| line.contains("frames=3") && line.contains("udpSent=3") && line.contains("ended=true")),
            "{logs:?}"
        );
        assert_eq!(3, sender.stats().udp_sent);
    }

    struct FakeMicrophone {
        frames: Vec<Vec<i16>>,
        started: Mutex<Vec<(u32, u16, u32)>>,
        closed: Arc<AtomicBool>,
    }

    struct FakeCapture {
        closed: Arc<AtomicBool>,
    }

    impl Closeable for FakeCapture {
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    impl FakeMicrophone {
        fn new(frames: Vec<Vec<i16>>) -> Self {
            Self {
                frames,
                started: Mutex::new(Vec::new()),
                closed: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl MicrophoneSource for FakeMicrophone {
        fn start(
            &self,
            sample_rate: u32,
            channels: u16,
            frame_millis: u32,
            mut on_frame: Box<dyn FnMut(&[i16]) + Send>,
        ) -> Result<Box<dyn Closeable>, MediaError> {
            self.started.lock().push((sample_rate, channels, frame_millis));
            let frames = self.frames.clone();
            let closed = self.closed.clone();
            std::thread::spawn(move || {
                for frame in frames {
                    if closed.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    on_frame(&frame);
                }
            });
            Ok(Box::new(FakeCapture {
                closed: self.closed.clone(),
            }))
        }
    }

    struct Received {
        stream: AudioStream,
        packets: Receiver<Vec<u8>>,
    }

    struct Forward(Sender<Vec<u8>>);

    impl AudioStreamListener for Forward {
        fn on_rtp(&self, rtp: &[u8], _sample: u32) {
            let _ = self.0.send(rtp.to_vec());
        }
    }

    fn receiver(key: &[u8]) -> (Received, u16) {
        let stream = AudioStream::new(Arc::new(OsNetStack::new()), key.to_vec(), 100, Arc::new(|_| {}));
        let (tx, packets) = unbounded();
        let (port, _) = stream.listen(Arc::new(Forward(tx))).unwrap();
        (Received { stream, packets }, port)
    }

    struct Opened {
        sequence: u16,
        timestamp: u32,
        body: Vec<u8>,
    }

    fn receive(received: &Received) -> Opened {
        let rtp = received.packets.recv_timeout(Duration::from_secs(5)).unwrap();
        Opened {
            sequence: u16::from_be_bytes([rtp[2], rtp[3]]),
            timestamp: u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]),
            body: rtp[MicrophonePacketizer::RTP_HEADER_LEN..].to_vec(),
        }
    }

    fn quiet_log() -> Diag {
        Arc::new(|_| {})
    }

    #[test]
    fn opened_sender_seals_fake_microphone_frames_to_a_loopback_receiver() {
        let (received, port) = receiver(&config().key);
        let config = config();
        let frame_samples = samples(&config) as usize;
        let frames: Vec<Vec<i16>> = (0..3i16)
            .map(|seed| {
                (0..frame_samples as i16)
                    .map(|i| i.wrapping_mul(37).wrapping_add(seed))
                    .collect()
            })
            .collect();
        let microphone = Arc::new(FakeMicrophone::new(frames.clone()));
        let opener = microphone_opener(microphone.clone());
        let sender = opener(&config, &loopback(port), &quiet_log()).unwrap();
        sender.start();

        for (index, frame) in frames.iter().enumerate() {
            let opened = receive(&received);
            assert_eq!(index as u16, opened.sequence);
            assert_eq!(index as u32 * samples(&config), opened.timestamp);
            let expected: Vec<u8> = frame.iter().flat_map(|sample| sample.to_be_bytes()).collect();
            assert_eq!(expected, opened.body, "packet {index}");
        }
        sender.close();
        received.stream.close();
        assert_eq!(vec![(16_000, 1, 20)], *microphone.started.lock());
        assert!(microphone.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_microphone_that_cannot_start_opens_no_sender() {
        struct Broken;
        impl MicrophoneSource for Broken {
            fn start(
                &self,
                _: u32,
                _: u16,
                _: u32,
                _: Box<dyn FnMut(&[i16]) + Send>,
            ) -> Result<Box<dyn Closeable>, MediaError> {
                Err(MediaError::Device("no default audio input device".to_owned()))
            }
        }
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = logs.clone();
        let log: Diag = Arc::new(move |message: &str| recorded.lock().push(message.to_owned()));
        assert!(open_microphone_sender(&config(), &loopback(4000), &log, &Broken).is_none());
        assert_eq!(
            vec!["microphone: cannot open input: no default audio input device".to_owned()],
            *logs.lock()
        );
    }

    fn tone_frame(index: usize) -> Vec<i16> {
        (0..OpusFrameEncoder::FRAME_SAMPLES)
            .map(|i| {
                let t = (index * OpusFrameEncoder::FRAME_SAMPLES + i) as f64 / 48_000.0;
                (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn opus_frames_for_16_24_and_48_khz_streams_decode_to_audio_of_the_same_duration() {
        for clock_rate in [16_000u32, 24_000, 48_000] {
            let (received, port) = receiver(&config().key);
            let config = MicrophoneConfig {
                sample_rate: MicrophoneConfig::OPUS_CAPTURE_RATE,
                codec: AudioCodecKind::Opus,
                opus_clock_rate: clock_rate,
                ..config()
            };
            let microphone = Arc::new(FakeMicrophone::new((0..3).map(tone_frame).collect()));
            let sender = open_microphone_sender(&config, &loopback(port), &quiet_log(), microphone.as_ref()).unwrap();
            sender.start();

            let mut at_clock = opus::Decoder::new(clock_rate, opus::Channels::Mono).unwrap();
            let mut at_capture = opus::Decoder::new(48_000, opus::Channels::Mono).unwrap();
            let step = config.rtp_samples_per_packet();
            assert_eq!(clock_rate / 50, step);
            for index in 0..3u32 {
                let opened = receive(&received);
                assert_eq!(index * step, opened.timestamp, "{clock_rate} Hz packet {index}");
                let mut pcm = vec![0i16; 5760];
                let decoded = at_clock.decode(&opened.body, &mut pcm, false).unwrap();
                assert_eq!(step as usize, decoded, "{clock_rate} Hz packet {index}");
                let decoded = at_capture.decode(&opened.body, &mut pcm, false).unwrap();
                assert_eq!(OpusFrameEncoder::FRAME_SAMPLES, decoded);
            }
            sender.close();
            received.stream.close();
            assert_eq!(vec![(48_000, 1, 20)], *microphone.started.lock());
        }
    }

    fn collect_frames(
        device_rate: u32,
        device_channels: u16,
        sample_rate: u32,
        channels: u16,
        input: &[f32],
        chunk: usize,
    ) -> Vec<Vec<i16>> {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let recorded = frames.clone();
        let mut converter = CaptureConverter::new(
            device_rate,
            device_channels,
            sample_rate,
            channels,
            20,
            Box::new(move |frame| recorded.lock().push(frame.to_vec())),
        )
        .unwrap();
        for part in input.chunks(chunk * usize::from(device_channels)) {
            converter.push(part);
        }
        drop(converter);
        Arc::try_unwrap(frames).unwrap().into_inner()
    }

    #[test]
    fn capture_at_the_requested_rate_passes_samples_through_in_exact_frames() {
        let input: Vec<f32> = (0..16_000).map(|i| ((i % 200) as f32 - 100.0) / 128.0).collect();
        let frames = collect_frames(16_000, 1, 16_000, 1, &input, 333);
        assert_eq!(50, frames.len());
        assert!(frames.iter().all(|frame| frame.len() == 320));
        assert_eq!((input[1] * 32768.0).round() as i16, frames[0][1]);
        assert_eq!((input[15_999] * 32768.0).round() as i16, frames[49][319]);
    }

    #[test]
    fn stereo_capture_is_averaged_down_to_mono_and_mono_is_copied_to_stereo() {
        let stereo: Vec<f32> = (0..640).flat_map(|_| [1000.0 / 32768.0, 3000.0 / 32768.0]).collect();
        let mono = collect_frames(16_000, 2, 16_000, 1, &stereo, 100);
        assert_eq!(2, mono.len());
        assert!(mono.iter().flatten().all(|sample| *sample == 2000));

        let mono_in: Vec<f32> = (0..320).map(|i| i as f32 / 32768.0).collect();
        let stereo_out = collect_frames(16_000, 1, 16_000, 2, &mono_in, 64);
        assert_eq!(1, stereo_out.len());
        assert_eq!(640, stereo_out[0].len());
        assert_eq!(&[5, 5], &stereo_out[0][10..12]);
    }

    #[test]
    fn capture_at_another_rate_is_resampled_into_frames_of_the_requested_length() {
        for (device_rate, sample_rate, frame_samples) in [(48_000u32, 16_000u32, 320usize), (44_100, 24_000, 480)] {
            let input: Vec<f32> = (0..device_rate as usize * 2)
                .flat_map(|i| {
                    let sample = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / device_rate as f32).sin();
                    [sample, sample]
                })
                .collect();
            let frames = collect_frames(device_rate, 2, sample_rate, 1, &input, 512);
            assert!(frames.iter().all(|frame| frame.len() == frame_samples));
            assert!(
                (95..=100).contains(&frames.len()),
                "{device_rate} to {sample_rate}: {} frames",
                frames.len()
            );
            let peak = frames
                .iter()
                .flatten()
                .skip(2000)
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap();
            assert!((7000..=9400).contains(&peak), "peak {peak}");
        }
    }

    #[test]
    fn a_zero_format_is_rejected() {
        assert!(CaptureConverter::new(48_000, 2, 16_000, 0, 20, Box::new(|_| {})).is_err());
        assert!(CaptureConverter::new(0, 2, 16_000, 1, 20, Box::new(|_| {})).is_err());
    }

    #[test]
    #[ignore = "records from the default input device"]
    fn records_one_second_from_the_default_input_device() {
        let (tx, rx) = unbounded::<Vec<i16>>();
        let capture = CpalMicrophone::default()
            .start(
                16_000,
                1,
                20,
                Box::new(move |frame| {
                    let _ = tx.send(frame.to_vec());
                }),
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut frames = Vec::new();
        while frames.len() < 50 && std::time::Instant::now() < deadline {
            if let Ok(frame) = rx.recv_timeout(Duration::from_millis(100)) {
                frames.push(frame);
            }
        }
        capture.close();
        assert_eq!(50, frames.len(), "one second of 20 ms frames");
        assert!(frames.iter().all(|frame| frame.len() == 320));
        let peak = frames.iter().flatten().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        println!("recorded 1 s from the default input, peak {peak}");
    }
}
