// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayDataMessages.kt).

use std::collections::HashMap;
use std::sync::LazyLock;

use cars_iap2::catalog::endpoint::Iap2Endpoints;
use cars_iap2::wire::codec::Iap2WireCodec;
use cars_iap2::{Iap2Frame, Iap2Parameter, Iap2ParameterList};

use super::codes::{Iap2Codes, Iap2DataCodes};
use super::types::KtEnum;

/// An enumerated value as sent: its code and, when the schema knows it, its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodedValue {
    pub code: u8,
    pub name: Option<String>,
}

/// One decoded parameter value: the type its schema field reads it as.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    U8(u8),
    U16(u16),
    I16(i16),
    U32(u32),
    U64(u64),
    Coded(CodedValue),
    Str(String),
    U16List(Vec<u16>),
    I16List(Vec<i16>),
    Group(DecodedFields),
    Groups(Vec<DecodedFields>),
}

/// A decoded parameter list: known parameters by name, in wire order; the rest as they came.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedFields {
    pub values: Vec<(&'static str, Value)>,
    pub unknown: Vec<Iap2Parameter>,
}

impl DecodedFields {
    pub fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values
            .iter()
            .find_map(|(candidate, value)| (*candidate == name).then_some(value))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Bool,
    U8,
    U16,
    I16,
    U32,
    U64,
    Enum,
    String,
    U16List,
    I16List,
    Group,
}

struct Field {
    id: u16,
    name: &'static str,
    kind: Kind,
    names: Vec<(u8, String)>,
    children: Vec<Field>,
    /// A group that comes once per record.
    repeated: bool,
}

struct Schema {
    name: &'static str,
    fields: Vec<Field>,
    verified: bool,
}

fn field(id: u16, name: &'static str, kind: Kind) -> Field {
    Field {
        id,
        name,
        kind,
        names: Vec::new(),
        children: Vec::new(),
        repeated: false,
    }
}

fn enum_field<E: KtEnum>(id: u16, name: &'static str, codes: Iap2Codes<E>) -> Field {
    Field {
        names: codes.names(),
        ..field(id, name, Kind::Enum)
    }
}

fn group(id: u16, name: &'static str, children: Vec<Field>, repeated: bool) -> Field {
    Field {
        children,
        repeated,
        ..field(id, name, Kind::Group)
    }
}

fn schema(name: &'static str, fields: Vec<Field>) -> Schema {
    Schema {
        name,
        fields,
        verified: true,
    }
}

const DATA_RANGES: [std::ops::RangeInclusive<u16>; 4] =
    [0x4150..=0x417f, 0x5000..=0x50ff, 0x5200..=0x52ff, 0xae00..=0xaeff];

static SCHEMAS: LazyLock<HashMap<u16, Schema>> = LazyLock::new(|| {
    use Kind::{Bool, I16, I16List, String as Str, U8, U16, U16List, U32, U64};
    HashMap::from([
        (
            0x5201,
            schema(
                "RouteGuidanceUpdate",
                vec![
                    field(0, "displayComponentIds", U16List),
                    enum_field(1, "routeGuidanceState", Iap2DataCodes::ROUTE_GUIDANCE_STATE),
                    enum_field(2, "maneuverState", Iap2DataCodes::MANEUVER_STATE),
                    field(3, "currentRoadName", Str),
                    field(4, "destinationName", Str),
                    field(5, "estimatedTimeOfArrival", U64),
                    field(6, "timeRemainingToDestination", U64),
                    field(7, "distanceRemaining", U32),
                    field(8, "distanceRemainingDisplayStr", Str),
                    enum_field(9, "distanceRemainingDisplayUnits", Iap2DataCodes::DISTANCE_UNITS),
                    field(10, "distanceToNextManeuver", U32),
                    field(11, "distanceToNextManeuverDisplayStr", Str),
                    enum_field(12, "distanceToNextManeuverDisplayUnits", Iap2DataCodes::DISTANCE_UNITS),
                    field(13, "currentManeuverList", U16List),
                    field(14, "maneuverCount", U16),
                    field(15, "visibleInApp", Bool),
                    field(16, "laneGuidanceIndex", U16),
                    field(17, "laneGuidanceTotalCount", U16),
                    field(18, "laneGuidanceShowing", Bool),
                    field(19, "sourceName", Str),
                    field(20, "sourceSupportsRouteGuidance", Bool),
                ],
            ),
        ),
        (
            0x5202,
            schema(
                "RouteGuidanceManeuverUpdate",
                vec![
                    field(0, "displayComponentIds", U16List),
                    field(1, "index", U16),
                    field(2, "maneuverDescription", Str),
                    enum_field(3, "maneuverType", Iap2DataCodes::MANEUVER_TYPE),
                    field(4, "afterManeuverRoadName", Str),
                    field(5, "distanceBetweenManeuver", U32),
                    field(6, "distanceBetweenManeuverDisplayStr", Str),
                    enum_field(7, "distanceBetweenManeuverDisplayUnits", Iap2DataCodes::DISTANCE_UNITS),
                    enum_field(8, "drivingSide", Iap2DataCodes::DRIVING_SIDE),
                    enum_field(9, "junctionType", Iap2DataCodes::JUNCTION_TYPE),
                    field(10, "junctionElementAngles", I16List),
                    field(11, "junctionElementExitAngle", I16),
                ],
            ),
        ),
        (
            0x5204,
            Schema {
                name: "LaneGuidanceInfoUpdate",
                fields: vec![
                    field(0, "displayComponentIds", U16List),
                    field(1, "laneGuidanceIndex", U16),
                    // The MHI2Q project's layout (hook/routeguidance/rgd_tlv.c), read off the head unit's libesoiap2: the
                    // angles come one per parameter there; packed ones are read too.
                    group(
                        2,
                        "laneInformation",
                        vec![
                            field(0, "position", U16),
                            enum_field(1, "status", Iap2DataCodes::LANE_STATUS),
                            field(2, "angles", I16List),
                            field(3, "highlightAngle", I16),
                        ],
                        true,
                    ),
                    field(3, "laneGuidanceDescription", Str),
                ],
                verified: false,
            },
        ),
        (
            0x5001,
            schema(
                "NowPlayingUpdate",
                vec![
                    group(
                        0,
                        "mediaItem",
                        vec![
                            field(0, "persistentId", U64),
                            field(1, "title", Str),
                            field(2, "mediaType", U8),
                            field(3, "rating", U8),
                            field(4, "playbackDurationMs", U32),
                            field(5, "albumPersistentId", U64),
                            field(6, "albumTitle", Str),
                            field(7, "albumTrackNumber", U16),
                            field(8, "albumTrackCount", U16),
                            field(9, "albumDiscNumber", U16),
                            field(10, "albumDiscCount", U16),
                            field(11, "artistPersistentId", U64),
                            field(12, "artist", Str),
                            field(13, "albumArtistPersistentId", U64),
                            field(14, "albumArtist", Str),
                            field(15, "genrePersistentId", U64),
                            field(16, "genre", Str),
                            field(17, "composerPersistentId", U64),
                            field(18, "composer", Str),
                            field(19, "isPartOfCompilation", Bool),
                            field(21, "isLikeSupported", Bool),
                            field(22, "isBanSupported", Bool),
                            field(23, "isLiked", Bool),
                            field(24, "isBanned", Bool),
                            field(25, "isResidentOnDevice", Bool),
                            field(26, "artworkFileTransferId", U8),
                            field(27, "chapterCount", U16),
                        ],
                        false,
                    ),
                    group(
                        1,
                        "playback",
                        vec![
                            enum_field(0, "playbackStatus", Iap2DataCodes::PLAYBACK_STATUS),
                            field(1, "elapsedTimeMs", U32),
                            field(2, "queueIndex", U32),
                            field(3, "queueCount", U32),
                            field(4, "queueChapterIndex", U32),
                            enum_field(5, "shuffleMode", Iap2DataCodes::SHUFFLE_MODE),
                            enum_field(6, "repeatMode", Iap2DataCodes::REPEAT_MODE),
                            field(7, "appName", Str),
                            field(8, "mediaLibraryUid", Str),
                            field(12, "playbackSpeed", U16),
                            field(13, "setElapsedTimeAvailable", Bool),
                            field(14, "queueListAvailable", Bool),
                            field(15, "queueListTransferId", U8),
                            field(16, "appBundleId", Str),
                        ],
                        false,
                    ),
                ],
            ),
        ),
        (
            0x4155,
            schema(
                "CallStateUpdate",
                vec![
                    field(0, "remoteId", Str),
                    field(1, "displayName", Str),
                    enum_field(2, "status", Iap2DataCodes::CALL_STATUS),
                    enum_field(3, "direction", Iap2DataCodes::CALL_DIRECTION),
                    field(4, "callUuid", Str),
                    field(6, "addressBookId", Str),
                    field(7, "label", Str),
                    enum_field(8, "service", Iap2DataCodes::CALL_SERVICE),
                    field(9, "isConferenced", Bool),
                    field(10, "conferenceGroup", U8),
                    enum_field(11, "disconnectReason", Iap2DataCodes::DISCONNECT_REASON),
                ],
            ),
        ),
        (
            0x4158,
            schema(
                "CommunicationsUpdate",
                vec![
                    field(0, "signalStrength", U8),
                    enum_field(1, "registrationStatus", Iap2DataCodes::REGISTRATION_STATUS),
                    field(2, "airplaneModeStatus", Bool),
                    field(3, "carrierName", Str),
                    // An iPhone 15 on iOS 18.6 sends "UA-KYIVSTAR" here and leaves carrierName empty.
                    field(4, "carrierId", Str),
                    field(5, "telephonyEnabled", Bool),
                    field(6, "faceTimeAudioEnabled", Bool),
                    field(7, "faceTimeVideoEnabled", Bool),
                    field(8, "muteStatus", Bool),
                    field(9, "currentCallCount", U8),
                    field(10, "newVoicemailCount", U8),
                    field(11, "initiateCallAvailable", Bool),
                    field(12, "endAndAcceptAvailable", Bool),
                    field(13, "holdAndAcceptAvailable", Bool),
                    field(14, "swapAvailable", Bool),
                    field(15, "mergeAvailable", Bool),
                    field(16, "holdAvailable", Bool),
                ],
            ),
        ),
        (
            0xae01,
            schema(
                "PowerUpdate",
                vec![
                    field(0, "maximumCurrentDrawnFromAccessory", U16),
                    field(1, "deviceBatteryWillChargeIfPowerIsPresent", Bool),
                    field(2, "accessoryPowerMode", U8),
                    field(4, "isExternalChargerConnected", Bool),
                    enum_field(5, "batteryChargingState", Iap2DataCodes::BATTERY_CHARGING_STATE),
                    field(6, "batteryChargeLevel", U16),
                ],
            ),
        ),
    ])
});

/// The iAP2 messages the iPhone sends about the drive and the phone, and their parameter layouts. The
/// parameter ids of 0x5001, 0x5201, 0x5202 and 0x4155 that upstream reads (CarPlayPlaybackStatus,
/// BydHudRouteState, FceNavigationState, CarPlayCallState) are the same here; the others follow Apple's
/// iAP2 parameter order. A parameter of an unexpected size, or one not listed, stays raw, so a wrong
/// guess shows up in the data log as bytes rather than as a wrong value.
pub struct CarPlayDataMessages;

impl CarPlayDataMessages {
    /// The data groups: Communications (calls, lists), Now Playing, Navigation and Power. Identification,
    /// authentication and Wi-Fi sharing, which carry certificates, challenges and the passphrase, are outside.
    pub fn is_data(message_id: u16) -> bool {
        DATA_RANGES.iter().any(|range| range.contains(&message_id))
    }

    pub fn name(message_id: u16) -> String {
        if let Some(schema) = SCHEMAS.get(&message_id) {
            return schema.name.to_string();
        }
        if let Some(endpoint) = Iap2Endpoints::by_id(message_id) {
            return endpoint.name.to_string();
        }
        format!("0x{message_id:04x}")
    }

    /// A layout not yet seen from an iPhone: the data log keeps the bytes beside what was decoded.
    pub fn keeps_raw_bytes(message_id: u16) -> bool {
        SCHEMAS.get(&message_id).is_some_and(|schema| !schema.verified)
    }

    /// None for a message without a layout here, or a body that is not a parameter list.
    pub fn decode(frame: &Iap2Frame) -> Option<DecodedFields> {
        let schema = SCHEMAS.get(&frame.message_id())?;
        decode_body(frame.payload(), &schema.fields)
    }
}

fn decode_body(body: &[u8], fields: &[Field]) -> Option<DecodedFields> {
    let parameters = Iap2ParameterList::parse(body).ok()?;
    let mut values: Vec<(&'static str, Value)> = Vec::new();
    let mut unknown: Vec<Iap2Parameter> = Vec::new();
    for parameter in parameters.as_slice() {
        let field = fields.iter().find(|candidate| candidate.id == parameter.id());
        let decoded = field.and_then(|field| read(field, parameter.payload()).map(|value| (field, value)));
        let Some((field, value)) = decoded else {
            unknown.push(parameter.clone());
            continue;
        };
        let slot = values.iter().position(|(name, _)| *name == field.name);
        match (slot, value) {
            (None, Value::Group(group)) if field.repeated => values.push((field.name, Value::Groups(vec![group]))),
            (None, value) => values.push((field.name, value)),
            (Some(index), Value::Group(group)) if field.repeated => {
                if let (_, Value::Groups(groups)) = &mut values[index] {
                    groups.push(group);
                }
            }
            (Some(index), Value::U16List(more)) => {
                if let (_, Value::U16List(list)) = &mut values[index] {
                    list.extend(more);
                }
            }
            (Some(index), Value::I16List(more)) => {
                if let (_, Value::I16List(list)) = &mut values[index] {
                    list.extend(more);
                }
            }
            // A single-valued parameter sent twice: the first counts, the second is shown as it came.
            (Some(_), _) => unknown.push(parameter.clone()),
        }
    }
    Some(DecodedFields { values, unknown })
}

/// None when the payload does not fit the field's type.
fn read(field: &Field, payload: &[u8]) -> Option<Value> {
    let sized = |size: usize| (payload.len() == size).then_some(payload);
    match field.kind {
        Kind::Bool => sized(1).map(|bytes| Value::Bool(bytes[0] != 0)),
        Kind::U8 => sized(1).map(|bytes| Value::U8(bytes[0])),
        Kind::U16 => sized(2).and_then(|bytes| Iap2WireCodec::read_u16(bytes, 0).ok().map(Value::U16)),
        Kind::I16 => sized(2).and_then(|bytes| Iap2WireCodec::read_i16(bytes, 0).ok().map(Value::I16)),
        Kind::U32 => sized(4).and_then(|bytes| Iap2WireCodec::read_u32(bytes, 0).ok().map(Value::U32)),
        Kind::U64 => sized(8).and_then(|bytes| Iap2WireCodec::read_u64(bytes, 0).ok().map(Value::U64)),
        Kind::Enum => sized(1).map(|bytes| {
            let code = bytes[0];
            let name = field
                .names
                .iter()
                .find_map(|(candidate, name)| (*candidate == code).then(|| name.clone()));
            Value::Coded(CodedValue { code, name })
        }),
        // iAP2 strings end in NUL; one that does not is still read whole.
        Kind::String => {
            let end = payload.iter().position(|byte| *byte == 0).unwrap_or(payload.len());
            Some(Value::Str(String::from_utf8_lossy(&payload[..end]).into_owned()))
        }
        Kind::U16List => {
            if !payload.len().is_multiple_of(2) {
                return None;
            }
            Iap2WireCodec::read_u16_list(payload).ok().map(Value::U16List)
        }
        Kind::I16List => {
            if !payload.len().is_multiple_of(2) {
                return None;
            }
            let angles: Option<Vec<i16>> = (0..payload.len() / 2)
                .map(|index| Iap2WireCodec::read_i16(payload, index * 2).ok())
                .collect();
            angles.map(Value::I16List)
        }
        Kind::Group => decode_body(payload, &field.children).map(Value::Group),
    }
}

#[cfg(test)]
mod tests {
    use cars_iap2::Iap2Error;
    use cars_iap2::message::messages::{Iap2ControlMessages, Iap2Messages};

    use super::*;

    fn build(id: u16, block: impl FnOnce(&mut cars_iap2::body::builder::Iap2BodyBuilder)) -> Iap2Frame {
        Iap2Messages::build_raw(id, block).unwrap()
    }

    fn coded(code: u8, name: &str) -> Value {
        Value::Coded(CodedValue {
            code,
            name: Some(name.to_string()),
        })
    }

    fn assert_values(fields: &DecodedFields, expected: Vec<(&str, Value)>) {
        assert_eq!(expected.len(), fields.values.len(), "{:?}", fields.values);
        for (name, value) in expected {
            assert_eq!(Some(&value), fields.get(name), "{name}");
        }
    }

    fn group_of<'a>(fields: &'a DecodedFields, name: &str) -> &'a DecodedFields {
        match fields.get(name) {
            Some(Value::Group(group)) => group,
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn now_playing_update_decodes_its_two_groups() {
        let frame = build(0x5001, |body| {
            body.group(0, |group| {
                group.string(1, "Song");
                group.u32(4, 215_000);
                group.string(6, "Album");
                group.u16(7, 4);
                group.string(12, "Artist");
                group.string(14, "Band");
                group.u8(26, 7);
            });
            body.group(1, |group| {
                group.u8(0, 2);
                group.u32(1, 1_000);
                group.u8(5, 1);
                group.u8(6, 2);
                group.string(7, "Music");
            });
        });

        let values = CarPlayDataMessages::decode(&frame).unwrap();

        assert_values(
            group_of(&values, "mediaItem"),
            vec![
                ("title", Value::Str("Song".into())),
                ("playbackDurationMs", Value::U32(215_000)),
                ("albumTitle", Value::Str("Album".into())),
                ("albumTrackNumber", Value::U16(4)),
                ("artist", Value::Str("Artist".into())),
                ("albumArtist", Value::Str("Band".into())),
                ("artworkFileTransferId", Value::U8(7)),
            ],
        );
        assert_values(
            group_of(&values, "playback"),
            vec![
                ("playbackStatus", coded(2, "PAUSED")),
                ("elapsedTimeMs", Value::U32(1_000)),
                ("shuffleMode", coded(1, "SONGS")),
                ("repeatMode", coded(2, "ALL")),
                ("appName", Value::Str("Music".into())),
            ],
        );
    }

    #[test]
    fn call_state_communications_and_power_updates_decode() {
        let call = CarPlayDataMessages::decode(&build(0x4155, |body| {
            body.string(0, "+15551234567");
            body.string(1, "Alice");
            body.u8(2, 2);
            body.u8(3, 1);
            body.string(4, "call-1");
            body.string(7, "mobile");
            body.u8(8, 1);
        }))
        .unwrap();
        assert_values(
            &call,
            vec![
                ("remoteId", Value::Str("+15551234567".into())),
                ("displayName", Value::Str("Alice".into())),
                ("status", coded(2, "RINGING")),
                ("direction", coded(1, "INCOMING")),
                ("callUuid", Value::Str("call-1".into())),
                ("label", Value::Str("mobile".into())),
                ("service", coded(1, "TELEPHONY")),
            ],
        );

        let communications = CarPlayDataMessages::decode(&build(0x4158, |body| {
            body.u8(0, 4);
            body.u8(1, 4);
            body.string(3, "");
            body.string(4, "UA-KYIVSTAR");
            body.bool(5, true);
            body.u8(9, 1);
        }))
        .unwrap();
        assert_values(
            &communications,
            vec![
                ("signalStrength", Value::U8(4)),
                ("registrationStatus", coded(4, "REGISTERED_HOME")),
                ("carrierName", Value::Str(String::new())),
                ("carrierId", Value::Str("UA-KYIVSTAR".into())),
                ("telephonyEnabled", Value::Bool(true)),
                ("currentCallCount", Value::U8(1)),
            ],
        );

        let power = CarPlayDataMessages::decode(&build(0xae01, |body| {
            body.bool(4, false);
            body.u8(5, 1);
            body.u16(6, 37);
        }))
        .unwrap();
        assert_values(
            &power,
            vec![
                ("isExternalChargerConnected", Value::Bool(false)),
                ("batteryChargingState", coded(1, "CHARGING")),
                ("batteryChargeLevel", Value::U16(37)),
            ],
        );
    }

    #[test]
    fn unknown_and_malformed_parameters_are_kept_raw() {
        let fields = CarPlayDataMessages::decode(&build(0xae01, |body| {
            body.u8(6, 3);
            body.u8(5, 9);
            body.raw(99, &[1, 2]);
        }))
        .unwrap();

        assert_values(
            &fields,
            vec![("batteryChargingState", Value::Coded(CodedValue { code: 9, name: None }))],
        );
        let unknown: Vec<(u16, Vec<u8>)> = fields
            .unknown
            .iter()
            .map(|parameter| (parameter.id(), parameter.payload().to_vec()))
            .collect();
        assert_eq!(vec![(6, vec![3]), (99, vec![1, 2])], unknown);
    }

    #[test]
    fn strings_without_their_terminating_nul_still_decode() {
        let frame = build(0x5201, |body| {
            body.raw(3, b"Elm");
        });

        assert_eq!(
            Some(&Value::Str("Elm".into())),
            CarPlayDataMessages::decode(&frame).unwrap().get("currentRoadName")
        );
    }

    #[test]
    fn a_data_message_without_a_schema_is_named_and_left_undecoded() {
        let payload = build(0x4171, |body| {
            body.string(0, "x");
        })
        .payload()
        .to_vec();
        let frame = Iap2Frame::new(0x4171, payload).unwrap();

        assert!(CarPlayDataMessages::is_data(0x4171));
        assert_eq!("ListUpdate", CarPlayDataMessages::name(0x4171));
        assert_eq!(None, CarPlayDataMessages::decode(&frame));
    }

    #[test]
    fn a_message_without_any_name_is_named_by_its_id() {
        assert_eq!("0x50ff", CarPlayDataMessages::name(0x50ff));
    }

    #[test]
    fn a_body_that_is_not_a_parameter_list_is_left_undecoded() {
        let frame = Iap2Frame::new(0x5201, vec![0, 9, 0]).unwrap();

        assert_eq!(None, CarPlayDataMessages::decode(&frame));
    }

    #[test]
    fn authentication_identification_and_wifi_messages_are_not_data() {
        let secrets = [
            Iap2Endpoints::ACCESSORY_WIFI_CONFIGURATION.id,
            Iap2Endpoints::CARPLAY_START_SESSION.id,
            0x5701,
            0x1d01,
            0xaa00,
            0xaa01,
            0xaa02,
            0xaa03,
            0xaa04,
            0xaa05,
        ];
        for id in secrets {
            assert!(!CarPlayDataMessages::is_data(id), "0x{id:x}");
        }
        for id in [0x5001, 0x5201, 0x5202, 0x5204, 0x4155, 0x4158, 0x4171, 0xae01] {
            assert!(CarPlayDataMessages::is_data(id), "0x{id:x}");
        }
        let start: Result<Iap2Frame, Iap2Error> = Iap2ControlMessages::start_now_playing_updates();
        assert!(CarPlayDataMessages::is_data(start.unwrap().message_id()));
    }

    #[test]
    fn route_guidance_update_decodes_every_documented_field() {
        let frame = build(0x5201, |body| {
            body.u16_list(0, &[42]);
            body.u8(1, 1);
            body.u8(2, 2);
            body.string(3, "Main Street");
            body.string(4, "Home");
            body.u64(5, 1_790_000_000);
            body.u64(6, 600);
            body.u32(7, 5_400);
            body.string(8, "5.4");
            body.u8(9, 0);
            body.u32(10, 150);
            body.string(11, "150");
            body.u8(12, 2);
            body.u16_list(13, &[3, 4]);
            body.u16(14, 12);
            body.bool(15, true);
            body.u16(16, 1);
            body.u16(17, 3);
            body.bool(18, true);
            body.string(19, "Maps");
            body.bool(20, true);
        });

        let fields = CarPlayDataMessages::decode(&frame).unwrap();

        assert_values(
            &fields,
            vec![
                ("displayComponentIds", Value::U16List(vec![42])),
                ("routeGuidanceState", coded(1, "ROUTE_SET")),
                ("maneuverState", coded(2, "PREPARE")),
                ("currentRoadName", Value::Str("Main Street".into())),
                ("destinationName", Value::Str("Home".into())),
                ("estimatedTimeOfArrival", Value::U64(1_790_000_000)),
                ("timeRemainingToDestination", Value::U64(600)),
                ("distanceRemaining", Value::U32(5_400)),
                ("distanceRemainingDisplayStr", Value::Str("5.4".into())),
                ("distanceRemainingDisplayUnits", coded(0, "KILOMETERS")),
                ("distanceToNextManeuver", Value::U32(150)),
                ("distanceToNextManeuverDisplayStr", Value::Str("150".into())),
                ("distanceToNextManeuverDisplayUnits", coded(2, "METERS")),
                ("currentManeuverList", Value::U16List(vec![3, 4])),
                ("maneuverCount", Value::U16(12)),
                ("visibleInApp", Value::Bool(true)),
                ("laneGuidanceIndex", Value::U16(1)),
                ("laneGuidanceTotalCount", Value::U16(3)),
                ("laneGuidanceShowing", Value::Bool(true)),
                ("sourceName", Value::Str("Maps".into())),
                ("sourceSupportsRouteGuidance", Value::Bool(true)),
            ],
        );
        assert!(fields.unknown.is_empty());
        assert_eq!("RouteGuidanceUpdate", CarPlayDataMessages::name(0x5201));
    }

    #[test]
    fn maneuver_update_decodes_the_junction_angles() {
        let frame = build(0x5202, |body| {
            body.u16(1, 3);
            body.string(2, "Turn right onto Oak Avenue");
            body.u8(3, 2);
            body.string(4, "Oak Avenue");
            body.u32(5, 300);
            body.u8(8, 0);
            body.u8(9, 1);
            body.i16(10, -90);
            body.i16(10, 0);
            body.i16(10, 90);
            body.i16(11, 90);
        });

        let values = CarPlayDataMessages::decode(&frame).unwrap();

        assert_eq!(Some(&Value::U16(3)), values.get("index"));
        assert_eq!(
            Some(&Value::Str("Turn right onto Oak Avenue".into())),
            values.get("maneuverDescription")
        );
        assert_eq!(Some(&coded(2, "RIGHT_TURN")), values.get("maneuverType"));
        assert_eq!(
            Some(&Value::Str("Oak Avenue".into())),
            values.get("afterManeuverRoadName")
        );
        assert_eq!(Some(&Value::U32(300)), values.get("distanceBetweenManeuver"));
        assert_eq!(Some(&coded(0, "RIGHT")), values.get("drivingSide"));
        assert_eq!(Some(&coded(1, "ROUNDABOUT")), values.get("junctionType"));
        assert_eq!(
            Some(&Value::I16List(vec![-90, 0, 90])),
            values.get("junctionElementAngles")
        );
        assert_eq!(Some(&Value::I16(90)), values.get("junctionElementExitAngle"));
    }

    #[test]
    fn lane_guidance_decodes_its_lanes_and_keeps_the_raw_bytes() {
        let frame = build(0x5204, |body| {
            body.u16(1, 2);
            body.group(2, |lane| {
                lane.u16(0, 0);
                lane.u8(1, 0);
                lane.i16(2, -45);
            });
            body.group(2, |lane| {
                lane.u16(0, 1);
                lane.u8(1, 2);
                lane.i16(2, 0);
                lane.i16(2, 90);
                lane.i16(3, 90);
            });
            body.string(3, "Use the right lane");
        });

        let values = CarPlayDataMessages::decode(&frame).unwrap();
        let Some(Value::Groups(lanes)) = values.get("laneInformation") else {
            panic!("{:?}", values.get("laneInformation"));
        };

        assert_eq!(Some(&Value::U16(2)), values.get("laneGuidanceIndex"));
        assert_eq!(2, lanes.len());
        assert_values(
            &lanes[0],
            vec![
                ("position", Value::U16(0)),
                ("status", coded(0, "NOT_GOOD")),
                ("angles", Value::I16List(vec![-45])),
            ],
        );
        assert_values(
            &lanes[1],
            vec![
                ("position", Value::U16(1)),
                ("status", coded(2, "PREFERRED")),
                ("angles", Value::I16List(vec![0, 90])),
                ("highlightAngle", Value::I16(90)),
            ],
        );
        assert_eq!(
            Some(&Value::Str("Use the right lane".into())),
            values.get("laneGuidanceDescription")
        );
        assert!(CarPlayDataMessages::keeps_raw_bytes(0x5204));
        assert!(!CarPlayDataMessages::keeps_raw_bytes(0x5201));
    }

    #[test]
    fn a_lanes_angles_may_also_come_packed_into_one_parameter() {
        let frame = build(0x5204, |body| {
            body.u16(1, 0);
            body.group(2, |lane| {
                lane.u16(0, 0);
                lane.u8(1, 1);
                lane.raw(2, &[0, 0, 0xFF, 0xD3]);
                lane.i16(2, 45);
            });
        });

        let values = CarPlayDataMessages::decode(&frame).unwrap();
        let Some(Value::Groups(lanes)) = values.get("laneInformation") else {
            panic!("{:?}", values.get("laneInformation"));
        };

        assert_eq!(1, lanes.len());
        assert_eq!(Some(&Value::I16List(vec![0, -45, 45])), lanes[0].get("angles"));
    }
}
