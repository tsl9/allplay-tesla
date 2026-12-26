// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/Iap2DataDecoderFixture.kt).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cars_iap2::body::builder::Iap2BodyBuilder;
use cars_iap2::message::messages::Iap2Messages;
use parking_lot::Mutex;

use crate::data::bus::PhoneDataBus;
use crate::data::decoder::Iap2DataDecoder;
use crate::data::types::{LaneGuidance, NowPlaying, PhoneDataEvent, RouteGuidance};

/// What the Iap2DataDecoder tests share: a decoder on a clock of their own, its bus, the events raised, and frames.
pub struct Fixture {
    now: Arc<AtomicU64>,
    pub bus: Arc<PhoneDataBus>,
    pub decoder: Iap2DataDecoder,
    pub events: Arc<Mutex<Vec<PhoneDataEvent>>>,
}

impl Fixture {
    pub fn new() -> Self {
        let now = Arc::new(AtomicU64::new(0));
        let bus = Arc::new(PhoneDataBus::new());
        let clock = Arc::clone(&now);
        let decoder = Iap2DataDecoder::with_clock(Arc::clone(&bus), Arc::new(move || clock.load(Ordering::SeqCst)));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        bus.add_listener(move |event| sink.lock().push(event.clone()));
        Self {
            now,
            bus,
            decoder,
            events,
        }
    }

    pub fn advance(&self, nanos: u64) {
        self.now.fetch_add(nanos, Ordering::SeqCst);
    }

    pub fn frame(&self, id: u16, block: impl FnOnce(&mut Iap2BodyBuilder)) {
        self.decoder.accept(&Iap2Messages::build_raw(id, block).unwrap());
    }

    pub fn last_route(&self) -> Option<RouteGuidance> {
        self.events
            .lock()
            .iter()
            .rev()
            .find_map(|event| match event {
                PhoneDataEvent::RouteChanged { route } => Some(route.clone()),
                _ => None,
            })
            .unwrap()
    }

    pub fn last_lanes(&self) -> Option<LaneGuidance> {
        self.events
            .lock()
            .iter()
            .rev()
            .find_map(|event| match event {
                PhoneDataEvent::LanesChanged { lanes } => Some(lanes.clone()),
                _ => None,
            })
            .unwrap()
    }

    pub fn last_now_playing(&self) -> Option<NowPlaying> {
        self.events
            .lock()
            .iter()
            .rev()
            .find_map(|event| match event {
                PhoneDataEvent::NowPlayingChanged { now_playing } => Some(now_playing.clone()),
                _ => None,
            })
            .unwrap()
    }
}
