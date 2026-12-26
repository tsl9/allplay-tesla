// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/data/PhoneDataTypes.kt).

use std::fmt::{self, Display, Formatter};

/// An enumeration whose Kotlin names (SCREAMING_SNAKE) are what the data log and the transcripts print.
pub trait KtEnum: Copy + PartialEq + fmt::Debug + 'static {
    const ALL: &'static [Self];

    fn kt_name(self) -> String {
        screaming_snake(&format!("{self:?}"))
    }
}

fn screaming_snake(camel: &str) -> String {
    let chars: Vec<char> = camel.chars().collect();
    let mut out = String::with_capacity(chars.len() + 4);
    for (index, &c) in chars.iter().enumerate() {
        if index > 0 {
            let previous = chars[index - 1];
            let next = chars.get(index + 1).copied();
            let boundary = if c.is_ascii_uppercase() {
                previous.is_ascii_lowercase()
                    || previous.is_ascii_digit()
                    || (previous.is_ascii_uppercase() && next.is_some_and(|n| n.is_ascii_lowercase()))
            } else if c.is_ascii_digit() {
                previous.is_ascii_alphabetic()
            } else {
                false
            };
            if boundary {
                out.push('_');
            }
        }
        out.push(c.to_ascii_uppercase());
    }
    out
}

macro_rules! kt_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        $vis enum $name {
            $($variant),+
        }

        impl KtEnum for $name {
            const ALL: &'static [Self] = &[$(Self::$variant),+];
        }

        impl Display for $name {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                f.write_str(&self.kt_name())
            }
        }
    };
}

macro_rules! kt_coded_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident = $code:expr),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        $vis enum $name {
            $($variant = $code),+
        }

        impl KtEnum for $name {
            const ALL: &'static [Self] = &[$(Self::$variant),+];
        }

        impl $name {
            pub const PAIRS: &'static [(u8, Self)] = &[$(($code, Self::$variant)),+];

            pub fn code(self) -> u8 {
                self as u8
            }
        }

        impl Display for $name {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                f.write_str(&self.kt_name())
            }
        }
    };
}

/// Kotlin's `toString` of a nullable, a list or a plain value, as the transcripts print them.
pub struct Kt<'a, T: ?Sized>(pub &'a T);

impl<T: Display> Display for Kt<'_, Option<T>> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("null"),
        }
    }
}

impl<T: Display> Display for Kt<'_, [T]> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        for (index, value) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            value.fmt(f)?;
        }
        f.write_str("]")
    }
}

kt_enum! {
    /// RouteGuidanceState (0x5201 parameter 1).
    pub enum RouteGuidanceState { NoRouteSet, RouteSet, Arrived, Loading, Locating, Rerouting, ProceedToRoute }
}

kt_enum! {
    /// ManeuverState (0x5201 parameter 2): how close the next maneuver is.
    pub enum ManeuverState { Continue, Initial, Prepare, Execute }
}

kt_enum! {
    /// The units of the iPhone's own distance text.
    pub enum DistanceUnits { Kilometers, Miles, Meters, Yards, Feet }
}

kt_enum! {
    pub enum DrivingSide { Right, Left }
}

kt_enum! {
    pub enum JunctionType { Intersection, Roundabout }
}

kt_coded_enum! {
    /// RouteGuidanceManeuverType (0x5202 parameter 3), the same codes upstream's BydManeuverCodes and
    /// FceManeuverCodes map to cluster glyphs. 28 to 46 are the exits of a roundabout, first to nineteenth.
    /// Apple's codes are the app's maneuver codes, whatever the phone: the HUD and the MHI2Q renderer draw by them.
    pub enum ManeuverType {
        NoTurn = 0, LeftTurn = 1, RightTurn = 2, StraightAhead = 3, UTurn = 4, FollowRoad = 5, EnterRoundabout = 6,
        ExitRoundabout = 7, OffRamp = 8, OnRamp = 9, ArriveEndOfNavigation = 10, StartRoute = 11,
        ArriveAtDestination = 12, KeepLeft = 13, KeepRight = 14, EnterFerry = 15, ExitFerry = 16, ChangeFerry = 17,
        StartRouteWithUTurn = 18, UTurnAtRoundabout = 19, LeftTurnAtEnd = 20, RightTurnAtEnd = 21,
        HighwayOffRampLeft = 22, HighwayOffRampRight = 23, ArriveAtDestinationLeft = 24,
        ArriveAtDestinationRight = 25, UTurnWhenPossible = 26, ArriveEndOfDirections = 27,
        RoundaboutExit1 = 28, RoundaboutExit2 = 29, RoundaboutExit3 = 30, RoundaboutExit4 = 31,
        RoundaboutExit5 = 32, RoundaboutExit6 = 33, RoundaboutExit7 = 34, RoundaboutExit8 = 35,
        RoundaboutExit9 = 36, RoundaboutExit10 = 37, RoundaboutExit11 = 38, RoundaboutExit12 = 39,
        RoundaboutExit13 = 40, RoundaboutExit14 = 41, RoundaboutExit15 = 42, RoundaboutExit16 = 43,
        RoundaboutExit17 = 44, RoundaboutExit18 = 45, RoundaboutExit19 = 46,
        SharpLeftTurn = 47, SharpRightTurn = 48, SlightLeftTurn = 49, SlightRightTurn = 50, ChangeHighway = 51,
        ChangeHighwayLeft = 52, ChangeHighwayRight = 53,
    }
}

impl ManeuverType {
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.iter().copied().find(|value| value.code() == code)
    }

    /// The exit a roundabout maneuver takes, 1 to 19; None for other maneuvers.
    pub fn roundabout_exit(self) -> Option<u8> {
        let code = self.code();
        (28..=46).contains(&code).then(|| code - 27)
    }
}

kt_coded_enum! {
    /// A lane's state in LaneGuidanceInfoUpdate (0x5204); Apple's codes are what the MHI2Q renderer draws by.
    pub enum LaneStatus { NotGood = 0, Good = 1, Preferred = 2 }
}

impl LaneStatus {
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.iter().copied().find(|value| value.code() == code)
    }
}

kt_enum! {
    pub enum PlaybackStatus { Stopped, Playing, Paused, SeekForward, SeekBackward }
}

kt_enum! {
    pub enum ShuffleMode { Off, Songs, Albums }
}

kt_enum! {
    pub enum RepeatMode { Off, One, All }
}

kt_enum! {
    pub enum CallStatus { Disconnected, Sending, Ringing, Connecting, Active, Held, Disconnecting }
}

kt_enum! {
    pub enum CallDirection { Unknown, Incoming, Outgoing }
}

kt_enum! {
    pub enum CallService { Unknown, Telephony, FacetimeAudio, FacetimeVideo }
}

kt_enum! {
    pub enum DisconnectReason { Ended, Declined, Failed }
}

kt_enum! {
    pub enum RegistrationStatus {
        Unknown, NotRegistered, Searching, Denied, RegisteredHome, RegisteredRoaming, EmergencyCallsOnly,
    }
}

kt_enum! {
    pub enum BatteryChargingState { Disabled, Charging, Charged }
}

/// One maneuver of the route, from RouteGuidanceManeuverUpdate (0x5202); the iPhone sends each once per route.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Maneuver {
    pub index: u16,
    /// Apple's maneuver type as sent, also when `maneuver_type` does not know it yet.
    pub type_code: Option<u8>,
    pub description: Option<String>,
    /// The road the maneuver turns onto.
    pub after_road: Option<String>,
    pub distance_between_meters: Option<u32>,
    pub distance_between_text: Option<String>,
    pub distance_between_units: Option<DistanceUnits>,
    pub driving_side: Option<DrivingSide>,
    pub junction_type: Option<JunctionType>,
    /// The angles of the junction's roads, in degrees, as the iPhone draws the junction.
    pub junction_angles: Vec<i16>,
    /// The angle of the road the maneuver leaves the junction by.
    pub exit_angle: Option<i16>,
}

impl Maneuver {
    pub fn new(index: u16) -> Self {
        Self {
            index,
            ..Self::default()
        }
    }

    pub fn maneuver_type(&self) -> Option<ManeuverType> {
        self.type_code.and_then(ManeuverType::from_code)
    }
}

impl Display for Maneuver {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Maneuver(index={}, typeCode={}, description={}, afterRoad={}, distanceBetweenMeters={}, \
             distanceBetweenText={}, distanceBetweenUnits={}, drivingSide={}, junctionType={}, junctionAngles={}, \
             exitAngle={})",
            self.index,
            Kt(&self.type_code),
            Kt(&self.description),
            Kt(&self.after_road),
            Kt(&self.distance_between_meters),
            Kt(&self.distance_between_text),
            Kt(&self.distance_between_units),
            Kt(&self.driving_side),
            Kt(&self.junction_type),
            Kt(self.junction_angles.as_slice()),
            Kt(&self.exit_angle),
        )
    }
}

/// The route from RouteGuidanceUpdate (0x5201), each value as last sent, with its maneuvers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteGuidance {
    pub state: Option<RouteGuidanceState>,
    pub maneuver_state: Option<ManeuverState>,
    pub current_road: Option<String>,
    pub destination: Option<String>,
    pub arrival_epoch_seconds: Option<u64>,
    pub remaining_seconds: Option<u64>,
    pub remaining_meters: Option<u32>,
    /// The iPhone's own text for `remaining_meters`, in `remaining_units`.
    pub remaining_text: Option<String>,
    pub remaining_units: Option<DistanceUnits>,
    pub distance_to_maneuver_meters: Option<u32>,
    pub distance_to_maneuver_text: Option<String>,
    pub distance_to_maneuver_units: Option<DistanceUnits>,
    /// The indexes of the maneuvers the iPhone shows now, the next first; briefly empty while it reroutes.
    pub current_maneuver_indexes: Vec<u16>,
    pub maneuver_count: Option<u16>,
    /// Whether the navigation app shows the guidance on the CarPlay screen now (0x5201 parameter 15).
    pub visible_in_app: Option<bool>,
    pub lane_guidance_index: Option<u16>,
    pub lane_guidance_total: Option<u16>,
    pub lane_guidance_showing: Option<bool>,
    /// The navigation app.
    pub source_name: Option<String>,
    /// The maneuver to show, by upstream's BydHudRouteState rules: the first current one, kept through the
    /// iPhone's brief empty lists, gone after 3 s of an empty list, 30 s without a route update, or at the
    /// end of the route. The rules depend on time: `PhoneDataBus::snapshot` brings them up to date.
    pub next_maneuver: Option<Maneuver>,
    /// The current maneuvers whose details have arrived, in the iPhone's order.
    pub current_maneuvers: Vec<Maneuver>,
}

impl Display for RouteGuidance {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RouteGuidance(state={}, maneuverState={}, currentRoad={}, destination={}, arrivalEpochSeconds={}, \
             remainingSeconds={}, remainingMeters={}, remainingText={}, remainingUnits={}, \
             distanceToManeuverMeters={}, distanceToManeuverText={}, distanceToManeuverUnits={}, \
             currentManeuverIndexes={}, maneuverCount={}, visibleInApp={}, laneGuidanceIndex={}, \
             laneGuidanceTotal={}, laneGuidanceShowing={}, sourceName={}, nextManeuver={}, currentManeuvers={})",
            Kt(&self.state),
            Kt(&self.maneuver_state),
            Kt(&self.current_road),
            Kt(&self.destination),
            Kt(&self.arrival_epoch_seconds),
            Kt(&self.remaining_seconds),
            Kt(&self.remaining_meters),
            Kt(&self.remaining_text),
            Kt(&self.remaining_units),
            Kt(&self.distance_to_maneuver_meters),
            Kt(&self.distance_to_maneuver_text),
            Kt(&self.distance_to_maneuver_units),
            Kt(self.current_maneuver_indexes.as_slice()),
            Kt(&self.maneuver_count),
            Kt(&self.visible_in_app),
            Kt(&self.lane_guidance_index),
            Kt(&self.lane_guidance_total),
            Kt(&self.lane_guidance_showing),
            Kt(&self.source_name),
            Kt(&self.next_maneuver),
            Kt(self.current_maneuvers.as_slice()),
        )
    }
}

/// One lane of LaneGuidanceInfoUpdate (0x5204), its angles in degrees, negative to the left.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lane {
    /// Where the lane is across the road, as sent.
    pub position: Option<u16>,
    /// Apple's lane status as sent, also when `status` does not know it.
    pub status_code: Option<u8>,
    /// Every way the lane leads.
    pub angles: Vec<i16>,
    /// The way the route takes from this lane, when the iPhone marks one.
    pub highlight_angle: Option<i16>,
}

impl Lane {
    pub fn status(&self) -> Option<LaneStatus> {
        self.status_code.and_then(LaneStatus::from_code)
    }

    /// The lane's main way: the highlighted angle, else the first, as the MHI2Q project's parser reads it.
    pub fn direction(&self) -> Option<i16> {
        self.highlight_angle.or_else(|| self.angles.first().copied())
    }
}

impl Display for Lane {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Lane(position={}, statusCode={}, angles={}, highlightAngle={})",
            Kt(&self.position),
            Kt(&self.status_code),
            Kt(self.angles.as_slice()),
            Kt(&self.highlight_angle),
        )
    }
}

/// One lane guidance event from LaneGuidanceInfoUpdate (0x5204), the lanes of one place on the route. Its layout is not
/// in upstream and has not been seen from an iPhone (the identification does not declare the message): it is the one
/// the MHI2Q project's parser reads (hook/routeguidance/rgd_tlv.c), and the data log keeps the raw bytes too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaneGuidance {
    pub index: Option<u16>,
    pub lanes: Vec<Lane>,
    pub description: Option<String>,
}

impl Display for LaneGuidance {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "LaneGuidance(index={}, lanes={}, description={})",
            Kt(&self.index),
            Kt(self.lanes.as_slice()),
            Kt(&self.description),
        )
    }
}

/// NowPlayingUpdate (0x5001), each value as last sent: an update carries only what changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NowPlaying {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub duration_millis: Option<u64>,
    pub elapsed_millis: Option<u64>,
    pub status: Option<PlaybackStatus>,
    /// Upstream's reading: true only while `status` is Playing.
    pub playing: bool,
    pub track_number: Option<u16>,
    pub track_count: Option<u16>,
    pub disc_number: Option<u16>,
    pub disc_count: Option<u16>,
    pub queue_index: Option<u32>,
    pub queue_count: Option<u32>,
    pub shuffle: Option<ShuffleMode>,
    pub repeat: Option<RepeatMode>,
    pub app_name: Option<String>,
    pub app_bundle_id: Option<String>,
    /// The file transfer that brings this item's artwork, matching `Artwork::transfer_id`.
    pub artwork_transfer_id: Option<u8>,
}

impl Display for NowPlaying {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "NowPlaying(title={}, artist={}, album={}, albumArtist={}, genre={}, composer={}, durationMillis={}, \
             elapsedMillis={}, status={}, playing={}, trackNumber={}, trackCount={}, discNumber={}, discCount={}, \
             queueIndex={}, queueCount={}, shuffle={}, repeat={}, appName={}, appBundleId={}, \
             artworkTransferId={})",
            Kt(&self.title),
            Kt(&self.artist),
            Kt(&self.album),
            Kt(&self.album_artist),
            Kt(&self.genre),
            Kt(&self.composer),
            Kt(&self.duration_millis),
            Kt(&self.elapsed_millis),
            Kt(&self.status),
            self.playing,
            Kt(&self.track_number),
            Kt(&self.track_count),
            Kt(&self.disc_number),
            Kt(&self.disc_count),
            Kt(&self.queue_index),
            Kt(&self.queue_count),
            Kt(&self.shuffle),
            Kt(&self.repeat),
            Kt(&self.app_name),
            Kt(&self.app_bundle_id),
            Kt(&self.artwork_transfer_id),
        )
    }
}

/// Album artwork from the iAP2 file transfer (Iap2ArtworkTransfer); empty bytes clear it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Artwork {
    pub transfer_id: u8,
    data: Vec<u8>,
}

impl Artwork {
    pub fn new(transfer_id: u8, bytes: &[u8]) -> Self {
        Self {
            transfer_id,
            data: bytes.to_vec(),
        }
    }

    /// The image as the iPhone sent it, usually JPEG.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }
}

impl Display for Artwork {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "Artwork(transferId={}, {} bytes)", self.transfer_id, self.data.len())
    }
}

/// One call from CallStateUpdate (0x4155).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Call {
    /// The call's UUID, or its remote id when the iPhone sends none.
    pub id: String,
    /// The number or address of the other side.
    pub remote_id: Option<String>,
    pub display_name: Option<String>,
    pub status: Option<CallStatus>,
    pub direction: Option<CallDirection>,
    /// The number's label in the contact, such as "mobile".
    pub label: Option<String>,
    pub service: Option<CallService>,
    pub conferenced: Option<bool>,
    pub conference_group: Option<u8>,
    pub disconnect_reason: Option<DisconnectReason>,
}

impl Call {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ..Self::default()
        }
    }

    /// What a call card shows: the contact's name, else the number.
    pub fn name(&self) -> Option<&str> {
        self.display_name.as_deref().or(self.remote_id.as_deref())
    }

    /// The call is over, or about to be: it leaves the bus's calls.
    pub fn ended(&self) -> bool {
        matches!(
            self.status,
            Some(CallStatus::Disconnected) | Some(CallStatus::Disconnecting)
        )
    }
}

impl Display for Call {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Call(id={}, remoteId={}, displayName={}, status={}, direction={}, label={}, service={}, \
             conferenced={}, conferenceGroup={}, disconnectReason={})",
            self.id,
            Kt(&self.remote_id),
            Kt(&self.display_name),
            Kt(&self.status),
            Kt(&self.direction),
            Kt(&self.label),
            Kt(&self.service),
            Kt(&self.conferenced),
            Kt(&self.conference_group),
            Kt(&self.disconnect_reason),
        )
    }
}

/// CommunicationsUpdate (0x4158), each value as last sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Communications {
    /// Signal bars as the iPhone counts them.
    pub signal_strength: Option<u8>,
    pub registration: Option<RegistrationStatus>,
    pub airplane_mode: Option<bool>,
    /// The carrier's name, or its id ("UA-KYIVSTAR") when the iPhone leaves the name empty.
    pub carrier: Option<String>,
    pub telephony_enabled: Option<bool>,
    pub face_time_audio_enabled: Option<bool>,
    pub face_time_video_enabled: Option<bool>,
    pub muted: Option<bool>,
    pub call_count: Option<u8>,
    pub voicemail_count: Option<u8>,
}

impl Display for Communications {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Communications(signalStrength={}, registration={}, airplaneMode={}, carrier={}, telephonyEnabled={}, \
             faceTimeAudioEnabled={}, faceTimeVideoEnabled={}, muted={}, callCount={}, voicemailCount={})",
            Kt(&self.signal_strength),
            Kt(&self.registration),
            Kt(&self.airplane_mode),
            Kt(&self.carrier),
            Kt(&self.telephony_enabled),
            Kt(&self.face_time_audio_enabled),
            Kt(&self.face_time_video_enabled),
            Kt(&self.muted),
            Kt(&self.call_count),
            Kt(&self.voicemail_count),
        )
    }
}

/// The iPhone's battery from PowerUpdate (0xAE01).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Power {
    /// Percent, as sent: an iPhone 15 on iOS 18.6 reported 38 while it showed 37 %.
    pub charge_level: Option<u16>,
    pub charging_state: Option<BatteryChargingState>,
    pub external_charger_connected: Option<bool>,
}

impl Power {
    pub fn battery_percent(&self) -> Option<u16> {
        self.charge_level.map(|level| level.min(100))
    }
}

impl Display for Power {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Power(chargeLevel={}, chargingState={}, externalChargerConnected={})",
            Kt(&self.charge_level),
            Kt(&self.charging_state),
            Kt(&self.external_charger_connected),
        )
    }
}

/// Everything the bus knows, as of its last change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PhoneDataSnapshot {
    pub route: Option<RouteGuidance>,
    /// The current lane event: the one `RouteGuidance::lane_guidance_index` names. Whether to show it is
    /// `RouteGuidance::lane_guidance_showing`'s call.
    pub lanes: Option<LaneGuidance>,
    pub now_playing: Option<NowPlaying>,
    pub artwork: Option<Artwork>,
    /// Calls that have not ended, in the order they started.
    pub calls: Vec<Call>,
    pub communications: Option<Communications>,
    pub power: Option<Power>,
}

/// One change on the bus; the snapshot already holds it when listeners hear of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhoneDataEvent {
    /// The route changed; None when the phone dropped it (the iPhone never does: it sends its end as a state).
    RouteChanged {
        route: Option<RouteGuidance>,
    },
    /// The current lane event changed; None when there is none.
    LanesChanged {
        lanes: Option<LaneGuidance>,
    },
    NowPlayingChanged {
        now_playing: Option<NowPlaying>,
    },
    ArtworkChanged {
        artwork: Artwork,
    },
    /// `call` as updated, also when it ended and has left `calls`.
    CallChanged {
        call: Call,
        calls: Vec<Call>,
    },
    CommunicationsChanged {
        communications: Option<Communications>,
    },
    PowerChanged {
        power: Option<Power>,
    },
    /// The phone's session ended: the snapshot is empty again.
    Cleared,
}

impl Display for PhoneDataEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::RouteChanged { route } => write!(f, "RouteChanged(route={})", Kt(route)),
            Self::LanesChanged { lanes } => write!(f, "LanesChanged(lanes={})", Kt(lanes)),
            Self::NowPlayingChanged { now_playing } => write!(f, "NowPlayingChanged(nowPlaying={})", Kt(now_playing)),
            Self::ArtworkChanged { artwork } => write!(f, "ArtworkChanged(artwork={artwork})"),
            Self::CallChanged { call, calls } => write!(f, "CallChanged(call={call}, calls={})", Kt(calls.as_slice())),
            Self::CommunicationsChanged { communications } => {
                write!(f, "CommunicationsChanged(communications={})", Kt(communications))
            }
            Self::PowerChanged { power } => write!(f, "PowerChanged(power={})", Kt(power)),
            Self::Cleared => f.write_str("Cleared"),
        }
    }
}
