// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/data/PhoneDataBus.kt).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::Receiver;
use parking_lot::Mutex;

use super::types::{
    Artwork, Call, Communications, LaneGuidance, NowPlaying, PhoneDataEvent, PhoneDataSnapshot, Power, RouteGuidance,
};

type Listener = Arc<dyn Fn(&PhoneDataEvent) + Send + Sync>;
type Refresher = Arc<dyn Fn() + Send + Sync>;
type Registry<T> = Arc<Mutex<Vec<(u64, T)>>>;

/// A listener or refresher registration; closing it ends it. Dropping it leaves the registration in place.
pub struct Registration {
    remove: Box<dyn FnOnce() + Send>,
}

impl Registration {
    pub fn close(self) {
        (self.remove)();
    }
}

#[derive(Default)]
struct State {
    route: Option<RouteGuidance>,
    lanes: Option<LaneGuidance>,
    now_playing: Option<NowPlaying>,
    artwork: Option<Artwork>,
    calls: Vec<Call>,
    communications: Option<Communications>,
    power: Option<Power>,
}

impl State {
    fn snapshot(&self) -> PhoneDataSnapshot {
        PhoneDataSnapshot {
            route: self.route.clone(),
            lanes: self.lanes.clone(),
            now_playing: self.now_playing.clone(),
            artwork: self.artwork.clone(),
            calls: self.calls.clone(),
            communications: self.communications.clone(),
            power: self.power.clone(),
        }
    }
}

/// What the phone tells the car besides the picture, as typed events and a snapshot: route guidance, lanes, now
/// playing and its artwork, calls, the phone's network and its battery. A protocol's decoder sets each value as a
/// whole (`Iap2DataDecoder` for CarPlay), from any thread; a value equal to the one held raises nothing.
/// Listeners hear each change on the thread that made it, after the snapshot holds it.
#[derive(Default)]
pub struct PhoneDataBus {
    state: Mutex<State>,
    listeners: Registry<Listener>,
    refreshers: Registry<Refresher>,
    next_id: AtomicU64,
}

impl PhoneDataBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// `listener` hears every change from now on, until the returned handle is closed.
    pub fn add_listener(&self, listener: impl Fn(&PhoneDataEvent) + Send + Sync + 'static) -> Registration {
        self.register(&self.listeners, Arc::new(listener))
    }

    /// Every change from now on as a channel, for a consumer on a thread of its own: listeners run on the protocol's
    /// thread, which a slow consumer must not hold up. Closing the registration ends the channel.
    pub fn subscribe(&self) -> (Registration, Receiver<PhoneDataEvent>) {
        let (sender, receiver) = crossbeam_channel::unbounded();
        let registration = self.add_listener(move |event| {
            let _ = sender.send(event.clone());
        });
        (registration, receiver)
    }

    /// `refresh` runs before every snapshot, until the returned handle is closed: a decoder whose values age (the next
    /// maneuver) sets them again there, and listeners hear what changed.
    pub fn on_snapshot(&self, refresh: impl Fn() + Send + Sync + 'static) -> Registration {
        self.register(&self.refreshers, Arc::new(refresh))
    }

    fn register<T: Send + 'static>(&self, registry: &Registry<T>, entry: T) -> Registration {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        registry.lock().push((id, entry));
        let registry = Arc::clone(registry);
        Registration {
            remove: Box::new(move || registry.lock().retain(|(candidate, _)| *candidate != id)),
        }
    }

    /// The latest state, after every `on_snapshot` refresh.
    pub fn snapshot(&self) -> PhoneDataSnapshot {
        let refreshers: Vec<Refresher> = self
            .refreshers
            .lock()
            .iter()
            .map(|(_, refresh)| Arc::clone(refresh))
            .collect();
        for refresh in refreshers {
            refresh();
        }
        self.state.lock().snapshot()
    }

    pub fn route(&self, next: Option<RouteGuidance>) {
        self.publish(|state| {
            if next == state.route {
                return None;
            }
            state.route = next.clone();
            Some(PhoneDataEvent::RouteChanged { route: next })
        });
    }

    /// The current lane event, the one `RouteGuidance::lane_guidance_index` names; None for none.
    pub fn lanes(&self, next: Option<LaneGuidance>) {
        self.publish(|state| {
            if next == state.lanes {
                return None;
            }
            state.lanes = next.clone();
            Some(PhoneDataEvent::LanesChanged { lanes: next })
        });
    }

    pub fn now_playing(&self, next: Option<NowPlaying>) {
        self.publish(|state| {
            if next == state.now_playing {
                return None;
            }
            state.now_playing = next.clone();
            Some(PhoneDataEvent::NowPlayingChanged { now_playing: next })
        });
    }

    /// Empty bytes clear the picture; the artwork stays, matched to the song by its id.
    pub fn artwork(&self, next: Artwork) {
        self.publish(|state| {
            if state.artwork.as_ref() == Some(&next) {
                return None;
            }
            state.artwork = Some(next.clone());
            Some(PhoneDataEvent::ArtworkChanged { artwork: next })
        });
    }

    /// One call as it is now, known by its `Call::id`: several can exist at once (call waiting). An ended
    /// call leaves the calls; one the bus does not hold raises nothing.
    pub fn call(&self, call: Call) {
        self.publish(|state| {
            let position = state.calls.iter().position(|held| held.id == call.id);
            if call.ended() {
                let index = position?;
                state.calls.remove(index);
                return Some(PhoneDataEvent::CallChanged {
                    call,
                    calls: state.calls.clone(),
                });
            }
            match position {
                Some(index) if state.calls[index] == call => None,
                Some(index) => {
                    state.calls[index] = call.clone();
                    Some(PhoneDataEvent::CallChanged {
                        call,
                        calls: state.calls.clone(),
                    })
                }
                None => {
                    state.calls.push(call.clone());
                    Some(PhoneDataEvent::CallChanged {
                        call,
                        calls: state.calls.clone(),
                    })
                }
            }
        });
    }

    pub fn communications(&self, next: Option<Communications>) {
        self.publish(|state| {
            if next == state.communications {
                return None;
            }
            state.communications = next.clone();
            Some(PhoneDataEvent::CommunicationsChanged { communications: next })
        });
    }

    pub fn power(&self, next: Option<Power>) {
        self.publish(|state| {
            if next == state.power {
                return None;
            }
            state.power = next.clone();
            Some(PhoneDataEvent::PowerChanged { power: next })
        });
    }

    /// The phone's session ended: forget everything.
    pub fn clear(&self) {
        let was_empty = {
            let mut state = self.state.lock();
            let empty = state.snapshot() == PhoneDataSnapshot::default();
            *state = State::default();
            empty
        };
        if !was_empty {
            self.dispatch(&PhoneDataEvent::Cleared);
        }
    }

    fn publish(&self, change: impl FnOnce(&mut State) -> Option<PhoneDataEvent>) {
        let event = change(&mut self.state.lock());
        if let Some(event) = event {
            self.dispatch(&event);
        }
    }

    /// A listener's failure must not reach the protocol's thread that delivered the data.
    fn dispatch(&self, event: &PhoneDataEvent) {
        let listeners: Vec<Listener> = self
            .listeners
            .lock()
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in listeners {
            let _ = catch_unwind(AssertUnwindSafe(|| listener(event)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::types::{CallStatus, DistanceUnits};

    fn recorded(bus: &PhoneDataBus) -> Arc<Mutex<Vec<PhoneDataEvent>>> {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        bus.add_listener(move |event| sink.lock().push(event.clone()));
        events
    }

    #[test]
    fn an_equal_value_raises_nothing() {
        let bus = PhoneDataBus::new();
        let events = recorded(&bus);
        let power = Power {
            charge_level: Some(50),
            ..Power::default()
        };

        bus.power(Some(power.clone()));
        bus.power(Some(power.clone()));

        assert_eq!(
            vec![PhoneDataEvent::PowerChanged { power: Some(power) }],
            *events.lock()
        );
    }

    #[test]
    fn calls_keep_their_order_and_an_ended_call_leaves() {
        let bus = PhoneDataBus::new();
        let events = recorded(&bus);
        let first = Call {
            status: Some(CallStatus::Ringing),
            ..Call::new("a")
        };
        let second = Call {
            status: Some(CallStatus::Ringing),
            ..Call::new("b")
        };
        bus.call(first.clone());
        bus.call(second.clone());
        let answered = Call {
            status: Some(CallStatus::Active),
            ..first.clone()
        };
        bus.call(answered.clone());
        bus.call(answered.clone());
        assert_eq!(vec![answered.clone(), second.clone()], bus.snapshot().calls);

        let unknown_ended = Call {
            status: Some(CallStatus::Disconnecting),
            ..Call::new("c")
        };
        bus.call(unknown_ended);
        let ended = Call {
            status: Some(CallStatus::Disconnected),
            ..answered
        };
        bus.call(ended.clone());

        assert_eq!(vec![second.clone()], bus.snapshot().calls);
        assert_eq!(4, events.lock().len());
        assert_eq!(
            Some(PhoneDataEvent::CallChanged {
                call: ended,
                calls: vec![second]
            }),
            events.lock().last().cloned()
        );
    }

    #[test]
    fn refreshers_run_before_every_snapshot_until_closed() {
        let bus = Arc::new(PhoneDataBus::new());
        let events = recorded(&bus);
        let refreshed = Arc::clone(&bus);
        let registration = bus.on_snapshot(move || {
            refreshed.route(Some(RouteGuidance {
                remaining_units: Some(DistanceUnits::Feet),
                ..RouteGuidance::default()
            }));
        });

        assert!(bus.snapshot().route.is_some());
        assert_eq!(1, events.lock().len());

        registration.close();
        bus.route(None);
        assert_eq!(None, bus.snapshot().route);
    }

    #[test]
    fn a_subscription_hears_each_change_until_closed() {
        let bus = PhoneDataBus::new();
        let (registration, events) = bus.subscribe();
        let route = RouteGuidance {
            current_road: Some("Main St".to_owned()),
            ..RouteGuidance::default()
        };

        bus.route(Some(route.clone()));
        bus.clear();
        registration.close();
        bus.power(Some(Power::default()));

        assert_eq!(
            vec![
                PhoneDataEvent::RouteChanged { route: Some(route) },
                PhoneDataEvent::Cleared
            ],
            events.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn clearing_an_empty_bus_raises_nothing() {
        let bus = PhoneDataBus::new();
        let events = recorded(&bus);

        bus.clear();
        assert!(events.lock().is_empty());

        bus.power(Some(Power::default()));
        bus.clear();
        assert_eq!(Some(PhoneDataEvent::Cleared), events.lock().last().cloned());
        assert_eq!(PhoneDataSnapshot::default(), bus.snapshot());
    }
}
