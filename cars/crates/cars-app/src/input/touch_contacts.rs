// SPDX-License-Identifier: GPL-3.0-only

use cars_session::{TOUCH_CONTACTS, TouchPoint};

use crate::window::input::{PointerContact, PointerPhase, PointerSource};

/// Every finger on the picture after one change, each in its slot; a lifted finger is in it once with `down`
/// false. `moved` is true when the change only moved fingers already down, so a later move may replace it.
#[derive(Clone, Debug, PartialEq)]
pub struct TouchFrame {
    pub points: Vec<TouchPoint>,
    pub moved: bool,
}

/// Gives each pointer a contact slot below the phone's contact count, lowest free first, and turns each of its
/// presses, moves and releases into a [`TouchFrame`]. The mouse and the wheel's drag only ever take slot 0; with
/// it held by a finger their press is ignored. A pointer pressed with every slot taken is ignored until it lifts.
#[derive(Debug)]
pub struct TouchContacts {
    slots: Vec<Option<Held>>,
}

#[derive(Clone, Copy, Debug)]
struct Held {
    source: PointerSource,
    x: f64,
    y: f64,
}

impl Default for TouchContacts {
    fn default() -> Self {
        Self::with_slots(TOUCH_CONTACTS)
    }
}

impl TouchContacts {
    pub fn with_slots(slots: usize) -> Self {
        Self {
            slots: vec![None; slots],
        }
    }

    pub fn apply(&mut self, contact: PointerContact) -> Option<TouchFrame> {
        let PointerContact { source, phase, x, y } = contact;
        let held = self.slot_of(source);
        match phase {
            PointerPhase::Down => {
                let slot = held.or_else(|| self.free_slot(source))?;
                self.slots[slot] = Some(Held { source, x, y });
                Some(self.frame(None, false))
            }
            PointerPhase::Move => {
                let slot = held?;
                self.slots[slot] = Some(Held { source, x, y });
                Some(self.frame(None, true))
            }
            PointerPhase::Up => {
                let slot = held?;
                self.slots[slot] = None;
                Some(self.frame(Some((slot, x, y)), false))
            }
        }
    }

    pub fn clear(&mut self) {
        self.slots.fill(None);
    }

    fn slot_of(&self, source: PointerSource) -> Option<usize> {
        self.slots
            .iter()
            .position(|held| held.is_some_and(|held| held.source == source))
    }

    fn free_slot(&self, source: PointerSource) -> Option<usize> {
        match source {
            PointerSource::Mouse | PointerSource::Scroll => self.slots.first()?.is_none().then_some(0),
            PointerSource::Touch(_) => self.slots.iter().position(Option::is_none),
        }
    }

    fn frame(&self, lifted: Option<(usize, f64, f64)>, moved: bool) -> TouchFrame {
        let points = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(slot, held)| match (held, lifted) {
                (Some(held), _) => Some(point(slot, held.x, held.y, true)),
                (None, Some((lifted, x, y))) if lifted == slot => Some(point(slot, x, y, false)),
                (None, _) => None,
            })
            .collect();
        TouchFrame { points, moved }
    }
}

fn point(slot: usize, x: f64, y: f64, down: bool) -> TouchPoint {
    TouchPoint {
        id: slot as i32,
        x,
        y,
        down,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(source: PointerSource, phase: PointerPhase, x: f64, y: f64) -> PointerContact {
        PointerContact { source, phase, x, y }
    }

    fn p(id: i32, x: f64, y: f64, down: bool) -> TouchPoint {
        TouchPoint { id, x, y, down }
    }

    fn points(frame: Option<TouchFrame>) -> Vec<TouchPoint> {
        frame.expect("a frame").points
    }

    const A: PointerSource = PointerSource::Touch(71);
    const B: PointerSource = PointerSource::Touch(9);
    const C: PointerSource = PointerSource::Touch(400);

    #[test]
    fn two_fingers_move_together_and_one_goes_on_after_the_other_lifts() {
        let mut contacts = TouchContacts::with_slots(2);
        assert_eq!(
            contacts.apply(at(A, PointerPhase::Down, 0.1, 0.2)),
            Some(TouchFrame {
                points: vec![p(0, 0.1, 0.2, true)],
                moved: false,
            })
        );
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Down, 0.8, 0.7))),
            vec![p(0, 0.1, 0.2, true), p(1, 0.8, 0.7, true)]
        );
        assert_eq!(
            contacts.apply(at(A, PointerPhase::Move, 0.2, 0.3)),
            Some(TouchFrame {
                points: vec![p(0, 0.2, 0.3, true), p(1, 0.8, 0.7, true)],
                moved: true,
            })
        );
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Move, 0.7, 0.6))),
            vec![p(0, 0.2, 0.3, true), p(1, 0.7, 0.6, true)]
        );
        assert_eq!(
            contacts.apply(at(A, PointerPhase::Up, 0.2, 0.3)),
            Some(TouchFrame {
                points: vec![p(0, 0.2, 0.3, false), p(1, 0.7, 0.6, true)],
                moved: false,
            })
        );
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Move, 0.5, 0.5))),
            vec![p(1, 0.5, 0.5, true)]
        );
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Up, 0.5, 0.5))),
            vec![p(1, 0.5, 0.5, false)]
        );
        assert_eq!(contacts.apply(at(B, PointerPhase::Move, 0.4, 0.4)), None);
    }

    #[test]
    fn a_freed_slot_goes_to_the_next_finger() {
        let mut contacts = TouchContacts::with_slots(2);
        contacts.apply(at(A, PointerPhase::Down, 0.1, 0.1));
        contacts.apply(at(B, PointerPhase::Down, 0.9, 0.9));
        contacts.apply(at(A, PointerPhase::Up, 0.1, 0.1));
        assert_eq!(
            points(contacts.apply(at(C, PointerPhase::Down, 0.3, 0.4))),
            vec![p(0, 0.3, 0.4, true), p(1, 0.9, 0.9, true)]
        );
    }

    #[test]
    fn a_finger_past_the_last_slot_is_ignored_until_it_lifts() {
        let mut contacts = TouchContacts::with_slots(2);
        contacts.apply(at(A, PointerPhase::Down, 0.1, 0.1));
        contacts.apply(at(B, PointerPhase::Down, 0.9, 0.9));
        assert_eq!(contacts.apply(at(C, PointerPhase::Down, 0.5, 0.5)), None);
        contacts.apply(at(A, PointerPhase::Up, 0.1, 0.1));
        assert_eq!(contacts.apply(at(C, PointerPhase::Move, 0.6, 0.6)), None);
        assert_eq!(contacts.apply(at(C, PointerPhase::Up, 0.6, 0.6)), None);
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Move, 0.8, 0.8))),
            vec![p(1, 0.8, 0.8, true)]
        );
    }

    #[test]
    fn the_mouse_takes_only_slot_zero_and_never_a_fingers_slot() {
        let mut contacts = TouchContacts::with_slots(2);
        contacts.apply(at(A, PointerPhase::Down, 0.1, 0.1));
        assert_eq!(
            contacts.apply(at(PointerSource::Mouse, PointerPhase::Down, 0.5, 0.5)),
            None
        );
        assert_eq!(
            contacts.apply(at(PointerSource::Mouse, PointerPhase::Up, 0.5, 0.5)),
            None
        );
        assert_eq!(
            points(contacts.apply(at(A, PointerPhase::Up, 0.1, 0.1))),
            vec![p(0, 0.1, 0.1, false)]
        );
        assert_eq!(
            points(contacts.apply(at(PointerSource::Scroll, PointerPhase::Down, 0.5, 0.5))),
            vec![p(0, 0.5, 0.5, true)]
        );
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Down, 0.2, 0.2))),
            vec![p(0, 0.5, 0.5, true), p(1, 0.2, 0.2, true)]
        );
        assert_eq!(
            contacts.apply(at(PointerSource::Mouse, PointerPhase::Down, 0.3, 0.3)),
            None
        );
        assert_eq!(
            points(contacts.apply(at(PointerSource::Scroll, PointerPhase::Up, 0.5, 0.5))),
            vec![p(0, 0.5, 0.5, false), p(1, 0.2, 0.2, true)]
        );
    }

    #[test]
    fn a_press_of_a_held_pointer_keeps_its_slot() {
        let mut contacts = TouchContacts::with_slots(2);
        contacts.apply(at(A, PointerPhase::Down, 0.1, 0.1));
        assert_eq!(
            contacts.apply(at(A, PointerPhase::Down, 0.3, 0.3)),
            Some(TouchFrame {
                points: vec![p(0, 0.3, 0.3, true)],
                moved: false,
            })
        );
    }

    #[test]
    fn a_cancelled_touch_frees_its_slot() {
        use winit::event::TouchPhase;

        use crate::window::input::PointerTracker;

        let mut tracker = PointerTracker::default();
        let mut contacts = TouchContacts::with_slots(2);
        let mut feed = |source, phase, position: (f64, f64)| {
            let contact = tracker.touch(source, phase, position, (100, 100), (100, 100))?;
            contacts.apply(contact)
        };
        feed(A, TouchPhase::Started, (10.0, 10.0));
        feed(B, TouchPhase::Started, (90.0, 90.0));
        assert_eq!(
            points(feed(A, TouchPhase::Cancelled, (0.0, 0.0))),
            vec![p(0, 0.1, 0.1, false), p(1, 0.9, 0.9, true)]
        );
        assert_eq!(
            points(feed(C, TouchPhase::Started, (50.0, 50.0))),
            vec![p(0, 0.5, 0.5, true), p(1, 0.9, 0.9, true)]
        );
    }

    #[test]
    fn clear_forgets_every_finger() {
        let mut contacts = TouchContacts::with_slots(2);
        contacts.apply(at(A, PointerPhase::Down, 0.1, 0.1));
        contacts.clear();
        assert_eq!(contacts.apply(at(A, PointerPhase::Up, 0.1, 0.1)), None);
        assert_eq!(
            points(contacts.apply(at(B, PointerPhase::Down, 0.2, 0.2))),
            vec![p(0, 0.2, 0.2, true)]
        );
    }
}
