// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt).

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cars_airplay::AirPlayError;
use cars_airplay::control_cipher::ControlCipher;
use cars_airplay::rtsp::{HeaderMap, Request, Response, RtspMessage};
use cars_core::net::TcpConn;
use cars_plist::{Dict, Value};

use super::{decode_dict, protocol, request_deadline, run_tcp_until};

const POLL_MILLIS: u64 = 100;
const READ_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspReply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl RtspReply {
    pub(super) fn ok(self) -> Result<Self, AirPlayError> {
        if (200..300).contains(&self.status) {
            Ok(self)
        } else {
            Err(protocol(format!("RTSP returned status {}", self.status)))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventCommand {
    pub command_type: String,
    pub body: Dict,
}

impl EventCommand {
    pub fn iap_message(&self) -> Option<&[u8]> {
        if self.command_type != "iAPSendMessage" {
            return None;
        }
        self.body.get("params")?.as_dict()?.get("data")?.as_data()
    }
}

pub(super) struct RtspChannel {
    conn: Arc<dyn TcpConn>,
    cipher: Option<ControlCipher>,
    encrypted: Vec<u8>,
    plaintext: Vec<u8>,
    received: VecDeque<Request>,
    cseq: u32,
    closed: bool,
}

impl RtspChannel {
    pub(super) fn new(conn: Box<dyn TcpConn>) -> Result<Self, AirPlayError> {
        if let Err(error) = conn
            .set_nodelay(true)
            .and_then(|()| conn.set_read_timeout_millis(Some(POLL_MILLIS)))
        {
            conn.shutdown();
            return Err(error.into());
        }
        Ok(Self {
            conn: Arc::from(conn),
            cipher: None,
            encrypted: Vec::new(),
            plaintext: Vec::new(),
            received: VecDeque::new(),
            cseq: 0,
            closed: false,
        })
    }

    pub(super) fn enable_encryption(&mut self, read: Vec<u8>, write: Vec<u8>) -> Result<(), AirPlayError> {
        if self.cipher.is_some() || !self.plaintext.is_empty() || !self.received.is_empty() {
            self.close();
            return Err(protocol("Cannot switch RTSP framing with pending plaintext"));
        }
        self.cipher = Some(ControlCipher::new(read, write));
        Ok(())
    }

    pub(super) fn addresses(&self) -> Result<(SocketAddr, SocketAddr), AirPlayError> {
        Ok((self.conn.local_addr()?, self.conn.peer_addr()?))
    }

    pub(super) fn ensure_open(&self) -> Result<(), AirPlayError> {
        if self.closed {
            Err(AirPlayError::Closed("Control channel is closed".into()))
        } else {
            Ok(())
        }
    }

    pub(super) fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
        deadline: Instant,
    ) -> Result<RtspReply, AirPlayError> {
        self.ensure_open()?;
        self.cseq = self.cseq.wrapping_add(1);
        let cseq = self.cseq.to_string();
        let mut wire = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in headers.iter() {
            if !name.eq_ignore_ascii_case("CSeq") && !name.eq_ignore_ascii_case("Content-Length") {
                wire.push_str(&format!("{name}: {value}\r\n"));
            }
        }
        wire.push_str("\r\n");
        let mut wire = wire.into_bytes();
        wire.extend_from_slice(body);
        let conn = self.conn.clone();
        run_tcp_until(conn.as_ref(), deadline, || {
            self.write(&wire)?;
            self.read_reply(&cseq, deadline)
        })
    }

    fn read_reply(&mut self, cseq: &str, deadline: Instant) -> Result<RtspReply, AirPlayError> {
        loop {
            if let Some(message) = self.poll_message()? {
                // The RTSP parser splits the start line into three fields for both message forms.
                if message.method != "RTSP/1.0" || message.headers.get("cseq") != Some(cseq) {
                    return Err(protocol("Unexpected RTSP response or CSeq"));
                }
                let status = message.path.parse().map_err(|_| protocol("Invalid RTSP status"))?;
                return Ok(RtspReply {
                    status,
                    headers: message.headers,
                    body: message.body,
                });
            }
            if Instant::now() >= deadline {
                return Err(AirPlayError::TimedOut("Timed out waiting for an RTSP response".into()));
            }
        }
    }

    fn poll_message(&mut self) -> Result<Option<Request>, AirPlayError> {
        if let Some(message) = self.received.pop_front() {
            return Ok(Some(message));
        }
        let mut buffer = [0; READ_BYTES];
        let size = match self.conn.read(&mut buffer) {
            Ok(0) => return Err(AirPlayError::Closed("RTSP peer closed the connection".into())),
            Ok(size) => size,
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let bytes = buffer.get(..size).ok_or_else(|| protocol("Invalid RTSP read size"))?;
        if let Some(cipher) = self.cipher.as_mut() {
            self.encrypted.extend_from_slice(bytes);
            let decrypted = cipher.decrypt(&self.encrypted)?;
            self.encrypted = decrypted.rest;
            self.plaintext.extend_from_slice(&decrypted.data);
        } else {
            self.plaintext.extend_from_slice(bytes);
        }
        let parsed = RtspMessage::parse_messages(&self.plaintext)?;
        self.plaintext = parsed.rest;
        self.received.extend(parsed.messages);
        Ok(self.received.pop_front())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), AirPlayError> {
        if let Some(cipher) = self.cipher.as_mut() {
            self.conn.write_all(&cipher.encrypt(bytes))?;
        } else {
            self.conn.write_all(bytes)?;
        }
        Ok(())
    }

    pub(super) fn close(&mut self) {
        self.closed = true;
        self.conn.shutdown();
    }
}

impl Drop for RtspChannel {
    fn drop(&mut self) {
        self.close();
    }
}

pub(super) struct EventChannel {
    conn: Arc<dyn TcpConn>,
    queue: Receiver<Result<EventCommand, AirPlayError>>,
    worker: Option<JoinHandle<()>>,
}

impl EventChannel {
    pub(super) fn start(conn: Box<dyn TcpConn>, read: Vec<u8>, write: Vec<u8>) -> Result<Self, AirPlayError> {
        let mut channel = RtspChannel::new(conn)?;
        channel.enable_encryption(read, write)?;
        let conn = channel.conn.clone();
        let (send, queue) = mpsc::channel();
        let worker = thread::Builder::new().name("fake-phone-events".into()).spawn(move || {
            loop {
                match next_event(&mut channel) {
                    Ok(Some(command)) => {
                        if send.send(Ok(command)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = send.send(Err(error));
                        break;
                    }
                }
            }
        })?;
        Ok(Self {
            conn,
            queue,
            worker: Some(worker),
        })
    }

    pub(super) fn recv(&self, timeout: Duration) -> Result<Option<EventCommand>, AirPlayError> {
        match self.queue.recv_timeout(timeout) {
            Ok(command) => command.map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(AirPlayError::Closed("Event channel is closed".into())),
        }
    }
}

impl Drop for EventChannel {
    fn drop(&mut self) {
        self.conn.shutdown();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn next_event(channel: &mut RtspChannel) -> Result<Option<EventCommand>, AirPlayError> {
    let Some(request) = channel.poll_message()? else {
        return Ok(None);
    };
    if request.method.starts_with("RTSP/") || request.method.starts_with("HTTP/") {
        return Ok(None);
    }
    let conn = channel.conn.clone();
    run_tcp_until(conn.as_ref(), request_deadline(), || {
        channel.write(&RtspMessage::build_response(&request, &Response::default()))
    })?;
    if request.method != "POST" || !request.path.ends_with("/command") {
        return Ok(None);
    }
    let body = decode_dict(request.body)?;
    let command_type = body
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol("Event command has no type"))?;
    Ok(Some(EventCommand {
        command_type: command_type.to_owned(),
        body,
    }))
}
