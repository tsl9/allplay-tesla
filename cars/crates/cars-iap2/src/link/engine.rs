// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2LinkEngine.kt).

use std::collections::VecDeque;

use crate::Iap2Error;

const HEADER_BYTES: usize = 9;
const CHECKSUM_BYTES: usize = 1;
const SESSION_DESCRIPTOR_BYTES: usize = 3;
const SYNCHRONIZATION_FIXED_BYTES: usize = 10;
const SYNCHRONIZATION_VERSION: u8 = 1;
const LINK_START_HIGH: u8 = 0xff;
const LINK_START_LOW: u8 = 0x5a;
const CONTROL_SYNCHRONIZE: u8 = 0x80;
const CONTROL_ACKNOWLEDGEMENT: u8 = 0x40;
const CONTROL_EXTENDED_ACKNOWLEDGEMENT: u8 = 0x20;
const CONTROL_RESET: u8 = 0x10;
const INITIAL_SEQUENCE: u8 = 99;
const MARKER_RESEND_MILLIS: u64 = 1_000;
const SYNCHRONIZATION_RESEND_MILLIS: u64 = 500;
const DEFAULT_RETRANSMISSION_TIMEOUT_MILLIS: u16 = 4_000;
const DEFAULT_MAX_RETRANSMISSIONS: u8 = 4;
const DEFAULT_MAX_ACKNOWLEDGEMENTS: u8 = 3;
const ACK_SLACK: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    Idle,
    Detecting,
    Negotiating,
    Normal,
    Dead,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Control(Vec<u8>),
    Session { session_id: u8, bytes: Vec<u8> },
    Writable(bool),
    Dead(Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionDescriptor {
    pub id: u8,
    pub kind: u8,
    pub version: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SynchronizationPayload {
    pub max_outgoing: u8,
    pub max_length: u16,
    pub retransmission_timeout_millis: u16,
    pub acknowledgement_timeout_millis: u16,
    pub max_retransmissions: u8,
    pub max_acknowledgements: u8,
    pub sessions: Vec<SessionDescriptor>,
}

impl SynchronizationPayload {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SYNCHRONIZATION_FIXED_BYTES + self.sessions.len() * SESSION_DESCRIPTOR_BYTES);
        out.push(SYNCHRONIZATION_VERSION);
        out.push(self.max_outgoing);
        out.extend_from_slice(&self.max_length.to_be_bytes());
        out.extend_from_slice(&self.retransmission_timeout_millis.to_be_bytes());
        out.extend_from_slice(&self.acknowledgement_timeout_millis.to_be_bytes());
        out.push(self.max_retransmissions);
        out.push(self.max_acknowledgements);
        for session in &self.sessions {
            out.extend_from_slice(&[session.id, session.kind, session.version]);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<SynchronizationPayload> {
        let fixed = bytes.get(..SYNCHRONIZATION_FIXED_BYTES)?;
        if fixed[0] != SYNCHRONIZATION_VERSION {
            return None;
        }
        let sessions = bytes[SYNCHRONIZATION_FIXED_BYTES..]
            .as_chunks::<SESSION_DESCRIPTOR_BYTES>()
            .0
            .iter()
            .map(|&[id, kind, version]| SessionDescriptor { id, kind, version })
            .collect();
        Some(SynchronizationPayload {
            max_outgoing: fixed[1],
            max_length: u16::from_be_bytes([fixed[2], fixed[3]]),
            retransmission_timeout_millis: u16::from_be_bytes([fixed[4], fixed[5]]),
            acknowledgement_timeout_millis: u16::from_be_bytes([fixed[6], fixed[7]]),
            max_retransmissions: fixed[8],
            max_acknowledgements: fixed[9],
            sessions,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2LinkConfig {
    pub max_outgoing: u8,
    pub max_outgoing_delta: u8,
    pub acknowledgement_timeout_millis: u16,
    pub zero_acknowledgements: bool,
    pub control_session_version: u8,
    pub maximum_queued_packets: usize,
    pub maximum_out_of_order_packets: usize,
    pub maximum_pending_output_bytes: usize,
    pub maximum_pending_events: usize,
}

impl Default for Iap2LinkConfig {
    fn default() -> Self {
        Self {
            max_outgoing: 30,
            max_outgoing_delta: 0,
            acknowledgement_timeout_millis: 500,
            zero_acknowledgements: false,
            control_session_version: 1,
            maximum_queued_packets: 64,
            maximum_out_of_order_packets: 64,
            maximum_pending_output_bytes: 1_048_576,
            maximum_pending_events: 256,
        }
    }
}

impl Iap2LinkConfig {
    pub fn validate(&self) -> Result<(), Iap2Error> {
        if !(1..=256).contains(&self.maximum_queued_packets) {
            return Err(Iap2Error::InvalidArgument(
                "maximumQueuedPackets must be in 1..256".into(),
            ));
        }
        if !(1..=256).contains(&self.maximum_out_of_order_packets) {
            return Err(Iap2Error::InvalidArgument(
                "maximumOutOfOrderPackets must be in 1..256".into(),
            ));
        }
        if self.maximum_pending_output_bytes < 1 {
            return Err(Iap2Error::InvalidArgument(
                "maximumPendingOutputBytes must be positive".into(),
            ));
        }
        if self.maximum_pending_events < 1 {
            return Err(Iap2Error::InvalidArgument(
                "maximumPendingEvents must be positive".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct Header {
    length: usize,
    control: u8,
    sequence: u8,
    acknowledgement: u8,
    session_id: u8,
}

#[derive(Clone, Debug)]
struct Packet {
    sequence: u8,
    session_id: u8,
    payload: Vec<u8>,
    retransmissions: u32,
    deadline_millis: u64,
}

impl Packet {
    fn new(sequence: u8, session_id: u8, payload: Vec<u8>) -> Self {
        Self {
            sequence,
            session_id,
            payload,
            retransmissions: 0,
            deadline_millis: 0,
        }
    }
}

/// The iAP2 link layer, independent from I/O, threads, CSM and media.
///
/// The caller supplies a monotonic millisecond clock, writes [`take_output`](Self::take_output) to its
/// byte stream and feeds arbitrary receive fragments back through [`feed`](Self::feed). An inbound wire
/// frame is limited to 65535 bytes; pending outbound and out-of-order packets, pending output bytes and
/// pending events are capped by [`Iap2LinkConfig`], so neither the peer nor a caller that stops draining
/// the engine can grow memory without bound.
pub struct Iap2LinkEngine {
    config: Iap2LinkConfig,
    state: State,
    peer_synchronization: SynchronizationPayload,
    peer_synchronization_received: bool,
    sent_sequence: u8,
    last_sent_acknowledged: Option<u8>,
    last_received_in_order: u8,
    last_acknowledged_received: Option<u8>,
    accumulated_acknowledgements: u32,
    writable: bool,

    unacknowledged: Vec<Packet>,
    queued: VecDeque<Packet>,
    out_of_order: Vec<Packet>,
    events: VecDeque<Event>,
    output: Vec<u8>,
    receive: ReceiveBuffer,
    awaiting_payload: Option<Header>,

    marker_deadline_millis: Option<u64>,
    synchronization_deadline_millis: Option<u64>,
    send_acknowledgement_deadline_millis: Option<u64>,
    receive_acknowledgement_deadline_millis: Option<u64>,
}

impl Default for Iap2LinkEngine {
    fn default() -> Self {
        Self::build(Iap2LinkConfig::default())
    }
}

impl Iap2LinkEngine {
    pub const CONTROL_SESSION_ID: u8 = 10;
    pub const EA_SESSION_ID: u8 = 11;
    pub const FILE_TRANSFER_SESSION_ID: u8 = 12;
    pub const IAP2_MARKER: [u8; 6] = [0xff, 0x55, 0x02, 0x00, 0xee, 0x10];
    pub const MAX_WIRE_FRAME_BYTES: usize = 0xffff;
    pub const MAX_PAYLOAD_BYTES: usize = Self::MAX_WIRE_FRAME_BYTES - HEADER_BYTES - CHECKSUM_BYTES;

    pub fn new(config: Iap2LinkConfig) -> Result<Self, Iap2Error> {
        config.validate()?;
        Ok(Self::build(config))
    }

    fn build(config: Iap2LinkConfig) -> Self {
        let peer_synchronization = local_synchronization(&config);
        Self {
            config,
            state: State::Idle,
            peer_synchronization,
            peer_synchronization_received: false,
            sent_sequence: INITIAL_SEQUENCE,
            last_sent_acknowledged: None,
            last_received_in_order: 0,
            last_acknowledged_received: None,
            accumulated_acknowledgements: 0,
            writable: false,
            unacknowledged: Vec::new(),
            queued: VecDeque::new(),
            out_of_order: Vec::new(),
            events: VecDeque::new(),
            output: Vec::new(),
            receive: ReceiveBuffer::default(),
            awaiting_payload: None,
            marker_deadline_millis: None,
            synchronization_deadline_millis: None,
            send_acknowledgement_deadline_millis: None,
            receive_acknowledgement_deadline_millis: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn writable(&self) -> bool {
        self.writable
    }

    pub fn peer_synchronization(&self) -> &SynchronizationPayload {
        &self.peer_synchronization
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    pub fn next_deadline_millis(&self) -> Option<u64> {
        [
            self.marker_deadline_millis,
            self.synchronization_deadline_millis,
            self.send_acknowledgement_deadline_millis,
            self.receive_acknowledgement_deadline_millis,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Starts a link attempt. Wired CarKit uses `wired_initiator = true`.
    pub fn start(&mut self, wired_initiator: bool, now_millis: u64) {
        if self.state != State::Idle {
            return;
        }
        self.state = State::Detecting;
        if !self.append_output(&Self::IAP2_MARKER) {
            return;
        }
        self.marker_deadline_millis = Some(now_millis.saturating_add(MARKER_RESEND_MILLIS));
        if wired_initiator && self.state != State::Dead {
            self.enter_negotiating(now_millis);
        }
    }

    pub fn feed(&mut self, bytes: &[u8], now_millis: u64) {
        if self.state == State::Dead || bytes.is_empty() {
            return;
        }
        let mut rest = bytes;
        while !rest.is_empty() && self.state != State::Dead {
            let room = self.receive.remaining_capacity();
            if room == 0 {
                if !self.parse_available(now_millis) {
                    self.die(Some(format!(
                        "iAP2 inbound frame exceeds {} bytes",
                        Self::MAX_WIRE_FRAME_BYTES
                    )));
                    return;
                }
                continue;
            }
            let (chunk, remainder) = rest.split_at(room.min(rest.len()));
            self.receive.append(chunk);
            rest = remainder;
            while self.parse_available(now_millis) && self.state != State::Dead {}
        }
    }

    /// The most bytes [`feed`](Self::feed) can take now while releasing at most `deliveries` session
    /// payloads totalling at most `payload_bytes`. It accounts for packets already held out of order,
    /// which one in-order arrival releases together, and for a partly received frame.
    pub fn feed_budget(&self, deliveries: usize, payload_bytes: usize) -> usize {
        let held_bytes = self.receive.len() + self.out_of_order.iter().map(|it| it.payload.len()).sum::<usize>();
        // Every delivered payload needs at least a header and a payload checksum, and a partly received
        // frame needs at least one more byte, so k fed bytes complete at most ceil(k / MIN) frames.
        let by_count = deliveries
            .saturating_sub(self.out_of_order.len())
            .saturating_mul(HEADER_BYTES + CHECKSUM_BYTES);
        by_count.min(payload_bytes.saturating_sub(held_bytes))
    }

    pub fn feed_eof(&mut self) {
        self.die(None);
    }

    pub fn advance_time(&mut self, now_millis: u64) {
        while self.state != State::Dead {
            let Some(deadline) = self.next_deadline_millis() else {
                return;
            };
            if deadline > now_millis {
                return;
            }
            let due = |deadline: Option<u64>| deadline.is_some_and(|it| it <= now_millis);
            if due(self.marker_deadline_millis) {
                self.marker_deadline_millis = None;
                if self.state == State::Detecting && self.append_output(&Self::IAP2_MARKER) {
                    self.marker_deadline_millis = Some(now_millis.saturating_add(MARKER_RESEND_MILLIS));
                }
            } else if due(self.synchronization_deadline_millis) {
                self.synchronization_deadline_millis = None;
                if self.state == State::Negotiating {
                    self.send_synchronization();
                    if self.state != State::Dead {
                        self.synchronization_deadline_millis =
                            Some(now_millis.saturating_add(SYNCHRONIZATION_RESEND_MILLIS));
                    }
                }
            } else if due(self.send_acknowledgement_deadline_millis) {
                self.send_acknowledgement_deadline_millis = None;
                if self.state == State::Normal {
                    self.last_acknowledged_received = Some(self.last_received_in_order);
                    self.send_acknowledgement();
                }
            } else if due(self.receive_acknowledgement_deadline_millis) {
                self.receive_acknowledgement_deadline_millis = None;
                self.retransmit_due_packet(now_millis);
            }
        }
    }

    pub fn send_control(&mut self, bytes: &[u8], now_millis: u64) -> Result<(), Iap2Error> {
        self.send_session(Self::CONTROL_SESSION_ID, bytes, now_millis)
    }

    pub fn send_session(&mut self, session_id: u8, bytes: &[u8], now_millis: u64) -> Result<(), Iap2Error> {
        if bytes.len() > Self::MAX_PAYLOAD_BYTES {
            return Err(Iap2Error::InvalidArgument(format!(
                "iAP2 session payload exceeds {} bytes",
                Self::MAX_PAYLOAD_BYTES
            )));
        }
        if (self.peer_synchronization_received || self.state == State::Normal)
            && !self.peer_payload_is_acceptable(bytes)
        {
            return Err(Iap2Error::InvalidArgument(format!(
                "iAP2 session payload exceeds peer maxLength {}",
                self.peer_synchronization.max_length
            )));
        }
        self.send_packet(Packet::new(0, session_id, bytes.to_vec()), now_millis);
        Ok(())
    }

    fn parse_available(&mut self, now_millis: u64) -> bool {
        if self.state == State::Dead {
            return false;
        }
        if self.state == State::Detecting {
            if self.receive.len() < Self::IAP2_MARKER.len() {
                return false;
            }
            if !self.receive.matches(&Self::IAP2_MARKER) {
                self.die(Some("iAP2 marker was not received".into()));
                return false;
            }
            self.receive.discard(Self::IAP2_MARKER.len());
            self.enter_negotiating(now_millis);
            return true;
        }

        if let Some(pending) = self.awaiting_payload {
            let payload_with_checksum_bytes = pending.length - HEADER_BYTES;
            if self.receive.len() < payload_with_checksum_bytes {
                return false;
            }
            let mut payload = self.receive.take(payload_with_checksum_bytes);
            self.awaiting_payload = None;
            if checksum_valid(&payload) {
                payload.truncate(payload.len().saturating_sub(CHECKSUM_BYTES));
                self.process_frame(pending, Some(payload), now_millis);
            }
            return true;
        }

        let mut discarded = false;
        while self.receive.len() >= 2
            && (self.receive.get(0) != Some(LINK_START_HIGH) || self.receive.get(1) != Some(LINK_START_LOW))
        {
            self.receive.discard(1);
            discarded = true;
        }
        if self.receive.len() < HEADER_BYTES {
            return discarded;
        }
        let raw_header = self.receive.take(HEADER_BYTES);
        let Some(header) = parse_header(&raw_header) else {
            return true;
        };
        if header.length < HEADER_BYTES {
            return true;
        }
        if header.length > Self::MAX_WIRE_FRAME_BYTES {
            self.die(Some(format!(
                "iAP2 frame length {} exceeds {}",
                header.length,
                Self::MAX_WIRE_FRAME_BYTES
            )));
            return false;
        }
        if header.length == HEADER_BYTES {
            self.process_frame(header, None, now_millis);
        } else {
            self.awaiting_payload = Some(header);
        }
        true
    }

    fn enter_negotiating(&mut self, now_millis: u64) {
        self.state = State::Negotiating;
        self.marker_deadline_millis = None;
        self.send_synchronization();
        if self.state != State::Dead {
            self.synchronization_deadline_millis = Some(now_millis.saturating_add(SYNCHRONIZATION_RESEND_MILLIS));
        }
    }

    fn process_frame(&mut self, header: Header, payload: Option<Vec<u8>>, now_millis: u64) {
        if header.control & CONTROL_RESET != 0 {
            self.die(Some("peer sent iAP2 reset".into()));
            return;
        }
        if header.control & CONTROL_SYNCHRONIZE != 0
            && let Some(sync) = SynchronizationPayload::decode(payload.as_deref().unwrap_or_default())
        {
            self.handle_synchronization(sync, header.sequence);
        }
        if header.control & CONTROL_ACKNOWLEDGEMENT != 0 {
            self.accumulated_acknowledgements += 1;
            self.handle_acknowledgement(header.acknowledgement, now_millis);
        }
        if header.control & CONTROL_EXTENDED_ACKNOWLEDGEMENT != 0
            && let Some(missing) = payload.as_deref()
        {
            self.handle_extended_acknowledgement(missing);
        }
        if header.control & !CONTROL_ACKNOWLEDGEMENT == 0
            && let Some(payload) = payload
        {
            self.handle_data(Packet::new(header.sequence, header.session_id, payload), now_millis);
        }
        let max_acknowledgements = u32::from(self.peer_synchronization.max_acknowledgements);
        if max_acknowledgements > 0 && self.accumulated_acknowledgements >= max_acknowledgements {
            self.accumulated_acknowledgements = 0;
            self.last_acknowledged_received = Some(self.last_received_in_order);
            self.send_acknowledgement();
        }
    }

    fn handle_synchronization(&mut self, sync: SynchronizationPayload, sequence: u8) {
        if self.state != State::Negotiating {
            return;
        }
        self.peer_synchronization = sync;
        self.peer_synchronization_received = true;
        self.last_received_in_order = sequence;
        self.last_acknowledged_received = Some(sequence);
        self.send_acknowledgement();
    }

    fn handle_acknowledgement(&mut self, acknowledgement: u8, now_millis: u64) {
        if self.state == State::Negotiating {
            if !self.peer_synchronization_received
                || !self.peer_limits_are_usable()
                || self
                    .queued
                    .iter()
                    .any(|it| !self.peer_payload_is_acceptable(&it.payload))
            {
                self.die(Some("peer iAP2 maxLength cannot carry pending control packets".into()));
                return;
            }
            self.state = State::Normal;
            self.synchronization_deadline_millis = None;
            self.set_writable(true);
        }
        // Every data packet piggybacks an acknowledgement, and a zero-acknowledgement sender already
        // counts each packet acknowledged as it leaves, so a peer's acknowledgement routinely trails
        // last_sent_acknowledged. Rewinding to it would close the send window with no later
        // acknowledgement guaranteed to reopen it.
        if self.last_sent_acknowledged.is_none()
            || sequence_distance(self.sent_sequence, Some(acknowledgement))
                <= sequence_distance(self.sent_sequence, self.last_sent_acknowledged)
        {
            self.last_sent_acknowledged = Some(acknowledgement);
        }

        let window = u32::from(self.peer_synchronization.max_acknowledgements) + ACK_SLACK;
        let mut rearmed = false;
        while let Some(first) = self.unacknowledged.first() {
            let distance = sequence_distance(first.sequence, self.last_sent_acknowledged);
            if distance > 0 && distance <= window {
                self.receive_acknowledgement_deadline_millis = Some(first.deadline_millis);
                rearmed = true;
                break;
            }
            self.unacknowledged.remove(0);
        }
        if !rearmed {
            self.receive_acknowledgement_deadline_millis = None;
        }

        while sequence_distance(self.sent_sequence, self.last_sent_acknowledged)
            < u32::from(self.peer_synchronization.max_outgoing)
        {
            let Some(packet) = self.queued.pop_front() else {
                break;
            };
            self.send_packet(packet, now_millis);
            self.set_writable(true);
        }
    }

    fn handle_extended_acknowledgement(&mut self, missing: &[u8]) {
        if self.state != State::Normal {
            return;
        }
        let max_retransmissions = u32::from(self.peer_synchronization.max_retransmissions);
        for index in 0..self.unacknowledged.len() {
            let packet = &mut self.unacknowledged[index];
            if !missing.contains(&packet.sequence) {
                continue;
            }
            packet.retransmissions += 1;
            if packet.retransmissions == max_retransmissions {
                let sequence = packet.sequence;
                self.die(Some(format!("iAP2 packet {sequence} was not acknowledged")));
                return;
            }
            let deadline_millis = packet.deadline_millis;
            let frame = self.data_frame(&self.unacknowledged[index]);
            self.emit(frame);
            self.send_acknowledgement_deadline_millis = None;
            self.receive_acknowledgement_deadline_millis = Some(deadline_millis);
        }
    }

    fn handle_data(&mut self, packet: Packet, now_millis: u64) {
        let distance = sequence_distance(packet.sequence, Some(self.last_received_in_order));
        let max_outgoing = u32::from(self.peer_synchronization.max_outgoing);
        if distance == 0 || distance > max_outgoing + ACK_SLACK {
            self.send_acknowledgement();
            return;
        }
        if self.out_of_order.iter().any(|it| it.sequence == packet.sequence) {
            return;
        }
        if self.out_of_order.len() >= self.config.maximum_out_of_order_packets {
            self.die(Some("iAP2 out-of-order packet limit exceeded".into()));
            return;
        }
        let packet_sequence = packet.sequence;
        self.out_of_order.push(packet);
        if distance > 1 {
            if distance >= max_outgoing {
                let mut missing = Vec::new();
                let mut sequence = self.last_received_in_order;
                while sequence_distance(packet_sequence, Some(sequence)) > 1 {
                    sequence = sequence.wrapping_add(1);
                    missing.push(sequence);
                }
                self.send_acknowledgement_deadline_millis = None;
                self.send_extended_acknowledgement(&missing);
            }
            return;
        }

        let last_received_in_order = self.last_received_in_order;
        self.out_of_order
            .sort_by_key(|it| sequence_distance(it.sequence, Some(last_received_in_order)));
        while self
            .out_of_order
            .first()
            .is_some_and(|it| sequence_distance(it.sequence, Some(self.last_received_in_order)) == 1)
        {
            let in_order = self.out_of_order.remove(0);
            self.last_received_in_order = in_order.sequence;
            if in_order.session_id == Self::CONTROL_SESSION_ID {
                self.enqueue_event(Event::Control(in_order.payload));
            } else {
                self.enqueue_event(Event::Session {
                    session_id: in_order.session_id,
                    bytes: in_order.payload,
                });
            }
        }

        if self.peer_synchronization.max_acknowledgements == 0 {
            return;
        }
        let window_before_forced_ack =
            (i32::from(self.peer_synchronization.max_outgoing) - i32::from(self.config.max_outgoing_delta)).max(1);
        let unacknowledged_received =
            sequence_distance(self.last_received_in_order, self.last_acknowledged_received) as i32;
        if unacknowledged_received >= window_before_forced_ack {
            self.send_acknowledgement_deadline_millis = None;
            self.last_acknowledged_received = Some(self.last_received_in_order);
            self.send_acknowledgement();
        } else {
            self.send_acknowledgement_deadline_millis =
                Some(now_millis.saturating_add(u64::from(self.peer_synchronization.acknowledgement_timeout_millis)));
        }
    }

    fn send_packet(&mut self, mut packet: Packet, now_millis: u64) {
        if self.state != State::Normal
            || sequence_distance(self.sent_sequence, self.last_sent_acknowledged)
                > u32::from(self.peer_synchronization.max_outgoing)
        {
            if self.queued.len() >= self.config.maximum_queued_packets {
                self.die(Some("iAP2 outbound queue limit exceeded".into()));
            } else {
                self.queued.push_back(packet);
                self.set_writable(false);
            }
            return;
        }
        self.sent_sequence = self.sent_sequence.wrapping_add(1);
        packet.sequence = self.sent_sequence;
        packet.retransmissions = 0;
        packet.deadline_millis =
            now_millis.saturating_add(u64::from(self.peer_synchronization.retransmission_timeout_millis));
        self.send_acknowledgement_deadline_millis = None;
        let frame = self.data_frame(&packet);
        self.emit(frame);
        self.last_acknowledged_received = Some(self.last_received_in_order);
        if self.peer_synchronization.max_retransmissions > 0 {
            self.receive_acknowledgement_deadline_millis = Some(packet.deadline_millis);
            self.unacknowledged.push(packet);
        } else {
            self.last_sent_acknowledged = Some(self.sent_sequence);
        }
    }

    fn retransmit_due_packet(&mut self, now_millis: u64) {
        if self.state != State::Normal {
            return;
        }
        let Some(next) = (0..self.unacknowledged.len()).min_by_key(|&index| self.unacknowledged[index].deadline_millis)
        else {
            return;
        };
        let second_deadline = self
            .unacknowledged
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != next)
            .map(|(_, it)| it.deadline_millis)
            .min();
        let retransmission_timeout = u64::from(self.peer_synchronization.retransmission_timeout_millis);
        let max_retransmissions = u32::from(self.peer_synchronization.max_retransmissions);
        let packet = &mut self.unacknowledged[next];
        packet.deadline_millis = now_millis.saturating_add(retransmission_timeout);
        packet.retransmissions += 1;
        if packet.retransmissions == max_retransmissions {
            let sequence = packet.sequence;
            self.die(Some(format!("iAP2 packet {sequence} was not acknowledged")));
            return;
        }
        let deadline_millis = packet.deadline_millis;
        let frame = self.data_frame(&self.unacknowledged[next]);
        self.emit(frame);
        self.receive_acknowledgement_deadline_millis = Some(second_deadline.unwrap_or(deadline_millis));
    }

    fn send_synchronization(&mut self) {
        let payload = local_synchronization(&self.config).encode();
        let frame = self.frame(Some(&payload), self.sent_sequence, CONTROL_SYNCHRONIZE, 0);
        self.emit(frame);
    }

    fn send_acknowledgement(&mut self) {
        let frame = self.frame(None, self.sent_sequence, CONTROL_ACKNOWLEDGEMENT, 0);
        self.emit(frame);
    }

    fn send_extended_acknowledgement(&mut self, missing: &[u8]) {
        let frame = self.frame(Some(missing), self.sent_sequence, CONTROL_EXTENDED_ACKNOWLEDGEMENT, 0);
        self.emit(frame);
    }

    fn data_frame(&self, packet: &Packet) -> Vec<u8> {
        self.frame(
            Some(&packet.payload),
            packet.sequence,
            CONTROL_ACKNOWLEDGEMENT,
            packet.session_id,
        )
    }

    fn frame(&self, payload: Option<&[u8]>, sequence: u8, control: u8, session_id: u8) -> Vec<u8> {
        let length = payload.map_or(HEADER_BYTES, |it| it.len() + HEADER_BYTES + CHECKSUM_BYTES);
        let mut frame = Vec::with_capacity(length);
        frame.extend_from_slice(&[
            LINK_START_HIGH,
            LINK_START_LOW,
            (length >> 8) as u8,
            length as u8,
            control,
            sequence,
            self.last_received_in_order,
            session_id,
        ]);
        frame.push(checksum(&frame));
        if let Some(payload) = payload {
            frame.extend_from_slice(payload);
            frame.push(checksum(payload));
        }
        frame
    }

    fn emit(&mut self, frame: Vec<u8>) {
        if self.state == State::Dead {
            return;
        }
        self.accumulated_acknowledgements = 0;
        self.append_output(&frame);
    }

    fn set_writable(&mut self, value: bool) {
        if self.writable == value {
            return;
        }
        self.writable = value;
        self.enqueue_event(Event::Writable(value));
    }

    fn die(&mut self, reason: Option<String>) {
        if self.state == State::Dead {
            return;
        }
        self.marker_deadline_millis = None;
        self.synchronization_deadline_millis = None;
        self.send_acknowledgement_deadline_millis = None;
        self.receive_acknowledgement_deadline_millis = None;
        self.state = State::Dead;
        self.writable = false;
        self.output.clear();
        self.events.clear();
        self.events.push_back(Event::Dead(reason));
    }

    fn append_output(&mut self, bytes: &[u8]) -> bool {
        if self.state == State::Dead {
            return false;
        }
        if bytes.len()
            > self
                .config
                .maximum_pending_output_bytes
                .saturating_sub(self.output.len())
        {
            self.die(Some("iAP2 pending output limit exceeded".into()));
            return false;
        }
        self.output.extend_from_slice(bytes);
        true
    }

    fn enqueue_event(&mut self, event: Event) {
        if self.state == State::Dead {
            return;
        }
        if self.events.len() >= self.config.maximum_pending_events {
            self.die(Some("iAP2 pending event limit exceeded".into()));
            return;
        }
        self.events.push_back(event);
    }

    // A usable session-10 link must carry at least one control byte in addition to its frame
    // header and payload checksum. This also gives higher layers a positive chunk limit.
    fn peer_limits_are_usable(&self) -> bool {
        usize::from(self.peer_synchronization.max_length) > HEADER_BYTES + CHECKSUM_BYTES
    }

    fn peer_payload_is_acceptable(&self, payload: &[u8]) -> bool {
        self.peer_limits_are_usable()
            && payload.len() <= usize::from(self.peer_synchronization.max_length) - HEADER_BYTES - CHECKSUM_BYTES
    }
}

fn local_synchronization(config: &Iap2LinkConfig) -> SynchronizationPayload {
    let zero = config.zero_acknowledgements;
    SynchronizationPayload {
        max_outgoing: config.max_outgoing,
        max_length: Iap2LinkEngine::MAX_WIRE_FRAME_BYTES as u16,
        retransmission_timeout_millis: if zero { 0 } else { DEFAULT_RETRANSMISSION_TIMEOUT_MILLIS },
        acknowledgement_timeout_millis: if zero { 0 } else { config.acknowledgement_timeout_millis },
        max_retransmissions: if zero { 0 } else { DEFAULT_MAX_RETRANSMISSIONS },
        max_acknowledgements: if zero { 0 } else { DEFAULT_MAX_ACKNOWLEDGEMENTS },
        sessions: vec![
            SessionDescriptor {
                id: Iap2LinkEngine::CONTROL_SESSION_ID,
                kind: 0,
                version: config.control_session_version,
            },
            SessionDescriptor {
                id: Iap2LinkEngine::EA_SESSION_ID,
                kind: 2,
                version: 1,
            },
            SessionDescriptor {
                id: Iap2LinkEngine::FILE_TRANSFER_SESSION_ID,
                kind: 1,
                version: 2,
            },
        ],
    }
}

fn parse_header(bytes: &[u8]) -> Option<Header> {
    let &[
        high,
        low,
        length_high,
        length_low,
        control,
        sequence,
        acknowledgement,
        session_id,
        _,
    ] = bytes
    else {
        return None;
    };
    if !checksum_valid(bytes) || high != LINK_START_HIGH || low != LINK_START_LOW {
        return None;
    }
    Some(Header {
        length: usize::from(u16::from_be_bytes([length_high, length_low])),
        control,
        sequence,
        acknowledgement,
        session_id,
    })
}

fn checksum_valid(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
        .wrapping_neg()
}

fn sequence_distance(sequence: u8, previous: Option<u8>) -> u32 {
    previous.map_or(0, |previous| u32::from(sequence.wrapping_sub(previous)))
}

#[derive(Default)]
struct ReceiveBuffer {
    bytes: Vec<u8>,
    head: usize,
}

impl ReceiveBuffer {
    fn len(&self) -> usize {
        self.bytes.len() - self.head
    }

    fn remaining_capacity(&mut self) -> usize {
        self.compact();
        Iap2LinkEngine::MAX_WIRE_FRAME_BYTES.saturating_sub(self.bytes.len())
    }

    fn get(&self, index: usize) -> Option<u8> {
        self.bytes.get(self.head + index).copied()
    }

    fn append(&mut self, source: &[u8]) {
        let count = source.len().min(self.remaining_capacity());
        self.bytes.extend_from_slice(&source[..count]);
    }

    fn discard(&mut self, count: usize) {
        self.head += count.min(self.len());
        if self.head == self.bytes.len() {
            self.bytes.clear();
            self.head = 0;
        }
    }

    fn take(&mut self, count: usize) -> Vec<u8> {
        let count = count.min(self.len());
        let taken = self.bytes[self.head..self.head + count].to_vec();
        self.discard(count);
        taken
    }

    fn matches(&self, expected: &[u8]) -> bool {
        self.bytes.get(self.head..self.head + expected.len()) == Some(expected)
    }

    fn compact(&mut self) {
        if self.head == 0 {
            return;
        }
        self.bytes.drain(..self.head);
        self.head = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::link::file_transfer::Iap2FileTransferReceiver;

    const ACCESSORY: usize = 0;
    const DEVICE: usize = 1;

    fn packet(control: u8, sequence: u8, acknowledgement: u8, session_id: u8, payload: &[u8]) -> Vec<u8> {
        let length = 10 + payload.len();
        let mut frame = vec![
            0xff,
            0x5a,
            (length >> 8) as u8,
            length as u8,
            control,
            sequence,
            acknowledgement,
            session_id,
        ];
        frame.push(checksum(&frame));
        frame.extend_from_slice(payload);
        frame.push(checksum(payload));
        frame
    }

    fn ack_only(sequence: u8, acknowledgement: u8) -> Vec<u8> {
        let mut frame = vec![0xff, 0x5a, 0, 9, CONTROL_ACKNOWLEDGEMENT, sequence, acknowledgement, 0];
        frame.push(checksum(&frame));
        frame
    }

    fn scripted_synchronization(max_length: u16) -> SynchronizationPayload {
        SynchronizationPayload {
            max_outgoing: 8,
            max_length,
            retransmission_timeout_millis: 2_000,
            acknowledgement_timeout_millis: 500,
            max_retransmissions: 4,
            max_acknowledgements: 3,
            sessions: vec![
                SessionDescriptor {
                    id: Iap2LinkEngine::CONTROL_SESSION_ID,
                    kind: 0,
                    version: 2,
                },
                SessionDescriptor {
                    id: Iap2LinkEngine::FILE_TRANSFER_SESSION_ID,
                    kind: 1,
                    version: 2,
                },
            ],
        }
    }

    fn negotiated(config: Iap2LinkConfig, peer: &SynchronizationPayload) -> Iap2LinkEngine {
        let mut engine = Iap2LinkEngine::new(config).unwrap();
        engine.start(true, 0);
        engine.take_output();
        engine.feed(&packet(0xc0, 1, 99, 0, &peer.encode()), 1);
        assert_eq!(engine.state(), State::Normal);
        while engine.poll_event().is_some() {}
        engine.take_output();
        engine
    }

    fn drain_events(engine: &mut Iap2LinkEngine) -> Vec<Event> {
        std::iter::from_fn(|| engine.poll_event()).collect()
    }

    fn wireless_config() -> Iap2LinkConfig {
        Iap2LinkConfig {
            max_outgoing: 4,
            control_session_version: 2,
            ..Iap2LinkConfig::default()
        }
    }

    fn wired_config() -> Iap2LinkConfig {
        Iap2LinkConfig {
            zero_acknowledgements: true,
            ..wireless_config()
        }
    }

    fn device_config() -> Iap2LinkConfig {
        Iap2LinkConfig {
            max_outgoing: 8,
            acknowledgement_timeout_millis: 200,
            ..Iap2LinkConfig::default()
        }
    }

    fn payload(index: usize) -> Vec<u8> {
        let length = 1 + (index * 37) % 700;
        (0..length).map(|offset| (index + offset * 7) as u8).collect()
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, bound: u64) -> u64 {
            if bound == 0 { 0 } else { self.next() % bound }
        }

        fn per_mille(&mut self, chance: u32) -> bool {
            self.below(1000) < u64::from(chance)
        }

        fn bytes(&mut self, length: usize) -> Vec<u8> {
            (0..length).map(|_| self.next() as u8).collect()
        }
    }

    fn split_frames(mut bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        while !bytes.is_empty() {
            let length = if bytes.starts_with(&Iap2LinkEngine::IAP2_MARKER) {
                Iap2LinkEngine::IAP2_MARKER.len()
            } else if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0x5a {
                usize::from(u16::from_be_bytes([bytes[2], bytes[3]])).clamp(1, bytes.len())
            } else {
                bytes.len()
            };
            let (frame, rest) = bytes.split_at(length);
            frames.push(frame.to_vec());
            bytes = rest;
        }
        frames
    }

    fn is_ack_only(frame: &[u8]) -> bool {
        frame.len() == HEADER_BYTES && frame[4] == CONTROL_ACKNOWLEDGEMENT
    }

    fn is_data(frame: &[u8]) -> bool {
        frame.len() > HEADER_BYTES && frame.starts_with(&[0xff, 0x5a]) && frame[4] == CONTROL_ACKNOWLEDGEMENT
    }

    #[derive(Clone, Copy, Default)]
    struct Impairment {
        loss_per_mille: u32,
        duplicate_per_mille: u32,
        max_extra_delay_millis: u64,
    }

    struct Flight {
        deliver_at: u64,
        order: u64,
        bytes: Vec<u8>,
    }

    struct Side {
        engine: Iap2LinkEngine,
        events: Vec<Event>,
        received: Vec<Vec<u8>>,
        sent: Vec<Vec<u8>>,
        inbound: Vec<Flight>,
        outbox: VecDeque<Vec<u8>>,
        impairment: Impairment,
    }

    impl Side {
        fn new(config: Iap2LinkConfig) -> Self {
            Self {
                engine: Iap2LinkEngine::new(config).unwrap(),
                events: Vec::new(),
                received: Vec::new(),
                sent: Vec::new(),
                inbound: Vec::new(),
                outbox: VecDeque::new(),
                impairment: Impairment::default(),
            }
        }
    }

    struct Harness {
        sides: [Side; 2],
        now: u64,
        rng: Rng,
        order: u64,
        latency_millis: u64,
        fragment: bool,
        paced: bool,
    }

    impl Harness {
        fn new(accessory: Iap2LinkConfig, device: Iap2LinkConfig, seed: u64) -> Self {
            Self {
                sides: [Side::new(accessory), Side::new(device)],
                now: 0,
                rng: Rng(seed),
                order: 0,
                latency_millis: 5,
                fragment: false,
                paced: false,
            }
        }

        fn start(&mut self, accessory_initiates: bool, device_initiates: bool) {
            self.sides[ACCESSORY].engine.start(accessory_initiates, self.now);
            self.sides[DEVICE].engine.start(device_initiates, self.now);
        }

        fn negotiate(&mut self, accessory_initiates: bool, device_initiates: bool) {
            self.start(accessory_initiates, device_initiates);
            assert!(self.drive(5_000, |harness| harness.both(State::Normal)));
            for side in &mut self.sides {
                side.sent.clear();
                side.events.clear();
            }
        }

        fn both(&self, state: State) -> bool {
            self.sides.iter().all(|side| side.engine.state() == state)
        }

        fn engine(&mut self, side: usize) -> &mut Iap2LinkEngine {
            &mut self.sides[side].engine
        }

        fn pump(&mut self) {
            let now = self.now;
            let paced = self.paced;
            for side in &mut self.sides {
                // The peer answers every packet that arrives max_outgoing or more past its last in-order
                // packet with an extended acknowledgement, and each one counts toward the retransmit limit.
                let in_flight_limit = usize::from(side.engine.config.max_outgoing.saturating_sub(1)).max(1);
                while side.engine.writable() && (!paced || side.engine.unacknowledged.len() < in_flight_limit) {
                    let Some(next) = side.outbox.pop_front() else {
                        break;
                    };
                    side.engine.send_control(&next, now).unwrap();
                }
            }
        }

        fn collect(&mut self) {
            for from in [ACCESSORY, DEVICE] {
                let to = 1 - from;
                let output = self.sides[from].engine.take_output();
                let impairment = self.sides[from].impairment;
                for frame in split_frames(&output) {
                    self.sides[from].sent.push(frame.clone());
                    if self.rng.per_mille(impairment.loss_per_mille) {
                        continue;
                    }
                    let copies = if self.rng.per_mille(impairment.duplicate_per_mille) {
                        2
                    } else {
                        1
                    };
                    for _ in 0..copies {
                        let deliver_at =
                            self.now + self.latency_millis + self.rng.below(impairment.max_extra_delay_millis + 1);
                        self.order += 1;
                        self.sides[to].inbound.push(Flight {
                            deliver_at,
                            order: self.order,
                            bytes: frame.clone(),
                        });
                    }
                }
                while let Some(event) = self.sides[from].engine.poll_event() {
                    if let Event::Control(bytes) = &event {
                        self.sides[from].received.push(bytes.clone());
                    }
                    self.sides[from].events.push(event);
                }
            }
        }

        fn next_time(&self) -> Option<u64> {
            self.sides
                .iter()
                .flat_map(|side| {
                    side.inbound
                        .iter()
                        .map(|flight| flight.deliver_at)
                        .chain(side.engine.next_deadline_millis())
                })
                .min()
        }

        fn deliver(&mut self) {
            for to in [ACCESSORY, DEVICE] {
                let mut due = Vec::new();
                let mut index = 0;
                while index < self.sides[to].inbound.len() {
                    if self.sides[to].inbound[index].deliver_at <= self.now {
                        due.push(self.sides[to].inbound.swap_remove(index));
                    } else {
                        index += 1;
                    }
                }
                due.sort_by_key(|flight| (flight.deliver_at, flight.order));
                for flight in due {
                    if self.fragment {
                        let mut rest = flight.bytes.as_slice();
                        while !rest.is_empty() {
                            let count = 1 + self.rng.below(rest.len() as u64) as usize;
                            let (chunk, remainder) = rest.split_at(count);
                            self.sides[to].engine.feed(chunk, self.now);
                            rest = remainder;
                        }
                    } else {
                        self.sides[to].engine.feed(&flight.bytes, self.now);
                    }
                }
            }
        }

        fn drive(&mut self, limit_millis: u64, mut done: impl FnMut(&mut Harness) -> bool) -> bool {
            let limit = self.now + limit_millis;
            loop {
                self.collect();
                if done(self) {
                    return true;
                }
                self.pump();
                self.collect();
                let Some(next) = self.next_time() else {
                    return done(self);
                };
                if next > limit {
                    return done(self);
                }
                self.now = self.now.max(next);
                self.deliver();
                let now = self.now;
                for side in &mut self.sides {
                    side.engine.advance_time(now);
                }
            }
        }

        fn exchange(&mut self, count: usize, limit_millis: u64) -> bool {
            for index in 0..count {
                self.sides[ACCESSORY].outbox.push_back(payload(index));
                self.sides[DEVICE].outbox.push_back(payload(index + 10_000));
            }
            self.drive(limit_millis, |harness| {
                harness.sides.iter().all(|side| side.received.len() >= count)
                    || harness.sides.iter().any(|side| side.engine.state() == State::Dead)
            })
        }

        fn assert_exchanged(&self, count: usize) {
            for side in &self.sides {
                assert_eq!(
                    side.engine.state(),
                    State::Normal,
                    "at {} ms, last event {:?}",
                    self.now,
                    side.events.last()
                );
            }
            let to_device: Vec<_> = (0..count).map(payload).collect();
            let to_accessory: Vec<_> = (0..count).map(|index| payload(index + 10_000)).collect();
            assert_eq!(self.sides[DEVICE].received, to_device);
            assert_eq!(self.sides[ACCESSORY].received, to_accessory);
        }
    }

    #[test]
    fn routes_and_replies_on_the_negotiated_file_transfer_session() {
        let mut engine = Iap2LinkEngine::default();
        engine.start(true, 0);
        engine.take_output();
        let synchronization = scripted_synchronization(4096);
        engine.feed(&packet(0xc0, 1, 99, 0, &synchronization.encode()), 1);
        assert!(engine.writable());
        while engine.poll_event().is_some() {}
        engine.take_output();

        let datagram = [0x81, 4, 0, 0, 0, 0, 0, 0, 0, 5, 0, 2];
        engine.feed(
            &packet(0x40, 2, 99, Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, &datagram),
            2,
        );
        let Some(Event::Session { session_id, bytes }) = engine.poll_event() else {
            panic!("expected a session event");
        };
        assert_eq!(session_id, Iap2LinkEngine::FILE_TRANSFER_SESSION_ID);
        assert_eq!(bytes, datagram);
        engine.take_output();

        let start = [0x81, 1];
        engine
            .send_session(Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, &start, 3)
            .unwrap();
        let reply = engine.take_output();
        assert_eq!(reply[7], Iap2LinkEngine::FILE_TRANSFER_SESSION_ID);
        assert_eq!(&reply[9..11], &start);
    }

    #[test]
    fn synchronization_payload_round_trips_and_rejects_bad_versions() {
        let synchronization = scripted_synchronization(4096);
        let encoded = synchronization.encode();
        assert_eq!(
            encoded,
            [1, 8, 0x10, 0x00, 0x07, 0xd0, 0x01, 0xf4, 4, 3, 10, 0, 2, 12, 1, 2]
        );
        assert_eq!(SynchronizationPayload::decode(&encoded), Some(synchronization));
        let mut bad_version = encoded.clone();
        bad_version[0] = 2;
        assert_eq!(SynchronizationPayload::decode(&bad_version), None);
        assert_eq!(SynchronizationPayload::decode(&encoded[..9]), None);
        assert_eq!(SynchronizationPayload::decode(&encoded[..11]).unwrap().sessions, vec![]);
    }

    #[test]
    fn an_initiator_sends_the_marker_and_a_synchronization_packet() {
        let mut engine = Iap2LinkEngine::new(wired_config()).unwrap();
        engine.start(true, 0);
        let output = engine.take_output();
        let frames = split_frames(&output);
        assert_eq!(frames[0], Iap2LinkEngine::IAP2_MARKER);
        let synchronization = &frames[1];
        assert_eq!(&synchronization[..2], &[0xff, 0x5a]);
        assert_eq!(synchronization[4], CONTROL_SYNCHRONIZE);
        assert_eq!(synchronization[5], INITIAL_SEQUENCE);
        assert!(checksum_valid(&synchronization[..HEADER_BYTES]));
        let decoded =
            SynchronizationPayload::decode(&synchronization[HEADER_BYTES..synchronization.len() - 1]).unwrap();
        assert_eq!(decoded.max_outgoing, 4);
        assert_eq!(decoded.max_length, 0xffff);
        assert_eq!(decoded.max_retransmissions, 0);
        assert_eq!(decoded.max_acknowledgements, 0);
        assert_eq!(decoded.sessions[0].version, 2);
        assert_eq!(engine.state(), State::Negotiating);
        assert_eq!(engine.next_deadline_millis(), Some(SYNCHRONIZATION_RESEND_MILLIS));
    }

    #[test]
    fn markers_and_synchronization_are_resent_on_their_timers() {
        let mut responder = Iap2LinkEngine::default();
        responder.start(false, 0);
        assert_eq!(responder.take_output(), Iap2LinkEngine::IAP2_MARKER);
        responder.advance_time(999);
        assert!(responder.take_output().is_empty());
        responder.advance_time(1_000);
        assert_eq!(responder.take_output(), Iap2LinkEngine::IAP2_MARKER);
        assert_eq!(responder.next_deadline_millis(), Some(2_000));

        responder.feed(&Iap2LinkEngine::IAP2_MARKER, 1_200);
        assert_eq!(responder.state(), State::Negotiating);
        let first = responder.take_output();
        responder.advance_time(1_700);
        assert_eq!(responder.take_output(), first);
        assert_eq!(responder.next_deadline_millis(), Some(2_200));
    }

    #[test]
    fn negotiation_completes_when_the_accessory_initiates() {
        let mut harness = Harness::new(wireless_config(), device_config(), 1);
        harness.start(true, false);
        assert!(harness.drive(5_000, |harness| harness.both(State::Normal)));
        for side in &harness.sides {
            assert!(side.engine.writable());
            assert!(side.events.contains(&Event::Writable(true)));
        }
        assert_eq!(harness.engine(ACCESSORY).peer_synchronization().max_outgoing, 8);
        assert_eq!(harness.engine(DEVICE).peer_synchronization().max_outgoing, 4);
        assert_eq!(
            harness
                .engine(DEVICE)
                .peer_synchronization()
                .acknowledgement_timeout_millis,
            500
        );
        harness.sides[ACCESSORY].sent.clear();
        harness.sides[DEVICE].sent.clear();
        assert!(harness.exchange(10, 10_000));
        harness.assert_exchanged(10);
    }

    #[test]
    fn negotiation_completes_when_the_device_initiates() {
        let mut harness = Harness::new(wireless_config(), device_config(), 2);
        harness.start(false, true);
        assert!(harness.drive(5_000, |harness| harness.both(State::Normal)));
        for side in &harness.sides {
            assert!(side.engine.writable());
        }
        assert!(harness.exchange(10, 10_000));
        harness.assert_exchanged(10);
    }

    #[test]
    fn negotiation_completes_when_both_or_neither_side_initiates() {
        for (accessory, device) in [(true, true), (false, false)] {
            let mut harness = Harness::new(wireless_config(), device_config(), 3);
            harness.start(accessory, device);
            assert!(harness.drive(5_000, |harness| harness.both(State::Normal)));
            assert!(harness.exchange(5, 10_000));
            harness.assert_exchanged(5);
        }
    }

    #[test]
    fn two_hundred_control_payloads_arrive_in_order_with_ten_percent_loss() {
        for (accessory, device) in [(wireless_config(), device_config()), (device_config(), device_config())] {
            let mut harness = Harness::new(accessory, device, 0x5eed);
            harness.paced = true;
            harness.negotiate(true, false);
            for side in &mut harness.sides {
                side.impairment.loss_per_mille = 100;
            }
            assert!(harness.exchange(200, 600_000));
            harness.assert_exchanged(200);
            for side in &harness.sides {
                let data = side.sent.iter().filter(|frame| is_data(frame)).count();
                assert!(data > 200, "loss forces retransmissions, sent {data}");
            }
        }
    }

    #[test]
    fn control_payloads_survive_duplication_reordering_and_fragmentation() {
        let mut harness = Harness::new(wireless_config(), device_config(), 77);
        harness.fragment = true;
        harness.paced = true;
        harness.negotiate(false, true);
        for side in &mut harness.sides {
            side.impairment = Impairment {
                loss_per_mille: 0,
                duplicate_per_mille: 150,
                max_extra_delay_millis: 30,
            };
        }
        assert!(harness.exchange(200, 600_000));
        harness.assert_exchanged(200);
    }

    #[test]
    fn an_artwork_transfer_crosses_the_file_transfer_session() {
        let mut harness = Harness::new(wireless_config(), device_config(), 9);
        harness.negotiate(true, false);
        let receiver = Iap2FileTransferReceiver::default();
        let artwork: Vec<u8> = (0..3_000u32).map(|it| (it * 13) as u8).collect();
        let now = harness.now;
        let mut setup = vec![0x81, 0x04];
        setup.extend_from_slice(&(artwork.len() as u64).to_be_bytes());
        setup.extend_from_slice(&2u16.to_be_bytes());
        let chunks: Vec<_> = artwork.chunks(1_000).collect();
        let device = harness.engine(DEVICE);
        device
            .send_session(Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, &setup, now)
            .unwrap();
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
            device
                .send_session(Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, &datagram, now)
                .unwrap();
        }
        let mut completed = None;
        assert!(harness.drive(10_000, |harness| {
            for event in std::mem::take(&mut harness.sides[ACCESSORY].events) {
                if let Event::Session { session_id, bytes } = event {
                    assert_eq!(session_id, Iap2LinkEngine::FILE_TRANSFER_SESSION_ID);
                    let outcome = receiver.accept(&bytes);
                    let now = harness.now;
                    for reply in outcome.replies {
                        harness
                            .engine(ACCESSORY)
                            .send_session(Iap2LinkEngine::FILE_TRANSFER_SESSION_ID, &reply, now)
                            .unwrap();
                    }
                    completed = completed.take().or(outcome.completed);
                }
            }
            let replies = harness.sides[DEVICE]
                .events
                .iter()
                .filter(|event| matches!(event, Event::Session { .. }))
                .count();
            completed.is_some() && replies == 2
        }));
        let completed = completed.unwrap();
        assert_eq!(completed.id, 0x81);
        assert_eq!(completed.bytes, artwork);
        let replies: Vec<_> = harness.sides[DEVICE]
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Session { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(replies, vec![vec![0x81, 1], vec![0x81, 5]]);
    }

    #[test]
    fn a_retransmit_limit_closes_the_link() {
        let mut harness = Harness::new(wireless_config(), device_config(), 4);
        harness.negotiate(true, false);
        harness.sides[DEVICE].impairment.loss_per_mille = 1000;
        let started = harness.now;
        harness.engine(ACCESSORY).send_control(&[1, 2, 3], started).unwrap();
        assert!(harness.drive(60_000, |harness| harness.engine(ACCESSORY).state() == State::Dead));
        assert_eq!(
            harness.sides[ACCESSORY].events.last(),
            Some(&Event::Dead(Some("iAP2 packet 100 was not acknowledged".into())))
        );
        let elapsed = harness.now - started;
        assert_eq!(elapsed, 4 * u64::from(DEFAULT_RETRANSMISSION_TIMEOUT_MILLIS));
        let copies = harness.sides[ACCESSORY]
            .sent
            .iter()
            .filter(|frame| is_data(frame))
            .count();
        assert_eq!(copies, 4);
        assert!(!harness.engine(ACCESSORY).writable());
        assert_eq!(harness.engine(ACCESSORY).next_deadline_millis(), None);
        assert!(harness.engine(ACCESSORY).take_output().is_empty());
    }

    #[test]
    fn zero_acknowledgement_mode_sends_no_ack_only_packets() {
        let mut harness = Harness::new(wired_config(), wired_config(), 5);
        harness.negotiate(true, false);
        assert!(harness.exchange(100, 60_000));
        harness.assert_exchanged(100);
        for side in &harness.sides {
            assert!(!side.sent.iter().any(|frame| is_ack_only(frame)));
            assert_eq!(side.sent.iter().filter(|frame| is_data(frame)).count(), 100);
            assert_eq!(side.engine.next_deadline_millis(), None);
            assert!(side.engine.unacknowledged.is_empty());
        }
    }

    fn zero_acknowledgement_peer() -> SynchronizationPayload {
        local_synchronization(&wired_config())
    }

    #[test]
    fn stale_or_future_acknowledgements_never_close_a_zero_acknowledgement_window() {
        let mut engine = negotiated(wired_config(), &zero_acknowledgement_peer());
        let mut peer_sequence = 1u8;
        for index in 0..300usize {
            let sequence = engine.sent_sequence.wrapping_add(1);
            engine.send_control(&[index as u8], 2).unwrap();
            assert!(
                engine.writable(),
                "send {index} at sequence {sequence} closed the window"
            );
            let data: Vec<_> = split_frames(&engine.take_output())
                .into_iter()
                .filter(|frame| is_data(frame))
                .collect();
            assert_eq!(data.len(), 1, "send {index} at sequence {sequence} was queued");
            assert_eq!(data[0][5], sequence);
            for acknowledgement in [sequence.wrapping_sub(6), sequence.wrapping_add(3)] {
                peer_sequence = peer_sequence.wrapping_add(1);
                engine.feed(
                    &packet(
                        0x40,
                        peer_sequence,
                        acknowledgement,
                        Iap2LinkEngine::CONTROL_SESSION_ID,
                        &[0],
                    ),
                    3,
                );
            }
            assert_eq!(drain_events(&mut engine).len(), 2);
        }
        assert_eq!(engine.state(), State::Normal);
        assert!(engine.queued.is_empty());
    }

    #[test]
    fn a_stale_acknowledgement_does_not_rewind_an_acknowledged_window_across_a_wrap() {
        let peer = scripted_synchronization(4096);
        let mut engine = negotiated(Iap2LinkConfig::default(), &peer);
        let mut peer_sequence = 1u8;
        for _ in 0..(252 - usize::from(INITIAL_SEQUENCE)) {
            engine.send_control(&[0], 2).unwrap();
            let sent = engine.sent_sequence;
            peer_sequence = peer_sequence.wrapping_add(1);
            engine.feed(&ack_only(peer_sequence, sent), 3);
        }
        engine.take_output();
        drain_events(&mut engine);
        assert_eq!(engine.sent_sequence, 252);
        for _ in 0..4 {
            engine.send_control(&[1], 4).unwrap();
        }
        assert_eq!(engine.sent_sequence, 0);
        engine.feed(&ack_only(peer_sequence.wrapping_add(1), 255), 5);
        engine.feed(&ack_only(peer_sequence.wrapping_add(2), 253), 5);
        assert_eq!(engine.last_sent_acknowledged, Some(255));
        assert_eq!(
            engine
                .unacknowledged
                .iter()
                .map(|packet| packet.sequence)
                .collect::<Vec<_>>(),
            vec![0]
        );
    }

    #[test]
    fn two_zero_acknowledgement_engines_stream_both_ways_at_once() {
        const COUNT: usize = 600;
        let mut harness = Harness::new(wired_config(), wired_config(), 11);
        harness.negotiate(true, false);
        let mut next = [0usize; 2];
        let limit = harness.now + 20_000;
        while harness.sides.iter().any(|side| side.received.len() < COUNT) && harness.now < limit {
            for (side, offset) in [(ACCESSORY, 0), (DEVICE, 10_000)] {
                if next[side] < COUNT && harness.sides[side].engine.writable() {
                    let now = harness.now;
                    harness
                        .engine(side)
                        .send_control(&payload(next[side] + offset), now)
                        .unwrap();
                    next[side] += 1;
                }
            }
            harness.collect();
            harness.now += 1;
            harness.deliver();
        }
        harness.collect();
        let received: Vec<_> = harness.sides.iter().map(|side| side.received.len()).collect();
        assert_eq!(received, [COUNT, COUNT], "stalled after sending {next:?}");
        harness.assert_exchanged(COUNT);
    }

    #[test]
    fn feeding_within_the_budget_never_releases_more_than_it_allows() {
        let mut engine = negotiated(wired_config(), &zero_acknowledgement_peer());
        let mut stream = Vec::new();
        for sequence in 2..=4u8 {
            stream.extend(packet(0x40, sequence, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[]));
        }
        stream.extend(packet(0x40, 5, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[9; 40]));
        assert_eq!(engine.feed_budget(3, 1_000), 30);
        assert_eq!(engine.feed_budget(3, 12), 12);
        engine.feed(&stream[..5], 2);
        assert_eq!(engine.feed_budget(2, 100), 20);
        assert_eq!(engine.feed_budget(2, 15), 10);
        engine.feed(&stream[5..25], 2);
        assert_eq!(drain_events(&mut engine).len(), 2);
        assert_eq!(engine.feed_budget(1, 100), 10);
        engine.feed(&stream[25..35], 2);
        assert_eq!(drain_events(&mut engine), vec![Event::Control(Vec::new())]);
        assert_eq!(engine.feed_budget(0, 100), 0);
        engine.feed(&stream[35..], 2);
        assert_eq!(drain_events(&mut engine), vec![Event::Control(vec![9; 40])]);

        engine.feed(&packet(0x40, 8, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[1; 7]), 3);
        engine.feed(&packet(0x40, 7, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[2; 5]), 3);
        assert!(drain_events(&mut engine).is_empty());
        assert_eq!(engine.feed_budget(2, 1_000), 0);
        assert_eq!(engine.feed_budget(3, 1_000), 10);
        assert_eq!(engine.feed_budget(3, 20), 8);
        engine.feed(&packet(0x40, 6, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[]), 3);
        assert_eq!(drain_events(&mut engine).len(), 3);
    }

    #[test]
    fn acknowledged_mode_does_send_ack_only_packets() {
        let mut harness = Harness::new(wireless_config(), device_config(), 6);
        harness.negotiate(true, false);
        harness.sides[DEVICE].outbox.extend((0..20).map(payload));
        assert!(harness.drive(10_000, |harness| harness.sides[ACCESSORY].received.len() == 20));
        assert!(harness.sides[ACCESSORY].sent.iter().any(|frame| is_ack_only(frame)));
    }

    #[test]
    fn bad_checksum_and_malformed_packets_are_dropped_without_killing_the_link() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        let good = packet(0x40, 2, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[7, 8, 9]);

        let mut bad_header = good.clone();
        bad_header[8] ^= 0x01;
        engine.feed(&bad_header, 2);
        let mut bad_payload = good.clone();
        *bad_payload.last_mut().unwrap() ^= 0x01;
        engine.feed(&bad_payload, 3);
        let mut short = vec![0xff, 0x5a, 0, 4, 0x40, 2, 99, 10];
        short.push(checksum(&short));
        engine.feed(&short, 4);
        engine.feed(&[0x00, 0xff, 0x13, 0x5a, 0xff], 5);
        assert_eq!(engine.state(), State::Normal);
        assert!(drain_events(&mut engine).is_empty());

        engine.feed(&good, 6);
        assert_eq!(drain_events(&mut engine), vec![Event::Control(vec![7, 8, 9])]);
        assert_eq!(engine.state(), State::Normal);
    }

    #[test]
    fn oversized_payloads_are_rejected_and_maximum_frames_are_handled() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        let peer_limit = 4096 - HEADER_BYTES - CHECKSUM_BYTES;
        assert!(matches!(
            engine.send_control(&vec![0; peer_limit + 1], 2),
            Err(Iap2Error::InvalidArgument(_))
        ));
        assert!(matches!(
            engine.send_control(&vec![0; Iap2LinkEngine::MAX_PAYLOAD_BYTES + 1], 2),
            Err(Iap2Error::InvalidArgument(_))
        ));
        engine.send_control(&vec![0; peer_limit], 2).unwrap();
        assert_eq!(engine.take_output().len(), 4096);

        let largest = vec![0x5a; Iap2LinkEngine::MAX_PAYLOAD_BYTES];
        let mut corrupt = packet(0x40, 2, 100, Iap2LinkEngine::CONTROL_SESSION_ID, &largest);
        assert_eq!(corrupt.len(), Iap2LinkEngine::MAX_WIRE_FRAME_BYTES);
        *corrupt.last_mut().unwrap() ^= 0x01;
        engine.feed(&corrupt, 3);
        assert_eq!(engine.state(), State::Normal);
        assert!(drain_events(&mut engine).is_empty());

        let valid = packet(0x40, 2, 100, Iap2LinkEngine::CONTROL_SESSION_ID, &largest);
        for chunk in valid.chunks(8_192) {
            engine.feed(chunk, 4);
        }
        assert_eq!(drain_events(&mut engine), vec![Event::Control(largest)]);
    }

    #[test]
    fn duplicates_and_out_of_window_packets_are_acknowledged_not_delivered() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        let first = packet(0x40, 2, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[1]);
        engine.feed(&first, 2);
        assert_eq!(drain_events(&mut engine), vec![Event::Control(vec![1])]);
        engine.take_output();
        engine.feed(&first, 3);
        assert!(drain_events(&mut engine).is_empty());
        assert_eq!(engine.take_output(), ack_only(99, 2));
        engine.feed(&packet(0x40, 40, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[2]), 4);
        assert!(drain_events(&mut engine).is_empty());
        assert_eq!(engine.take_output(), ack_only(99, 2));
    }

    #[test]
    fn out_of_order_packets_are_released_in_sequence() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        for sequence in [4u8, 3] {
            engine.feed(
                &packet(0x40, sequence, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[sequence]),
                2,
            );
        }
        assert!(drain_events(&mut engine).is_empty());
        engine.feed(&packet(0x40, 2, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[2]), 3);
        assert_eq!(
            drain_events(&mut engine),
            vec![
                Event::Control(vec![2]),
                Event::Control(vec![3]),
                Event::Control(vec![4])
            ]
        );
    }

    #[test]
    fn a_gap_of_a_full_window_triggers_an_extended_acknowledgement() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        engine.feed(&packet(0x40, 10, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[0]), 2);
        let frames = split_frames(&engine.take_output());
        assert_eq!(
            frames[0],
            packet(CONTROL_EXTENDED_ACKNOWLEDGEMENT, 99, 1, 0, &[2, 3, 4, 5, 6, 7, 8, 9])
        );
    }

    #[test]
    fn an_extended_acknowledgement_retransmits_the_missing_packets() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        for byte in 0..3u8 {
            engine.send_control(&[byte], 2).unwrap();
        }
        engine.take_output();
        engine.feed(&packet(CONTROL_EXTENDED_ACKNOWLEDGEMENT, 1, 99, 0, &[101]), 3);
        let frames = split_frames(&engine.take_output());
        assert_eq!(frames, vec![packet(CONTROL_ACKNOWLEDGEMENT, 101, 1, 10, &[1])]);
        assert_eq!(engine.next_deadline_millis(), Some(2_002));
    }

    #[test]
    fn extended_acknowledgements_count_toward_the_retransmit_limit() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        engine.send_control(&[1], 2).unwrap();
        engine.take_output();
        for round in 1..=4 {
            engine.feed(&packet(CONTROL_EXTENDED_ACKNOWLEDGEMENT, 1, 99, 0, &[100]), 3);
            if round < 4 {
                assert_eq!(engine.state(), State::Normal);
            }
        }
        assert_eq!(
            drain_events(&mut engine),
            vec![Event::Dead(Some("iAP2 packet 100 was not acknowledged".into()))]
        );
    }

    #[test]
    fn the_send_window_queues_and_reports_writability() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        let mut sent = 0;
        while engine.writable() {
            engine.send_control(&[sent], 2).unwrap();
            sent += 1;
        }
        assert_eq!(sent, 10);
        assert_eq!(drain_events(&mut engine), vec![Event::Writable(false)]);
        assert_eq!(split_frames(&engine.take_output()).len(), 9);
        engine.feed(&ack_only(2, 104), 3);
        assert_eq!(drain_events(&mut engine), vec![Event::Writable(true)]);
        assert_eq!(split_frames(&engine.take_output()).len(), 1);
    }

    #[test]
    fn the_receive_side_acknowledges_after_the_timeout_or_every_third_packet() {
        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        engine.feed(&packet(0x40, 2, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[1]), 10);
        assert!(engine.take_output().is_empty());
        assert_eq!(engine.next_deadline_millis(), Some(510));
        engine.advance_time(510);
        assert_eq!(engine.take_output(), ack_only(99, 2));

        for sequence in 3..=5u8 {
            engine.feed(
                &packet(0x40, sequence, 99, Iap2LinkEngine::CONTROL_SESSION_ID, &[sequence]),
                600,
            );
        }
        assert_eq!(engine.take_output(), ack_only(99, 5));
    }

    #[test]
    fn marker_mismatch_reset_and_unusable_peer_limits_kill_the_link() {
        let mut responder = Iap2LinkEngine::default();
        responder.start(false, 0);
        responder.feed(&[0xff, 0x55, 0x02, 0x00, 0xee, 0x11], 1);
        assert_eq!(responder.state(), State::Dead);
        assert_eq!(
            drain_events(&mut responder),
            vec![Event::Dead(Some("iAP2 marker was not received".into()))]
        );

        let mut engine = negotiated(Iap2LinkConfig::default(), &scripted_synchronization(4096));
        engine.feed(&packet(CONTROL_RESET, 2, 99, 0, &[]), 2);
        assert_eq!(
            drain_events(&mut engine),
            vec![Event::Dead(Some("peer sent iAP2 reset".into()))]
        );

        let mut initiator = Iap2LinkEngine::default();
        initiator.start(true, 0);
        initiator.feed(&packet(0xc0, 1, 99, 0, &scripted_synchronization(10).encode()), 1);
        assert_eq!(
            drain_events(&mut initiator),
            vec![Event::Dead(Some(
                "peer iAP2 maxLength cannot carry pending control packets".into()
            ))]
        );

        let mut early = Iap2LinkEngine::default();
        early.start(true, 0);
        early.feed(&ack_only(1, 99), 1);
        assert_eq!(early.state(), State::Dead);

        let mut ended = Iap2LinkEngine::default();
        ended.start(true, 0);
        ended.feed_eof();
        assert_eq!(drain_events(&mut ended), vec![Event::Dead(None)]);
        ended.feed(&Iap2LinkEngine::IAP2_MARKER, 1);
        ended.advance_time(10_000);
        assert!(ended.take_output().is_empty());
        assert!(ended.poll_event().is_none());
    }

    #[test]
    fn payloads_queued_before_negotiation_are_sent_once_normal() {
        let mut engine = Iap2LinkEngine::default();
        engine.start(true, 0);
        engine.send_control(&[1, 2], 0).unwrap();
        engine.take_output();
        engine.feed(&packet(0xc0, 1, 99, 0, &scripted_synchronization(4096).encode()), 1);
        let frames = split_frames(&engine.take_output());
        assert_eq!(
            frames.last(),
            Some(&packet(CONTROL_ACKNOWLEDGEMENT, 100, 1, 10, &[1, 2]))
        );
        assert_eq!(drain_events(&mut engine), vec![Event::Writable(true)]);

        let mut too_big = Iap2LinkEngine::default();
        too_big.start(true, 0);
        too_big.send_control(&[0; 100], 0).unwrap();
        too_big.feed(&packet(0xc0, 1, 99, 0, &scripted_synchronization(50).encode()), 1);
        assert_eq!(too_big.state(), State::Dead);
    }

    #[test]
    fn queue_event_and_output_limits_kill_the_link_instead_of_growing() {
        let mut queued = Iap2LinkEngine::new(Iap2LinkConfig {
            maximum_queued_packets: 2,
            ..Iap2LinkConfig::default()
        })
        .unwrap();
        queued.start(true, 0);
        for _ in 0..3 {
            queued.send_control(&[1], 0).unwrap();
        }
        assert_eq!(
            drain_events(&mut queued).last(),
            Some(&Event::Dead(Some("iAP2 outbound queue limit exceeded".into())))
        );

        let mut output = Iap2LinkEngine::new(Iap2LinkConfig {
            maximum_pending_output_bytes: 10,
            ..Iap2LinkConfig::default()
        })
        .unwrap();
        output.start(true, 0);
        assert_eq!(
            drain_events(&mut output),
            vec![Event::Dead(Some("iAP2 pending output limit exceeded".into()))]
        );
        assert!(output.take_output().is_empty());

        let mut events = negotiated(
            Iap2LinkConfig {
                maximum_pending_events: 2,
                ..Iap2LinkConfig::default()
            },
            &scripted_synchronization(4096),
        );
        for sequence in 2..=4u8 {
            events.feed(&packet(0x40, sequence, 99, 10, &[sequence]), 2);
        }
        assert_eq!(
            drain_events(&mut events),
            vec![Event::Dead(Some("iAP2 pending event limit exceeded".into()))]
        );

        let mut out_of_order = negotiated(
            Iap2LinkConfig {
                maximum_out_of_order_packets: 2,
                ..Iap2LinkConfig::default()
            },
            &scripted_synchronization(4096),
        );
        for sequence in 3..=5u8 {
            out_of_order.feed(&packet(0x40, sequence, 99, 10, &[sequence]), 2);
        }
        assert_eq!(
            drain_events(&mut out_of_order),
            vec![Event::Dead(Some("iAP2 out-of-order packet limit exceeded".into()))]
        );
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for config in [
            Iap2LinkConfig {
                maximum_queued_packets: 0,
                ..Iap2LinkConfig::default()
            },
            Iap2LinkConfig {
                maximum_queued_packets: 257,
                ..Iap2LinkConfig::default()
            },
            Iap2LinkConfig {
                maximum_out_of_order_packets: 0,
                ..Iap2LinkConfig::default()
            },
            Iap2LinkConfig {
                maximum_pending_output_bytes: 0,
                ..Iap2LinkConfig::default()
            },
            Iap2LinkConfig {
                maximum_pending_events: 0,
                ..Iap2LinkConfig::default()
            },
        ] {
            assert!(matches!(
                Iap2LinkEngine::new(config),
                Err(Iap2Error::InvalidArgument(_))
            ));
        }
    }

    fn fuzz_input(rng: &mut Rng, next_sequence: u8) -> Vec<u8> {
        match rng.below(6) {
            0 => {
                let length = rng.below(300) as usize;
                rng.bytes(length)
            }
            1 => {
                let length = rng.below(64) as usize;
                let mut bytes = vec![0xff, 0x5a];
                bytes.extend(rng.bytes(length));
                bytes
            }
            2 | 3 => {
                let controls = [0x40, 0x40, 0x00, 0x20, 0x80, 0xc0, 0x60, 0x10];
                let control = if rng.per_mille(50) {
                    rng.next() as u8
                } else {
                    controls[rng.below(controls.len() as u64) as usize]
                };
                let length = rng.below(80) as usize;
                let payload = rng.bytes(length);
                let session = [10, 11, 12, rng.next() as u8][rng.below(4) as usize];
                let mut frame = packet(control, rng.next() as u8, rng.next() as u8, session, &payload);
                if rng.per_mille(100) {
                    frame.truncate(rng.below(frame.len() as u64) as usize);
                }
                frame
            }
            4 => {
                let length = rng.below(80) as usize;
                let session = [10, 11, 12][rng.below(3) as usize];
                packet(
                    CONTROL_ACKNOWLEDGEMENT,
                    next_sequence,
                    rng.next() as u8,
                    session,
                    &rng.bytes(length),
                )
            }
            _ => {
                let mut frame = vec![0xff, 0x5a, rng.next() as u8, rng.next() as u8];
                frame.extend(rng.bytes(4));
                frame.push(checksum(&frame));
                frame
            }
        }
    }

    fn assert_bounded(engine: &Iap2LinkEngine) {
        let config = &engine.config;
        assert!(engine.receive.len() <= Iap2LinkEngine::MAX_WIRE_FRAME_BYTES);
        assert!(engine.receive.bytes.len() <= Iap2LinkEngine::MAX_WIRE_FRAME_BYTES);
        assert!(engine.output.len() <= config.maximum_pending_output_bytes);
        assert!(engine.events.len() <= config.maximum_pending_events);
        assert!(engine.queued.len() <= config.maximum_queued_packets);
        assert!(engine.out_of_order.len() <= config.maximum_out_of_order_packets);
        assert!(engine.unacknowledged.len() <= 256);
    }

    #[test]
    fn random_input_never_panics_or_grows_without_bound() {
        let mut rng = Rng(0x0123_4567_89ab_cdef);
        let config = Iap2LinkConfig {
            maximum_pending_output_bytes: 64 * 1024,
            maximum_pending_events: 32,
            ..Iap2LinkConfig::default()
        };
        let synchronization = scripted_synchronization(4096);
        let mut engine = negotiated(config.clone(), &synchronization);
        let mut now = 1;
        let mut deaths = 0;
        let mut delivered = 0;
        for round in 0..10_000 {
            let input = fuzz_input(&mut rng, engine.last_received_in_order.wrapping_add(1));
            engine.feed(&input, now);
            assert_bounded(&engine);
            now += rng.below(700);
            engine.advance_time(now);
            assert_bounded(&engine);
            if engine.writable() && rng.per_mille(300) {
                let length = 1 + rng.below(32) as usize;
                let _ = engine.send_control(&rng.bytes(length), now);
                assert_bounded(&engine);
            }
            if rng.per_mille(700) {
                assert!(engine.take_output().len() <= config.maximum_pending_output_bytes);
                while let Some(event) = engine.poll_event() {
                    if matches!(event, Event::Control(_) | Event::Session { .. }) {
                        delivered += 1;
                    }
                }
            }
            if engine.state() == State::Dead {
                deaths += 1;
                engine = if round % 2 == 0 {
                    negotiated(config.clone(), &synchronization)
                } else {
                    let mut fresh = Iap2LinkEngine::new(config.clone()).unwrap();
                    fresh.start(false, now);
                    fresh
                };
            }
        }
        assert!(deaths < 10_000);
        assert!(delivered > 0);
    }
}
