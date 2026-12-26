// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlayMediaEngine.kt).

use std::sync::Arc;

use cars_core::Diag;
use cars_plist::Dict;

use crate::{AudioFormat, MicrophoneConfig, MicrophoneUplink, VideoCodec};

/// Identity of one CarPlay audio stream: the stream type plus its CarPlay audio type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AudioStreamId {
    pub stream_type: i32,
    pub audio_type: String,
}

/// Rendering seam for the decrypted CarPlay media streams. Every method has an empty default.
///
/// Callbacks can run on session control, media stream, or timer threads. The media engine serializes its sink control
/// callbacks across sessions. A callback must return without waiting for another thread that can enter the media
/// handler, including a control thread processing session shutdown.
pub trait MediaSink: Send + Sync {
    fn on_video_codec(&self, stream_type: i32, codec: VideoCodec) {
        let _ = (stream_type, codec);
    }

    fn on_video_view_area(&self, _stream_type: i32, _area: Option<[u16; 6]>) {}

    fn on_video_config(&self, stream_type: i32, codec_data: &[u8]) {
        let _ = (stream_type, codec_data);
    }

    /// A frame with the iPhone's frame time and its arrival time (`cars_core::time::nano_time`).
    fn on_video_frame(&self, stream_type: i32, annex_b: Vec<u8>, sender_nanos: u64, arrival_nanos: u64) {
        let _ = (stream_type, annex_b, sender_nanos, arrival_nanos);
    }

    fn set_video_recovery_handler(&self, stream_type: i32, handler: Option<Arc<dyn Fn() + Send + Sync>>) {
        let _ = (stream_type, handler);
    }

    fn set_video_diagnostic_handler(&self, stream_type: i32, handler: Option<Diag>) {
        let _ = (stream_type, handler);
    }

    fn on_screen_stream_active(&self, stream_type: i32, active: bool) {
        let _ = (stream_type, active);
    }

    fn on_audio_started(&self, id: &AudioStreamId, format: &AudioFormat, first_sample: u32) {
        let _ = (id, format, first_sample);
    }

    fn on_audio_rtp(&self, id: &AudioStreamId, format: &AudioFormat, rtp: &[u8], sample: u32) {
        let _ = (id, format, rtp, sample);
    }

    fn on_audio_stopped(&self, id: &AudioStreamId) {
        let _ = id;
    }

    /// `uplink` belongs to the session that set the stream up: keep it with the stream, not the sink.
    fn on_microphone_started(&self, id: &AudioStreamId, config: &MicrophoneConfig, uplink: &MicrophoneUplink) {
        let _ = (id, config, uplink);
    }

    fn on_microphone_stopped(&self, id: &AudioStreamId) {
        let _ = id;
    }

    fn on_iap_message(&self, bytes: &[u8]) {
        let _ = bytes;
    }

    /// The iPhone asked the car to duck its other audio for a navigation prompt (true), or to restore it.
    fn on_audio_duck(&self, ducked: bool, params: &Dict) {
        let _ = (ducked, params);
    }
}
