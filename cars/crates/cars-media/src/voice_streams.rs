// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/VoiceStreams.kt).

use std::cell::RefCell;
use std::collections::HashSet;
use std::hash::Hash;
use std::sync::Arc;

use parking_lot::ReentrantMutex;

pub type VoiceListener = Arc<dyn Fn(bool) + Send + Sync>;

/// The engine's audio types of a call and of Siri, as AudioChannelMapping compares them.
const TYPES: [&str; 2] = ["telephony", "speechrecognition"];

/// Whether Siri or a call is on: any of their streams, sound or microphone, by its audio type. `changed` hears each
/// turn, on the thread that started or stopped the stream, under the lock as the Kotlin's synchronized does; the lock
/// is reentrant, so `changed` may start or stop streams itself.
pub struct VoiceStreams<K> {
    changed: VoiceListener,
    open: ReentrantMutex<RefCell<HashSet<K>>>,
}

impl<K: Eq + Hash> VoiceStreams<K> {
    pub fn new(changed: VoiceListener) -> Self {
        Self {
            changed,
            open: ReentrantMutex::new(RefCell::new(HashSet::new())),
        }
    }

    pub fn started(&self, stream: K, audio_type: &str) {
        let open = self.open.lock();
        if TYPES.contains(&audio_type.to_lowercase().as_str()) {
            self.turn(&open, |set| {
                set.insert(stream);
            });
        } else {
            self.turn(&open, |set| {
                set.remove(&stream);
            });
        }
    }

    pub fn stopped(&self, stream: &K) {
        let open = self.open.lock();
        self.turn(&open, |set| {
            set.remove(stream);
        });
    }

    pub(crate) fn clear(&self) {
        self.turn(&self.open.lock(), HashSet::clear);
    }

    fn turn(&self, open: &RefCell<HashSet<K>>, change: impl FnOnce(&mut HashSet<K>)) {
        let was = !open.borrow().is_empty();
        change(&mut open.borrow_mut());
        let now = !open.borrow().is_empty();
        if now != was {
            (self.changed)(!was);
        }
    }
}

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;

    fn voice() -> (Arc<Mutex<Vec<bool>>>, VoiceStreams<&'static str>) {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let record = heard.clone();
        (heard, VoiceStreams::new(Arc::new(move |on| record.lock().push(on))))
    }

    #[test]
    fn a_call_or_siri_turns_the_voice_on_until_its_last_stream_stops() {
        let (heard, voice) = voice();
        voice.started("call sound", "telephony");
        voice.started("call microphone", "telephony");
        voice.stopped(&"call sound");
        assert_eq!(*heard.lock(), vec![true]);
        voice.stopped(&"call microphone");
        assert_eq!(*heard.lock(), vec![true, false]);
        // Siri listening has a microphone stream alone; the engine's type names come in either case.
        voice.started("siri microphone", "speechRecognition");
        voice.stopped(&"siri microphone");
        assert_eq!(*heard.lock(), vec![true, false, true, false]);
    }

    #[test]
    fn music_prompts_and_the_rest_are_no_voice() {
        let (heard, voice) = voice();
        voice.started("music", "media");
        voice.started("prompt", "alert");
        voice.started("other", "default");
        voice.stopped(&"music");
        voice.stopped(&"nothing");
        assert!(heard.lock().is_empty());
    }

    #[test]
    fn a_stream_started_again_as_music_is_no_voice_any_more() {
        let (heard, voice) = voice();
        voice.started("stream", "telephony");
        voice.started("stream", "media");
        assert_eq!(*heard.lock(), vec![true, false]);
    }

    #[test]
    fn a_listener_may_stop_a_stream_itself() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let voice: Arc<Mutex<Option<Arc<VoiceStreams<&'static str>>>>> = Arc::new(Mutex::new(None));
        let (record, back) = (heard.clone(), voice.clone());
        let streams = Arc::new(VoiceStreams::new(Arc::new(move |on| {
            record.lock().push(on);
            let streams = back.lock().clone();
            if on && let Some(streams) = streams {
                streams.stopped(&"call");
            }
        })));
        *voice.lock() = Some(streams.clone());
        streams.started("call", "telephony");
        *voice.lock() = None;
        assert_eq!(*heard.lock(), vec![true, false]);
    }
}
