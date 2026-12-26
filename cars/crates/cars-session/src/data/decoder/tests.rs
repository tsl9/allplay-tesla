// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/Iap2DataDecoderTest.kt).

use std::sync::Arc;

use cars_iap2::Iap2ArtworkTransfer;
use parking_lot::Mutex;

use super::fixture::Fixture;
use crate::data::types::{
    Artwork, BatteryChargingState, Call, CallDirection, CallStatus, Communications, DisconnectReason, NowPlaying,
    PhoneDataEvent, PhoneDataSnapshot, PlaybackStatus, Power, ShuffleMode,
};

#[test]
fn now_playing_keeps_what_each_update_leaves_out() {
    let f = Fixture::new();
    f.frame(0x5001, |body| {
        body.group(0, |item| {
            item.string(1, "Song");
            item.u32(4, 215_000);
            item.string(6, "Album");
            item.string(12, "Artist");
            item.string(14, "Band");
            item.u16(7, 4);
            item.u8(26, 7);
        });
        body.group(1, |playback| {
            playback.u8(0, 1);
            playback.u32(1, 1_000);
            playback.u8(5, 1);
            playback.string(7, "Music");
        });
    });
    f.frame(0x5001, |body| {
        body.group(1, |playback| {
            playback.u32(1, 1_500);
        });
    });

    assert_eq!(
        Some(NowPlaying {
            title: Some("Song".into()),
            artist: Some("Artist".into()),
            album: Some("Album".into()),
            album_artist: Some("Band".into()),
            duration_millis: Some(215_000),
            elapsed_millis: Some(1_500),
            status: Some(PlaybackStatus::Playing),
            playing: true,
            track_number: Some(4),
            shuffle: Some(ShuffleMode::Songs),
            app_name: Some("Music".into()),
            artwork_transfer_id: Some(7),
            ..NowPlaying::default()
        }),
        f.last_now_playing()
    );

    f.frame(0x5001, |body| {
        body.group(1, |playback| {
            playback.u8(0, 2);
        });
    });
    let paused = f.last_now_playing().unwrap();
    assert_eq!(Some(PlaybackStatus::Paused), paused.status);
    assert!(!paused.playing);
    assert_eq!(Some("Song".to_string()), f.bus.snapshot().now_playing.unwrap().title);
}

#[test]
fn artwork_arrives_as_bytes() {
    let f = Fixture::new();
    f.decoder.accept_artwork(&Iap2ArtworkTransfer {
        id: 7,
        bytes: vec![1, 2, 3],
    });

    assert_eq!(
        Some(PhoneDataEvent::ArtworkChanged {
            artwork: Artwork::new(7, &[1, 2, 3])
        }),
        f.events.lock().last().cloned()
    );
    assert_eq!(3, f.bus.snapshot().artwork.unwrap().size());
}

#[test]
fn a_call_is_kept_until_it_ends() {
    let f = Fixture::new();
    f.frame(0x4155, |body| {
        body.string(0, "+15551234567");
        body.string(1, "Alice");
        body.u8(2, 2);
        body.u8(3, 1);
        body.string(4, "call-1");
    });
    let ringing = Call {
        remote_id: Some("+15551234567".into()),
        display_name: Some("Alice".into()),
        status: Some(CallStatus::Ringing),
        direction: Some(CallDirection::Incoming),
        ..Call::new("call-1")
    };
    assert_eq!(
        Some(PhoneDataEvent::CallChanged {
            call: ringing.clone(),
            calls: vec![ringing.clone()]
        }),
        f.events.lock().last().cloned()
    );

    f.frame(0x4155, |body| {
        body.u8(2, 4);
        body.string(4, "call-1");
    });
    let active = Call {
        status: Some(CallStatus::Active),
        ..ringing
    };
    assert_eq!(vec![active.clone()], f.bus.snapshot().calls);
    assert_eq!(Some("Alice"), active.name());

    f.frame(0x4155, |body| {
        body.u8(2, 0);
        body.string(4, "call-1");
        body.u8(11, 1);
    });
    let ended = Call {
        status: Some(CallStatus::Disconnected),
        disconnect_reason: Some(DisconnectReason::Declined),
        ..active
    };
    assert_eq!(
        Some(PhoneDataEvent::CallChanged {
            call: ended,
            calls: Vec::new()
        }),
        f.events.lock().last().cloned()
    );
    assert!(f.bus.snapshot().calls.is_empty());
}

#[test]
fn communications_and_power_keep_their_last_values() {
    let f = Fixture::new();
    f.frame(0x4158, |body| {
        body.u8(0, 3);
        body.string(3, "Carrier");
        body.bool(5, true);
    });
    f.frame(0x4158, |body| {
        body.u8(0, 4);
    });
    assert_eq!(
        Some(PhoneDataEvent::CommunicationsChanged {
            communications: Some(Communications {
                signal_strength: Some(4),
                carrier: Some("Carrier".into()),
                telephony_enabled: Some(true),
                ..Communications::default()
            })
        }),
        f.events.lock().last().cloned()
    );

    f.frame(0xae01, |body| {
        body.bool(4, true);
        body.u8(5, 1);
        body.u16(6, 37);
    });
    let Some(PhoneDataEvent::PowerChanged { power: Some(power) }) = f.events.lock().last().cloned() else {
        panic!("{:?}", f.events.lock().last());
    };
    assert_eq!(
        Power {
            charge_level: Some(37),
            charging_state: Some(BatteryChargingState::Charging),
            external_charger_connected: Some(true)
        },
        power
    );
    // The iPhone sends percent: 38 in the data log while it showed 37 %.
    assert_eq!(Some(37), power.battery_percent());
}

// The iPhone 15 on iOS 18.6 leaves the carrier name empty and names the carrier in parameter 4.
#[test]
fn the_carrier_falls_back_to_the_carrier_id() {
    let f = Fixture::new();
    f.frame(0x4158, |body| {
        body.string(3, "");
        body.string(4, "UA-KYIVSTAR");
    });
    let Some(PhoneDataEvent::CommunicationsChanged {
        communications: Some(communications),
    }) = f.events.lock().last().cloned()
    else {
        panic!("{:?}", f.events.lock().last());
    };
    assert_eq!(Some("UA-KYIVSTAR".to_string()), communications.carrier);
}

#[test]
fn an_update_that_changes_nothing_raises_no_event() {
    let f = Fixture::new();
    for _ in 0..2 {
        f.frame(0xae01, |body| {
            body.u16(6, 100);
        });
    }
    f.frame(0x4171, |body| {
        body.string(0, "list");
    });

    assert_eq!(1, f.events.lock().len());
}

#[test]
fn a_listener_that_leaves_hears_nothing_more_and_one_that_fails_does_not_stop_the_others() {
    let f = Fixture::new();
    let heard: Arc<Mutex<Vec<PhoneDataEvent>>> = Arc::new(Mutex::new(Vec::new()));
    f.bus.add_listener(|_| panic!("listener failed"));
    let sink = Arc::clone(&heard);
    let registration = f.bus.add_listener(move |event| sink.lock().push(event.clone()));
    f.frame(0xae01, |body| {
        body.u16(6, 100);
    });
    registration.close();
    f.frame(0xae01, |body| {
        body.u16(6, 200);
    });

    assert_eq!(1, heard.lock().len());
    assert_eq!(2, f.events.lock().len());
}

#[test]
fn the_end_of_a_session_empties_the_snapshot() {
    let f = Fixture::new();
    f.frame(0xae01, |body| {
        body.u16(6, 100);
    });
    f.frame(0x4158, |body| {
        body.string(3, "Carrier");
    });

    f.decoder.clear();

    assert_eq!(Some(PhoneDataEvent::Cleared), f.events.lock().last().cloned());
    assert_eq!(PhoneDataSnapshot::default(), f.bus.snapshot());
}

#[test]
fn a_listener_may_read_the_snapshot_while_the_decoder_feeds_the_bus() {
    let f = Fixture::new();
    let bus = Arc::clone(&f.bus);
    let seen: Arc<Mutex<Vec<PhoneDataSnapshot>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    f.bus.add_listener(move |_| sink.lock().push(bus.snapshot()));

    f.frame(0xae01, |body| {
        body.u16(6, 100);
    });
    f.frame(0x5201, |body| {
        body.u8(1, 1);
    });

    let seen = seen.lock();
    assert_eq!(2, seen.len());
    assert_eq!(Some(100), seen[0].power.as_ref().and_then(|power| power.charge_level));
    assert!(seen[1].route.is_some());
}
