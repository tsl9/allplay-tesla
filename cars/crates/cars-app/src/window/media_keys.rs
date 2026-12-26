// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/platform/windows/MediaKeyHook.kt, io/github/numberonebot/chairplay/input/MediaKeys.kt).

//! The keyboard's track keys. winit reports them on Windows and Linux, but on macOS they never reach the window: the
//! system hands them to the app it has as Now Playing, and launches Music when there is none. So on macOS cars claims
//! Now Playing for as long as its window is open, and its remote commands come in as the keys winit names elsewhere.

use crossbeam_channel::Sender;
use winit::keyboard::{Key, NamedKey};

use super::input::InputEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Previous,
}

impl MediaCommand {
    fn key(self) -> NamedKey {
        match self {
            Self::PlayPause => NamedKey::MediaPlayPause,
            Self::Next => NamedKey::MediaTrackNext,
            Self::Previous => NamedKey::MediaTrackPrevious,
        }
    }

    /// A press and release of the command's key, as the window reports the key where winit sees it.
    pub fn key_events(self) -> [InputEvent; 2] {
        let key = Key::Named(self.key());
        [
            InputEvent::Key {
                key: key.clone(),
                pressed: true,
                repeat: false,
            },
            InputEvent::Key {
                key,
                pressed: false,
                repeat: false,
            },
        ]
    }

    fn deliver(self, events: &Sender<InputEvent>) {
        tracing::debug!("media key {self:?}");
        for event in self.key_events() {
            let _ = events.send(event);
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::MediaKeys;

#[cfg(not(target_os = "macos"))]
pub struct MediaKeys;

#[cfg(not(target_os = "macos"))]
impl MediaKeys {
    pub fn claim(_events: Sender<InputEvent>) -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use crossbeam_channel::Sender;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSDictionary, NSString};
    use objc2_media_player::{
        MPMediaItemPropertyTitle, MPNowPlayingInfoCenter, MPNowPlayingPlaybackState, MPRemoteCommand,
        MPRemoteCommandCenter, MPRemoteCommandEvent, MPRemoteCommandHandlerStatus,
    };

    use super::MediaCommand;
    use crate::window::input::InputEvent;

    const NOW_PLAYING_TITLE: &str = "CarPlay";

    /// cars as the system's Now Playing app, its track commands sent on as keys, until dropped.
    pub struct MediaKeys {
        targets: Vec<(Retained<MPRemoteCommand>, Retained<AnyObject>)>,
    }

    impl MediaKeys {
        pub fn claim(events: Sender<InputEvent>) -> Self {
            // SAFETY: the command center and the info center are process-wide singletons, the handlers ignore the
            // event they are given, and the dictionary maps NSString keys to NSString values as nowPlayingInfo needs.
            unsafe {
                let center = MPRemoteCommandCenter::sharedCommandCenter();
                let commands = [
                    (center.togglePlayPauseCommand(), MediaCommand::PlayPause),
                    (center.nextTrackCommand(), MediaCommand::Next),
                    (center.previousTrackCommand(), MediaCommand::Previous),
                ];
                let targets = commands
                    .into_iter()
                    .map(|(command, which)| {
                        let events = events.clone();
                        let handler = RcBlock::new(move |_event: NonNull<MPRemoteCommandEvent>| {
                            which.deliver(&events);
                            MPRemoteCommandHandlerStatus::Success
                        });
                        command.setEnabled(true);
                        let target = command.addTargetWithHandler(&handler);
                        (command, target)
                    })
                    .collect();
                let title = NSString::from_str(NOW_PLAYING_TITLE);
                let info = NSDictionary::<NSString, AnyObject>::from_slices(&[MPMediaItemPropertyTitle], &[&**title]);
                let now_playing = MPNowPlayingInfoCenter::defaultCenter();
                now_playing.setNowPlayingInfo(Some(&info));
                now_playing.setPlaybackState(MPNowPlayingPlaybackState::Playing);
                tracing::info!("the keyboard's play/pause, next and previous keys control CarPlay");
                Self { targets }
            }
        }
    }

    impl Drop for MediaKeys {
        fn drop(&mut self) {
            // SAFETY: each target was returned by addTargetWithHandler on the command it is removed from.
            unsafe {
                for (command, target) in &self.targets {
                    command.removeTarget(Some(target));
                }
                let now_playing = MPNowPlayingInfoCenter::defaultCenter();
                now_playing.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
                now_playing.setNowPlayingInfo(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_command_is_a_press_and_release_of_its_key() {
        for (command, key) in [
            (MediaCommand::PlayPause, NamedKey::MediaPlayPause),
            (MediaCommand::Next, NamedKey::MediaTrackNext),
            (MediaCommand::Previous, NamedKey::MediaTrackPrevious),
        ] {
            let (events_tx, events_rx) = crossbeam_channel::unbounded();
            command.deliver(&events_tx);
            drop(events_tx);
            let delivered: Vec<InputEvent> = events_rx.iter().collect();
            assert_eq!(
                delivered,
                [
                    InputEvent::Key {
                        key: Key::Named(key),
                        pressed: true,
                        repeat: false
                    },
                    InputEvent::Key {
                        key: Key::Named(key),
                        pressed: false,
                        repeat: false
                    },
                ]
            );
        }
    }
}
