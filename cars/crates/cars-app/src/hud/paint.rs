// SPDX-License-Identifier: GPL-3.0-only
// The arrow follows ChairPlay (io/github/numberonebot/chairplay/hud/HudRoute.kt, HudStyle.kt); the rest is original to cars.

use std::f32::consts::PI;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use cars_session::data::types::ManeuverType;
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

use super::state::HudState;

const REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
const SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");

type Rgb = [u8; 3];

const BACKGROUND: Rgb = [0, 0, 0];
const WHITE: Rgb = [0xff, 0xff, 0xff];
const GREY: Rgb = [0x9a, 0x9a, 0xa0];
const DIM: Rgb = [0x48, 0x48, 0x4a];
const ACCENT: Rgb = [0x52, 0xc4, 0xff];
const ELLIPSIS: char = '…';

const ARRIVALS: [ManeuverType; 5] = [
    ManeuverType::ArriveAtDestination,
    ManeuverType::ArriveAtDestinationLeft,
    ManeuverType::ArriveAtDestinationRight,
    ManeuverType::ArriveEndOfNavigation,
    ManeuverType::ArriveEndOfDirections,
];

pub const NO_ROUTE: &str = "No route";

/// Draws the HUD on black, sized by the window's height: the arrow on the left and the lines beside it.
pub struct Painter {
    regular: FontRef<'static>,
    semibold: FontRef<'static>,
}

struct Line<'a> {
    text: String,
    font: &'a FontRef<'static>,
    size: f32,
    rgb: Rgb,
    spacing: f32,
}

impl Painter {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            regular: FontRef::try_from_slice(REGULAR)?,
            semibold: FontRef::try_from_slice(SEMIBOLD)?,
        })
    }

    pub fn paint(&self, state: &HudState, width: u32, height: u32) -> Option<Pixmap> {
        let mut pixmap = Pixmap::new(width, height)?;
        pixmap.fill(color(BACKGROUND, 1.0));
        let (w, h) = (width as f32, height as f32);
        let pad = 0.14 * h;
        let icon = (h - 2.0 * pad).min(0.4 * w).max(1.0);
        let icon_y = (h - icon) / 2.0;
        let text_x = pad + icon + 0.12 * h;
        let text_width = w - text_x - pad;

        let Some(maneuver) = &state.maneuver else {
            navigation_icon(&mut pixmap, pad, icon_y, icon);
            let line = Line {
                text: NO_ROUTE.to_owned(),
                font: &self.semibold,
                size: 0.2 * h,
                rgb: GREY,
                spacing: 1.0,
            };
            self.lines(&mut pixmap, &[line], text_x, text_width, h / 2.0);
            return Some(pixmap);
        };

        self.arrow(&mut pixmap, maneuver.type_code, pad, icon_y, icon);
        let mut lines = Vec::new();
        if let Some(distance) = &maneuver.distance {
            lines.push(Line {
                text: distance.clone(),
                font: &self.semibold,
                size: 0.27 * h,
                rgb: WHITE,
                spacing: 1.05,
            });
        }
        if let Some(road) = maneuver.road.as_ref().or(maneuver.description.as_ref()) {
            lines.push(Line {
                text: road.clone(),
                font: &self.regular,
                size: 0.135 * h,
                rgb: GREY,
                spacing: 1.3,
            });
        }
        if let Some(arrival) = &state.arrival {
            if let Some(line) = arrival.line() {
                lines.push(Line {
                    text: line,
                    font: &self.regular,
                    size: 0.105 * h,
                    rgb: WHITE,
                    spacing: 1.6,
                });
            }
            if let Some(destination) = &arrival.destination {
                lines.push(Line {
                    text: destination.clone(),
                    font: &self.regular,
                    size: 0.095 * h,
                    rgb: GREY,
                    spacing: 1.3,
                });
            }
        }
        self.lines(&mut pixmap, &lines, text_x, text_width, h / 2.0);
        Some(pixmap)
    }

    /// The lines left-aligned at `x`, each cut to `width`, the block centred on `center_y`.
    fn lines(&self, pixmap: &mut Pixmap, lines: &[Line<'_>], x: f32, width: f32, center_y: f32) {
        let block: f32 = lines.iter().map(|line| line.size * line.spacing).sum();
        let mut y = center_y - block / 2.0;
        for line in lines {
            let middle = y + line.size * line.spacing / 2.0;
            let text = fit(line.font, &line.text, line.size, width);
            let scaled = line.font.as_scaled(scale(line.font, line.size));
            let baseline = middle + (scaled.ascent() + scaled.descent()) / 2.0;
            draw_text(pixmap, line.font, &text, line.size, x, baseline, line.rgb);
            y += line.size * line.spacing;
        }
    }

    /// A stem from the bottom bending toward the turn, a ring with the exit for roundabouts, a flag for arriving.
    fn arrow(&self, pixmap: &mut Pixmap, type_code: Option<u8>, x: f32, y: f32, size: f32) {
        let kind = type_code.and_then(ManeuverType::from_code);
        let cx = x + size / 2.0;
        let stroke = stroke(size * 0.11);
        let exit = kind.and_then(ManeuverType::roundabout_exit);
        if exit.is_some() || matches!(kind, Some(ManeuverType::EnterRoundabout | ManeuverType::ExitRoundabout)) {
            if let Some(ring) = PathBuilder::from_circle(cx, y + size * 0.45, size * 0.26) {
                pixmap.stroke_path(&ring, &paint(ACCENT), &stroke, Transform::identity(), None);
            }
            let mut stem = PathBuilder::new();
            stem.move_to(cx, y + size * 0.95);
            stem.line_to(cx, y + size * 0.71);
            if let Some(stem) = stem.finish() {
                pixmap.stroke_path(&stem, &paint(ACCENT), &stroke, Transform::identity(), None);
            }
            if let Some(exit) = exit {
                self.centred(pixmap, &exit.to_string(), cx, y + size * 0.45, size * 0.3);
            }
            return;
        }
        if kind.is_some_and(|kind| ARRIVALS.contains(&kind)) {
            flag_icon(pixmap, x, y, size);
            return;
        }
        let degrees: f32 = match kind {
            Some(ManeuverType::LeftTurn | ManeuverType::LeftTurnAtEnd) => -90.0,
            Some(ManeuverType::RightTurn | ManeuverType::RightTurnAtEnd) => 90.0,
            Some(
                ManeuverType::SlightLeftTurn
                | ManeuverType::KeepLeft
                | ManeuverType::HighwayOffRampLeft
                | ManeuverType::ChangeHighwayLeft,
            ) => -40.0,
            Some(
                ManeuverType::SlightRightTurn
                | ManeuverType::KeepRight
                | ManeuverType::HighwayOffRampRight
                | ManeuverType::ChangeHighwayRight
                | ManeuverType::OffRamp,
            ) => 40.0,
            Some(ManeuverType::SharpLeftTurn) => -135.0,
            Some(ManeuverType::SharpRightTurn) => 135.0,
            Some(
                ManeuverType::UTurn
                | ManeuverType::UTurnWhenPossible
                | ManeuverType::StartRouteWithUTurn
                | ManeuverType::UTurnAtRoundabout,
            ) => 180.0,
            _ => 0.0,
        };
        let bend_y = y + size * 0.48;
        let u_turn = degrees == 180.0;
        let mut path = PathBuilder::new();
        path.move_to(cx, y + size * 0.95);
        path.line_to(cx, bend_y);
        let (tip_x, tip_y, head_angle) = if u_turn {
            let radius = size * 0.16;
            let k = 0.552_284_8 * radius;
            let center_x = cx - radius;
            path.cubic_to(cx, bend_y - k, center_x + k, bend_y - radius, center_x, bend_y - radius);
            path.cubic_to(
                center_x - k,
                bend_y - radius,
                center_x - radius,
                bend_y - k,
                center_x - radius,
                bend_y,
            );
            let tip = (cx - 2.0 * radius, bend_y + size * 0.22);
            path.line_to(tip.0, tip.1);
            (tip.0, tip.1, PI)
        } else {
            let angle = degrees.to_radians();
            let length = size * 0.36;
            let tip = (cx + angle.sin() * length, bend_y - angle.cos() * length);
            path.line_to(tip.0, tip.1);
            (tip.0, tip.1, angle)
        };
        if let Some(path) = path.finish() {
            pixmap.stroke_path(&path, &paint(ACCENT), &stroke, Transform::identity(), None);
        }
        let head = size * 0.2;
        let corner = |turn: f32, reach: f32| {
            (
                tip_x + (head_angle + turn).sin() * reach,
                tip_y - (head_angle + turn).cos() * reach,
            )
        };
        let mut triangle = PathBuilder::new();
        let front = corner(0.0, head * 0.6);
        let left = corner(-2.4, head);
        let right = corner(2.4, head);
        triangle.move_to(front.0, front.1);
        triangle.line_to(left.0, left.1);
        triangle.line_to(right.0, right.1);
        triangle.close();
        if let Some(triangle) = triangle.finish() {
            let mut round = stroke.clone();
            round.width = size * 0.04;
            pixmap.fill_path(
                &triangle,
                &paint(ACCENT),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
            pixmap.stroke_path(&triangle, &paint(ACCENT), &round, Transform::identity(), None);
        }
    }

    fn centred(&self, pixmap: &mut Pixmap, text: &str, cx: f32, cy: f32, size: f32) {
        let font = &self.semibold;
        let scaled = font.as_scaled(scale(font, size));
        let x = cx - measure(font, text, size) / 2.0;
        let baseline = cy + (scaled.ascent() + scaled.descent()) / 2.0;
        draw_text(pixmap, font, text, size, x, baseline, WHITE);
    }
}

/// `size` is the em size in pixels; ab_glyph scales by the font's ascent-to-descent height.
fn scale(font: &FontRef<'_>, size: f32) -> PxScale {
    let em = font.units_per_em().unwrap_or(1.0);
    PxScale::from(size * font.height_unscaled() / em)
}

fn measure(font: &FontRef<'_>, text: &str, size: f32) -> f32 {
    let scaled = font.as_scaled(scale(font, size));
    let mut width = 0.0;
    let mut previous = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(previous) = previous {
            width += scaled.kern(previous, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    width
}

/// `text` as it fits in `width`, cut with an ellipsis when it does not.
pub fn fit(font: &FontRef<'_>, text: &str, size: f32, width: f32) -> String {
    if measure(font, text, size) <= width {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate: String = chars.iter().collect::<String>().trim_end().to_owned() + &ELLIPSIS.to_string();
        if measure(font, &candidate, size) <= width {
            return candidate;
        }
    }
    String::new()
}

fn draw_text(pixmap: &mut Pixmap, font: &FontRef<'_>, text: &str, size: f32, x: f32, baseline: f32, rgb: Rgb) {
    let px = scale(font, size);
    let scaled = font.as_scaled(px);
    let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
    let data = pixmap.data_mut();
    let mut caret = x;
    let mut previous = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(previous) = previous {
            caret += scaled.kern(previous, id);
        }
        let glyph = id.with_scale_and_position(px, point(caret, baseline));
        caret += scaled.h_advance(id);
        previous = Some(id);
        let Some(outlined) = font.outline_glyph(glyph) else {
            continue;
        };
        let bounds = outlined.px_bounds();
        outlined.draw(|gx, gy, coverage| {
            let px = bounds.min.x as i32 + gx as i32;
            let py = bounds.min.y as i32 + gy as i32;
            if px < 0 || py < 0 || px >= width || py >= height {
                return;
            }
            let alpha = coverage.clamp(0.0, 1.0);
            let index = (py as usize * width as usize + px as usize) * 4;
            for (channel, value) in rgb.iter().chain(&[0xff]).enumerate() {
                let dst = &mut data[index + channel];
                *dst = (f32::from(*value) * alpha + f32::from(*dst) * (1.0 - alpha)).round() as u8;
            }
        });
    }
}

fn color(rgb: Rgb, alpha: f32) -> Color {
    Color::from_rgba8(rgb[0], rgb[1], rgb[2], (alpha * 255.0).round() as u8)
}

fn paint(rgb: Rgb) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color(rgb, 1.0));
    paint.anti_alias = true;
    paint
}

fn stroke(width: f32) -> Stroke {
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    }
}

/// A 24-unit lucide icon grid mapped onto a `size` square at (`x`, `y`).
struct Grid {
    x: f32,
    y: f32,
    unit: f32,
}

impl Grid {
    fn new(x: f32, y: f32, size: f32) -> Self {
        Self {
            x,
            y,
            unit: size / 24.0,
        }
    }

    fn at(&self, u: f32, v: f32) -> (f32, f32) {
        (self.x + u * self.unit, self.y + v * self.unit)
    }

    fn stroke(&self) -> Stroke {
        stroke(2.0 * self.unit)
    }
}

/// lucide "navigation".
fn navigation_icon(pixmap: &mut Pixmap, x: f32, y: f32, size: f32) {
    let grid = Grid::new(x, y, size);
    let mut path = PathBuilder::new();
    for (index, (u, v)) in [(3.0, 11.0), (22.0, 2.0), (13.0, 21.0), (11.0, 13.0)]
        .into_iter()
        .enumerate()
    {
        let (px, py) = grid.at(u, v);
        if index == 0 {
            path.move_to(px, py);
        } else {
            path.line_to(px, py);
        }
    }
    path.close();
    if let Some(path) = path.finish() {
        pixmap.stroke_path(&path, &paint(DIM), &grid.stroke(), Transform::identity(), None);
    }
}

/// lucide "flag".
fn flag_icon(pixmap: &mut Pixmap, x: f32, y: f32, size: f32) {
    let grid = Grid::new(x, y, size);
    let mut path = PathBuilder::new();
    let segments: [[(f32, f32); 3]; 3] = [
        [(4.0, 15.0), (5.0, 14.0), (8.0, 14.0)],
        [(11.0, 14.0), (13.0, 16.0), (16.0, 16.0)],
        [(19.0, 16.0), (20.0, 15.0), (20.0, 15.0)],
    ];
    let back: [[(f32, f32); 3]; 3] = [
        [(20.0, 3.0), (19.0, 4.0), (16.0, 4.0)],
        [(13.0, 4.0), (11.0, 2.0), (8.0, 2.0)],
        [(5.0, 2.0), (4.0, 3.0), (4.0, 3.0)],
    ];
    let start = grid.at(4.0, 15.0);
    path.move_to(start.0, start.1);
    let curve = |points: &[(f32, f32); 3], path: &mut PathBuilder| {
        let [a, b, c] = points.map(|(u, v)| grid.at(u, v));
        path.cubic_to(a.0, a.1, b.0, b.1, c.0, c.1);
    };
    for segment in &segments {
        curve(segment, &mut path);
    }
    let top = grid.at(20.0, 3.0);
    path.line_to(top.0, top.1);
    for segment in &back {
        curve(segment, &mut path);
    }
    path.close();
    let pole = (grid.at(4.0, 22.0), grid.at(4.0, 15.0));
    path.move_to(pole.0.0, pole.0.1);
    path.line_to(pole.1.0, pole.1.1);
    if let Some(path) = path.finish() {
        let mut body = paint(ACCENT);
        body.set_color(color(ACCENT, 0.25));
        pixmap.fill_path(&path, &body, FillRule::Winding, Transform::identity(), None);
        pixmap.stroke_path(&path, &paint(ACCENT), &grid.stroke(), Transform::identity(), None);
    }
}

#[cfg(test)]
mod tests {
    use cars_session::data::types::KtEnum;

    use super::*;
    use crate::hud::state::{HudArrival, HudManeuver};

    fn route(type_code: u8) -> HudState {
        HudState {
            maneuver: Some(HudManeuver {
                type_code: Some(type_code),
                distance: Some("150 m".to_owned()),
                road: Some("Main Street".to_owned()),
                description: None,
            }),
            arrival: Some(HudArrival {
                time: Some("01:49".to_owned()),
                remaining: Some("22 min · 15 km".to_owned()),
                destination: Some("Home".to_owned()),
            }),
        }
    }

    fn count(pixmap: &Pixmap, rgb: Rgb, columns: std::ops::Range<u32>) -> usize {
        let width = pixmap.width();
        pixmap
            .pixels()
            .iter()
            .enumerate()
            .filter(|(index, pixel)| {
                columns.contains(&(*index as u32 % width)) && [pixel.red(), pixel.green(), pixel.blue()] == rgb
            })
            .count()
    }

    #[test]
    fn no_route_draws_the_dim_icon_and_the_grey_words() {
        let pixmap = Painter::new().unwrap().paint(&HudState::default(), 480, 150).unwrap();

        assert!(count(&pixmap, DIM, 0..150) > 50);
        assert!(count(&pixmap, GREY, 150..480) > 50);
        assert_eq!(0, count(&pixmap, ACCENT, 0..480));
    }

    #[test]
    fn a_route_draws_the_arrow_on_the_left_and_the_text_beside_it() {
        let pixmap = Painter::new().unwrap().paint(&route(3), 480, 150).unwrap();

        assert!(count(&pixmap, ACCENT, 0..150) > 100);
        assert_eq!(0, count(&pixmap, ACCENT, 150..480));
        assert!(count(&pixmap, WHITE, 150..480) > 100);
        assert!(count(&pixmap, GREY, 150..480) > 50);
    }

    #[test]
    fn turns_point_their_way() {
        let painter = Painter::new().unwrap();
        let left = painter.paint(&route(ManeuverType::LeftTurn.code()), 480, 150).unwrap();
        let right = painter.paint(&route(ManeuverType::RightTurn.code()), 480, 150).unwrap();

        assert!(count(&left, ACCENT, 21..65) > 3 * count(&left, ACCENT, 86..129));
        assert!(count(&right, ACCENT, 86..129) > 3 * count(&right, ACCENT, 21..65));
    }

    #[test]
    fn every_maneuver_and_tiny_windows_paint() {
        let painter = Painter::new().unwrap();
        for &kind in ManeuverType::ALL {
            assert!(painter.paint(&route(kind.code()), 300, 100).is_some(), "{kind}");
        }
        assert!(painter.paint(&route(200), 1, 1).is_some());
        assert!(painter.paint(&HudState::default(), 0, 10).is_none());
    }

    #[test]
    fn long_text_is_cut_to_fit_with_an_ellipsis() {
        let painter = Painter::new().unwrap();
        let font = &painter.regular;
        let long = "Avenue of the Americas and then some more road";

        let cut = fit(font, long, 20.0, 150.0);

        assert!(cut.ends_with(ELLIPSIS), "{cut}");
        assert!(measure(font, &cut, 20.0) <= 150.0);
        assert!(long.starts_with(cut.trim_end_matches(ELLIPSIS)));
        assert_eq!("Short", fit(font, "Short", 20.0, 150.0));
        assert_eq!("", fit(font, long, 20.0, 1.0));
    }
}
