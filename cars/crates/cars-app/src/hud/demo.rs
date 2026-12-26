// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cars_session::data::bus::PhoneDataBus;
use cars_session::data::types::{DistanceUnits, Maneuver, ManeuverType, RouteGuidance, RouteGuidanceState};

const STEP: Duration = Duration::from_millis(2500);
const TICK: Duration = Duration::from_millis(100);

const STEPS: [(ManeuverType, &str, DistanceUnits, &str); 7] = [
    (ManeuverType::RightTurn, "400", DistanceUnits::Feet, "Market Street"),
    (ManeuverType::LeftTurn, "0.3", DistanceUnits::Miles, "Castro Street"),
    (ManeuverType::KeepRight, "1.2", DistanceUnits::Miles, "US-101 S"),
    (
        ManeuverType::RoundaboutExit2,
        "250",
        DistanceUnits::Meters,
        "Ocean Avenue",
    ),
    (ManeuverType::UTurn, "150", DistanceUnits::Meters, "El Camino Real"),
    (
        ManeuverType::StraightAhead,
        "2.5",
        DistanceUnits::Kilometers,
        "Page Mill Road",
    ),
    (ManeuverType::ArriveAtDestination, "50", DistanceUnits::Meters, "Home"),
];

/// A made-up route on `bus` for `cars --demo`: each maneuver for a few seconds, then a spell without a route.
pub fn play(bus: Arc<PhoneDataBus>, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new().name("demo-route".to_owned()).spawn(move || {
        for step in (0..=STEPS.len()).cycle() {
            bus.route(Some(route(step)));
            for _ in 0..STEP.as_millis() / TICK.as_millis() {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(TICK);
            }
        }
    })
}

fn route(step: usize) -> RouteGuidance {
    let Some(&(kind, distance, units, road)) = STEPS.get(step) else {
        return RouteGuidance {
            state: Some(RouteGuidanceState::NoRouteSet),
            ..RouteGuidance::default()
        };
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let left = (STEPS.len() - step) as u32;
    RouteGuidance {
        state: Some(RouteGuidanceState::RouteSet),
        current_road: Some("Mission Street".to_owned()),
        destination: Some("Home".to_owned()),
        arrival_epoch_seconds: Some(now + u64::from(left) * 240),
        remaining_seconds: Some(u64::from(left) * 240),
        remaining_meters: Some(left * 1_600),
        distance_to_maneuver_text: Some(distance.to_owned()),
        distance_to_maneuver_units: Some(units),
        source_name: Some("cars demo".to_owned()),
        next_maneuver: Some(Maneuver {
            type_code: Some(kind.code()),
            after_road: Some(road.to_owned()),
            ..Maneuver::new(step as u16)
        }),
        ..RouteGuidance::default()
    }
}
