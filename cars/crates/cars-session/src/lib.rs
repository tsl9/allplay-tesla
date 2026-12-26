// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/WirelessParts.kt, io/github/numberonebot/chairplay/session/WirelessBootstrap.kt).

pub mod carplay;
pub mod commands;
pub mod data;
pub mod discovery;
pub mod listener;
pub mod network;
pub mod phone;
pub mod trace_redaction;
pub mod wired;
pub mod wireless;

use std::sync::Arc;

use cars_airplay::{AirPlayIcon, AirPlayIdentity, PairingStore};
use cars_iap2::Iap2WirelessSecurity;

pub use cars_platform::PairingPrompt;
pub use network::hotspot::{WirelessHotspotBackend, WirelessHotspotInfo, WirelessHotspotManager};
pub use phone::{
    CallKey, ClusterSpec, KnobInput, LinkStatus, MediaKey, PhoneConnection, PhoneControl, PhoneLink, ScreenSpec,
    TOUCH_CONTACTS, TouchPoint,
};
pub use wired::bootstrap::WiredBootstrap;
pub use wired::parts::WiredParts;
pub use wireless::bootstrap::WirelessBootstrap;
pub use wireless::parts::WirelessParts;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Iap2(#[from] cars_iap2::Iap2Error),
    #[error(transparent)]
    AirPlay(#[from] cars_airplay::AirPlayError),
    #[error(transparent)]
    Usb(#[from] cars_usb::UsbError),
    #[error(transparent)]
    Mfi(#[from] cars_mfi::MfiError),
    #[error(transparent)]
    Media(#[from] cars_media::MediaError),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    Closed(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    IllegalState(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The Wi-Fi network the phone joins: the PC's own, named in the configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct WifiConfig {
    pub ssid: String,
    pub passphrase: String,
    pub security: Iap2WirelessSecurity,
    /// The network interface to serve on, by name; None picks the first usable one.
    pub interface: Option<String>,
}

impl std::fmt::Debug for WifiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WifiConfig")
            .field("ssid", &self.ssid)
            .field("passphrase", &"<redacted>")
            .field("security", &self.security)
            .field("interface", &self.interface)
            .finish()
    }
}

/// One bring-up's reading of the settings.
#[derive(Clone)]
pub struct SessionConfig {
    pub device_name: String,
    /// The label of the button on the CarPlay home screen where a car shows its maker's (car.label).
    pub car_label: String,
    /// That button's icon (car.icon); empty leaves the button out (car.button off).
    pub car_icons: Vec<AirPlayIcon>,
    pub screen: ScreenSpec,
    /// The instrument cluster screen offered to the phone; None offers none.
    pub cluster: Option<ClusterSpec>,
    pub identity: AirPlayIdentity,
    pub pairings: Arc<PairingStore>,
    pub wifi: Option<WifiConfig>,
    pub iphone_bluetooth_address: Option<String>,
    pub hevc: bool,
    pub microphone: bool,
    pub buffered_music: bool,
    pub speech_without_8_and_16_khz: bool,
    pub right_hand_drive: bool,
    pub join_timeout_millis: u64,
}
