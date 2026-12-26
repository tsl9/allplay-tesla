// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2UsbMuxHost.kt).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use cars_core::time::{deadline_after_millis, nano_time, remaining_millis};
use cars_core::{Diag, DuplexStream};
use parking_lot::{Condvar, Mutex};

use super::frame_buffer::{UsbMuxFrame, UsbMuxFrameBuffer};
use crate::{DeviceConnector, UsbError, UsbPipe};

pub const LOCKDOWN_PORT: u16 = 62078;
pub const CONNECT_TIMEOUT_MILLIS: u64 = 5_000;
pub const DEFAULT_READ_TIMEOUT_MILLIS: u64 = 1_000;

const LOG_TARGET: &str = "xcertplay-usb";
const LOGGED_RX_FRAMES: u32 = 50;

const PROTOCOL_VERSION: u32 = 0;
const PROTOCOL_SETUP: u32 = 2;
const PROTOCOL_TCP: u32 = 6;
const USBMUX_VERSION: u32 = 2;
const SETUP_VALUE: u8 = 0x07;
const MUX_MAGIC: u32 = 0xfeedface;
const VERSION_MESSAGE_BYTES: usize = 20;
const MUX_HEADER_BYTES: usize = 16;
const TCP_HEADER_BYTES: usize = 20;
const TCP_SYN_FIN_RST: u8 = 0x07;
const TCP_WINDOW_FIELD: u16 = 512;
const FIRST_SOURCE_PORT: u16 = 1;
const HANDSHAKE_TIMEOUT_MILLIS: u64 = 60_000;
const MAX_STALE_HANDSHAKE_FRAMES: u32 = 32;
const WRITE_TIMEOUT_MILLIS: u64 = 2_000;
const CLOSE_JOIN_MARGIN_MILLIS: u64 = 100;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_ACK: u8 = 0x10;
const MAX_SEND_PAYLOAD_BYTES: usize = 16 * 1024;
// Every payload is acknowledged on arrival whether or not it has been read, so the advertised window
// never bounds what one connection buffers. A consumer that stops reading (an iAP2 link pacing its
// own receive, say) would otherwise let a peer grow this queue without limit. Past the cap the
// connection is reset rather than blocking the shared reader that serves every other connection.
const MAX_RECEIVED_BYTES: usize = 4 * 1024 * 1024;

fn clone_error(error: &UsbError) -> UsbError {
    match error {
        UsbError::PermissionDenied(message) => UsbError::PermissionDenied(message.clone()),
        UsbError::DeviceUnavailable(message) => UsbError::DeviceUnavailable(message.clone()),
        UsbError::TimedOut(message) => UsbError::TimedOut(message.clone()),
        UsbError::Protocol(message) => UsbError::Protocol(message.clone()),
        UsbError::Unsupported(message) => UsbError::Unsupported(message.clone()),
        UsbError::Security(message) => UsbError::Security(message.clone()),
        UsbError::InvalidArgument(message) => UsbError::InvalidArgument(message.clone()),
        UsbError::IllegalState(message) => UsbError::IllegalState(message.clone()),
        UsbError::Io(error) => UsbError::Io(io::Error::new(error.kind(), error.to_string())),
        other => UsbError::DeviceUnavailable(other.to_string()),
    }
}

fn to_io_error(error: UsbError) -> io::Error {
    match error {
        UsbError::Io(error) => error,
        UsbError::TimedOut(_) => io::Error::new(io::ErrorKind::TimedOut, error),
        UsbError::DeviceUnavailable(_) => io::Error::new(io::ErrorKind::NotConnected, error),
        UsbError::PermissionDenied(_) => io::Error::new(io::ErrorKind::PermissionDenied, error),
        other => io::Error::other(other),
    }
}

fn remaining_nanos(deadline_nanos: u64) -> u64 {
    deadline_nanos.saturating_sub(nano_time())
}

fn put_u16(target: &mut [u8], offset: usize, value: u16) {
    target[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn put_u32(target: &mut [u8], offset: usize, value: u32) {
    target[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn read_u16(source: &[u8], offset: usize) -> u16 {
    match source.get(offset..offset + 2) {
        Some(&[a, b]) => u16::from_be_bytes([a, b]),
        _ => 0,
    }
}

fn read_u32(source: &[u8], offset: usize) -> u32 {
    match source.get(offset..offset + 4) {
        Some(&[a, b, c, d]) => u32::from_be_bytes([a, b, c, d]),
        _ => 0,
    }
}

struct HostState {
    connections: HashMap<u16, Arc<Iap2UsbMuxTcpConnection>>,
    closed: bool,
    failure: Option<UsbError>,
    next_mux_sequence: u16,
    next_mux_acknowledgement: u16,
    received_frames: u32,
    next_source_port: u16,
    receive_frames: UsbMuxFrameBuffer,
}

impl HostState {
    fn check_open(&self) -> Result<(), UsbError> {
        if let Some(failure) = &self.failure {
            return Err(clone_error(failure));
        }
        if self.closed {
            return Err(UsbError::DeviceUnavailable("USBMUX host is closed".into()));
        }
        Ok(())
    }

    fn allocate_source_port(&mut self) -> Result<u16, UsbError> {
        for _ in 0..0xffff {
            let candidate = self.next_source_port;
            self.next_source_port = if candidate == 0xffff {
                FIRST_SOURCE_PORT
            } else {
                candidate + 1
            };
            if !self.connections.contains_key(&candidate) {
                return Ok(candidate);
            }
        }
        Err(UsbError::DeviceUnavailable(
            "USBMUX has no free TCP source ports".into(),
        ))
    }
}

struct ReaderState {
    thread_id: Option<ThreadId>,
    exited: bool,
}

struct ReaderExitGuard(Arc<Iap2UsbMuxHost>);

impl Drop for ReaderExitGuard {
    fn drop(&mut self) {
        self.0.reader.lock().exited = true;
        self.0.reader_exited.notify_all();
    }
}

/// USBMUX version-2 host over an already claimed iPhone bulk pipe.
///
/// This is deliberately limited to USBMUX framing and one minimal outbound TCP connection per
/// source port. It does not parse lockdown messages, iAP2, TLS, NCM, AirPlay, or any media
/// protocol. All calls may block.
pub struct Iap2UsbMuxHost {
    pipe: Arc<dyn UsbPipe>,
    read_timeout_millis: u64,
    state: Mutex<HostState>,
    write_lock: Mutex<()>,
    logged_control_frames: AtomicU32,
    logged_large_writes: AtomicU32,
    reader: Mutex<ReaderState>,
    reader_exited: Condvar,
    weak_self: Weak<Iap2UsbMuxHost>,
    #[cfg(test)]
    log_lines: Mutex<Vec<String>>,
}

impl Iap2UsbMuxHost {
    /// Performs the USBMUX v2 handshake and starts the framed reader.
    pub fn open(pipe: Arc<dyn UsbPipe>, read_timeout_millis: u64, on_diagnostic: Diag) -> Result<Arc<Self>, UsbError> {
        if read_timeout_millis == 0 {
            return Err(UsbError::InvalidArgument("readTimeoutMillis must be positive".into()));
        }
        let host = Self::new(pipe, read_timeout_millis, on_diagnostic);
        match host.begin() {
            Ok(()) => Ok(host),
            Err(error) => {
                host.close();
                Err(error)
            }
        }
    }

    fn new(pipe: Arc<dyn UsbPipe>, read_timeout_millis: u64, on_diagnostic: Diag) -> Arc<Self> {
        let frame_diagnostic: Diag = Arc::new(move |line: &str| {
            tracing::warn!(target: LOG_TARGET, "{line}");
            let _ = catch_unwind(AssertUnwindSafe(|| on_diagnostic(line)));
        });
        Arc::new_cyclic(|weak_self| Self {
            pipe,
            read_timeout_millis,
            state: Mutex::new(HostState {
                connections: HashMap::new(),
                closed: false,
                failure: None,
                next_mux_sequence: 0,
                next_mux_acknowledgement: 0,
                received_frames: 0,
                next_source_port: FIRST_SOURCE_PORT,
                receive_frames: UsbMuxFrameBuffer::new(frame_diagnostic),
            }),
            write_lock: Mutex::new(()),
            logged_control_frames: AtomicU32::new(0),
            logged_large_writes: AtomicU32::new(0),
            reader: Mutex::new(ReaderState {
                thread_id: None,
                exited: false,
            }),
            reader_exited: Condvar::new(),
            weak_self: weak_self.clone(),
            #[cfg(test)]
            log_lines: Mutex::new(Vec::new()),
        })
    }

    fn log_info(&self, line: String) {
        tracing::info!(target: LOG_TARGET, "{line}");
        #[cfg(test)]
        self.log_lines.lock().push(line);
    }

    /// Opens a TCP byte stream to the iPhone service on `destination_port`.
    pub fn connect(
        &self,
        destination_port: u16,
        timeout_millis: u64,
    ) -> Result<Arc<Iap2UsbMuxTcpConnection>, UsbError> {
        if destination_port == 0 {
            return Err(UsbError::InvalidArgument(
                "destinationPort must be a valid TCP port".into(),
            ));
        }
        if timeout_millis == 0 {
            return Err(UsbError::InvalidArgument("timeoutMillis must be positive".into()));
        }
        let host = self
            .weak_self
            .upgrade()
            .ok_or_else(|| UsbError::DeviceUnavailable("USBMUX host is closed".into()))?;

        let connection = {
            let mut state = self.state.lock();
            state.check_open()?;
            let source_port = state.allocate_source_port()?;
            let connection = Iap2UsbMuxTcpConnection::new(host, source_port, destination_port);
            state.connections.insert(source_port, connection.clone());
            connection
        };
        let result = (|| {
            connection.begin_connect()?;
            if !connection.await_connected(timeout_millis)? {
                connection.abort();
                return Err(UsbError::TimedOut(format!(
                    "USBMUX TCP connection to port {destination_port} timed out"
                )));
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok(connection),
            Err(error) => {
                self.remove_connection(&connection);
                Err(error)
            }
        }
    }

    pub fn close(&self) {
        let active_connections = {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            state
                .connections
                .drain()
                .map(|(_, connection)| connection)
                .collect::<Vec<_>>()
        };
        for connection in active_connections {
            connection.close_from_host(None);
        }
        self.pipe.close();
        let mut reader = self.reader.lock();
        if let Some(reader_id) = reader.thread_id
            && std::thread::current().id() != reader_id
        {
            let join_millis = self.read_timeout_millis.saturating_add(CLOSE_JOIN_MARGIN_MILLIS);
            let deadline = Instant::now()
                .checked_add(Duration::from_millis(join_millis))
                .unwrap_or_else(|| Instant::now() + Duration::from_millis(CLOSE_JOIN_MARGIN_MILLIS));
            while !reader.exited {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                self.reader_exited.wait_for(&mut reader, deadline - now);
            }
        }
    }

    fn send_tcp(
        &self,
        source_port: u16,
        destination_port: u16,
        sequence: u32,
        acknowledgement: u32,
        flags: u8,
        payload: &[u8],
    ) -> Result<(), UsbError> {
        if payload.len() > 512 && self.logged_large_writes.fetch_add(1, Ordering::SeqCst) < LOGGED_RX_FRAMES {
            self.log_info(format!(
                "usbmux TX source={source_port} destination={destination_port} bytes={} seq={} ack={}",
                payload.len(),
                sequence as i32,
                acknowledgement as i32
            ));
        }
        let mut tcp = vec![0u8; TCP_HEADER_BYTES + payload.len()];
        put_u16(&mut tcp, 0, source_port);
        put_u16(&mut tcp, 2, destination_port);
        put_u32(&mut tcp, 4, sequence);
        put_u32(&mut tcp, 8, acknowledgement);
        tcp[12] = ((TCP_HEADER_BYTES / 4) << 4) as u8;
        tcp[13] = flags;
        put_u16(&mut tcp, 14, TCP_WINDOW_FIELD);
        tcp[TCP_HEADER_BYTES..].copy_from_slice(payload);
        self.send_frame(PROTOCOL_TCP, &tcp)
    }

    fn remove_connection(&self, connection: &Iap2UsbMuxTcpConnection) {
        let mut state = self.state.lock();
        if state
            .connections
            .get(&connection.source_port)
            .is_some_and(|existing| std::ptr::eq(Arc::as_ptr(existing), connection))
        {
            state.connections.remove(&connection.source_port);
        }
    }

    fn begin(self: &Arc<Self>) -> Result<(), UsbError> {
        let mut version = vec![0u8; VERSION_MESSAGE_BYTES];
        put_u32(&mut version, 0, PROTOCOL_VERSION);
        put_u32(&mut version, 4, VERSION_MESSAGE_BYTES as u32);
        put_u32(&mut version, 8, USBMUX_VERSION);
        self.pipe.write(&version, HANDSHAKE_TIMEOUT_MILLIS)?;
        // The phone replies with the same proto=0, length=20, version=2 packet. Protocol 1 is not
        // a distinct "version reply" here; waiting for it discards the valid reply and times out.
        let deadline = deadline_after_millis(HANDSHAKE_TIMEOUT_MILLIS);
        let mut stale_frames = 0u32;
        let reply = loop {
            if remaining_nanos(deadline) == 0 {
                return Err(UsbError::TimedOut(
                    "Timed out waiting for the USBMUX version reply".into(),
                ));
            }
            let reply = self
                .take_frame(remaining_millis(deadline))?
                .ok_or_else(|| UsbError::TimedOut("Timed out waiting for the USBMUX version reply".into()))?;
            if reply.protocol == PROTOCOL_VERSION
                && reply.length == VERSION_MESSAGE_BYTES
                && reply.word8 == USBMUX_VERSION
            {
                break reply;
            }
            // Android can leave already-received TCP payloads queued in the bulk endpoint when
            // an app process is replaced. They belong to the previous host instance and must not
            // be mistaken for the version reply sent in response to the new handshake.
            stale_frames += 1;
            if reply.protocol != PROTOCOL_TCP || stale_frames > MAX_STALE_HANDSHAKE_FRAMES {
                return Err(UsbError::Protocol(format!(
                    "Invalid USBMUX version reply: proto={} length={} version={}",
                    reply.protocol as i32, reply.length, reply.word8 as i32
                )));
            }
            self.log_info("discarding stale usbmux TCP frame before version reply".into());
        };
        self.log_info(format!("usbmux version accepted: {}", reply.word8 as i32));
        // Optional reply padding is handled by the incremental framer. Retain a possible
        // fragmented/coalesced next frame instead of discarding the entire remainder.
        self.send_frame(PROTOCOL_SETUP, &[SETUP_VALUE])?;
        let reader_host = self.clone();
        let handle = std::thread::Builder::new()
            .name("iap2-usbmux-reader".into())
            .spawn(move || {
                let _exit = ReaderExitGuard(reader_host.clone());
                reader_host.reader_loop();
            })
            .map_err(|error| UsbError::DeviceUnavailable(format!("USBMUX reader failed to start: {error}")))?;
        self.reader.lock().thread_id = Some(handle.thread().id());
        Ok(())
    }

    /// Reads one complete USBMUX frame, keeping partial data buffered across reads.
    fn take_frame(&self, timeout_millis: u64) -> Result<Option<UsbMuxFrame>, UsbError> {
        let deadline = deadline_after_millis(timeout_millis);
        loop {
            {
                let mut state = self.state.lock();
                if state.closed {
                    return Err(UsbError::DeviceUnavailable("USBMUX host is closed".into()));
                }
                if let Some(frame) = state.receive_frames.take_frame()? {
                    // LIVI only trusts the length field on receive: iPhone replies do not
                    // carry the 0xFEEDFACE word in the header's fourth field.
                    // One line per frame floods the log within a minute of a wired session.
                    state.received_frames = state.received_frames.saturating_add(1);
                    if state.received_frames <= LOGGED_RX_FRAMES {
                        self.log_info(format!(
                            "usbmux rx proto={} length={} word8=0x{:x}",
                            frame.protocol as i32, frame.length, frame.word8
                        ));
                    }
                    state.next_mux_acknowledgement = frame.sequence;
                    return Ok(Some(frame));
                }
            }
            if remaining_nanos(deadline) == 0 {
                return Ok(None);
            }
            let Some(bytes) = self.pipe.read(remaining_millis(deadline))? else {
                continue;
            };
            self.state.lock().receive_frames.append(&bytes);
        }
    }

    fn send_frame(&self, protocol: u32, payload: &[u8]) -> Result<(), UsbError> {
        let _write = self.write_lock.lock();
        let (sequence, acknowledgement) = {
            let state = self.state.lock();
            state.check_open()?;
            (state.next_mux_sequence, state.next_mux_acknowledgement)
        };
        let mut frame = vec![0u8; MUX_HEADER_BYTES + payload.len()];
        put_u32(&mut frame, 0, protocol);
        let frame_length = frame.len() as u32;
        put_u32(&mut frame, 4, frame_length);
        put_u32(&mut frame, 8, MUX_MAGIC);
        put_u16(&mut frame, 12, sequence);
        put_u16(&mut frame, 14, acknowledgement);
        frame[MUX_HEADER_BYTES..].copy_from_slice(payload);
        if let Err(error) = self.pipe.write(&frame, WRITE_TIMEOUT_MILLIS) {
            self.fail(&error);
            return Err(error);
        }
        let mut state = self.state.lock();
        state.next_mux_sequence = state.next_mux_sequence.wrapping_add(1);
        Ok(())
    }

    fn reader_loop(&self) {
        let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<(), UsbError> {
            loop {
                if self.state.lock().closed {
                    return Ok(());
                }
                let Some(frame) = self.take_frame(self.read_timeout_millis)? else {
                    continue;
                };
                if frame.protocol == PROTOCOL_TCP {
                    self.dispatch_tcp(&frame.payload)?;
                }
            }
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.fail(&error),
            Err(_) => self.fail(&UsbError::DeviceUnavailable("USBMUX reader failed".into())),
        }
    }

    fn dispatch_tcp(&self, frame: &[u8]) -> Result<(), UsbError> {
        let length = frame.len();
        if length < TCP_HEADER_BYTES {
            return Err(UsbError::Protocol("USBMUX TCP frame is shorter than its header".into()));
        }
        let tcp_header_bytes = usize::from(frame[12] >> 4) * 4;
        if !(TCP_HEADER_BYTES..=length).contains(&tcp_header_bytes) {
            return Err(UsbError::Protocol("Invalid USBMUX TCP header length".into()));
        }
        let destination_port = read_u16(frame, 2);
        if length == tcp_header_bytes
            && (frame[13] & TCP_SYN_FIN_RST != 0
                || self.logged_control_frames.fetch_add(1, Ordering::SeqCst) < LOGGED_RX_FRAMES)
        {
            self.log_info(format!(
                "usbmux TCP control destination={destination_port} flags={} ack={} window={}",
                frame[13],
                read_u32(frame, 8) as i32,
                read_u16(frame, 14)
            ));
        }
        let Some(connection) = self.state.lock().connections.get(&destination_port).cloned() else {
            return Ok(());
        };
        connection.on_packet(frame[13], read_u32(frame, 4), &frame[tcp_header_bytes..length])
    }

    fn fail(&self, error: &UsbError) {
        let active_connections = {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            if state.failure.is_none() {
                state.failure = Some(clone_error(error));
            }
            state.closed = true;
            state
                .connections
                .drain()
                .map(|(_, connection)| connection)
                .collect::<Vec<_>>()
        };
        for connection in active_connections {
            connection.close_from_host(Some(clone_error(error)));
        }
        self.pipe.close();
    }
}

impl DeviceConnector for Iap2UsbMuxHost {
    fn connect(&self, port: u16, timeout_millis: u64) -> Result<Arc<dyn DuplexStream>, UsbError> {
        let connection = Iap2UsbMuxHost::connect(self, port, timeout_millis)?;
        Ok(connection)
    }

    fn close(&self) {
        Iap2UsbMuxHost::close(self);
    }
}

struct ConnectionState {
    received: VecDeque<Vec<u8>>,
    received_bytes: usize,
    next_sequence: u32,
    next_acknowledgement: u32,
    connected: bool,
    closed: bool,
    failure: Option<UsbError>,
}

impl ConnectionState {
    fn check_connected(&self) -> Result<(), UsbError> {
        if let Some(failure) = &self.failure {
            return Err(clone_error(failure));
        }
        if !self.connected || self.closed {
            return Err(UsbError::DeviceUnavailable("USBMUX TCP connection is not open".into()));
        }
        Ok(())
    }
}

/// A blocking TCP byte stream carried by [`Iap2UsbMuxHost`].
pub struct Iap2UsbMuxTcpConnection {
    host: Arc<Iap2UsbMuxHost>,
    source_port: u16,
    destination_port: u16,
    state: Mutex<ConnectionState>,
    changed: Condvar,
    write_lock: Mutex<()>,
}

impl Iap2UsbMuxTcpConnection {
    fn new(host: Arc<Iap2UsbMuxHost>, source_port: u16, destination_port: u16) -> Arc<Self> {
        Arc::new(Self {
            host,
            source_port,
            destination_port,
            state: Mutex::new(ConnectionState {
                received: VecDeque::new(),
                received_bytes: 0,
                next_sequence: 0,
                next_acknowledgement: 0,
                connected: false,
                closed: false,
                failure: None,
            }),
            changed: Condvar::new(),
            write_lock: Mutex::new(()),
        })
    }

    fn begin_connect(&self) -> Result<(), UsbError> {
        self.send_control(TCP_SYN)
    }

    fn await_connected(&self, timeout_millis: u64) -> Result<bool, UsbError> {
        let deadline = deadline_after_millis(timeout_millis);
        let mut state = self.state.lock();
        while !state.connected && !state.closed {
            let remaining = remaining_nanos(deadline);
            if remaining == 0 {
                return Ok(false);
            }
            self.changed.wait_for(&mut state, Duration::from_nanos(remaining));
        }
        if let Some(failure) = &state.failure {
            return Err(clone_error(failure));
        }
        Ok(state.connected && !state.closed)
    }

    fn abort(&self) {
        {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            self.changed.notify_all();
        }
        let _ = self.send_control(TCP_RST | TCP_ACK);
        self.host.remove_connection(self);
    }

    fn close_from_host(&self, error: Option<UsbError>) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        if error.is_some() {
            state.failure = error;
        }
        state.closed = true;
        self.changed.notify_all();
    }

    fn on_packet(&self, flags: u8, sequence: u32, payload: &[u8]) -> Result<(), UsbError> {
        if flags & TCP_RST != 0 {
            {
                let mut state = self.state.lock();
                state.failure = Some(UsbError::DeviceUnavailable(
                    "USBMUX TCP connection was reset by the peer".into(),
                ));
                state.closed = true;
                self.changed.notify_all();
            }
            self.host.remove_connection(self);
            return Ok(());
        }
        if flags & TCP_SYN != 0 && flags & TCP_ACK != 0 {
            {
                let mut state = self.state.lock();
                if state.closed {
                    return Ok(());
                }
                state.next_sequence = state.next_sequence.wrapping_add(1);
                state.next_acknowledgement = sequence.wrapping_add(1);
            }
            self.send_control(TCP_ACK)?;
            let mut state = self.state.lock();
            if !state.closed {
                state.connected = true;
                self.changed.notify_all();
            }
            return Ok(());
        }
        if !payload.is_empty() {
            {
                let mut state = self.state.lock();
                if state.closed {
                    return Ok(());
                }
                if payload.len() > MAX_RECEIVED_BYTES - state.received_bytes {
                    drop(state);
                    self.reset_for_receive_overflow();
                    return Ok(());
                }
                state.next_acknowledgement = state.next_acknowledgement.wrapping_add(payload.len() as u32);
                state.received_bytes += payload.len();
                state.received.push_back(payload.to_vec());
                self.changed.notify_all();
            }
            self.send_control(TCP_ACK)?;
        }
        if flags & TCP_FIN != 0 {
            {
                let mut state = self.state.lock();
                if state.closed {
                    return Ok(());
                }
                state.next_acknowledgement = state.next_acknowledgement.wrapping_add(1);
            }
            self.send_control(TCP_ACK)?;
            {
                let mut state = self.state.lock();
                state.closed = true;
                self.changed.notify_all();
            }
            self.host.remove_connection(self);
        }
        Ok(())
    }

    fn reset_for_receive_overflow(&self) {
        {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.failure = Some(UsbError::DeviceUnavailable(format!(
                "USBMUX TCP connection to port {} was reset: its reader fell more than {MAX_RECEIVED_BYTES} bytes behind",
                self.destination_port
            )));
            state.closed = true;
            state.received = VecDeque::new();
            state.received_bytes = 0;
            self.changed.notify_all();
        }
        self.host.log_info(format!(
            "usbmux TCP receive overflow source={} destination={}; resetting",
            self.source_port, self.destination_port
        ));
        let _ = self.send_control(TCP_RST | TCP_ACK);
        self.host.remove_connection(self);
    }

    fn send_control(&self, flags: u8) -> Result<(), UsbError> {
        let _write = self.write_lock.lock();
        let (sequence, acknowledgement) = {
            let state = self.state.lock();
            (state.next_sequence, state.next_acknowledgement)
        };
        self.host.send_tcp(
            self.source_port,
            self.destination_port,
            sequence,
            acknowledgement,
            flags,
            &[],
        )
    }
}

impl DuplexStream for Iap2UsbMuxTcpConnection {
    /// Sends `data` as an ordered byte stream, split into USBMUX TCP payloads of at most 16 KiB.
    fn send(&self, data: &[u8]) -> io::Result<()> {
        self.state.lock().check_connected().map_err(to_io_error)?;
        for chunk in data.chunks(MAX_SEND_PAYLOAD_BYTES) {
            let _write = self.write_lock.lock();
            let (sequence, acknowledgement) = {
                let state = self.state.lock();
                state.check_connected().map_err(to_io_error)?;
                (state.next_sequence, state.next_acknowledgement)
            };
            self.host
                .send_tcp(
                    self.source_port,
                    self.destination_port,
                    sequence,
                    acknowledgement,
                    TCP_ACK,
                    chunk,
                )
                .map_err(to_io_error)?;
            let mut state = self.state.lock();
            state.next_sequence = state.next_sequence.wrapping_add(chunk.len() as u32);
        }
        Ok(())
    }

    /// Receives up to `max_bytes` from the byte stream. Returns `Ok(None)` on timeout and an empty
    /// vector after FIN or local close; a peer RST is reported as a transport failure.
    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> io::Result<Option<Vec<u8>>> {
        if max_bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "maxBytes must be positive"));
        }
        if timeout_millis == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "timeoutMillis must be positive",
            ));
        }
        let deadline = deadline_after_millis(timeout_millis);
        let mut state = self.state.lock();
        while state.received.is_empty() && !state.closed {
            let remaining = remaining_nanos(deadline);
            if remaining == 0 {
                return Ok(None);
            }
            self.changed.wait_for(&mut state, Duration::from_nanos(remaining));
        }
        if let Some(failure) = &state.failure {
            return Err(to_io_error(clone_error(failure)));
        }
        let Some(mut packet) = state.received.pop_front() else {
            return Ok(Some(Vec::new()));
        };
        if packet.len() > max_bytes {
            let rest = packet.split_off(max_bytes);
            state.received.push_front(rest);
        }
        state.received_bytes -= packet.len();
        Ok(Some(packet))
    }

    fn close(&self) {
        let should_send_fin = {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            self.changed.notify_all();
            state.connected
        };
        if should_send_fin {
            let _write = self.write_lock.lock();
            let (sequence, acknowledgement) = {
                let state = self.state.lock();
                (state.next_sequence, state.next_acknowledgement)
            };
            // The host may have already closed its USB pipe; the closed state remains final.
            let _ = self.host.send_tcp(
                self.source_port,
                self.destination_port,
                sequence,
                acknowledgement,
                TCP_FIN | TCP_ACK,
                &[],
            );
        }
        self.host.remove_connection(self);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use cars_core::no_diag;

    use super::*;

    type Responder = Box<dyn Fn(&[u8]) -> Vec<Vec<u8>> + Send + Sync>;

    #[derive(Default)]
    struct FakePipeState {
        transfers: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
        closed: bool,
        completed_reads: usize,
        timed_out_reads: usize,
        read_failure: Option<String>,
    }

    struct FakePipe {
        state: Mutex<FakePipeState>,
        changed: Condvar,
        responder: Mutex<Option<Responder>>,
        read_ignores_close: bool,
    }

    impl FakePipe {
        fn new() -> Arc<Self> {
            Self::build(false)
        }

        fn build(read_ignores_close: bool) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakePipeState::default()),
                changed: Condvar::new(),
                responder: Mutex::new(None),
                read_ignores_close,
            })
        }

        fn device() -> Arc<Self> {
            let pipe = Self::new();
            pipe.play_device();
            pipe
        }

        fn play_device(&self) {
            *self.responder.lock() = Some(device_responder());
        }

        fn script(&self, transfer: Vec<u8>) {
            self.state.lock().transfers.push_back(transfer);
            self.changed.notify_all();
        }

        fn completed_reads(&self) -> usize {
            self.state.lock().completed_reads
        }

        fn timed_out_reads(&self) -> usize {
            self.state.lock().timed_out_reads
        }

        fn writes(&self) -> Vec<Vec<u8>> {
            self.state.lock().writes.clone()
        }

        fn fail_reads(&self, message: &str) {
            self.state.lock().read_failure = Some(message.to_string());
            self.changed.notify_all();
        }
    }

    impl UsbPipe for FakePipe {
        fn write(&self, data: &[u8], _timeout_millis: u64) -> Result<(), UsbError> {
            {
                let mut state = self.state.lock();
                if state.closed {
                    return Err(UsbError::DeviceUnavailable("pipe closed".into()));
                }
                state.writes.push(data.to_vec());
            }
            let replies = match &*self.responder.lock() {
                Some(responder) => responder(data),
                None => Vec::new(),
            };
            for reply in replies {
                self.script(reply);
            }
            Ok(())
        }

        fn read(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            let deadline = Instant::now() + Duration::from_millis(timeout_millis);
            let mut state = self.state.lock();
            loop {
                if let Some(message) = &state.read_failure {
                    return Err(UsbError::DeviceUnavailable(message.clone()));
                }
                if state.closed && !self.read_ignores_close {
                    return Err(UsbError::DeviceUnavailable("pipe closed".into()));
                }
                if let Some(transfer) = state.transfers.pop_front() {
                    state.completed_reads += 1;
                    return Ok(Some(transfer));
                }
                let now = Instant::now();
                if now >= deadline {
                    state.timed_out_reads += 1;
                    return Ok(None);
                }
                self.changed.wait_for(&mut state, deadline - now);
            }
        }

        fn close(&self) {
            self.state.lock().closed = true;
            self.changed.notify_all();
        }
    }

    const DEVICE_PORT_ISN: u32 = 5_000;

    fn hex(value: &str) -> Vec<u8> {
        value
            .split_whitespace()
            .map(|pair| u8::from_str_radix(pair, 16).unwrap())
            .collect()
    }

    fn version_reply() -> Vec<u8> {
        vec![0, 0, 0, 0, 0, 0, 0, 20, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]
    }

    fn version_reply_with_padding() -> Vec<u8> {
        hex("00 00 00 00 00 00 00 14 00 00 00 02 00 00 00 00 49 28 73 00 00 00 00 00")
    }

    fn captured_syn_ack_with_padding() -> Vec<u8> {
        hex(concat!(
            "00 00 00 06 00 00 00 24 fa ce fa ce 00 00 00 01 ",
            "f2 7e 00 01 00 00 00 00 00 00 00 01 5f 12 02 00 7f 00 00 01 6d 43 6f 6e"
        ))
    }

    fn normal_syn_ack() -> Vec<u8> {
        captured_syn_ack_with_padding()[..36].to_vec()
    }

    fn follow_up_trailer() -> Vec<u8> {
        hex("00 00 01 68")
    }

    fn data_reply(payload: &[u8]) -> Vec<u8> {
        let mut frame = [normal_syn_ack(), payload.to_vec()].concat();
        let length = frame.len() as u32;
        frame[4..8].copy_from_slice(&length.to_be_bytes());
        frame[29] = 0x10;
        frame
    }

    fn pure_ack(sequence: u8) -> Vec<u8> {
        let mut frame = hex(concat!(
            "00 00 00 06 00 00 00 24 fa ce fa ce 00 00 00 00 ",
            "f2 7e 00 01 00 00 00 00 00 00 00 01 50 10 02 00 00 00 00 00"
        ));
        frame[15] = sequence;
        frame
    }

    fn device_mux(sequence: u16, tcp: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8; MUX_HEADER_BYTES + tcp.len()];
        put_u32(&mut frame, 0, PROTOCOL_TCP);
        let length = frame.len() as u32;
        put_u32(&mut frame, 4, length);
        put_u32(&mut frame, 8, 0xfaceface);
        put_u16(&mut frame, 12, sequence);
        frame[MUX_HEADER_BYTES..].copy_from_slice(tcp);
        frame
    }

    fn device_tcp(device_port: u16, host_port: u16, seq: u32, ack: u32, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut tcp = vec![0u8; TCP_HEADER_BYTES + payload.len()];
        put_u16(&mut tcp, 0, device_port);
        put_u16(&mut tcp, 2, host_port);
        put_u32(&mut tcp, 4, seq);
        put_u32(&mut tcp, 8, ack);
        tcp[12] = 0x50;
        tcp[13] = flags;
        put_u16(&mut tcp, 14, 0x0200);
        tcp[TCP_HEADER_BYTES..].copy_from_slice(payload);
        device_mux(1, &tcp)
    }

    fn device_responder() -> Responder {
        Box::new(|written: &[u8]| match read_u32(written, 0) {
            PROTOCOL_VERSION => vec![version_reply()],
            PROTOCOL_TCP => {
                let tcp = &written[MUX_HEADER_BYTES..];
                let flags = tcp[13];
                let host_port = read_u16(tcp, 0);
                let device_port = read_u16(tcp, 2);
                if flags & TCP_SYN != 0 {
                    vec![device_tcp(
                        device_port,
                        host_port,
                        DEVICE_PORT_ISN,
                        read_u32(tcp, 4).wrapping_add(1),
                        TCP_SYN | TCP_ACK,
                        &[],
                    )]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        })
    }

    struct SentTcp {
        source_port: u16,
        destination_port: u16,
        sequence: u32,
        acknowledgement: u32,
        flags: u8,
        payload: Vec<u8>,
        mux_sequence: u16,
    }

    fn sent_tcp(pipe: &FakePipe) -> Vec<SentTcp> {
        pipe.writes()
            .iter()
            .filter(|write| read_u32(write, 0) == PROTOCOL_TCP)
            .map(|write| {
                let tcp = &write[MUX_HEADER_BYTES..];
                assert_eq!(0xfeedface, read_u32(write, 8));
                assert_eq!(512, read_u16(tcp, 14));
                assert_eq!(0x50, tcp[12]);
                SentTcp {
                    source_port: read_u16(tcp, 0),
                    destination_port: read_u16(tcp, 2),
                    sequence: read_u32(tcp, 4),
                    acknowledgement: read_u32(tcp, 8),
                    flags: tcp[13],
                    payload: tcp[TCP_HEADER_BYTES..].to_vec(),
                    mux_sequence: read_u16(write, 12),
                }
            })
            .collect()
    }

    fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn host_without_handshake(pipe: &Arc<FakePipe>) -> Arc<Iap2UsbMuxHost> {
        Iap2UsbMuxHost::new(pipe.clone(), 1000, no_diag())
    }

    fn buffered_bytes(host: &Iap2UsbMuxHost) -> usize {
        host.state.lock().receive_frames.buffered_bytes()
    }

    fn remainder(host: &Iap2UsbMuxHost) -> Vec<u8> {
        host.state.lock().receive_frames.remainder()
    }

    fn failure_of(host: &Iap2UsbMuxHost) -> Option<String> {
        host.state.lock().failure.as_ref().map(|error| error.to_string())
    }

    fn collecting_diag() -> (Diag, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        (
            Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_string())),
            lines,
        )
    }

    fn lines_starting_with(host: &Iap2UsbMuxHost, prefix: &str) -> Vec<String> {
        host.log_lines
            .lock()
            .iter()
            .filter(|line| line.starts_with(prefix))
            .cloned()
            .collect()
    }

    #[test]
    fn full_host_handshake_and_reader_accept_both_captured_padding_replies() {
        let pipe = FakePipe::new();
        pipe.script(version_reply_with_padding());
        pipe.script(captured_syn_ack_with_padding());
        pipe.script(normal_syn_ack());
        let (diag, diagnostics) = collecting_diag();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, diag).unwrap();
        wait_until("the reader to consume all three USB completions", || {
            pipe.completed_reads() == 3 && buffered_bytes(&host) == 0
        });
        assert_eq!(None, failure_of(&host));
        let sizes: Vec<usize> = pipe.writes().iter().map(Vec::len).collect();
        assert_eq!(vec![20, 17], sizes);
        assert!(remainder(&host).is_empty());
        let diagnostics = diagnostics.lock().unwrap();
        assert_eq!(2, diagnostics.len());
        assert!(diagnostics[0].contains("previousProtocol=0 previousLength=20"));
        assert!(diagnostics[1].contains("previousProtocol=6 previousLength=36"));
        drop(diagnostics);
        host.close();
    }

    #[test]
    fn captured_version_and_syn_ack_padding_do_not_desynchronize_the_next_frame() {
        let pipe = FakePipe::new();
        let host = host_without_handshake(&pipe);
        pipe.script(version_reply_with_padding());
        assert_eq!(20, host.take_frame(1000).unwrap().unwrap().length);
        assert_eq!(vec![0, 0, 0, 0], remainder(&host));

        pipe.script(captured_syn_ack_with_padding());
        assert_eq!(36, host.take_frame(1000).unwrap().unwrap().length);
        assert_eq!(hex("6d 43 6f 6e"), remainder(&host));

        pipe.script(normal_syn_ack());
        assert_eq!(
            normal_syn_ack()[16..36],
            host.take_frame(1000).unwrap().unwrap().payload
        );
        assert!(remainder(&host).is_empty());
    }

    #[test]
    fn ordinary_version_and_tcp_frames_are_preserved() {
        let pipe = FakePipe::new();
        let host = host_without_handshake(&pipe);
        pipe.script(version_reply_with_padding()[..20].to_vec());
        assert_eq!(20, host.take_frame(1000).unwrap().unwrap().length);
        pipe.script(normal_syn_ack());
        let frame = host.take_frame(1000).unwrap().unwrap();
        assert_eq!(36, frame.length);
        assert_eq!(normal_syn_ack()[16..36], frame.payload);
        assert!(remainder(&host).is_empty());
    }

    #[test]
    fn fragmented_and_coalesced_valid_frames_remain_intact() {
        let pipe = FakePipe::new();
        let host = host_without_handshake(&pipe);
        let mut second = normal_syn_ack();
        second[15] = 2;
        let first = normal_syn_ack();
        pipe.script(first[0..8].to_vec());
        pipe.script(first[8..21].to_vec());
        pipe.script([first[21..36].to_vec(), second.clone()].concat());
        assert_eq!(first[16..36], host.take_frame(1000).unwrap().unwrap().payload);
        assert_eq!(second, remainder(&host));
        assert_eq!(second[16..36], host.take_frame(1000).unwrap().unwrap().payload);
        assert!(remainder(&host).is_empty());
        assert_eq!(0, pipe.state.lock().transfers.len());
        assert_eq!(3, pipe.completed_reads());
    }

    #[test]
    fn fragmented_padded_syn_ack_retains_only_the_observed_extra_bytes() {
        let pipe = FakePipe::new();
        let host = host_without_handshake(&pipe);
        let padded = captured_syn_ack_with_padding();
        pipe.script(padded[0..13].to_vec());
        pipe.script(padded[13..40].to_vec());
        assert_eq!(
            normal_syn_ack()[16..36],
            host.take_frame(1000).unwrap().unwrap().payload
        );
        assert_eq!(hex("6d 43 6f 6e"), remainder(&host));
        assert_eq!(2, pipe.completed_reads());
    }

    #[test]
    fn padding_without_a_next_frame_times_out_without_discarding_or_spinning() {
        let pipe = FakePipe::new();
        let host = host_without_handshake(&pipe);
        pipe.script(version_reply_with_padding());
        host.take_frame(1000).unwrap();
        assert!(host.take_frame(20).unwrap().is_none());
        assert_eq!(vec![0, 0, 0, 0], remainder(&host));
        assert_eq!(1, pipe.timed_out_reads());
        pipe.script(normal_syn_ack());
        assert_eq!(36, host.take_frame(1000).unwrap().unwrap().length);
        assert!(remainder(&host).is_empty());
    }

    #[test]
    fn payload_bearing_trailers_preserve_reported_reply_lengths_through_usb_reads() {
        let pipe = FakePipe::new();
        let host = host_without_handshake(&pipe);
        let payloads: Vec<Vec<u8>> = vec![
            (0..4).collect(),
            (0..360).map(|i| (i % 251) as u8).collect(),
            (0..918).map(|i| (i % 239) as u8).collect(),
        ];
        let replies: Vec<Vec<u8>> = payloads.iter().map(|payload| data_reply(payload)).collect();
        pipe.script(version_reply_with_padding());
        pipe.script(captured_syn_ack_with_padding());
        pipe.script([replies[0].clone(), follow_up_trailer(), replies[1][0..12].to_vec()].concat());
        pipe.script([replies[1][12..].to_vec(), follow_up_trailer()].concat());
        pipe.script(replies[2][0..27].to_vec());
        pipe.script(replies[2][27..].to_vec());
        assert_eq!(20, host.take_frame(1000).unwrap().unwrap().length);
        assert_eq!(36, host.take_frame(1000).unwrap().unwrap().length);
        for reply in &replies {
            let frame = host.take_frame(1000).unwrap().unwrap();
            assert_eq!(reply.len(), frame.length);
            assert_eq!(reply[16..], frame.payload);
        }
        assert!(remainder(&host).is_empty());
        assert_eq!(6, pipe.completed_reads());
    }

    #[test]
    fn full_host_reader_continues_after_payload_reply_trailers() {
        let replies = [
            data_reply(&(0..4).collect::<Vec<u8>>()),
            data_reply(&(0..360).map(|i| (i % 251) as u8).collect::<Vec<u8>>()),
            data_reply(&(0..918).map(|i| (i % 239) as u8).collect::<Vec<u8>>()),
        ];
        let pipe = FakePipe::new();
        pipe.script(version_reply_with_padding());
        pipe.script(captured_syn_ack_with_padding());
        for (index, reply) in replies.iter().enumerate() {
            let trailer = if index < replies.len() - 1 {
                follow_up_trailer()
            } else {
                Vec::new()
            };
            pipe.script([reply.clone(), trailer].concat());
        }
        let (diag, diagnostics) = collecting_diag();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, diag).unwrap();
        wait_until("the reader to consume the padded payload replies", || {
            pipe.completed_reads() == 5 && buffered_bytes(&host) == 0
        });
        assert_eq!(None, failure_of(&host));
        let diagnostics = diagnostics.lock().unwrap();
        assert_eq!(4, diagnostics.len());
        assert!(diagnostics.iter().any(|line| line.contains("previousLength=40")));
        assert!(diagnostics.iter().any(|line| line.contains("previousLength=396")));
        drop(diagnostics);
        host.close();
    }

    const FLOOD_FRAMES: usize = 200;
    const FLOOD_MAX_LINES: usize = 50;

    #[test]
    fn pure_ack_frames_do_not_log_one_line_each() {
        let pipe = FakePipe::new();
        pipe.script(version_reply());
        for index in 0..FLOOD_FRAMES {
            pipe.script(pure_ack(index as u8));
        }
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        wait_until("the reader to consume every frame", || {
            pipe.completed_reads() == FLOOD_FRAMES + 1 && buffered_bytes(&host) == 0
        });
        host.close();
        let lines = lines_starting_with(&host, "usbmux TCP control").len();
        assert!(
            lines <= FLOOD_MAX_LINES,
            "logged {lines} lines for {FLOOD_FRAMES} pure ACK frames"
        );
    }

    #[test]
    fn large_writes_do_not_log_one_line_each() {
        let pipe = FakePipe::new();
        pipe.script(version_reply());
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        for index in 0..FLOOD_FRAMES {
            host.send_tcp(1, 2, index as u32, 0, 0x18, &[0u8; 600]).unwrap();
        }
        host.close();
        let lines = lines_starting_with(&host, "usbmux TX").len();
        assert!(
            lines <= FLOOD_MAX_LINES,
            "logged {lines} lines for {FLOOD_FRAMES} large writes"
        );
    }

    #[test]
    fn the_first_frames_of_each_kind_are_still_logged() {
        let pipe = FakePipe::new();
        pipe.script(version_reply());
        pipe.script(pure_ack(0));
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        wait_until("the control line", || {
            !lines_starting_with(&host, "usbmux TCP control").is_empty()
        });
        host.send_tcp(1, 2, 0, 0, 0x18, &[0u8; 600]).unwrap();
        host.close();
        assert_eq!(1, lines_starting_with(&host, "usbmux TCP control").len());
        assert_eq!(1, lines_starting_with(&host, "usbmux TX").len());
    }

    #[test]
    fn reset_and_fin_frames_are_logged_after_the_ack_cap_is_reached() {
        let pipe = FakePipe::new();
        pipe.script(version_reply());
        for index in 0..60 {
            pipe.script(pure_ack(index));
        }
        let mut reset = pure_ack(60);
        reset[29] = 0x04;
        pipe.script(reset);
        let mut fin = pure_ack(61);
        fin[29] = 0x01;
        pipe.script(fin);
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        wait_until("the FIN line", || {
            lines_starting_with(&host, "usbmux TCP control")
                .iter()
                .any(|line| line.contains("flags=1 "))
        });
        host.close();
        let control = lines_starting_with(&host, "usbmux TCP control");
        let acks = control.iter().filter(|line| line.contains("flags=16 ")).count();
        assert!(acks <= FLOOD_MAX_LINES, "pure ACK lines {acks} exceed the cap");
        assert_eq!(
            1,
            control.iter().filter(|line| line.contains("flags=4 ")).count(),
            "RST line"
        );
        assert_eq!(
            1,
            control.iter().filter(|line| line.contains("flags=1 ")).count(),
            "FIN line"
        );
    }

    #[test]
    fn a_pipe_read_that_times_out_keeps_the_session_and_its_bytes() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 50, no_diag()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(pipe.timed_out_reads() >= 1);
        assert_eq!(None, failure_of(&host));
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        pipe.script(device_tcp(
            LOCKDOWN_PORT,
            connection.source_port,
            DEVICE_PORT_ISN + 1,
            1,
            TCP_ACK,
            b"after the timeouts",
        ));
        assert_eq!(
            Some(b"after the timeouts".to_vec()),
            connection.recv(64, 2_000).unwrap()
        );
        host.close();
    }

    #[test]
    fn a_pipe_read_failure_ends_the_session() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        pipe.fail_reads("USB transfer failed");
        let error = connection.recv(64, 5_000).unwrap_err();
        assert_eq!(io::ErrorKind::NotConnected, error.kind());
        assert!(error.to_string().contains("USB transfer failed"));
        match host.connect(LOCKDOWN_PORT, 100) {
            Err(UsbError::DeviceUnavailable(message)) => assert_eq!("USB transfer failed", message),
            other => panic!("expected the stored failure, got {:?}", other.map(|_| ())),
        }
        assert!(connection.send(b"x").is_err());
        host.close();
    }

    #[test]
    fn open_rejects_a_non_positive_read_timeout() {
        let pipe = FakePipe::device();
        match Iap2UsbMuxHost::open(pipe, 0, no_diag()) {
            Err(UsbError::InvalidArgument(message)) => assert_eq!("readTimeoutMillis must be positive", message),
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn open_fails_when_the_pipe_fails_during_the_handshake() {
        let pipe = FakePipe::new();
        let started = Instant::now();
        let outcome = std::thread::scope(|scope| {
            let handle = scope.spawn(|| Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).map(|_| ()));
            std::thread::sleep(Duration::from_millis(50));
            pipe.fail_reads("never answered");
            handle.join().unwrap()
        });
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(outcome, Err(UsbError::DeviceUnavailable(_))));
    }

    #[test]
    fn open_discards_stale_tcp_frames_before_the_version_reply() {
        let pipe = FakePipe::new();
        pipe.script(pure_ack(0));
        pipe.script(pure_ack(1));
        pipe.script(version_reply());
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        assert_eq!(1, lines_starting_with(&host, "usbmux version accepted").len());
        assert_eq!(2, lines_starting_with(&host, "discarding stale usbmux TCP frame").len());
        host.close();
    }

    #[test]
    fn open_rejects_a_non_tcp_frame_in_place_of_the_version_reply() {
        let pipe = FakePipe::new();
        let mut wrong = version_reply();
        wrong[11] = 9;
        pipe.script(wrong);
        match Iap2UsbMuxHost::open(pipe, 1000, no_diag()) {
            Err(UsbError::Protocol(message)) => {
                assert_eq!("Invalid USBMUX version reply: proto=0 length=20 version=9", message)
            }
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn the_handshake_sends_version_then_setup_with_rising_mux_sequence_numbers() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let writes = pipe.writes();
        assert_eq!(
            vec![0, 0, 0, 0, 0, 0, 0, 20, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0],
            writes[0]
        );
        assert_eq!(17, writes[1].len());
        assert_eq!(PROTOCOL_SETUP, read_u32(&writes[1], 0));
        assert_eq!(17, read_u32(&writes[1], 4));
        assert_eq!(0xfeedface, read_u32(&writes[1], 8));
        assert_eq!(0, read_u16(&writes[1], 12));
        assert_eq!(0x07, writes[1][16]);
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        connection.send(b"hello").unwrap();
        let sequences: Vec<u16> = sent_tcp(&pipe).iter().map(|sent| sent.mux_sequence).collect();
        assert_eq!(vec![1, 2, 3], sequences);
        host.close();
    }

    #[test]
    fn connect_runs_the_three_way_handshake_and_carries_ordered_data() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        let sent = sent_tcp(&pipe);
        assert_eq!(2, sent.len());
        assert_eq!(TCP_SYN, sent[0].flags);
        assert_eq!(1, sent[0].source_port);
        assert_eq!(LOCKDOWN_PORT, sent[0].destination_port);
        assert_eq!((0, 0), (sent[0].sequence, sent[0].acknowledgement));
        assert_eq!(TCP_ACK, sent[1].flags);
        assert_eq!((1, DEVICE_PORT_ISN + 1), (sent[1].sequence, sent[1].acknowledgement));

        connection.send(b"hello lockdown").unwrap();
        let data = sent_tcp(&pipe).pop().unwrap();
        assert_eq!(TCP_ACK, data.flags);
        assert_eq!(b"hello lockdown".to_vec(), data.payload);
        assert_eq!((1, DEVICE_PORT_ISN + 1), (data.sequence, data.acknowledgement));
        connection.send(b"more").unwrap();
        assert_eq!(15, sent_tcp(&pipe).pop().unwrap().sequence);

        pipe.script(device_tcp(
            LOCKDOWN_PORT,
            connection.source_port,
            DEVICE_PORT_ISN + 1,
            1,
            TCP_ACK,
            b"0123456789",
        ));
        assert_eq!(Some(b"0123".to_vec()), connection.recv(4, 2_000).unwrap());
        assert_eq!(Some(b"456789".to_vec()), connection.recv(100, 2_000).unwrap());
        assert_eq!(None, connection.recv(100, 20).unwrap());
        wait_until("the data ACK", || {
            sent_tcp(&pipe)
                .last()
                .is_some_and(|ack| ack.flags == TCP_ACK && ack.acknowledgement == DEVICE_PORT_ISN + 1 + 10)
        });
        host.close();
    }

    #[test]
    fn send_splits_data_into_payloads_of_at_most_16_kib() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        let payload: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
        connection.send(&payload).unwrap();
        let sent: Vec<SentTcp> = sent_tcp(&pipe).into_iter().filter(|s| !s.payload.is_empty()).collect();
        assert_eq!(
            vec![16_384, 16_384, 7_232],
            sent.iter().map(|s| s.payload.len()).collect::<Vec<_>>()
        );
        assert_eq!(
            vec![1, 1 + 16_384, 1 + 32_768],
            sent.iter().map(|s| s.sequence).collect::<Vec<_>>()
        );
        assert_eq!(payload, sent.iter().flat_map(|s| s.payload.clone()).collect::<Vec<_>>());
        connection.send(&[]).unwrap();
        host.close();
    }

    #[test]
    fn fin_from_the_peer_ends_the_stream_after_the_queued_data() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        pipe.script(device_tcp(
            LOCKDOWN_PORT,
            connection.source_port,
            DEVICE_PORT_ISN + 1,
            1,
            TCP_FIN | TCP_ACK,
            b"bye",
        ));
        assert_eq!(Some(b"bye".to_vec()), connection.recv(100, 2_000).unwrap());
        assert_eq!(Some(Vec::new()), connection.recv(100, 2_000).unwrap());
        assert!(connection.send(b"x").is_err());
        let last = sent_tcp(&pipe).pop().unwrap();
        assert_eq!(TCP_ACK, last.flags);
        assert_eq!(DEVICE_PORT_ISN + 1 + 3 + 1, last.acknowledgement);
        host.close();
    }

    #[test]
    fn rst_from_the_peer_is_reported_as_a_transport_failure() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        pipe.script(device_tcp(
            LOCKDOWN_PORT,
            connection.source_port,
            DEVICE_PORT_ISN + 1,
            1,
            TCP_RST,
            &[],
        ));
        let error = connection.recv(100, 2_000).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("USBMUX TCP connection was reset by the peer")
        );
        assert_eq!(None, failure_of(&host));
        host.close();
    }

    const CAP_CHUNK_BYTES: usize = 32 * 1024;

    fn script_device_data(pipe: &FakePipe, connection: &Iap2UsbMuxTcpConnection, offset: usize, payload: &[u8]) {
        pipe.script(device_tcp(
            LOCKDOWN_PORT,
            connection.source_port,
            DEVICE_PORT_ISN + 1 + offset as u32,
            1,
            TCP_ACK,
            payload,
        ));
    }

    fn fill_to_receive_cap(pipe: &FakePipe, connection: &Iap2UsbMuxTcpConnection) {
        for index in 0..MAX_RECEIVED_BYTES / CAP_CHUNK_BYTES {
            let payload: Vec<u8> = (0..CAP_CHUNK_BYTES).map(|i| ((index + i) % 251) as u8).collect();
            script_device_data(pipe, connection, index * CAP_CHUNK_BYTES, &payload);
        }
        wait_until("the cap to fill", || {
            connection.state.lock().received_bytes == MAX_RECEIVED_BYTES
        });
    }

    fn last_sent_from(pipe: &FakePipe, source_port: u16) -> SentTcp {
        sent_tcp(pipe)
            .into_iter()
            .rfind(|sent| sent.source_port == source_port)
            .unwrap()
    }

    #[test]
    fn a_stalled_reader_is_reset_at_the_receive_cap_while_other_connections_keep_working() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let stalled = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        let active = host.connect(LOCKDOWN_PORT, 2_000).unwrap();

        fill_to_receive_cap(&pipe, &stalled);
        let at_cap = DEVICE_PORT_ISN + 1 + MAX_RECEIVED_BYTES as u32;
        wait_until("every byte up to the cap to be acknowledged", || {
            let last = last_sent_from(&pipe, stalled.source_port);
            last.flags == TCP_ACK && last.acknowledgement == at_cap
        });
        assert!(!stalled.state.lock().closed);

        script_device_data(&pipe, &stalled, MAX_RECEIVED_BYTES, b"x");
        wait_until("the overflow reset", || {
            last_sent_from(&pipe, stalled.source_port).flags == TCP_RST | TCP_ACK
        });
        let reset = last_sent_from(&pipe, stalled.source_port);
        assert_eq!(at_cap, reset.acknowledgement);
        {
            let state = stalled.state.lock();
            assert!(state.received.is_empty());
            assert_eq!(0, state.received_bytes);
        }
        assert!(!host.state.lock().connections.contains_key(&stalled.source_port));
        let error = stalled.recv(100, 2_000).unwrap_err();
        assert!(error.to_string().contains("fell more than"), "{error}");
        assert!(stalled.send(b"x").is_err());

        script_device_data(&pipe, &active, 0, b"still here");
        assert_eq!(Some(b"still here".to_vec()), active.recv(100, 2_000).unwrap());
        active.send(b"reply").unwrap();
        assert_eq!(b"reply".to_vec(), last_sent_from(&pipe, active.source_port).payload);
        assert_eq!(None, failure_of(&host));
        host.close();
    }

    #[test]
    fn partial_reads_return_bytes_in_order_and_release_their_share_of_the_cap() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        fill_to_receive_cap(&pipe, &connection);

        let mut expected: Vec<u8> = (0..MAX_RECEIVED_BYTES / CAP_CHUNK_BYTES)
            .flat_map(|index| (0..CAP_CHUNK_BYTES).map(move |i| ((index + i) % 251) as u8))
            .collect();
        let mut received = connection.recv(1_000, 2_000).unwrap().unwrap();
        assert_eq!(1_000, received.len());
        assert_eq!(MAX_RECEIVED_BYTES - 1_000, connection.state.lock().received_bytes);

        let tail: Vec<u8> = (0..1_000).map(|i| (i % 7) as u8).collect();
        script_device_data(&pipe, &connection, MAX_RECEIVED_BYTES, &tail);
        wait_until("the tail to be queued", || {
            connection.state.lock().received_bytes == MAX_RECEIVED_BYTES
        });
        expected.extend_from_slice(&tail);
        while received.len() < expected.len() {
            received.extend(connection.recv(5_000, 2_000).unwrap().unwrap());
        }
        assert_eq!(expected, received);
        assert_eq!(0, connection.state.lock().received_bytes);
        assert_eq!(None, connection.recv(100, 20).unwrap());
        host.close();
    }

    #[test]
    fn connect_times_out_without_a_syn_ack_and_resets_the_attempt() {
        let pipe = FakePipe::new();
        pipe.script(version_reply());
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        match host.connect(LOCKDOWN_PORT, 50) {
            Err(UsbError::TimedOut(message)) => {
                assert_eq!("USBMUX TCP connection to port 62078 timed out", message)
            }
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
        let flags: Vec<u8> = sent_tcp(&pipe).iter().map(|sent| sent.flags).collect();
        assert_eq!(vec![TCP_SYN, TCP_RST | TCP_ACK], flags);
        assert!(host.state.lock().connections.is_empty());
        host.close();
    }

    #[test]
    fn connect_validates_its_arguments_and_allocates_distinct_source_ports() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        match host.connect(0, 1_000) {
            Err(UsbError::InvalidArgument(message)) => assert_eq!("destinationPort must be a valid TCP port", message),
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
        match host.connect(LOCKDOWN_PORT, 0) {
            Err(UsbError::InvalidArgument(message)) => assert_eq!("timeoutMillis must be positive", message),
            other => panic!("unexpected {:?}", other.map(|_| ())),
        }
        let first = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        let second = host.connect(49_152, 2_000).unwrap();
        assert_eq!(1, first.source_port);
        assert_eq!(2, second.source_port);
        assert_eq!(49_152, second.destination_port);
        first.close();
        let third = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        assert_eq!(3, third.source_port);
        host.close();
    }

    #[test]
    fn closing_a_connection_sends_fin_once_and_forgets_it() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        connection.close();
        connection.close();
        let fins = sent_tcp(&pipe)
            .iter()
            .filter(|sent| sent.flags == TCP_FIN | TCP_ACK)
            .count();
        assert_eq!(1, fins);
        assert!(host.state.lock().connections.is_empty());
        assert_eq!(Some(Vec::new()), connection.recv(10, 10).unwrap());
        assert!(connection.send(b"x").is_err());
        host.close();
    }

    #[test]
    fn recv_validates_its_arguments() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        assert_eq!(io::ErrorKind::InvalidInput, connection.recv(0, 10).unwrap_err().kind());
        assert_eq!(io::ErrorKind::InvalidInput, connection.recv(10, 0).unwrap_err().kind());
        host.close();
    }

    #[test]
    fn host_close_unblocks_a_pending_recv_and_closes_the_pipe() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        let blocked = connection.clone();
        let receiver = std::thread::spawn(move || {
            let started = Instant::now();
            (blocked.recv(1024, 30_000), started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        host.close();
        let close_elapsed = started.elapsed();
        let (outcome, receive_elapsed) = receiver.join().unwrap();
        assert!(
            close_elapsed < Duration::from_millis(1_100),
            "close took {close_elapsed:?}"
        );
        assert!(
            receive_elapsed < Duration::from_secs(5),
            "recv took {receive_elapsed:?}"
        );
        assert_eq!(Some(Vec::new()), outcome.unwrap());
        assert!(pipe.state.lock().closed);
        assert!(connection.send(b"x").is_err());
        assert!(matches!(
            host.connect(LOCKDOWN_PORT, 100),
            Err(UsbError::DeviceUnavailable(message)) if message == "USBMUX host is closed"
        ));
        host.close();
    }

    #[test]
    fn host_close_waits_for_a_stuck_reader_only_for_the_read_timeout_plus_the_join_margin() {
        let pipe = FakePipe::build(true);
        pipe.play_device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 300, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        let blocked = connection.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = finished.clone();
        let receiver = std::thread::spawn(move || {
            let outcome = blocked.recv(1024, 30_000);
            flag.store(true, Ordering::SeqCst);
            outcome
        });
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        host.close();
        let elapsed = started.elapsed();
        assert!(
            elapsed <= Duration::from_millis(300 + CLOSE_JOIN_MARGIN_MILLIS + 400),
            "close took {elapsed:?}"
        );
        let outcome = receiver.join().unwrap();
        assert!(finished.load(Ordering::SeqCst));
        assert_eq!(Some(Vec::new()), outcome.unwrap());
    }

    #[test]
    fn a_failed_pipe_write_fails_the_host_and_every_connection() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connection = host.connect(LOCKDOWN_PORT, 2_000).unwrap();
        pipe.state.lock().closed = true;
        let error = connection.send(b"data").unwrap_err();
        assert_eq!(io::ErrorKind::NotConnected, error.kind());
        assert!(matches!(
            host.connect(LOCKDOWN_PORT, 100),
            Err(UsbError::DeviceUnavailable(message)) if message == "pipe closed"
        ));
        assert!(connection.recv(10, 10).is_err());
    }

    #[test]
    fn the_host_is_a_device_connector() {
        let pipe = FakePipe::device();
        let host = Iap2UsbMuxHost::open(pipe.clone(), 1000, no_diag()).unwrap();
        let connector: Arc<dyn DeviceConnector> = host.clone();
        let stream = connector.connect(LOCKDOWN_PORT, 2_000).unwrap();
        stream.send(b"ping").unwrap();
        assert_eq!(b"ping".to_vec(), sent_tcp(&pipe).pop().unwrap().payload);
        stream.close();
        connector.close();
        assert!(host.state.lock().closed);
    }
}
