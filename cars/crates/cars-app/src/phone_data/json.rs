// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use cars_session::data::types::{
    Artwork, Call, Communications, KtEnum, Lane, LaneGuidance, Maneuver, NowPlaying, PhoneDataEvent, Power,
    RouteGuidance,
};
use serde_json::{Value, json};

/// One `--data-json` line: `{"event": ..., "time_ms": ..., <the event's values>}`, names in snake_case and
/// enumerations as lowercase snake_case strings, absent values as null.
pub fn event_line(event: &PhoneDataEvent, time_ms: u64) -> Value {
    let (name, mut values) = match event {
        PhoneDataEvent::RouteChanged { route } => ("route", json!({ "route": route.as_ref().map(route_json) })),
        PhoneDataEvent::LanesChanged { lanes } => ("lanes", json!({ "lanes": lanes.as_ref().map(lanes_json) })),
        PhoneDataEvent::NowPlayingChanged { now_playing } => (
            "now_playing",
            json!({ "now_playing": now_playing.as_ref().map(now_playing_json) }),
        ),
        PhoneDataEvent::ArtworkChanged { artwork } => ("artwork", json!({ "artwork": artwork_json(artwork) })),
        PhoneDataEvent::CallChanged { call, calls } => (
            "call",
            json!({ "call": call_json(call), "calls": calls.iter().map(call_json).collect::<Vec<_>>() }),
        ),
        PhoneDataEvent::CommunicationsChanged { communications } => (
            "communications",
            json!({ "communications": communications.as_ref().map(communications_json) }),
        ),
        PhoneDataEvent::PowerChanged { power } => ("power", json!({ "power": power.as_ref().map(power_json) })),
        PhoneDataEvent::Cleared => ("cleared", json!({})),
    };
    let mut line = json!({ "event": name, "time_ms": time_ms });
    if let (Some(line), Some(values)) = (line.as_object_mut(), values.as_object_mut()) {
        line.append(values);
    }
    line
}

fn name<T: KtEnum>(value: Option<T>) -> Value {
    value.map_or(Value::Null, |value| Value::String(value.kt_name().to_lowercase()))
}

fn route_json(route: &RouteGuidance) -> Value {
    json!({
        "state": name(route.state),
        "maneuver_state": name(route.maneuver_state),
        "current_road": route.current_road,
        "destination": route.destination,
        "arrival_epoch_seconds": route.arrival_epoch_seconds,
        "remaining_seconds": route.remaining_seconds,
        "remaining_meters": route.remaining_meters,
        "remaining_text": route.remaining_text,
        "remaining_units": name(route.remaining_units),
        "distance_to_maneuver_meters": route.distance_to_maneuver_meters,
        "distance_to_maneuver_text": route.distance_to_maneuver_text,
        "distance_to_maneuver_units": name(route.distance_to_maneuver_units),
        "current_maneuver_indexes": route.current_maneuver_indexes,
        "maneuver_count": route.maneuver_count,
        "visible_in_app": route.visible_in_app,
        "lane_guidance_index": route.lane_guidance_index,
        "lane_guidance_total": route.lane_guidance_total,
        "lane_guidance_showing": route.lane_guidance_showing,
        "source_name": route.source_name,
        "next_maneuver": route.next_maneuver.as_ref().map(maneuver_json),
        "current_maneuvers": route.current_maneuvers.iter().map(maneuver_json).collect::<Vec<_>>(),
    })
}

fn maneuver_json(maneuver: &Maneuver) -> Value {
    let kind = maneuver.maneuver_type();
    json!({
        "index": maneuver.index,
        "type_code": maneuver.type_code,
        "type": name(kind),
        "roundabout_exit": kind.and_then(|kind| kind.roundabout_exit()),
        "description": maneuver.description,
        "after_road": maneuver.after_road,
        "distance_between_meters": maneuver.distance_between_meters,
        "distance_between_text": maneuver.distance_between_text,
        "distance_between_units": name(maneuver.distance_between_units),
        "driving_side": name(maneuver.driving_side),
        "junction_type": name(maneuver.junction_type),
        "junction_angles": maneuver.junction_angles,
        "exit_angle": maneuver.exit_angle,
    })
}

fn lanes_json(lanes: &LaneGuidance) -> Value {
    json!({
        "index": lanes.index,
        "description": lanes.description,
        "lanes": lanes.lanes.iter().map(lane_json).collect::<Vec<_>>(),
    })
}

fn lane_json(lane: &Lane) -> Value {
    json!({
        "position": lane.position,
        "status": name(lane.status()),
        "angles": lane.angles,
        "highlight_angle": lane.highlight_angle,
        "direction": lane.direction(),
    })
}

fn now_playing_json(song: &NowPlaying) -> Value {
    json!({
        "title": song.title,
        "artist": song.artist,
        "album": song.album,
        "album_artist": song.album_artist,
        "genre": song.genre,
        "composer": song.composer,
        "duration_ms": song.duration_millis,
        "elapsed_ms": song.elapsed_millis,
        "status": name(song.status),
        "playing": song.playing,
        "track_number": song.track_number,
        "track_count": song.track_count,
        "disc_number": song.disc_number,
        "disc_count": song.disc_count,
        "queue_index": song.queue_index,
        "queue_count": song.queue_count,
        "shuffle": name(song.shuffle),
        "repeat": name(song.repeat),
        "app_name": song.app_name,
        "app_bundle_id": song.app_bundle_id,
        "artwork_transfer_id": song.artwork_transfer_id,
    })
}

fn artwork_json(artwork: &Artwork) -> Value {
    json!({
        "transfer_id": artwork.transfer_id,
        "size": artwork.size(),
        "data_base64": STANDARD.encode(artwork.bytes()),
    })
}

fn call_json(call: &Call) -> Value {
    json!({
        "id": call.id,
        "remote_id": call.remote_id,
        "display_name": call.display_name,
        "status": name(call.status),
        "direction": name(call.direction),
        "label": call.label,
        "service": name(call.service),
        "conferenced": call.conferenced,
        "conference_group": call.conference_group,
        "disconnect_reason": name(call.disconnect_reason),
    })
}

fn communications_json(communications: &Communications) -> Value {
    json!({
        "signal_strength": communications.signal_strength,
        "registration": name(communications.registration),
        "airplane_mode": communications.airplane_mode,
        "carrier": communications.carrier,
        "telephony_enabled": communications.telephony_enabled,
        "facetime_audio_enabled": communications.face_time_audio_enabled,
        "facetime_video_enabled": communications.face_time_video_enabled,
        "muted": communications.muted,
        "call_count": communications.call_count,
        "voicemail_count": communications.voicemail_count,
    })
}

fn power_json(power: &Power) -> Value {
    json!({
        "charge_level": power.charge_level,
        "battery_percent": power.battery_percent(),
        "charging_state": name(power.charging_state),
        "external_charger_connected": power.external_charger_connected,
    })
}
