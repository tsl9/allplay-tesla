// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/Iap2DataDecoder.kt) and DiPlay (com/shilapi/xcertplay/hud/BydHudRouteState.kt).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Instant;

use cars_iap2::{Iap2ArtworkTransfer, Iap2Frame};
use parking_lot::ReentrantMutex;

use super::bus::PhoneDataBus;
use super::codes::Iap2DataCodes;
use super::merges::lane_guidance;
use super::messages::{CarPlayDataMessages, DecodedFields};
use super::playback_status::CarPlayPlaybackStatus;
use super::types::{
    Artwork, Call, Communications, LaneGuidance, Maneuver, NowPlaying, Power, RouteGuidance, RouteGuidanceState,
};

const ROUTE_GUIDANCE_UPDATE: u16 = 0x5201;
const ROUTE_GUIDANCE_MANEUVER_UPDATE: u16 = 0x5202;
const LANE_GUIDANCE_INFO_UPDATE: u16 = 0x5204;
/// As many lane events as the MHI2Q project keeps (MANEUVER_CACHE_SIZE); the iPhone sends a few at a time.
const MAX_LANE_EVENTS: usize = 32;
const CALL_STATE_UPDATE: u16 = 0x4155;
const COMMUNICATIONS_UPDATE: u16 = 0x4158;
const POWER_UPDATE: u16 = 0xae01;

pub type NanoTime = Arc<dyn Fn() -> u64 + Send + Sync>;

struct State {
    next_maneuver_rules: BydHudRouteState,
    route_values: Option<RouteGuidance>,
    maneuvers: HashMap<u16, Maneuver>,
    active_index: Option<u16>,
    playback: CarPlayPlaybackStatus,
    now_playing_values: NowPlaying,
    /// The lane events the iPhone has sent ahead, by their index, oldest first.
    lane_events: Vec<(u16, LaneGuidance)>,
    /// The calls that have not ended, each as last merged, by the id the bus knows it by.
    calls: HashMap<String, Call>,
    communications: Option<Communications>,
    power: Option<Power>,
}

struct Core {
    bus: Arc<PhoneDataBus>,
    state: ReentrantMutex<RefCell<State>>,
}

/// The iPhone's iAP2 data frames and artwork transfers, from any thread, read into the bus. An update carries only
/// what changed: the values so far are kept here, and the bus gets each value whole.
///
/// Upstream's parsers decide what they already know: BydHudRouteState which maneuver is next (its rules for the
/// iPhone's empty lists and stale routes come from cars), CarPlayPlaybackStatus the song. The rest of each message
/// comes from `CarPlayDataMessages`. The bus is fed under this decoder's lock, so its values never go back to older
/// ones; its listeners run under that lock too.
pub struct Iap2DataDecoder {
    core: Arc<Core>,
}

impl Iap2DataDecoder {
    pub fn new(bus: Arc<PhoneDataBus>) -> Self {
        let origin = Instant::now();
        Self::with_clock(
            bus,
            Arc::new(move || u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)),
        )
    }

    pub fn with_clock(bus: Arc<PhoneDataBus>, nano_time: NanoTime) -> Self {
        let core = Arc::new(Core {
            bus,
            state: ReentrantMutex::new(RefCell::new(State {
                next_maneuver_rules: BydHudRouteState::new(nano_time),
                route_values: None,
                maneuvers: HashMap::new(),
                active_index: None,
                playback: CarPlayPlaybackStatus::new(),
                now_playing_values: NowPlaying::default(),
                lane_events: Vec::new(),
                calls: HashMap::new(),
                communications: None,
                power: None,
            })),
        });
        // Last: the refresh reads the state above. A next maneuver whose time ran out ends at the next snapshot.
        let weak: Weak<Core> = Arc::downgrade(&core);
        core.bus.on_snapshot(move || {
            if let Some(core) = weak.upgrade() {
                let _lock = core.state.lock();
                core.publish_route();
            }
        });
        Self { core }
    }

    pub fn accept(&self, frame: &Iap2Frame) {
        let _lock = self.core.state.lock();
        self.core.accept_locked(frame);
    }

    pub fn accept_artwork(&self, transfer: &Iap2ArtworkTransfer) {
        self.core.bus.artwork(Artwork::new(transfer.id, &transfer.bytes));
    }

    /// The CarPlay session ended: forget everything, here and on the bus.
    pub fn clear(&self) {
        let lock = self.core.state.lock();
        {
            let mut state = lock.borrow_mut();
            state.next_maneuver_rules.clear();
            state.route_values = None;
            state.maneuvers.clear();
            state.active_index = None;
            state.playback.clear_all();
            state.now_playing_values = NowPlaying::default();
            state.lane_events.clear();
            state.calls.clear();
            state.communications = None;
            state.power = None;
        }
        self.core.bus.clear();
    }
}

impl Core {
    fn accept_locked(&self, frame: &Iap2Frame) {
        let id = frame.message_id();
        {
            let lock = self.state.lock();
            let mut state = lock.borrow_mut();
            if id == ROUTE_GUIDANCE_UPDATE || id == ROUTE_GUIDANCE_MANEUVER_UPDATE {
                state.next_maneuver_rules.accept(id, frame.payload());
            }
            if id == CarPlayPlaybackStatus::NOW_PLAYING_UPDATE {
                state.playback.accept_update(frame);
            }
        }
        let Some(fields) = CarPlayDataMessages::decode(frame) else {
            return;
        };
        match id {
            ROUTE_GUIDANCE_UPDATE => self.accept_route(&fields),
            ROUTE_GUIDANCE_MANEUVER_UPDATE => {
                let Some(index) = fields.u16("index", None) else {
                    return;
                };
                {
                    let lock = self.state.lock();
                    let mut state = lock.borrow_mut();
                    let merged = state
                        .maneuvers
                        .get(&index)
                        .cloned()
                        .unwrap_or_else(|| Maneuver::new(index))
                        .merged(&fields);
                    state.maneuvers.insert(index, merged);
                }
                self.publish_route();
            }
            LANE_GUIDANCE_INFO_UPDATE => self.accept_lane_event(&fields),
            CarPlayPlaybackStatus::NOW_PLAYING_UPDATE => {
                let now_playing = {
                    let lock = self.state.lock();
                    let mut state = lock.borrow_mut();
                    state.now_playing_values = state.now_playing_values.merged(&fields);
                    let song = state.playback.now_playing();
                    NowPlaying {
                        title: song.title,
                        artist: song.artist,
                        album: song.album,
                        duration_millis: song.duration_millis,
                        elapsed_millis: song.elapsed_millis,
                        playing: song.playing,
                        app_name: song.source_app,
                        artwork_transfer_id: song.artwork_transfer_id,
                        ..state.now_playing_values.clone()
                    }
                };
                self.bus.now_playing(Some(now_playing));
            }
            CALL_STATE_UPDATE => self.accept_call(&fields),
            COMMUNICATIONS_UPDATE => {
                let communications = {
                    let lock = self.state.lock();
                    let mut state = lock.borrow_mut();
                    let merged = state.communications.clone().unwrap_or_default().merged(&fields);
                    state.communications = Some(merged.clone());
                    merged
                };
                self.bus.communications(Some(communications));
            }
            POWER_UPDATE => {
                let power = {
                    let lock = self.state.lock();
                    let mut state = lock.borrow_mut();
                    let merged = state.power.clone().unwrap_or_default().merged(&fields);
                    state.power = Some(merged.clone());
                    merged
                };
                self.bus.power(Some(power));
            }
            _ => {}
        }
    }

    fn accept_route(&self, fields: &DecodedFields) {
        {
            let lock = self.state.lock();
            let mut state = lock.borrow_mut();
            let route_state = fields.coded("routeGuidanceState", Iap2DataCodes::ROUTE_GUIDANCE_STATE, None);
            if matches!(
                route_state,
                Some(RouteGuidanceState::NoRouteSet) | Some(RouteGuidanceState::Arrived)
            ) {
                state.maneuvers.clear();
                state.active_index = None;
                state.route_values = Some(RouteGuidance::default().merged(fields));
            } else {
                let values = state.route_values.clone().unwrap_or_default().merged(fields);
                if let Some(first) = values.current_maneuver_indexes.first() {
                    state.active_index = Some(*first);
                }
                state.route_values = Some(values);
            }
            // The MHI2Q project's lane cache (hook/routeguidance/rgd_hook.c): a route reset forgets the lane events,
            // and the iPhone never needs one below the current index again.
            if route_state == Some(RouteGuidanceState::NoRouteSet) {
                state.lane_events.clear();
            }
            if fields.has("laneGuidanceIndex") {
                let current = state.route_values.as_ref().and_then(|route| route.lane_guidance_index);
                if let Some(current) = current {
                    state.lane_events.retain(|(index, _)| *index >= current);
                }
            }
        }
        self.publish_route();
        self.publish_lanes();
    }

    fn accept_lane_event(&self, fields: &DecodedFields) {
        let event = lane_guidance(fields);
        let Some(index) = event.index else {
            return;
        };
        {
            let lock = self.state.lock();
            let mut state = lock.borrow_mut();
            let known = state.lane_events.iter().position(|(held, _)| *held == index);
            // Full: the oldest event goes, never the current one.
            if known.is_none() && state.lane_events.len() >= MAX_LANE_EVENTS {
                let current = state.route_values.as_ref().and_then(|route| route.lane_guidance_index);
                if let Some(oldest) = state.lane_events.iter().position(|(held, _)| Some(*held) != current) {
                    state.lane_events.remove(oldest);
                }
            }
            match state.lane_events.iter().position(|(held, _)| *held == index) {
                Some(position) => state.lane_events[position].1 = event,
                None => state.lane_events.push((index, event)),
            }
        }
        self.publish_lanes();
    }

    /// The route with its maneuvers; nothing before the first route update.
    fn publish_route(&self) {
        let route = {
            let lock = self.state.lock();
            let state = lock.borrow();
            let Some(values) = state.route_values.clone() else {
                return;
            };
            let showing = state.next_maneuver_rules.current_apple().is_some();
            let next_maneuver = if showing {
                state
                    .active_index
                    .and_then(|index| state.maneuvers.get(&index).cloned())
            } else {
                None
            };
            let current_maneuvers = values
                .current_maneuver_indexes
                .iter()
                .filter_map(|index| state.maneuvers.get(index).cloned())
                .collect();
            RouteGuidance {
                next_maneuver,
                current_maneuvers,
                ..values
            }
        };
        self.bus.route(Some(route));
    }

    /// The lane event the route makes current.
    fn publish_lanes(&self) {
        let lanes = {
            let lock = self.state.lock();
            let state = lock.borrow();
            state
                .route_values
                .as_ref()
                .and_then(|route| route.lane_guidance_index)
                .and_then(|current| {
                    state
                        .lane_events
                        .iter()
                        .find_map(|(index, event)| (*index == current).then(|| event.clone()))
                })
        };
        self.bus.lanes(lanes);
    }

    /// Several calls can exist at once (call waiting); each is known by its UUID, or its number without one.
    fn accept_call(&self, fields: &DecodedFields) {
        let id = fields
            .string("callUuid", None)
            .or_else(|| fields.string("remoteId", None))
            .unwrap_or_default();
        let call = {
            let lock = self.state.lock();
            let mut state = lock.borrow_mut();
            let call = state
                .calls
                .get(&id)
                .cloned()
                .unwrap_or_else(|| Call::new(id.clone()))
                .merged(fields);
            if call.ended() {
                state.calls.remove(&id);
            } else {
                state.calls.insert(id, call.clone());
            }
            call
        };
        self.bus.call(call);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RuleManeuver {
    kind: u8,
    driving_side: u8,
    after_road: String,
}

/// Next maneuver as Apple sent it, for outputs with a richer icon set than the HUD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BydAppleManeuver {
    pub distance_meters: u32,
    pub kind: u8,
    pub driving_side: u8,
    pub road: String,
    pub remaining_seconds: Option<u64>,
    pub remaining_meters: Option<u32>,
    pub arrival_epoch_seconds: Option<u64>,
}

/// Decodes the iAP2 route-guidance subset needed to know which maneuver comes next. The HUD glyph mapping and the
/// dashboard overlay's keep-across-drop mode (`keepAcrossNoRoute`, `holdAcrossDrop`) are not ported: the decoder uses
/// neither.
pub struct BydHudRouteState {
    nano_time: NanoTime,
    stale_route_ns: u64,
    empty_list_hide_ns: u64,
    maneuvers: HashMap<u16, RuleManeuver>,
    route_active: bool,
    active_index: Option<u16>,
    distance_meters: u32,
    current_road: String,
    arrival_epoch_seconds: Option<u64>,
    remaining_seconds: Option<u64>,
    remaining_meters: Option<u32>,
    empty_list_since_ns: Option<u64>,
    last_route_update_ns: Option<u64>,
}

const TLV_HEADER_BYTES: usize = 4;
const STALE_ROUTE_NS: u64 = 30_000_000_000;
const EMPTY_LIST_HIDE_NS: u64 = 3_000_000_000;

impl BydHudRouteState {
    pub const ROUTE_GUIDANCE_UPDATE: u16 = ROUTE_GUIDANCE_UPDATE;
    pub const ROUTE_GUIDANCE_MANEUVER_UPDATE: u16 = ROUTE_GUIDANCE_MANEUVER_UPDATE;

    pub fn new(nano_time: NanoTime) -> Self {
        Self::with_limits(nano_time, STALE_ROUTE_NS, EMPTY_LIST_HIDE_NS)
    }

    pub fn with_limits(nano_time: NanoTime, stale_route_ns: u64, empty_list_hide_ns: u64) -> Self {
        Self {
            nano_time,
            stale_route_ns,
            empty_list_hide_ns,
            maneuvers: HashMap::new(),
            route_active: false,
            active_index: None,
            distance_meters: 0,
            current_road: String::new(),
            arrival_epoch_seconds: None,
            remaining_seconds: None,
            remaining_meters: None,
            empty_list_since_ns: None,
            last_route_update_ns: None,
        }
    }

    pub fn accept(&mut self, message_id: u16, payload: &[u8]) {
        let Some(tlvs) = valid_tlvs(payload) else {
            return;
        };
        match message_id {
            ROUTE_GUIDANCE_UPDATE => self.parse_route_update(&tlvs),
            ROUTE_GUIDANCE_MANEUVER_UPDATE => self.parse_maneuver_update(&tlvs),
            _ => {}
        }
    }

    /// Next maneuver as Apple sent it, for outputs with a richer icon set than the HUD.
    pub fn current_apple(&self) -> Option<BydAppleManeuver> {
        let maneuver = self.active_maneuver()?;
        Some(BydAppleManeuver {
            distance_meters: self.distance_meters,
            kind: maneuver.kind,
            driving_side: maneuver.driving_side,
            road: self.road_for(maneuver),
            remaining_seconds: self.remaining_seconds,
            remaining_meters: self.remaining_meters,
            arrival_epoch_seconds: self.arrival_epoch_seconds,
        })
    }

    pub fn clear(&mut self) -> bool {
        let was_active = self.route_active;
        self.route_active = false;
        self.active_index = None;
        self.distance_meters = 0;
        self.current_road.clear();
        self.arrival_epoch_seconds = None;
        self.remaining_seconds = None;
        self.remaining_meters = None;
        self.empty_list_since_ns = None;
        self.last_route_update_ns = None;
        self.maneuvers.clear();
        was_active
    }

    fn active_maneuver(&self) -> Option<&RuleManeuver> {
        let index = self.active_index.filter(|_| self.route_active)?;
        let updated = self.last_route_update_ns?;
        if (self.nano_time)().saturating_sub(updated) >= self.stale_route_ns {
            return None;
        }
        if let Some(empty_since) = self.empty_list_since_ns
            && (self.nano_time)().saturating_sub(empty_since) >= self.empty_list_hide_ns
        {
            return None;
        }
        self.maneuvers.get(&index)
    }

    // The road the driver turns onto is what the next instruction is about; fall back to the current one.
    fn road_for(&self, maneuver: &RuleManeuver) -> String {
        if maneuver.after_road.is_empty() {
            self.current_road.clone()
        } else {
            maneuver.after_road.clone()
        }
    }

    fn parse_route_update(&mut self, tlvs: &[(u16, &[u8])]) {
        self.last_route_update_ns = Some((self.nano_time)());
        let mut state: Option<u8> = None;
        let mut distance: Option<u32> = None;
        let mut first_maneuver: Option<u16> = None;
        let mut list_present = false;
        for (kind, value) in tlvs {
            let value = *value;
            match *kind {
                0x01 if !value.is_empty() => state = Some(value[0]),
                0x03 => self.current_road = utf8(value),
                0x05 if value.len() >= 8 => {
                    self.arrival_epoch_seconds = Some(be_u64(value)).filter(|seconds| (*seconds as i64) > 0);
                }
                0x06 if value.len() >= 8 => {
                    self.remaining_seconds = Some(be_u64(value)).filter(|seconds| (*seconds as i64) >= 0);
                }
                0x07 if value.len() >= 4 => self.remaining_meters = Some(be_u32(value)),
                0x0a if value.len() >= 4 => distance = Some(be_u32(value).min(i32::MAX as u32)),
                0x0d => {
                    list_present = true;
                    if value.len() >= 2 {
                        first_maneuver = Some(be_u16(value));
                    }
                }
                _ => {}
            }
        }

        // Only NoRouteSet (0) and Arrived (2) end the route.
        if state == Some(0) || state == Some(2) {
            self.clear();
            return;
        }
        // The iPhone briefly sends an empty current list every few seconds and while rerouting. Keep the last
        // maneuver (and the cached 0x5202 details, which are never resent) and hide it only if the list stays
        // empty.
        if list_present && first_maneuver.is_none() {
            if self.empty_list_since_ns.is_none() {
                self.empty_list_since_ns = Some((self.nano_time)());
            }
            return;
        }
        if first_maneuver.is_some() {
            self.empty_list_since_ns = None;
        }
        if state.is_some() {
            self.route_active = true;
        }
        if let Some(first) = first_maneuver {
            self.active_index = Some(first);
            self.route_active = true;
        }
        if let Some(distance) = distance {
            self.distance_meters = distance;
        }
    }

    fn parse_maneuver_update(&mut self, tlvs: &[(u16, &[u8])]) {
        let mut index: Option<u16> = None;
        let mut kind: Option<u8> = None;
        let mut driving_side = 0;
        let mut after_road = String::new();
        for (id, value) in tlvs {
            let value = *value;
            match *id {
                0x01 if value.len() >= 2 => index = Some(be_u16(value)),
                0x03 if !value.is_empty() => kind = Some(value[0]),
                0x04 => after_road = utf8(value),
                0x08 if !value.is_empty() => driving_side = value[0],
                _ => {}
            }
        }
        if let (Some(index), Some(kind)) = (index, kind) {
            self.maneuvers.insert(
                index,
                RuleManeuver {
                    kind,
                    driving_side,
                    after_road,
                },
            );
        }
    }
}

/// The parameters of a body made of whole TLVs, or None when a length or the total does not fit.
fn valid_tlvs(data: &[u8]) -> Option<Vec<(u16, &[u8])>> {
    let mut tlvs = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let header = data.get(offset..offset + TLV_HEADER_BYTES)?;
        let length = usize::from(be_u16(header));
        if length < TLV_HEADER_BYTES || length > data.len() - offset {
            return None;
        }
        tlvs.push((be_u16(&header[2..]), &data[offset + TLV_HEADER_BYTES..offset + length]));
        offset += length;
    }
    Some(tlvs)
}

fn be_u16(data: &[u8]) -> u16 {
    data.iter()
        .take(2)
        .fold(0, |value, byte| (value << 8) | u16::from(*byte))
}

fn be_u32(data: &[u8]) -> u32 {
    data.iter()
        .take(4)
        .fold(0, |value, byte| (value << 8) | u32::from(*byte))
}

fn be_u64(data: &[u8]) -> u64 {
    data.iter()
        .take(8)
        .fold(0, |value, byte| (value << 8) | u64::from(*byte))
}

// iAP2 utf8 parameters are NUL-terminated.
fn utf8(data: &[u8]) -> String {
    let end = data.iter().position(|byte| *byte == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).trim().to_string()
}

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod route_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod transcript_tests;
