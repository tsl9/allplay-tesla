// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayDisplay.kt).

use cars_airplay::display::cluster::{CarPlayClusterDisplay, Content};
use cars_airplay::{AirPlayDisplayConfig, AirPlayInfoPlist, AirPlayInsets, AirPlayViewArea};

use crate::phone::{AltscreenCards, AltscreenContent, ClusterSpec, Dock, Insets, ScreenArea, ScreenSpec, TouchMode};

/// The Audi Virtual Cockpit's 12.3-inch panel; DiPlay's cluster display reports the same 292 mm.
const ALTSCREEN_WIDTH_MM: i32 = 292;

const FEATURE_KNOB: i32 = 0x02;
const FEATURE_TAP_TOUCH: i32 = 0x04;
const FEATURE_SWIPE_TOUCH: i32 = 0x08;
const INPUT_TOUCH: i32 = 1;
const INPUT_KNOB: i32 = 3;

impl Insets {
    /// The insets as /info takes them; none for all zero.
    pub fn to_air_play(&self) -> Option<AirPlayInsets> {
        if self.is_none() {
            None
        } else {
            Some(AirPlayInsets {
                top: self.top,
                bottom: self.bottom,
                left: self.left,
                right: self.right,
            })
        }
    }
}

impl ScreenSpec {
    /// The main screen as /info declares it: `touch` as its features and primary input, the knob always
    /// declared; the dock edge as one view area over the whole screen, auto declaring none; insets all zero as no
    /// safe area. Square corners fill the screen (mainDisplayCornerMasks) and, as upstream, leave out a safe area
    /// that is not set.
    pub fn to_air_play(&self) -> AirPlayDisplayConfig {
        let (features, input) = match self.touch {
            TouchMode::Swipe => (FEATURE_KNOB | FEATURE_SWIPE_TOUCH, INPUT_TOUCH),
            TouchMode::Tap => (FEATURE_KNOB | FEATURE_TAP_TOUCH, INPUT_TOUCH),
            TouchMode::None => (FEATURE_KNOB, INPUT_KNOB),
        };
        let edge = match self.dock {
            Dock::Auto => None,
            Dock::Driver => Some(AirPlayInfoPlist::DOCK_EDGE_DRIVER_SIDE),
            Dock::Bottom => Some(AirPlayInfoPlist::DOCK_EDGE_BOTTOM),
        };
        let safe_area = self.safe.to_air_play();
        AirPlayDisplayConfig {
            width_physical_mm: Some(self.physical_mm.0),
            height_physical_mm: Some(self.physical_mm.1),
            fps: self.fps,
            features: Some(features),
            primary_input_device: input,
            view_areas: edge.map(|dock_edge| {
                vec![AirPlayViewArea {
                    dock_edge: Some(dock_edge),
                    ..AirPlayViewArea::new(self.width, self.height)
                }]
            }),
            safe_area,
            safe_area_draw_outside: Some(self.draw_outside_safe),
            main_display_corner_masks: if self.rounded_corners { None } else { Some(true) },
            main_display_disable_safe_area: !self.rounded_corners && safe_area.is_none(),
            ..AirPlayDisplayConfig::new(self.width, self.height)
        }
    }
}

impl ScreenArea {
    /// The area as /info declares it, its insets given from the whole frame.
    pub fn to_air_play(&self) -> AirPlayViewArea {
        AirPlayViewArea {
            origin_x: self.x,
            origin_y: self.y,
            safe_area: self.safe.map(|safe| AirPlayInsets {
                top: safe.top,
                bottom: safe.bottom,
                left: safe.left,
                right: safe.right,
            }),
            ..AirPlayViewArea::new(self.width, self.height)
        }
    }
}

impl ClusterSpec {
    /// The AltScreen as /info declares it: DiPlay's cluster display at the size set rather than rounded to
    /// multiples of 8, with the view areas, and the insets as its safe area (none for all zero, as nothing covers a
    /// window on a PC).
    pub fn to_air_play(&self) -> AirPlayDisplayConfig {
        let (width_mm, height_mm) = self.physical_mm.unwrap_or_else(|| {
            let height_mm = f64::from(ALTSCREEN_WIDTH_MM) * f64::from(self.height) / f64::from(self.width.max(1));
            (ALTSCREEN_WIDTH_MM, height_mm.round() as i32)
        });
        AirPlayDisplayConfig {
            width_pixels: self.width,
            height_pixels: self.height,
            width_physical_mm: Some(width_mm),
            height_physical_mm: Some(height_mm),
            safe_area: self.safe.to_air_play(),
            initial_url: Some(altscreen_url(self.content, self.cards)),
            view_areas: Some(self.areas.iter().map(ScreenArea::to_air_play).collect()),
            ..CarPlayClusterDisplay::config_with(
                self.width,
                self.height,
                100,
                0,
                0,
                cluster_content(self.content),
                None,
                None,
                CarPlayClusterDisplay::SAFE_AREA_PERCENT,
            )
        }
    }
}

/// The cluster content of the iPhone's altScreenURLs that the view shows; the HUD's data comes with the turn card.
fn cluster_content(content: AltscreenContent) -> Content {
    match content {
        AltscreenContent::Hud | AltscreenContent::Card => Content::TurnCard,
        AltscreenContent::Map => Content::Map,
        AltscreenContent::MapCard => Content::Instruments,
    }
}

fn cards_query(cards: AltscreenCards) -> &'static str {
    match cards {
        AltscreenCards::Auto => "",
        AltscreenCards::Left => "showETA=yes&maneuverLayout=leftAligned",
        AltscreenCards::Right => "showETA=yes&maneuverLayout=rightAligned",
        AltscreenCards::Top => "showETA=yes&maneuverLayout=topAligned",
    }
}

/// The cluster URL the iPhone is asked for: `content` with the `cards` layout.
pub fn altscreen_url(content: AltscreenContent, cards: AltscreenCards) -> String {
    let url = cluster_content(content).url();
    match cards_query(cards) {
        "" => url.to_owned(),
        query => format!("{url}?{query}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> ScreenSpec {
        ScreenSpec {
            width: 1280,
            height: 720,
            fps: 60,
            physical_mm: (200, 113),
            safe: Insets::default(),
            rounded_corners: false,
            dock: Dock::Auto,
            touch: TouchMode::None,
            draw_outside_safe: true,
        }
    }

    #[test]
    fn the_main_screen_keeps_its_size_physical_size_and_frame_rate() {
        let main = ScreenSpec {
            width: 800,
            height: 480,
            fps: 30,
            physical_mm: (150, 90),
            ..screen()
        }
        .to_air_play();

        assert_eq!((main.width_pixels, main.height_pixels), (800, 480));
        assert_eq!((main.width_physical_mm, main.height_physical_mm), (Some(150), Some(90)));
        assert_eq!(main.fps, 30);
    }

    #[test]
    fn touch_declares_the_knob_always_and_the_touch_the_screen_can_do() {
        let declared: Vec<(TouchMode, Option<i32>, i32)> = [TouchMode::Swipe, TouchMode::Tap, TouchMode::None]
            .into_iter()
            .map(|touch| {
                let main = ScreenSpec { touch, ..screen() }.to_air_play();
                (touch, main.features, main.primary_input_device)
            })
            .collect();

        assert_eq!(
            declared,
            vec![
                (TouchMode::Swipe, Some(0x0A), 1),
                (TouchMode::Tap, Some(0x06), 1),
                (TouchMode::None, Some(0x02), 3),
            ]
        );
    }

    #[test]
    fn a_dock_edge_is_one_view_area_over_the_whole_screen_and_auto_none() {
        assert_eq!(screen().to_air_play().view_areas, None);
        assert_eq!(
            ScreenSpec {
                dock: Dock::Driver,
                ..screen()
            }
            .to_air_play()
            .view_areas,
            Some(vec![AirPlayViewArea {
                dock_edge: Some(AirPlayInfoPlist::DOCK_EDGE_DRIVER_SIDE),
                ..AirPlayViewArea::new(1280, 720)
            }])
        );
        assert_eq!(
            ScreenSpec {
                dock: Dock::Bottom,
                ..screen()
            }
            .to_air_play()
            .view_areas,
            Some(vec![AirPlayViewArea {
                dock_edge: Some(AirPlayInfoPlist::DOCK_EDGE_BOTTOM),
                ..AirPlayViewArea::new(1280, 720)
            }])
        );
    }

    #[test]
    fn insets_all_zero_declare_no_safe_area() {
        assert_eq!(screen().to_air_play().safe_area, None);
        let inset = ScreenSpec {
            safe: Insets {
                top: 10,
                left: 40,
                ..Insets::default()
            },
            draw_outside_safe: false,
            ..screen()
        }
        .to_air_play();

        assert_eq!(
            inset.safe_area,
            Some(AirPlayInsets {
                top: 10,
                left: 40,
                ..AirPlayInsets::default()
            })
        );
        assert_eq!(inset.safe_area_draw_outside, Some(false));
    }

    #[test]
    fn square_corners_mask_them_and_leave_out_a_safe_area_that_is_not_set() {
        let square = screen().to_air_play();
        assert_eq!(
            (square.main_display_corner_masks, square.main_display_disable_safe_area),
            (Some(true), true)
        );
        let inset = ScreenSpec {
            safe: Insets {
                top: 20,
                ..Insets::default()
            },
            ..screen()
        }
        .to_air_play();
        assert_eq!(
            (inset.main_display_corner_masks, inset.main_display_disable_safe_area),
            (Some(true), false)
        );
        let rounded = ScreenSpec {
            rounded_corners: true,
            ..screen()
        }
        .to_air_play();
        assert_eq!(
            (
                rounded.main_display_corner_masks,
                rounded.main_display_disable_safe_area
            ),
            (None, false)
        );
    }

    #[test]
    fn an_area_keeps_its_place_and_its_insets_from_the_whole_frame() {
        assert_eq!(
            ScreenArea {
                width: 616,
                height: 468,
                x: 412,
                y: 36,
                safe: None
            }
            .to_air_play(),
            AirPlayViewArea {
                origin_x: 412,
                origin_y: 36,
                ..AirPlayViewArea::new(616, 468)
            }
        );
        assert_eq!(
            ScreenArea {
                width: 720,
                height: 540,
                x: 360,
                y: 0,
                safe: Some(Insets {
                    top: 10,
                    bottom: 0,
                    left: 380,
                    right: 360
                }),
            }
            .to_air_play(),
            AirPlayViewArea {
                origin_x: 360,
                safe_area: Some(AirPlayInsets {
                    top: 10,
                    bottom: 0,
                    left: 380,
                    right: 360
                }),
                ..AirPlayViewArea::new(720, 540)
            }
        );
    }

    #[test]
    fn the_alt_screen_goes_out_at_its_size_with_its_areas_margins_and_view() {
        let areas = vec![
            ScreenArea {
                width: 1020,
                height: 382,
                x: 0,
                y: 0,
                safe: None,
            },
            ScreenArea {
                width: 640,
                height: 382,
                x: 380,
                y: 0,
                safe: None,
            },
        ];
        let cluster = ClusterSpec {
            width: 1020,
            height: 382,
            physical_mm: None,
            safe: Insets {
                top: 20,
                right: 400,
                ..Insets::default()
            },
            areas: areas.clone(),
            content: AltscreenContent::MapCard,
            cards: AltscreenCards::Left,
        }
        .to_air_play();

        assert_eq!((cluster.width_pixels, cluster.height_pixels), (1020, 382));
        assert_eq!(
            (cluster.width_physical_mm, cluster.height_physical_mm),
            (Some(292), Some(109))
        );
        assert_eq!(cluster.fps, 30);
        assert_eq!((cluster.features, cluster.primary_input_device), (Some(0), 0));
        assert_eq!(
            cluster.safe_area,
            Some(AirPlayInsets {
                top: 20,
                right: 400,
                ..AirPlayInsets::default()
            })
        );
        assert_eq!(
            cluster.view_areas,
            Some(areas.iter().map(ScreenArea::to_air_play).collect())
        );
        assert_eq!(
            cluster.initial_url.as_deref(),
            Some("maps:/car/instrumentcluster?showETA=yes&maneuverLayout=leftAligned")
        );
        let plain = ClusterSpec {
            width: 1440,
            height: 540,
            physical_mm: Some((300, 112)),
            safe: Insets::default(),
            areas,
            content: AltscreenContent::Map,
            cards: AltscreenCards::Top,
        }
        .to_air_play();
        assert_eq!(plain.safe_area, None);
        assert_eq!(
            (plain.width_physical_mm, plain.height_physical_mm),
            (Some(300), Some(112))
        );
    }

    #[test]
    fn each_view_asks_for_its_cluster_url_with_the_cards_placed_as_set() {
        let urls: Vec<(AltscreenContent, String)> = [
            AltscreenContent::Hud,
            AltscreenContent::Map,
            AltscreenContent::MapCard,
            AltscreenContent::Card,
        ]
        .into_iter()
        .map(|content| (content, altscreen_url(content, AltscreenCards::Auto)))
        .collect();

        assert_eq!(
            urls,
            vec![
                (
                    AltscreenContent::Hud,
                    "maps:/car/instrumentcluster/instructioncard".to_owned()
                ),
                (AltscreenContent::Map, "maps:/car/instrumentcluster/map".to_owned()),
                (AltscreenContent::MapCard, "maps:/car/instrumentcluster".to_owned()),
                (
                    AltscreenContent::Card,
                    "maps:/car/instrumentcluster/instructioncard".to_owned()
                ),
            ]
        );
        assert_eq!(
            altscreen_url(AltscreenContent::MapCard, AltscreenCards::Right),
            "maps:/car/instrumentcluster?showETA=yes&maneuverLayout=rightAligned"
        );
        assert_eq!(
            altscreen_url(AltscreenContent::Map, AltscreenCards::Top),
            "maps:/car/instrumentcluster/map?showETA=yes&maneuverLayout=topAligned"
        );
    }
}
