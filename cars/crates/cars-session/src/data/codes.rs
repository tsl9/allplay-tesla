// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/Iap2DataCodes.kt).

use super::types::{
    BatteryChargingState, CallDirection, CallService, CallStatus, DisconnectReason, DistanceUnits, DrivingSide,
    JunctionType, KtEnum, LaneStatus, ManeuverState, ManeuverType, PlaybackStatus, RegistrationStatus, RepeatMode,
    RouteGuidanceState, ShuffleMode,
};

/// One enumeration of Apple's iAP2 spec: each value's code on the wire, both ways.
#[derive(Clone, Copy, Debug)]
pub struct Iap2Codes<E: 'static> {
    pairs: &'static [(u8, E)],
}

impl<E: KtEnum> Iap2Codes<E> {
    pub const fn new(pairs: &'static [(u8, E)]) -> Self {
        Self { pairs }
    }

    /// None for a code the spec, as known here, does not list.
    pub fn of(&self, code: Option<u8>) -> Option<E> {
        let code = code?;
        self.pairs
            .iter()
            .find(|(candidate, _)| *candidate == code)
            .map(|(_, value)| *value)
    }

    pub fn code(&self, value: E) -> Option<u8> {
        self.pairs
            .iter()
            .find(|(_, candidate)| *candidate == value)
            .map(|(code, _)| *code)
    }

    /// The data log's name for one code.
    pub fn name(&self, code: u8) -> Option<String> {
        self.of(Some(code)).map(KtEnum::kt_name)
    }

    /// The data log's names for the codes.
    pub fn names(&self) -> Vec<(u8, String)> {
        self.pairs
            .iter()
            .map(|(code, value)| (*code, value.kt_name()))
            .collect()
    }
}

/// The wire codes of the phone data's enumerations, as the iPhone sends them.
pub struct Iap2DataCodes;

impl Iap2DataCodes {
    pub const ROUTE_GUIDANCE_STATE: Iap2Codes<RouteGuidanceState> = Iap2Codes::new(&[
        (0, RouteGuidanceState::NoRouteSet),
        (1, RouteGuidanceState::RouteSet),
        (2, RouteGuidanceState::Arrived),
        (3, RouteGuidanceState::Loading),
        (4, RouteGuidanceState::Locating),
        (5, RouteGuidanceState::Rerouting),
        (6, RouteGuidanceState::ProceedToRoute),
    ]);
    pub const MANEUVER_STATE: Iap2Codes<ManeuverState> = Iap2Codes::new(&[
        (0, ManeuverState::Continue),
        (1, ManeuverState::Initial),
        (2, ManeuverState::Prepare),
        (3, ManeuverState::Execute),
    ]);
    pub const DISTANCE_UNITS: Iap2Codes<DistanceUnits> = Iap2Codes::new(&[
        (0, DistanceUnits::Kilometers),
        (1, DistanceUnits::Miles),
        (2, DistanceUnits::Meters),
        (3, DistanceUnits::Yards),
        (4, DistanceUnits::Feet),
    ]);
    pub const DRIVING_SIDE: Iap2Codes<DrivingSide> = Iap2Codes::new(&[(0, DrivingSide::Right), (1, DrivingSide::Left)]);
    pub const JUNCTION_TYPE: Iap2Codes<JunctionType> =
        Iap2Codes::new(&[(0, JunctionType::Intersection), (1, JunctionType::Roundabout)]);

    /// The app's maneuver codes are Apple's.
    pub const MANEUVER_TYPE: Iap2Codes<ManeuverType> = Iap2Codes::new(ManeuverType::PAIRS);

    /// The app's lane codes are Apple's.
    pub const LANE_STATUS: Iap2Codes<LaneStatus> = Iap2Codes::new(LaneStatus::PAIRS);
    pub const PLAYBACK_STATUS: Iap2Codes<PlaybackStatus> = Iap2Codes::new(&[
        (0, PlaybackStatus::Stopped),
        (1, PlaybackStatus::Playing),
        (2, PlaybackStatus::Paused),
        (3, PlaybackStatus::SeekForward),
        (4, PlaybackStatus::SeekBackward),
    ]);
    pub const SHUFFLE_MODE: Iap2Codes<ShuffleMode> =
        Iap2Codes::new(&[(0, ShuffleMode::Off), (1, ShuffleMode::Songs), (2, ShuffleMode::Albums)]);
    pub const REPEAT_MODE: Iap2Codes<RepeatMode> =
        Iap2Codes::new(&[(0, RepeatMode::Off), (1, RepeatMode::One), (2, RepeatMode::All)]);
    pub const CALL_STATUS: Iap2Codes<CallStatus> = Iap2Codes::new(&[
        (0, CallStatus::Disconnected),
        (1, CallStatus::Sending),
        (2, CallStatus::Ringing),
        (3, CallStatus::Connecting),
        (4, CallStatus::Active),
        (5, CallStatus::Held),
        (6, CallStatus::Disconnecting),
    ]);
    pub const CALL_DIRECTION: Iap2Codes<CallDirection> = Iap2Codes::new(&[
        (0, CallDirection::Unknown),
        (1, CallDirection::Incoming),
        (2, CallDirection::Outgoing),
    ]);
    pub const CALL_SERVICE: Iap2Codes<CallService> = Iap2Codes::new(&[
        (0, CallService::Unknown),
        (1, CallService::Telephony),
        (2, CallService::FacetimeAudio),
        (3, CallService::FacetimeVideo),
    ]);
    pub const DISCONNECT_REASON: Iap2Codes<DisconnectReason> = Iap2Codes::new(&[
        (0, DisconnectReason::Ended),
        (1, DisconnectReason::Declined),
        (2, DisconnectReason::Failed),
    ]);
    pub const REGISTRATION_STATUS: Iap2Codes<RegistrationStatus> = Iap2Codes::new(&[
        (0, RegistrationStatus::Unknown),
        (1, RegistrationStatus::NotRegistered),
        (2, RegistrationStatus::Searching),
        (3, RegistrationStatus::Denied),
        (4, RegistrationStatus::RegisteredHome),
        (5, RegistrationStatus::RegisteredRoaming),
        (6, RegistrationStatus::EmergencyCallsOnly),
    ]);
    pub const BATTERY_CHARGING_STATE: Iap2Codes<BatteryChargingState> = Iap2Codes::new(&[
        (0, BatteryChargingState::Disabled),
        (1, BatteryChargingState::Charging),
        (2, BatteryChargingState::Charged),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_covers<E: KtEnum>(codes: Iap2Codes<E>) {
        let values = E::ALL;
        let wire: Vec<u8> = values.iter().map(|value| codes.code(*value).unwrap()).collect();
        let mut distinct = wire.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(values.len(), distinct.len(), "{values:?}");
        let read_back: Vec<E> = wire.iter().map(|code| codes.of(Some(*code)).unwrap()).collect();
        assert_eq!(values, read_back.as_slice());
        let names = codes.names();
        let expected: Vec<(u8, String)> = wire
            .iter()
            .zip(values)
            .map(|(code, value)| (*code, value.kt_name()))
            .collect();
        assert_eq!(expected, names);
    }

    #[test]
    fn every_table_maps_both_ways() {
        assert_covers(Iap2DataCodes::ROUTE_GUIDANCE_STATE);
        assert_covers(Iap2DataCodes::MANEUVER_STATE);
        assert_covers(Iap2DataCodes::DISTANCE_UNITS);
        assert_covers(Iap2DataCodes::DRIVING_SIDE);
        assert_covers(Iap2DataCodes::JUNCTION_TYPE);
        assert_covers(Iap2DataCodes::MANEUVER_TYPE);
        assert_covers(Iap2DataCodes::LANE_STATUS);
        assert_covers(Iap2DataCodes::PLAYBACK_STATUS);
        assert_covers(Iap2DataCodes::SHUFFLE_MODE);
        assert_covers(Iap2DataCodes::REPEAT_MODE);
        assert_covers(Iap2DataCodes::CALL_STATUS);
        assert_covers(Iap2DataCodes::CALL_DIRECTION);
        assert_covers(Iap2DataCodes::CALL_SERVICE);
        assert_covers(Iap2DataCodes::DISCONNECT_REASON);
        assert_covers(Iap2DataCodes::REGISTRATION_STATUS);
        assert_covers(Iap2DataCodes::BATTERY_CHARGING_STATE);
    }

    #[test]
    fn maneuver_and_lane_codes_are_the_apps_own() {
        for value in ManeuverType::ALL {
            assert_eq!(Some(value.code()), Iap2DataCodes::MANEUVER_TYPE.code(*value));
        }
        for value in LaneStatus::ALL {
            assert_eq!(Some(value.code()), Iap2DataCodes::LANE_STATUS.code(*value));
        }
    }

    #[test]
    fn a_code_the_spec_does_not_list_reads_as_nothing() {
        assert_eq!(None, Iap2DataCodes::CALL_STATUS.of(Some(7)));
        assert_eq!(None, Iap2DataCodes::ROUTE_GUIDANCE_STATE.of(None));
    }

    #[test]
    fn names_are_the_kotlin_enum_names() {
        let expected = "NO_TURN LEFT_TURN RIGHT_TURN STRAIGHT_AHEAD U_TURN FOLLOW_ROAD ENTER_ROUNDABOUT EXIT_ROUNDABOUT \
            OFF_RAMP ON_RAMP ARRIVE_END_OF_NAVIGATION START_ROUTE ARRIVE_AT_DESTINATION KEEP_LEFT KEEP_RIGHT \
            ENTER_FERRY EXIT_FERRY CHANGE_FERRY START_ROUTE_WITH_U_TURN U_TURN_AT_ROUNDABOUT LEFT_TURN_AT_END \
            RIGHT_TURN_AT_END HIGHWAY_OFF_RAMP_LEFT HIGHWAY_OFF_RAMP_RIGHT ARRIVE_AT_DESTINATION_LEFT \
            ARRIVE_AT_DESTINATION_RIGHT U_TURN_WHEN_POSSIBLE ARRIVE_END_OF_DIRECTIONS ROUNDABOUT_EXIT_1 \
            ROUNDABOUT_EXIT_2 ROUNDABOUT_EXIT_3 ROUNDABOUT_EXIT_4 ROUNDABOUT_EXIT_5 ROUNDABOUT_EXIT_6 \
            ROUNDABOUT_EXIT_7 ROUNDABOUT_EXIT_8 ROUNDABOUT_EXIT_9 ROUNDABOUT_EXIT_10 ROUNDABOUT_EXIT_11 \
            ROUNDABOUT_EXIT_12 ROUNDABOUT_EXIT_13 ROUNDABOUT_EXIT_14 ROUNDABOUT_EXIT_15 ROUNDABOUT_EXIT_16 \
            ROUNDABOUT_EXIT_17 ROUNDABOUT_EXIT_18 ROUNDABOUT_EXIT_19 SHARP_LEFT_TURN SHARP_RIGHT_TURN \
            SLIGHT_LEFT_TURN SLIGHT_RIGHT_TURN CHANGE_HIGHWAY CHANGE_HIGHWAY_LEFT CHANGE_HIGHWAY_RIGHT";
        let names: Vec<String> = ManeuverType::ALL.iter().map(|value| value.kt_name()).collect();
        assert_eq!(expected, names.join(" "));
        assert_eq!(Some(1), ManeuverType::RoundaboutExit1.roundabout_exit());
        assert_eq!(Some(19), ManeuverType::RoundaboutExit19.roundabout_exit());
        assert_eq!(None, ManeuverType::SharpLeftTurn.roundabout_exit());
        assert_eq!("FACETIME_AUDIO", CallService::FacetimeAudio.kt_name());
        assert_eq!("FACETIME_VIDEO", CallService::FacetimeVideo.kt_name());
        assert_eq!("EMERGENCY_CALLS_ONLY", RegistrationStatus::EmergencyCallsOnly.kt_name());
        assert_eq!("PROCEED_TO_ROUTE", RouteGuidanceState::ProceedToRoute.kt_name());
        assert_eq!("NOT_GOOD", LaneStatus::NotGood.kt_name());
        assert_eq!("SEEK_BACKWARD", PlaybackStatus::SeekBackward.kt_name());
    }
}
