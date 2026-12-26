// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/input/KeyControls.kt, io/github/numberonebot/chairplay/input/MediaKeys.kt).

/// The keys the bindings can name. The window maps its toolkit's keys to these and drops the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// `'A'..='Z'`.
    Letter(char),
    /// `0..=9`, the top row.
    Digit(u8),
    /// `1..=25`.
    Function(u8),
    Left,
    Right,
    Up,
    Down,
    Enter,
    Escape,
    Tab,
    Backspace,
    Space,
    Home,
    End,
    Insert,
    Delete,
    PageUp,
    PageDown,
    Minus,
    Equal,
    MediaPrevious,
    MediaPlayPause,
    MediaNext,
}

/// The Shift, Ctrl and Alt keys that are held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Modifiers {
    pub const NONE: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
    };
    pub const SHIFT: Modifiers = Modifiers {
        shift: true,
        ctrl: false,
        alt: false,
    };
    pub const CTRL: Modifiers = Modifiers {
        shift: false,
        ctrl: true,
        alt: false,
    };
}

/// A key with the modifiers that must be held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyBinding {
    pub key: Key,
    pub mods: Modifiers,
}

impl KeyBinding {
    pub const fn new(key: Key, mods: Modifiers) -> Self {
        KeyBinding { key, mods }
    }

    pub const fn plain(key: Key) -> Self {
        KeyBinding::new(key, Modifiers::NONE)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Press,
    Repeat,
    Release,
}
