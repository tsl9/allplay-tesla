// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/session/Iap2Session.kt).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use cars_core::{Diag, DuplexStream};

use crate::body::builder::Iap2BodyBuilder;
use crate::body::reader::Iap2BodyReader;
use crate::catalog::Iap2Endpoint;
use crate::csm_channel::Iap2CsmChannel;
use crate::message::messages::Iap2Messages;
use crate::trace::formatter::{Iap2FrameFormatter, Iap2TraceDirection};
use crate::{ArtworkSink, CsmSession, Iap2Error, Iap2Frame};

/// One iAP2 CSM session: the protocol-facing facade over [`Iap2CsmChannel`] that sends and receives
/// complete frames and traces each one through [`Iap2FrameFormatter`].
pub struct Iap2Session {
    channel: Iap2CsmChannel,
    trace_context: String,
    on_trace: Diag,
}

impl Iap2Session {
    pub const DEFAULT_SEND_TIMEOUT_MILLIS: u64 = 5_000;

    /// Wired (carkit): we initiate the link.
    pub fn open(
        underlying: Arc<dyn DuplexStream>,
        trace_context: &str,
        on_trace: Diag,
        on_artwork: ArtworkSink,
    ) -> Arc<Self> {
        Self::wrap(Iap2CsmChannel::open(underlying, on_artwork), trace_context, on_trace)
    }

    /// Bluetooth RFCOMM: the phone initiates and acknowledgements are on.
    pub fn open_wireless(
        underlying: Arc<dyn DuplexStream>,
        trace_context: &str,
        on_trace: Diag,
        on_artwork: ArtworkSink,
    ) -> Arc<Self> {
        Self::wrap(
            Iap2CsmChannel::open_wireless(underlying, on_artwork),
            trace_context,
            on_trace,
        )
    }

    /// The AirPlay type-130 tunnel.
    pub fn open_tunnel(
        underlying: Arc<dyn DuplexStream>,
        trace_context: &str,
        on_trace: Diag,
        on_artwork: ArtworkSink,
    ) -> Arc<Self> {
        Self::wrap(
            Iap2CsmChannel::open_tunnel(underlying, on_artwork),
            trace_context,
            on_trace,
        )
    }

    pub fn wrap(channel: Iap2CsmChannel, trace_context: &str, on_trace: Diag) -> Arc<Self> {
        Arc::new(Self {
            channel,
            trace_context: trace_context.to_owned(),
            on_trace,
        })
    }

    pub fn try_await_ready(&self, timeout_millis: u64) -> Result<bool, Iap2Error> {
        let ready = self.channel.await_ready(timeout_millis)?;
        self.emit_trace(&format!("IAP2 READY [{}] ready={ready}", self.trace_context));
        Ok(ready)
    }

    pub fn send_endpoint(
        &self,
        endpoint: Iap2Endpoint,
        timeout_millis: u64,
        block: impl FnOnce(&mut Iap2BodyBuilder),
    ) -> Result<(), Iap2Error> {
        self.send_frame(&Iap2Messages::build(endpoint, block)?, timeout_millis)
    }

    pub fn send_raw(
        &self,
        message_id: u16,
        timeout_millis: u64,
        block: impl FnOnce(&mut Iap2BodyBuilder),
    ) -> Result<(), Iap2Error> {
        self.send_frame(&Iap2Messages::build_raw(message_id, block)?, timeout_millis)
    }

    pub fn reader(&self, frame: &Iap2Frame) -> Result<Iap2BodyReader, Iap2Error> {
        Iap2Messages::reader(frame)
    }

    /// Closes the channel, returning a stream or worker failure the link recorded.
    pub fn try_close(&self) -> Result<(), Iap2Error> {
        let result = self.channel.close();
        self.emit_trace(&format!("IAP2 CLOSE [{}]", self.trace_context));
        result
    }

    fn send_frame(&self, frame: &Iap2Frame, timeout_millis: u64) -> Result<(), Iap2Error> {
        match self.channel.send(frame, timeout_millis) {
            Ok(()) => {
                self.emit_frame_trace(Iap2TraceDirection::Tx, frame);
                Ok(())
            }
            Err(failure) => {
                self.emit_trace(&Iap2FrameFormatter::format_failure(
                    Iap2TraceDirection::Tx,
                    &self.trace_context,
                    Some(frame.message_id()),
                    &failure,
                ));
                Err(failure)
            }
        }
    }

    fn emit_frame_trace(&self, direction: Iap2TraceDirection, frame: &Iap2Frame) {
        self.emit_trace(&Iap2FrameFormatter::format(direction, &self.trace_context, frame));
    }

    fn emit_trace(&self, message: &str) {
        let on_trace = &self.on_trace;
        if catch_unwind(AssertUnwindSafe(|| on_trace(message))).is_err() {
            tracing::warn!("iAP2 trace consumer panicked");
        }
    }
}

impl CsmSession for Iap2Session {
    fn await_ready(&self, timeout_millis: u64) -> bool {
        match self.try_await_ready(timeout_millis) {
            Ok(ready) => ready,
            Err(failure) => {
                tracing::warn!("iAP2 [{}] await ready failed: {failure}", self.trace_context);
                false
            }
        }
    }

    fn send(&self, frame: &Iap2Frame, timeout_millis: u64) -> Result<(), Iap2Error> {
        self.send_frame(frame, timeout_millis)
    }

    fn recv(&self, timeout_millis: u64) -> Result<Option<Iap2Frame>, Iap2Error> {
        match self.channel.recv(timeout_millis) {
            Ok(frame) => {
                if let Some(frame) = &frame {
                    self.emit_frame_trace(Iap2TraceDirection::Rx, frame);
                }
                Ok(frame)
            }
            Err(failure) => {
                self.emit_trace(&Iap2FrameFormatter::format_failure(
                    Iap2TraceDirection::Rx,
                    &self.trace_context,
                    None,
                    &failure,
                ));
                Err(failure)
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.channel.is_closed()
    }

    fn close(&self) {
        if let Err(failure) = self.try_close() {
            tracing::debug!("iAP2 [{}] close: {failure}", self.trace_context);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use cars_core::testing::duplex_pair;
    use crossbeam_channel::{Receiver, Sender, unbounded};
    use parking_lot::Mutex;

    use super::*;
    use crate::link::engine::{Event, Iap2LinkConfig, Iap2LinkEngine};
    use crate::link::file_transfer::Iap2ArtworkTransfer;
    use crate::wire::csm_framer::Iap2CsmFramer;

    const FRAMES: usize = 100;
    const LARGE_INDEX: usize = 50;

    fn now_millis() -> u64 {
        cars_core::time::nano_time() / 1_000_000
    }

    fn payload(index: usize) -> Vec<u8> {
        if index == LARGE_INDEX {
            return (0..Iap2CsmFramer::MAX_BODY_BYTES)
                .map(|offset| (offset * 31 + 7) as u8)
                .collect();
        }
        let length = (index * 37) % 700;
        (0..length).map(|offset| (index + offset * 7) as u8).collect()
    }

    fn frame(index: usize, base: u16) -> Iap2Frame {
        Iap2Frame::new(base + index as u16, payload(index)).unwrap()
    }

    struct Traces(Arc<Mutex<Vec<String>>>);

    impl Traces {
        fn new() -> (Self, Diag) {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&lines);
            (
                Self(lines),
                Arc::new(move |line: &str| sink.lock().push(line.to_owned())),
            )
        }

        fn any(&self, prefix: &str) -> bool {
            self.0.lock().iter().any(|line| line.starts_with(prefix))
        }

        fn count(&self, prefix: &str) -> usize {
            self.0.lock().iter().filter(|line| line.starts_with(prefix)).count()
        }
    }

    fn no_artwork() -> ArtworkSink {
        Arc::new(|_| {})
    }

    fn device_config(zero_acknowledgements: bool) -> Iap2LinkConfig {
        Iap2LinkConfig {
            max_outgoing: 8,
            acknowledgement_timeout_millis: 200,
            zero_acknowledgements,
            ..Iap2LinkConfig::default()
        }
    }

    struct DeviceHarness {
        stream: Arc<dyn DuplexStream>,
        commands: Sender<(u8, Vec<u8>)>,
        frames: Receiver<Iap2Frame>,
        file_replies: Receiver<Vec<u8>>,
        peer_limit: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Mutex<Option<JoinHandle<()>>>,
    }

    impl DeviceHarness {
        fn start(stream: Arc<dyn DuplexStream>, config: Iap2LinkConfig, initiates: bool) -> Self {
            let (commands, command_rx) = unbounded::<(u8, Vec<u8>)>();
            let (frame_tx, frames) = unbounded();
            let (reply_tx, file_replies) = unbounded();
            let peer_limit = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stream = Arc::clone(&stream);
            let thread_limit = Arc::clone(&peer_limit);
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                let mut engine = Iap2LinkEngine::new(config).unwrap();
                let mut framer = Iap2CsmFramer::new();
                let mut pending = VecDeque::new();
                engine.start(initiates, now_millis());
                while !thread_stop.load(Ordering::SeqCst) {
                    pending.extend(command_rx.try_iter());
                    while engine.writable() {
                        let Some((session_id, bytes)) = pending.pop_front() else {
                            break;
                        };
                        engine.send_session(session_id, &bytes, now_millis()).unwrap();
                    }
                    engine.advance_time(now_millis());
                    let output = engine.take_output();
                    if !output.is_empty() && thread_stream.send(&output).is_err() {
                        return;
                    }
                    while let Some(event) = engine.poll_event() {
                        match event {
                            Event::Control(bytes) => {
                                for frame in framer.offer(&bytes).unwrap() {
                                    let _ = frame_tx.send(frame);
                                }
                            }
                            Event::Session { session_id, bytes } => {
                                assert_eq!(session_id, Iap2LinkEngine::FILE_TRANSFER_SESSION_ID);
                                let _ = reply_tx.send(bytes);
                            }
                            Event::Writable(true) => {
                                let limit = usize::from(engine.peer_synchronization().max_length) - 10;
                                thread_limit.store(limit, Ordering::SeqCst);
                            }
                            Event::Writable(false) => {}
                            Event::Dead(_) => return,
                        }
                    }
                    match thread_stream.recv(8_192, 5) {
                        Ok(Some(bytes)) if bytes.is_empty() => engine.feed_eof(),
                        Ok(Some(bytes)) => engine.feed(&bytes, now_millis()),
                        Ok(None) => {}
                        Err(_) => return,
                    }
                }
            });
            Self {
                stream,
                commands,
                frames,
                file_replies,
                peer_limit,
                stop,
                handle: Mutex::new(Some(handle)),
            }
        }

        fn await_peer_limit(&self) -> usize {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                let limit = self.peer_limit.load(Ordering::SeqCst);
                if limit > 0 {
                    return limit;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("device link never became writable");
        }

        fn send_frame(&self, frame: &Iap2Frame) {
            let limit = self.await_peer_limit();
            for chunk in Iap2CsmFramer::split_for_link(frame, limit).unwrap() {
                self.commands.send((Iap2LinkEngine::CONTROL_SESSION_ID, chunk)).unwrap();
            }
        }

        fn send_file_transfer(&self, datagram: Vec<u8>) {
            self.commands
                .send((Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, datagram))
                .unwrap();
        }

        fn recv_frame(&self) -> Iap2Frame {
            self.frames.recv_timeout(Duration::from_secs(10)).unwrap()
        }

        fn stop(&self) {
            self.stop.store(true, Ordering::SeqCst);
            self.stream.close();
            if let Some(handle) = self.handle.lock().take() {
                handle.join().unwrap();
            }
        }
    }

    impl Drop for DeviceHarness {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            self.stream.close();
        }
    }

    fn exchange(
        session: &Arc<Iap2Session>,
        send_peer: impl FnOnce(Vec<Iap2Frame>) + Send + 'static,
        recv_peer: impl FnOnce(usize) -> Vec<Iap2Frame>,
    ) {
        let to_peer: Vec<_> = (0..FRAMES).map(|index| frame(index, 0x1000)).collect();
        let from_peer: Vec<_> = (0..FRAMES).map(|index| frame(index, 0x2000)).collect();
        let sender = Arc::clone(session);
        let outgoing = to_peer.clone();
        let sending = std::thread::spawn(move || {
            for frame in &outgoing {
                CsmSession::send(sender.as_ref(), frame, 5_000).unwrap();
            }
        });
        assert_eq!(recv_peer(FRAMES), to_peer);
        sending.join().unwrap();
        let peer_frames = from_peer.clone();
        let peer_sending = std::thread::spawn(move || send_peer(peer_frames));
        for expected in &from_peer {
            assert_eq!(&session.recv(10_000).unwrap().unwrap(), expected);
        }
        peer_sending.join().unwrap();
    }

    #[test]
    fn an_accessory_session_and_a_device_engine_exchange_a_hundred_frames_each_way() {
        let (accessory, device) = duplex_pair();
        let (traces, on_trace) = Traces::new();
        let session = Iap2Session::open(accessory, "wired", on_trace, no_artwork());
        let harness = Arc::new(DeviceHarness::start(device, device_config(true), false));
        assert!(session.await_ready(5_000));
        let limit = harness.await_peer_limit();
        assert!(payload(LARGE_INDEX).len() + Iap2CsmFramer::HEADER_BYTES > limit);
        let sender = Arc::clone(&harness);
        let receiver = Arc::clone(&harness);
        exchange(
            &session,
            move |frames| {
                for frame in &frames {
                    sender.send_frame(frame);
                }
            },
            move |count| (0..count).map(|_| receiver.recv_frame()).collect(),
        );
        assert!(traces.any("IAP2 READY [wired] ready=true"));
        assert_eq!(traces.count("IAP2 TX [wired] 0x1"), FRAMES);
        assert_eq!(traces.count("IAP2 RX [wired] 0x2"), FRAMES);
        session.close();
        assert!(traces.any("IAP2 CLOSE [wired]"));
        harness.stop();
    }

    #[test]
    fn two_sessions_joined_by_a_duplex_pair_exchange_a_hundred_frames_each_way() {
        let (left, right) = duplex_pair();
        let accessory = Iap2Session::open(left, "wired", Arc::new(|_| {}), no_artwork());
        let peer = Iap2Session::open_tunnel(right, "wireless-tunnel", Arc::new(|_| {}), no_artwork());
        assert!(accessory.await_ready(5_000));
        assert!(peer.await_ready(5_000));
        let peer_sender = Arc::clone(&peer);
        let peer_receiver = Arc::clone(&peer);
        exchange(
            &accessory,
            move |frames| {
                for frame in &frames {
                    CsmSession::send(peer_sender.as_ref(), frame, 5_000).unwrap();
                }
            },
            move |count| {
                (0..count)
                    .map(|_| peer_receiver.recv(10_000).unwrap().unwrap())
                    .collect()
            },
        );
        accessory.close();
        peer.close();
    }

    #[test]
    fn two_sessions_stream_a_hundred_frames_both_ways_at_once_without_pacing() {
        let (left, right) = duplex_pair();
        let accessory = Iap2Session::open(left, "wired", Arc::new(|_| {}), no_artwork());
        let peer = Iap2Session::open_tunnel(right, "wireless-tunnel", Arc::new(|_| {}), no_artwork());
        assert!(accessory.await_ready(5_000));
        assert!(peer.await_ready(5_000));
        let send_all = |session: &Arc<Iap2Session>, base: u16| {
            let session = Arc::clone(session);
            std::thread::spawn(move || {
                for index in 0..FRAMES {
                    CsmSession::send(session.as_ref(), &frame(index, base), 5_000).unwrap();
                }
            })
        };
        let recv_all = |session: &Arc<Iap2Session>| {
            let session = Arc::clone(session);
            std::thread::spawn(move || {
                (0..FRAMES)
                    .map(|_| session.recv(10_000).unwrap().unwrap())
                    .collect::<Vec<_>>()
            })
        };
        let receivers = [recv_all(&accessory), recv_all(&peer)];
        let senders = [send_all(&accessory, 0x1000), send_all(&peer, 0x2000)];
        for sender in senders {
            sender.join().unwrap();
        }
        let [to_accessory, to_peer] = receivers.map(|receiver| receiver.join().unwrap());
        assert_eq!(
            to_peer,
            (0..FRAMES).map(|index| frame(index, 0x1000)).collect::<Vec<_>>()
        );
        assert_eq!(
            to_accessory,
            (0..FRAMES).map(|index| frame(index, 0x2000)).collect::<Vec<_>>()
        );
        accessory.close();
        peer.close();
    }

    #[test]
    fn a_wireless_session_negotiates_when_the_phone_initiates_with_acknowledgements() {
        let (accessory, device) = duplex_pair();
        let session = Iap2Session::open_wireless(accessory, "wireless", Arc::new(|_| {}), no_artwork());
        let harness = DeviceHarness::start(device, device_config(false), true);
        assert!(session.await_ready(5_000));
        for index in 0..40 {
            CsmSession::send(session.as_ref(), &frame(index, 0x1000), 5_000).unwrap();
            harness.send_frame(&frame(index, 0x2000));
        }
        for index in 0..40 {
            assert_eq!(harness.recv_frame(), frame(index, 0x1000));
            assert_eq!(session.recv(5_000).unwrap().unwrap(), frame(index, 0x2000));
        }
        session.close();
        harness.stop();
    }

    #[test]
    fn await_ready_times_out_when_the_peer_never_answers() {
        let (accessory, _silent) = duplex_pair();
        let (traces, on_trace) = Traces::new();
        let session = Iap2Session::open(accessory, "wired", on_trace, no_artwork());
        let started = Instant::now();
        assert!(!session.await_ready(200));
        assert!(started.elapsed() >= Duration::from_millis(190));
        assert!(traces.any("IAP2 READY [wired] ready=false"));
        assert!(!session.is_closed());
        let frame = Iap2Frame::new(0x1d00, Vec::new()).unwrap();
        assert!(CsmSession::send(session.as_ref(), &frame, 10).is_err());
        assert!(traces.any("IAP2 TX [wired] 0x1d00"));
        session.close();
    }

    #[test]
    fn recv_times_out_then_reports_closed_after_the_stream_ends() {
        let (accessory, device) = duplex_pair();
        let (traces, on_trace) = Traces::new();
        let session = Iap2Session::open(accessory, "wired", on_trace, no_artwork());
        let harness = DeviceHarness::start(device, device_config(true), false);
        assert!(session.await_ready(5_000));
        let started = Instant::now();
        assert!(session.recv(100).unwrap().is_none());
        assert!(started.elapsed() >= Duration::from_millis(95));
        assert!(!session.is_closed());
        harness.stop();
        let error = session.recv(2_000).unwrap_err();
        assert!(matches!(error, Iap2Error::Closed(_)));
        assert_eq!(error.to_string(), "iAP2 link ended");
        assert!(session.is_closed());
        assert!(session.recv(10).is_err());
        assert!(traces.any("IAP2 RX [wired] FAILED: iAP2 link ended"));
        assert!(session.try_close().is_ok());
    }

    #[test]
    fn close_from_another_thread_unblocks_recv_promptly() {
        let (accessory, device) = duplex_pair();
        let session = Iap2Session::open(accessory, "wired", Arc::new(|_| {}), no_artwork());
        let harness = DeviceHarness::start(device, device_config(true), false);
        assert!(session.await_ready(5_000));
        let receiver = Arc::clone(&session);
        let blocked = std::thread::spawn(move || {
            let result = receiver.recv(10_000);
            (result.map(|frame| frame.is_none()).ok(), Instant::now())
        });
        std::thread::sleep(Duration::from_millis(100));
        let closed_at = Instant::now();
        let closer = Arc::clone(&session);
        std::thread::spawn(move || closer.close()).join().unwrap();
        let (outcome, returned_at) = blocked.join().unwrap();
        assert_eq!(outcome, Some(true));
        assert!(returned_at.duration_since(closed_at) < Duration::from_millis(300));
        assert!(session.is_closed());
        harness.stop();
    }

    #[test]
    fn an_artwork_transfer_from_the_device_reaches_the_sink_intact() {
        let (accessory, device) = duplex_pair();
        let (artwork_tx, artwork_rx) = unbounded::<Iap2ArtworkTransfer>();
        let session = Iap2Session::open(
            accessory,
            "wired",
            Arc::new(|_| {}),
            Arc::new(move |transfer| {
                let _ = artwork_tx.send(transfer);
            }),
        );
        let harness = DeviceHarness::start(device, device_config(true), false);
        assert!(session.await_ready(5_000));
        harness.await_peer_limit();

        let artwork: Vec<u8> = (0..150_000u32).map(|it| (it * 13 + it / 251) as u8).collect();
        let mut setup = vec![0x81, 0x04];
        setup.extend_from_slice(&(artwork.len() as u64).to_be_bytes());
        setup.extend_from_slice(&2u16.to_be_bytes());
        harness.send_file_transfer(setup);
        let chunks: Vec<_> = artwork.chunks(4_000).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            let flags = if index == 0 {
                0x80
            } else if index == chunks.len() - 1 {
                0x40
            } else {
                0
            };
            let mut datagram = vec![0x81, flags];
            datagram.extend_from_slice(chunk);
            harness.send_file_transfer(datagram);
        }

        let completed = artwork_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(completed.id, 0x81);
        assert_eq!(completed.bytes, artwork);
        let replies: Vec<_> = (0..2)
            .map(|_| harness.file_replies.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(replies, vec![vec![0x81, 1], vec![0x81, 5]]);
        assert!(session.recv(50).unwrap().is_none());
        session.close();
        harness.stop();
    }

    #[test]
    fn a_panicking_trace_consumer_does_not_break_the_session() {
        let (accessory, _silent) = duplex_pair();
        let session = Iap2Session::open(
            accessory,
            "wired",
            Arc::new(|_| panic!("trace consumer failure")),
            no_artwork(),
        );
        assert!(!session.await_ready(20));
        session.close();
        assert!(session.is_closed());
    }
}
