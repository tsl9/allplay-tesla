// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/VideoInCar.kt).

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use cars_plist::{Dict, Value, dict};
use parking_lot::{Mutex, MutexGuard};

use crate::java_math::java_round;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPlaybackDelivery {
    Sent,
    Queued,
    Unchanged,
}

#[derive(Default)]
struct AvailabilityState {
    desired: Option<bool>,
    feature_enabled: bool,
    event_ready: bool,
    last_sent: Option<bool>,
    sending: bool,
    epoch: u64,
}

enum Step {
    Done(VideoPlaybackDelivery),
    Send(bool),
}

impl AvailabilityState {
    fn plan(&self) -> Step {
        let Some(next) = self.desired else {
            return Step::Done(VideoPlaybackDelivery::Queued);
        };
        if !self.feature_enabled || !self.event_ready {
            return Step::Done(VideoPlaybackDelivery::Queued);
        }
        if self.last_sent == Some(next) {
            return Step::Done(VideoPlaybackDelivery::Unchanged);
        }
        Step::Send(next)
    }

    fn forget_sent(&mut self) {
        self.last_sent = None;
        self.epoch += 1;
    }
}

/// Keeps the latest parked-state decision until both SETUP has enabled video playback and the
/// encrypted AirPlay event channel is ready. AirPlay establishes those asynchronously, so dropping
/// an early update can leave the iPhone in audio-only mode for the rest of the session.
///
/// The send callback runs without the state lock held, so it may call back into this object. A call
/// made while another thread (or the callback itself) is sending only records its change; the
/// sending thread re-evaluates once its send returns.
pub struct VideoPlaybackAvailability {
    send: Box<dyn Fn(bool) -> bool + Send + Sync>,
    state: Mutex<AvailabilityState>,
}

impl VideoPlaybackAvailability {
    pub fn new(send: impl Fn(bool) -> bool + Send + Sync + 'static) -> Self {
        Self {
            send: Box::new(send),
            state: Mutex::new(AvailabilityState::default()),
        }
    }

    pub fn set_desired(&self, allowed: bool) -> VideoPlaybackDelivery {
        let mut state = self.state.lock();
        state.desired = Some(allowed);
        self.flush(state)
    }

    pub fn set_feature_enabled(&self, enabled: bool) -> VideoPlaybackDelivery {
        let mut state = self.state.lock();
        if state.feature_enabled != enabled {
            state.feature_enabled = enabled;
            if !enabled {
                state.forget_sent();
            }
        }
        self.flush(state)
    }

    pub fn set_event_ready(&self, ready: bool) -> VideoPlaybackDelivery {
        let mut state = self.state.lock();
        if state.event_ready != ready {
            state.event_ready = ready;
            if !ready {
                state.forget_sent();
            }
        }
        self.flush(state)
    }

    fn flush<'a>(&'a self, mut state: MutexGuard<'a, AvailabilityState>) -> VideoPlaybackDelivery {
        if state.sending {
            return VideoPlaybackDelivery::Queued;
        }
        let mut delivered = None;
        loop {
            let next = match state.plan() {
                Step::Done(outcome) => return delivered.unwrap_or(outcome),
                Step::Send(next) => next,
            };
            let epoch = state.epoch;
            state.sending = true;
            drop(state);
            let sent = catch_unwind(AssertUnwindSafe(|| (self.send)(next)));
            state = self.state.lock();
            state.sending = false;
            let sent = match sent {
                Ok(sent) => sent,
                Err(payload) => {
                    drop(state);
                    resume_unwind(payload);
                }
            };
            if !sent {
                return delivered.unwrap_or(VideoPlaybackDelivery::Queued);
            }
            if state.epoch == epoch {
                state.last_sent = Some(next);
            }
            delivered = Some(VideoPlaybackDelivery::Sent);
        }
    }
}

static ALLOWED: AtomicBool = AtomicBool::new(false);

const ADDITIONAL_FEATURE_BITS: [u32; 2] = [0, 64];

const NOT_APP_SCHEMES: [&str; 6] = ["file", "content", "asset", "rawresource", "android.resource", "skd"];

/// iOS 27 "video in car": while the car is parked, the iPhone hands the head unit a media URL and
/// drives playback; the head unit plays it in its own player. Observed with an iPhone on iOS 27 and
/// checked against Apple's CarPlay Simulator (Additional Tools for Xcode 27) and its AirPlay web app.
///
/// - /info carries [`VideoInCar::info`] (videoPlaybackInfo); SETUP then enables the [`VideoInCar::FEATURE`]
///   the iPhone proposes.
/// - The iPhone opens a [`VideoInCar::SETTINGS_CHANNEL_UUID`] data stream (see `VideoSettingsChannel`) and,
///   to play, a remote control session without a socket ([`VideoInCar::REMOTE_CONTROL_UUIDS`],
///   controlType 1). Its messages arrive as POST /command with X-Apple-StreamID and
///   {params: {data: bplist}} and are answered the same way.
/// - requestUI [`VideoInCar::UI_URL`] asks the car to show its player.
///
/// Media whose key needs FairPlay (Apple TV+) does not play: Apple's receiver passes such key URLs to
/// the iPhone (unhandledURL) and answers its streamingKey with a FairPlay key request, which needs a
/// licensed FairPlay receiver. Plain http(s) media such as Safari's plays.
pub struct VideoInCar;

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub uuid: Option<Value>,
    pub url: String,
    pub start_millis: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerState {
    pub prepared: bool,
    pub playing: bool,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub buffered_seconds: f64,
}

impl VideoInCar {
    pub const FEATURE: &'static str = "videoPlayback";
    pub const UI_URL: &'static str = "videoplayback:";
    pub const SETTINGS_CHANNEL_UUID: &'static str = "BB493F61-A6B8-4769-8D74-80C23A9F71C4";
    pub const REMOTE_CONTROL_UUIDS: [&'static str; 2] = [
        "A6B27562-B43A-4F2D-B75F-82391E250194",
        "E3DC3EA6-E6C3-4B30-847C-B7ACFEBEA654",
    ];

    pub const ERROR_NETWORK: i32 = -17221;
    pub const ERROR_DECODER: i32 = -12911;
    pub const ERROR_INCOMPATIBLE_ASSET: i32 = -12927;

    pub fn allowed() -> bool {
        ALLOWED.load(Ordering::SeqCst)
    }

    pub fn set_allowed(allowed: bool) {
        ALLOWED.store(allowed, Ordering::SeqCst);
    }

    pub fn is_playable_url(url: &str, iphone_loads_app_schemes: bool) -> bool {
        let scheme = url.split_once(':').map_or("", |(scheme, _)| scheme).to_lowercase();
        scheme == "http"
            || scheme == "https"
            || (iphone_loads_app_schemes && is_app_scheme(&scheme) && !NOT_APP_SCHEMES.contains(&scheme.as_str()))
    }

    pub fn features_ex(legacy_features: u64) -> String {
        let mut bytes = [0u8; 9];
        bytes[..8].copy_from_slice(&legacy_features.to_le_bytes());
        for bit in ADDITIONAL_FEATURE_BITS {
            bytes[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        let length = bytes.iter().rposition(|byte| *byte != 0).map_or(0, |last| last + 1);
        base64::engine::general_purpose::STANDARD.encode(&bytes[..length])
    }

    pub fn info(legacy_features: u64, allowed: bool) -> Dict {
        dict! {
            "videoPlaybackAllowed" => allowed,
            "featuresEx" => Self::features_ex(legacy_features),
            "playbackCapabilities" => dict! {
                "supportsOfflineHLS" => false,
                "supportsAirPlayVideoWithSharePlay" => false,
                "supportsInterstitials" => false,
                "supportsIntegratedTimeline" => false,
                "supportsAVMetrics" => false,
                "supportsUIForAudioOnlyContent" => true,
                "supportsFPSSecureStop" => false,
            },
        }
    }

    /// The item of an insertPlayQueueItem message, or None when its media cannot play here. With
    /// `iphone_loads_app_schemes` an app's own scheme (served by its resource loader) is accepted too, for a
    /// player that asks the iPhone for such URLs (unhandledURL).
    pub fn parse_item(message: &Dict, iphone_loads_app_schemes: bool) -> Option<Item> {
        let item = message.get("item")?.as_dict()?;
        let url = item.get("Content-Location")?.as_str()?;
        if !Self::is_playable_url(url, iphone_loads_app_schemes) {
            return None;
        }
        let start_seconds = item
            .get("Start-Position-Seconds")
            .and_then(Value::as_f64)
            .or_else(|| item.get("Start-Position").and_then(Value::as_dict).and_then(seconds));
        let start_millis = start_seconds.map_or(0, millis);
        Some(Item {
            uuid: item.get("uuid").cloned(),
            url: url.to_owned(),
            start_millis,
        })
    }

    pub fn seek_millis(message: &Dict) -> Option<i32> {
        message
            .get("time")
            .and_then(Value::as_dict)
            .and_then(seconds)
            .map(millis)
    }

    /// The answer to a playbackInfo request, as Apple's web app builds it: the fields sit in "info", times
    /// are CMTime dictionaries and ranges are {start, duration}.
    pub fn playback_info_response(
        message_id: Option<&Value>,
        item_uuid: Option<&Value>,
        state: Option<&PlayerState>,
    ) -> Dict {
        let ready = state.is_some_and(|state| state.prepared);
        let duration = state.map_or(0.0, |state| state.duration_seconds);
        let playing = state.is_some_and(|state| state.playing);
        let mut item = Dict::new();
        put(&mut item, "uuid", item_uuid);
        let mut info = dict! {
            "item" => item,
            "rate" => if playing { 1.0 } else { 0.0 },
            "readyToPlay" => ready,
            "playbackLikelyToKeepUp" => ready,
        };
        if let Some(state) = state.filter(|state| state.prepared) {
            info.insert("position".into(), Value::Dict(Self::cm_time(state.position_seconds)));
            info.insert("duration".into(), Value::Dict(Self::cm_time(duration)));
            info.insert(
                "seekableTimeRanges".into(),
                Value::Array(vec![Value::Dict(range(0.0, duration))]),
            );
            info.insert(
                "loadedTimeRanges".into(),
                Value::Array(vec![Value::Dict(range(0.0, state.buffered_seconds))]),
            );
        }
        info.insert("droppedVideoFrames".into(), Value::Int(0));
        info.insert("totalVideoFrames".into(), Value::Int(0));
        info.insert("decodedFrameCount".into(), Value::Int(0));
        let playback_state = match state {
            Some(state) if state.prepared => {
                if state.playing {
                    "playing"
                } else {
                    "paused"
                }
            }
            _ => "loading",
        };
        info.insert("playbackState".into(), Value::from(playback_state));
        info.insert("interstitialInfo".into(), Value::Dict(Dict::new()));
        let mut response = dict! {
            "info" => info,
            "kind" => "response",
            "type" => "playbackInfo",
        };
        put(&mut response, "messageID", message_id);
        response
    }

    pub fn seek_response(message_id: Option<&Value>) -> Dict {
        let mut response = dict! { "type" => "seek", "kind" => "response" };
        put(&mut response, "messageID", message_id);
        response
    }

    /// The answer to a property request: {key, value}. What this player does not report has no value,
    /// as the web app answers null for properties it does not support (plists have no null).
    pub fn property_response(message_id: Option<&Value>, key: Option<&Value>, state: Option<&PlayerState>) -> Dict {
        let ready_state = state.filter(|state| state.prepared);
        let value = match key.and_then(Value::as_str) {
            Some("hasEnabledAudio") => Some(Value::Bool(true)),
            Some("muted") => Some(Value::Bool(false)),
            Some("seekableTimeRanges") => {
                ready_state.map(|state| Value::Array(vec![Value::Dict(range(0.0, state.duration_seconds))]))
            }
            Some("loadedTimeRanges") => {
                ready_state.map(|state| Value::Array(vec![Value::Dict(range(0.0, state.buffered_seconds))]))
            }
            _ => None,
        };
        let mut response = Dict::new();
        put(&mut response, "key", key);
        put(&mut response, "value", value.as_ref());
        response.insert("kind".into(), Value::from("response"));
        response.insert("type".into(), Value::from("property"));
        put(&mut response, "messageID", message_id);
        response
    }

    /// Tells the iPhone the item cannot play here, as Apple's receiver does before it ends the item:
    /// {type: error, error: {domain, code}, uuid}. The iPhone then stops showing it as playing on CarPlay.
    pub fn error_notification(item_uuid: Option<&Value>, code: i32) -> Dict {
        let mut notification = dict! {
            "type" => "error",
            "error" => dict! { "domain" => "", "code" => i64::from(code) },
        };
        put(&mut notification, "uuid", item_uuid);
        notification
    }

    /// Tells the iPhone at once that the car's player started or paused, e.g. from the steering wheel.
    pub fn playback_state_notification(playing: bool, item_uuid: Option<&Value>) -> Dict {
        if playing {
            let mut item = Dict::new();
            put(&mut item, "uuid", item_uuid);
            dict! { "type" => "playbackState", "name" => "playing", "item" => item }
        } else {
            dict! { "type" => "playbackState", "name" => "paused" }
        }
    }

    pub fn cm_time(seconds: f64) -> Dict {
        dict! {
            "value" => java_round(seconds * 1000.0),
            "timescale" => 1000i64,
            "flags" => 1i64,
            "epoch" => 0i64,
        }
    }
}

fn is_app_scheme(scheme: &str) -> bool {
    let mut characters = scheme.chars();
    characters.next().is_some_and(|first| first.is_ascii_lowercase())
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || matches!(character, '+' | '.' | '-')
        })
}

fn range(start: f64, duration: f64) -> Dict {
    dict! {
        "start" => VideoInCar::cm_time(start),
        "duration" => VideoInCar::cm_time(duration),
    }
}

/// Plists have no null; a missing key stands for it, as the iPhone reads it.
fn put(target: &mut Dict, key: &str, value: Option<&Value>) {
    if let Some(value) = value {
        target.insert(key.to_owned(), value.clone());
    }
}

fn seconds(time: &Dict) -> Option<f64> {
    let value = time.get("value")?.as_f64()?;
    let timescale = time.get("timescale")?.as_f64().filter(|timescale| *timescale > 0.0)?;
    Some(value / timescale)
}

fn millis(seconds: f64) -> i32 {
    ((seconds * 1000.0) as i64).clamp(0, i64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cars_plist::bplist;

    use super::*;
    use crate::{AirPlayConfig, AirPlayDisplayConfig, AirPlayInfoPlist};

    fn config() -> AirPlayConfig {
        AirPlayConfig::new(
            "test",
            "02:00:00:00:00:02",
            "02:00:00:00:00:02",
            "366.0",
            AirPlayDisplayConfig::new(1280, 720),
        )
    }

    fn recorder() -> (Arc<Mutex<Vec<bool>>>, VideoPlaybackAvailability) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let target = sent.clone();
        let availability = VideoPlaybackAvailability::new(move |allowed| {
            target.lock().push(allowed);
            true
        });
        (sent, availability)
    }

    fn string(text: &str) -> Value {
        Value::from(text)
    }

    fn message(item: Dict) -> Dict {
        dict! { "item" => item }
    }

    #[test]
    fn features_ex_adds_the_web_app_bits_to_the_legacy_features() {
        assert_eq!(VideoInCar::features_ex(0x61_5653_aee2), "465TVmEAAAAB");
    }

    #[test]
    fn video_playback_info_is_declared_only_when_enabled() {
        assert!(!AirPlayInfoPlist::build(&config()).contains_key("videoPlaybackInfo"));

        let enabled = AirPlayConfig {
            video_in_car: true,
            ..config()
        };
        let built = AirPlayInfoPlist::build(&enabled);
        let info = built["videoPlaybackInfo"].as_dict().unwrap();
        assert_eq!(info["videoPlaybackAllowed"], Value::Bool(false));
        assert_eq!(info["featuresEx"], string("465TVmEAAAAB"));
        assert_eq!(
            info["playbackCapabilities"].get("supportsFPSSecureStop"),
            Some(&Value::Bool(false))
        );
    }

    #[test]
    fn video_availability_waits_for_feature_and_event_channel() {
        let (sent, availability) = recorder();

        assert_eq!(availability.set_desired(true), VideoPlaybackDelivery::Queued);
        assert_eq!(availability.set_feature_enabled(true), VideoPlaybackDelivery::Queued);
        assert!(sent.lock().is_empty());
        assert_eq!(availability.set_event_ready(true), VideoPlaybackDelivery::Sent);
        assert_eq!(*sent.lock(), vec![true]);
        assert_eq!(availability.set_desired(true), VideoPlaybackDelivery::Unchanged);
    }

    #[test]
    fn video_availability_coalesces_changes_before_air_play_is_ready() {
        let (sent, availability) = recorder();

        availability.set_desired(true);
        availability.set_desired(false);
        availability.set_event_ready(true);
        assert!(sent.lock().is_empty());
        assert_eq!(availability.set_feature_enabled(true), VideoPlaybackDelivery::Sent);
        assert_eq!(*sent.lock(), vec![false]);
    }

    #[test]
    fn video_availability_is_resent_after_an_event_channel_reconnect() {
        let (sent, availability) = recorder();

        availability.set_desired(true);
        availability.set_feature_enabled(true);
        availability.set_event_ready(true);
        availability.set_event_ready(false);
        assert_eq!(availability.set_event_ready(true), VideoPlaybackDelivery::Sent);
        assert_eq!(*sent.lock(), vec![true, true]);
    }

    #[test]
    fn a_failed_availability_write_remains_pending_for_retry() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let writable = Arc::new(AtomicBool::new(false));
        let availability = {
            let attempts = attempts.clone();
            let writable = writable.clone();
            VideoPlaybackAvailability::new(move |allowed| {
                attempts.lock().push(allowed);
                writable.load(Ordering::SeqCst)
            })
        };

        availability.set_desired(true);
        availability.set_feature_enabled(true);
        assert_eq!(availability.set_event_ready(true), VideoPlaybackDelivery::Queued);
        writable.store(true, Ordering::SeqCst);
        assert_eq!(availability.set_event_ready(true), VideoPlaybackDelivery::Sent);
        assert_eq!(*attempts.lock(), vec![true, true]);
    }

    #[test]
    fn the_send_callback_may_call_back_into_the_availability() {
        let availability: Arc<std::sync::OnceLock<VideoPlaybackAvailability>> = Arc::new(std::sync::OnceLock::new());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let inner = availability.clone();
        let target = sent.clone();
        let created = availability.set(VideoPlaybackAvailability::new(move |allowed| {
            target.lock().push(allowed);
            if allowed {
                inner.get().unwrap().set_desired(false);
            }
            true
        }));
        assert!(created.is_ok());
        let availability = availability.get().unwrap();

        availability.set_desired(true);
        availability.set_feature_enabled(true);
        assert_eq!(availability.set_event_ready(true), VideoPlaybackDelivery::Sent);
        assert_eq!(*sent.lock(), vec![true, false]);
    }

    #[test]
    fn a_panicking_send_does_not_wedge_later_updates() {
        let armed = Arc::new(AtomicBool::new(true));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let availability = {
            let armed = armed.clone();
            let sent = sent.clone();
            VideoPlaybackAvailability::new(move |allowed| {
                assert!(!armed.load(Ordering::SeqCst), "send failed");
                sent.lock().push(allowed);
                true
            })
        };
        availability.set_desired(true);
        availability.set_feature_enabled(true);
        let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| availability.set_event_ready(true)));
        assert!(outcome.is_err());

        armed.store(false, Ordering::SeqCst);
        assert_eq!(availability.set_desired(true), VideoPlaybackDelivery::Sent);
        assert_eq!(*sent.lock(), vec![true]);
    }

    #[test]
    fn parses_safari_and_apple_tv_items() {
        let safari = VideoInCar::parse_item(
            &dict! {
                "type" => "insertPlayQueueItem",
                "item" => dict! {
                    "uuid" => "94FF",
                    "Content-Location" => "https://example.com/v.mp4",
                    "Start-Position" => dict! {
                        "value" => 48_962_676_084i64,
                        "timescale" => 1_000_000_000i64,
                        "flags" => 1i64,
                    },
                },
            },
            false,
        );
        assert_eq!(
            safari,
            Some(Item {
                uuid: Some(string("94FF")),
                url: "https://example.com/v.mp4".to_owned(),
                start_millis: 48_962,
            })
        );

        let with_seconds = VideoInCar::parse_item(
            &message(dict! { "Content-Location" => "http://example.com/a.m3u8", "Start-Position-Seconds" => 12.5 }),
            false,
        );
        assert_eq!(with_seconds.map(|item| item.start_millis), Some(12_500));

        assert_eq!(
            VideoInCar::parse_item(&message(dict! { "Content-Location" => "file:///sdcard/v.mp4" }), false),
            None
        );
        assert_eq!(VideoInCar::parse_item(&message(dict! { "uuid" => "x" }), false), None);
    }

    #[test]
    fn app_schemes_only_when_the_iphone_loads_them() {
        let app = message(dict! { "uuid" => "A1", "Content-Location" => "mainm3u8://example/index.m3u8" });
        assert_eq!(VideoInCar::parse_item(&app, false), None);
        assert_eq!(
            VideoInCar::parse_item(&app, true),
            Some(Item {
                uuid: Some(string("A1")),
                url: "mainm3u8://example/index.m3u8".to_owned(),
                start_millis: 0,
            })
        );

        for url in [
            "file:///sdcard/v.mp4",
            "content://media/1",
            "asset:///v.mp4",
            "rawresource:///123",
            "android.resource://app/raw/video",
            "skd://key",
            "not a url",
            "/sdcard/v.mp4",
            "https",
            "FILE:///sdcard/v.mp4",
        ] {
            assert_eq!(
                VideoInCar::parse_item(&message(dict! { "Content-Location" => url }), true),
                None,
                "{url}"
            );
        }
    }

    #[test]
    fn seek_target_is_a_cm_time() {
        assert_eq!(
            VideoInCar::seek_millis(&dict! { "time" => dict! { "value" => 90i64, "timescale" => 1i64 } }),
            Some(90_000)
        );
        assert_eq!(
            VideoInCar::seek_millis(&dict! { "time" => dict! { "value" => 90i64, "timescale" => 0i64 } }),
            None
        );
    }

    #[test]
    fn playback_info_answers_in_the_web_app_format() {
        let state = PlayerState {
            prepared: true,
            playing: true,
            position_seconds: 61.5,
            duration_seconds: 600.0,
            buffered_seconds: 120.0,
        };
        let response = VideoInCar::playback_info_response(Some(&Value::Int(7)), Some(&string("94FF")), Some(&state));
        let info = response["info"].as_dict().unwrap();

        assert_eq!(response["kind"], string("response"));
        assert_eq!(response["type"], string("playbackInfo"));
        assert_eq!(response["messageID"], Value::Int(7));
        assert_eq!(info["item"], Value::Dict(dict! { "uuid" => "94FF" }));
        assert_eq!(info["rate"], Value::Real(1.0));
        assert_eq!(info["playbackState"], string("playing"));
        assert_eq!(
            info["position"],
            Value::Dict(dict! { "value" => 61_500i64, "timescale" => 1000i64, "flags" => 1i64, "epoch" => 0i64 })
        );
        let seekable = info["seekableTimeRanges"].as_array().unwrap();
        assert_eq!(seekable.len(), 1);
        assert_eq!(
            seekable[0].get("duration").and_then(|d| d.get("value")),
            Some(&Value::Int(600_000))
        );

        let loading = VideoInCar::playback_info_response(Some(&Value::Int(8)), Some(&string("94FF")), None);
        let loading = loading["info"].as_dict().unwrap();
        assert_eq!(loading["playbackState"], string("loading"));
        assert!(!loading.contains_key("position"));
    }

    #[test]
    fn properties_the_player_cannot_report_are_null() {
        let state = PlayerState {
            prepared: true,
            playing: false,
            position_seconds: 0.0,
            duration_seconds: 60.0,
            buffered_seconds: 30.0,
        };

        let audio = VideoInCar::property_response(Some(&Value::Int(3)), Some(&string("hasEnabledAudio")), Some(&state));
        assert_eq!(
            audio,
            dict! {
                "key" => "hasEnabledAudio",
                "value" => true,
                "kind" => "response",
                "type" => "property",
                "messageID" => 3i64,
            }
        );
        let loaded =
            VideoInCar::property_response(Some(&Value::Int(4)), Some(&string("loadedTimeRanges")), Some(&state));
        assert_eq!(loaded["value"].as_array().map(<[Value]>::len), Some(1));
        let log = VideoInCar::property_response(Some(&Value::Int(5)), Some(&string("playbackAccessLog")), Some(&state));
        assert_eq!(
            log,
            dict! {
                "key" => "playbackAccessLog",
                "kind" => "response",
                "type" => "property",
                "messageID" => 5i64,
            }
        );
    }

    #[test]
    fn every_reply_encodes_as_a_binary_plist() {
        let loading = PlayerState {
            prepared: false,
            playing: false,
            position_seconds: 0.0,
            duration_seconds: 0.0,
            buffered_seconds: 0.0,
        };
        let replies = [
            VideoInCar::property_response(None, Some(&string("playbackAccessLog")), None),
            VideoInCar::property_response(
                Some(&Value::Int(1)),
                Some(&string("seekableTimeRanges")),
                Some(&loading),
            ),
            VideoInCar::playback_info_response(None, None, None),
            VideoInCar::playback_info_response(Some(&Value::Int(2)), None, Some(&loading)),
            VideoInCar::seek_response(None),
            VideoInCar::playback_state_notification(true, None),
            VideoInCar::error_notification(None, VideoInCar::ERROR_INCOMPATIBLE_ASSET),
        ];
        for reply in replies {
            let encoded = bplist::encode(&Value::Dict(reply.clone())).unwrap();
            let decoded = bplist::decode(&encoded).unwrap();
            assert_eq!(decoded.get("type"), reply.get("type"));
        }
    }

    #[test]
    fn an_item_that_cannot_play_is_reported_as_apple_receivers_do() {
        assert_eq!(
            VideoInCar::error_notification(Some(&string("C6C3")), VideoInCar::ERROR_INCOMPATIBLE_ASSET),
            dict! {
                "type" => "error",
                "error" => dict! { "domain" => "", "code" => -12927i64 },
                "uuid" => "C6C3",
            }
        );
    }

    #[test]
    fn wheel_pause_is_a_playback_state_notification() {
        assert_eq!(
            VideoInCar::playback_state_notification(false, Some(&string("94FF"))),
            dict! { "type" => "playbackState", "name" => "paused" }
        );
        assert_eq!(
            VideoInCar::playback_state_notification(true, Some(&string("94FF"))),
            dict! {
                "type" => "playbackState",
                "name" => "playing",
                "item" => dict! { "uuid" => "94FF" },
            }
        );
    }
}
