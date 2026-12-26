// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/Iap2DataTranscriptTest.kt).

//! Characterization: one scripted session of the iPhone's data messages, the frames of the decoder tests and more, and
//! what the decoder and its bus make of them: the events each step raises and the snapshot after it. The expected
//! transcript (testdata/iap2/data-transcript.txt) was recorded from the Kotlin decoder and its bus.

use std::sync::Arc;

use cars_iap2::{Iap2ArtworkTransfer, Iap2Frame};
use parking_lot::Mutex;

use super::fixture::Fixture;
use crate::data::types::Kt;

struct Transcript {
    f: Fixture,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Transcript {
    fn new() -> Self {
        let f = Fixture::new();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        f.bus
            .add_listener(move |event| sink.lock().push(format!("  event {event}")));
        Self { f, lines }
    }

    fn step(&self, name: &str, action: impl FnOnce(&Fixture)) {
        self.lines.lock().push(format!("> {name}"));
        action(&self.f);
        let s = self.f.bus.snapshot();
        self.lines.lock().push(format!(
            "  snapshot route={} lanes={} nowPlaying={} artwork={} calls={} communications={} power={}",
            Kt(&s.route),
            Kt(&s.lanes),
            Kt(&s.now_playing),
            Kt(&s.artwork),
            Kt(s.calls.as_slice()),
            Kt(&s.communications),
            Kt(&s.power),
        ));
    }
}

fn maneuver(f: &Fixture, index: u16, kind: u8, road: &str) {
    f.frame(0x5202, |body| {
        body.u16(1, index);
        body.u8(3, kind);
        body.string(4, road);
        body.u8(8, 0);
    });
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

fn session(t: &Transcript) {
    t.step("maneuvers before their route", |f| {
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
        maneuver(f, 4, 12, "");
    });
    t.step("route update", |f| {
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
    });
    t.step("route carries only what changed", |f| {
        f.frame(0x5201, |body| {
            body.u32(10, 120);
            body.bool(15, false);
        });
    });
    t.step("the same route update again", |f| {
        f.frame(0x5201, |body| {
            body.u32(10, 120);
        });
    });
    t.step("a maneuver without an index", |f| {
        f.frame(0x5202, |body| {
            body.u8(3, 1);
        });
    });
    t.step("a maneuver changes", |f| maneuver(f, 4, 13, "Ring Road"));
    t.step("an empty current list", |f| {
        f.frame(0x5201, |body| {
            body.u16_list(13, &[]);
        });
    });
    t.step("time passes, briefly", |f| f.advance(1_000_000_000));
    t.step("time passes past the empty list's hold", |f| f.advance(2_000_000_000));
    t.step("the list comes back", |f| {
        f.frame(0x5201, |body| {
            body.u16_list(13, &[4]);
        });
    });
    t.step("thirty seconds without a route update", |f| f.advance(30_000_000_000));
    t.step("lane events ahead", |f| {
        lanes(f, Some(4), Some("Keep left"));
        lanes(f, Some(5), None);
        lanes(f, None, None);
    });
    t.step("lanes become current", |f| current_lanes(f, 4));
    t.step("the next lane event", |f| current_lanes(f, 5));
    t.step("a passed lane event", |f| current_lanes(f, 4));
    t.step("a full lane cache", |f| {
        lanes(f, Some(0), None);
        current_lanes(f, 0);
        for index in 1..=32 {
            lanes(f, Some(index), None);
        }
    });
    t.step("its oldest went", |f| current_lanes(f, 1));
    t.step("one kept", |f| current_lanes(f, 2));
    t.step("arrival", |f| {
        maneuver(f, 0, 12, "");
        f.frame(0x5201, |body| {
            body.u8(1, 1);
            body.u16_list(13, &[0]);
        });
        f.frame(0x5201, |body| {
            body.u8(1, 2);
        });
    });
    t.step("a new route, then no route", |f| {
        lanes(f, Some(3), None);
        f.frame(0x5201, |body| {
            body.u8(1, 1);
            body.string(3, "Elm Street");
            body.u16_list(13, &[0]);
        });
        f.frame(0x5201, |body| {
            body.u8(1, 0);
        });
        current_lanes(f, 3);
    });
    t.step("now playing", |f| {
        f.frame(0x5001, |body| {
            body.group(0, |item| {
                item.string(1, "Song");
                item.u32(4, 215_000);
                item.string(6, "Album");
                item.string(12, "Artist");
                item.string(14, "Band");
                item.string(16, "Genre");
                item.string(18, "Composer");
                item.u16(7, 4);
                item.u16(8, 12);
                item.u16(9, 1);
                item.u16(10, 2);
                item.u8(26, 7);
            });
            body.group(1, |playback| {
                playback.u8(0, 1);
                playback.u32(1, 1_000);
                playback.u32(2, 3);
                playback.u32(3, 20);
                playback.u8(5, 1);
                playback.u8(6, 2);
                playback.string(7, "Music");
                playback.string(16, "com.apple.Music");
            });
        });
    });
    t.step("elapsed time", |f| {
        f.frame(0x5001, |body| {
            body.group(1, |playback| {
                playback.u32(1, 1_500);
            });
        });
    });
    t.step("paused", |f| {
        f.frame(0x5001, |body| {
            body.group(1, |playback| {
                playback.u8(0, 2);
            });
        });
    });
    t.step("a title cleared", |f| {
        f.frame(0x5001, |body| {
            body.group(0, |item| {
                item.string(1, "");
            });
        });
    });
    t.step("artwork", |f| {
        f.decoder.accept_artwork(&Iap2ArtworkTransfer {
            id: 7,
            bytes: vec![1, 2, 3],
        });
    });
    t.step("the same artwork", |f| {
        f.decoder.accept_artwork(&Iap2ArtworkTransfer {
            id: 7,
            bytes: vec![1, 2, 3],
        });
    });
    t.step("artwork cleared", |f| {
        f.decoder.accept_artwork(&Iap2ArtworkTransfer {
            id: 7,
            bytes: Vec::new(),
        });
    });
    t.step("a call rings", |f| {
        f.frame(0x4155, |body| {
            body.string(0, "+15551234567");
            body.string(1, "Alice");
            body.u8(2, 2);
            body.u8(3, 1);
            body.string(4, "call-1");
            body.string(7, "mobile");
            body.u8(8, 1);
        });
    });
    t.step("a second call, known by its number", |f| {
        f.frame(0x4155, |body| {
            body.string(0, "+15557654321");
            body.u8(2, 2);
            body.u8(3, 1);
        });
    });
    t.step("the first answered", |f| {
        f.frame(0x4155, |body| {
            body.u8(2, 4);
            body.string(4, "call-1");
            body.bool(9, true);
            body.u8(10, 1);
        });
    });
    t.step("the same again", |f| {
        f.frame(0x4155, |body| {
            body.u8(2, 4);
            body.string(4, "call-1");
        });
    });
    t.step("the first declined", |f| {
        f.frame(0x4155, |body| {
            body.u8(2, 0);
            body.string(4, "call-1");
            body.u8(11, 1);
        });
    });
    t.step("an unknown call ends", |f| {
        f.frame(0x4155, |body| {
            body.u8(2, 6);
            body.string(4, "call-9");
        });
    });
    t.step("communications", |f| {
        f.frame(0x4158, |body| {
            body.u8(0, 3);
            body.u8(1, 4);
            body.bool(2, false);
            body.string(3, "Carrier");
            body.bool(5, true);
            body.bool(8, false);
            body.u8(9, 1);
            body.u8(10, 2);
        });
    });
    t.step("signal changes", |f| {
        f.frame(0x4158, |body| {
            body.u8(0, 4);
        });
    });
    t.step("the carrier falls back to its id", |f| {
        f.frame(0x4158, |body| {
            body.string(3, "");
            body.string(4, "UA-KYIVSTAR");
        });
    });
    t.step("power", |f| {
        f.frame(0xae01, |body| {
            body.bool(4, true);
            body.u8(5, 1);
            body.u16(6, 37);
        });
    });
    t.step("the same power", |f| {
        f.frame(0xae01, |body| {
            body.u16(6, 37);
        });
    });
    t.step("a list, not decoded", |f| {
        f.frame(0x4171, |body| {
            body.string(0, "list");
        });
    });
    t.step("a body that is no parameter list", |f| {
        f.decoder.accept(&Iap2Frame::new(0x5201, vec![0, 9, 0]).unwrap());
    });
    t.step("the session ends", |f| f.decoder.clear());
    t.step("and ends again", |f| f.decoder.clear());
    t.step("a new session's power", |f| {
        f.frame(0xae01, |body| {
            body.u16(6, 100);
        });
    });
    t.step("a new session's maneuver, then route", |f| {
        maneuver(f, 1, 2, "Oak Avenue");
        f.frame(0x5201, |body| {
            body.u8(1, 1);
            body.u16_list(13, &[1]);
        });
    });
}

#[test]
fn a_scripted_session_gives_the_recorded_transcript() {
    let t = Transcript::new();
    session(&t);
    let expected = include_str!("../../../../../testdata/iap2/data-transcript.txt");
    assert_eq!(expected.replace("\r\n", "\n").trim_end(), t.lines.lock().join("\n"));
}
