// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlaySize.kt).

/// The CarPlay size presets, expressed as the physical screen width reported to the iPhone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CarPlaySize {
    Large,
    Medium,
    Small,
}

impl CarPlaySize {
    pub const ENTRIES: [Self; 3] = [Self::Large, Self::Medium, Self::Small];
    pub const DEFAULT: Self = Self::Medium;

    pub fn label(self) -> &'static str {
        match self {
            Self::Large => "Large",
            Self::Medium => "Medium",
            Self::Small => "Small",
        }
    }

    pub fn width_millimeters(self) -> i32 {
        match self {
            Self::Large => 250,
            Self::Medium => 300,
            Self::Small => 350,
        }
    }

    pub fn exact(millimeters: i32) -> Option<Self> {
        Self::ENTRIES
            .into_iter()
            .find(|size| size.width_millimeters() == millimeters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::settings::AirPlayDisplaySettings;

    #[test]
    fn presets_map_back_to_themselves() {
        for size in CarPlaySize::ENTRIES {
            assert_eq!(Some(size), CarPlaySize::exact(size.width_millimeters()));
        }
    }

    #[test]
    fn only_the_three_preset_widths_count_as_a_preset() {
        assert_eq!(None, CarPlaySize::exact(200));
        assert_eq!(None, CarPlaySize::exact(275));
        assert_eq!(None, CarPlaySize::exact(400));
    }

    #[test]
    fn presets_fit_the_reported_width_range() {
        for size in CarPlaySize::ENTRIES {
            assert_eq!(
                size.width_millimeters(),
                AirPlayDisplaySettings::sanitize_width_physical_mm(size.width_millimeters())
            );
        }
    }

    #[test]
    fn physical_length_moves_in_5_mm_steps() {
        assert_eq!(275, AirPlayDisplaySettings::sanitize_width_physical_mm(275));
        assert_eq!(275, AirPlayDisplaySettings::sanitize_width_physical_mm(277));
        assert_eq!(280, AirPlayDisplaySettings::sanitize_width_physical_mm(278));
        assert_eq!(25, AirPlayDisplaySettings::width_physical_mm_progress(225));
    }

    #[test]
    fn lengths_saved_with_the_earlier_25_mm_steps_stay_as_they_were() {
        for length in
            (AirPlayDisplaySettings::MIN_WIDTH_PHYSICAL_MM..=AirPlayDisplaySettings::MAX_WIDTH_PHYSICAL_MM).step_by(25)
        {
            assert_eq!(length, AirPlayDisplaySettings::sanitize_width_physical_mm(length));
        }
    }
}
