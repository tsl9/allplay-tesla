// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayConfig.kt).

/// Display insets in pixels, used for CarPlay viewArea and safeArea declarations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AirPlayInsets {
    pub top: i32,
    pub bottom: i32,
    pub left: i32,
    pub right: i32,
}

/// One display advertised to the phone in /info.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AirPlayDisplayConfig {
    pub width_pixels: i32,
    pub height_pixels: i32,
    pub width_physical_mm: Option<i32>,
    pub height_physical_mm: Option<i32>,
    pub fps: i32,
    pub primary_input_device: i32,
    pub view_area: Option<AirPlayInsets>,
    pub safe_area: Option<AirPlayInsets>,
    pub safe_area_draw_outside: Option<bool>,
    pub initial_url: Option<String>,
    /// Display feature bits; None keeps the main-screen default (high-fidelity touch and knobs).
    pub features: Option<i32>,
    /// The view areas CarPlay may use on this display, or None for the whole display as one area. With
    /// several, the car moves CarPlay between them with updateViewArea, without reconnecting.
    pub view_areas: Option<Vec<AirPlayViewArea>>,
    /// The area CarPlay starts in, an index into `view_areas`.
    pub initial_view_area: usize,
    /// With corner masks advertised, iOS sends an unclipped rectangular stream with corner mask PNGs, so the
    /// stream fills a right-angled display.
    pub main_display_corner_masks: Option<bool>,
    /// Opts into iOS's genuine corner-mask PNG stream (not the square-corner mode).
    pub use_iphone_corner_mask: bool,
    /// Leaves safeArea out of the viewAreas dictionary, where it conflicts with corner masks. The Kotlin
    /// default is `main_display_corner_masks == Some(true)`.
    pub main_display_disable_safe_area: bool,
}

impl AirPlayDisplayConfig {
    pub fn new(width_pixels: i32, height_pixels: i32) -> Self {
        Self {
            width_pixels,
            height_pixels,
            width_physical_mm: None,
            height_physical_mm: None,
            fps: 60,
            primary_input_device: 1,
            view_area: None,
            safe_area: None,
            safe_area_draw_outside: None,
            initial_url: None,
            features: None,
            view_areas: None,
            initial_view_area: 0,
            main_display_corner_masks: None,
            use_iphone_corner_mask: false,
            main_display_disable_safe_area: false,
        }
    }

    /// Sets `main_display_corner_masks` and, as the Kotlin default does, `main_display_disable_safe_area`.
    pub fn with_corner_masks(self, corner_masks: Option<bool>) -> Self {
        Self {
            main_display_corner_masks: corner_masks,
            main_display_disable_safe_area: corner_masks == Some(true),
            ..self
        }
    }
}

/// A rectangle of the display's stream that CarPlay can draw in, and optionally the edge for its dock
/// (`AirPlayInfoPlist::DOCK_EDGE_DRIVER_SIDE` or `DOCK_EDGE_BOTTOM`; None leaves it to the iPhone).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AirPlayViewArea {
    pub width: i32,
    pub height: i32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub dock_edge: Option<i32>,
    /// ChairPlay: this area's own safe area, as insets from the whole display; None clips the display's to it.
    pub safe_area: Option<AirPlayInsets>,
}

impl AirPlayViewArea {
    pub fn new(width: i32, height: i32) -> Self {
        Self {
            width,
            height,
            origin_x: 0,
            origin_y: 0,
            dock_edge: None,
            safe_area: None,
        }
    }
}

/// One OEM homescreen icon.
#[derive(Clone, PartialEq, Eq)]
pub struct AirPlayIcon {
    pub width_pixels: i32,
    pub height_pixels: i32,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for AirPlayIcon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "AirPlayIcon({}x{}, {} bytes)",
            self.width_pixels,
            self.height_pixels,
            self.data.len()
        )
    }
}

/// Immutable accessory configuration consumed by the AirPlay session server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AirPlayConfig {
    pub device_name: String,
    pub device_id: String,
    pub bt_mac: String,
    pub source_version: String,
    pub main: AirPlayDisplayConfig,
    pub cluster: Option<AirPlayDisplayConfig>,
    pub right_hand_drive: bool,
    pub port: u16,
    pub entertainment_sample_rate: u32,
    pub hevc: bool,
    pub disable_audio_output: bool,
    pub microphone: bool,
    /// Whether to offer Opus alongside PCM for the microphone.
    pub microphone_opus: bool,
    pub manufacturer: String,
    pub model: String,
    pub oem_label: String,
    pub icons: Vec<AirPlayIcon>,
    /// iOS 27 video in car; video plays only while VideoInCar allows it.
    pub video_in_car: bool,
    /// CarPlay's main buffered audio: apps that support it send music ahead of time over TCP, so short
    /// Wi-Fi gaps do not interrupt it.
    pub main_buffered_audio: bool,
    /// Over USB the iPhone sent navigation prompts as 8 kHz PCM, the lowest rate offered for the default
    /// stream. When set, 8 and 16 kHz are not offered for default and alert audio.
    pub speech_without_8_and_16_khz: bool,
    /// Calls arrive as a narrowband vocoder stream. When set, the call's output and microphone offers are
    /// PCM at 8, 16, 24 and 32 kHz only, so the iPhone picks the call's own rate for both directions.
    pub call_at_call_rate: bool,
    /// ChairPlay's handwriting keyboard switch; this port keeps it false.
    pub keyboard_input: bool,
}

impl AirPlayConfig {
    pub fn new(
        device_name: &str,
        device_id: &str,
        bt_mac: &str,
        source_version: &str,
        main: AirPlayDisplayConfig,
    ) -> Self {
        Self {
            device_name: device_name.to_owned(),
            device_id: device_id.to_owned(),
            bt_mac: bt_mac.to_owned(),
            source_version: source_version.to_owned(),
            main,
            cluster: None,
            right_hand_drive: false,
            port: 7000,
            entertainment_sample_rate: 48_000,
            hevc: false,
            disable_audio_output: false,
            microphone: false,
            microphone_opus: true,
            manufacturer: "xcertplay".to_owned(),
            model: "xcertplay".to_owned(),
            oem_label: "xcertplay".to_owned(),
            icons: Vec::new(),
            video_in_car: false,
            main_buffered_audio: false,
            speech_without_8_and_16_khz: false,
            call_at_call_rate: false,
            keyboard_input: false,
        }
    }

    /// The offer, SETUP and controls must all honor the user's audio-output setting.
    pub fn buffered_audio_output_enabled(&self) -> bool {
        self.main_buffered_audio && !self.disable_audio_output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_kotlin() {
        let config = AirPlayConfig::new(
            "cars",
            "AA:BB:CC:DD:EE:FF",
            "AA:BB:CC:DD:EE:FF",
            "320.17",
            AirPlayDisplayConfig::new(1280, 720),
        );
        assert_eq!(config.port, 7000);
        assert_eq!(config.entertainment_sample_rate, 48_000);
        assert!(config.microphone_opus);
        assert_eq!(config.manufacturer, "xcertplay");
        assert_eq!(config.main.fps, 60);
        assert_eq!(config.main.primary_input_device, 1);
        assert!(!config.main.main_display_disable_safe_area);
        assert!(!config.keyboard_input);
        assert!(!config.buffered_audio_output_enabled());
        let buffered = AirPlayConfig {
            main_buffered_audio: true,
            ..config.clone()
        };
        assert!(buffered.buffered_audio_output_enabled());
        assert!(
            !AirPlayConfig {
                disable_audio_output: true,
                ..buffered
            }
            .buffered_audio_output_enabled()
        );
        assert!(
            AirPlayDisplayConfig::new(1, 1)
                .with_corner_masks(Some(true))
                .main_display_disable_safe_area
        );
    }
}
