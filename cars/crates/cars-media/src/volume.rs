// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/Volume.kt, io/github/numberonebot/chairplay/media/Fade.kt, io/github/numberonebot/chairplay/media/AudioGains.kt).

use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Instant;

use parking_lot::Mutex;

pub struct Volume {
    state: Mutex<VolumeState>,
    on_change: Mutex<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Clone, Copy)]
struct VolumeState {
    level: i32,
    muted: bool,
}

impl Volume {
    pub const MAX: i32 = 100;
    pub const STEP: i32 = 5;

    pub fn new(level: i32, muted: bool) -> Self {
        Self {
            state: Mutex::new(VolumeState {
                level: level.clamp(0, Self::MAX),
                muted,
            }),
            on_change: Mutex::new(Arc::new(|| {})),
        }
    }

    pub fn level(&self) -> i32 {
        self.state.lock().level
    }

    pub fn muted(&self) -> bool {
        self.state.lock().muted
    }

    pub fn set_on_change(&self, on_change: Arc<dyn Fn() + Send + Sync>) {
        *self.on_change.lock() = on_change;
    }

    pub fn gain(&self) -> f32 {
        let state = *self.state.lock();
        if state.muted {
            0.0
        } else {
            let unit = state.level as f32 / Self::MAX as f32;
            unit * unit
        }
    }

    pub fn change(&self, steps: i32) {
        {
            let mut state = self.state.lock();
            state.level = state
                .level
                .saturating_add(steps.saturating_mul(Self::STEP))
                .clamp(0, Self::MAX);
            state.muted = false;
        }
        self.notify();
    }

    pub fn set(&self, level: i32) {
        {
            let mut state = self.state.lock();
            state.level = level.clamp(0, Self::MAX);
            state.muted = false;
        }
        self.notify();
    }

    pub fn toggle_mute(&self) {
        {
            let mut state = self.state.lock();
            state.muted = !state.muted;
        }
        self.notify();
    }

    fn notify(&self) {
        let on_change = self.on_change.lock().clone();
        on_change();
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self::new(Self::MAX, false)
    }
}

pub struct Fade<T> {
    millis: i64,
    now: Box<dyn Fn() -> i64 + Send>,
    shown: T,
    brightness: f32,
    target: T,
    last: i64,
}

static NANO_ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);

pub fn nano_time() -> i64 {
    i64::try_from(NANO_ORIGIN.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

impl<T: Clone + PartialEq> Fade<T> {
    pub const FADE_MILLIS: i64 = 150;

    pub fn new(initial: T) -> Self {
        Self::with_clock(initial, Self::FADE_MILLIS, Box::new(nano_time))
    }

    pub fn with_clock(initial: T, millis: i64, now: Box<dyn Fn() -> i64 + Send>) -> Self {
        let last = now();
        Self {
            millis,
            now,
            shown: initial.clone(),
            brightness: 1.0,
            target: initial,
            last,
        }
    }

    pub fn shown(&self) -> &T {
        &self.shown
    }

    pub fn brightness(&self) -> f32 {
        self.brightness
    }

    pub fn moving(&self) -> bool {
        self.brightness < 1.0 || self.target != self.shown
    }

    /// `may_rise` false keeps new content on black, as the iPhone's picture of another view is not in yet.
    pub fn update(&mut self, target: T, may_rise: bool) {
        let time = (self.now)();
        let step = ((time - self.last).max(0) as f64 / (self.millis as f64 * 1_000_000.0)) as f32;
        self.last = time;
        self.target = target;
        if self.target != self.shown {
            self.brightness -= step;
            if self.brightness <= 0.0 {
                self.brightness = 0.0;
                self.shown = self.target.clone();
            }
        } else if may_rise || self.brightness > 0.0 {
            self.brightness = (self.brightness + step).min(1.0);
        }
    }
}

pub const NO_FADE: i64 = i64::MIN;

pub fn fade_gain(start_ns: i64, now_ns: i64, duration_ns: i64) -> f32 {
    if start_ns == NO_FADE {
        return 1.0;
    }
    let elapsed = now_ns.wrapping_sub(start_ns);
    if elapsed <= 0 {
        1.0
    } else if elapsed >= duration_ns {
        0.0
    } else {
        1.0 - elapsed as f32 / duration_ns as f32
    }
}

/// How a music stream starts: `silence_millis` of silence, then a straight rise to full over `fade_millis`. The
/// iPhone's first second or two of music after a connection come in bursts, and the line runs dry in them; this hides
/// that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartFade {
    pub silence_millis: i64,
    pub fade_millis: i64,
}

impl StartFade {
    pub const NONE: StartFade = StartFade {
        silence_millis: 0,
        fade_millis: 0,
    };

    pub const fn new(silence_millis: i64, fade_millis: i64) -> Self {
        Self {
            silence_millis,
            fade_millis,
        }
    }

    pub fn gain(&self, elapsed_ns: i64) -> f32 {
        let into_fade = elapsed_ns.wrapping_sub(self.silence_millis.wrapping_mul(1_000_000));
        if into_fade < 0 {
            return 0.0;
        }
        if self.fade_millis <= 0 {
            return 1.0;
        }
        (into_fade as f32 / self.fade_millis.wrapping_mul(1_000_000) as f32).min(1.0)
    }
}

pub fn scale_samples(pcm: &mut [i16], gain: f32) {
    for sample in pcm {
        *sample = scale_sample(*sample, gain);
    }
}

pub fn scale_sample(sample: i16, gain: f32) -> i16 {
    (f32::from(sample) * gain) as i32 as i16
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::*;

    #[test]
    fn the_volume_steps_by_five_between_0_and_100() {
        let volume = Volume::new(50, false);
        volume.change(1);
        assert_eq!(volume.level(), 55);
        volume.change(-3);
        assert_eq!(volume.level(), 40);
        volume.change(-20);
        assert_eq!(volume.level(), 0);
        volume.change(30);
        assert_eq!(volume.level(), 100);
    }

    #[test]
    fn the_gain_is_the_level_squared() {
        assert_eq!(Volume::new(100, false).gain(), 1.0);
        assert!((Volume::new(50, false).gain() - 0.25).abs() < 0.0001);
        assert_eq!(Volume::new(0, false).gain(), 0.0);
    }

    #[test]
    fn mute_silences_without_losing_the_level_and_a_step_unmutes() {
        let volume = Volume::new(60, false);
        volume.toggle_mute();
        assert!(volume.muted());
        assert_eq!(volume.gain(), 0.0);
        assert_eq!(volume.level(), 60);
        volume.toggle_mute();
        assert!(!volume.muted());
        assert!((volume.gain() - 0.36).abs() < 0.0001);

        volume.toggle_mute();
        volume.change(1);
        assert!(!volume.muted());
        assert_eq!(volume.level(), 65);
    }

    #[test]
    fn every_change_is_reported() {
        let volume = Arc::new(Volume::new(50, false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (watched, record) = (volume.clone(), seen.clone());
        volume.set_on_change(Arc::new(move || record.lock().push((watched.level(), watched.muted()))));
        volume.change(1);
        volume.toggle_mute();
        assert_eq!(*seen.lock(), vec![(55, false), (55, true)]);
    }

    #[test]
    fn a_level_from_outside_is_kept_within_0_and_100() {
        assert_eq!(Volume::new(140, false).level(), 100);
        assert_eq!(Volume::new(-5, false).level(), 0);
    }

    #[test]
    fn the_slider_sets_the_level_and_unmutes() {
        let volume = Volume::new(50, true);
        let changes = Arc::new(AtomicI64::new(0));
        let counted = changes.clone();
        volume.set_on_change(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));

        volume.set(37);

        assert_eq!((volume.level(), volume.muted()), (37, false));
        assert_eq!(changes.load(Ordering::SeqCst), 1);
        volume.set(140);
        assert_eq!(volume.level(), 100);
    }

    struct FadeFixture {
        nanos: Arc<AtomicI64>,
        fade: Fade<bool>,
    }

    impl FadeFixture {
        fn new() -> Self {
            let nanos = Arc::new(AtomicI64::new(0));
            let clock = nanos.clone();
            let fade = Fade::with_clock(false, 150, Box::new(move || clock.load(Ordering::SeqCst)));
            Self { nanos, fade }
        }

        fn advance(&self, millis: i64) {
            self.nanos.fetch_add(millis * 1_000_000, Ordering::SeqCst);
        }

        fn after(&mut self, millis: i64, target: bool) {
            self.advance(millis);
            self.fade.update(target, true);
        }
    }

    fn near(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 0.01, "{actual} is not near {expected}");
    }

    #[test]
    fn at_rest_it_shows_its_content_at_full_brightness() {
        let mut fixture = FadeFixture::new();
        fixture.fade.update(false, true);

        assert!(!*fixture.fade.shown());
        assert_eq!(fixture.fade.brightness(), 1.0);
        assert!(!fixture.fade.moving());
    }

    #[test]
    fn a_change_dims_the_old_content_to_black_swaps_and_brings_the_new_one_up() {
        let mut fixture = FadeFixture::new();
        fixture.fade.update(true, true);
        assert!(fixture.fade.moving());

        fixture.after(75, true);
        assert!(!*fixture.fade.shown(), "the old content until black");
        near(fixture.fade.brightness(), 0.5);

        fixture.after(75, true);
        assert!(*fixture.fade.shown());
        near(fixture.fade.brightness(), 0.0);

        fixture.after(75, true);
        near(fixture.fade.brightness(), 0.5);
        fixture.after(75, true);
        assert_eq!(fixture.fade.brightness(), 1.0);
        assert!(!fixture.fade.moving());
    }

    #[test]
    fn a_change_taken_back_half_way_brings_the_old_content_back_up() {
        let mut fixture = FadeFixture::new();
        fixture.fade.update(true, true);
        fixture.after(75, true);

        fixture.after(30, false);

        assert!(!*fixture.fade.shown());
        near(fixture.fade.brightness(), 0.7);
        fixture.after(45, false);
        assert_eq!(fixture.fade.brightness(), 1.0);
        assert!(!fixture.fade.moving());
    }

    #[test]
    fn new_content_waits_on_black_until_it_may_rise() {
        let mut fixture = FadeFixture::new();
        fixture.fade.update(true, true);
        fixture.after(150, true);
        assert!(*fixture.fade.shown());

        fixture.advance(500);
        fixture.fade.update(true, false);
        assert_eq!(fixture.fade.brightness(), 0.0);
        assert!(fixture.fade.moving());

        fixture.advance(75);
        fixture.fade.update(true, true);
        near(fixture.fade.brightness(), 0.5);
        fixture.advance(30);
        fixture.fade.update(true, false);
        near(fixture.fade.brightness(), 0.7);
    }

    #[test]
    fn any_change_of_the_wanted_content_goes_through_black() {
        let nanos = Arc::new(AtomicI64::new(0));
        let clock = nanos.clone();
        let mut views = Fade::with_clock("map", 150, Box::new(move || clock.load(Ordering::SeqCst)));
        views.update("card", true);
        nanos.fetch_add(150_000_000, Ordering::SeqCst);
        views.update("card", true);

        assert_eq!(*views.shown(), "card");
        assert_eq!(views.brightness(), 0.0);
    }

    #[test]
    fn a_long_gap_between_passes_ends_the_step_it_was_in() {
        let mut fixture = FadeFixture::new();
        fixture.fade.update(true, true);

        fixture.after(1000, true);

        assert!(*fixture.fade.shown());
        assert_eq!(fixture.fade.brightness(), 0.0);
    }

    #[test]
    fn a_fade_out_is_full_until_it_starts_and_silent_once_over() {
        assert_eq!(fade_gain(NO_FADE, 5, 10), 1.0);
        assert_eq!(fade_gain(100, 90, 10), 1.0);
        assert_eq!(fade_gain(100, 105, 10), 0.5);
        assert_eq!(fade_gain(100, 110, 10), 0.0);
    }

    #[test]
    fn a_start_fade_is_silent_then_rises() {
        let start = StartFade::new(2000, 800);
        assert_eq!(start.gain(1_999_000_000), 0.0);
        assert_eq!(start.gain(2_400_000_000), 0.5);
        assert_eq!(start.gain(9_000_000_000), 1.0);
        assert_eq!(StartFade::NONE.gain(0), 1.0);
    }
}
