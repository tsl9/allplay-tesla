// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use cars_core::bytes::{ascii_bytes, to_hex_string};
use cars_core::net::{TcpConn, TcpListen, accept_from};
use cars_crypto::hkdf_sha512;
use cars_plist::{Dict, Value, bplist, dict};
use parking_lot::ReentrantMutexGuard;

use super::{
    AirPlaySession, PLIST_CONTENT_TYPE, READ_CHUNK_BYTES, SessionHandle, delivery_text, headers_text, status,
    value_text,
};
use crate::AirPlayError;
use crate::control_cipher::ControlCipher;
use crate::rtsp::RtspMessage;

const EVENTS_SALT: &[u8] = b"Events-Salt";
const EVENTS_WRITE_KEY_INFO: &[u8] = b"Events-Write-Encryption-Key";
const EVENTS_READ_KEY_INFO: &[u8] = b"Events-Read-Encryption-Key";

/// Guarded by the session's event write lock, which a writer holds across its socket write so the cipher's
/// nonces leave in order. The RefCell is never borrowed across that write or a callback.
#[derive(Default)]
pub(super) struct EventState {
    pub(super) socket: Option<Arc<dyn TcpConn>>,
    pub(super) cipher: Option<ControlCipher>,
    pub(super) cseq: u32,
    // Latest display command only. Responses to touch/night mode must not confirm it.
    pub(super) area_request: Option<(u32, usize, Option<u16>)>,
    pub(super) pending_night_mode: Option<bool>,
}

pub(super) type EventGuard<'a> = ReentrantMutexGuard<'a, RefCell<EventState>>;

/// A failed write closes the session, but only through finish_event_send once the event guard is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EventSend {
    Sent,
    Unavailable,
    Failed,
}

impl AirPlaySession {
    pub(super) fn finish_event_send(&self, sent: EventSend) -> bool {
        if sent == EventSend::Failed {
            self.close();
        }
        sent == EventSend::Sent
    }

    pub(super) fn send_command_locked(&self, guard: &EventGuard<'_>, command: &Dict, extra_headers: &str) -> EventSend {
        if self.closed.load(Ordering::Acquire) {
            return EventSend::Unavailable;
        }
        let (socket, cseq) = {
            let mut state = guard.borrow_mut();
            let Some(socket) = state.socket.clone() else {
                return EventSend::Unavailable;
            };
            if state.cipher.is_none() {
                return EventSend::Unavailable;
            }
            state.cseq = state.cseq.wrapping_add(1);
            (socket, state.cseq)
        };
        let body = match bplist::encode(&Value::Dict(command.clone())) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!("airplay event command encode failed: {error}");
                return EventSend::Unavailable;
            }
        };
        let head = format!(
            "POST /command RTSP/1.0\r\n{extra_headers}Content-Type: {PLIST_CONTENT_TYPE}\r\nContent-Length: {}\r\nCSeq: {cseq}\r\n\r\n",
            body.len()
        );
        self.trace(|| format!("airplay event tx headers={head} bodyHex={}", to_hex_string(&body)));
        let mut plaintext = ascii_bytes(&head);
        plaintext.extend_from_slice(&body);
        let encrypted = guard
            .borrow_mut()
            .cipher
            .as_mut()
            .map(|cipher| cipher.encrypt(&plaintext));
        let result = match encrypted {
            Some(bytes) => socket.write_all(&bytes),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "event cipher closed",
            )),
        };
        match result {
            Ok(()) => EventSend::Sent,
            Err(error) => {
                if !self.closed.load(Ordering::Acquire) {
                    tracing::warn!(
                        "airplay event command failed type={}: {error}",
                        command.get("type").map_or("null".to_owned(), value_text)
                    );
                }
                EventSend::Failed
            }
        }
    }

    pub(super) fn send_pending_night_mode_locked(&self, guard: &EventGuard<'_>) -> EventSend {
        let Some(night) = guard.borrow().pending_night_mode else {
            return EventSend::Sent;
        };
        let sent = self.send_command_locked(
            guard,
            &dict! { "type" => "setNightMode", "params" => dict! { "nightMode" => night } },
            "",
        );
        if sent == EventSend::Sent {
            guard.borrow_mut().pending_night_mode = None;
        }
        sent
    }

    pub(super) fn open_event(&self) -> Result<u16, AirPlayError> {
        // Bind only to the local endpoint selected by this RTSP session.
        let local = self.local_address.ok_or_else(|| {
            AirPlayError::Io(std::io::Error::other("control local address unknown"))
        })?;
        let server: Arc<dyn TcpListen> = Arc::from(self.net.tcp_listen(local.socket_addr(7011))?);
        let port = server.local_addr()?.port();
        {
            let mut current = self.event_server.lock();
            if self.closed.load(Ordering::Acquire) {
                return Err(AirPlayError::Closed("session closed".into()));
            }
            if current.is_some() {
                return Err(AirPlayError::IllegalState("event listener is already open".into()));
            }
            *current = Some(server.clone());
        }
        if let Some(session) = self.arc() {
            self.spawn("airplay-event-accept", move || session.accept_event(server));
        }
        Ok(port)
    }

    fn accept_event(self: Arc<Self>, server: Arc<dyn TcpListen>) {
        if let Err(error) = self.accept_and_read_event(server.as_ref())
            && !self.closed.load(Ordering::Acquire)
        {
            tracing::error!("airplay event accept failed: {error}");
            self.close();
        }
    }

    /// The caller shuts down a socket that cannot be installed.
    pub(super) fn install_event_conn(&self, socket: &Arc<dyn TcpConn>) -> bool {
        let mut current = self.event_conn.lock();
        if self.closed.load(Ordering::Acquire) || current.is_some() {
            return false;
        }
        *current = Some(socket.clone());
        true
    }

    fn accept_and_read_event(self: &Arc<Self>, server: &dyn TcpListen) -> Result<(), AirPlayError> {
        let expected = self
            .peer_address
            .map(|address| address.address())
            .ok_or_else(|| AirPlayError::Io(std::io::Error::other("control peer unknown")))?;
        let socket = accept_from(server, expected, &self.closed, &|_| {
            self.debug_log("airplay event rejected sender outside the control session", true);
        })?;
        socket.set_linger_zero()?;
        socket.set_nodelay(true)?;
        let remote = socket
            .peer_addr()
            .map_or("null".to_owned(), |address| format!("/{address}"));
        self.debug_log(
            &format!("airplay event connection accepted from {remote} noDelay=true"),
            true,
        );
        let socket: Arc<dyn TcpConn> = Arc::from(socket);
        if !self.install_event_conn(&socket) {
            socket.shutdown();
            return Ok(());
        }
        let Some(shared) = self.pairing.lock().verify.shared().copied() else {
            tracing::error!("airplay event rejected: pair-verify shared secret unavailable");
            socket.shutdown();
            self.close();
            return Ok(());
        };
        let write_key = hkdf_sha512(&shared, EVENTS_SALT, EVENTS_WRITE_KEY_INFO, 32);
        let read_key = hkdf_sha512(&shared, EVENTS_SALT, EVENTS_READ_KEY_INFO, 32);
        let flushed = {
            let guard = self.event.lock();
            if self.closed.load(Ordering::Acquire) {
                None
            } else {
                let night = {
                    let mut state = guard.borrow_mut();
                    state.socket = Some(socket.clone());
                    state.cipher = Some(ControlCipher::new(read_key, write_key));
                    state.pending_night_mode
                };
                Some((night, self.send_pending_night_mode_locked(&guard)))
            }
        };
        let Some((night, sent)) = flushed else {
            socket.shutdown();
            return Ok(());
        };
        if let Some(night) = night {
            self.debug_log(
                &format!(
                    "airplay queued night mode {} sent={} as the event channel opened",
                    if night { "dark" } else { "light" },
                    sent == EventSend::Sent
                ),
                true,
            );
        }
        self.finish_event_send(sent);
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let video_delivery = self.video_playback_availability.set_event_ready(true);
        self.debug_log(
            &format!(
                "airplay video event ready availability={}",
                delivery_text(video_delivery)
            ),
            true,
        );
        self.reapply_cluster_content();
        self.run_event_read(&socket);
        Ok(())
    }

    fn run_event_read(&self, socket: &Arc<dyn TcpConn>) {
        let mut encrypted = Vec::new();
        let mut plaintext = Vec::new();
        let mut buffer = vec![0u8; READ_CHUNK_BYTES];
        'read: while !self.closed.load(Ordering::Acquire) {
            let count = match socket.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) => {
                    if !self.closed.load(Ordering::Acquire) {
                        tracing::error!("airplay event read failed: {error}");
                    }
                    break;
                }
            };
            encrypted.extend_from_slice(&buffer[..count]);
            let decrypted = {
                let guard = self.event.lock();
                let mut state = guard.borrow_mut();
                if !is_current(&state, socket) {
                    break;
                }
                let Some(cipher) = state.cipher.as_mut() else {
                    break;
                };
                cipher.decrypt(&encrypted)
            };
            let decrypted = match decrypted {
                Ok(decrypted) => decrypted,
                Err(error) => {
                    tracing::error!("airplay event decrypt failed encrypted={}: {error}", encrypted.len());
                    break;
                }
            };
            encrypted = decrypted.rest;
            plaintext.extend_from_slice(&decrypted.data);
            let parsed = match RtspMessage::parse_messages(&plaintext) {
                Ok(parsed) => parsed,
                Err(error) => {
                    if !self.closed.load(Ordering::Acquire) {
                        tracing::error!("airplay event read failed: {error}");
                    }
                    break;
                }
            };
            plaintext = parsed.rest;
            for message in parsed.messages {
                if message.method.starts_with("RTSP/") || message.method.starts_with("HTTP/") {
                    if let Some(seq) = message.headers.get("cseq").and_then(|v| v.parse::<u32>().ok()) {
                        let guard = self.event.lock();
                        let mut state = guard.borrow_mut();
                        if let Some((pending, index, status)) = &mut state.area_request
                            && *pending == seq && status.is_none()
                        {
                            *status = message.path.parse::<u16>().ok();
                            tracing::info!("CarPlay updateViewArea seq={seq} index={index} reply={status:?}");
                        }
                    }
                    if message.path != "200" {
                        tracing::warn!(
                            "airplay event command refused status={} cseq={}",
                            message.path,
                            message.headers.get("cseq").unwrap_or("-")
                        );
                    }
                    continue;
                }
                self.debug_log(
                    &format!(
                        "airplay event rx {} {} cseq={} body={}",
                        message.method,
                        message.path,
                        message.headers.get("cseq").unwrap_or("-"),
                        message.body.len()
                    ),
                    true,
                );
                let response = RtspMessage::build_response(&message, &status(200));
                self.trace(|| {
                    format!(
                        "airplay event rx headers={} bodyHex={}",
                        headers_text(&message.headers),
                        to_hex_string(&message.body)
                    )
                });
                self.trace(|| format!("airplay event tx wireHex={}", to_hex_string(&response)));
                let guard = self.event.lock();
                let bytes = {
                    let mut state = guard.borrow_mut();
                    if is_current(&state, socket) {
                        state.cipher.as_mut().map(|cipher| cipher.encrypt(&response))
                    } else {
                        None
                    }
                };
                let Some(bytes) = bytes else {
                    break 'read;
                };
                if let Err(error) = socket.write_all(&bytes) {
                    if !self.closed.load(Ordering::Acquire) {
                        tracing::error!("airplay event read failed: {error}");
                    }
                    break 'read;
                }
            }
        }
        socket.shutdown();
        let current = {
            let mut conn = self.event_conn.lock();
            let current = conn.as_ref().is_some_and(|current| Arc::ptr_eq(current, socket));
            if current {
                *conn = None;
            }
            current
        };
        if !current && !self.closed.load(Ordering::Acquire) {
            return;
        }
        self.debug_log("airplay event connection closed", true);
        self.video_playback_availability.set_event_ready(false);
        {
            let guard = self.event.lock();
            let mut state = guard.borrow_mut();
            if is_current(&state, socket) {
                state.socket = None;
                state.cipher = None;
            }
        }
        if !self.closed.load(Ordering::Acquire) {
            self.close();
        }
    }
}

fn is_current(state: &EventState, socket: &Arc<dyn TcpConn>) -> bool {
    state
        .socket
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, socket))
}
