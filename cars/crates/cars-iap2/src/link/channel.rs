// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2LinkChannel.kt).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cars_core::DuplexStream;
use parking_lot::{Condvar, Mutex, MutexGuard};

use super::engine::{Event, Iap2LinkConfig, Iap2LinkEngine};
use super::file_transfer::{ArtworkSink, Iap2FileTransferReceiver};
use crate::Iap2Error;

const RECEIVE_CHUNK_BYTES: usize = 8_192;
const RECEIVE_POLL_MILLIS: u64 = 100;
const MINIMUM_RECEIVE_POLL_MILLIS: u64 = 1;
const CLOSE_JOIN_MILLIS: u64 = 1_000;
const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const MAX_PENDING_COMMANDS: usize = 64;
const MAX_PENDING_COMMAND_BYTES: usize = 1_048_576;
const MAX_PENDING_CONTROLS: usize = 64;
const MAX_PENDING_CONTROL_BYTES: usize = 1_048_576;
const LINK_OVERHEAD_BYTES: usize = 10;

fn wired_link_config() -> Iap2LinkConfig {
    Iap2LinkConfig {
        max_outgoing: 4,
        control_session_version: 2,
        zero_acknowledgements: true,
        ..Iap2LinkConfig::default()
    }
}

fn wireless_link_config() -> Iap2LinkConfig {
    Iap2LinkConfig {
        max_outgoing: 4,
        control_session_version: 2,
        ..Iap2LinkConfig::default()
    }
}

fn now_millis() -> u64 {
    cars_core::time::nano_time() / NANOS_PER_MILLISECOND
}

pub(crate) fn copy_error(error: &Iap2Error) -> Iap2Error {
    match error {
        Iap2Error::Protocol(message) => Iap2Error::Protocol(message.clone()),
        Iap2Error::Closed(message) => Iap2Error::Closed(message.clone()),
        Iap2Error::TimedOut(message) => Iap2Error::TimedOut(message.clone()),
        Iap2Error::InvalidArgument(message) => Iap2Error::InvalidArgument(message.clone()),
        Iap2Error::IllegalState(message) => Iap2Error::IllegalState(message.clone()),
        Iap2Error::Io(error) => Iap2Error::Io(std::io::Error::new(error.kind(), error.to_string())),
        other => Iap2Error::Protocol(other.to_string()),
    }
}

pub(crate) fn combine_failures(first: Option<Iap2Error>, second: Option<Iap2Error>) -> Option<Iap2Error> {
    first.or(second)
}

struct Command {
    session_id: u8,
    payload: Vec<u8>,
}

#[derive(Default)]
struct State {
    commands: VecDeque<Command>,
    command_bytes: usize,
    controls: VecDeque<Vec<u8>>,
    control_bytes: usize,
    ready: bool,
    peer_max_control_payload_bytes: Option<usize>,
    closing: bool,
    terminated: bool,
    terminal_failure: Option<Iap2Error>,
    stream_close_started: bool,
    worker_exited: bool,
}

impl State {
    fn has_command_capacity(&self, bytes: usize) -> bool {
        self.commands.len() < MAX_PENDING_COMMANDS
            && bytes <= MAX_PENDING_COMMAND_BYTES.saturating_sub(self.command_bytes)
    }

    fn terminal_failure(&self) -> Result<(), Iap2Error> {
        match &self.terminal_failure {
            Some(failure) => Err(copy_error(failure)),
            None => Ok(()),
        }
    }
}

struct Inner {
    underlying: Arc<dyn DuplexStream>,
    link_config: Iap2LinkConfig,
    initiate_negotiation: bool,
    on_artwork: ArtworkSink,
    file_transfers: Iap2FileTransferReceiver,
    state: Mutex<State>,
    changed: Condvar,
}

/// Blocking facade for an iAP2 link over a caller-supplied byte stream.
///
/// [`open`](Self::open) starts one worker. That worker is the only code that drives [`Iap2LinkEngine`] or
/// calls `send`/`recv` on the stream. Callers may concurrently wait for readiness, queue complete
/// session-10 payloads, receive session-10 payloads, or close this channel, which owns and closes the
/// stream. The worker also answers Now Playing artwork file transfers itself, so those replies cannot be
/// delayed behind a blocking control-session consumer.
pub struct Iap2LinkChannel {
    inner: Arc<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Iap2LinkChannel {
    /// Opens and immediately starts a wired iAP2 link, taking ownership of the supplied stream.
    pub fn open(underlying: Arc<dyn DuplexStream>, on_artwork: ArtworkSink) -> Self {
        Self::start(underlying, wired_link_config(), true, on_artwork)
    }

    /// Opens a wireless RFCOMM link. The accessory sends the iAP2 marker but lets the phone initiate
    /// synchronization, and keeps acknowledgements enabled for Bluetooth.
    pub fn open_wireless(underlying: Arc<dyn DuplexStream>, on_artwork: ArtworkSink) -> Self {
        Self::start(underlying, wireless_link_config(), false, on_artwork)
    }

    /// Opens the iAP2 link carried by an AirPlay type-130 tunnel. The accessory initiates
    /// synchronization and zero-acknowledgement mode matches the Wi-Fi transport.
    pub fn open_tunnel(underlying: Arc<dyn DuplexStream>, on_artwork: ArtworkSink) -> Self {
        Self::start(underlying, wired_link_config(), true, on_artwork)
    }

    fn start(
        underlying: Arc<dyn DuplexStream>,
        link_config: Iap2LinkConfig,
        initiate_negotiation: bool,
        on_artwork: ArtworkSink,
    ) -> Self {
        let inner = Arc::new(Inner {
            underlying,
            link_config,
            initiate_negotiation,
            on_artwork,
            file_transfers: Iap2FileTransferReceiver::default(),
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        });
        let worker_inner = Arc::clone(&inner);
        let worker = std::thread::Builder::new()
            .name("xcertplay-iap2-link".into())
            .spawn(move || worker_inner.run_worker());
        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(failure) => {
                inner.state.lock().worker_exited = true;
                inner.finish(Some(Iap2Error::Io(failure)));
                None
            }
        };
        Self {
            inner,
            worker: Mutex::new(worker),
        }
    }

    /// Waits until session 10 is writable; Ok(false) on timeout or clean close, Err on failure.
    pub fn await_ready(&self, timeout_millis: u64) -> Result<bool, Iap2Error> {
        let mut state = self.inner.state.lock();
        self.inner
            .wait_for(&mut state, timeout_millis, |state| state.ready || state.terminated);
        state.terminal_failure()?;
        Ok(state.ready && !state.terminated)
    }

    /// The peer's negotiated maximum session-10 payload length, available once
    /// [`await_ready`](Self::await_ready) returns true. It excludes the nine-byte iAP2 header and the
    /// one-byte payload checksum.
    pub fn peer_max_control_payload_bytes(&self) -> Option<usize> {
        self.inner.state.lock().peer_max_control_payload_bytes
    }

    /// Copies and queues one raw session-10 payload. Ok(false) after close or termination, or when the
    /// bounded command queue is full. A peer length violation is discovered by the worker when it reaches
    /// the engine and terminates the channel.
    pub fn send_control(&self, bytes: &[u8]) -> Result<bool, Iap2Error> {
        require_payload_size(bytes)?;
        let copy = bytes.to_vec();
        let mut state = self.inner.state.lock();
        if state.terminated || state.closing {
            return Ok(false);
        }
        Ok(self
            .inner
            .enqueue_command(&mut state, Iap2LinkEngine::CONTROL_SESSION_ID, copy))
    }

    /// Like [`send_control`](Self::send_control), but waits for command-queue capacity. CSM uses this to
    /// queue every fragment of one frame without turning link backpressure into a partial CSM write.
    pub(crate) fn send_control_await_capacity(&self, bytes: &[u8], timeout_millis: u64) -> Result<bool, Iap2Error> {
        require_payload_size(bytes)?;
        let copy = bytes.to_vec();
        let mut state = self.inner.state.lock();
        let size = copy.len();
        self.inner.wait_for(&mut state, timeout_millis, |state| {
            state.terminated || state.closing || state.has_command_capacity(size)
        });
        state.terminal_failure()?;
        if state.terminated || state.closing {
            return Ok(false);
        }
        Ok(self
            .inner
            .enqueue_command(&mut state, Iap2LinkEngine::CONTROL_SESSION_ID, copy))
    }

    /// The next control payload; Ok(None) on timeout or clean close, Err on failure.
    pub fn recv_control(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, Iap2Error> {
        let mut state = self.inner.state.lock();
        self.inner.wait_for(&mut state, timeout_millis, |state| {
            !state.controls.is_empty() || state.terminated
        });
        state.terminal_failure()?;
        let Some(bytes) = state.controls.pop_front() else {
            return Ok(None);
        };
        state.control_bytes = state.control_bytes.saturating_sub(bytes.len());
        self.inner.changed.notify_all();
        Ok(Some(bytes))
    }

    /// Marks the channel closed, closes the owned stream to break a blocking receive, then waits a bounded
    /// time for the worker. Stream and worker failures are returned, never silently discarded.
    pub fn close(&self) -> Result<(), Iap2Error> {
        {
            let mut state = self.inner.state.lock();
            if !state.closing {
                state.closing = true;
                self.inner.terminal_locked(&mut state, None);
            }
        }
        self.inner.close_underlying_once();

        let mut failure = None;
        let exited = {
            let mut state = self.inner.state.lock();
            self.inner
                .wait_for(&mut state, CLOSE_JOIN_MILLIS, |state| state.worker_exited);
            state.worker_exited
        };
        if exited {
            if let Some(handle) = self.worker.lock().take() {
                let _ = handle.join();
            }
        } else {
            failure = Some(Iap2Error::Io(std::io::Error::other(
                "iAP2 link worker did not stop after close",
            )));
        }
        let terminal = self.inner.state.lock().terminal_failure.as_ref().map(copy_error);
        match combine_failures(failure, terminal) {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }
}

impl Drop for Iap2LinkChannel {
    fn drop(&mut self) {
        {
            let mut state = self.inner.state.lock();
            if !state.closing {
                state.closing = true;
                self.inner.terminal_locked(&mut state, None);
            }
        }
        self.inner.close_underlying_once();
    }
}

fn require_payload_size(bytes: &[u8]) -> Result<(), Iap2Error> {
    if bytes.len() > Iap2LinkEngine::MAX_PAYLOAD_BYTES {
        return Err(Iap2Error::InvalidArgument(format!(
            "iAP2 control payload exceeds {} bytes",
            Iap2LinkEngine::MAX_PAYLOAD_BYTES
        )));
    }
    Ok(())
}

struct ExitGuard<'a>(&'a Inner);

impl Drop for ExitGuard<'_> {
    fn drop(&mut self) {
        self.0.state.lock().worker_exited = true;
        self.0.changed.notify_all();
    }
}

impl Inner {
    fn run_worker(&self) {
        let _exit = ExitGuard(self);
        if catch_unwind(AssertUnwindSafe(|| self.run_pump())).is_err() {
            self.finish(Some(Iap2Error::IllegalState("iAP2 link worker panicked".into())));
        }
    }

    fn run_pump(&self) {
        let mut engine = match Iap2LinkEngine::new(self.link_config.clone()) {
            Ok(engine) => engine,
            Err(failure) => {
                self.finish(Some(failure));
                return;
            }
        };
        match self.pump(&mut engine) {
            Ok(PumpExit::Finished) => self.finish(None),
            Ok(PumpExit::Returned) => {}
            Err(failure) => {
                if self.is_closing() {
                    self.finish(None);
                } else {
                    self.finish(Some(failure));
                }
            }
        }
    }

    // Received bytes reach the engine only as fast as the bounded control queue can take what they
    // release, and the stream is not read again until they all have. A zero-acknowledgement peer has no
    // link-level window, so this leaves the transport's own buffering to pace it instead of overflowing
    // the queue when one read carries more frames than the consumer has drained.
    //
    // Limits of pacing by not reading:
    // - In acknowledged (wireless) mode, acknowledgements can wait in the transport or in unfed input
    //   while the receive queue is full. Retransmission timers still run, and either side can fail the
    //   link when it reaches its retransmission limit.
    // - If both ends pace on full received queues and each consumer waits on the other, neither reads
    //   again; nothing here breaks that cycle. Transports that acknowledge on arrival instead buffer
    //   below us until their own limit (the USBMUX connection resets at its receive cap).
    fn pump(&self, engine: &mut Iap2LinkEngine) -> Result<PumpExit, Iap2Error> {
        engine.start(self.initiate_negotiation, now_millis());
        let mut inbound = Vec::new();
        while !self.is_closing() {
            self.drain_commands(engine)?;
            engine.advance_time(now_millis());
            self.flush(engine)?;
            if !self.drain_events(engine)? {
                return Ok(PumpExit::Returned);
            }
            if self.is_closing() {
                return Ok(PumpExit::Returned);
            }

            let until_deadline = engine
                .next_deadline_millis()
                .map_or(RECEIVE_POLL_MILLIS, |next| next.saturating_sub(now_millis()));
            let wait_millis = RECEIVE_POLL_MILLIS.min(until_deadline).max(MINIMUM_RECEIVE_POLL_MILLIS);
            if !inbound.is_empty() {
                let budget = self.feed_budget(&self.state.lock(), engine);
                if budget == 0 {
                    self.await_feed_budget(engine, wait_millis);
                } else {
                    let count = budget.min(inbound.len());
                    engine.feed(&inbound[..count], now_millis());
                    inbound.drain(..count);
                }
                continue;
            }
            let received = self.underlying.recv(RECEIVE_CHUNK_BYTES, wait_millis)?;
            if self.is_closing() {
                return Ok(PumpExit::Returned);
            }
            match received {
                None => {}
                Some(bytes) if bytes.is_empty() => engine.feed_eof(),
                Some(bytes) => inbound = bytes,
            }
        }
        Ok(PumpExit::Finished)
    }

    fn feed_budget(&self, state: &State, engine: &Iap2LinkEngine) -> usize {
        let budget = engine.feed_budget(
            MAX_PENDING_CONTROLS.saturating_sub(state.controls.len()),
            MAX_PENDING_CONTROL_BYTES.saturating_sub(state.control_bytes),
        );
        // Packets the engine already holds can exceed an empty queue only if they exceed its limits
        // outright; waiting would never help, so let the queue limit fail the link instead.
        if budget == 0 && state.controls.is_empty() {
            1
        } else {
            budget
        }
    }

    fn await_feed_budget(&self, engine: &Iap2LinkEngine, wait_millis: u64) {
        let mut state = self.state.lock();
        self.wait_for(&mut state, wait_millis, |state| {
            state.closing
                || state.terminated
                || (engine.writable() && !state.commands.is_empty())
                || self.feed_budget(state, engine) > 0
        });
    }

    fn drain_commands(&self, engine: &mut Iap2LinkEngine) -> Result<(), Iap2Error> {
        while engine.writable() {
            let command = {
                let mut state = self.state.lock();
                let command = state.commands.pop_front();
                if let Some(command) = &command {
                    state.command_bytes = state.command_bytes.saturating_sub(command.payload.len());
                    self.changed.notify_all();
                }
                command
            };
            let Some(command) = command else {
                return Ok(());
            };
            engine.send_session(command.session_id, &command.payload, now_millis())?;
            if self.is_closing() {
                return Ok(());
            }
        }
        Ok(())
    }

    fn flush(&self, engine: &mut Iap2LinkEngine) -> Result<(), Iap2Error> {
        let bytes = engine.take_output();
        if !bytes.is_empty() {
            self.underlying.send(&bytes)?;
        }
        Ok(())
    }

    fn drain_events(&self, engine: &mut Iap2LinkEngine) -> Result<bool, Iap2Error> {
        while let Some(event) = engine.poll_event() {
            match event {
                Event::Writable(value) => {
                    let mut state = self.state.lock();
                    if value {
                        state.peer_max_control_payload_bytes = Some(
                            usize::from(engine.peer_synchronization().max_length).saturating_sub(LINK_OVERHEAD_BYTES),
                        );
                    }
                    state.ready = value && !state.terminated;
                    self.changed.notify_all();
                }
                Event::Control(bytes) => {
                    let overflow = {
                        let mut state = self.state.lock();
                        if state.controls.len() >= MAX_PENDING_CONTROLS
                            || bytes.len() > MAX_PENDING_CONTROL_BYTES.saturating_sub(state.control_bytes)
                        {
                            true
                        } else {
                            state.control_bytes += bytes.len();
                            state.controls.push_back(bytes);
                            self.changed.notify_all();
                            false
                        }
                    };
                    if overflow {
                        self.finish(Some(Iap2Error::Protocol(
                            "iAP2 received-control queue limit exceeded".into(),
                        )));
                        return Ok(false);
                    }
                }
                Event::Session { session_id, bytes } => {
                    if session_id != Iap2LinkEngine::FILE_TRANSFER_SESSION_ID {
                        continue;
                    }
                    let outcome = self.file_transfers.accept(&bytes);
                    for reply in &outcome.replies {
                        engine.send_session(Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, reply, now_millis())?;
                    }
                    if let Some(completed) = outcome.completed {
                        let on_artwork = &self.on_artwork;
                        if catch_unwind(AssertUnwindSafe(|| on_artwork(completed))).is_err() {
                            tracing::warn!("iAP2 artwork consumer panicked");
                        }
                    }
                }
                Event::Dead(reason) => {
                    self.finish(Some(Iap2Error::Closed(
                        reason.unwrap_or_else(|| "iAP2 link ended".into()),
                    )));
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn finish(&self, failure: Option<Iap2Error>) {
        {
            let mut state = self.state.lock();
            self.finish_locked(&mut state, failure);
        }
        self.close_underlying_once();
    }

    fn finish_locked(&self, state: &mut State, failure: Option<Iap2Error>) {
        if !state.terminated {
            self.terminal_locked(state, failure);
        } else if failure.is_some() {
            state.terminal_failure = combine_failures(state.terminal_failure.take(), failure);
            self.changed.notify_all();
        }
    }

    fn terminal_locked(&self, state: &mut State, failure: Option<Iap2Error>) {
        state.terminated = true;
        state.ready = false;
        state.commands.clear();
        state.command_bytes = 0;
        state.controls.clear();
        state.control_bytes = 0;
        self.file_transfers.clear();
        state.terminal_failure = combine_failures(state.terminal_failure.take(), failure);
        self.changed.notify_all();
    }

    fn is_closing(&self) -> bool {
        let state = self.state.lock();
        state.closing || state.terminated
    }

    fn close_underlying_once(&self) {
        {
            let mut state = self.state.lock();
            if state.stream_close_started {
                return;
            }
            state.stream_close_started = true;
        }
        self.underlying.close();
    }

    fn enqueue_command(&self, state: &mut State, session_id: u8, payload: Vec<u8>) -> bool {
        if !state.has_command_capacity(payload.len()) {
            return false;
        }
        state.command_bytes += payload.len();
        state.commands.push_back(Command { session_id, payload });
        self.changed.notify_all();
        true
    }

    fn wait_for(&self, state: &mut MutexGuard<'_, State>, timeout_millis: u64, ready: impl Fn(&State) -> bool) -> bool {
        if ready(state) {
            return true;
        }
        if timeout_millis == 0 {
            return false;
        }
        let deadline = Instant::now().checked_add(Duration::from_millis(timeout_millis));
        while !ready(state) {
            match deadline {
                Some(deadline) => {
                    if self.changed.wait_until(state, deadline).timed_out() {
                        return ready(state);
                    }
                }
                None => self.changed.wait(state),
            }
        }
        true
    }
}

enum PumpExit {
    Finished,
    Returned,
}

#[cfg(test)]
mod tests {
    use super::*;
    use cars_core::testing::duplex_pair;

    fn no_artwork() -> ArtworkSink {
        Arc::new(|_| {})
    }

    #[test]
    fn a_wired_link_sends_the_marker_and_synchronization_first() {
        let (accessory, device) = duplex_pair();
        let channel = Iap2LinkChannel::open(accessory, no_artwork());
        let mut received = Vec::new();
        let until = Instant::now() + Duration::from_secs(2);
        while received.len() < Iap2LinkEngine::IAP2_MARKER.len() + 9 && Instant::now() < until {
            if let Some(bytes) = device.recv(4_096, 50).unwrap() {
                received.extend_from_slice(&bytes);
            }
        }
        assert_eq!(&received[..6], &Iap2LinkEngine::IAP2_MARKER);
        assert_eq!(&received[6..8], &[0xff, 0x5a]);
        assert_eq!(received[10] & 0x80, 0x80);
        assert!(!channel.await_ready(0).unwrap());
        channel.close().unwrap();
    }

    #[test]
    fn oversized_and_post_close_sends_are_rejected() {
        let (accessory, _device) = duplex_pair();
        let channel = Iap2LinkChannel::open(accessory, no_artwork());
        let oversized = vec![0; Iap2LinkEngine::MAX_PAYLOAD_BYTES + 1];
        assert!(matches!(
            channel.send_control(&oversized),
            Err(Iap2Error::InvalidArgument(_))
        ));
        assert!(channel.send_control(&[1, 2, 3]).unwrap());
        channel.close().unwrap();
        assert!(!channel.send_control(&[1]).unwrap());
        assert!(!channel.send_control_await_capacity(&[1], 10).unwrap());
        assert_eq!(channel.recv_control(10).unwrap(), None);
        channel.close().unwrap();
    }

    #[test]
    fn the_command_queue_is_bounded() {
        let (accessory, _device) = duplex_pair();
        let channel = Iap2LinkChannel::open(accessory, no_artwork());
        for _ in 0..MAX_PENDING_COMMANDS {
            assert!(channel.send_control(&[0]).unwrap());
        }
        assert!(!channel.send_control(&[0]).unwrap());
        let started = Instant::now();
        assert!(!channel.send_control_await_capacity(&[0], 50).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(45));
        channel.close().unwrap();
    }

    #[test]
    fn a_flood_waits_for_the_consumer_instead_of_overflowing_the_received_queue() {
        const COUNT: usize = 3_000;
        let (accessory, device) = duplex_pair();
        let channel = Iap2LinkChannel::open(accessory, no_artwork());
        let mut peer = Iap2LinkEngine::new(wired_link_config()).unwrap();
        peer.start(false, now_millis());
        let until = Instant::now() + Duration::from_secs(5);
        while !(channel.await_ready(0).unwrap() && peer.writable()) {
            assert!(Instant::now() < until, "negotiation did not finish");
            device.send(&peer.take_output()).unwrap();
            if let Some(bytes) = device.recv(4_096, 5).unwrap() {
                peer.feed(&bytes, now_millis());
            }
            peer.advance_time(now_millis());
        }
        for index in 0..COUNT {
            peer.send_control(&(index as u16).to_be_bytes(), now_millis()).unwrap();
        }
        device.send(&peer.take_output()).unwrap();

        let until = Instant::now() + Duration::from_secs(5);
        while channel.inner.state.lock().controls.len() < MAX_PENDING_CONTROLS {
            channel.await_ready(0).unwrap();
            assert!(Instant::now() < until, "the received queue never filled");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        {
            let state = channel.inner.state.lock();
            assert!(!state.terminated);
            assert_eq!(state.controls.len(), MAX_PENDING_CONTROLS);
        }
        for index in 0..COUNT {
            let expected = (index as u16).to_be_bytes().to_vec();
            assert_eq!(channel.recv_control(2_000).unwrap(), Some(expected));
        }
        channel.close().unwrap();
    }

    #[test]
    fn end_of_stream_terminates_with_a_failure() {
        let (accessory, device) = duplex_pair();
        let channel = Iap2LinkChannel::open(accessory, no_artwork());
        device.close();
        let error = channel.recv_control(2_000).unwrap_err();
        assert!(
            matches!(&error, Iap2Error::Closed(message) if message == "iAP2 link ended")
                || matches!(&error, Iap2Error::Io(io) if io.kind() == std::io::ErrorKind::BrokenPipe),
            "{error}"
        );
        assert!(channel.await_ready(10).is_err());
        assert!(channel.close().is_err());
    }

    #[test]
    fn close_unblocks_a_waiting_receiver() {
        let (accessory, _device) = duplex_pair();
        let channel = Arc::new(Iap2LinkChannel::open(accessory, no_artwork()));
        let receiver = Arc::clone(&channel);
        let started = Instant::now();
        let handle = std::thread::spawn(move || receiver.recv_control(10_000));
        std::thread::sleep(Duration::from_millis(50));
        channel.close().unwrap();
        assert_eq!(handle.join().unwrap().unwrap(), None);
        assert!(started.elapsed() < Duration::from_millis(1_000));
    }
}
