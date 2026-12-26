// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/SafeArea.kt).

use crate::AirPlayError;
use crate::config::AirPlayInsets;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SafeAreaRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl SafeAreaRect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Result<Self, AirPlayError> {
        if !(left >= 0 && top >= 0 && right > left && bottom > top) {
            return Err(AirPlayError::InvalidArgument(
                "Safe area coordinates must describe a non-empty rectangle".into(),
            ));
        }
        Ok(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    pub fn left(&self) -> i32 {
        self.left
    }

    pub fn top(&self) -> i32 {
        self.top
    }

    pub fn right(&self) -> i32 {
        self.right
    }

    pub fn bottom(&self) -> i32 {
        self.bottom
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn clamp_to(&self, width_pixels: i32, height_pixels: i32) -> Result<Self, AirPlayError> {
        require_dimensions(width_pixels, height_pixels, "Activity dimensions must be positive")?;
        let clamped_left = coerce_in(self.left, 0, width_pixels - 1);
        let clamped_top = coerce_in(self.top, 0, height_pixels - 1);
        let clamped_right = coerce_in(self.right, clamped_left + 1, width_pixels);
        let clamped_bottom = coerce_in(self.bottom, clamped_top + 1, height_pixels);
        Self::new(clamped_left, clamped_top, clamped_right, clamped_bottom)
    }
}

pub struct AirPlaySafeArea;

impl AirPlaySafeArea {
    pub fn full(width_pixels: i32, height_pixels: i32) -> Result<SafeAreaRect, AirPlayError> {
        require_dimensions(width_pixels, height_pixels, "Activity dimensions must be positive")?;
        SafeAreaRect::new(0, 0, width_pixels, height_pixels)
    }

    pub fn default(width_pixels: i32, height_pixels: i32) -> Result<SafeAreaRect, AirPlayError> {
        require_dimensions(width_pixels, height_pixels, "Activity dimensions must be positive")?;
        let left = coerce_in(round_fraction(width_pixels, 1, 4), 0, width_pixels - 1);
        let top = coerce_in(round_fraction(height_pixels, 1, 4), 0, height_pixels - 1);
        let right = coerce_in(round_fraction(width_pixels, 3, 4), left + 1, width_pixels);
        let bottom = coerce_in(round_fraction(height_pixels, 3, 4), top + 1, height_pixels);
        SafeAreaRect::new(left, top, right, bottom)
    }

    pub fn resolve(
        mapping: Option<&SafeAreaRect>,
        activity_width_pixels: i32,
        activity_height_pixels: i32,
    ) -> Result<SafeAreaRect, AirPlayError> {
        match mapping {
            Some(rect) => rect.clamp_to(activity_width_pixels, activity_height_pixels),
            None => Self::full(activity_width_pixels, activity_height_pixels),
        }
    }

    pub fn scale_rect(
        rect: &SafeAreaRect,
        source_width_pixels: i32,
        source_height_pixels: i32,
        target_width_pixels: i32,
        target_height_pixels: i32,
    ) -> Result<SafeAreaRect, AirPlayError> {
        require_dimensions(
            source_width_pixels,
            source_height_pixels,
            "Source dimensions must be positive",
        )?;
        require_dimensions(
            target_width_pixels,
            target_height_pixels,
            "Target dimensions must be positive",
        )?;
        let clamped = rect.clamp_to(source_width_pixels, source_height_pixels)?;
        let left = coerce_in(
            scale_coordinate(clamped.left, source_width_pixels, target_width_pixels),
            0,
            target_width_pixels - 1,
        );
        let top = coerce_in(
            scale_coordinate(clamped.top, source_height_pixels, target_height_pixels),
            0,
            target_height_pixels - 1,
        );
        let right = coerce_in(
            scale_coordinate(clamped.right, source_width_pixels, target_width_pixels),
            left + 1,
            target_width_pixels,
        );
        let bottom = coerce_in(
            scale_coordinate(clamped.bottom, source_height_pixels, target_height_pixels),
            top + 1,
            target_height_pixels,
        );
        SafeAreaRect::new(left, top, right, bottom)
    }

    pub fn to_insets(
        mapping: Option<&SafeAreaRect>,
        activity_width_pixels: i32,
        activity_height_pixels: i32,
        display_width_pixels: i32,
        display_height_pixels: i32,
    ) -> Result<AirPlayInsets, AirPlayError> {
        require_dimensions(
            activity_width_pixels,
            activity_height_pixels,
            "Activity dimensions must be positive",
        )?;
        require_dimensions(
            display_width_pixels,
            display_height_pixels,
            "Display dimensions must be positive",
        )?;
        let rect = Self::resolve(mapping, activity_width_pixels, activity_height_pixels)?;
        let left = coerce_in(
            scale_coordinate(rect.left, activity_width_pixels, display_width_pixels),
            0,
            display_width_pixels - 1,
        );
        let top = coerce_in(
            scale_coordinate(rect.top, activity_height_pixels, display_height_pixels),
            0,
            display_height_pixels - 1,
        );
        let right = coerce_in(
            scale_coordinate(rect.right, activity_width_pixels, display_width_pixels),
            left + 1,
            display_width_pixels,
        );
        let bottom = coerce_in(
            scale_coordinate(rect.bottom, activity_height_pixels, display_height_pixels),
            top + 1,
            display_height_pixels,
        );
        let aligned = align_dimensions_to_even(
            &SafeAreaRect::new(left, top, right, bottom)?,
            display_width_pixels,
            display_height_pixels,
        )?;
        Ok(AirPlayInsets {
            top: aligned.top,
            bottom: display_height_pixels - aligned.bottom,
            left: aligned.left,
            right: display_width_pixels - aligned.right,
        })
    }
}

fn align_dimensions_to_even(
    rect: &SafeAreaRect,
    width_pixels: i32,
    height_pixels: i32,
) -> Result<SafeAreaRect, AirPlayError> {
    let mut left = rect.left;
    let mut top = rect.top;
    let mut right = rect.right;
    let mut bottom = rect.bottom;
    if (right - left) % 2 != 0 {
        if right < width_pixels {
            right += 1;
        } else {
            left -= 1;
        }
    }
    if (bottom - top) % 2 != 0 {
        if bottom < height_pixels {
            bottom += 1;
        } else {
            top -= 1;
        }
    }
    SafeAreaRect::new(
        coerce_in(left, 0, width_pixels - 1),
        coerce_in(top, 0, height_pixels - 1),
        coerce_in(right, left + 1, width_pixels),
        coerce_in(bottom, top + 1, height_pixels),
    )
}

fn scale_coordinate(coordinate: i32, source: i32, target: i32) -> i32 {
    ((i64::from(coordinate) * i64::from(target) + i64::from(source) / 2) / i64::from(source)) as i32
}

fn round_fraction(value: i32, numerator: i32, denominator: i32) -> i32 {
    ((i64::from(value) * i64::from(numerator) + i64::from(denominator) / 2) / i64::from(denominator)) as i32
}

fn require_dimensions(width_pixels: i32, height_pixels: i32, message: &str) -> Result<(), AirPlayError> {
    if width_pixels <= 0 || height_pixels <= 0 {
        return Err(AirPlayError::InvalidArgument(message.into()));
    }
    Ok(())
}

fn coerce_in(value: i32, minimum: i32, maximum: i32) -> i32 {
    value.max(minimum).min(maximum)
}

/// Stable encoding used by the settings store for one activity-size mapping.
pub struct SafeAreaCodec;

impl SafeAreaCodec {
    pub fn encode(rect: &SafeAreaRect) -> String {
        format!("{},{},{},{}", rect.left, rect.top, rect.right, rect.bottom)
    }

    pub fn decode(value: Option<&str>) -> Option<SafeAreaRect> {
        let parts: Vec<&str> = value?.split(',').collect();
        if parts.len() != 4 {
            return None;
        }
        let left = parts[0].parse().ok()?;
        let top = parts[1].parse().ok()?;
        let right = parts[2].parse().ok()?;
        let bottom = parts[3].parse().ok()?;
        SafeAreaRect::new(left, top, right, bottom).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AirPlayDisplayConfig;
    use crate::display::scale::CarPlayDisplayScale;

    #[test]
    fn default_editor_uses_quarter_insets_from_every_edge() {
        let rect = AirPlaySafeArea::default(1920, 1080).unwrap();

        assert_eq!(480, rect.left());
        assert_eq!(270, rect.top());
        assert_eq!(1440, rect.right());
        assert_eq!(810, rect.bottom());
    }

    #[test]
    fn activity_mapping_is_scaled_into_negotiated_display_space() {
        let mapping = SafeAreaRect::new(10, 20, 1910, 1060).unwrap();

        let insets = AirPlaySafeArea::to_insets(Some(&mapping), 1920, 1080, 960, 540).unwrap();

        assert_eq!(5, insets.left);
        assert_eq!(10, insets.top);
        assert_eq!(5, insets.right);
        assert_eq!(10, insets.bottom);
    }

    #[test]
    fn missing_mapping_resolves_to_full_display() {
        let insets = AirPlaySafeArea::to_insets(None, 1920, 1080, 576, 324).unwrap();

        assert_eq!(AirPlayInsets::default(), insets);
    }

    #[test]
    fn safe_area_dimensions_are_aligned_to_even_pixels_after_activity_mapping() {
        let mapping = SafeAreaRect::new(0, 0, 1920, 975).unwrap();
        let insets = AirPlaySafeArea::to_insets(Some(&mapping), 1920, 1080, 1920, 1080).unwrap();

        assert_eq!(
            AirPlayInsets {
                top: 0,
                bottom: 104,
                left: 0,
                right: 0,
            },
            insets
        );
    }

    #[test]
    fn already_even_safe_area_dimensions_are_unchanged() {
        let mapping = SafeAreaRect::new(34, 75, 734, 725).unwrap();
        let insets = AirPlaySafeArea::to_insets(Some(&mapping), 768, 800, 768, 800).unwrap();

        assert_eq!(
            AirPlayInsets {
                top: 75,
                bottom: 75,
                left: 34,
                right: 34,
            },
            insets
        );
    }

    #[test]
    fn activity_978_maps_through_even_aligned_display_dimensions() {
        let native = AirPlayDisplayConfig::new(1920, 978);
        let display = CarPlayDisplayScale::apply(&native, 7).unwrap();

        let full = AirPlaySafeArea::to_insets(None, 1920, 978, display.width_pixels, display.height_pixels).unwrap();
        let mapping = SafeAreaRect::new(100, 50, 1800, 900).unwrap();
        let custom =
            AirPlaySafeArea::to_insets(Some(&mapping), 1920, 978, display.width_pixels, display.height_pixels).unwrap();

        assert_eq!(1344, display.width_pixels);
        assert_eq!(686, display.height_pixels);
        assert_eq!(AirPlayInsets::default(), full);
        assert_eq!(70, custom.left);
        assert_eq!(35, custom.top);
        assert_eq!(84, custom.right);
        assert_eq!(55, custom.bottom);
    }

    #[test]
    fn editor_can_scale_between_activity_sizes_without_changing_ratios() {
        let activity_rect = SafeAreaRect::new(1900, 1000, 2100, 1200).unwrap();

        let editor_rect = AirPlaySafeArea::scale_rect(&activity_rect, 2400, 1600, 1200, 800).unwrap();
        let restored = AirPlaySafeArea::scale_rect(&editor_rect, 1200, 800, 2400, 1600).unwrap();

        assert_eq!(activity_rect, restored);
    }

    #[test]
    fn codec_round_trips_and_rejects_invalid_data() {
        let rect = SafeAreaRect::new(100, 200, 900, 700).unwrap();

        assert_eq!(
            rect,
            SafeAreaCodec::decode(Some(&SafeAreaCodec::encode(&rect))).unwrap()
        );
        assert_eq!(None, SafeAreaCodec::decode(Some("1,2,3")));
        assert_eq!(None, SafeAreaCodec::decode(Some("1,2,1,4")));
    }
}
