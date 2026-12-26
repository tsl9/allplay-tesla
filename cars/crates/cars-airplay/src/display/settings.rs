// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayDisplaySettings.kt).

use crate::AirPlayError;
use crate::java_math::java_round_to_int;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AirPlayPhysicalSizeBasis {
    Width,
    Height,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AirPlayPhysicalSizeMm {
    pub width_mm: i32,
    pub height_mm: i32,
}

pub struct AirPlayDisplaySettings;

impl AirPlayDisplaySettings {
    pub const MIN_FPS: i32 = 30;
    pub const MAX_FPS: i32 = 60;
    pub const FPS_STEP: i32 = 5;
    pub const DEFAULT_FPS: i32 = Self::MAX_FPS;

    pub const MIN_WIDTH_PHYSICAL_MM: i32 = 100;
    pub const MAX_WIDTH_PHYSICAL_MM: i32 = 400;
    pub const WIDTH_PHYSICAL_MM_STEP: i32 = 5;
    pub const DEFAULT_WIDTH_PHYSICAL_MM: i32 = 200;
    pub const DEFAULT_PHYSICAL_SIZE_BASIS: AirPlayPhysicalSizeBasis = AirPlayPhysicalSizeBasis::Width;
    pub const MIN_REPORTED_PHYSICAL_MM: i32 = 1;
    pub const MAX_REPORTED_PHYSICAL_MM: i32 = 2_000;

    pub fn sanitize_fps(value: i32) -> i32 {
        snap_to_step(value, Self::MIN_FPS, Self::MAX_FPS, Self::FPS_STEP)
    }

    pub fn sanitize_width_physical_mm(value: i32) -> i32 {
        snap_to_step(
            value,
            Self::MIN_WIDTH_PHYSICAL_MM,
            Self::MAX_WIDTH_PHYSICAL_MM,
            Self::WIDTH_PHYSICAL_MM_STEP,
        )
    }

    pub fn sanitize_reported_physical_mm(value: i32) -> i32 {
        value.clamp(Self::MIN_REPORTED_PHYSICAL_MM, Self::MAX_REPORTED_PHYSICAL_MM)
    }

    pub fn resolve_physical_size_mm(
        current_width_pixels: i32,
        current_height_pixels: i32,
        maximum_width_pixels: i32,
        maximum_height_pixels: i32,
        reference_millimeters: i32,
        basis: AirPlayPhysicalSizeBasis,
    ) -> Result<AirPlayPhysicalSizeMm, AirPlayError> {
        if current_width_pixels <= 0 || current_height_pixels <= 0 {
            return Err(AirPlayError::InvalidArgument(
                "Current display dimensions must be positive".into(),
            ));
        }
        if maximum_width_pixels <= 0 || maximum_height_pixels <= 0 {
            return Err(AirPlayError::InvalidArgument(
                "Maximum display dimensions must be positive".into(),
            ));
        }
        let reference_pixels = match basis {
            AirPlayPhysicalSizeBasis::Width => f64::from(current_width_pixels) / f64::from(maximum_width_pixels),
            AirPlayPhysicalSizeBasis::Height => f64::from(current_height_pixels) / f64::from(maximum_height_pixels),
        };
        let reference_mm = f64::from(reference_millimeters.max(1)) * reference_pixels;
        let (width_mm, height_mm) = match basis {
            AirPlayPhysicalSizeBasis::Width => {
                let width = reference_mm;
                (
                    width,
                    width * f64::from(current_height_pixels) / f64::from(current_width_pixels),
                )
            }
            AirPlayPhysicalSizeBasis::Height => {
                let height = reference_mm;
                (
                    height * f64::from(current_width_pixels) / f64::from(current_height_pixels),
                    height,
                )
            }
        };
        Ok(AirPlayPhysicalSizeMm {
            width_mm: Self::sanitize_reported_physical_mm(java_round_to_int(width_mm)),
            height_mm: Self::sanitize_reported_physical_mm(java_round_to_int(height_mm)),
        })
    }

    pub fn fps_progress(value: i32) -> i32 {
        (Self::sanitize_fps(value) - Self::MIN_FPS) / Self::FPS_STEP
    }

    pub fn width_physical_mm_progress(value: i32) -> i32 {
        (Self::sanitize_width_physical_mm(value) - Self::MIN_WIDTH_PHYSICAL_MM) / Self::WIDTH_PHYSICAL_MM_STEP
    }
}

fn snap_to_step(value: i32, minimum: i32, maximum: i32, step: i32) -> i32 {
    let clamped = value.clamp(minimum, maximum);
    (((clamped - minimum) + step / 2) / step) * step + minimum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maximum_observed_width_scales_physical_size_with_current_activity_width() {
        let size = AirPlayDisplaySettings::resolve_physical_size_mm(
            768,
            800,
            1920,
            1080,
            200,
            AirPlayPhysicalSizeBasis::Width,
        )
        .unwrap();

        assert_eq!(80, size.width_mm);
        assert_eq!(83, size.height_mm);
    }

    #[test]
    fn maximum_observed_height_scales_physical_size_with_current_activity_height() {
        let size = AirPlayDisplaySettings::resolve_physical_size_mm(
            1920,
            978,
            1920,
            1080,
            200,
            AirPlayPhysicalSizeBasis::Height,
        )
        .unwrap();

        assert_eq!(356, size.width_mm);
        assert_eq!(181, size.height_mm);
    }

    #[test]
    fn maximum_resolution_keeps_configured_reference_length() {
        let size = AirPlayDisplaySettings::resolve_physical_size_mm(
            1920,
            1080,
            1920,
            1080,
            250,
            AirPlayPhysicalSizeBasis::Width,
        )
        .unwrap();

        assert_eq!(250, size.width_mm);
        assert_eq!(141, size.height_mm);
    }
}
