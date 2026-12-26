// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayTouchSlots.kt).

use crate::hid::AirPlayContact;

pub struct AirPlayTouchSlots {
    pointers: Vec<Option<i32>>,
    held: Vec<Option<AirPlayContact>>,
}

impl AirPlayTouchSlots {
    pub fn new(slots: usize) -> Self {
        Self {
            pointers: vec![None; slots],
            held: vec![None; slots],
        }
    }

    pub fn assign(&mut self, contacts: &[AirPlayContact]) -> Vec<AirPlayContact> {
        let mut report = vec![None; self.pointers.len()];
        for contact in contacts {
            let slot = self
                .pointers
                .iter()
                .position(|pointer| *pointer == Some(contact.id))
                .or_else(|| self.pointers.iter().position(Option::is_none).filter(|_| contact.down));
            let Some(slot) = slot else {
                continue;
            };
            self.pointers[slot] = Some(contact.id);
            report[slot] = Some(AirPlayContact {
                id: slot as i32,
                ..*contact
            });
        }
        for slot in 0..self.pointers.len() {
            if report[slot].is_none() {
                report[slot] = self.held[slot].map(|contact| AirPlayContact { down: false, ..contact });
            }
            if let Some(sent) = report[slot] {
                if sent.down {
                    self.held[slot] = Some(sent);
                } else {
                    self.held[slot] = None;
                    self.pointers[slot] = None;
                }
            }
        }
        report.into_iter().flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::AirPlayHid;

    #[test]
    fn the_finger_that_stays_keeps_its_slot_and_the_other_is_released_where_it_was() {
        let mut slots = AirPlayTouchSlots::new(2);
        assert_eq!(slots.assign(&[c(0, 0.6, 0.5, true)]), vec![c(0, 0.6, 0.5, true)]);
        assert_eq!(
            slots.assign(&[c(0, 0.6, 0.5, true), c(1, 0.4, 0.3, true)]),
            vec![c(0, 0.6, 0.5, true), c(1, 0.4, 0.3, true)]
        );
        assert_eq!(
            slots.assign(&[c(0, 0.55, 0.45, false), c(1, 0.42, 0.35, true)]),
            vec![c(0, 0.55, 0.45, false), c(1, 0.42, 0.35, true)]
        );
        assert_eq!(slots.assign(&[c(1, 0.43, 0.36, true)]), vec![c(1, 0.43, 0.36, true)]);
        assert_eq!(slots.assign(&[c(1, 0.43, 0.36, false)]), vec![c(1, 0.43, 0.36, false)]);
        assert!(slots.assign(&[]).is_empty());
    }

    #[test]
    fn an_empty_list_releases_every_finger_where_it_was() {
        let mut slots = AirPlayTouchSlots::new(2);
        slots.assign(&[c(3, 0.1, 0.2, true), c(5, 0.7, 0.8, true)]);
        assert_eq!(slots.assign(&[]), vec![c(0, 0.1, 0.2, false), c(1, 0.7, 0.8, false)]);
        assert!(slots.assign(&[]).is_empty());
    }

    #[test]
    fn a_finger_missing_from_the_next_event_is_released_where_it_was() {
        let mut slots = AirPlayTouchSlots::new(2);
        slots.assign(&[c(0, 0.1, 0.2, true), c(1, 0.7, 0.8, true)]);
        assert_eq!(
            slots.assign(&[c(0, 0.15, 0.25, true)]),
            vec![c(0, 0.15, 0.25, true), c(1, 0.7, 0.8, false)]
        );
    }

    #[test]
    fn a_third_finger_waits_for_a_free_slot() {
        let mut slots = AirPlayTouchSlots::new(2);
        slots.assign(&[c(0, 0.1, 0.1, true), c(1, 0.2, 0.2, true)]);
        assert_eq!(
            slots.assign(&[c(0, 0.1, 0.1, true), c(1, 0.2, 0.2, true), c(2, 0.3, 0.3, true)]),
            vec![c(0, 0.1, 0.1, true), c(1, 0.2, 0.2, true)]
        );
        assert_eq!(
            slots.assign(&[c(0, 0.1, 0.1, false), c(1, 0.2, 0.2, true), c(2, 0.3, 0.3, true)]),
            vec![c(0, 0.1, 0.1, false), c(1, 0.2, 0.2, true)]
        );
        assert_eq!(
            slots.assign(&[c(1, 0.2, 0.2, true), c(2, 0.3, 0.3, true)]),
            vec![c(0, 0.3, 0.3, true), c(1, 0.2, 0.2, true)]
        );
    }

    #[test]
    fn a_release_of_a_finger_that_was_never_reported_is_left_out() {
        assert!(AirPlayTouchSlots::new(2).assign(&[c(4, 0.5, 0.5, false)]).is_empty());
    }

    #[test]
    fn each_contact_goes_in_the_slot_its_id_names() {
        assert_eq!(
            AirPlayHid::touch_report(&[AirPlayContact {
                id: 1,
                x: 300.0,
                y: 400.0,
                down: true,
            }]),
            vec![0, 0, 0, 0, 0, 0, 1, 1, 0x2c, 0x01, 0x90, 0x01]
        );
    }

    fn c(id: i32, x: f64, y: f64, down: bool) -> AirPlayContact {
        AirPlayContact { id, x, y, down }
    }
}
