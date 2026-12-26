// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2CsmChannel.kt).

use std::collections::VecDeque;
use std::sync::Arc;

use cars_core::DuplexStream;
use cars_core::time::nano_time;
use parking_lot::Mutex;

use crate::Iap2Error;
use crate::link::channel::{Iap2LinkChannel, copy_error};
use crate::link::file_transfer::ArtworkSink;
use crate::wire::csm_framer::Iap2CsmFramer;
use crate::wire::parameter::Iap2Frame;

const MAX_PENDING_FRAMES: usize = 64;
const MAX_PENDING_FRAME_BYTES: usize = 1_048_576;
const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const MAX_TIMEOUT_MILLIS: u64 = 5 * 60 * 1_000;

#[derive(Default)]
struct ChannelState {
    closed: bool,
    terminal_failure: Option<Iap2Error>,
}

struct ReceiveState {
    framer: Iap2CsmFramer,
    received_frames: VecDeque<Iap2Frame>,
    received_bytes: usize,
}

/// Blocking CSM facade over one owned [`Iap2LinkChannel`].
///
/// Sending waits for a completed iAP2 negotiation so every complete CSM frame can be split to the peer's
/// advertised session-10 limit. One receiver owns the stateful framer; concurrent senders are serialized
/// so their split frames cannot interleave. Closing this channel closes its link and the link's owned
/// byte stream.
pub struct Iap2CsmChannel {
    link: Iap2LinkChannel,
    state: Mutex<ChannelState>,
    send_lock: Mutex<()>,
    receive: Mutex<ReceiveState>,
}

impl Iap2CsmChannel {
    pub const DEFAULT_SEND_TIMEOUT_MILLIS: u64 = 5_000;

    /// Opens the owned iAP2 link over an owned carkit stream.
    pub fn open(underlying: Arc<dyn DuplexStream>, on_artwork: ArtworkSink) -> Self {
        Self::new(Iap2LinkChannel::open(underlying, on_artwork))
    }

    /// Opens the owned iAP2 link over an owned wireless RFCOMM stream.
    pub fn open_wireless(underlying: Arc<dyn DuplexStream>, on_artwork: ArtworkSink) -> Self {
        Self::new(Iap2LinkChannel::open_wireless(underlying, on_artwork))
    }

    /// Opens the owned iAP2 link over an AirPlay type-130 tunnel.
    pub fn open_tunnel(underlying: Arc<dyn DuplexStream>, on_artwork: ArtworkSink) -> Self {
        Self::new(Iap2LinkChannel::open_tunnel(underlying, on_artwork))
    }

    fn new(link: Iap2LinkChannel) -> Self {
        Self {
            link,
            state: Mutex::new(ChannelState::default()),
            send_lock: Mutex::new(()),
            receive: Mutex::new(ReceiveState {
                framer: Iap2CsmFramer::new(),
                received_frames: VecDeque::new(),
                received_bytes: 0,
            }),
        }
    }

    /// True once this channel is closed or has recorded a terminal transport failure.
    pub fn is_closed(&self) -> bool {
        let state = self.state.lock();
        state.closed || state.terminal_failure.is_some()
    }

    /// Waits for the underlying link to negotiate a writable session 10.
    pub fn await_ready(&self, timeout_millis: u64) -> Result<bool, Iap2Error> {
        require_timeout(timeout_millis)?;
        self.check_open()?;
        let ready = match self.link.await_ready(timeout_millis) {
            Ok(ready) => ready,
            Err(failure) => return Err(self.fail_closed(failure)),
        };
        if ready && self.link.peer_max_control_payload_bytes().is_none() {
            return Err(self.fail_closed(Iap2Error::Protocol(
                "iAP2 link became writable without a peer control payload limit".into(),
            )));
        }
        Ok(ready)
    }

    /// Queues one complete CSM frame. Call [`await_ready`](Self::await_ready) successfully first.
    ///
    /// A refused fragment can mean an earlier fragment of this frame was accepted; continuing would
    /// corrupt CSM framing, so the owned link is closed and an error returned instead.
    pub fn send(&self, frame: &Iap2Frame, timeout_millis: u64) -> Result<(), Iap2Error> {
        require_timeout(timeout_millis)?;
        let _sending = self.send_lock.lock();
        self.check_open()?;
        let peer_limit = self
            .link
            .peer_max_control_payload_bytes()
            .ok_or_else(|| Iap2Error::IllegalState("CSM send requires a successful iAP2 awaitReady".into()))?;
        let chunks = Iap2CsmFramer::split_for_link(frame, peer_limit)?;
        let deadline_nanos = deadline_after(timeout_millis);
        for chunk in chunks {
            let queued = match self
                .link
                .send_control_await_capacity(&chunk, remaining_millis(deadline_nanos))
            {
                Ok(queued) => queued,
                Err(failure) => return Err(self.fail_closed(failure)),
            };
            if !queued {
                return Err(self.fail_closed(Iap2Error::TimedOut(
                    "iAP2 could not queue the complete CSM frame before its timeout".into(),
                )));
            }
        }
        Ok(())
    }

    /// The next complete CSM frame; Ok(None) on timeout or clean close, Err on failure. One control
    /// payload can decode into several frames; the remainder stays in a bounded queue for later calls.
    pub fn recv(&self, timeout_millis: u64) -> Result<Option<Iap2Frame>, Iap2Error> {
        require_timeout(timeout_millis)?;
        let mut receive = self.receive.lock();
        if let Some(frame) = take_received(&mut receive) {
            return Ok(Some(frame));
        }
        let deadline_nanos = deadline_after(timeout_millis);
        loop {
            self.check_open()?;
            let control = match self.link.recv_control(remaining_millis(deadline_nanos)) {
                Ok(Some(control)) => control,
                Ok(None) => return Ok(None),
                Err(failure) => return Err(self.fail_closed(failure)),
            };
            let frames = match receive.framer.offer(&control) {
                Ok(frames) => frames,
                Err(failure) => {
                    return Err(
                        self.fail_closed(Iap2Error::Protocol(format!("Invalid CSM control payload: {failure}")))
                    );
                }
            };
            for frame in frames {
                self.enqueue(&mut receive, frame)?;
            }
            if let Some(frame) = take_received(&mut receive) {
                return Ok(Some(frame));
            }
            if remaining_millis(deadline_nanos) == 0 {
                return Ok(None);
            }
        }
    }

    /// Closes the owned iAP2 link and its owned byte stream.
    pub fn close(&self) -> Result<(), Iap2Error> {
        {
            let mut state = self.state.lock();
            if state.closed {
                return Ok(());
            }
            state.closed = true;
        }
        match self.link.close() {
            Ok(()) => Ok(()),
            Err(failure) => Err(self.terminalize(failure)),
        }
    }

    fn enqueue(&self, receive: &mut ReceiveState, frame: Iap2Frame) -> Result<(), Iap2Error> {
        let encoded_bytes = encoded_size(&frame);
        if receive.received_frames.len() >= MAX_PENDING_FRAMES
            || encoded_bytes > MAX_PENDING_FRAME_BYTES.saturating_sub(receive.received_bytes)
        {
            return Err(self.fail_closed(Iap2Error::Protocol("CSM received-frame queue limit exceeded".into())));
        }
        receive.received_frames.push_back(frame);
        receive.received_bytes += encoded_bytes;
        Ok(())
    }

    fn check_open(&self) -> Result<(), Iap2Error> {
        let state = self.state.lock();
        if let Some(failure) = &state.terminal_failure {
            return Err(copy_error(failure));
        }
        if state.closed {
            return Err(Iap2Error::Closed("CSM channel is closed".into()));
        }
        Ok(())
    }

    fn fail_closed(&self, failure: Iap2Error) -> Iap2Error {
        let terminal = self.terminalize(failure);
        let _ = self.close();
        terminal
    }

    fn terminalize(&self, failure: Iap2Error) -> Iap2Error {
        let mut state = self.state.lock();
        match &state.terminal_failure {
            Some(prior) => copy_error(prior),
            None => {
                let copy = copy_error(&failure);
                state.terminal_failure = Some(failure);
                copy
            }
        }
    }
}

fn take_received(receive: &mut ReceiveState) -> Option<Iap2Frame> {
    let frame = receive.received_frames.pop_front()?;
    receive.received_bytes = receive.received_bytes.saturating_sub(encoded_size(&frame));
    Some(frame)
}

fn encoded_size(frame: &Iap2Frame) -> usize {
    Iap2CsmFramer::HEADER_BYTES + frame.payload().len()
}

fn deadline_after(timeout_millis: u64) -> u64 {
    nano_time().saturating_add(timeout_millis.saturating_mul(NANOS_PER_MILLISECOND))
}

fn remaining_millis(deadline_nanos: u64) -> u64 {
    let remaining = deadline_nanos.saturating_sub(nano_time());
    if remaining == 0 {
        return 0;
    }
    MAX_TIMEOUT_MILLIS.min(remaining.div_ceil(NANOS_PER_MILLISECOND))
}

fn require_timeout(timeout_millis: u64) -> Result<(), Iap2Error> {
    if timeout_millis > MAX_TIMEOUT_MILLIS {
        return Err(Iap2Error::InvalidArgument(format!(
            "timeoutMillis must be in 0..{MAX_TIMEOUT_MILLIS}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cars_core::testing::duplex_pair;

    fn no_artwork() -> ArtworkSink {
        Arc::new(|_| {})
    }

    #[test]
    fn timeouts_outside_the_allowed_range_are_rejected() {
        let (accessory, _device) = duplex_pair();
        let channel = Iap2CsmChannel::open(accessory, no_artwork());
        assert!(matches!(
            channel.recv(MAX_TIMEOUT_MILLIS + 1),
            Err(Iap2Error::InvalidArgument(_))
        ));
        assert!(matches!(
            channel.await_ready(MAX_TIMEOUT_MILLIS + 1),
            Err(Iap2Error::InvalidArgument(_))
        ));
        channel.close().unwrap();
    }

    #[test]
    fn send_before_ready_is_an_illegal_state() {
        let (accessory, _device) = duplex_pair();
        let channel = Iap2CsmChannel::open(accessory, no_artwork());
        let frame = Iap2Frame::new(0x1d00, Vec::new()).unwrap();
        assert!(matches!(channel.send(&frame, 10), Err(Iap2Error::IllegalState(_))));
        assert!(!channel.is_closed());
        channel.close().unwrap();
    }

    #[test]
    fn operations_after_close_report_the_closed_channel() {
        let (accessory, _device) = duplex_pair();
        let channel = Iap2CsmChannel::open(accessory, no_artwork());
        channel.close().unwrap();
        channel.close().unwrap();
        assert!(channel.is_closed());
        let error = channel.recv(10).unwrap_err();
        assert_eq!(error.to_string(), "CSM channel is closed");
        assert!(channel.await_ready(10).is_err());
    }

    #[test]
    fn remaining_millis_rounds_up_and_clamps() {
        assert_eq!(remaining_millis(0), 0);
        let now = nano_time();
        assert!(remaining_millis(now + 1) <= 1);
        assert_eq!(remaining_millis(u64::MAX), MAX_TIMEOUT_MILLIS);
    }
}
