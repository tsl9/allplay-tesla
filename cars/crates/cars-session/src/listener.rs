// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/AirPlayListener.kt).

use std::sync::{Arc, Weak};
use std::thread::JoinHandle;

use cars_airplay::{AirPlayListenerIdentity, AirPlaySession, AirPlayTcpAccepted, SessionHandle};
use cars_core::Closeable;
use cars_core::net::{NetStack, ScopedAddress, TcpConn, TcpListen, is_internal_air_play_peer};
use parking_lot::Mutex;

use crate::SessionError;
use crate::network::port_selector::{self, FALLBACK_PORTS};

const ACCEPT_POLL_MILLIS: u64 = 100;

pub type SessionFactory = Arc<dyn Fn(Box<dyn TcpConn>) -> Arc<AirPlaySession> + Send + Sync>;
pub type AcceptErrorHandler = Arc<dyn Fn(std::io::Error) + Send + Sync>;
pub type AcceptReport = Arc<dyn Fn(&AirPlayTcpAccepted) + Send + Sync>;

#[derive(Default)]
struct State {
    servers: Vec<Arc<dyn TcpListen>>,
    sessions: Vec<Arc<AirPlaySession>>,
    closed: bool,
    threads: Vec<JoinHandle<()>>,
    accepts: Option<(AirPlayListenerIdentity, AcceptReport)>,
}

/// The AirPlay control listener, ported from CarPlayVpnService.startAirPlayServer/acceptLoop: one socket per address
/// on a common port, `port` first and the next free one when it is taken. Closing it closes the sessions it accepted.
/// An accept failure while open goes to `on_error`.
pub struct AirPlayListener {
    this: Weak<AirPlayListener>,
    net: Arc<dyn NetStack>,
    bind: Vec<ScopedAddress>,
    port: u16,
    session_factory: SessionFactory,
    on_error: AcceptErrorHandler,
    state: Mutex<State>,
}

impl AirPlayListener {
    pub fn new(
        net: Arc<dyn NetStack>,
        bind: Vec<ScopedAddress>,
        port: u16,
        session_factory: SessionFactory,
        on_error: AcceptErrorHandler,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            net,
            bind,
            port,
            session_factory,
            on_error,
            state: Mutex::new(State::default()),
        })
    }

    /// Binds every address and starts accepting; returns the common port.
    pub fn start(&self) -> Result<u16, SessionError> {
        let mut state = self.state.lock();
        if state.closed || !state.servers.is_empty() {
            return Err(SessionError::IllegalState("AirPlayListener starts once".to_owned()));
        }
        let servers = port_selector::bind_all(
            self.net.as_ref(),
            &self.bind,
            self.port,
            FALLBACK_PORTS,
            &port_selector::no_fallback_notification,
        )?;
        state.servers = servers.into_iter().map(Arc::from).collect();
        let port = match state.servers.first() {
            Some(server) => server.local_addr()?.port(),
            None => {
                return Err(SessionError::IllegalState(
                    "AirPlayListener bound no address".to_owned(),
                ));
            }
        };
        for server in state.servers.clone() {
            let listener = self.this.clone();
            let spawned = std::thread::Builder::new()
                .name("airplay-accept".to_owned())
                .spawn(move || accept(&listener, server.as_ref()));
            match spawned {
                Ok(handle) => state.threads.push(handle),
                Err(error) => {
                    drop(state);
                    self.close();
                    return Err(error.into());
                }
            }
        }
        Ok(port)
    }

    /// Each connection accepted from now on goes to `report` as `listener`'s, before its session starts.
    pub fn watch_accepts(&self, listener: AirPlayListenerIdentity, report: AcceptReport) {
        self.state.lock().accepts = Some((listener, report));
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    #[cfg(test)]
    pub(crate) fn threads_finished(&self) -> bool {
        self.state.lock().threads.iter().all(JoinHandle::is_finished)
    }
}

fn accept(listener: &Weak<AirPlayListener>, server: &dyn TcpListen) {
    loop {
        let Some(owner) = listener.upgrade() else {
            return;
        };
        if owner.is_closed() {
            return;
        }
        let (conn, accepted_at_nanos) = match server.accept(ACCEPT_POLL_MILLIS) {
            Ok(None) => continue,
            Ok(Some(conn)) => (conn, cars_core::time::nano_time()),
            Err(error) => {
                if !owner.is_closed() {
                    (owner.on_error)(error);
                }
                return;
            }
        };
        let _ = conn.set_nodelay(true);
        let _ = conn.set_keepalive(true);
        let _ = conn.set_linger_zero();
        let accepts = owner.state.lock().accepts.clone();
        if let Some((listener, report)) = accepts {
            let internal = match (conn.peer_addr(), conn.local_addr()) {
                (Ok(peer), Ok(local)) => is_internal_air_play_peer(peer.ip(), local.ip()),
                _ => true,
            };
            report(&AirPlayTcpAccepted {
                listener,
                internal,
                accepted_at_nanos,
            });
        }
        let session = {
            let mut state = owner.state.lock();
            if state.closed {
                conn.shutdown();
                return;
            }
            state.sessions.retain(|session| !session.is_closed());
            let session = (owner.session_factory)(conn);
            state.sessions.push(session.clone());
            session
        };
        session.start();
    }
}

impl Closeable for AirPlayListener {
    fn close(&self) {
        let accepted = {
            let mut state = self.state.lock();
            state.closed = true;
            for server in state.servers.drain(..) {
                server.close();
            }
            std::mem::take(&mut state.sessions)
        };
        // A session's close reports its end, and that listener may close this one.
        for session in accepted {
            session.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, TcpStream};
    use std::time::{Duration, Instant};

    use cars_airplay::{
        AirPlayConfig, AirPlayDisplayConfig, AirPlayIdentity, AirPlayMediaHandler, AirPlaySessionListener, PairingStore,
    };
    use cars_core::net::OsNetStack;
    use cars_crypto::OsRandom;

    use super::*;

    struct NoMedia;
    impl AirPlayMediaHandler for NoMedia {}
    struct NoListener;
    impl AirPlaySessionListener for NoListener {}

    fn loopback() -> ScopedAddress {
        ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    fn factory(net: Arc<dyn NetStack>) -> SessionFactory {
        Arc::new(move |conn| {
            AirPlaySession::new(
                conn,
                net.clone(),
                AirPlayConfig::new(
                    "cars",
                    "02:00:00:00:00:01",
                    "02:00:00:00:00:01",
                    "950.7.1",
                    AirPlayDisplayConfig::new(1280, 720),
                ),
                AirPlayIdentity {
                    private_key: [0; 32],
                    public_key: [0; 32],
                    pairing_id: "test".to_owned(),
                },
                Arc::new(PairingStore::new(None)),
                None,
                Arc::new(NoListener),
                Arc::new(NoMedia),
                Arc::new(OsRandom),
            )
        })
    }

    fn await_true(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "condition not met in 10 s");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn options(port: u16) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut buffer = [0u8; 256];
        let read = stream.read(&mut buffer).unwrap();
        String::from_utf8_lossy(&buffer[..read]).into_owned()
    }

    #[test]
    fn a_listener_serves_sessions_and_closing_it_frees_the_port_and_its_threads() {
        let net = OsNetStack::shared();
        let listener = AirPlayListener::new(net.clone(), vec![loopback()], 0, factory(net), Arc::new(|_| {}));
        let port = listener.start().unwrap();

        assert!(options(port).starts_with("RTSP/1.0 200"));
        assert!(matches!(listener.start(), Err(SessionError::IllegalState(_))));

        listener.close();
        listener.close();

        await_true(|| listener.threads_finished());
        assert!(std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok());
    }

    #[test]
    fn closing_the_listener_closes_the_sessions_it_accepted() {
        let net = OsNetStack::shared();
        let listener = AirPlayListener::new(net.clone(), vec![loopback()], 0, factory(net), Arc::new(|_| {}));
        let port = listener.start().unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        await_true(|| !listener.state.lock().sessions.is_empty());
        let session = listener.state.lock().sessions[0].clone();

        listener.close();

        assert!(session.is_closed());
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut buffer = [0u8; 16];
        assert!(matches!(stream.read(&mut buffer), Ok(0) | Err(_)));
    }

    #[test]
    fn each_accept_is_reported_as_the_watched_listeners_before_its_session() {
        let net = OsNetStack::shared();
        let listener = AirPlayListener::new(net.clone(), vec![loopback()], 0, factory(net), Arc::new(|_| {}));
        let identity = AirPlayListenerIdentity::new(3);
        let reported = Arc::new(Mutex::new(Vec::new()));
        let recorded = reported.clone();
        let watched = Arc::downgrade(&listener);
        listener.watch_accepts(
            identity,
            Arc::new(move |event| {
                let sessions = watched
                    .upgrade()
                    .map_or(0, |listener| listener.state.lock().sessions.len());
                recorded.lock().push((*event, sessions));
            }),
        );
        let port = listener.start().unwrap();
        let before = cars_core::time::nano_time();

        let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();

        await_true(|| !reported.lock().is_empty());
        let (event, sessions) = reported.lock()[0];
        assert_eq!(event.listener, identity);
        assert!(event.internal);
        assert!(event.accepted_at_nanos >= before);
        assert_eq!(sessions, 0);
        listener.close();
    }

    #[test]
    fn a_closed_listener_does_not_start() {
        let net = OsNetStack::shared();
        let listener = AirPlayListener::new(net.clone(), vec![loopback()], 0, factory(net), Arc::new(|_| {}));
        listener.close();
        assert!(matches!(listener.start(), Err(SessionError::IllegalState(_))));
    }
}
