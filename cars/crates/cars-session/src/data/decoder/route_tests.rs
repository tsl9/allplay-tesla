// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/Iap2DataDecoderRouteTest.kt).

use super::fixture::Fixture;
use crate::data::types::{
    DistanceUnits, DrivingSide, JunctionType, Lane, LaneGuidance, LaneStatus, Maneuver, ManeuverState, ManeuverType,
    PhoneDataEvent, RouteGuidanceState,
};

fn maneuver(f: &Fixture, index: u16, kind: u8, road: &str) {
    f.frame(0x5202, |body| {
        body.u16(1, index);
        body.u8(3, kind);
        body.string(4, road);
        body.u8(8, 0);
    });
}

#[test]
fn route_and_maneuver_updates_make_the_next_maneuver() {
    let f = Fixture::new();
    f.frame(0x5202, |body| {
        body.u16(1, 3);
        body.string(2, "Turn right onto Oak Avenue");
        body.u8(3, 2);
        body.string(4, "Oak Avenue");
        body.u32(5, 300);
        body.u8(8, 1);
        body.u8(9, 0);
        body.i16(10, -90);
        body.i16(10, 90);
        body.i16(11, 90);
    });
    maneuver(&f, 4, 12, "");
    f.frame(0x5201, |body| {
        body.u8(1, 1);
        body.u8(2, 2);
        body.string(3, "Main Street");
        body.string(4, "Home");
        body.u64(5, 1_790_000_000);
        body.u64(6, 600);
        body.u32(7, 5_400);
        body.u32(10, 150);
        body.string(11, "150");
        body.u8(12, 2);
        body.u16_list(13, &[3, 4]);
        body.string(19, "Maps");
    });

    let route = f.last_route().unwrap();
    let next = Maneuver {
        index: 3,
        type_code: Some(2),
        description: Some("Turn right onto Oak Avenue".into()),
        after_road: Some("Oak Avenue".into()),
        distance_between_meters: Some(300),
        driving_side: Some(DrivingSide::Left),
        junction_type: Some(JunctionType::Intersection),
        junction_angles: vec![-90, 90],
        exit_angle: Some(90),
        ..Maneuver::default()
    };
    assert_eq!(Some(next.clone()), route.next_maneuver);
    assert_eq!(
        Some(ManeuverType::RightTurn),
        route.next_maneuver.as_ref().unwrap().maneuver_type()
    );
    assert_eq!(
        vec![
            next,
            Maneuver {
                type_code: Some(12),
                driving_side: Some(DrivingSide::Right),
                ..Maneuver::new(4)
            }
        ],
        route.current_maneuvers
    );
    assert_eq!(Some(RouteGuidanceState::RouteSet), route.state);
    assert_eq!(Some(ManeuverState::Prepare), route.maneuver_state);
    assert_eq!(Some("Main Street".to_string()), route.current_road);
    assert_eq!(Some("Home".to_string()), route.destination);
    assert_eq!(Some(1_790_000_000), route.arrival_epoch_seconds);
    assert_eq!(Some(600), route.remaining_seconds);
    assert_eq!(Some(5_400), route.remaining_meters);
    assert_eq!(Some(150), route.distance_to_maneuver_meters);
    assert_eq!(Some("150".to_string()), route.distance_to_maneuver_text);
    assert_eq!(Some(DistanceUnits::Meters), route.distance_to_maneuver_units);
    assert_eq!(vec![3, 4], route.current_maneuver_indexes);
    assert_eq!(Some("Maps".to_string()), route.source_name);
    assert_eq!(Some(route), f.bus.snapshot().route);
}

#[test]
fn route_updates_carry_only_what_changed() {
    let f = Fixture::new();
    maneuver(&f, 0, 1, "Elm Street");
    f.frame(0x5201, |body| {
        body.u8(1, 1);
        body.string(3, "Main Street");
        body.u32(10, 500);
        body.u16_list(13, &[0]);
    });
    f.frame(0x5201, |body| {
        body.u32(10, 120);
        body.bool(15, false);
    });

    let route = f.last_route().unwrap();
    assert_eq!(Some(120), route.distance_to_maneuver_meters);
    // Whether the navigation app shows the guidance on the CarPlay screen now.
    assert_eq!(Some(false), route.visible_in_app);
    assert_eq!(Some("Main Street".to_string()), route.current_road);
    assert_eq!(0, route.next_maneuver.unwrap().index);
}

// The iPhone sends an empty current list every few seconds; upstream's BydHudRouteState keeps the turn for 3 s.
#[test]
fn an_empty_current_list_keeps_the_next_maneuver_for_a_while() {
    let f = Fixture::new();
    maneuver(&f, 0, 1, "Elm Street");
    f.frame(0x5201, |body| {
        body.u8(1, 1);
        body.u16_list(13, &[0]);
    });
    f.frame(0x5201, |body| {
        body.u16_list(13, &[]);
    });
    assert_eq!(0, f.bus.snapshot().route.unwrap().next_maneuver.unwrap().index);

    f.advance(3_000_000_000);

    assert_eq!(None, f.bus.snapshot().route.unwrap().next_maneuver);
    assert_eq!(None, f.last_route().unwrap().next_maneuver);
}

#[test]
fn arrival_ends_the_route() {
    let f = Fixture::new();
    maneuver(&f, 0, 12, "");
    f.frame(0x5201, |body| {
        body.u8(1, 1);
        body.string(3, "Main Street");
        body.u16_list(13, &[0]);
    });
    f.frame(0x5201, |body| {
        body.u8(1, 2);
    });

    let route = f.last_route().unwrap();
    assert_eq!(Some(RouteGuidanceState::Arrived), route.state);
    assert_eq!(None, route.next_maneuver);
    assert!(route.current_maneuvers.is_empty());
    assert_eq!(None, route.current_road);
}

fn lanes(f: &Fixture, index: Option<u16>, description: Option<&str>) {
    let description = description
        .map(str::to_string)
        .unwrap_or_else(|| format!("Lanes {}", index.map_or("null".to_string(), |index| index.to_string())));
    f.frame(0x5204, |body| {
        if let Some(index) = index {
            body.u16(1, index);
        }
        body.group(2, |lane| {
            lane.u16(0, 0);
            lane.u8(1, 2);
            lane.i16(2, -90);
            lane.i16(3, -90);
        });
        body.group(2, |lane| {
            lane.u16(0, 1);
            lane.u8(1, 1);
            lane.i16(2, 0);
        });
        body.string(3, &description);
    });
}

fn current_lanes(f: &Fixture, index: u16) {
    f.frame(0x5201, |body| {
        body.u8(1, 1);
        body.u16(16, index);
        body.bool(18, true);
    });
}

fn lanes_event_count(f: &Fixture) -> usize {
    f.events
        .lock()
        .iter()
        .filter(|event| matches!(event, PhoneDataEvent::LanesChanged { .. }))
        .count()
}

#[test]
fn lane_guidance_becomes_lanes_once_the_route_makes_its_event_current() {
    let f = Fixture::new();
    lanes(&f, Some(4), Some("Keep left"));
    assert_eq!(None, f.bus.snapshot().lanes);
    assert_eq!(0, lanes_event_count(&f));

    current_lanes(&f, 4);

    let expected = LaneGuidance {
        index: Some(4),
        lanes: vec![
            Lane {
                position: Some(0),
                status_code: Some(LaneStatus::Preferred.code()),
                angles: vec![-90],
                highlight_angle: Some(-90),
            },
            Lane {
                position: Some(1),
                status_code: Some(LaneStatus::Good.code()),
                angles: vec![0],
                highlight_angle: None,
            },
        ],
        description: Some("Keep left".into()),
    };
    assert_eq!(Some(expected.clone()), f.last_lanes());
    assert_eq!(Some(expected.clone()), f.bus.snapshot().lanes);
    assert_eq!(Some(LaneStatus::Preferred), expected.lanes[0].status());
    // The highlighted angle, else the first.
    let directions: Vec<Option<i16>> = expected.lanes.iter().map(Lane::direction).collect();
    assert_eq!(vec![Some(-90), Some(0)], directions);
    assert_eq!(Some(true), f.bus.snapshot().route.unwrap().lane_guidance_showing);
}

// The MHI2Q project's lane cache (hook/routeguidance/rgd_hook.c): the iPhone sends a window of lane events ahead
// of the route update that makes one current, and never needs one below the current index again.
#[test]
fn lane_events_wait_for_their_turn_and_passed_ones_are_dropped() {
    let f = Fixture::new();
    lanes(&f, Some(4), None);
    lanes(&f, Some(5), None);
    current_lanes(&f, 4);
    assert_eq!(Some(4), f.bus.snapshot().lanes.unwrap().index);

    current_lanes(&f, 5);
    assert_eq!(Some(5), f.last_lanes().unwrap().index);

    current_lanes(&f, 4);
    assert_eq!(None, f.bus.snapshot().lanes);
    assert_eq!(None, f.last_lanes());
}

#[test]
fn lane_data_without_an_event_index_is_dropped() {
    let f = Fixture::new();
    lanes(&f, None, None);
    current_lanes(&f, 0);
    assert_eq!(None, f.bus.snapshot().lanes);
}

#[test]
fn a_full_lane_cache_drops_its_oldest_event_but_keeps_the_current_one() {
    let f = Fixture::new();
    lanes(&f, Some(0), None);
    current_lanes(&f, 0);
    for index in 1..=32 {
        lanes(&f, Some(index), None);
    }

    // Event 0 stayed while it was current; event 1, the oldest of the others, went to make room.
    assert_eq!(Some(0), f.bus.snapshot().lanes.unwrap().index);
    current_lanes(&f, 1);
    assert_eq!(None, f.bus.snapshot().lanes);
    current_lanes(&f, 2);
    assert_eq!(Some(2), f.bus.snapshot().lanes.unwrap().index);
}

#[test]
fn the_end_of_a_route_forgets_its_lane_events() {
    let f = Fixture::new();
    lanes(&f, Some(3), None);
    f.frame(0x5201, |body| {
        body.u8(1, 0);
    });
    current_lanes(&f, 3);
    assert_eq!(None, f.bus.snapshot().lanes);
}
