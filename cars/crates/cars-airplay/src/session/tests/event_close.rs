// SPDX-License-Identifier: GPL-3.0-only
// Original to cars: close, scope and keep-alive regressions for the AirPlaySession port.

use std::net::SocketAddrV6;
use std::sync::mpsc;

use parking_lot::Condvar;

use super::*;

#[derive(Default)]
struct StalledSocket {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl StalledSocket {
    fn await_entered(&self, timeout_millis: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_millis);
        let mut state = self.state.lock();
        while !state.0 {
            if self.changed.wait_until(&mut state, deadline).timed_out() {
                return state.0;
            }
        }
        true
    }

    fn is_shut(&self) -> bool {
        self.state.lock().1
    }
}

impl TcpConn for StalledSocket {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn read(&self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
    fn write_all(&self, _data: &[u8]) -> std::io::Result<()> {
        let mut state = self.state.lock();
        state.0 = true;
        self.changed.notify_all();
        while !state.1 {
            self.changed.wait(&mut state);
        }
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn set_read_timeout_millis(&self, _timeout_millis: Option<u64>) -> std::io::Result<()> {
        Ok(())
    }
    fn set_nodelay(&self, _on: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn set_keepalive(&self, _on: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn set_linger_zero(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn shutdown(&self) {
        self.state.lock().1 = true;
        self.changed.notify_all();
    }
}

struct FailingSocket;

impl TcpConn for FailingSocket {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn read(&self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
    fn write_all(&self, _data: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn set_read_timeout_millis(&self, _timeout_millis: Option<u64>) -> std::io::Result<()> {
        Ok(())
    }
    fn set_nodelay(&self, _on: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn set_keepalive(&self, _on: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn set_linger_zero(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn shutdown(&self) {}
}

#[derive(Default)]
struct GuardProbe {
    ended: AtomicUsize,
    ended_with_event_lock: AtomicBool,
}

impl AirPlaySessionListener for GuardProbe {
    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        self.ended.fetch_add(1, Ordering::AcqRel);
        if session.event.is_locked() {
            self.ended_with_event_lock.store(true, Ordering::Release);
        }
    }
}

fn event_ready(session: &Arc<AirPlaySession>, socket: Arc<dyn TcpConn>) {
    assert!(session.install_event_conn(&socket));
    let guard = session.event.lock();
    let mut state = guard.borrow_mut();
    state.socket = Some(socket);
    state.cipher = Some(ControlCipher::new(vec![0; 32], vec![0; 32]));
}

#[test]
fn close_interrupts_a_writer_stalled_inside_the_event_lock() {
    let recorder = Arc::new(Recorder::default());
    let session = detached(config(), recorder.clone(), Arc::new(Media::default()));
    let socket = Arc::new(StalledSocket::default());
    event_ready(&session, socket.clone());

    let writer_session = session.clone();
    let writer = std::thread::spawn(move || writer_session.send_command(&dict! { "type" => "requestSiri" }));
    assert!(socket.await_entered(2_000));
    assert!(session.event.is_locked());

    let started = Instant::now();
    let (done, closed) = mpsc::channel();
    let closer = session.clone();
    std::thread::spawn(move || {
        closer.close();
        let _ = done.send(());
    });
    let outcome = closed.recv_timeout(Duration::from_millis(500));
    if outcome.is_err() {
        socket.shutdown();
    }
    assert!(outcome.is_ok(), "close() waited on the stalled event writer");
    assert!(socket.is_shut());
    assert!(wait_until(500, || writer.is_finished()));
    assert!(!writer.join().unwrap());
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(recorder.ended.load(Ordering::Acquire), 1);
    assert!(!session.send_command(&dict! { "type" => "requestSiri" }));
}

#[test]
fn a_failed_event_write_closes_the_session_after_releasing_the_event_lock() {
    let senders: [(&str, fn(&Arc<AirPlaySession>) -> bool); 5] = [
        ("send_command", |session| {
            session.send_command(&dict! { "type" => "requestSiri" })
        }),
        ("send_touch", |session| {
            session.send_touch(&[AirPlayContact {
                id: 1,
                x: 0.5,
                y: 0.5,
                down: true,
            }])
        }),
        ("send_remote_control_message", |session| {
            session.send_remote_control_message(3, &dict! { "type" => "play" })
        }),
        ("set_night_mode", |session| session.set_night_mode(true)),
        ("send_iap_message", |session| {
            session.send_iap_message(&[1, 2, 3], 1_000)
        }),
    ];
    for (name, send) in senders {
        let probe = Arc::new(GuardProbe::default());
        let session = detached(config(), probe.clone(), Arc::new(Media::default()));
        event_ready(&session, Arc::new(FailingSocket));
        assert!(!send(&session), "{name} reported a failed write as sent");
        assert!(session.is_closed(), "{name} left the session open");
        assert_eq!(probe.ended.load(Ordering::Acquire), 1, "{name}");
        assert!(
            !probe.ended_with_event_lock.load(Ordering::Acquire),
            "{name} closed the session while holding the event lock"
        );
    }
}

#[test]
fn an_event_connection_accepted_after_close_is_refused() {
    let session = detached(config(), Arc::new(Recorder::default()), Arc::new(Media::default()));
    session.close();
    let socket: Arc<dyn TcpConn> = Arc::new(StalledSocket::default());
    assert!(!session.install_event_conn(&socket));
    assert!(session.event_conn.lock().is_none());
    assert!(matches!(session.open_event(), Err(AirPlayError::Closed(_))));
    assert!(session.event_server.lock().is_none());
}

#[test]
fn a_second_event_connection_does_not_replace_the_first() {
    let session = detached(config(), Arc::new(Recorder::default()), Arc::new(Media::default()));
    let first = Arc::new(StalledSocket::default());
    let second = Arc::new(StalledSocket::default());
    let first_conn: Arc<dyn TcpConn> = first.clone();
    let second_conn: Arc<dyn TcpConn> = second.clone();
    assert!(session.install_event_conn(&first_conn));
    assert!(!session.install_event_conn(&second_conn));
    assert!(!first.is_shut());
    assert!(!session.is_closed());
    session.close();
    assert!(first.is_shut());
}

const LINK_LOCAL_SCOPE: u32 = 7;

fn link_local(last: u16) -> Ipv6Addr {
    Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, last)
}

struct ScopedConn;

impl TcpConn for ScopedConn {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::V6(SocketAddrV6::new(
            link_local(1),
            5000,
            0,
            LINK_LOCAL_SCOPE,
        )))
    }
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::V6(SocketAddrV6::new(
            link_local(2),
            7000,
            0,
            LINK_LOCAL_SCOPE,
        )))
    }
    fn read(&self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
    fn write_all(&self, _data: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn set_read_timeout_millis(&self, _timeout_millis: Option<u64>) -> std::io::Result<()> {
        Ok(())
    }
    fn set_nodelay(&self, _on: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn set_keepalive(&self, _on: bool) -> std::io::Result<()> {
        Ok(())
    }
    fn set_linger_zero(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn shutdown(&self) {}
}

struct RecordingUdp {
    sends: Arc<Mutex<Vec<SocketAddr>>>,
    closed: AtomicBool,
}

impl UdpSock for RecordingUdp {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 6001))
    }
    fn recv_from(&self, _buf: &mut [u8], timeout_millis: u64) -> std::io::Result<Option<(usize, SocketAddr)>> {
        if !self.closed.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(timeout_millis.min(10)));
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(std::io::ErrorKind::NotConnected.into());
        }
        Ok(None)
    }
    fn send_to(&self, data: &[u8], to: SocketAddr) -> std::io::Result<usize> {
        self.sends.lock().push(to);
        Ok(data.len())
    }
    fn set_recv_buffer_bytes(&self, bytes: usize) -> std::io::Result<usize> {
        Ok(bytes)
    }
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct RecordingNet {
    sends: Arc<Mutex<Vec<SocketAddr>>>,
}

impl NetStack for RecordingNet {
    fn tcp_listen(&self, _addr: SocketAddr) -> std::io::Result<Box<dyn TcpListen>> {
        OsNetStack.tcp_listen(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0))
    }
    fn tcp_connect(
        &self,
        _local: Option<cars_core::net::ScopedAddress>,
        _remote: SocketAddr,
        _timeout_millis: u64,
    ) -> std::io::Result<Box<dyn TcpConn>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn udp_bind(&self, _addr: SocketAddr) -> std::io::Result<Box<dyn UdpSock>> {
        Ok(Box::new(RecordingUdp {
            sends: self.sends.clone(),
            closed: AtomicBool::new(false),
        }))
    }
}

#[test]
fn the_control_connections_scopes_reach_the_handle_and_the_timing_peer() {
    let net = Arc::new(RecordingNet::default());
    let session = AirPlaySession::new(
        Box::new(ScopedConn),
        net.clone(),
        config(),
        AirPlayIdentity::generate(&OsRandom),
        Arc::new(PairingStore::new(None)),
        None,
        Arc::new(Recorder::default()),
        Arc::new(Media::default()),
        Arc::new(OsRandom),
    );
    let peer = ScopedAddress::new(IpAddr::V6(link_local(1)), LINK_LOCAL_SCOPE);
    let local = ScopedAddress::new(IpAddr::V6(link_local(2)), LINK_LOCAL_SCOPE);
    assert_eq!(session.remote_scoped_address(), Some(peer));
    assert_eq!(session.local_scoped_address(), Some(local));
    assert_eq!(session.remote_address(), Some(IpAddr::V6(link_local(1))));
    assert_eq!(session.local_address(), Some(IpAddr::V6(link_local(2))));

    assert_eq!(session.open_timing(7010).unwrap(), 6001);
    assert!(matches!(session.open_timing(7011), Err(AirPlayError::IllegalState(_))));
    assert!(wait_until(2_000, || !net.sends.lock().is_empty()));
    let expected = SocketAddr::V6(SocketAddrV6::new(link_local(1), 7010, 0, LINK_LOCAL_SCOPE));
    assert_eq!(net.sends.lock()[0], expected);
    assert_eq!(session.ntp.peer(), Some(expected));

    let started = Instant::now();
    session.close();
    assert!(wait_until(500, || session.threads_finished()));
    assert!(started.elapsed() < Duration::from_millis(500));
}

struct FailingUdp {
    receives: AtomicUsize,
}

impl UdpSock for FailingUdp {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 6002))
    }
    fn recv_from(&self, _buf: &mut [u8], _timeout_millis: u64) -> std::io::Result<Option<(usize, SocketAddr)>> {
        self.receives.fetch_add(1, Ordering::AcqRel);
        Err(std::io::ErrorKind::ConnectionReset.into())
    }
    fn send_to(&self, data: &[u8], _to: SocketAddr) -> std::io::Result<usize> {
        Ok(data.len())
    }
    fn set_recv_buffer_bytes(&self, bytes: usize) -> std::io::Result<usize> {
        Ok(bytes)
    }
    fn close(&self) {}
}

#[test]
fn the_keep_alive_loop_stops_after_persistent_receive_errors_instead_of_spinning() {
    let session = detached(config(), Arc::new(Recorder::default()), Arc::new(Media::default()));
    let failing = Arc::new(FailingUdp {
        receives: AtomicUsize::new(0),
    });
    let socket: Arc<dyn UdpSock> = failing.clone();
    *session.keep_alive_socket.lock() = Some(socket.clone());
    let weak = Arc::downgrade(&session);
    let loop_thread = std::thread::spawn(move || run_keep_alive(&weak, socket.as_ref()));
    assert!(wait_until(5_000, || loop_thread.is_finished()));
    assert_eq!(
        failing.receives.load(Ordering::Acquire),
        KEEP_ALIVE_MAX_FAILURES as usize
    );
    assert!(!session.is_closed());
}
