// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/AudioOutput.kt, io/github/numberonebot/chairplay/media/VideoDecoder.kt).

pub mod buffered_output;
pub mod codec_support;
pub mod ducking;
pub mod lines;
pub mod microphone;
pub mod mixer;
pub mod opus_encoder;
pub mod output;
pub mod pcm_decoders;
pub mod realtime_output;
pub mod renderer;
pub mod sink;
pub mod video;
pub mod voice_streams;
pub mod volume;

use std::sync::Arc;

use cars_core::Closeable;

pub use sink::CarPlayMediaSink;
pub use video::{ColorMatrix, ColorRange, ColorSpace, PixelFormat, VideoDecoder, VideoFrame};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("{0}")]
    Decode(String),
    #[error("{0}")]
    Device(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    IllegalState(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Which screen a phone's stream draws: the car's main display or its instrument cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScreenKind {
    Main,
    Cluster,
}

/// Implemented by the window in cars-app.
pub trait VideoOutput: Send + Sync {
    fn present(&self, screen: ScreenKind, frame: VideoFrame);
    fn active(&self, screen: ScreenKind, active: bool);
}

pub trait PcmDecoder: Send {
    /// Interleaved samples.
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<i16>, MediaError>;
}

/// One stream on the mixer; replaces a Java Sound line.
pub trait PcmLine: Send + Sync {
    /// Blocks while the line's buffer is full.
    fn write(&self, pcm: &[i16]);
    fn pending_frames(&self) -> u64;
    fn played_frames(&self) -> u64;
    fn flush(&self);
    fn close(&self);
}

pub trait PcmLineFactory: Send + Sync {
    fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError>;
}

/// Captures at the stream's rate, mono or stereo, in frames of fixed length.
pub trait MicrophoneSource: Send + Sync {
    fn start(
        &self,
        sample_rate: u32,
        channels: u16,
        frame_millis: u32,
        on_frame: Box<dyn FnMut(&[i16]) + Send>,
    ) -> Result<Box<dyn Closeable>, MediaError>;
}
