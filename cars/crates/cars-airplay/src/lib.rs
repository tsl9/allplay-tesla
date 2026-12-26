// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt, com/shilapi/xcertplay/airplay/AirPlayTcpAccepted.kt).

pub mod audio_stream;
pub mod auth_setup;
pub mod buffered_audio;
pub mod config;
pub mod control_cipher;
pub mod diagnostics;
pub mod display;
pub mod feedback_position;
pub mod hid;
pub mod iap_tunnel;
pub mod iap_tunnel_stream;
pub mod info_plist;
mod java_math;
pub mod media_engine;
pub mod microphone;
pub mod ntp_clock;
pub mod pairing;
pub mod rtp_clock_probe;
pub mod rtsp;
pub mod screen_stream;
pub mod session;
pub mod sink;
pub mod stats;
pub mod touch_slots;
pub mod video_in_car;
pub mod video_settings_channel;

#[cfg(test)]
mod vector_json;

pub use audio_stream::{AudioCodecKind, AudioFormat};
pub use config::{AirPlayConfig, AirPlayDisplayConfig, AirPlayIcon, AirPlayInsets, AirPlayViewArea};
pub use hid::{AirPlayContact, AirPlayKnobState};
pub use info_plist::AirPlayInfoPlist;
pub use media_engine::CarPlayMediaEngine;
pub use microphone::{MicrophoneConfig, MicrophoneUplink};
pub use pairing::identity::AirPlayIdentity;
pub use pairing::store::PairingStore;
pub use screen_stream::VideoCodec;
pub use session::{
    AirPlayDeviceInfo, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener, IapTunnelHandler, Session,
    SessionHandle,
};
pub use sink::{AudioStreamId, MediaSink};

#[derive(Debug, thiserror::Error)]
pub enum AirPlayError {
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Pairing(String),
    #[error("{0}")]
    Authentication(String),
    #[error("{0}")]
    Closed(String),
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    IllegalState(String),
    #[error(transparent)]
    Crypto(#[from] cars_crypto::CryptoError),
    #[error(transparent)]
    Plist(#[from] cars_plist::PlistError),
    #[error(transparent)]
    Mfi(#[from] cars_mfi::MfiError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Identity of one AirPlay session, replacing Kotlin object identity (`session === other`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

impl SessionId {
    pub fn next() -> Self {
        Self(cars_core::token::next())
    }
}

/// A separate identity per bind, so an old accept or cleanup never acts on a new listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AirPlayListenerIdentity {
    pub generation: u32,
    pub id: u64,
}

impl AirPlayListenerIdentity {
    pub fn new(generation: u32) -> Self {
        Self {
            generation,
            id: cars_core::token::next(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AirPlayTcpAccepted {
    pub listener: AirPlayListenerIdentity,
    pub internal: bool,
    pub accepted_at_nanos: u64,
}
