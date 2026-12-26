// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/phone/LinkStatus.kt, io/github/numberonebot/chairplay/phone/PhoneConnection.kt, io/github/numberonebot/chairplay/phone/PhoneControl.kt, io/github/numberonebot/chairplay/phone/PhoneLink.kt, io/github/numberonebot/chairplay/phone/ScreenSpec.kt, io/github/numberonebot/chairplay/phone/ClusterSpec.kt, io/github/numberonebot/chairplay/phone/AltscreenContent.kt).

use std::sync::Arc;

use cars_core::Closeable;
use cars_media::ScreenKind;
use cars_platform::PairingPrompt;

/// How far a connection's bring-up got, for the start screen. A link that goes live is reported apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// Opening the PC's side: the network and the listeners the phone connects to.
    Starting,
    /// Calling the paired phone over Bluetooth.
    CallingPhone,
    /// The PC is pairing with the phone over Bluetooth before it can call it; the user is to do what `0` says.
    BluetoothPairing(PairingPrompt),
    /// The phone answered and is to join the Wi-Fi; a new one asks the driver to accept the car first.
    Joining { known_phone: bool },
    /// Wired: waiting for the user to trust this computer on the phone.
    Pairing,
    /// Wired: opening the iAP2 control channel.
    ConnectingControl,
    /// The bring-up failed for `message`; the next one starts after `retry_millis`.
    Failed { message: String, retry_millis: u64 },
    /// Wired: the iPhone will not start CarPlay until it is unlocked. Bring-ups go on every `retry_millis`
    /// without reporting [`LinkStatus::Starting`] or [`LinkStatus::ConnectingControl`] again.
    Locked { retry_millis: u64 },
}

/// How many fingers the phone's touchscreen takes at once; a [`TouchPoint`]'s `id` is below it.
pub const TOUCH_CONTACTS: usize = cars_airplay::hid::AirPlayHid::TOUCH_CONTACTS;

/// One finger on the picture: `x` and `y` in 0..1 of it, `down` while it touches. `id` is the finger's contact slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchPoint {
    pub id: i32,
    pub x: f64,
    pub y: f64,
    pub down: bool,
}

/// What the car's knob reports: the buttons held, the `x` and `y` tilt (-127..127) and the `wheel` steps
/// turned since the last report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KnobInput {
    pub select: bool,
    pub home: bool,
    pub back: bool,
    pub x: i8,
    pub y: i8,
    pub wheel: i8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaKey {
    Previous,
    PlayPause,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallKey {
    Answer,
    HangUp,
}

/// What the app asks of a connected phone, whatever its protocol.
pub trait PhoneControl: Send + Sync {
    /// `momentary` releases at once, as a wheel step does.
    fn knob(&self, input: KnobInput, momentary: bool);
    fn media(&self, key: MediaKey);
    fn call(&self, key: CallKey);
    fn voice_assistant(&self);
    fn touch(&self, points: &[TouchPoint]);
}

/// A live session with the phone: what the app asks of it while it lasts.
pub trait PhoneLink: Send + Sync {
    fn control(&self) -> Arc<dyn PhoneControl>;
    /// The phone's look, dark when `on`; true when it went out.
    fn night_mode(&self, on: bool) -> bool;
    /// Asks the phone for a keyframe of `screen`, at most once a second.
    fn keyframe(&self, screen: ScreenKind);
    /// The nano_time of the phone's last sign of life on this link, its start the first.
    fn heard_nanos(&self) -> u64;
    /// Asks the phone to draw its cluster view (`shown`) or to stop drawing it; true when the command went out.
    fn cluster_ui(&self, shown: bool) -> bool {
        let _ = shown;
        false
    }
}

/// The connection to the phone, whatever its protocol: it brings the link up, reports how far it got, and
/// every session end or failure brings it up again until `stop` or `close`.
pub trait PhoneConnection: Closeable {
    /// Brings the link up, unless it is already.
    fn start(&self);
    /// Ends the session or bring-up and starts the next.
    fn restart(&self);
    /// Ends the session or bring-up, and a failed one's retry with it, until the next `start`.
    fn stop(&self);
    /// Hears each bring-up's progress, on the bring-up's threads.
    fn set_on_status(&self, f: Arc<dyn Fn(LinkStatus) + Send + Sync>);
    /// Hears the link that went live, and None once it ends; one ended by `restart` or `stop` ends unheard.
    fn set_on_link(&self, f: Arc<dyn Fn(Option<Arc<dyn PhoneLink>>) + Send + Sync>);
}

/// Pixels at each edge of a screen, or of a part of it; all zero is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Insets {
    pub top: i32,
    pub bottom: i32,
    pub left: i32,
    pub right: i32,
}

impl Insets {
    pub fn is_none(&self) -> bool {
        self.top == 0 && self.bottom == 0 && self.left == 0 && self.right == 0
    }
}

/// Where the phone puts its dock: where it likes, on the driver's side, or at the bottom.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Dock {
    #[default]
    Auto,
    Driver,
    Bottom,
}

/// What the screen's touch can do: swipe and tap, only tap, or nothing (a mouse, where the knob is the
/// primary input and clicks still reach the phone as taps).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TouchMode {
    #[default]
    Swipe,
    Tap,
    None,
}

/// The car's main screen as the phone is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenSpec {
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    /// Width and height in millimetres, from which the phone picks its scale.
    pub physical_mm: (i32, i32),
    pub safe: Insets,
    pub rounded_corners: bool,
    pub dock: Dock,
    pub touch: TouchMode,
    pub draw_outside_safe: bool,
}

/// A part of a screen's frame a view can show in; with `safe`, the insets from the whole frame its content
/// keeps inside, else those of the screen clipped to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScreenArea {
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub safe: Option<Insets>,
}

/// The car's instrument cluster (the AltScreen) as the phone is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClusterSpec {
    pub width: i32,
    pub height: i32,
    /// Width and height in millimetres; None is Audi's 292 mm wide panel, its height following the aspect ratio.
    pub physical_mm: Option<(i32, i32)>,
    pub safe: Insets,
    pub areas: Vec<ScreenArea>,
    pub content: AltscreenContent,
    pub cards: AltscreenCards,
}

/// What the altscreen shows: one of the cluster contents the iPhone lists in its altScreenURLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AltscreenContent {
    Hud,
    Map,
    MapCard,
    Card,
}

impl AltscreenContent {
    pub fn key(self) -> &'static str {
        match self {
            Self::Hud => "hud",
            Self::Map => "map",
            Self::MapCard => "map-card",
            Self::Card => "card",
        }
    }

    /// Whether altscreen cards place anything in this view.
    pub fn places_cards(self) -> bool {
        self == Self::MapCard
    }

    /// The HUD goes to `map_view`, the iPhone's view picked last; any other to the HUD.
    pub fn toggled(self, map_view: AltscreenContent) -> AltscreenContent {
        if self == Self::Hud { map_view } else { Self::Hud }
    }
}

/// Where CarPlay lays out the navigation app's ETA and turn card on the altscreen, on Map + card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AltscreenCards {
    #[default]
    Auto,
    Left,
    Right,
    Top,
}

impl AltscreenCards {
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Left => "left",
            Self::Right => "right",
            Self::Top => "top",
        }
    }

    pub fn next(self) -> AltscreenCards {
        match self {
            Self::Auto => Self::Left,
            Self::Left => Self::Right,
            Self::Right => Self::Top,
            Self::Top => Self::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn altscreen_helpers_match_the_kotlin() {
        assert_eq!(
            AltscreenContent::Hud.toggled(AltscreenContent::MapCard),
            AltscreenContent::MapCard
        );
        assert_eq!(
            AltscreenContent::Map.toggled(AltscreenContent::MapCard),
            AltscreenContent::Hud
        );
        assert!(AltscreenContent::MapCard.places_cards());
        assert_eq!(AltscreenCards::Top.next(), AltscreenCards::Auto);
        assert_eq!(AltscreenContent::MapCard.key(), "map-card");
        assert!(Insets::default().is_none());
    }
}
