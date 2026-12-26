// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/media/CarPlayPlaybackStatus.kt).

use cars_iap2::Iap2Frame;
use cars_iap2::body::reader::Iap2BodyReader;
use parking_lot::Mutex;

/// The retained subset of the iPhone's incremental iAP2 NowPlayingUpdate state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CarPlayNowPlaying {
    pub title: Option<String>,
    pub album: Option<String>,
    pub artist: Option<String>,
    pub artwork_transfer_id: Option<u8>,
    pub source_app: Option<String>,
    pub duration_millis: Option<u64>,
    pub elapsed_millis: Option<u64>,
    pub playing: bool,
}

const MEDIA_ITEM: u16 = 0;
const PLAYBACK: u16 = 1;

const TITLE: u16 = 1;
const DURATION: u16 = 4;
const ALBUM: u16 = 6;
const ARTIST: u16 = 12;
const ARTWORK_TRANSFER_ID: u16 = 26;

const STATUS: u16 = 0;
const ELAPSED: u16 = 1;
const SOURCE_APP: u16 = 7;
const STATUS_PLAYING: u8 = 1;

/// Retains NowPlayingUpdate (0x5001) fields requested by `Iap2ControlMessages`. Updates carry only
/// what changed, so an omitted field preserves its previous value while a present empty string
/// clears it.
#[derive(Default)]
pub struct CarPlayPlaybackStatus {
    now_playing: Mutex<CarPlayNowPlaying>,
}

impl CarPlayPlaybackStatus {
    pub const NOW_PLAYING_UPDATE: u16 = 0x5001;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn now_playing(&self) -> CarPlayNowPlaying {
        self.now_playing.lock().clone()
    }

    pub fn playing(&self) -> bool {
        self.now_playing.lock().playing
    }

    /// The complete new retained state when this frame changed it, otherwise None.
    pub fn accept_update(&self, frame: &Iap2Frame) -> Option<CarPlayNowPlaying> {
        if frame.message_id() != Self::NOW_PLAYING_UPDATE {
            return None;
        }
        let body = Iap2BodyReader::of(frame).ok()?;
        let media = body.optional_group(MEDIA_ITEM).ok().flatten();
        let playback = body.optional_group(PLAYBACK).ok().flatten();
        let mut retained = self.now_playing.lock();
        let previous = retained.clone();
        let next = CarPlayNowPlaying {
            title: updated_string(media.as_ref(), TITLE, &previous.title),
            album: updated_string(media.as_ref(), ALBUM, &previous.album),
            artist: updated_string(media.as_ref(), ARTIST, &previous.artist),
            artwork_transfer_id: updated(
                media.as_ref(),
                ARTWORK_TRANSFER_ID,
                previous.artwork_transfer_id,
                |body, id| body.u8(id).ok(),
            ),
            source_app: updated_string(playback.as_ref(), SOURCE_APP, &previous.source_app),
            duration_millis: updated(media.as_ref(), DURATION, previous.duration_millis, |body, id| {
                body.u32(id).ok().map(u64::from)
            }),
            elapsed_millis: updated(playback.as_ref(), ELAPSED, previous.elapsed_millis, |body, id| {
                body.u32(id).ok().map(u64::from)
            }),
            playing: updated_status(playback.as_ref(), previous.playing),
        };
        if next == previous {
            return None;
        }
        *retained = next.clone();
        Some(next)
    }

    /// The new state when `frame` changed it, otherwise None.
    pub fn accept(&self, frame: &Iap2Frame) -> Option<bool> {
        let previous = self.playing();
        let next = self.accept_update(frame)?.playing;
        (next != previous).then_some(next)
    }

    /// The session ended: nothing plays any more.
    pub fn clear(&self) -> Option<bool> {
        let mut retained = self.now_playing.lock();
        if !retained.playing {
            return None;
        }
        retained.playing = false;
        Some(false)
    }

    /// Clears all retained metadata at the end of a CarPlay session.
    pub fn clear_all(&self) -> Option<CarPlayNowPlaying> {
        let mut retained = self.now_playing.lock();
        if *retained == CarPlayNowPlaying::default() {
            return None;
        }
        *retained = CarPlayNowPlaying::default();
        Some(retained.clone())
    }
}

fn updated<T>(
    body: Option<&Iap2BodyReader>,
    id: u16,
    previous: Option<T>,
    read: impl FnOnce(&Iap2BodyReader, u16) -> Option<T>,
) -> Option<T> {
    match body {
        Some(body) if body.has(id) => read(body, id).or(previous),
        _ => previous,
    }
}

fn updated_string(body: Option<&Iap2BodyReader>, id: u16, previous: &Option<String>) -> Option<String> {
    match body {
        Some(body) if body.has(id) => match body.string(id) {
            Ok(text) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
            Err(_) => previous.clone(),
        },
        _ => previous.clone(),
    }
}

fn updated_status(playback: Option<&Iap2BodyReader>, previous: bool) -> bool {
    match playback {
        Some(body) if body.has(STATUS) => body
            .u8(STATUS)
            .map(|status| status == STATUS_PLAYING)
            .unwrap_or(previous),
        _ => previous,
    }
}

#[cfg(test)]
mod tests {
    use cars_iap2::body::builder::Iap2BodyBuilder;
    use cars_iap2::message::messages::Iap2Messages;

    use super::*;

    fn update(block: impl FnOnce(&mut Iap2BodyBuilder)) -> Iap2Frame {
        Iap2Messages::build_raw(CarPlayPlaybackStatus::NOW_PLAYING_UPDATE, block).unwrap()
    }

    #[test]
    fn reports_only_changes_of_the_playback_status() {
        let status = CarPlayPlaybackStatus::new();

        assert_eq!(
            Some(true),
            status.accept(&update(|body| {
                body.group(1, |group| {
                    group.u8(0, 1);
                });
            }))
        );
        assert_eq!(
            None,
            status.accept(&update(|body| {
                body.group(1, |group| {
                    group.u8(0, 1);
                });
            }))
        );
        // Elapsed time alone, as the iPhone sends it every half second: no status, no change.
        assert_eq!(
            None,
            status.accept(&update(|body| {
                body.group(1, |group| {
                    group.u32(1, 120_706);
                });
            }))
        );
        assert_eq!(
            Some(false),
            status.accept(&update(|body| {
                body.group(1, |group| {
                    group.u8(0, 2);
                });
            }))
        );
    }

    #[test]
    fn other_messages_and_session_end() {
        let status = CarPlayPlaybackStatus::new();
        let other = Iap2Messages::build_raw(0x5201, |body| {
            body.group(1, |group| {
                group.u8(0, 1);
            });
        })
        .unwrap();
        assert_eq!(None, status.accept(&other));
        assert_eq!(None, status.clear());

        status.accept(&update(|body| {
            body.group(1, |group| {
                group.u8(0, 1);
            });
        }));
        assert_eq!(Some(false), status.clear());
    }

    #[test]
    fn retains_incremental_now_playing_metadata() {
        let status = CarPlayPlaybackStatus::new();

        assert_eq!(
            Some(CarPlayNowPlaying {
                title: Some("Dreams".into()),
                album: Some("Rumours".into()),
                artist: Some("Fleetwood Mac".into()),
                duration_millis: Some(257_000),
                ..CarPlayNowPlaying::default()
            }),
            status.accept_update(&update(|body| {
                body.group(0, |group| {
                    group.string(1, "Dreams");
                    group.u32(4, 257_000);
                    group.string(6, "Rumours");
                    group.string(12, "Fleetwood Mac");
                });
            })),
        );
        assert_eq!(
            Some(CarPlayNowPlaying {
                title: Some("Dreams".into()),
                album: Some("Rumours".into()),
                artist: Some("Fleetwood Mac".into()),
                source_app: Some("Music".into()),
                duration_millis: Some(257_000),
                elapsed_millis: Some(12_500),
                playing: true,
                ..CarPlayNowPlaying::default()
            }),
            status.accept_update(&update(|body| {
                body.group(1, |group| {
                    group.u8(0, 1);
                    group.u32(1, 12_500);
                    group.string(7, "Music");
                });
            })),
        );
    }

    #[test]
    fn empty_strings_clear_fields_and_artwork_id_is_retained() {
        let status = CarPlayPlaybackStatus::new();
        status.accept_update(&update(|body| {
            body.group(0, |group| {
                group.string(1, "Song");
            });
        }));

        let updated = status
            .accept_update(&update(|body| {
                body.group(0, |group| {
                    group.string(1, "");
                    group.u8(26, 0x81);
                });
            }))
            .unwrap();

        assert_eq!(None, updated.title);
        assert_eq!(Some(0x81), updated.artwork_transfer_id);
        assert_eq!(Some(CarPlayNowPlaying::default()), status.clear_all());
    }
}
