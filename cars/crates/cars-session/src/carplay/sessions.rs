// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlaySessions.kt).

use std::sync::Arc;

use cars_airplay::{AirPlaySession, AirPlaySessionListener};
use cars_core::{DiagLevel, diag_level};

use super::control::CarBack;

type Action = Arc<dyn Fn() + Send + Sync>;
type Switch = Arc<dyn Fn() -> bool + Send + Sync>;

/// What the app hears of CarPlay's sessions besides the link (WirelessBootstrap.onLink): their coming and going in
/// the log, DiPlay's own log and transport errors, and `car_button`, CarPlay asking for the car's own screen: the
/// driver tapped the car button on its home screen, or pressed Back with nothing left to go back to there, as a
/// car's Back leaves CarPlay for the car's menu. While `car_button_shown` is false (car.button off) such a request
/// opens nothing; one within 300 ms of a Back (CarBack) opens nothing while `back_leaves` is false (car.button.back
/// off).
pub struct CarPlaySessions {
    car_button: Action,
    car_button_shown: Switch,
    back_leaves: Switch,
}

impl CarPlaySessions {
    /// Back may leave CarPlay for the car's screen.
    pub fn new(car_button: Action, car_button_shown: Switch) -> Self {
        Self {
            car_button,
            car_button_shown,
            back_leaves: Arc::new(|| true),
        }
    }

    pub fn with_back_leaves(self, back_leaves: Switch) -> Self {
        Self { back_leaves, ..self }
    }
}

pub fn car_play_sessions(
    car_button: Action,
    car_button_shown: Switch,
    back_leaves: Switch,
) -> Arc<dyn AirPlaySessionListener> {
    Arc::new(CarPlaySessions::new(car_button, car_button_shown).with_back_leaves(back_leaves))
}

impl AirPlaySessionListener for CarPlaySessions {
    fn wants_trace(&self) -> bool {
        tracing::enabled!(tracing::Level::TRACE)
    }

    fn on_session_active(&self, _session: &Arc<AirPlaySession>) {
        tracing::info!("AirPlay session active");
    }

    fn on_session_ended(&self, _session: &Arc<AirPlaySession>) {
        tracing::info!("AirPlay session ended");
    }

    fn on_host_ui_requested(&self, _session: &Arc<AirPlaySession>) {
        tracing::info!(
            "CarPlay asked for ChairPlay's screen, {}",
            CarBack::since_millis().map_or("no Back yet".to_owned(), |millis| format!(
                "{millis} ms after the last Back"
            ))
        );
        if !(self.car_button_shown)() {
            tracing::info!("car.button is off, so it stays");
        } else if !(self.back_leaves)() && CarBack::just_pressed() {
            tracing::info!("right after Back, and car.button.back is off, so it stays");
        } else {
            (self.car_button)();
        }
    }

    fn on_transport_error(&self, message: &str) {
        tracing::error!("AirPlay transport error: {message}");
    }

    fn on_debug_log(&self, message: &str) {
        match diag_level(message) {
            (DiagLevel::Info, text) => tracing::info!("{text}"),
            (DiagLevel::Debug, text) => tracing::debug!("{text}"),
            (DiagLevel::Trace, text) => tracing::trace!("{text}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use cars_core::time::nano_time;

    use super::super::control::BACK_TEST_LOCK;
    use super::super::link::idle::idle_session;
    use super::*;

    fn counted() -> (Arc<AtomicUsize>, Action) {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        (
            asked,
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn a_request_for_the_cars_screen_reaches_the_app_while_the_button_is_shown() {
        let (asked, car_button) = counted();
        let listener = CarPlaySessions::new(car_button, Arc::new(|| true));

        listener.on_host_ui_requested(&idle_session());

        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn with_the_button_off_the_request_opens_nothing() {
        let (asked, car_button) = counted();
        let listener = CarPlaySessions::new(car_button, Arc::new(|| false));

        listener.on_host_ui_requested(&idle_session());

        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_request_right_after_back_stays_in_carplay_unless_back_may_leave_it() {
        let _serial = BACK_TEST_LOCK.lock();
        let (asked, car_button) = counted();
        CarBack::pressed();

        car_play_sessions(car_button.clone(), Arc::new(|| true), Arc::new(|| false))
            .on_host_ui_requested(&idle_session());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        car_play_sessions(car_button, Arc::new(|| true), Arc::new(|| true)).on_host_ui_requested(&idle_session());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_request_long_after_back_reaches_the_app() {
        let _serial = BACK_TEST_LOCK.lock();
        let (asked, car_button) = counted();
        CarBack::pressed_at(nano_time().saturating_sub(2_000_000_000));

        car_play_sessions(car_button, Arc::new(|| true), Arc::new(|| false)).on_host_ui_requested(&idle_session());

        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
