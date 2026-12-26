// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlayClusterDisplay.kt).

use std::ops::RangeInclusive;

use crate::config::{AirPlayDisplayConfig, AirPlayInsets};
use crate::java_math::java_round_to_int;

/// What the dashboard shows: one of the cluster contents the iPhone lists in `altScreenURLs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Content {
    Map,
    TurnCard,
    Instruments,
    MapWithCustomCard,
}

impl Content {
    pub const ENTRIES: [Self; 4] = [Self::Map, Self::TurnCard, Self::Instruments, Self::MapWithCustomCard];

    pub fn url(self) -> &'static str {
        match self {
            Self::Map | Self::MapWithCustomCard => CarPlayClusterDisplay::MAP_URL,
            Self::TurnCard => "maps:/car/instrumentcluster/instructioncard",
            Self::Instruments => "maps:/car/instrumentcluster",
        }
    }
}

/// CarPlay's instrument-cluster screen (stream type 111).
pub struct CarPlayClusterDisplay;

impl CarPlayClusterDisplay {
    pub const MAP_URL: &'static str = "maps:/car/instrumentcluster/map";
    pub const SAFE_AREA_PERCENT: AirPlayInsets = AirPlayInsets {
        top: 16,
        bottom: 25,
        left: 35,
        right: 36,
    };
    pub const VIRTUAL_SAFE_AREA_PERCENT: AirPlayInsets = AirPlayInsets {
        top: 8,
        bottom: 8,
        left: 8,
        right: 8,
    };
    pub const MARKER_STEP_PERCENT: i32 = 10;
    pub const STREAM_SCALE_PERCENT: i32 = 83;
    pub const SCALE_PRESETS: [i32; 4] = [100, Self::STREAM_SCALE_PERCENT, 67, 125];

    const MARKER_MARGIN: f64 = 5.0;
    const WIDTH_PHYSICAL_MM: i32 = 292;
    const FPS: i32 = 30;
    const HORIZONTAL_STEP_MIN: i32 = -4;
    const HORIZONTAL_STEP_MAX: i32 = 4;
    const VERTICAL_STEP_MIN: i32 = -3;
    const VERTICAL_STEP_MAX: i32 = 3;

    pub fn uses_custom_turn_card(content: Content) -> bool {
        content == Content::MapWithCustomCard
    }

    pub fn uses_official_turn_card(content: Content) -> bool {
        content == Content::TurnCard || content == Content::Instruments
    }

    pub fn horizontal_steps() -> RangeInclusive<i32> {
        Self::HORIZONTAL_STEP_MIN..=Self::HORIZONTAL_STEP_MAX
    }

    pub fn vertical_steps() -> RangeInclusive<i32> {
        Self::VERTICAL_STEP_MIN..=Self::VERTICAL_STEP_MAX
    }

    pub fn marker_x_percents() -> Vec<i32> {
        (5..=95).collect()
    }

    pub fn marker_y_percents() -> Vec<i32> {
        (5..=95).collect()
    }

    pub fn marker_percent(horizontal_step: i32, vertical_step: i32) -> (f64, f64) {
        Self::marker_percent_in_area(horizontal_step, vertical_step, Self::SAFE_AREA_PERCENT)
    }

    pub fn marker_percent_in_area(horizontal_step: i32, vertical_step: i32, area: AirPlayInsets) -> (f64, f64) {
        let x = f64::from(area.left.wrapping_add(100).wrapping_sub(area.right)) / 2.0
            + f64::from(horizontal_step.clamp(Self::HORIZONTAL_STEP_MIN, Self::HORIZONTAL_STEP_MAX))
                * f64::from(Self::MARKER_STEP_PERCENT);
        let y = f64::from(area.top.wrapping_add(100).wrapping_sub(area.bottom)) / 2.0
            + f64::from(vertical_step.clamp(Self::VERTICAL_STEP_MIN, Self::VERTICAL_STEP_MAX))
                * f64::from(Self::MARKER_STEP_PERCENT);
        (
            x.clamp(Self::MARKER_MARGIN, 100.0 - Self::MARKER_MARGIN),
            y.clamp(Self::MARKER_MARGIN, 100.0 - Self::MARKER_MARGIN),
        )
    }

    pub fn config(width_pixels: i32, height_pixels: i32) -> AirPlayDisplayConfig {
        Self::config_with(
            width_pixels,
            height_pixels,
            Self::STREAM_SCALE_PERCENT,
            0,
            0,
            Content::Map,
            None,
            None,
            Self::SAFE_AREA_PERCENT,
        )
    }

    pub fn config_with(
        width_pixels: i32,
        height_pixels: i32,
        scale_percent: i32,
        horizontal_step: i32,
        vertical_step: i32,
        content: Content,
        marker_x_percent: Option<i32>,
        marker_y_percent: Option<i32>,
        base_safe_area: AirPlayInsets,
    ) -> AirPlayDisplayConfig {
        // Height rounds to a multiple of 8 and width follows it, so the panel's aspect is kept.
        let scale = scale_percent.clamp(25, 150);
        let height = round_to8(f64::from(height_pixels.wrapping_mul(scale)) / 100.0);
        let width = round_to8(f64::from(height) * f64::from(width_pixels) / f64::from(height_pixels));
        AirPlayDisplayConfig {
            width_pixels: width,
            height_pixels: height,
            width_physical_mm: Some(Self::WIDTH_PHYSICAL_MM),
            height_physical_mm: Some(java_round_to_int(
                f64::from(Self::WIDTH_PHYSICAL_MM) * f64::from(height) / f64::from(width),
            )),
            fps: Self::FPS,
            primary_input_device: 0,
            view_area: None,
            safe_area: Some(Self::safe_area(
                width,
                height,
                horizontal_step,
                vertical_step,
                marker_x_percent,
                marker_y_percent,
                base_safe_area,
            )),
            safe_area_draw_outside: Some(true),
            initial_url: Some(content.url().to_owned()),
            features: Some(0),
            view_areas: None,
            initial_view_area: 0,
            main_display_corner_masks: None,
            use_iphone_corner_mask: false,
            main_display_disable_safe_area: false,
        }
    }

    fn safe_area(
        width: i32,
        height: i32,
        horizontal_step: i32,
        vertical_step: i32,
        marker_x_percent: Option<i32>,
        marker_y_percent: Option<i32>,
        base_safe_area: AirPlayInsets,
    ) -> AirPlayInsets {
        let area = base_safe_area;
        let (x, y) = match (marker_x_percent, marker_y_percent) {
            (Some(marker_x), Some(marker_y)) => (f64::from(marker_x.clamp(5, 95)), f64::from(marker_y.clamp(5, 95))),
            _ => Self::marker_percent_in_area(horizontal_step, vertical_step, area),
        };
        let half_width = (f64::from(100i32.wrapping_sub(area.left).wrapping_sub(area.right)) / 2.0)
            .min(x)
            .min(100.0 - x);
        let half_height = (f64::from(100i32.wrapping_sub(area.top).wrapping_sub(area.bottom)) / 2.0)
            .min(y)
            .min(100.0 - y);
        AirPlayInsets {
            top: (f64::from(height) * (y - half_height) / 100.0) as i32,
            bottom: (f64::from(height) * (100.0 - y - half_height) / 100.0) as i32,
            left: (f64::from(width) * (x - half_width) / 100.0) as i32,
            right: (f64::from(width) * (100.0 - x - half_width) / 100.0) as i32,
        }
    }
}

fn round_to8(value: f64) -> i32 {
    ((((value / 8.0) + 0.5).floor() as i64).wrapping_mul(8) as i32).max(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cluster_is_an_inputless_map_screen() {
        let cluster = CarPlayClusterDisplay::config(1920, 720);

        assert_eq!(1600, cluster.width_pixels);
        assert_eq!(600, cluster.height_pixels);
        assert_eq!(Some(0), cluster.features);
        assert_eq!(0, cluster.primary_input_device);
        assert_eq!(Some("maps:/car/instrumentcluster/map"), cluster.initial_url.as_deref());
        assert_eq!(Some(292), cluster.width_physical_mm);
        assert_eq!(Some(110), cluster.height_physical_mm);
        assert_eq!(Some(true), cluster.safe_area_draw_outside);
        assert_eq!(
            Some(AirPlayInsets {
                top: 96,
                bottom: 150,
                left: 560,
                right: 576,
            }),
            cluster.safe_area
        );
    }

    #[test]
    fn the_dashboard_can_ask_for_the_turn_card_instead() {
        let card = CarPlayClusterDisplay::config_with(
            1920,
            720,
            CarPlayClusterDisplay::STREAM_SCALE_PERCENT,
            0,
            0,
            Content::TurnCard,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        );

        assert_eq!(
            Some("maps:/car/instrumentcluster/instructioncard"),
            card.initial_url.as_deref()
        );
        let custom = CarPlayClusterDisplay::config_with(
            1920,
            720,
            CarPlayClusterDisplay::STREAM_SCALE_PERCENT,
            0,
            0,
            Content::MapWithCustomCard,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        );
        assert_eq!(Some("maps:/car/instrumentcluster/map"), custom.initial_url.as_deref());
        assert_eq!(
            vec![
                "maps:/car/instrumentcluster/map",
                "maps:/car/instrumentcluster/instructioncard",
                "maps:/car/instrumentcluster",
                "maps:/car/instrumentcluster/map",
            ],
            Content::ENTRIES.into_iter().map(Content::url).collect::<Vec<_>>()
        );
    }

    #[test]
    fn scaled_streams_keep_the_panel_aspect() {
        let sizes = CarPlayClusterDisplay::SCALE_PRESETS
            .into_iter()
            .chain([50])
            .map(|scale| {
                let config = CarPlayClusterDisplay::config_with(
                    1920,
                    720,
                    scale,
                    0,
                    0,
                    Content::Map,
                    None,
                    None,
                    CarPlayClusterDisplay::SAFE_AREA_PERCENT,
                );
                (config.width_pixels, config.height_pixels)
            })
            .collect::<Vec<_>>();

        assert_eq!(
            vec![(1920, 720), (1600, 600), (1280, 480), (2408, 904), (960, 360)],
            sizes
        );
        assert!(CarPlayClusterDisplay::SCALE_PRESETS.contains(&CarPlayClusterDisplay::STREAM_SCALE_PERCENT));
    }

    #[test]
    fn marker_steps_move_the_whole_safe_area() {
        let centre = CarPlayClusterDisplay::config_with(
            1920,
            720,
            100,
            0,
            0,
            Content::Map,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        )
        .safe_area
        .unwrap();
        let far_left_higher = CarPlayClusterDisplay::config_with(
            1920,
            720,
            100,
            -2,
            -1,
            Content::Map,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        )
        .safe_area
        .unwrap();

        assert_eq!(centre.left - 384, far_left_higher.left);
        assert_eq!(centre.right + 384, far_left_higher.right);
        assert_eq!(centre.top - 72, far_left_higher.top);
        assert_eq!(centre.bottom + 72, far_left_higher.bottom);
    }

    #[test]
    fn marker_steps_are_bounded() {
        let beyond = CarPlayClusterDisplay::config_with(
            1920,
            720,
            100,
            9,
            -9,
            Content::Map,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        )
        .safe_area;
        let limit = CarPlayClusterDisplay::config_with(
            1920,
            720,
            100,
            4,
            -3,
            Content::Map,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        )
        .safe_area;

        assert_eq!(limit, beyond);
    }

    #[test]
    fn near_an_edge_the_safe_area_shrinks_around_the_marker() {
        let top = CarPlayClusterDisplay::config_with(
            1000,
            1000,
            100,
            0,
            -3,
            Content::Map,
            None,
            None,
            CarPlayClusterDisplay::SAFE_AREA_PERCENT,
        )
        .safe_area
        .unwrap();

        assert_eq!(0, top.top);
        assert_eq!(310, 1000 - top.top - top.bottom);
        let (_, marker_y) = CarPlayClusterDisplay::marker_percent(0, -3);
        assert!((marker_y - 15.5).abs() <= 0.001);
    }

    #[test]
    fn the_car_sits_near_the_panel_centre() {
        let safe = CarPlayClusterDisplay::SAFE_AREA_PERCENT;
        let centre_x = f64::from(safe.left + 100 - safe.right) / 2.0;

        assert!((48.0..=52.0).contains(&centre_x), "centre x {centre_x}");
    }

    #[test]
    fn virtual_cluster_16_by_9_uses_balanced_safe_area() {
        let config = CarPlayClusterDisplay::config_with(
            1280,
            720,
            100,
            0,
            0,
            Content::Map,
            None,
            None,
            CarPlayClusterDisplay::VIRTUAL_SAFE_AREA_PERCENT,
        );

        assert_eq!(1280, config.width_pixels);
        assert_eq!(720, config.height_pixels);
        let safe = config.safe_area.unwrap();
        assert_eq!(safe.left, safe.right);
        assert_eq!(safe.top, safe.bottom);
    }
}
