// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/hud/HudState.kt).

use cars_session::data::types::{DistanceUnits, PhoneDataSnapshot, RouteGuidanceState};

const MAX_TEXT: usize = 256;

/// Apple Maps starts a route away from it with ProceedToRoute where Google Maps sends RouteSet, and Locating comes
/// mid-route while the position is found again.
const GUIDING: [RouteGuidanceState; 4] = [
    RouteGuidanceState::RouteSet,
    RouteGuidanceState::Rerouting,
    RouteGuidanceState::ProceedToRoute,
    RouteGuidanceState::Locating,
];

/// What the HUD shows, as ready text: both parts are None while the iPhone does not guide.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudState {
    pub maneuver: Option<HudManeuver>,
    pub arrival: Option<HudArrival>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudManeuver {
    /// Apple's RouteGuidanceManeuverType, for the arrow.
    pub type_code: Option<u8>,
    pub distance: Option<String>,
    pub road: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HudArrival {
    pub time: Option<String>,
    pub remaining: Option<String>,
    pub destination: Option<String>,
}

impl HudArrival {
    pub fn line(&self) -> Option<String> {
        let parts: Vec<String> = [
            self.time.as_ref().map(|time| format!("Arrival {time}")),
            self.remaining.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join("  ·  "))
    }
}

/// The HUD for `snapshot`, with `utc_offset` giving the local zone's offset in seconds at a Unix time.
pub fn hud_state(snapshot: &PhoneDataSnapshot, utc_offset: impl Fn(u64) -> i64) -> HudState {
    let Some(route) = snapshot
        .route
        .as_ref()
        .filter(|route| route.state.is_some_and(|state| GUIDING.contains(&state)))
    else {
        return HudState::default();
    };
    let next = route.next_maneuver.as_ref();
    let maneuver = HudManeuver {
        type_code: next.and_then(|next| next.type_code),
        distance: distance(
            route.distance_to_maneuver_text.as_deref(),
            route.distance_to_maneuver_units,
            route.distance_to_maneuver_meters,
        ),
        road: clip(next.and_then(|next| next.after_road.as_deref())).or_else(|| clip(route.current_road.as_deref())),
        description: clip(next.and_then(|next| next.description.as_deref())),
    };
    let remaining: Vec<String> = [
        route.remaining_seconds.map(duration),
        distance(
            route.remaining_text.as_deref(),
            route.remaining_units,
            route.remaining_meters,
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    let arrival = HudArrival {
        time: route
            .arrival_epoch_seconds
            .map(|seconds| clock(seconds, utc_offset(seconds))),
        remaining: (!remaining.is_empty()).then(|| remaining.join(" · ")),
        destination: clip(route.destination.as_deref()),
    };
    HudState {
        maneuver: Some(maneuver),
        arrival: Some(arrival),
    }
}

fn clip(text: Option<&str>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
        .map(|text| text.chars().take(MAX_TEXT).collect())
}

/// The iPhone's own distance text with a short unit, or the metres counted out when it sent no text.
pub fn distance(text: Option<&str>, units: Option<DistanceUnits>, meters: Option<u32>) -> Option<String> {
    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
        return Some(match units {
            Some(units) => format!("{text} {}", unit(units)),
            None => text.to_owned(),
        });
    }
    let meters = meters?;
    Some(if meters >= 1_000 {
        let tenths = (meters + 50) / 100;
        format!("{}.{} km", tenths / 10, tenths % 10)
    } else {
        format!("{meters} m")
    })
}

fn unit(units: DistanceUnits) -> &'static str {
    match units {
        DistanceUnits::Kilometers => "km",
        DistanceUnits::Meters => "m",
        DistanceUnits::Miles => "mi",
        DistanceUnits::Yards => "yd",
        DistanceUnits::Feet => "ft",
    }
}

pub fn duration(seconds: u64) -> String {
    let minutes = seconds.saturating_add(30) / 60;
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    }
}

fn clock(epoch_seconds: u64, utc_offset: i64) -> String {
    let local = i64::try_from(epoch_seconds)
        .unwrap_or(i64::MAX)
        .saturating_add(utc_offset);
    let minute_of_day = local.rem_euclid(86_400) / 60;
    format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "tm_gmtoff is a c_long, 32 bits on some targets"
)]
pub fn local_utc_offset(epoch_seconds: u64) -> i64 {
    let Ok(time) = libc::time_t::try_from(epoch_seconds) else {
        return 0;
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return 0;
    }
    i64::from(tm.tm_gmtoff)
}

#[cfg(not(unix))]
pub fn local_utc_offset(_epoch_seconds: u64) -> i64 {
    0
}

#[cfg(test)]
mod tests {
    use cars_session::data::types::{Maneuver, RouteGuidance};

    use super::*;

    const UTC_PLUS_3: fn(u64) -> i64 = |_| 3 * 3600;

    fn route() -> RouteGuidance {
        RouteGuidance {
            state: Some(RouteGuidanceState::RouteSet),
            current_road: Some("вул. Хрещатик".to_owned()),
            destination: Some("Олімпійський".to_owned()),
            arrival_epoch_seconds: Some(1_792_622_969),
            remaining_seconds: Some(1_320),
            remaining_text: Some("15".to_owned()),
            remaining_units: Some(DistanceUnits::Kilometers),
            distance_to_maneuver_text: Some("150".to_owned()),
            distance_to_maneuver_units: Some(DistanceUnits::Meters),
            next_maneuver: Some(Maneuver {
                type_code: Some(2),
                description: Some("вул. Липська".to_owned()),
                after_road: Some("вул. Липська".to_owned()),
                ..Maneuver::new(1)
            }),
            ..RouteGuidance::default()
        }
    }

    fn hud(route: RouteGuidance) -> HudState {
        hud_state(
            &PhoneDataSnapshot {
                route: Some(route),
                ..PhoneDataSnapshot::default()
            },
            UTC_PLUS_3,
        )
    }

    #[test]
    fn a_route_shows_the_next_maneuver_and_the_arrival() {
        let state = hud(route());

        let maneuver = state.maneuver.unwrap();
        assert_eq!(Some("вул. Липська"), maneuver.road.as_deref());
        assert_eq!(Some(2), maneuver.type_code);
        assert_eq!(Some("150 m"), maneuver.distance.as_deref());
        let arrival = state.arrival.unwrap();
        assert_eq!(Some("01:49"), arrival.time.as_deref());
        assert_eq!(Some("22 min · 15 km"), arrival.remaining.as_deref());
        assert_eq!(Some("Олімпійський"), arrival.destination.as_deref());
        assert_eq!(Some("Arrival 01:49  ·  22 min · 15 km"), arrival.line().as_deref());
    }

    #[test]
    fn guidance_toward_the_route_counts_as_guidance() {
        for state in [
            RouteGuidanceState::ProceedToRoute,
            RouteGuidanceState::Locating,
            RouteGuidanceState::Rerouting,
        ] {
            let guided = hud(RouteGuidance {
                state: Some(state),
                ..route()
            });
            assert!(guided.maneuver.is_some(), "{state}");
        }
        for state in [
            RouteGuidanceState::Loading,
            RouteGuidanceState::Arrived,
            RouteGuidanceState::NoRouteSet,
        ] {
            let ended = hud(RouteGuidance {
                state: Some(state),
                ..route()
            });
            assert_eq!(HudState::default(), ended, "{state}");
        }
    }

    #[test]
    fn an_empty_snapshot_shows_nothing() {
        assert_eq!(
            HudState::default(),
            hud_state(&PhoneDataSnapshot::default(), UTC_PLUS_3)
        );
    }

    #[test]
    fn the_road_falls_back_to_the_current_one_and_long_text_is_cut() {
        let state = hud(RouteGuidance {
            next_maneuver: None,
            current_road: Some("x".repeat(10_000)),
            ..route()
        });

        let maneuver = state.maneuver.unwrap();
        assert_eq!(None, maneuver.type_code);
        assert_eq!(Some(256), maneuver.road.map(|road| road.chars().count()));
    }

    #[test]
    fn distances_keep_the_iphones_text_and_units() {
        assert_eq!(
            Some("0.2 mi"),
            distance(Some("0.2"), Some(DistanceUnits::Miles), Some(321)).as_deref()
        );
        assert_eq!(
            Some("500 ft"),
            distance(Some("500"), Some(DistanceUnits::Feet), None).as_deref()
        );
        assert_eq!(
            Some("300 yd"),
            distance(Some("300"), Some(DistanceUnits::Yards), None).as_deref()
        );
        assert_eq!(Some("1,5"), distance(Some("1,5"), None, Some(1_500)).as_deref());
    }

    #[test]
    fn without_text_the_metres_are_counted_out() {
        assert_eq!(
            Some("999 m"),
            distance(Some(" "), Some(DistanceUnits::Meters), Some(999)).as_deref()
        );
        assert_eq!(Some("1.0 km"), distance(None, None, Some(1_000)).as_deref());
        assert_eq!(Some("1.3 km"), distance(None, None, Some(1_250)).as_deref());
        assert_eq!(Some("12.3 km"), distance(None, None, Some(12_349)).as_deref());
        assert_eq!(None, distance(None, Some(DistanceUnits::Kilometers), None));
    }

    #[test]
    fn durations_round_to_the_minute() {
        assert_eq!("0 min", duration(29));
        assert_eq!("1 min", duration(30));
        assert_eq!("22 min", duration(1_320));
        assert_eq!("59 min", duration(3_569));
        assert_eq!("1 h 00 min", duration(3_570));
        assert_eq!("1 h 31 min", duration(5_430));
        assert_eq!("25 h 00 min", duration(90_000));
    }

    #[test]
    fn the_arrival_time_is_local() {
        assert_eq!("22:49", clock(1_792_622_969, 0));
        assert_eq!("01:49", clock(1_792_622_969, 3 * 3600));
        assert_eq!("17:19", clock(1_792_622_969, -(5 * 3600 + 30 * 60)));
    }

    #[test]
    fn an_arrival_without_values_has_no_line() {
        assert_eq!(None, HudArrival::default().line());
        let remaining = HudArrival {
            remaining: Some("5 min".to_owned()),
            ..HudArrival::default()
        };
        assert_eq!(Some("5 min"), remaining.line().as_deref());
    }
}
