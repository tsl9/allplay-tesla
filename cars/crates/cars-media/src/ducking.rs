// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/MediaDucking.kt).

use cars_core::{Diag, no_diag};
use cars_plist::{Dict, Value};
use parking_lot::Mutex;

use crate::volume::scale_sample;

/// Hears the iPhone's duckAudio (true) and unduckAudio (false), which bracket each navigation prompt, with the
/// command's params. DiPlay 0.2.22's MediaSink.onAudioDuck carries only a Boolean, losing the iPhone's volume and ramp
/// duration. Keep this adapter until upstream carries those parameters too.
pub trait AudioDuckSink: Send + Sync {
    fn on_audio_duck(&self, ducked: bool, params: &Dict);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DuckSetting {
    pub level: f32,
    pub i_phone_first: bool,
}

impl Default for DuckSetting {
    fn default() -> Self {
        Self {
            level: MediaDucking::default_level(),
            i_phone_first: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DuckRequest {
    pub level: f32,
    pub ramp_millis: i64,
}

const VOLUME_PARAM: &str = "volume";
const DURATION_PARAM: &str = "durationMs";

fn number(params: &Dict, key: &str) -> Option<f64> {
    match params.get(key)? {
        Value::Int(value) => Some(*value as f64),
        Value::UInt(value) => Some(*value as f64),
        Value::Real(value) => Some(*value),
        _ => None,
    }
}

/// The params of duckAudio or unduckAudio: the ramp's length (durationMs) and, for a duck, the level to lower the
/// music to (volume, in decibels: an iPhone sends -13.98, a fifth of the volume, and 0 with its unduck). The level is
/// `setting`'s unless it lets the iPhone's win and one came. A missing or nonsensical value takes the default, and a
/// ramp is kept between `MediaDucking::MIN_RAMP_MILLIS` and `MediaDucking::MAX_RAMP_MILLIS`.
pub fn duck_request(params: &Dict, setting: &DuckSetting) -> DuckRequest {
    let sent = number(params, VOLUME_PARAM)
        .filter(|value| value.is_finite() && *value <= 0.0)
        .map(decibel_gain);
    let level = sent.filter(|_| setting.i_phone_first).unwrap_or(setting.level);
    let ramp_millis = number(params, DURATION_PARAM)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| (value as i64).clamp(MediaDucking::MIN_RAMP_MILLIS, MediaDucking::MAX_RAMP_MILLIS))
        .unwrap_or(MediaDucking::DEFAULT_RAMP_MILLIS);
    DuckRequest { level, ramp_millis }
}

pub fn decibel_gain(decibels: f64) -> f32 {
    10.0_f64.powf(decibels / 20.0) as f32
}

/// `scale_samples` with a gain going straight from `start_gain` at the first frame towards `end_gain` at the next
/// block's first, so a ramp has no steps at block edges.
pub fn ramp_samples(pcm: &mut [i16], channels: u16, start_gain: f32, end_gain: f32) {
    if start_gain == end_gain {
        return crate::volume::scale_samples(pcm, start_gain);
    }
    let channels = usize::from(channels).max(1);
    let frames = pcm.len() / channels;
    for (frame, samples) in pcm.chunks_exact_mut(channels).enumerate() {
        let gain = start_gain + (end_gain - start_gain) * frame as f32 / frames as f32;
        for sample in samples {
            *sample = scale_sample(*sample, gain);
        }
    }
}

const NO_DEADLINE: i64 = i64::MIN;

struct DuckState {
    from: f32,
    to: f32,
    ramp_start_ns: i64,
    ramp_ns: i64,
    deadline_ns: i64,
}

impl DuckState {
    fn duck(&mut self, level: f32, ramp_ns: i64, now_ns: i64) {
        self.ramp_to(level, ramp_ns, now_ns);
        self.deadline_ns = now_ns.wrapping_add(MediaDucking::TIMEOUT_NS);
    }

    fn unduck(&mut self, ramp_ns: i64, now_ns: i64) {
        self.ramp_to(1.0, ramp_ns, now_ns);
        self.deadline_ns = NO_DEADLINE;
    }

    fn ramp_to(&mut self, target: f32, duration_ns: i64, now_ns: i64) {
        self.from = self.value_at(now_ns);
        self.to = target;
        self.ramp_start_ns = now_ns;
        self.ramp_ns = duration_ns;
    }

    fn value_at(&self, now_ns: i64) -> f32 {
        let elapsed = now_ns.wrapping_sub(self.ramp_start_ns);
        if elapsed <= 0 {
            self.from
        } else if elapsed >= self.ramp_ns {
            self.to
        } else {
            self.from + (self.to - self.from) * elapsed as f32 / self.ramp_ns as f32
        }
    }
}

/// A duck that no unduck ends ramps back after `TIMEOUT_NS` from the last duck, as DiPlay's navigation focus gives up on
/// a missing unduckAudio.
pub struct MediaDucking {
    log: Diag,
    state: Mutex<DuckState>,
}

impl MediaDucking {
    /// Apple's own -14 dB, as an iPhone sends it: the music stays audible under the prompt without covering it.
    pub const DEFAULT_DECIBELS: i32 = -14;
    pub const DEFAULT_RAMP_MILLIS: i64 = 250;
    pub const MIN_RAMP_MILLIS: i64 = 20;
    pub const MAX_RAMP_MILLIS: i64 = 2_000;
    pub const TIMEOUT_NS: i64 = 30_000_000_000;

    pub fn default_level() -> f32 {
        decibel_gain(f64::from(Self::DEFAULT_DECIBELS))
    }

    pub fn new(log: Diag) -> Self {
        Self {
            log,
            state: Mutex::new(DuckState {
                from: 1.0,
                to: 1.0,
                ramp_start_ns: 0,
                ramp_ns: 0,
                deadline_ns: NO_DEADLINE,
            }),
        }
    }

    pub fn ducked(&self) -> bool {
        self.state.lock().to < 1.0
    }

    pub fn duck(&self, level: f32, ramp_ns: i64, now_ns: i64) {
        self.state.lock().duck(level, ramp_ns, now_ns);
    }

    pub fn unduck(&self, ramp_ns: i64, now_ns: i64) {
        self.state.lock().unduck(ramp_ns, now_ns);
    }

    pub fn reset(&self) -> bool {
        let mut state = self.state.lock();
        let was = state.to < 1.0;
        state.from = 1.0;
        state.to = 1.0;
        state.deadline_ns = NO_DEADLINE;
        was
    }

    /// The gain at `now_ns`; a writer reads it for both ends of a block, so `now_ns` can lie a block ahead.
    pub fn gain(&self, now_ns: i64) -> f32 {
        let mut state = self.state.lock();
        if state.deadline_ns != NO_DEADLINE && now_ns >= state.deadline_ns {
            let deadline = state.deadline_ns;
            (self.log)(&format!(
                "audio media: no unduckAudio {} s after duckAudio; back to full volume",
                Self::TIMEOUT_NS / 1_000_000_000
            ));
            state.unduck(Self::DEFAULT_RAMP_MILLIS * 1_000_000, deadline);
        }
        state.value_at(now_ns)
    }
}

impl Default for MediaDucking {
    fn default() -> Self {
        Self::new(no_diag())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const I_PHONE_FIRST: DuckSetting = DuckSetting {
        level: 0.199_526_23,
        i_phone_first: true,
    };

    fn ms(millis: i64) -> i64 {
        millis * 1_000_000
    }

    fn params(entries: &[(&str, Value)]) -> Dict {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    fn near(actual: f32, expected: f32, tolerance: f32) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{actual} is not within {tolerance} of {expected}"
        );
    }

    struct Fixture {
        logs: Arc<Mutex<Vec<String>>>,
        ducking: MediaDucking,
    }

    fn fixture() -> Fixture {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let ducking = MediaDucking::new(Arc::new(move |line: &str| sink.lock().push(line.to_owned())));
        Fixture { logs, ducking }
    }

    #[test]
    fn duck_audios_level_in_decibels_and_its_ramp_are_read_from_its_params() {
        let request = duck_request(
            &params(&[
                ("volume", Value::Real(-13.979399681091309)),
                ("durationMs", Value::Real(500.0)),
            ]),
            &I_PHONE_FIRST,
        );
        near(request.level, 0.2, 1e-6);
        assert_eq!(request.ramp_millis, 500);
        let float = duck_request(
            &params(&[
                ("volume", Value::Real(f64::from(-6.0206_f32))),
                ("durationMs", Value::Int(300)),
            ]),
            &I_PHONE_FIRST,
        );
        near(float.level, 0.5, 1e-4);
        assert_eq!(
            duck_request(
                &params(&[("volume", Value::Int(0)), ("durationMs", Value::Int(1000))]),
                &I_PHONE_FIRST
            ),
            DuckRequest {
                level: 1.0,
                ramp_millis: 1000
            }
        );
    }

    #[test]
    fn the_level_set_wins_over_the_iphones_unless_the_iphone_is_let_first() {
        let sent = params(&[("volume", Value::Real(-20.0)), ("durationMs", Value::Int(400))]);
        let set_first = DuckSetting {
            level: 0.5,
            i_phone_first: false,
        };
        assert_eq!(
            duck_request(&sent, &set_first),
            DuckRequest {
                level: 0.5,
                ramp_millis: 400
            }
        );
        let phone_first = DuckSetting {
            level: 0.5,
            i_phone_first: true,
        };
        let request = duck_request(&sent, &phone_first);
        near(request.level, 0.1, 1e-6);
        assert_eq!(request.ramp_millis, 400);
        assert_eq!(
            duck_request(&params(&[("durationMs", Value::Int(400))]), &phone_first),
            DuckRequest {
                level: 0.5,
                ramp_millis: 400
            }
        );
    }

    #[test]
    fn the_default_level_is_apples() {
        near(MediaDucking::default_level(), 0.1995, 1e-4);
        near(decibel_gain(-6.0206), 0.5, 1e-4);
        assert_eq!(decibel_gain(0.0), 1.0);
    }

    #[test]
    fn missing_params_take_the_defaults() {
        let level = MediaDucking::default_level();
        let setting = DuckSetting::default();
        assert_eq!(
            duck_request(&Dict::new(), &setting),
            DuckRequest {
                level,
                ramp_millis: MediaDucking::DEFAULT_RAMP_MILLIS
            }
        );
        assert_eq!(
            duck_request(&params(&[("durationMs", Value::Int(400))]), &setting),
            DuckRequest {
                level,
                ramp_millis: 400
            }
        );
        let request = duck_request(&params(&[("volume", Value::Real(-20.0))]), &setting);
        near(request.level, 0.1, 1e-6);
        assert_eq!(request.ramp_millis, MediaDucking::DEFAULT_RAMP_MILLIS);
    }

    #[test]
    fn nonsensical_params_take_the_defaults_or_the_nearest_sane_value() {
        let setting = DuckSetting::default();
        let level = MediaDucking::default_level();
        let ramp = MediaDucking::DEFAULT_RAMP_MILLIS;
        let level_of = |value: Value| duck_request(&params(&[("volume", value)]), &setting).level;
        let ramp_of = |value: Value| duck_request(&params(&[("durationMs", value)]), &setting).ramp_millis;
        assert_eq!(level_of(Value::Real(1.5)), level);
        assert_eq!(level_of(Value::Real(f64::NEG_INFINITY)), level);
        assert_eq!(level_of(Value::Real(f64::NAN)), level);
        assert_eq!(level_of(Value::String("0.2".to_owned())), level);
        assert_eq!(ramp_of(Value::Int(-5)), ramp);
        assert_eq!(ramp_of(Value::Real(f64::INFINITY)), ramp);
        assert_eq!(ramp_of(Value::Bool(true)), ramp);
        assert_eq!(ramp_of(Value::Int(0)), MediaDucking::MIN_RAMP_MILLIS);
        assert_eq!(ramp_of(Value::Int(60_000)), MediaDucking::MAX_RAMP_MILLIS);
    }

    #[test]
    fn at_rest_the_media_plays_at_full_volume() {
        let Fixture { ducking, .. } = fixture();
        assert_eq!(ducking.gain(0), 1.0);
        assert_eq!(ducking.gain(ms(60_000)), 1.0);
    }

    #[test]
    fn a_duck_ramps_straight_down_to_its_level() {
        let Fixture { ducking, .. } = fixture();
        ducking.duck(0.3, ms(200), 0);

        near(ducking.gain(0), 1.0, 0.001);
        near(ducking.gain(ms(100)), 0.65, 0.001);
        near(ducking.gain(ms(200)), 0.3, 0.001);
        near(ducking.gain(ms(5_000)), 0.3, 0.001);
    }

    #[test]
    fn an_unduck_ramps_back_to_full_volume() {
        let Fixture { ducking, .. } = fixture();
        ducking.duck(0.3, ms(200), 0);

        ducking.unduck(ms(100), ms(1_000));

        near(ducking.gain(ms(1_000)), 0.3, 0.001);
        near(ducking.gain(ms(1_050)), 0.65, 0.001);
        assert_eq!(ducking.gain(ms(1_100)), 1.0);
        assert_eq!(ducking.gain(ms(60_000)), 1.0);
    }

    #[test]
    fn a_command_half_way_through_a_ramp_starts_from_where_the_ramp_is() {
        let Fixture { ducking, .. } = fixture();
        ducking.duck(0.2, ms(200), 0);
        ducking.unduck(ms(200), ms(100));

        near(ducking.gain(ms(100)), 0.6, 0.001);
        near(ducking.gain(ms(200)), 0.8, 0.001);
        ducking.duck(0.2, ms(200), ms(200));
        near(ducking.gain(ms(300)), 0.5, 0.001);
        near(ducking.gain(ms(400)), 0.2, 0.001);
    }

    #[test]
    fn a_duck_without_an_unduck_ends_after_the_timeout() {
        let Fixture { logs, ducking } = fixture();
        ducking.duck(0.3, ms(200), 0);

        near(ducking.gain(MediaDucking::TIMEOUT_NS - 1), 0.3, 0.001);
        assert!(logs.lock().iter().all(|line| !line.contains("unduckAudio")));
        assert_eq!(
            ducking.gain(MediaDucking::TIMEOUT_NS + ms(MediaDucking::DEFAULT_RAMP_MILLIS)),
            1.0
        );
        assert_eq!(
            logs.lock()
                .iter()
                .filter(|line| line.contains("no unduckAudio"))
                .count(),
            1
        );
        assert!(!ducking.ducked());
    }

    #[test]
    fn the_timeout_counts_from_the_last_duck() {
        let Fixture { ducking, .. } = fixture();
        ducking.duck(0.3, ms(200), 0);
        ducking.duck(0.3, ms(200), ms(20_000));

        near(ducking.gain(MediaDucking::TIMEOUT_NS + ms(5_000)), 0.3, 0.001);
        assert_eq!(ducking.gain(ms(20_000) + MediaDucking::TIMEOUT_NS + ms(1_000)), 1.0);
    }

    #[test]
    fn the_timeout_ramps_up_from_the_ducks_level() {
        let Fixture { ducking, .. } = fixture();
        ducking.duck(0.3, ms(200), 0);
        let half = MediaDucking::TIMEOUT_NS + ms(MediaDucking::DEFAULT_RAMP_MILLIS) / 2;

        near(ducking.gain(half), 0.65, 0.001);
        near(ducking.gain(MediaDucking::TIMEOUT_NS), 0.3, 0.001);
    }

    #[test]
    fn a_reset_brings_full_volume_back_at_once_and_says_whether_it_was_ducked() {
        let Fixture { ducking, .. } = fixture();
        assert!(!ducking.reset());
        ducking.duck(0.3, ms(200), 0);
        assert!(ducking.ducked());

        assert!(ducking.reset());

        assert_eq!(ducking.gain(ms(100)), 1.0);
        assert!(!ducking.ducked());
        assert!(!ducking.reset());
    }

    #[test]
    fn a_reset_cuts_an_unduck_ramp_short() {
        let Fixture { ducking, .. } = fixture();
        ducking.duck(0.3, ms(200), 0);
        ducking.unduck(ms(200), ms(1_000));

        assert!(!ducking.reset(), "the duck is no longer in force");
        assert_eq!(ducking.gain(ms(1_050)), 1.0);
    }

    #[test]
    fn a_ramp_across_a_block_changes_the_gain_frame_by_frame() {
        let mut pcm = [0x1000_i16; 8];

        ramp_samples(&mut pcm, 2, 1.0, 0.0);

        assert_eq!(pcm, [0x1000, 0x1000, 0x0c00, 0x0c00, 0x0800, 0x0800, 0x0400, 0x0400]);
    }

    #[test]
    fn a_ramp_with_one_gain_scales_as_a_plain_gain_does() {
        let mut pcm = [0x1000_i16, -0x1000];

        ramp_samples(&mut pcm, 1, 0.5, 0.5);

        assert_eq!(pcm, [0x0800, -0x0800]);
    }
}
