// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlayUiScale.kt).

use crate::AirPlayError;
use crate::config::{AirPlayDisplayConfig, AirPlayInsets};
use crate::java_math::java_round_to_int;

pub struct CarPlayUiScale;

impl CarPlayUiScale {
    pub const DEFAULT: i32 = 100;
    pub const PRESETS: [i32; 4] = [75, 85, Self::DEFAULT, 115];

    pub fn sanitize(percent: i32) -> i32 {
        if Self::PRESETS.contains(&percent) {
            percent
        } else {
            Self::DEFAULT
        }
    }

    pub fn label(percent: i32) -> &'static str {
        match Self::sanitize(percent) {
            75 => "Smaller",
            85 => "Small",
            115 => "Large",
            _ => "Default",
        }
    }

    pub fn apply(display: &AirPlayDisplayConfig, percent: i32) -> Result<AirPlayDisplayConfig, AirPlayError> {
        let scale = Self::sanitize(percent);
        if scale == Self::DEFAULT {
            return Ok(display.clone());
        }
        if display.width_pixels <= 0 || display.height_pixels <= 0 {
            return Err(AirPlayError::InvalidArgument("Failed requirement.".into()));
        }
        let width = pixels(display.width_pixels, scale);
        let height = pixels(display.height_pixels, scale);
        // Never request an enlarged canvas beyond 4K. The host also checks its actual decoder.
        if scale < Self::DEFAULT && (width.max(height) > 3840 || width.min(height) > 2160) {
            return Ok(display.clone());
        }
        Ok(AirPlayDisplayConfig {
            width_pixels: width,
            height_pixels: height,
            view_area: scale_insets(display.view_area, width, height, display),
            safe_area: scale_insets(display.safe_area, width, height, display),
            ..display.clone()
        })
    }
}

fn pixels(value: i32, scale: i32) -> i32 {
    ((i64::from(value) * 100 / i64::from(scale) + 1) / 2 * 2) as i32
}

fn scale_insets(
    value: Option<AirPlayInsets>,
    width: i32,
    height: i32,
    display: &AirPlayDisplayConfig,
) -> Option<AirPlayInsets> {
    value.map(|insets| AirPlayInsets {
        top: java_round_to_int(f64::from(insets.top) * f64::from(height) / f64::from(display.height_pixels)),
        bottom: java_round_to_int(f64::from(insets.bottom) * f64::from(height) / f64::from(display.height_pixels)),
        left: java_round_to_int(f64::from(insets.left) * f64::from(width) / f64::from(display.width_pixels)),
        right: java_round_to_int(f64::from(insets.right) * f64::from(width) / f64::from(display.width_pixels)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display() -> AirPlayDisplayConfig {
        AirPlayDisplayConfig {
            width_physical_mm: Some(200),
            height_physical_mm: Some(113),
            fps: 30,
            ..AirPlayDisplayConfig::new(1920, 1080)
        }
    }

    #[test]
    fn smaller_canvas_matches_the_live_verified_profile() {
        let display = display();
        let smaller = CarPlayUiScale::apply(&display, 75).unwrap();

        assert_eq!(2560, smaller.width_pixels);
        assert_eq!(1440, smaller.height_pixels);
        assert_eq!(
            display,
            AirPlayDisplayConfig {
                width_pixels: 1920,
                height_pixels: 1080,
                ..smaller.clone()
            }
        );
        let small = CarPlayUiScale::apply(&display, 85).unwrap();
        assert_eq!(2258, small.width_pixels);
        assert_eq!(1270, small.height_pixels);
        let large = CarPlayUiScale::apply(&display, 115).unwrap();
        assert_eq!(1670, large.width_pixels);
        assert_eq!(940, large.height_pixels);
    }

    #[test]
    fn safe_and_view_areas_keep_their_position_on_the_touch_surface() {
        let original = AirPlayDisplayConfig {
            safe_area: Some(AirPlayInsets {
                top: 30,
                bottom: 60,
                left: 90,
                right: 120,
            }),
            view_area: Some(AirPlayInsets {
                top: 6,
                bottom: 12,
                left: 18,
                right: 24,
            }),
            ..display()
        };
        let smaller = CarPlayUiScale::apply(&original, 75).unwrap();

        assert_eq!(
            Some(AirPlayInsets {
                top: 40,
                bottom: 80,
                left: 120,
                right: 160,
            }),
            smaller.safe_area
        );
        assert_eq!(
            Some(AirPlayInsets {
                top: 8,
                bottom: 16,
                left: 24,
                right: 32,
            }),
            smaller.view_area
        );
        let original_ratio = f64::from(original.safe_area.unwrap().left) / f64::from(original.width_pixels);
        let smaller_ratio = f64::from(smaller.safe_area.unwrap().left) / f64::from(smaller.width_pixels);
        assert!((original_ratio - smaller_ratio).abs() <= 0.0001);
    }

    #[test]
    fn reduced_resolution_remains_a_separate_base_for_the_canvas() {
        let reduced = crate::display::scale::CarPlayDisplayScale::apply(&display(), 6).unwrap();
        let smaller = CarPlayUiScale::apply(&reduced, 75).unwrap();

        assert_eq!(1536, smaller.width_pixels);
        assert_eq!(864, smaller.height_pixels);
        assert_eq!(30, smaller.fps);
    }

    #[test]
    fn default_unknown_and_excessive_requests_do_not_alter_the_existing_display() {
        let display = display();
        assert_eq!(display, CarPlayUiScale::apply(&display, 100).unwrap());
        assert_eq!(display, CarPlayUiScale::apply(&display, 0).unwrap());
        assert_eq!(display, CarPlayUiScale::apply(&display, i32::MAX).unwrap());
        let four_k = AirPlayDisplayConfig {
            width_pixels: 3840,
            height_pixels: 2160,
            ..display.clone()
        };
        assert_eq!(four_k, CarPlayUiScale::apply(&four_k, 75).unwrap());
        let portrait = AirPlayDisplayConfig {
            width_pixels: 2160,
            height_pixels: 3840,
            ..display.clone()
        };
        assert_eq!(portrait, CarPlayUiScale::apply(&portrait, 75).unwrap());
        assert_eq!(
            3840,
            CarPlayUiScale::apply(
                &AirPlayDisplayConfig {
                    width_pixels: 2880,
                    height_pixels: 1620,
                    ..display
                },
                75,
            )
            .unwrap()
            .width_pixels
        );
    }
}
