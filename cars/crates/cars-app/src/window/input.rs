// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/WindowInput.kt, io/github/numberonebot/chairplay/input/TouchMapper.kt).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use winit::event::TouchPhase;
use winit::keyboard::Key;

const PIXELS_PER_WHEEL_STEP: f64 = 40.0;
const SCROLL_LINE_SHARE: f64 = 0.1;
const SCROLL_SLOP_SHARE: f64 = 0.04;
pub const SCROLL_IDLE: Duration = Duration::from_millis(120);
const SCROLL_GLIDE: Duration = Duration::from_millis(150);
const SCROLL_FRAME: Duration = Duration::from_millis(16);

#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    Pointer(PointerContact),
    Key { key: Key, pressed: bool, repeat: bool },
    Wheel { steps: i32 },
    Focus(bool),
    CloseRequested,
    ClusterClosed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PointerSource {
    Mouse,
    Touch(u64),
    Scroll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerPhase {
    Down,
    Move,
    Up,
}

/// One sample of a contact, at a 0..1 point of the picture (x right, y down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerContact {
    pub source: PointerSource,
    pub phase: PointerPhase,
    pub x: f64,
    pub y: f64,
}

/// Where the picture lies in the surface, in surface pixels from the top left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The part of the surface the picture is fitted into: all of it but a band of `top` pixels across its top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentArea {
    pub top: u32,
    pub size: (u32, u32),
}

impl ContentArea {
    pub fn in_band(&self, position: (f64, f64)) -> bool {
        position.1 < f64::from(self.top)
    }

    /// A surface pixel position in the area's own coordinates.
    pub fn local(&self, position: (f64, f64)) -> (f64, f64) {
        (position.0, position.1 - f64::from(self.top))
    }
}

pub fn content_area(surface: (u32, u32), top: u32) -> ContentArea {
    let top = top.min(surface.1);
    ContentArea {
        top,
        size: (surface.0, surface.1 - top),
    }
}

/// Moves the window with a pointer held on the band, in screen pixels. AppKit's own drag
/// (`performWindowDragWithEvent:`) never begins for this borderless window when the press is synthetic, as from
/// remote control or accessibility tools, so the window follows the pointer by hand.
#[derive(Debug, Default)]
pub struct WindowDrag {
    grab: Option<WindowGrab>,
}

#[derive(Debug)]
struct WindowGrab {
    pointer: (f64, f64),
    window: (f64, f64),
}

impl WindowDrag {
    pub fn start(&mut self, pointer: (f64, f64), window: (f64, f64)) {
        self.grab = Some(WindowGrab { pointer, window });
    }

    pub fn is_active(&self) -> bool {
        self.grab.is_some()
    }

    /// Where the window's top left goes for the pointer at `pointer`; None when no drag is under way.
    pub fn moved(&self, pointer: (f64, f64)) -> Option<(f64, f64)> {
        self.grab.as_ref().map(|grab| {
            (
                grab.window.0 + pointer.0 - grab.pointer.0,
                grab.window.1 + pointer.1 - grab.pointer.1,
            )
        })
    }

    /// Ends the drag; true if one was under way.
    pub fn end(&mut self) -> bool {
        self.grab.take().is_some()
    }
}

/// Fits a `picture` sized picture inside a `surface` sized area at its own aspect ratio, centred. The
/// renderer and the pointer mapping share it, so the integer rounding of both agrees.
pub fn letterbox(surface: (u32, u32), picture: (u32, u32)) -> Option<PictureRect> {
    let (fw, fh) = surface;
    let (pw, ph) = picture;
    if fw == 0 || fh == 0 || pw == 0 || ph == 0 {
        return None;
    }
    let scale = (f64::from(fw) / f64::from(pw)).min(f64::from(fh) / f64::from(ph));
    let width = (f64::from(pw) * scale) as u32;
    let height = (f64::from(ph) * scale) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some(PictureRect {
        x: fw.saturating_sub(width) / 2,
        y: fh.saturating_sub(height) / 2,
        width,
        height,
    })
}

/// Maps a surface pixel position to a 0..1 point of the letterboxed picture. Outside the picture it is
/// `None`, or the nearest point on its edge when `clamp`.
pub fn map_pointer(position: (f64, f64), surface: (u32, u32), picture: (u32, u32), clamp: bool) -> Option<(f64, f64)> {
    let rect = letterbox(surface, picture)?;
    let x = (position.0 - f64::from(rect.x)) / f64::from(rect.width);
    let y = (position.1 - f64::from(rect.y)) / f64::from(rect.height);
    let inside = (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y);
    if !inside && !clamp {
        return None;
    }
    Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

/// Turns raw presses, moves and releases into contacts: a press on the picture starts one, moves while
/// held follow it (held at the picture's edge once outside), and the release lifts it where it last was.
/// Presses on the bars, and everything until their release, produce nothing.
#[derive(Debug, Default)]
pub struct PointerTracker {
    held: HashMap<PointerSource, (f64, f64)>,
}

impl PointerTracker {
    pub fn press(
        &mut self,
        source: PointerSource,
        position: (f64, f64),
        surface: (u32, u32),
        picture: (u32, u32),
    ) -> Option<PointerContact> {
        self.held.remove(&source);
        let (x, y) = map_pointer(position, surface, picture, false)?;
        self.held.insert(source, (x, y));
        Some(PointerContact {
            source,
            phase: PointerPhase::Down,
            x,
            y,
        })
    }

    pub fn moved(
        &mut self,
        source: PointerSource,
        position: (f64, f64),
        surface: (u32, u32),
        picture: (u32, u32),
    ) -> Option<PointerContact> {
        let last = self.held.get_mut(&source)?;
        let (x, y) = map_pointer(position, surface, picture, true)?;
        if *last == (x, y) {
            return None;
        }
        *last = (x, y);
        Some(PointerContact {
            source,
            phase: PointerPhase::Move,
            x,
            y,
        })
    }

    /// A cancelled touch lifts where it last was, as a release does.
    pub fn touch(
        &mut self,
        source: PointerSource,
        phase: TouchPhase,
        position: (f64, f64),
        surface: (u32, u32),
        picture: (u32, u32),
    ) -> Option<PointerContact> {
        match phase {
            TouchPhase::Started => self.press(source, position, surface, picture),
            TouchPhase::Moved => self.moved(source, position, surface, picture),
            TouchPhase::Ended | TouchPhase::Cancelled => self.release(source),
        }
    }

    pub fn release(&mut self, source: PointerSource) -> Option<PointerContact> {
        let (x, y) = self.held.remove(&source)?;
        Some(PointerContact {
            source,
            phase: PointerPhase::Up,
            x,
            y,
        })
    }

    pub fn is_held(&self, source: PointerSource) -> bool {
        self.held.contains_key(&source)
    }

    pub fn any_held(&self) -> bool {
        !self.held.is_empty()
    }
}

/// Collects wheel deltas into whole steps, positive away from the user, keeping the remainder.
#[derive(Debug, Default)]
pub struct WheelAccumulator {
    pending: f64,
}

impl WheelAccumulator {
    pub fn lines(&mut self, lines: f64) -> Option<i32> {
        self.add(lines)
    }

    pub fn pixels(&mut self, pixels: f64) -> Option<i32> {
        self.add(pixels / PIXELS_PER_WHEEL_STEP)
    }

    fn add(&mut self, steps: f64) -> Option<i32> {
        if !steps.is_finite() {
            return None;
        }
        self.pending += steps;
        let whole = self.pending.trunc();
        if whole == 0.0 {
            return None;
        }
        self.pending -= whole;
        Some(whole.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
    }
}

/// A wheel or trackpad scroll as the window reports it: lines from a notched wheel, surface pixels from a
/// trackpad or a precise wheel. Positive moves the content right and down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollDelta {
    Lines(f64, f64),
    Pixels(f64, f64),
}

/// Scrolls the picture as a finger would: a drag that presses where the pointer is once the scroll has gone
/// past a tap's reach, follows the deltas, and lifts after `SCROLL_IDLE` without one or at the picture's edge.
/// A line moves a tenth of the picture's height, about a row of a CarPlay list. Pixels move the finger at once,
/// as a trackpad already sends them a frame apart; a line glides over `SCROLL_GLIDE` in `SCROLL_FRAME` steps and
/// slows to a stop, because iOS flings a list as fast as the last moves before the lift.
#[derive(Debug, Default)]
pub struct ScrollDrag {
    invert: bool,
    drag: Option<Drag>,
}

#[derive(Debug)]
struct Drag {
    start: (f64, f64),
    at: (f64, f64),
    pressed: bool,
    glide: Option<Glide>,
    last: Instant,
}

#[derive(Debug)]
struct Glide {
    from: (f64, f64),
    to: (f64, f64),
    began: Instant,
    next: Instant,
    past_edge: bool,
}

impl Glide {
    fn position(&self, now: Instant) -> ((f64, f64), bool) {
        let progress = (now.saturating_duration_since(self.began).as_secs_f64() / SCROLL_GLIDE.as_secs_f64()).min(1.0);
        let eased = 1.0 - (1.0 - progress).powi(3);
        let at = (
            self.from.0 + (self.to.0 - self.from.0) * eased,
            self.from.1 + (self.to.1 - self.from.1) * eased,
        );
        (at, progress >= 1.0)
    }
}

impl ScrollDrag {
    pub fn new(invert: bool) -> Self {
        ScrollDrag { invert, drag: None }
    }

    pub fn scroll(
        &mut self,
        delta: ScrollDelta,
        cursor: (f64, f64),
        surface: (u32, u32),
        picture: (u32, u32),
        now: Instant,
    ) -> Vec<PointerContact> {
        let Some(rect) = letterbox(surface, picture) else {
            return Vec::new();
        };
        let (width, height) = (f64::from(picture.0), f64::from(picture.1));
        let (dx, dy, glides) = match delta {
            ScrollDelta::Lines(x, y) => (x * SCROLL_LINE_SHARE * height / width, y * SCROLL_LINE_SHARE, true),
            ScrollDelta::Pixels(x, y) => (x / f64::from(rect.width), y / f64::from(rect.height), false),
        };
        if !dx.is_finite() || !dy.is_finite() {
            return Vec::new();
        }
        let sign = if self.invert { -1.0 } else { 1.0 };
        let (dx, dy) = (sign * dx, sign * dy);
        let mut contacts = self.tick(now);
        let mut drag = match self.drag.take() {
            Some(drag) => drag,
            None => {
                let Some(start) = map_pointer(cursor, surface, picture, false) else {
                    return contacts;
                };
                Drag {
                    start,
                    at: start,
                    pressed: false,
                    glide: None,
                    last: now,
                }
            }
        };
        drag.last = now;
        if !glides && let Some(glide) = drag.glide.as_mut() {
            glide.from = (glide.from.0 + dx, glide.from.1 + dy);
            glide.to = (glide.to.0 + dx, glide.to.1 + dy);
            self.drag = Some(drag);
            return contacts;
        }
        let goal = drag.glide.as_ref().map_or(drag.at, |glide| glide.to);
        let target = (goal.0 + dx, goal.1 + dy);
        let inside = (0.0..=1.0).contains(&target.0) && (0.0..=1.0).contains(&target.1);
        let reached = (target.0.clamp(0.0, 1.0), target.1.clamp(0.0, 1.0));
        if !drag.pressed {
            let reach = ((reached.0 - drag.start.0) * width).hypot((reached.1 - drag.start.1) * height);
            if reach < SCROLL_SLOP_SHARE * height {
                if inside {
                    drag.at = target;
                    self.drag = Some(drag);
                }
                return contacts;
            }
            drag.pressed = true;
            contacts.push(scroll_contact(PointerPhase::Down, drag.start));
            if glides {
                drag.at = drag.start;
            }
        }
        if glides {
            drag.glide = Some(Glide {
                from: drag.at,
                to: reached,
                began: now,
                next: now + SCROLL_FRAME,
                past_edge: !inside,
            });
            self.drag = Some(drag);
            return contacts;
        }
        drag.at = reached;
        contacts.push(scroll_contact(PointerPhase::Move, reached));
        if inside {
            self.drag = Some(drag);
        } else {
            contacts.push(scroll_contact(PointerPhase::Up, reached));
        }
        contacts
    }

    /// Moves a gliding drag on by a frame once one is due, and lifts the drag once the scrolling has paused for
    /// `SCROLL_IDLE`.
    pub fn tick(&mut self, now: Instant) -> Vec<PointerContact> {
        let Some(mut drag) = self.drag.take() else {
            return Vec::new();
        };
        let mut contacts = Vec::new();
        if let Some(glide) = drag.glide.as_mut() {
            if now < glide.next {
                self.drag = Some(drag);
                return contacts;
            }
            glide.next = now + SCROLL_FRAME;
            let (target, done) = glide.position(now);
            let inside = (0.0..=1.0).contains(&target.0) && (0.0..=1.0).contains(&target.1);
            let reached = (target.0.clamp(0.0, 1.0), target.1.clamp(0.0, 1.0));
            if reached != drag.at {
                drag.at = reached;
                contacts.push(scroll_contact(PointerPhase::Move, reached));
            }
            if done || !inside {
                let edge = glide.past_edge || !inside;
                drag.glide = None;
                drag.last = now;
                if edge {
                    contacts.push(scroll_contact(PointerPhase::Up, reached));
                    return contacts;
                }
            }
            self.drag = Some(drag);
            return contacts;
        }
        if now >= drag.last + SCROLL_IDLE {
            contacts.extend(drag.pressed.then(|| scroll_contact(PointerPhase::Up, drag.at)));
        } else {
            self.drag = Some(drag);
        }
        contacts
    }

    pub fn cancel(&mut self) -> Option<PointerContact> {
        let drag = self.drag.take()?;
        drag.pressed.then(|| scroll_contact(PointerPhase::Up, drag.at))
    }

    pub fn deadline(&self) -> Option<Instant> {
        let drag = self.drag.as_ref()?;
        Some(drag.glide.as_ref().map_or(drag.last + SCROLL_IDLE, |glide| glide.next))
    }
}

fn scroll_contact(phase: PointerPhase, (x, y): (f64, f64)) -> PointerContact {
    PointerContact {
        source: PointerSource::Scroll,
        phase,
        x,
        y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUSE: PointerSource = PointerSource::Mouse;

    #[test]
    fn letterbox_fills_matching_aspect() {
        assert_eq!(
            letterbox((1600, 900), (800, 450)),
            Some(PictureRect {
                x: 0,
                y: 0,
                width: 1600,
                height: 900
            })
        );
    }

    #[test]
    fn letterbox_bars_left_and_right_for_a_wide_window() {
        assert_eq!(
            letterbox((1000, 480), (800, 480)),
            Some(PictureRect {
                x: 100,
                y: 0,
                width: 800,
                height: 480
            })
        );
    }

    #[test]
    fn letterbox_bars_top_and_bottom_for_a_tall_window() {
        assert_eq!(
            letterbox((800, 800), (800, 480)),
            Some(PictureRect {
                x: 0,
                y: 160,
                width: 800,
                height: 480
            })
        );
    }

    #[test]
    fn letterbox_rounds_down_and_centres_with_integer_offsets() {
        assert_eq!(
            letterbox((1001, 333), (320, 240)),
            Some(PictureRect {
                x: 278,
                y: 0,
                width: 444,
                height: 333
            })
        );
    }

    #[test]
    fn letterbox_of_nothing_is_none() {
        assert_eq!(letterbox((0, 600), (800, 480)), None);
        assert_eq!(letterbox((800, 600), (0, 480)), None);
        assert_eq!(letterbox((1, 1), (10_000, 10)), None);
    }

    #[test]
    fn map_pointer_corners_and_centre_of_letterboxed_picture() {
        let surface = (1000, 480);
        let picture = (800, 480);
        assert_eq!(map_pointer((100.0, 0.0), surface, picture, false), Some((0.0, 0.0)));
        assert_eq!(map_pointer((900.0, 480.0), surface, picture, false), Some((1.0, 1.0)));
        assert_eq!(map_pointer((500.0, 240.0), surface, picture, false), Some((0.5, 0.5)));
        assert_eq!(map_pointer((300.0, 120.0), surface, picture, false), Some((0.25, 0.25)));
    }

    #[test]
    fn map_pointer_ignores_the_bars() {
        let surface = (1000, 480);
        let picture = (800, 480);
        assert_eq!(map_pointer((99.0, 240.0), surface, picture, false), None);
        assert_eq!(map_pointer((901.0, 240.0), surface, picture, false), None);
        let tall = (800, 800);
        assert_eq!(map_pointer((400.0, 100.0), tall, picture, false), None);
        assert_eq!(map_pointer((400.0, 700.0), tall, picture, false), None);
        assert_eq!(map_pointer((400.0, 400.0), tall, picture, false), Some((0.5, 0.5)));
    }

    #[test]
    fn the_window_follows_a_pointer_held_on_the_band() {
        let mut drag = WindowDrag::default();
        assert_eq!(drag.moved((500.0, 300.0)), None);
        drag.start((800.0, 228.0), (700.0, 200.0));
        assert!(drag.is_active());
        assert_eq!(drag.moved((800.0, 228.0)), Some((700.0, 200.0)));
        assert_eq!(drag.moved((960.0, 348.0)), Some((860.0, 320.0)));
        assert_eq!(drag.moved((640.0, 128.0)), Some((540.0, 100.0)));
        assert!(drag.end());
        assert!(!drag.is_active());
        assert_eq!(drag.moved((960.0, 348.0)), None);
        assert!(!drag.end());
    }

    #[test]
    fn the_picture_fills_the_area_below_the_band() {
        let picture = (1280, 720);
        let area = content_area((2560, 1504), 64);
        assert_eq!(area.size, (2560, 1440));
        assert_eq!(
            letterbox(area.size, picture),
            Some(PictureRect {
                x: 0,
                y: 0,
                width: 2560,
                height: 1440
            })
        );
        assert!(area.in_band((100.0, 63.5)));
        assert!(!area.in_band((100.0, 64.0)));
        assert_eq!(
            map_pointer(area.local((0.0, 64.0)), area.size, picture, false),
            Some((0.0, 0.0))
        );
        assert_eq!(
            map_pointer(area.local((1280.0, 784.0)), area.size, picture, false),
            Some((0.5, 0.5))
        );
        assert_eq!(map_pointer(area.local((1280.0, 10.0)), area.size, picture, false), None);
        assert_eq!(
            map_pointer(area.local((1280.0, 10.0)), area.size, picture, true),
            Some((0.5, 0.0))
        );
        assert_eq!(
            content_area((100, 40), 64),
            ContentArea {
                top: 40,
                size: (100, 0)
            }
        );
    }

    #[test]
    fn map_pointer_clamps_to_the_edge_when_asked() {
        let surface = (1000, 480);
        let picture = (800, 480);
        assert_eq!(map_pointer((0.0, -50.0), surface, picture, true), Some((0.0, 0.0)));
        assert_eq!(map_pointer((2000.0, 240.0), surface, picture, true), Some((1.0, 0.5)));
    }

    #[test]
    fn map_pointer_without_a_picture_is_none() {
        assert_eq!(map_pointer((10.0, 10.0), (800, 480), (0, 0), true), None);
    }

    #[test]
    fn press_drag_release_on_the_picture() {
        let mut tracker = PointerTracker::default();
        let surface = (1000, 480);
        let picture = (800, 480);
        let down = tracker.press(MOUSE, (500.0, 240.0), surface, picture).unwrap();
        assert_eq!(
            down,
            PointerContact {
                source: MOUSE,
                phase: PointerPhase::Down,
                x: 0.5,
                y: 0.5
            }
        );
        let moved = tracker.moved(MOUSE, (300.0, 120.0), surface, picture).unwrap();
        assert_eq!(
            moved,
            PointerContact {
                source: MOUSE,
                phase: PointerPhase::Move,
                x: 0.25,
                y: 0.25
            }
        );
        let up = tracker.release(MOUSE).unwrap();
        assert_eq!(
            up,
            PointerContact {
                source: MOUSE,
                phase: PointerPhase::Up,
                x: 0.25,
                y: 0.25
            }
        );
        assert!(!tracker.is_held(MOUSE));
    }

    #[test]
    fn a_click_that_does_not_move_is_a_press_and_a_release() {
        let mut tracker = PointerTracker::default();
        let surface = (1000, 480);
        let picture = (800, 480);
        tracker.press(MOUSE, (500.0, 240.0), surface, picture).unwrap();
        assert_eq!(tracker.moved(MOUSE, (500.0, 240.0), surface, picture), None);
        let up = tracker.release(MOUSE).unwrap();
        assert_eq!((up.phase, up.x, up.y), (PointerPhase::Up, 0.5, 0.5));
    }

    #[test]
    fn press_on_the_bars_is_ignored_until_release() {
        let mut tracker = PointerTracker::default();
        let surface = (1000, 480);
        let picture = (800, 480);
        assert_eq!(tracker.press(MOUSE, (50.0, 240.0), surface, picture), None);
        assert_eq!(tracker.moved(MOUSE, (500.0, 240.0), surface, picture), None);
        assert_eq!(tracker.release(MOUSE), None);
    }

    #[test]
    fn hover_without_press_is_ignored() {
        let mut tracker = PointerTracker::default();
        assert_eq!(tracker.moved(MOUSE, (500.0, 240.0), (1000, 480), (800, 480)), None);
        assert_eq!(tracker.release(MOUSE), None);
    }

    #[test]
    fn drag_off_the_picture_holds_at_the_edge() {
        let mut tracker = PointerTracker::default();
        let surface = (1000, 480);
        let picture = (800, 480);
        tracker.press(MOUSE, (500.0, 240.0), surface, picture).unwrap();
        let moved = tracker.moved(MOUSE, (20.0, 240.0), surface, picture).unwrap();
        assert_eq!((moved.x, moved.y), (0.0, 0.5));
        let up = tracker.release(MOUSE).unwrap();
        assert_eq!((up.x, up.y), (0.0, 0.5));
    }

    #[test]
    fn touches_are_tracked_apart() {
        let mut tracker = PointerTracker::default();
        let surface = (800, 480);
        let picture = (800, 480);
        let a = PointerSource::Touch(1);
        let b = PointerSource::Touch(2);
        tracker.press(a, (0.0, 0.0), surface, picture).unwrap();
        tracker.press(b, (800.0, 480.0), surface, picture).unwrap();
        let up = tracker.release(a).unwrap();
        assert_eq!((up.source, up.x, up.y), (a, 0.0, 0.0));
        assert!(tracker.is_held(b));
    }

    #[test]
    fn a_cancelled_touch_lifts_where_it_last_was() {
        let mut tracker = PointerTracker::default();
        let surface = (800, 480);
        let picture = (800, 480);
        let finger = PointerSource::Touch(7);
        tracker
            .touch(finger, TouchPhase::Started, (400.0, 240.0), surface, picture)
            .unwrap();
        tracker
            .touch(finger, TouchPhase::Moved, (200.0, 120.0), surface, picture)
            .unwrap();
        let up = tracker
            .touch(finger, TouchPhase::Cancelled, (0.0, 0.0), surface, picture)
            .unwrap();
        assert_eq!((up.phase, up.x, up.y), (PointerPhase::Up, 0.25, 0.25));
        assert!(!tracker.is_held(finger));
        assert_eq!(
            tracker.touch(finger, TouchPhase::Cancelled, (0.0, 0.0), surface, picture),
            None
        );
    }

    #[test]
    fn wheel_lines_are_whole_steps() {
        let mut wheel = WheelAccumulator::default();
        assert_eq!(wheel.lines(1.0), Some(1));
        assert_eq!(wheel.lines(-3.0), Some(-3));
    }

    #[test]
    fn wheel_pixels_accumulate_into_steps() {
        let mut wheel = WheelAccumulator::default();
        assert_eq!(wheel.pixels(25.0), None);
        assert_eq!(wheel.pixels(25.0), Some(1));
        assert_eq!(wheel.pixels(-30.0), None);
        assert_eq!(wheel.pixels(-50.0), Some(-1));
        assert_eq!(wheel.pixels(f64::NAN), None);
    }

    const SURFACE: (u32, u32) = (800, 480);
    const PICTURE: (u32, u32) = (800, 480);

    fn phases(contacts: &[PointerContact]) -> Vec<(PointerPhase, f64, f64)> {
        contacts
            .iter()
            .map(|contact| {
                assert_eq!(contact.source, PointerSource::Scroll);
                (contact.phase, round(contact.x), round(contact.y))
            })
            .collect()
    }

    fn round(value: f64) -> f64 {
        (value * 1000.0).round() / 1000.0
    }

    fn play(scroll: &mut ScrollDrag, until: Instant) -> Vec<(Instant, PointerContact)> {
        let mut played = Vec::new();
        while let Some(deadline) = scroll.deadline().filter(|deadline| *deadline <= until) {
            played.extend(scroll.tick(deadline).into_iter().map(|contact| (deadline, contact)));
        }
        played
    }

    fn contacts(played: &[(Instant, PointerContact)]) -> Vec<PointerContact> {
        played.iter().map(|(_, contact)| *contact).collect()
    }

    #[test]
    fn a_wheel_notch_drags_the_list_a_row_from_the_pointer_and_lifts_when_it_stops() {
        let mut scroll = ScrollDrag::default();
        let now = Instant::now();
        let notch = scroll.scroll(ScrollDelta::Lines(0.0, -1.0), (400.0, 240.0), SURFACE, PICTURE, now);
        assert_eq!(phases(&notch), [(PointerPhase::Down, 0.5, 0.5)]);
        let glided = play(&mut scroll, now + SCROLL_GLIDE + SCROLL_FRAME);
        assert_eq!(phases(&contacts(&glided)).last(), Some(&(PointerPhase::Move, 0.5, 0.4)));
        let rested = glided.last().unwrap().0;
        assert_eq!(scroll.deadline(), Some(rested + SCROLL_IDLE));
        assert!(scroll.tick(rested + SCROLL_IDLE / 2).is_empty());
        let lift = scroll.tick(rested + SCROLL_IDLE);
        assert_eq!(phases(&lift), [(PointerPhase::Up, 0.5, 0.4)]);
        assert_eq!(scroll.deadline(), None);
    }

    #[test]
    fn a_wheel_notch_glides_to_a_stop_so_the_iphone_does_not_fling_the_list() {
        let mut scroll = ScrollDrag::default();
        let now = Instant::now();
        let mut played: Vec<(Instant, PointerContact)> = scroll
            .scroll(ScrollDelta::Lines(0.0, -1.0), (400.0, 240.0), SURFACE, PICTURE, now)
            .into_iter()
            .map(|contact| (now, contact))
            .collect();
        played.extend(play(&mut scroll, now + Duration::from_secs(1)));
        assert_eq!(played.first().unwrap().1.phase, PointerPhase::Down);
        assert_eq!(played.last().unwrap().1.phase, PointerPhase::Up);
        assert!(played.len() > 4);
        for pair in played.windows(2) {
            let ((was, before), (when, after)) = (pair[0], pair[1]);
            assert!(
                when >= was + SCROLL_FRAME,
                "{after:?} came {:?} after {before:?}",
                when - was
            );
            assert!((after.y - before.y).abs() < SCROLL_LINE_SHARE / 3.0);
        }
        let moves: Vec<_> = played
            .iter()
            .filter(|(_, contact)| contact.phase == PointerPhase::Move)
            .collect();
        let [.., (was, before), (when, after)] = moves[..] else {
            panic!("the notch glided in fewer than two moves");
        };
        let speed = (after.y - before.y).abs() / (*when - *was).as_secs_f64();
        assert!(
            speed < 0.01,
            "the drag still moved {speed} pictures a second as it ended"
        );
    }

    #[test]
    fn notches_in_quick_succession_add_a_row_each_and_glide_on_without_a_jump() {
        let mut scroll = ScrollDrag::default();
        let now = Instant::now();
        scroll.scroll(ScrollDelta::Lines(0.0, -1.0), (400.0, 240.0), SURFACE, PICTURE, now);
        let second = now + Duration::from_millis(40);
        let mut played = play(&mut scroll, second);
        played.extend(
            scroll
                .scroll(ScrollDelta::Lines(0.0, -1.0), (400.0, 240.0), SURFACE, PICTURE, second)
                .into_iter()
                .map(|contact| (second, contact)),
        );
        played.extend(play(&mut scroll, second + SCROLL_GLIDE + SCROLL_FRAME));
        assert!(played.iter().all(|(_, contact)| contact.phase == PointerPhase::Move));
        assert_eq!(round(played.last().unwrap().1.y), 0.3);
        let mut y = 0.5;
        for (_, contact) in &played {
            assert!(y - contact.y < SCROLL_LINE_SHARE / 2.0);
            y = contact.y;
        }
    }

    #[test]
    fn a_trackpad_scroll_presses_only_past_a_taps_reach_so_it_never_taps() {
        let mut scroll = ScrollDrag::default();
        let now = Instant::now();
        let cursor = (200.0, 240.0);
        assert!(
            scroll
                .scroll(ScrollDelta::Pixels(0.0, -8.0), cursor, SURFACE, PICTURE, now)
                .is_empty()
        );
        assert!(
            scroll
                .scroll(ScrollDelta::Pixels(0.0, -8.0), cursor, SURFACE, PICTURE, now)
                .is_empty()
        );
        let pressed = scroll.scroll(ScrollDelta::Pixels(0.0, -8.0), cursor, SURFACE, PICTURE, now);
        assert_eq!(
            phases(&pressed),
            [(PointerPhase::Down, 0.25, 0.5), (PointerPhase::Move, 0.25, 0.45)]
        );
        let sideways = scroll.scroll(ScrollDelta::Pixels(80.0, 0.0), cursor, SURFACE, PICTURE, now);
        assert_eq!(phases(&sideways), [(PointerPhase::Move, 0.35, 0.45)]);

        let mut short = ScrollDrag::default();
        assert!(
            short
                .scroll(ScrollDelta::Pixels(0.0, 5.0), cursor, SURFACE, PICTURE, now)
                .is_empty()
        );
        assert!(short.tick(now + SCROLL_IDLE).is_empty());
        assert_eq!(short.deadline(), None);
    }

    #[test]
    fn the_drag_lifts_at_the_pictures_edge_and_the_next_scroll_starts_over_at_the_pointer() {
        let mut scroll = ScrollDrag::default();
        let now = Instant::now();
        let cursor = (400.0, 72.0);
        let edge = scroll.scroll(ScrollDelta::Lines(0.0, -3.0), cursor, SURFACE, PICTURE, now);
        assert_eq!(phases(&edge), [(PointerPhase::Down, 0.5, 0.15)]);
        let glided = phases(&contacts(&play(&mut scroll, now + Duration::from_secs(1))));
        assert_eq!(
            glided[glided.len() - 2..],
            [(PointerPhase::Move, 0.5, 0.0), (PointerPhase::Up, 0.5, 0.0)]
        );
        assert_eq!(scroll.deadline(), None);
        let flick = scroll.scroll(ScrollDelta::Pixels(0.0, -200.0), cursor, SURFACE, PICTURE, now);
        assert_eq!(
            phases(&flick),
            [
                (PointerPhase::Down, 0.5, 0.15),
                (PointerPhase::Move, 0.5, 0.0),
                (PointerPhase::Up, 0.5, 0.0)
            ]
        );
        let again = scroll.scroll(ScrollDelta::Lines(0.0, -1.0), cursor, SURFACE, PICTURE, now);
        assert_eq!(phases(&again)[0], (PointerPhase::Down, 0.5, 0.15));
    }

    #[test]
    fn scrolling_follows_the_letterbox_and_ignores_the_bars() {
        let mut scroll = ScrollDrag::default();
        let now = Instant::now();
        let wide = (1600, 480);
        assert!(
            scroll
                .scroll(ScrollDelta::Lines(0.0, -1.0), (100.0, 240.0), wide, PICTURE, now)
                .is_empty()
        );
        assert_eq!(scroll.deadline(), None);
        let moved = scroll.scroll(ScrollDelta::Pixels(0.0, 48.0), (800.0, 240.0), wide, PICTURE, now);
        assert_eq!(
            phases(&moved),
            [(PointerPhase::Down, 0.5, 0.5), (PointerPhase::Move, 0.5, 0.6)]
        );
    }

    #[test]
    fn an_inverted_scroll_drags_the_other_way_and_cancel_lifts_a_pressed_drag() {
        let mut scroll = ScrollDrag::new(true);
        let now = Instant::now();
        scroll.scroll(ScrollDelta::Lines(0.0, -1.0), (400.0, 240.0), SURFACE, PICTURE, now);
        let glided = play(&mut scroll, now + SCROLL_GLIDE + SCROLL_FRAME);
        assert_eq!(phases(&contacts(&glided)).last(), Some(&(PointerPhase::Move, 0.5, 0.6)));
        assert_eq!(phases(&[scroll.cancel().unwrap()]), [(PointerPhase::Up, 0.5, 0.6)]);
        assert_eq!(scroll.cancel(), None);
        assert!(
            scroll
                .scroll(
                    ScrollDelta::Pixels(f64::NAN, 0.0),
                    (400.0, 240.0),
                    SURFACE,
                    PICTURE,
                    now
                )
                .is_empty()
        );
    }
}
