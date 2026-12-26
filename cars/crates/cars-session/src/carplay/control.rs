// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayControl.kt, io/github/numberonebot/chairplay/carplay/CarBack.kt).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cars_airplay::{AirPlayContact, AirPlayKnobState, AirPlaySession};
use cars_core::time::nano_time;

use crate::phone::{CallKey, KnobInput, MediaKey, PhoneControl, TouchPoint};

/// The media button indexes upstream defines (CarPlayMediaButton).
pub struct CarPlayMediaButton;

impl CarPlayMediaButton {
    pub const PLAY_PAUSE: u8 = 3;
    pub const NEXT: u8 = 4;
    pub const PREVIOUS: u8 = 5;
}

/// Upstream CarPlayController's TELEPHONY_HOOK_SWITCH and TELEPHONY_DROP.
const TELEPHONY_HOOK_SWITCH: u8 = 1;
const TELEPHONY_DROP: u8 = 3;

/// The calls of [AirPlaySession] that [CarPlayControl] makes, so a test can record them.
pub trait CarPlayWire: Send + Sync {
    fn send_knob(&self, state: &AirPlayKnobState, momentary: bool);
    fn send_media(&self, index: u8);
    fn send_telephony(&self, index: u8);
    fn invoke_siri(&self);
    fn send_touch(&self, contacts: &[AirPlayContact]);
}

struct SessionWire(Arc<AirPlaySession>);

impl CarPlayWire for SessionWire {
    fn send_knob(&self, state: &AirPlayKnobState, momentary: bool) {
        self.0.send_knob(state, momentary);
    }

    fn send_media(&self, index: u8) {
        self.0.send_media(index);
    }

    fn send_telephony(&self, index: u8) {
        self.0.send_telephony(index);
    }

    fn invoke_siri(&self) {
        self.0.invoke_siri();
    }

    fn send_touch(&self, contacts: &[AirPlayContact]) {
        self.0.send_touch(contacts);
    }
}

/// The keys, the knob and the touches of a CarPlay session: AirPlaySession's HID and command calls.
pub struct CarPlayControl {
    wire: Arc<dyn CarPlayWire>,
}

impl CarPlayControl {
    pub fn new(session: Arc<AirPlaySession>) -> Self {
        Self::from_wire(Arc::new(SessionWire(session)))
    }

    pub fn from_wire(wire: Arc<dyn CarPlayWire>) -> Self {
        Self { wire }
    }
}

impl PhoneControl for CarPlayControl {
    fn knob(&self, input: KnobInput, momentary: bool) {
        if input.back {
            CarBack::pressed();
        }
        self.wire.send_knob(
            &AirPlayKnobState {
                select: input.select,
                home: input.home,
                back: input.back,
                x: i32::from(input.x),
                y: i32::from(input.y),
                wheel: i32::from(input.wheel),
            },
            momentary,
        );
    }

    fn media(&self, key: MediaKey) {
        self.wire.send_media(match key {
            MediaKey::Previous => CarPlayMediaButton::PREVIOUS,
            MediaKey::PlayPause => CarPlayMediaButton::PLAY_PAUSE,
            MediaKey::Next => CarPlayMediaButton::NEXT,
        });
    }

    fn call(&self, key: CallKey) {
        self.wire.send_telephony(match key {
            CallKey::Answer => TELEPHONY_HOOK_SWITCH,
            CallKey::HangUp => TELEPHONY_DROP,
        });
    }

    fn voice_assistant(&self) {
        self.wire.invoke_siri();
    }

    fn touch(&self, points: &[TouchPoint]) {
        let contacts: Vec<AirPlayContact> = points
            .iter()
            .map(|point| AirPlayContact {
                id: point.id,
                x: point.x,
                y: point.y,
                down: point.down,
            })
            .collect();
        self.wire.send_touch(&contacts);
    }
}

/// Back's last press sent to the iPhone (CarPlayControl, whatever sent it), for the request for the car's screen it
/// brings on CarPlay's home screen: one within 300 ms of a Back is Back's, not the car button's.
pub struct CarBack;

static PRESSED_AT: AtomicU64 = AtomicU64::new(0);

impl CarBack {
    /// The iPhone asked 70 to 146 ms after a Back in 15 presses; 300 ms by the owner's word.
    const WINDOW_NANOS: u64 = 300_000_000;

    pub fn pressed() {
        Self::pressed_at(nano_time());
    }

    /// `nano_time` is never 0, so 0 stands for no Back yet.
    pub fn pressed_at(now: u64) {
        PRESSED_AT.store(now, Ordering::Release);
    }

    /// Whether a Back went to the iPhone within the window.
    pub fn just_pressed() -> bool {
        Self::just_pressed_at(nano_time())
    }

    pub fn just_pressed_at(now: u64) -> bool {
        match PRESSED_AT.load(Ordering::Acquire) {
            0 => false,
            pressed_at => now.saturating_sub(pressed_at) < Self::WINDOW_NANOS,
        }
    }

    /// For the log: milliseconds since the last Back, None with none yet.
    pub fn since_millis() -> Option<u64> {
        Self::since_millis_at(nano_time())
    }

    pub fn since_millis_at(now: u64) -> Option<u64> {
        match PRESSED_AT.load(Ordering::Acquire) {
            0 => None,
            pressed_at => Some(now.saturating_sub(pressed_at) / 1_000_000),
        }
    }
}

#[cfg(test)]
pub(crate) static BACK_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Sent {
        Knob(AirPlayKnobState, bool),
        Media(u8),
        Telephony(u8),
        Siri,
        Touch(Vec<AirPlayContact>),
    }

    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<Sent>>,
    }

    impl CarPlayWire for Recorder {
        fn send_knob(&self, state: &AirPlayKnobState, momentary: bool) {
            self.sent.lock().push(Sent::Knob(*state, momentary));
        }

        fn send_media(&self, index: u8) {
            self.sent.lock().push(Sent::Media(index));
        }

        fn send_telephony(&self, index: u8) {
            self.sent.lock().push(Sent::Telephony(index));
        }

        fn invoke_siri(&self) {
            self.sent.lock().push(Sent::Siri);
        }

        fn send_touch(&self, contacts: &[AirPlayContact]) {
            self.sent.lock().push(Sent::Touch(contacts.to_vec()));
        }
    }

    fn rig() -> (Arc<Recorder>, CarPlayControl) {
        let wire = Arc::new(Recorder::default());
        (wire.clone(), CarPlayControl::from_wire(wire))
    }

    #[test]
    fn every_knob_field_reaches_the_same_field_of_the_knob_state() {
        let _serial = BACK_TEST_LOCK.lock();
        let (wire, control) = rig();

        control.knob(
            KnobInput {
                select: true,
                home: true,
                back: true,
                x: -127,
                y: 127,
                wheel: 3,
            },
            false,
        );

        assert_eq!(
            *wire.sent.lock(),
            vec![Sent::Knob(
                AirPlayKnobState {
                    select: true,
                    home: true,
                    back: true,
                    x: -127,
                    y: 127,
                    wheel: 3
                },
                false
            )]
        );
    }

    #[test]
    fn back_sent_to_the_iphone_is_marked_other_knob_inputs_are_not() {
        let _serial = BACK_TEST_LOCK.lock();
        let (_wire, control) = rig();

        CarBack::pressed_at(nano_time().saturating_sub(2_000_000_000));
        control.knob(
            KnobInput {
                select: true,
                ..KnobInput::default()
            },
            false,
        );
        assert!(!CarBack::just_pressed());
        control.knob(
            KnobInput {
                back: true,
                ..KnobInput::default()
            },
            false,
        );
        assert!(CarBack::just_pressed());
    }

    #[test]
    fn a_wheel_step_stays_momentary_and_a_hold_does_not() {
        let (wire, control) = rig();

        control.knob(
            KnobInput {
                wheel: 1,
                ..KnobInput::default()
            },
            true,
        );
        control.knob(KnobInput::default(), false);

        assert_eq!(
            *wire.sent.lock(),
            vec![
                Sent::Knob(
                    AirPlayKnobState {
                        wheel: 1,
                        ..AirPlayKnobState::default()
                    },
                    true
                ),
                Sent::Knob(AirPlayKnobState::default(), false),
            ]
        );
    }

    #[test]
    fn each_media_key_sends_the_button_index_upstream_defines() {
        let (wire, control) = rig();

        for key in [MediaKey::Previous, MediaKey::PlayPause, MediaKey::Next] {
            control.media(key);
        }

        assert_eq!(
            *wire.sent.lock(),
            vec![
                Sent::Media(CarPlayMediaButton::PREVIOUS),
                Sent::Media(CarPlayMediaButton::PLAY_PAUSE),
                Sent::Media(CarPlayMediaButton::NEXT),
            ]
        );
        assert_eq!(
            (
                CarPlayMediaButton::PREVIOUS,
                CarPlayMediaButton::PLAY_PAUSE,
                CarPlayMediaButton::NEXT
            ),
            (5, 3, 4)
        );
    }

    #[test]
    fn answer_is_telephony_1_and_hang_up_3() {
        let (wire, control) = rig();

        control.call(CallKey::Answer);
        control.call(CallKey::HangUp);

        assert_eq!(*wire.sent.lock(), vec![Sent::Telephony(1), Sent::Telephony(3)]);
    }

    #[test]
    fn the_voice_assistant_invokes_siri() {
        let (wire, control) = rig();

        control.voice_assistant();

        assert_eq!(*wire.sent.lock(), vec![Sent::Siri]);
    }

    // Not ported: "map zoom calls the session once per step in the direction of the sign" and "map zoom reports a
    // phone that has no map" (map zoom is left out of this port).
    #[test]
    fn a_touch_point_keeps_its_id_position_and_state() {
        let (wire, control) = rig();

        control.touch(&[
            TouchPoint {
                id: 2,
                x: 0.25,
                y: 0.75,
                down: true,
            },
            TouchPoint {
                id: 0,
                x: 1.0,
                y: 0.0,
                down: false,
            },
        ]);

        assert_eq!(
            *wire.sent.lock(),
            vec![Sent::Touch(vec![
                AirPlayContact {
                    id: 2,
                    x: 0.25,
                    y: 0.75,
                    down: true
                },
                AirPlayContact {
                    id: 0,
                    x: 1.0,
                    y: 0.0,
                    down: false
                },
            ])]
        );
    }
}
