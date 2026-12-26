// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

pub mod json;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use cars_session::data::bus::PhoneDataBus;
use cars_session::data::feed::{CarPlayDataFeed, PhoneDataTap};

/// What the phone sends besides the picture and sound, for every part of the app that wants it: both bring-ups
/// feed the iAP2 data into one decoder, and its bus is the hook. `bus().subscribe()` or `bus().add_listener()` hear
/// each typed change (route guidance, lanes, now playing, artwork, calls, network, battery) and `bus().snapshot()`
/// gives the state at any time.
pub struct PhoneData {
    bus: Arc<PhoneDataBus>,
    feed: Arc<CarPlayDataFeed>,
}

impl PhoneData {
    pub fn new() -> Self {
        let bus = Arc::new(PhoneDataBus::new());
        let feed = Arc::new(CarPlayDataFeed::with_bus(None, Arc::clone(&bus)));
        Self { bus, feed }
    }

    pub fn bus(&self) -> Arc<PhoneDataBus> {
        Arc::clone(&self.bus)
    }

    /// What a bring-up hands its iAP2 data frames and artwork to.
    pub fn tap(&self) -> Arc<dyn PhoneDataTap> {
        self.feed.clone()
    }

    /// Writes every change as a JSON line to `destination`, or to stdout for `-`, from a thread of its own.
    pub fn write_json(&self, destination: &Path) -> anyhow::Result<JoinHandle<()>> {
        let out: Box<dyn Write + Send> = if destination == Path::new("-") {
            Box::new(io::stdout())
        } else {
            let file = File::create(destination)
                .with_context(|| format!("--data-json: {} could not be opened", destination.display()))?;
            tracing::info!("phone data as JSON lines: {}", destination.display());
            Box::new(BufWriter::new(file))
        };
        Ok(json_lines(&self.bus, out)?)
    }
}

fn json_lines(bus: &PhoneDataBus, mut out: Box<dyn Write + Send>) -> io::Result<JoinHandle<()>> {
    let (registration, events) = bus.subscribe();
    std::thread::Builder::new().name("data-json".to_owned()).spawn(move || {
        for event in events {
            let line = json::event_line(&event, now_millis());
            let written = serde_json::to_vec(&line)
                .map_err(io::Error::from)
                .and_then(|mut text| {
                    text.push(b'\n');
                    out.write_all(&text)
                })
                .and_then(|()| out.flush());
            if let Err(error) = written {
                tracing::warn!("--data-json stopped: {error}");
                break;
            }
        }
        registration.close();
    })
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use cars_iap2::Iap2ArtworkTransfer;
    use cars_iap2::message::messages::Iap2Messages;
    use cars_session::data::feed::DataLink;
    use cars_session::data::types::PhoneDataEvent;
    use parking_lot::Mutex;
    use serde_json::Value;

    use super::*;
    use crate::hud::state::hud_state;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn feed_a_route(tap: &dyn PhoneDataTap, link: DataLink) {
        let maneuver = Iap2Messages::build_raw(0x5202, |body| {
            body.u16(1, 3);
            body.string(2, "Turn left onto Castro Street");
            body.u8(3, 1);
            body.string(4, "Castro Street");
            body.u8(8, 0);
        })
        .unwrap();
        let route = Iap2Messages::build_raw(0x5201, |body| {
            body.u8(1, 1);
            body.u8(2, 2);
            body.string(3, "Market Street");
            body.string(4, "Home");
            body.u64(5, 1_792_622_969);
            body.u64(6, 1_320);
            body.u32(7, 24_140);
            body.string(8, "15");
            body.u8(9, 1);
            body.u32(10, 120);
            body.string(11, "400");
            body.u8(12, 4);
            body.u16_list(13, &[3]);
            body.string(19, "Maps");
        })
        .unwrap();
        tap.on_frame(link, &maneuver);
        tap.on_frame(link, &route);
    }

    fn lines(buffer: &Shared) -> Vec<Value> {
        String::from_utf8(buffer.0.lock().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn route_guidance_from_either_link_reaches_subscribers_and_the_hud() {
        for link in [DataLink::Usb, DataLink::Wifi] {
            let data = PhoneData::new();
            let (_registration, events) = data.bus().subscribe();

            feed_a_route(data.tap().as_ref(), link);

            let route = events
                .try_iter()
                .filter_map(|event| match event {
                    PhoneDataEvent::RouteChanged { route } => route,
                    _ => None,
                })
                .last()
                .unwrap();
            assert_eq!(
                Some("Castro Street"),
                route.next_maneuver.unwrap().after_road.as_deref()
            );
            let hud = hud_state(&data.bus().snapshot(), |_| 0);
            let maneuver = hud.maneuver.unwrap();
            assert_eq!(Some(1), maneuver.type_code);
            assert_eq!(Some("400 ft"), maneuver.distance.as_deref());
            assert_eq!(Some("Castro Street"), maneuver.road.as_deref());
            let arrival = hud.arrival.unwrap();
            assert_eq!(Some("Arrival 22:49  ·  22 min · 15 mi"), arrival.line().as_deref());
        }
    }

    #[test]
    fn every_change_is_written_as_a_json_line() {
        let data = PhoneData::new();
        let buffer = Shared::default();
        let writer = json_lines(&data.bus, Box::new(buffer.clone())).unwrap();

        feed_a_route(data.tap().as_ref(), DataLink::Usb);
        data.tap().on_artwork(
            DataLink::Usb,
            &Iap2ArtworkTransfer {
                id: 2,
                bytes: vec![1, 2, 3],
            },
        );
        data.tap().on_session_ended();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while lines(&buffer)
            .last()
            .and_then(|line| line["event"].as_str().map(str::to_owned))
            != Some("cleared".into())
        {
            assert!(std::time::Instant::now() < deadline, "{:?}", lines(&buffer));
            std::thread::yield_now();
        }
        drop(writer);

        let lines = lines(&buffer);
        let routes: Vec<&Value> = lines.iter().filter(|line| line["event"] == "route").collect();
        let route = &routes.last().unwrap()["route"];
        assert_eq!("route_set", route["state"]);
        assert_eq!("prepare", route["maneuver_state"]);
        assert_eq!("Market Street", route["current_road"]);
        assert_eq!(1_792_622_969, route["arrival_epoch_seconds"]);
        assert_eq!("miles", route["remaining_units"]);
        assert_eq!("feet", route["distance_to_maneuver_units"]);
        assert_eq!("Maps", route["source_name"]);
        let next = &route["next_maneuver"];
        assert_eq!("left_turn", next["type"]);
        assert_eq!(1, next["type_code"]);
        assert_eq!("Castro Street", next["after_road"]);
        assert_eq!("right", next["driving_side"]);
        assert_eq!(Value::Null, next["roundabout_exit"]);
        assert!(lines.iter().all(|line| line["time_ms"].as_u64().is_some()));
        let artwork = lines.iter().find(|line| line["event"] == "artwork").unwrap();
        assert_eq!(2, artwork["artwork"]["transfer_id"]);
        assert_eq!(3, artwork["artwork"]["size"]);
        assert_eq!("AQID", artwork["artwork"]["data_base64"]);
        assert_eq!(Some(2), lines.last().unwrap().as_object().map(|line| line.len()));
    }
}
