// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayIapTunnelStream.kt).

use std::collections::VecDeque;
use std::io::{Error, ErrorKind};
use std::sync::{Arc, Weak};
use std::time::Duration;

use cars_core::time::{deadline_after_millis, nano_time};
use cars_core::{Closeable, DuplexStream};
use parking_lot::{Condvar, Mutex};

use crate::AirPlayError;
use crate::iap_tunnel::{IapTunnel, Listener};
use crate::session::{Session, SessionHandle};

const MAX_PENDING_BYTES: usize = 1_048_576;
const PEER_CONNECT_TIMEOUT_MILLIS: u64 = 15_000;
const EVENT_READY_TIMEOUT_MILLIS: u64 = 10_000;
const WAIT_POLL_MILLIS: u64 = 100;

pub type IapSendCommand = Arc<dyn Fn(&[u8], u64) -> bool + Send + Sync>;

#[derive(Default)]
struct State {
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    closed: bool,
    terminal_failure: Option<String>,
    close_location: Option<String>,
}

/// Holds the session weakly, as the send closure does: the session's media engine owns this stream.
struct Inner {
    session: Weak<dyn SessionHandle>,
    tunnel: IapTunnel,
    send_command: IapSendCommand,
    state: Mutex<State>,
    changed: Condvar,
}

/// Full-duplex adapter for the CarPlay iAP2 DataStream: inbound bytes come from [`IapTunnel`], outbound bytes go
/// over the encrypted AirPlay event channel as `iAPSendMessage` commands.
pub struct AirPlayIapTunnelStream {
    inner: Arc<Inner>,
}

impl AirPlayIapTunnelStream {
    pub fn new(session: &Session, tunnel: IapTunnel) -> Self {
        let sender = Arc::downgrade(session);
        Self::with_send_command(
            session,
            tunnel,
            Arc::new(move |data, timeout_millis| {
                sender
                    .upgrade()
                    .is_some_and(|session| session.send_iap_message(data, timeout_millis))
            }),
        )
    }

    pub fn with_send_command(session: &Session, tunnel: IapTunnel, send_command: IapSendCommand) -> Self {
        Self {
            inner: Arc::new(Inner {
                session: Arc::downgrade(session),
                tunnel,
                send_command,
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
            }),
        }
    }

    pub fn listen(&self) -> std::io::Result<u16> {
        self.inner.tunnel.listen(Arc::new(TunnelListener {
            inner: Arc::downgrade(&self.inner),
        }))
    }

    pub fn close(&self) {
        {
            let mut state = self.inner.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            state.close_location = Some(close_caller());
            self.inner.changed.notify_all();
        }
        self.inner.tunnel.close();
    }
}

impl Closeable for AirPlayIapTunnelStream {
    fn close(&self) {
        AirPlayIapTunnelStream::close(self);
    }
}

impl DuplexStream for AirPlayIapTunnelStream {
    fn send(&self, data: &[u8]) -> std::io::Result<()> {
        self.inner.check_usable()?;
        if !self.inner.tunnel.await_peer_connection(PEER_CONNECT_TIMEOUT_MILLIS) {
            return Err(Error::other("CarPlay iAP tunnel peer did not connect"));
        }
        self.inner.check_usable()?;
        if !(self.inner.send_command)(data, EVENT_READY_TIMEOUT_MILLIS) {
            return Err(Error::other("AirPlay event channel rejected an iAP message"));
        }
        Ok(())
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>> {
        if max_bytes == 0 {
            return Err(Error::new(ErrorKind::InvalidInput, "maxBytes must be positive"));
        }
        let deadline = deadline_after_millis(timeout_millis);
        let mut state = self.inner.state.lock();
        loop {
            if let Some(chunk) = take_pending(&mut state, max_bytes) {
                return Ok(Some(chunk));
            }
            terminal_failure(&state)?;
            if state.closed {
                return Ok(Some(Vec::new()));
            }
            let remaining = deadline.saturating_sub(nano_time());
            if remaining == 0 {
                return Ok(None);
            }
            let wait = Duration::from_nanos(remaining).min(Duration::from_millis(WAIT_POLL_MILLIS));
            self.inner.changed.wait_for(&mut state, wait);
        }
    }

    fn close(&self) {
        AirPlayIapTunnelStream::close(self);
    }
}

impl Inner {
    fn trace(&self, message: &str) {
        if let Some(session) = self.session.upgrade() {
            session.log_trace(message);
        }
    }

    fn check_usable(&self) -> std::io::Result<()> {
        let state = self.state.lock();
        terminal_failure(&state)?;
        if state.closed {
            let mut message = String::from("AirPlay iAP tunnel is closed");
            if let Some(location) = &state.close_location {
                message.push_str("; requested by ");
                message.push_str(location);
            }
            return Err(Error::other(message));
        }
        Ok(())
    }

    fn offer(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        if state.closed || state.terminal_failure.is_some() {
            return;
        }
        if state.pending_bytes + bytes.len() > MAX_PENDING_BYTES {
            state.terminal_failure = Some("IOException: AirPlay iAP tunnel pending-data limit exceeded".to_owned());
            self.changed.notify_all();
            self.tunnel.close();
            return;
        }
        state.pending_bytes += bytes.len();
        state.pending.push_back(bytes);
        self.changed.notify_all();
    }

    fn mark_failed(&self, cause: Option<&AirPlayError>) -> bool {
        let mut state = self.state.lock();
        if state.closed || state.terminal_failure.is_some() {
            return false;
        }
        state.terminal_failure = Some(match cause {
            Some(cause) => format!("{}: {cause}", error_kind(cause)),
            None => "IOException: AirPlay iAP tunnel terminated".to_owned(),
        });
        self.changed.notify_all();
        true
    }
}

struct TunnelListener {
    inner: Weak<Inner>,
}

impl Listener for TunnelListener {
    fn on_open(&self, remote_address: Option<String>) {
        if let Some(inner) = self.inner.upgrade() {
            inner.trace(&format!(
                "AirPlay iAP tunnel connected remote={}",
                remote_address.as_deref().unwrap_or("unknown")
            ));
        }
    }

    fn on_iap(&self, bytes: Vec<u8>) {
        if let Some(inner) = self.inner.upgrade() {
            inner.offer(bytes);
        }
    }

    fn on_debug(&self, message: String) {
        if let Some(inner) = self.inner.upgrade() {
            inner.trace(&message);
        }
    }

    fn on_closed(&self, cause: Option<AirPlayError>) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let (kind, detail) = match &cause {
            Some(cause) => (error_kind(cause), cause.to_string()),
            None => ("peer EOF", "no detail".to_owned()),
        };
        inner.trace(&format!("AirPlay iAP tunnel closed cause={kind}: {detail}"));
        if inner.mark_failed(cause.as_ref())
            && let Some(session) = inner.session.upgrade()
        {
            session.close();
        }
    }
}

fn terminal_failure(state: &State) -> std::io::Result<()> {
    match &state.terminal_failure {
        Some(failure) => Err(Error::other(format!("AirPlay iAP tunnel failed: {failure}"))),
        None => Ok(()),
    }
}

fn take_pending(state: &mut State, max_bytes: usize) -> Option<Vec<u8>> {
    let mut chunk = state.pending.pop_front()?;
    state.pending_bytes -= chunk.len();
    if chunk.len() <= max_bytes {
        return Some(chunk);
    }
    let tail = chunk.split_off(max_bytes);
    state.pending_bytes += tail.len();
    state.pending.push_front(tail);
    Some(chunk)
}

fn close_caller() -> String {
    format!("thread {}", std::thread::current().name().unwrap_or("unnamed"))
}

fn error_kind(error: &AirPlayError) -> &'static str {
    match error {
        AirPlayError::Protocol(_) => "ProtocolException",
        AirPlayError::Pairing(_) | AirPlayError::Authentication(_) => "SecurityException",
        AirPlayError::Closed(_) => "ClosedException",
        AirPlayError::TimedOut(_) => "SocketTimeoutException",
        AirPlayError::InvalidArgument(_) => "IllegalArgumentException",
        AirPlayError::IllegalState(_) => "IllegalStateException",
        AirPlayError::Crypto(_) => "GeneralSecurityException",
        AirPlayError::Plist(_) => "PlistException",
        AirPlayError::Mfi(_) => "MfiException",
        AirPlayError::Io(_) => "IOException",
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::sync::atomic::{AtomicBool, Ordering};

    use cars_core::net::{NetStack, OsNetStack};
    use cars_plist::Dict;

    use super::*;
    use crate::SessionId;
    use crate::session::SessionHandle;

    #[derive(Default)]
    struct FakeSession {
        closed: AtomicBool,
    }

    impl SessionHandle for FakeSession {
        fn id(&self) -> SessionId {
            SessionId(1)
        }
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::Acquire)
        }
        fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }
        fn net(&self) -> Arc<dyn NetStack> {
            OsNetStack::shared()
        }
        fn remote_address(&self) -> Option<IpAddr> {
            None
        }
        fn local_address(&self) -> Option<IpAddr> {
            None
        }
        fn shared_secret(&self) -> Option<Vec<u8>> {
            None
        }
        fn video_in_car(&self) -> bool {
            false
        }
        fn synced_ntp(&self) -> u64 {
            0
        }
        fn send_command(&self, _command: &Dict) -> bool {
            false
        }
        fn send_iap_message(&self, _data: &[u8], _timeout_millis: u64) -> bool {
            false
        }
        fn video_frame_rendered(&self) {}
        fn log_debug(&self, _message: &str) {}
        fn log_trace(&self, _message: &str) {}
    }

    fn ipv6_loopback_available() -> bool {
        std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok()
    }

    #[test]
    fn input_connection_close_keeps_event_channel_available_for_outbound_iap() {
        let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let session: Session = Arc::new(FakeSession::default());
        let recorder = sent.clone();
        let bridge = AirPlayIapTunnelStream::with_send_command(
            &session,
            IapTunnel::new(vec![0; 32], IpAddr::V4(Ipv4Addr::LOCALHOST), OsNetStack::shared()),
            Arc::new(move |data, _| {
                recorder.lock().push(data.to_vec());
                true
            }),
        );

        let port = bridge.listen().unwrap();
        drop(std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap());

        let payload = [1u8, 2, 3];
        bridge.send(&payload).unwrap();

        assert_eq!(sent.lock().len(), 1);
        assert_eq!(sent.lock()[0], payload);
        bridge.close();
        session.close();
    }

    #[test]
    fn ipv6_listener_accepts_ipv6_loopback() {
        if !ipv6_loopback_available() {
            return;
        }
        let session: Session = Arc::new(FakeSession::default());
        let bridge = AirPlayIapTunnelStream::with_send_command(
            &session,
            IapTunnel::with_bind_address(
                vec![0; 32],
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                OsNetStack::shared(),
            ),
            Arc::new(|_, _| true),
        );

        let port = bridge.listen().unwrap();
        drop(std::net::TcpStream::connect(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)).unwrap());
        bridge.close();
    }

    fn bare_bridge() -> AirPlayIapTunnelStream {
        let session: Session = Arc::new(FakeSession::default());
        AirPlayIapTunnelStream::with_send_command(
            &session,
            IapTunnel::new(vec![0; 32], IpAddr::V4(Ipv4Addr::LOCALHOST), OsNetStack::shared()),
            Arc::new(|_, _| true),
        )
    }

    #[test]
    fn recv_splits_chunks_and_reports_close_as_end_of_stream() {
        let bridge = bare_bridge();
        bridge.inner.offer(vec![1, 2, 3, 4, 5]);
        assert_eq!(bridge.recv(2, 0).unwrap(), Some(vec![1, 2]));
        assert_eq!(bridge.recv(10, 0).unwrap(), Some(vec![3, 4, 5]));
        assert_eq!(bridge.recv(10, 0).unwrap(), None);
        bridge.close();
        assert_eq!(bridge.recv(10, 1_000).unwrap(), Some(Vec::new()));
        let error = bridge.send(&[1]).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("AirPlay iAP tunnel is closed; requested by"),
            "{error}"
        );
        assert_eq!(bridge.recv(0, 0).unwrap_err().kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn pending_limit_is_a_terminal_failure() {
        let bridge = bare_bridge();
        bridge.inner.offer(vec![0; MAX_PENDING_BYTES]);
        bridge.inner.offer(vec![0]);
        assert_eq!(
            bridge.recv(MAX_PENDING_BYTES, 0).unwrap().unwrap().len(),
            MAX_PENDING_BYTES
        );
        let error = bridge.recv(1, 0).unwrap_err();
        assert_eq!(
            error.to_string(),
            "AirPlay iAP tunnel failed: IOException: AirPlay iAP tunnel pending-data limit exceeded"
        );
        assert!(bridge.send(&[1]).is_err());
    }

    #[test]
    fn tunnel_closed_by_the_peer_closes_the_session_once() {
        let fake = Arc::new(FakeSession::default());
        let session: Session = fake.clone();
        let bridge = AirPlayIapTunnelStream::with_send_command(
            &session,
            IapTunnel::new(vec![0; 32], IpAddr::V4(Ipv4Addr::LOCALHOST), OsNetStack::shared()),
            Arc::new(|_, _| true),
        );
        let listener = TunnelListener {
            inner: Arc::downgrade(&bridge.inner),
        };
        listener.on_closed(None);
        assert!(fake.is_closed());
        assert!(!bridge.inner.mark_failed(None));
        let error = bridge.recv(1, 0).unwrap_err();
        assert_eq!(
            error.to_string(),
            "AirPlay iAP tunnel failed: IOException: AirPlay iAP tunnel terminated"
        );
    }

    #[test]
    fn a_blocked_recv_wakes_on_close() {
        let bridge = Arc::new(bare_bridge());
        let reader = bridge.clone();
        let handle = std::thread::spawn(move || reader.recv(10, 30_000));
        std::thread::sleep(Duration::from_millis(50));
        bridge.close();
        assert_eq!(handle.join().unwrap().unwrap(), Some(Vec::new()));
    }
}
