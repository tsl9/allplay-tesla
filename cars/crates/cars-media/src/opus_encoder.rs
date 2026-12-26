// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/OpusFrameEncoder.kt).

use std::sync::Arc;

use opus::{Application, Bitrate, Channels, Encoder, Signal};

use crate::MediaError;

pub type OpusErrorHandler = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Encodes 20 ms of 48 kHz mono 16-bit little-endian PCM into one Opus packet, as upstream's
/// SoftwareOpusEncoder does. Wireless CarPlay sends Siri and calls as Opus.
pub struct OpusFrameEncoder {
    encoder: Option<Encoder>,
    on_error: OpusErrorHandler,
    output: Vec<u8>,
    samples: Vec<i16>,
    failures: u32,
}

impl OpusFrameEncoder {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const CHANNELS: usize = 1;
    pub const FRAME_SAMPLES: usize = 960;
    pub const FRAME_BYTES: usize = Self::FRAME_SAMPLES * Self::CHANNELS * 2;

    /// Upstream's choice: speech matched complexity 10 at about three quarters of its CPU time.
    const COMPLEXITY: i32 = 5;
    const MAX_PACKET_BYTES: usize = 1_275;
    const MAX_REPORTED_FAILURES: u32 = 3;

    pub fn new(bitrate: u32) -> Result<Self, MediaError> {
        Self::with_error_handler(bitrate, Arc::new(|_, _| {}))
    }

    pub fn with_error_handler(bitrate: u32, on_error: OpusErrorHandler) -> Result<Self, MediaError> {
        let opus_error = |error: opus::Error| MediaError::Unsupported(format!("Opus encoder: {error}"));
        let mut encoder = Encoder::new(Self::SAMPLE_RATE, Channels::Mono, Application::Voip).map_err(opus_error)?;
        let bits = i32::try_from(bitrate).unwrap_or(i32::MAX);
        encoder.set_bitrate(Bitrate::Bits(bits)).map_err(opus_error)?;
        encoder.set_complexity(Self::COMPLEXITY).map_err(opus_error)?;
        encoder.set_signal(Signal::Voice).map_err(opus_error)?;
        Ok(Self {
            encoder: Some(encoder),
            on_error,
            output: vec![0; Self::MAX_PACKET_BYTES],
            samples: vec![0; Self::FRAME_SAMPLES * Self::CHANNELS],
            failures: 0,
        })
    }

    /// One packet for a whole frame; nothing for a frame of another size or one that failed.
    pub fn encode(&mut self, pcm: &[u8]) -> Vec<Vec<u8>> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Vec::new();
        };
        if pcm.len() != Self::FRAME_BYTES {
            return Vec::new();
        }
        for (sample, pair) in self.samples.iter_mut().zip(pcm.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*pair);
        }
        match encoder.encode(&self.samples, &mut self.output) {
            Ok(length) if length > 0 => self
                .output
                .get(..length)
                .map(|packet| vec![packet.to_vec()])
                .unwrap_or_default(),
            Ok(_) => Vec::new(),
            Err(error) => {
                if self.failures < Self::MAX_REPORTED_FAILURES {
                    (self.on_error)("Opus encode failed", &error.to_string());
                }
                self.failures = self.failures.saturating_add(1);
                // The frame stopped part way through, so the next one starts from a clean encoder state.
                let _ = encoder.reset_state();
                Vec::new()
            }
        }
    }

    pub fn close(&mut self) {
        self.encoder = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(samples: usize) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let sample = (8000.0 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin()) as i16;
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        pcm
    }

    #[test]
    fn opus_encoder_turns_20_ms_of_speech_into_a_packet_that_decodes_back() {
        let mut encoder = OpusFrameEncoder::new(48_000).unwrap();
        let packets = encoder.encode(&tone(OpusFrameEncoder::FRAME_SAMPLES));
        assert_eq!(1, packets.len());
        let mut decoded = vec![0i16; 960];
        let samples = opus::Decoder::new(48_000, Channels::Mono)
            .unwrap()
            .decode(&packets[0], &mut decoded, false)
            .unwrap();
        assert_eq!(960, samples);
    }

    #[test]
    fn a_frame_of_another_size_encodes_to_nothing() {
        let mut encoder = OpusFrameEncoder::new(48_000).unwrap();
        assert!(encoder.encode(&tone(480)).is_empty());
        assert!(encoder.encode(&[]).is_empty());
    }

    #[test]
    fn a_closed_encoder_encodes_to_nothing() {
        let mut encoder = OpusFrameEncoder::new(24_000).unwrap();
        encoder.close();
        assert!(encoder.encode(&tone(OpusFrameEncoder::FRAME_SAMPLES)).is_empty());
    }
}
