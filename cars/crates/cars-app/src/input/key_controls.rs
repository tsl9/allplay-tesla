// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/input/KeyControls.kt, io/github/numberonebot/chairplay/input/ControlAction.kt, io/github/numberonebot/chairplay/input/KeyboardKeys.kt, io/github/numberonebot/chairplay/input/MediaKeys.kt, io/github/numberonebot/chairplay/input/KnobOwners.kt).

use std::collections::HashMap;

use cars_session::{CallKey, KnobInput, MediaKey};

pub use super::keys::{Key, KeyAction, KeyBinding, Modifiers};

/// Full deflection of the knob descriptor's X/Y axes (logical -127..127).
const KNOB_NUDGE: i8 = 127;

/// Everything a key can be bound to, with the setting that names its keys and the ones it has by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlAction {
    KnobLeft,
    KnobRight,
    KnobUp,
    KnobDown,
    KnobNext,
    KnobPrevious,
    Select,
    Back,
    Home,
    MediaPrevious,
    MediaPlayPause,
    MediaNext,
    CallAnswer,
    CallEnd,
    Siri,
    Settings,
    Reconnect,
    Screenshot,
    Fullscreen,
    VolumeUp,
    VolumeDown,
    VolumeMute,
}

impl ControlAction {
    pub const ALL: [ControlAction; 22] = [
        ControlAction::KnobLeft,
        ControlAction::KnobRight,
        ControlAction::KnobUp,
        ControlAction::KnobDown,
        ControlAction::KnobNext,
        ControlAction::KnobPrevious,
        ControlAction::Select,
        ControlAction::Back,
        ControlAction::Home,
        ControlAction::MediaPrevious,
        ControlAction::MediaPlayPause,
        ControlAction::MediaNext,
        ControlAction::CallAnswer,
        ControlAction::CallEnd,
        ControlAction::Siri,
        ControlAction::Settings,
        ControlAction::Reconnect,
        ControlAction::Screenshot,
        ControlAction::Fullscreen,
        ControlAction::VolumeUp,
        ControlAction::VolumeDown,
        ControlAction::VolumeMute,
    ];

    pub fn key(self) -> &'static str {
        match self {
            ControlAction::KnobLeft => "key.knob.left",
            ControlAction::KnobRight => "key.knob.right",
            ControlAction::KnobUp => "key.knob.up",
            ControlAction::KnobDown => "key.knob.down",
            ControlAction::KnobNext => "key.knob.next",
            ControlAction::KnobPrevious => "key.knob.previous",
            ControlAction::Select => "key.select",
            ControlAction::Back => "key.back",
            ControlAction::Home => "key.home",
            ControlAction::MediaPrevious => "key.media.previous",
            ControlAction::MediaPlayPause => "key.media.playpause",
            ControlAction::MediaNext => "key.media.next",
            ControlAction::CallAnswer => "key.call.answer",
            ControlAction::CallEnd => "key.call.end",
            ControlAction::Siri => "key.siri",
            ControlAction::Settings => "key.settings",
            ControlAction::Reconnect => "key.reconnect",
            ControlAction::Screenshot => "key.screenshot",
            ControlAction::Fullscreen => "key.fullscreen",
            ControlAction::VolumeUp => "key.volume.up",
            ControlAction::VolumeDown => "key.volume.down",
            ControlAction::VolumeMute => "key.volume.mute",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            ControlAction::KnobLeft => "tilt the knob left: focus moves left",
            ControlAction::KnobRight => "tilt the knob right",
            ControlAction::KnobUp => "tilt the knob up",
            ControlAction::KnobDown => "tilt the knob down",
            ControlAction::KnobNext => "turn the knob one step forward",
            ControlAction::KnobPrevious => "turn the knob one step back",
            ControlAction::Select => "knob select",
            ControlAction::Back => "back",
            ControlAction::Home => "CarPlay home screen",
            ControlAction::MediaPrevious => "previous track",
            ControlAction::MediaPlayPause => "play or pause",
            ControlAction::MediaNext => "next track",
            ControlAction::CallAnswer => "answer a call",
            ControlAction::CallEnd => "end a call",
            ControlAction::Siri => "Siri",
            ControlAction::Settings => "open the config file in the text editor",
            ControlAction::Reconnect => "end the CarPlay session gracefully and connect again",
            ControlAction::Screenshot => "save the CarPlay screen as a PNG in the screenshots folder",
            ControlAction::Fullscreen => "toggle the CarPlay window's full screen mode",
            ControlAction::VolumeUp => "turn the app's own volume up",
            ControlAction::VolumeDown => "turn the app's own volume down",
            ControlAction::VolumeMute => "mute or unmute the app",
        }
    }

    pub fn defaults(self) -> Vec<KeyBinding> {
        let plain = KeyBinding::plain;
        let ctrl = |key| KeyBinding::new(key, Modifiers::CTRL);
        let letter = |c| plain(Key::Letter(c));
        let function = |n| plain(Key::Function(n));
        match self {
            ControlAction::KnobLeft => vec![plain(Key::Left)],
            ControlAction::KnobRight => vec![plain(Key::Right)],
            ControlAction::KnobUp => vec![plain(Key::Up)],
            ControlAction::KnobDown => vec![plain(Key::Down)],
            ControlAction::KnobNext => vec![plain(Key::Tab)],
            ControlAction::KnobPrevious => vec![KeyBinding::new(Key::Tab, Modifiers::SHIFT)],
            ControlAction::Select => vec![plain(Key::Space)],
            ControlAction::Back => vec![plain(Key::Backspace)],
            ControlAction::Home => vec![plain(Key::Home), letter('H')],
            ControlAction::MediaPrevious => vec![plain(Key::MediaPrevious), function(7)],
            ControlAction::MediaPlayPause => vec![plain(Key::MediaPlayPause), function(8)],
            ControlAction::MediaNext => vec![plain(Key::MediaNext), function(9)],
            ControlAction::CallAnswer => vec![function(3)],
            ControlAction::CallEnd => vec![function(4)],
            ControlAction::Siri => vec![letter('S')],
            ControlAction::Settings => vec![function(1)],
            ControlAction::Reconnect => vec![ctrl(Key::Letter('R'))],
            ControlAction::Screenshot => vec![function(12)],
            ControlAction::Fullscreen => vec![letter('F')],
            ControlAction::VolumeUp => vec![ctrl(Key::Up)],
            ControlAction::VolumeDown => vec![ctrl(Key::Down)],
            ControlAction::VolumeMute => vec![ctrl(Key::Letter('M'))],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelAction {
    Scroll,
    Knob,
    None,
}

/// Key bindings and mouse-wheel settings.
#[derive(Clone, Debug)]
pub struct ControlsConfig {
    pub bindings: HashMap<KeyBinding, ControlAction>,
    pub repeat_every: u32,
    pub wheel: WheelAction,
    pub wheel_invert: bool,
    pub notches_per_step: u32,
}

impl ControlsConfig {
    pub fn new(bindings: HashMap<KeyBinding, ControlAction>) -> Self {
        ControlsConfig {
            bindings,
            repeat_every: 3,
            wheel: WheelAction::Scroll,
            wheel_invert: false,
            notches_per_step: 1,
        }
    }
}

impl Default for ControlsConfig {
    fn default() -> Self {
        let mut bindings = HashMap::new();
        for action in ControlAction::ALL {
            for binding in action.defaults() {
                bindings.entry(binding).or_insert(action);
            }
        }
        ControlsConfig::new(bindings)
    }
}

/// In a window Enter selects and Esc goes back whatever the bindings say, so the way back is never lost.
fn window_key(binding: KeyBinding) -> Option<ControlAction> {
    if binding == KeyBinding::plain(Key::Enter) {
        Some(ControlAction::Select)
    } else if binding == KeyBinding::plain(Key::Escape) {
        Some(ControlAction::Back)
    } else {
        None
    }
}

/// `momentary` releases at once, as a wheel step does. `again` is a held tilt repeating: its own hold let go
/// and taken again so CarPlay sees a new press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Knob {
    pub input: KnobInput,
    pub momentary: bool,
    pub again: bool,
}

impl Knob {
    pub const fn new(input: KnobInput, momentary: bool) -> Self {
        Knob {
            input,
            momentary,
            again: false,
        }
    }
}

/// What a key or the mouse wheel asks of the iPhone, sent through PhoneControl, or of this PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Knob(Knob),
    Media(MediaKey),
    Telephony(CallKey),
    Siri,
    Screenshot,
    Fullscreen,
    Settings,
    Reconnect,
    VolumeStep(i32),
    MuteToggle,
}

/// The keyboard and mouse wheel as a car's knob, media keys and phone buttons, bound as the config says.
/// Knob tilts and the select, back and home buttons hold until the key is released, so CarPlay can tell a
/// long press; knob turns step at once, a held key stepping on every `repeat_every`-th repeat.
/// A key is released by its code alone, so letting go of a modifier first cannot leave a button held.
/// A window's keys have Enter and Esc select and go back before any binding.
pub struct KeyControls {
    window: bool,
    config: ControlsConfig,
    held: HashMap<Key, ControlAction>,
    repeats: HashMap<Key, u32>,
    scrolled: f64,
}

impl KeyControls {
    pub fn new(window: bool, config: ControlsConfig) -> Self {
        KeyControls {
            window,
            config,
            held: HashMap::new(),
            repeats: HashMap::new(),
            scrolled: 0.0,
        }
    }

    pub fn key(&mut self, key: Key, action: KeyAction, mods: Modifiers) -> Option<Control> {
        let found = if action == KeyAction::Press {
            let binding = KeyBinding::new(key, mods);
            self.window
                .then(|| window_key(binding))
                .flatten()
                .or_else(|| self.config.bindings.get(&binding).copied())
        } else {
            None
        };
        self.handle(key, action, found)
    }

    fn handle(&mut self, key: Key, action: KeyAction, found: Option<ControlAction>) -> Option<Control> {
        let bound = match action {
            KeyAction::Press => {
                if let Some(found) = found {
                    self.held.insert(key, found);
                    self.repeats.insert(key, 0);
                }
                found
            }
            _ => self.held.get(&key).copied(),
        }?;
        if action == KeyAction::Release {
            self.held.remove(&key);
        }
        match bound {
            ControlAction::KnobNext => self.turn(key, action, 1),
            ControlAction::KnobPrevious => self.turn(key, action, -1),
            ControlAction::VolumeUp => self
                .steps(key, action, self.config.repeat_every)
                .then_some(Control::VolumeStep(1)),
            ControlAction::VolumeDown => self
                .steps(key, action, self.config.repeat_every)
                .then_some(Control::VolumeStep(-1)),
            _ => match knob_hold(bound) {
                Some(state) => match action {
                    KeyAction::Press => Some(Control::Knob(Knob::new(state, false))),
                    KeyAction::Release => Some(Control::Knob(Knob::new(KnobInput::default(), false))),
                    KeyAction::Repeat => (PRESSED_AGAIN.contains(&bound)
                        && self.steps(key, action, self.config.repeat_every))
                    .then_some(Control::Knob(Knob {
                        input: state,
                        momentary: false,
                        again: true,
                    })),
                },
                None if action == KeyAction::Press => press_control(bound),
                None => None,
            },
        }
    }

    /// `dy` as the window reports it: 1.0 per mouse notch up, fractions from a touchpad. Down moves focus
    /// forward. Only while the wheel turns the knob: scrolling the picture is the window's drag.
    pub fn scroll(&mut self, dy: f64) -> Option<Control> {
        if self.config.wheel != WheelAction::Knob {
            return None;
        }
        self.scrolled += if self.config.wheel_invert { dy } else { -dy };
        let per_step = self.config.notches_per_step as f64;
        let steps = (self.scrolled / per_step) as i32;
        if steps == 0 {
            return None;
        }
        self.scrolled -= steps as f64 * per_step;
        let wheel = steps.clamp(i8::MIN as i32, i8::MAX as i32) as i8;
        Some(Control::Knob(Knob::new(
            KnobInput {
                wheel,
                ..KnobInput::default()
            },
            true,
        )))
    }

    fn turn(&mut self, key: Key, action: KeyAction, step: i8) -> Option<Control> {
        self.steps(key, action, self.config.repeat_every).then(|| {
            Control::Knob(Knob::new(
                KnobInput {
                    wheel: step,
                    ..KnobInput::default()
                },
                true,
            ))
        })
    }

    /// A step on the press and on every `every`-th repeat of a held key (none when 0); none on release.
    fn steps(&mut self, key: Key, action: KeyAction, every: u32) -> bool {
        match action {
            KeyAction::Press => true,
            KeyAction::Repeat => {
                let count = self.repeats.get(&key).copied().unwrap_or(0).saturating_add(1);
                self.repeats.insert(key, count);
                every > 0 && count % every == 0
            }
            KeyAction::Release => {
                self.repeats.remove(&key);
                false
            }
        }
    }
}

/// CarPlay moves the focus once a tilt: a held one presses again. Back acts once.
const PRESSED_AGAIN: [ControlAction; 4] = [
    ControlAction::KnobLeft,
    ControlAction::KnobRight,
    ControlAction::KnobUp,
    ControlAction::KnobDown,
];

/// The knob state `action` holds while its key is down; None for actions that are no knob hold.
pub(crate) fn knob_hold(action: ControlAction) -> Option<KnobInput> {
    let idle = KnobInput::default();
    match action {
        ControlAction::KnobLeft => Some(KnobInput { x: -KNOB_NUDGE, ..idle }),
        ControlAction::KnobRight => Some(KnobInput { x: KNOB_NUDGE, ..idle }),
        ControlAction::KnobUp => Some(KnobInput { y: -KNOB_NUDGE, ..idle }),
        ControlAction::KnobDown => Some(KnobInput { y: KNOB_NUDGE, ..idle }),
        ControlAction::Select => Some(KnobInput { select: true, ..idle }),
        ControlAction::Back => Some(KnobInput { back: true, ..idle }),
        ControlAction::Home => Some(KnobInput { home: true, ..idle }),
        _ => None,
    }
}

/// What `action` asks for at once, on its press alone; None for knob holds and turns.
pub(crate) fn press_control(action: ControlAction) -> Option<Control> {
    match action {
        ControlAction::Fullscreen => Some(Control::Fullscreen),
        ControlAction::MediaPrevious => Some(Control::Media(MediaKey::Previous)),
        ControlAction::MediaPlayPause => Some(Control::Media(MediaKey::PlayPause)),
        ControlAction::MediaNext => Some(Control::Media(MediaKey::Next)),
        ControlAction::CallAnswer => Some(Control::Telephony(CallKey::Answer)),
        ControlAction::CallEnd => Some(Control::Telephony(CallKey::HangUp)),
        ControlAction::Siri => Some(Control::Siri),
        ControlAction::Screenshot => Some(Control::Screenshot),
        ControlAction::Settings => Some(Control::Settings),
        ControlAction::Reconnect => Some(Control::Reconnect),
        ControlAction::VolumeMute => Some(Control::MuteToggle),
        _ => None,
    }
}

/// A global key's release must not release a button held by another input source. Used on the HID sender.
#[derive(Default)]
pub struct KnobOwners {
    held: HashMap<String, KnobInput>,
}

impl KnobOwners {
    pub fn new() -> Self {
        KnobOwners::default()
    }

    pub fn clear(&mut self) {
        self.held.clear();
    }

    pub fn apply(&mut self, owner: &str, control: Knob) -> Vec<Knob> {
        if control.again {
            let others = merge(
                self.held
                    .iter()
                    .filter(|(name, _)| name.as_str() != owner)
                    .map(|(_, input)| *input),
            );
            self.held.insert(owner.to_string(), control.input);
            return vec![
                Knob::new(others, false),
                Knob::new(merge(self.held.values().copied()), false),
            ];
        }
        if !control.momentary {
            if control.input == KnobInput::default() {
                self.held.remove(owner);
            } else {
                self.held.insert(owner.to_string(), control.input);
            }
            return vec![Knob::new(merge(self.held.values().copied()), false)];
        }
        let rest = merge(self.held.values().copied());
        let with_step = merge(self.held.values().copied().chain([control.input]));
        vec![Knob::new(with_step, false), Knob::new(rest, false)]
    }
}

fn merge(states: impl Iterator<Item = KnobInput>) -> KnobInput {
    let (mut select, mut home, mut back) = (false, false, false);
    let (mut x, mut y, mut wheel) = (0i32, 0i32, 0i32);
    for state in states {
        select |= state.select;
        home |= state.home;
        back |= state.back;
        x += state.x as i32;
        y += state.y as i32;
        wheel += state.wheel as i32;
    }
    KnobInput {
        select,
        home,
        back,
        x: x.clamp(-127, 127) as i8,
        y: y.clamp(-127, 127) as i8,
        wheel: wheel.clamp(i8::MIN as i32, i8::MAX as i32) as i8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(keys: &mut KeyControls, key: Key) -> Option<Control> {
        keys.key(key, KeyAction::Press, Modifiers::NONE)
    }

    fn release(keys: &mut KeyControls, key: Key) -> Option<Control> {
        keys.key(key, KeyAction::Release, Modifiers::NONE)
    }

    fn repeat(keys: &mut KeyControls, key: Key) -> Option<Control> {
        keys.key(key, KeyAction::Repeat, Modifiers::NONE)
    }

    fn knob(input: KnobInput) -> Option<Control> {
        Some(Control::Knob(Knob::new(input, false)))
    }

    fn step(wheel: i8) -> Option<Control> {
        Some(Control::Knob(Knob::new(
            KnobInput {
                wheel,
                ..KnobInput::default()
            },
            true,
        )))
    }

    fn defaults(window: bool) -> KeyControls {
        KeyControls::new(window, ControlsConfig::default())
    }

    #[test]
    fn global_release_preserves_a_local_hold_and_wheel_steps_restore_it() {
        let mut holds = KnobOwners::new();
        let local = Knob::new(
            KnobInput {
                select: true,
                ..KnobInput::default()
            },
            false,
        );
        holds.apply("local", local);
        holds.apply(
            "global",
            Knob::new(
                KnobInput {
                    back: true,
                    ..KnobInput::default()
                },
                false,
            ),
        );
        let released = holds.apply("global", Knob::new(KnobInput::default(), false));
        assert_eq!(1, released.len());
        let released = released[0];
        assert!(released.input.select);
        assert!(!released.input.back);
        let wheel = holds.apply(
            "global",
            Knob::new(
                KnobInput {
                    wheel: 1,
                    ..KnobInput::default()
                },
                true,
            ),
        );
        assert_eq!(1, wheel.first().unwrap().input.wheel);
        assert!(wheel.last().unwrap().input.select);
        assert_eq!(0, wheel.last().unwrap().input.wheel);
    }

    #[test]
    fn a_held_tilt_repeating_lets_go_of_its_own_hold_only() {
        let mut holds = KnobOwners::new();
        let select = KnobInput {
            select: true,
            ..KnobInput::default()
        };
        let left = KnobInput {
            x: -127,
            ..KnobInput::default()
        };
        holds.apply("local", Knob::new(select, false));
        holds.apply("global", Knob::new(left, false));
        let again = holds.apply(
            "global",
            Knob {
                input: left,
                momentary: false,
                again: true,
            },
        );
        assert_eq!(2, again.len());
        assert_eq!(select, again[0].input);
        assert_eq!(KnobInput { x: -127, ..select }, again[1].input);
    }

    #[test]
    fn arrows_hold_the_knob_tilt_until_released() {
        let mut keys = defaults(false);
        assert_eq!(
            knob(KnobInput {
                x: -127,
                ..KnobInput::default()
            }),
            press(&mut keys, Key::Left)
        );
        assert_eq!(knob(KnobInput::default()), release(&mut keys, Key::Left));
        assert_eq!(
            knob(KnobInput {
                y: -127,
                ..KnobInput::default()
            }),
            press(&mut keys, Key::Up)
        );
        assert_eq!(
            knob(KnobInput {
                y: 127,
                ..KnobInput::default()
            }),
            press(&mut keys, Key::Down)
        );
        assert_eq!(
            knob(KnobInput {
                x: 127,
                ..KnobInput::default()
            }),
            press(&mut keys, Key::Right)
        );
    }

    #[test]
    fn a_held_tilt_presses_again_on_every_third_repeat() {
        let mut keys = defaults(false);
        press(&mut keys, Key::Right);
        assert_eq!(None, repeat(&mut keys, Key::Right));
        assert_eq!(None, repeat(&mut keys, Key::Right));
        assert_eq!(
            Some(Control::Knob(Knob {
                input: KnobInput {
                    x: 127,
                    ..KnobInput::default()
                },
                momentary: false,
                again: true,
            })),
            repeat(&mut keys, Key::Right)
        );
    }

    #[test]
    fn select_back_and_home_hold_and_never_repeat() {
        let mut keys = defaults(false);
        let select = KnobInput {
            select: true,
            ..KnobInput::default()
        };
        assert_eq!(knob(select), press(&mut keys, Key::Space));
        for _ in 0..6 {
            assert_eq!(None, repeat(&mut keys, Key::Space));
        }
        assert_eq!(knob(KnobInput::default()), release(&mut keys, Key::Space));
        assert_eq!(
            knob(KnobInput {
                back: true,
                ..KnobInput::default()
            }),
            press(&mut keys, Key::Backspace)
        );
        let home = KnobInput {
            home: true,
            ..KnobInput::default()
        };
        assert_eq!(knob(home), press(&mut keys, Key::Home));
        assert_eq!(knob(home), press(&mut keys, Key::Letter('H')));
    }

    #[test]
    fn a_window_has_enter_select_and_escape_go_back() {
        let enter_back = KnobInput {
            back: true,
            ..KnobInput::default()
        };
        let mut window = defaults(true);
        assert_eq!(
            knob(KnobInput {
                select: true,
                ..KnobInput::default()
            }),
            press(&mut window, Key::Enter)
        );
        assert_eq!(knob(KnobInput::default()), release(&mut window, Key::Enter));
        assert_eq!(knob(enter_back), press(&mut window, Key::Escape));
        assert_eq!(None, press(&mut defaults(false), Key::Enter));
        assert_eq!(None, press(&mut defaults(false), Key::Escape));
    }

    #[test]
    fn a_window_s_enter_selects_and_its_esc_goes_back_whatever_the_bindings_say() {
        let bound = ControlsConfig::new(HashMap::from([
            (KeyBinding::plain(Key::Enter), ControlAction::Siri),
            (KeyBinding::plain(Key::Space), ControlAction::Select),
            (KeyBinding::plain(Key::Backspace), ControlAction::Back),
        ]));
        let mut window = KeyControls::new(true, bound.clone());
        let mut plain = KeyControls::new(false, bound);
        assert_eq!(press(&mut plain, Key::Space), press(&mut window, Key::Enter));
        assert_eq!(press(&mut plain, Key::Backspace), press(&mut window, Key::Escape));
        assert_eq!(Some(Control::Siri), press(&mut plain, Key::Enter));
        assert_eq!(None, press(&mut defaults(false), Key::Enter));
    }

    #[test]
    fn media_keys_and_their_function_key_twins_act_once_a_press() {
        let mut keys = defaults(false);
        for (key, media) in [
            (Key::MediaPrevious, MediaKey::Previous),
            (Key::Function(7), MediaKey::Previous),
            (Key::MediaPlayPause, MediaKey::PlayPause),
            (Key::Function(8), MediaKey::PlayPause),
            (Key::MediaNext, MediaKey::Next),
            (Key::Function(9), MediaKey::Next),
        ] {
            assert_eq!(Some(Control::Media(media)), press(&mut keys, key));
            assert_eq!(None, repeat(&mut keys, key));
            assert_eq!(None, release(&mut keys, key));
        }
    }

    #[test]
    fn siri_call_and_window_keys_act_once_a_press() {
        let mut keys = defaults(false);
        assert_eq!(Some(Control::Siri), press(&mut keys, Key::Letter('S')));
        assert_eq!(None, repeat(&mut keys, Key::Letter('S')));
        assert_eq!(
            Some(Control::Telephony(CallKey::Answer)),
            press(&mut keys, Key::Function(3))
        );
        assert_eq!(
            Some(Control::Telephony(CallKey::HangUp)),
            press(&mut keys, Key::Function(4))
        );
        assert_eq!(Some(Control::Settings), press(&mut keys, Key::Function(1)));
        assert_eq!(Some(Control::Screenshot), press(&mut keys, Key::Function(12)));
        assert_eq!(Some(Control::Fullscreen), press(&mut keys, Key::Letter('F')));
        assert_eq!(
            Some(Control::Reconnect),
            keys.key(Key::Letter('R'), KeyAction::Press, Modifiers::CTRL)
        );
        assert_eq!(
            Some(Control::MuteToggle),
            keys.key(Key::Letter('M'), KeyAction::Press, Modifiers::CTRL)
        );
    }

    #[test]
    fn tab_turns_the_knob_a_step_and_shift_tab_turns_it_back() {
        let mut keys = defaults(false);
        assert_eq!(step(1), press(&mut keys, Key::Tab));
        assert_eq!(None, repeat(&mut keys, Key::Tab));
        assert_eq!(None, repeat(&mut keys, Key::Tab));
        assert_eq!(step(1), repeat(&mut keys, Key::Tab));
        assert_eq!(None, release(&mut keys, Key::Tab));
        assert_eq!(step(-1), keys.key(Key::Tab, KeyAction::Press, Modifiers::SHIFT));
    }

    #[test]
    fn ctrl_arrows_are_volume_and_plain_arrows_the_knob() {
        let mut keys = defaults(false);
        assert_eq!(
            Some(Control::VolumeStep(1)),
            keys.key(Key::Up, KeyAction::Press, Modifiers::CTRL)
        );
        assert_eq!(
            Some(Control::VolumeStep(-1)),
            keys.key(Key::Down, KeyAction::Press, Modifiers::CTRL)
        );
        assert_eq!(
            knob(KnobInput {
                y: -127,
                ..KnobInput::default()
            }),
            keys.key(Key::Up, KeyAction::Press, Modifiers::NONE)
        );
    }

    #[test]
    fn a_key_is_released_by_its_code_alone() {
        let mut keys = defaults(false);
        keys.key(Key::Up, KeyAction::Press, Modifiers::SHIFT);
        assert_eq!(None, keys.key(Key::Up, KeyAction::Press, Modifiers::SHIFT));
        let mut keys = defaults(false);
        press(&mut keys, Key::Space);
        assert_eq!(
            knob(KnobInput::default()),
            keys.key(Key::Space, KeyAction::Release, Modifiers::CTRL)
        );
        assert_eq!(None, release(&mut keys, Key::Space));
    }

    #[test]
    fn an_unbound_key_does_nothing() {
        let mut keys = defaults(true);
        assert_eq!(None, press(&mut keys, Key::Letter('Q')));
        assert_eq!(None, repeat(&mut keys, Key::Letter('Q')));
        assert_eq!(None, release(&mut keys, Key::Letter('Q')));
    }

    fn knob_wheel(config: ControlsConfig) -> KeyControls {
        KeyControls::new(
            false,
            ControlsConfig {
                wheel: WheelAction::Knob,
                ..config
            },
        )
    }

    #[test]
    fn by_default_the_wheel_scrolls_the_picture_and_leaves_the_knob_alone() {
        let mut keys = defaults(false);
        assert_eq!(WheelAction::Scroll, ControlsConfig::default().wheel);
        assert_eq!(None, keys.scroll(-1.0));
        assert_eq!(None, keys.scroll(3.0));
    }

    #[test]
    fn the_wheel_turns_the_knob_and_down_moves_forward() {
        let mut keys = knob_wheel(ControlsConfig::default());
        assert_eq!(step(1), keys.scroll(-1.0));
        assert_eq!(step(-1), keys.scroll(1.0));
        assert_eq!(None, keys.scroll(-0.4));
        assert_eq!(None, keys.scroll(-0.4));
        assert_eq!(step(1), keys.scroll(-0.4));
    }

    #[test]
    fn the_wheel_can_be_inverted_slowed_or_turned_off() {
        let mut inverted = knob_wheel(ControlsConfig {
            wheel_invert: true,
            ..ControlsConfig::default()
        });
        assert_eq!(step(1), inverted.scroll(1.0));
        let mut slow = knob_wheel(ControlsConfig {
            notches_per_step: 2,
            ..ControlsConfig::default()
        });
        assert_eq!(None, slow.scroll(-1.0));
        assert_eq!(step(1), slow.scroll(-1.0));
        let mut off = KeyControls::new(
            false,
            ControlsConfig {
                wheel: WheelAction::None,
                ..ControlsConfig::default()
            },
        );
        assert_eq!(None, off.scroll(-1.0));
    }

    #[test]
    fn the_default_bindings_give_every_key_one_action() {
        let config = ControlsConfig::default();
        let total: usize = ControlAction::ALL.iter().map(|action| action.defaults().len()).sum();
        assert_eq!(total, config.bindings.len());
    }
}
