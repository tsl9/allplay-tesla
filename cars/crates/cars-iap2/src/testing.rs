// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::{CsmSession, Iap2Error, Iap2Frame};

pub type Responder = Arc<dyn Fn(&Iap2Frame) -> Vec<Iap2Frame> + Send + Sync>;

#[derive(Default)]
struct State {
    incoming: VecDeque<Iap2Frame>,
    sent: Vec<Iap2Frame>,
    ready: bool,
    closed: bool,
    close_when_drained: bool,
    send_failure: Option<String>,
    responder: Option<Responder>,
}

/// A [`CsmSession`] driven by a script: frames queued with [`deliver`](Self::deliver) are returned by
/// `recv` in order, every frame sent is recorded, and an optional responder answers sent frames.
pub struct ScriptedSession {
    state: Mutex<State>,
    changed: Condvar,
}

fn deadline(timeout_millis: u64) -> Option<Instant> {
    Instant::now().checked_add(Duration::from_millis(timeout_millis))
}

impl ScriptedSession {
    /// A session that is ready at once.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                ready: true,
                ..State::default()
            }),
            changed: Condvar::new(),
        })
    }

    /// A session whose link is not negotiated until [`set_ready`](Self::set_ready).
    pub fn not_ready() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        })
    }

    pub fn set_ready(&self, ready: bool) {
        self.state.lock().ready = ready;
        self.changed.notify_all();
    }

    pub fn deliver(&self, frame: Iap2Frame) {
        self.state.lock().incoming.push_back(frame);
        self.changed.notify_all();
    }

    pub fn deliver_all(&self, frames: impl IntoIterator<Item = Iap2Frame>) {
        self.state.lock().incoming.extend(frames);
        self.changed.notify_all();
    }

    /// Answers each sent frame with the frames the responder returns, queued for `recv`.
    pub fn set_responder(&self, responder: Responder) {
        self.state.lock().responder = Some(responder);
    }

    /// Once every queued frame has been received, the session closes, as when the phone hangs up.
    pub fn close_when_drained(&self) {
        self.state.lock().close_when_drained = true;
        self.changed.notify_all();
    }

    /// Every later send fails with this message, as a broken link would.
    pub fn fail_sends(&self, message: &str) {
        self.state.lock().send_failure = Some(message.to_owned());
    }

    pub fn sent(&self) -> Vec<Iap2Frame> {
        self.state.lock().sent.clone()
    }

    pub fn sent_ids(&self) -> Vec<u16> {
        self.state.lock().sent.iter().map(Iap2Frame::message_id).collect()
    }

    pub fn take_sent(&self) -> Vec<Iap2Frame> {
        std::mem::take(&mut self.state.lock().sent)
    }

    pub fn pending_incoming(&self) -> usize {
        self.state.lock().incoming.len()
    }

    /// Waits until at least `count` frames have been sent; None when the timeout passes first.
    pub fn await_sent(&self, count: usize, timeout_millis: u64) -> Option<Vec<Iap2Frame>> {
        let until = deadline(timeout_millis);
        let mut state = self.state.lock();
        while state.sent.len() < count {
            match until {
                Some(until) => {
                    if self.changed.wait_until(&mut state, until).timed_out() && state.sent.len() < count {
                        return None;
                    }
                }
                None => self.changed.wait(&mut state),
            }
        }
        Some(state.sent.clone())
    }
}

impl CsmSession for ScriptedSession {
    fn await_ready(&self, timeout_millis: u64) -> bool {
        let until = deadline(timeout_millis);
        let mut state = self.state.lock();
        while !state.ready && !state.closed {
            match until {
                Some(until) => {
                    if self.changed.wait_until(&mut state, until).timed_out() {
                        break;
                    }
                }
                None => self.changed.wait(&mut state),
            }
        }
        state.ready && !state.closed
    }

    fn send(&self, frame: &Iap2Frame, timeout_millis: u64) -> Result<(), Iap2Error> {
        let _ = timeout_millis;
        let responder = {
            let mut state = self.state.lock();
            if state.closed {
                return Err(Iap2Error::Closed("iAP2 session closed".into()));
            }
            if let Some(message) = &state.send_failure {
                return Err(Iap2Error::Closed(message.clone()));
            }
            state.sent.push(frame.clone());
            state.responder.clone()
        };
        if let Some(responder) = responder {
            let replies = responder(frame);
            self.state.lock().incoming.extend(replies);
        }
        self.changed.notify_all();
        Ok(())
    }

    fn recv(&self, timeout_millis: u64) -> Result<Option<Iap2Frame>, Iap2Error> {
        let until = deadline(timeout_millis);
        let mut state = self.state.lock();
        loop {
            if let Some(frame) = state.incoming.pop_front() {
                return Ok(Some(frame));
            }
            if state.close_when_drained {
                state.closed = true;
                self.changed.notify_all();
            }
            if state.closed {
                return Err(Iap2Error::Closed("iAP2 session closed".into()));
            }
            match until {
                Some(until) => {
                    if self.changed.wait_until(&mut state, until).timed_out() && state.incoming.is_empty() {
                        return Ok(None);
                    }
                }
                None => self.changed.wait(&mut state),
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u16) -> Iap2Frame {
        Iap2Frame::new(id, Vec::new()).unwrap()
    }

    #[test]
    fn delivers_in_order_and_records_sends() {
        let session = ScriptedSession::new();
        assert!(session.await_ready(10));
        session.deliver_all([frame(0x1d00), frame(0x1d02)]);
        assert_eq!(session.recv(10).unwrap().unwrap().message_id(), 0x1d00);
        session.send(&frame(0x1d01), 10).unwrap();
        assert_eq!(session.recv(10).unwrap().unwrap().message_id(), 0x1d02);
        assert!(session.recv(20).unwrap().is_none());
        assert_eq!(session.sent_ids(), vec![0x1d01]);
    }

    #[test]
    fn responder_answers_sent_frames() {
        let session = ScriptedSession::new();
        session.set_responder(Arc::new(|sent: &Iap2Frame| {
            if sent.message_id() == 0xaa01 {
                vec![Iap2Frame::new(0xaa02, vec![1]).unwrap()]
            } else {
                Vec::new()
            }
        }));
        session.send(&frame(0xaa01), 10).unwrap();
        assert_eq!(session.recv(10).unwrap().unwrap().message_id(), 0xaa02);
    }

    #[test]
    fn close_when_drained_ends_the_session_after_the_script() {
        let session = ScriptedSession::new();
        session.deliver(frame(0x4300));
        session.close_when_drained();
        assert!(session.recv(10).unwrap().is_some());
        assert!(matches!(session.recv(10), Err(Iap2Error::Closed(_))));
        assert!(session.is_closed());
        assert!(session.send(&frame(1), 10).is_err());
    }

    #[test]
    fn readiness_and_waiting_for_sends() {
        let session = ScriptedSession::not_ready();
        assert!(!session.await_ready(20));
        let waiter = Arc::clone(&session);
        let handle = std::thread::spawn(move || waiter.await_sent(1, 2_000));
        session.set_ready(true);
        assert!(session.await_ready(10));
        session.send(&frame(0x5703), 10).unwrap();
        assert_eq!(handle.join().unwrap().unwrap().len(), 1);
        session.fail_sends("link down");
        assert!(session.send(&frame(1), 10).is_err());
        session.close();
        assert!(!session.await_ready(10));
    }
}
