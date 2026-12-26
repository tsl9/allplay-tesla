// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayDataMerges.kt).

use super::codes::{Iap2Codes, Iap2DataCodes};
use super::messages::{DecodedFields, Value};
use super::types::{Call, Communications, KtEnum, Lane, LaneGuidance, Maneuver, NowPlaying, Power, RouteGuidance};

// Updates carry only what changed: an absent parameter keeps the previous value, a present empty string clears it.

impl DecodedFields {
    pub fn string(&self, name: &str, previous: Option<String>) -> Option<String> {
        match self.get(name) {
            Some(Value::Str(text)) => Some(text.trim().to_string()).filter(|text| !text.is_empty()),
            _ => previous,
        }
    }

    pub fn u64(&self, name: &str, previous: Option<u64>) -> Option<u64> {
        match self.get(name) {
            Some(Value::U64(value)) => Some(*value),
            _ => previous,
        }
    }

    pub fn u32(&self, name: &str, previous: Option<u32>) -> Option<u32> {
        match self.get(name) {
            Some(Value::U32(value)) => Some(*value),
            _ => previous,
        }
    }

    pub fn u16(&self, name: &str, previous: Option<u16>) -> Option<u16> {
        match self.get(name) {
            Some(Value::U16(value)) => Some(*value),
            _ => previous,
        }
    }

    pub fn u8(&self, name: &str, previous: Option<u8>) -> Option<u8> {
        match self.get(name) {
            Some(Value::U8(value)) => Some(*value),
            _ => previous,
        }
    }

    pub fn i16(&self, name: &str, previous: Option<i16>) -> Option<i16> {
        match self.get(name) {
            Some(Value::I16(value)) => Some(*value),
            _ => previous,
        }
    }

    pub fn bool(&self, name: &str, previous: Option<bool>) -> Option<bool> {
        match self.get(name) {
            Some(Value::Bool(value)) => Some(*value),
            _ => previous,
        }
    }

    pub fn u16s(&self, name: &str, previous: Vec<u16>) -> Vec<u16> {
        match self.get(name) {
            Some(Value::U16List(values)) => values.clone(),
            _ => previous,
        }
    }

    pub fn i16s(&self, name: &str, previous: Vec<i16>) -> Vec<i16> {
        match self.get(name) {
            Some(Value::I16List(values)) => values.clone(),
            _ => previous,
        }
    }

    pub fn coded<E: KtEnum>(&self, name: &str, codes: Iap2Codes<E>, previous: Option<E>) -> Option<E> {
        match self.get(name) {
            Some(Value::Coded(coded)) => codes.of(Some(coded.code)),
            _ => previous,
        }
    }

    pub fn group(&self, name: &str) -> Option<&DecodedFields> {
        match self.get(name) {
            Some(Value::Group(group)) => Some(group),
            _ => None,
        }
    }
}

impl RouteGuidance {
    pub fn merged(&self, fields: &DecodedFields) -> RouteGuidance {
        RouteGuidance {
            state: fields.coded("routeGuidanceState", Iap2DataCodes::ROUTE_GUIDANCE_STATE, self.state),
            maneuver_state: fields.coded("maneuverState", Iap2DataCodes::MANEUVER_STATE, self.maneuver_state),
            current_road: fields.string("currentRoadName", self.current_road.clone()),
            destination: fields.string("destinationName", self.destination.clone()),
            arrival_epoch_seconds: fields.u64("estimatedTimeOfArrival", self.arrival_epoch_seconds),
            remaining_seconds: fields.u64("timeRemainingToDestination", self.remaining_seconds),
            remaining_meters: fields.u32("distanceRemaining", self.remaining_meters),
            remaining_text: fields.string("distanceRemainingDisplayStr", self.remaining_text.clone()),
            remaining_units: fields.coded(
                "distanceRemainingDisplayUnits",
                Iap2DataCodes::DISTANCE_UNITS,
                self.remaining_units,
            ),
            distance_to_maneuver_meters: fields.u32("distanceToNextManeuver", self.distance_to_maneuver_meters),
            distance_to_maneuver_text: fields.string(
                "distanceToNextManeuverDisplayStr",
                self.distance_to_maneuver_text.clone(),
            ),
            distance_to_maneuver_units: fields.coded(
                "distanceToNextManeuverDisplayUnits",
                Iap2DataCodes::DISTANCE_UNITS,
                self.distance_to_maneuver_units,
            ),
            current_maneuver_indexes: fields.u16s("currentManeuverList", self.current_maneuver_indexes.clone()),
            maneuver_count: fields.u16("maneuverCount", self.maneuver_count),
            visible_in_app: fields.bool("visibleInApp", self.visible_in_app),
            lane_guidance_index: fields.u16("laneGuidanceIndex", self.lane_guidance_index),
            lane_guidance_total: fields.u16("laneGuidanceTotalCount", self.lane_guidance_total),
            lane_guidance_showing: fields.bool("laneGuidanceShowing", self.lane_guidance_showing),
            source_name: fields.string("sourceName", self.source_name.clone()),
            next_maneuver: self.next_maneuver.clone(),
            current_maneuvers: self.current_maneuvers.clone(),
        }
    }
}

impl Maneuver {
    pub fn merged(&self, fields: &DecodedFields) -> Maneuver {
        let type_code = match fields.get("maneuverType") {
            Some(Value::Coded(coded)) => Some(coded.code),
            _ => self.type_code,
        };
        Maneuver {
            index: self.index,
            type_code,
            description: fields.string("maneuverDescription", self.description.clone()),
            after_road: fields.string("afterManeuverRoadName", self.after_road.clone()),
            distance_between_meters: fields.u32("distanceBetweenManeuver", self.distance_between_meters),
            distance_between_text: fields
                .string("distanceBetweenManeuverDisplayStr", self.distance_between_text.clone()),
            distance_between_units: fields.coded(
                "distanceBetweenManeuverDisplayUnits",
                Iap2DataCodes::DISTANCE_UNITS,
                self.distance_between_units,
            ),
            driving_side: fields.coded("drivingSide", Iap2DataCodes::DRIVING_SIDE, self.driving_side),
            junction_type: fields.coded("junctionType", Iap2DataCodes::JUNCTION_TYPE, self.junction_type),
            junction_angles: fields.i16s("junctionElementAngles", self.junction_angles.clone()),
            exit_angle: fields.i16("junctionElementExitAngle", self.exit_angle),
        }
    }
}

/// A lane update describes all its lanes.
pub fn lane_guidance(fields: &DecodedFields) -> LaneGuidance {
    let lanes = match fields.get("laneInformation") {
        Some(Value::Groups(groups)) => groups
            .iter()
            .map(|lane| Lane {
                position: lane.u16("position", None),
                status_code: match lane.get("status") {
                    Some(Value::Coded(coded)) => Some(coded.code),
                    _ => None,
                },
                angles: lane.i16s("angles", Vec::new()),
                highlight_angle: lane.i16("highlightAngle", None),
            })
            .collect(),
        _ => Vec::new(),
    };
    LaneGuidance {
        index: fields.u16("laneGuidanceIndex", None),
        lanes,
        description: fields.string("laneGuidanceDescription", None),
    }
}

impl NowPlaying {
    /// What upstream's CarPlayPlaybackStatus does not read; the decoder takes the rest from it.
    pub fn merged(&self, fields: &DecodedFields) -> NowPlaying {
        let mut next = self.clone();
        if let Some(item) = fields.group("mediaItem") {
            next.album_artist = item.string("albumArtist", next.album_artist);
            next.genre = item.string("genre", next.genre);
            next.composer = item.string("composer", next.composer);
            next.track_number = item.u16("albumTrackNumber", next.track_number);
            next.track_count = item.u16("albumTrackCount", next.track_count);
            next.disc_number = item.u16("albumDiscNumber", next.disc_number);
            next.disc_count = item.u16("albumDiscCount", next.disc_count);
        }
        if let Some(playback) = fields.group("playback") {
            next.status = playback.coded("playbackStatus", Iap2DataCodes::PLAYBACK_STATUS, next.status);
            next.queue_index = playback.u32("queueIndex", next.queue_index);
            next.queue_count = playback.u32("queueCount", next.queue_count);
            next.shuffle = playback.coded("shuffleMode", Iap2DataCodes::SHUFFLE_MODE, next.shuffle);
            next.repeat = playback.coded("repeatMode", Iap2DataCodes::REPEAT_MODE, next.repeat);
            next.app_bundle_id = playback.string("appBundleId", next.app_bundle_id);
        }
        next
    }
}

impl Call {
    pub fn merged(&self, fields: &DecodedFields) -> Call {
        Call {
            id: self.id.clone(),
            remote_id: fields.string("remoteId", self.remote_id.clone()),
            display_name: fields.string("displayName", self.display_name.clone()),
            status: fields.coded("status", Iap2DataCodes::CALL_STATUS, self.status),
            direction: fields.coded("direction", Iap2DataCodes::CALL_DIRECTION, self.direction),
            label: fields.string("label", self.label.clone()),
            service: fields.coded("service", Iap2DataCodes::CALL_SERVICE, self.service),
            conferenced: fields.bool("isConferenced", self.conferenced),
            conference_group: fields.u8("conferenceGroup", self.conference_group),
            disconnect_reason: fields.coded(
                "disconnectReason",
                Iap2DataCodes::DISCONNECT_REASON,
                self.disconnect_reason,
            ),
        }
    }
}

impl Communications {
    pub fn merged(&self, fields: &DecodedFields) -> Communications {
        Communications {
            signal_strength: fields.u8("signalStrength", self.signal_strength),
            registration: fields.coded(
                "registrationStatus",
                Iap2DataCodes::REGISTRATION_STATUS,
                self.registration,
            ),
            airplane_mode: fields.bool("airplaneModeStatus", self.airplane_mode),
            carrier: fields
                .string("carrierName", None)
                .or_else(|| fields.string("carrierId", None))
                .or_else(|| self.carrier.clone()),
            telephony_enabled: fields.bool("telephonyEnabled", self.telephony_enabled),
            face_time_audio_enabled: fields.bool("faceTimeAudioEnabled", self.face_time_audio_enabled),
            face_time_video_enabled: fields.bool("faceTimeVideoEnabled", self.face_time_video_enabled),
            muted: fields.bool("muteStatus", self.muted),
            call_count: fields.u8("currentCallCount", self.call_count),
            voicemail_count: fields.u8("newVoicemailCount", self.voicemail_count),
        }
    }
}

impl Power {
    pub fn merged(&self, fields: &DecodedFields) -> Power {
        Power {
            charge_level: fields.u16("batteryChargeLevel", self.charge_level),
            charging_state: fields.coded(
                "batteryChargingState",
                Iap2DataCodes::BATTERY_CHARGING_STATE,
                self.charging_state,
            ),
            external_charger_connected: fields.bool("isExternalChargerConnected", self.external_charger_connected),
        }
    }
}

#[cfg(test)]
mod tests {
    use cars_iap2::message::messages::Iap2Messages;

    use super::*;
    use crate::data::messages::CarPlayDataMessages;
    use crate::data::types::{CallStatus, DrivingSide, PlaybackStatus};

    fn decode(id: u16, block: impl FnOnce(&mut cars_iap2::body::builder::Iap2BodyBuilder)) -> DecodedFields {
        CarPlayDataMessages::decode(&Iap2Messages::build_raw(id, block).unwrap()).unwrap()
    }

    #[test]
    fn absent_parameters_keep_the_previous_value_and_empty_strings_clear_it() {
        let first = decode(0x4155, |body| {
            body.string(0, "+15551234567");
            body.string(1, "Alice");
            body.u8(2, 2);
        });
        let call = Call::new("id").merged(&first);
        assert_eq!(Some("Alice"), call.name());
        assert_eq!(Some(CallStatus::Ringing), call.status);

        let second = decode(0x4155, |body| {
            body.u8(2, 4);
            body.string(1, "  ");
        });
        let call = call.merged(&second);
        assert_eq!(Some("+15551234567"), call.name());
        assert_eq!(Some(CallStatus::Active), call.status);
    }

    #[test]
    fn an_unlisted_code_reads_as_nothing_and_replaces_the_previous_value() {
        let fields = decode(0x4155, |body| {
            body.u8(2, 9);
        });
        let call = Call {
            status: Some(CallStatus::Active),
            ..Call::new("id")
        };
        assert_eq!(None, call.merged(&fields).status);
    }

    #[test]
    fn maneuvers_keep_the_type_code_the_schema_does_not_know() {
        let fields = decode(0x5202, |body| {
            body.u16(1, 1);
            body.u8(3, 99);
            body.u8(8, 1);
        });
        let maneuver = Maneuver::new(1).merged(&fields);
        assert_eq!(Some(99), maneuver.type_code);
        assert_eq!(None, maneuver.maneuver_type());
        assert_eq!(Some(DrivingSide::Left), maneuver.driving_side);
    }

    #[test]
    fn now_playing_merges_only_what_the_playback_status_does_not_read() {
        let fields = decode(0x5001, |body| {
            body.group(0, |item| {
                item.string(1, "Song");
                item.string(14, "Band");
            });
            body.group(1, |playback| {
                playback.u8(0, 3);
                playback.u32(2, 5);
            });
        });
        let merged = NowPlaying::default().merged(&fields);
        assert_eq!(None, merged.title);
        assert_eq!(Some("Band".to_string()), merged.album_artist);
        assert_eq!(Some(PlaybackStatus::SeekForward), merged.status);
        assert_eq!(Some(5), merged.queue_index);
    }
}
