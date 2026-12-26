// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlayDisplayScale.kt).

use crate::AirPlayError;
use crate::config::AirPlayDisplayConfig;

pub struct CarPlayDisplayScale;

impl CarPlayDisplayScale {
    pub const MIN_TENTHS: i32 = 3;
    pub const MAX_TENTHS: i32 = 10;
    pub const DEFAULT_TENTHS: i32 = Self::MAX_TENTHS;
    pub const MIN_PERCENT: i32 = 30;
    pub const MAX_PERCENT: i32 = 160;

    pub fn sanitize(tenths: i32) -> i32 {
        tenths.clamp(Self::MIN_TENTHS, Self::MAX_TENTHS)
    }

    pub fn label(tenths: i32) -> String {
        let value = Self::sanitize(tenths);
        format!("{}.{}x", value / 10, value % 10)
    }

    pub fn apply(display: &AirPlayDisplayConfig, tenths: i32) -> Result<AirPlayDisplayConfig, AirPlayError> {
        let value = Self::sanitize(tenths);
        Ok(AirPlayDisplayConfig {
            width_pixels: scale_pixels(display.width_pixels, value)?,
            height_pixels: scale_pixels(display.height_pixels, value)?,
            ..display.clone()
        })
    }

    /// Arbitrary integer percentages retain even dimensions required by video decoders.
    pub fn apply_percent(display: &AirPlayDisplayConfig, percent: i32) -> Result<AirPlayDisplayConfig, AirPlayError> {
        let value = percent.clamp(Self::MIN_PERCENT, Self::MAX_PERCENT);
        Ok(AirPlayDisplayConfig {
            width_pixels: scale_pixels_hundredths(display.width_pixels, value)?,
            height_pixels: scale_pixels_hundredths(display.height_pixels, value)?,
            ..display.clone()
        })
    }
}

fn scale_pixels(pixels: i32, tenths: i32) -> Result<i32, AirPlayError> {
    if pixels <= 0 {
        return Err(AirPlayError::InvalidArgument("pixels must be positive".into()));
    }
    let scaled = ((i64::from(pixels) * i64::from(tenths) + 5) / 10) as i32;
    Ok(even_at_least_one(scaled))
}

fn scale_pixels_hundredths(pixels: i32, percent: i32) -> Result<i32, AirPlayError> {
    if pixels <= 0 {
        return Err(AirPlayError::InvalidArgument("pixels must be positive".into()));
    }
    let scaled = ((i64::from(pixels) * i64::from(percent) + 50) / 100) as i32;
    Ok(even_at_least_one(scaled))
}

fn even_at_least_one(scaled: i32) -> i32 {
    let scaled = scaled.max(1);
    if scaled % 2 == 0 {
        scaled
    } else {
        scaled.wrapping_add(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_handshake_display_at_supported_steps() {
        let native = AirPlayDisplayConfig::new(1080, 2160);

        let half = CarPlayDisplayScale::apply(&native, 5).unwrap();

        assert_eq!(540, half.width_pixels);
        assert_eq!(1080, half.height_pixels);
        assert_eq!("0.5x", CarPlayDisplayScale::label(5));
    }

    #[test]
    fn clamps_scale_to_the_ui_range() {
        assert_eq!(3, CarPlayDisplayScale::sanitize(0));
        assert_eq!(10, CarPlayDisplayScale::sanitize(20));
    }

    #[test]
    fn aligns_scaled_display_dimensions_to_even_pixels() {
        let native = AirPlayDisplayConfig::new(1920, 978);

        let scaled = CarPlayDisplayScale::apply(&native, 7).unwrap();

        assert_eq!(1344, scaled.width_pixels);
        assert_eq!(686, scaled.height_pixels);
    }

    #[test]
    fn arbitrary_percentages_preserve_even_dimensions_and_physical_size() {
        let native = AirPlayDisplayConfig::new(1920, 978);
        let scaled = CarPlayDisplayScale::apply_percent(&native, 55).unwrap();

        assert_eq!(1056, scaled.width_pixels);
        assert_eq!(538, scaled.height_pixels);
        assert_eq!(native.width_physical_mm, scaled.width_physical_mm);
        assert_eq!(native.height_physical_mm, scaled.height_physical_mm);
        assert_eq!(
            CarPlayDisplayScale::apply(&native, 6).unwrap(),
            CarPlayDisplayScale::apply_percent(&native, 60).unwrap()
        );
    }

    #[test]
    fn custom_percentages_reach_the_configured_maximum() {
        let native = AirPlayDisplayConfig::new(1920, 978);

        let widened = CarPlayDisplayScale::apply_percent(&native, CarPlayDisplayScale::MAX_PERCENT).unwrap();

        assert_eq!(160, CarPlayDisplayScale::MAX_PERCENT);
        assert_eq!(3072, widened.width_pixels);
        assert_eq!(1566, widened.height_pixels);
        assert_eq!(native.width_physical_mm, widened.width_physical_mm);
        assert_eq!(
            widened,
            CarPlayDisplayScale::apply_percent(&native, CarPlayDisplayScale::MAX_PERCENT + 60).unwrap()
        );
    }
}
