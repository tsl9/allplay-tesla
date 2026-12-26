use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cars_core::NO_TIMEOUT_MILLIS;
use cars_core::net::{NetStack, OsNetStack, ScopedAddress, accept_from, is_internal_air_play_peer};

const V4_LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const V6_LOOPBACK: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

fn any_v6() -> SocketAddr {
    SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
}

#[test]
fn tcp_accept_times_out_with_none() {
    let net = OsNetStack;
    let listener = net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let started = Instant::now();
    assert!(listener.accept(60).unwrap().is_none());
    assert!(started.elapsed() >= Duration::from_millis(55));
    assert!(listener.accept(0).unwrap().is_none());
}

#[test]
fn tcp_listener_close_fails_accept_and_frees_the_port() {
    let net = OsNetStack;
    let listener = net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    listener.close();
    listener.close();
    assert!(listener.accept(10).is_err());
    let again = net.tcp_listen(addr).unwrap();
    assert_eq!(again.local_addr().unwrap(), addr);
}

#[test]
fn tcp_listener_close_unblocks_a_waiting_accept() {
    let net = OsNetStack;
    let listener: Arc<dyn cars_core::net::TcpListen> =
        Arc::from(net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap());
    let waiting = Arc::clone(&listener);
    let handle = std::thread::spawn(move || waiting.accept(NO_TIMEOUT_MILLIS).map(|conn| conn.is_some()));
    std::thread::sleep(Duration::from_millis(50));
    listener.close();
    assert!(handle.join().unwrap().is_err());
}

#[test]
fn dual_stack_tcp_bind_accepts_ipv4_and_ipv6_with_canonical_peers() {
    let net = OsNetStack;
    let listener = net.tcp_listen(any_v6()).unwrap();
    let port = listener.local_addr().unwrap().port();

    let v4 = net
        .tcp_connect(None, SocketAddr::new(V4_LOOPBACK, port), 2_000)
        .unwrap();
    let accepted = listener.accept(2_000).unwrap().unwrap();
    assert_eq!(accepted.peer_addr().unwrap().ip(), V4_LOOPBACK);
    assert_eq!(accepted.local_addr().unwrap().ip(), V4_LOOPBACK);
    assert_eq!(accepted.peer_addr().unwrap(), v4.local_addr().unwrap());

    let _v6 = net
        .tcp_connect(None, SocketAddr::new(V6_LOOPBACK, port), 2_000)
        .unwrap();
    let accepted = listener.accept(2_000).unwrap().unwrap();
    assert_eq!(accepted.peer_addr().unwrap().ip(), V6_LOOPBACK);
}

#[test]
fn tcp_bytes_flow_and_end_of_stream_reads_zero() {
    let net = OsNetStack;
    let listener = net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let client = net
        .tcp_connect(Some(V4_LOOPBACK.into()), listener.local_addr().unwrap(), 2_000)
        .unwrap();
    let server = listener.accept(2_000).unwrap().unwrap();
    client.set_nodelay(true).unwrap();
    client.set_keepalive(true).unwrap();
    server.set_keepalive(true).unwrap();
    client.write_all(b"RTSP/1.0").unwrap();
    let mut buf = [0u8; 8];
    let mut read = 0;
    while read < buf.len() {
        read += server.read(&mut buf[read..]).unwrap();
    }
    assert_eq!(&buf, b"RTSP/1.0");
    client.shutdown();
    assert_eq!(server.read(&mut buf).unwrap(), 0);
}

#[test]
fn tcp_read_timeout_surfaces_as_timed_out() {
    let net = OsNetStack;
    let listener = net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let _client = net.tcp_connect(None, listener.local_addr().unwrap(), 2_000).unwrap();
    let server = listener.accept(2_000).unwrap().unwrap();
    server.set_read_timeout_millis(Some(50)).unwrap();
    let mut buf = [0u8; 4];
    let error = server.read(&mut buf).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    server.set_read_timeout_millis(None).unwrap();
    server.set_linger_zero().unwrap();
}

#[test]
fn shutdown_unblocks_a_reader_on_another_thread() {
    let net = OsNetStack;
    let listener = net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let _client = net.tcp_connect(None, listener.local_addr().unwrap(), 2_000).unwrap();
    let server: Arc<dyn cars_core::net::TcpConn> = Arc::from(listener.accept(2_000).unwrap().unwrap());
    let reader = Arc::clone(&server);
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 16];
        reader.read(&mut buf)
    });
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    server.shutdown();
    server.shutdown();
    let result = handle.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(result, Ok(0) | Err(_)));
}

#[test]
fn accept_from_rejects_a_wrong_peer_and_returns_the_expected_one() {
    let net = OsNetStack;
    let listener = net.tcp_listen(any_v6()).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _wrong = net
        .tcp_connect(None, SocketAddr::new(V6_LOOPBACK, port), 2_000)
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let _right = net
        .tcp_connect(None, SocketAddr::new(V4_LOOPBACK, port), 2_000)
        .unwrap();

    let rejected = Mutex::new(Vec::new());
    let closed = AtomicBool::new(false);
    let conn = accept_from(listener.as_ref(), V4_LOOPBACK, &closed, &|peer| {
        rejected.lock().unwrap().push(peer)
    })
    .unwrap();
    assert_eq!(conn.peer_addr().unwrap().ip(), V4_LOOPBACK);
    assert_eq!(*rejected.lock().unwrap(), vec![Some(V6_LOOPBACK)]);
}

#[test]
fn accept_from_stops_when_closed_is_set() {
    let net = OsNetStack;
    let listener = net.tcp_listen(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let closed = AtomicBool::new(true);
    assert!(accept_from(listener.as_ref(), V4_LOOPBACK, &closed, &|_| {}).is_err());
}

#[test]
fn udp_recv_times_out_with_none() {
    let net = OsNetStack;
    let socket = net.udp_bind(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    let mut buf = [0u8; 64];
    let started = Instant::now();
    assert!(socket.recv_from(&mut buf, 60).unwrap().is_none());
    assert!(started.elapsed() >= Duration::from_millis(55));
    assert!(socket.recv_from(&mut buf, 0).unwrap().is_none());
}

#[test]
fn dual_stack_udp_bind_exchanges_with_ipv4() {
    let net = OsNetStack;
    let server = net.udp_bind(any_v6()).unwrap();
    let port = server.local_addr().unwrap().port();
    let client = net.udp_bind(SocketAddr::new(V4_LOOPBACK, 0)).unwrap();
    client.send_to(b"timing", SocketAddr::new(V4_LOOPBACK, port)).unwrap();
    let mut buf = [0u8; 64];
    let (length, from) = server.recv_from(&mut buf, 2_000).unwrap().unwrap();
    assert_eq!(&buf[..length], b"timing");
    assert_eq!(from, client.local_addr().unwrap());
    server.send_to(b"reply", from).unwrap();
    let (length, _) = client.recv_from(&mut buf, 2_000).unwrap().unwrap();
    assert_eq!(&buf[..length], b"reply");
    assert!(server.set_recv_buffer_bytes(256 * 1024).unwrap() > 0);
}

#[test]
fn udp_close_unblocks_a_waiting_receiver() {
    let net = OsNetStack;
    let socket: Arc<dyn cars_core::net::UdpSock> = Arc::from(net.udp_bind(SocketAddr::new(V4_LOOPBACK, 0)).unwrap());
    let receiver = Arc::clone(&socket);
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 16];
        receiver
            .recv_from(&mut buf, NO_TIMEOUT_MILLIS)
            .map(|received| received.is_some())
    });
    std::thread::sleep(Duration::from_millis(50));
    socket.close();
    assert!(handle.join().unwrap().is_err());
    assert!(socket.send_to(b"x", SocketAddr::new(V4_LOOPBACK, 9)).is_err());
}

#[test]
fn loopback_and_own_addresses_are_internal_peers() {
    assert!(is_internal_air_play_peer(
        V4_LOOPBACK,
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))
    ));
    assert!(is_internal_air_play_peer(
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)),
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))
    ));
    assert!(!is_internal_air_play_peer(
        IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)),
        V4_LOOPBACK
    ));
}

/// macOS gives the loopback interface fe80::1; elsewhere there may be no link-local loopback, and the test passes.
#[test]
fn a_link_local_connect_binds_the_scoped_source_and_scopes_the_remote_with_it() {
    let net = OsNetStack;
    let link_local: Ipv6Addr = "fe80::1".parse().unwrap();
    let Some((scope_id, listener)) = (1..=32).find_map(|scope_id| {
        let address = ScopedAddress::new(IpAddr::V6(link_local), scope_id);
        net.tcp_listen(address.socket_addr(0))
            .ok()
            .map(|listener| (scope_id, listener))
    }) else {
        return;
    };
    let port = listener.local_addr().unwrap().port();

    let client = net
        .tcp_connect(
            Some(ScopedAddress::new(IpAddr::V6(link_local), scope_id)),
            SocketAddr::new(IpAddr::V6(link_local), port),
            2_000,
        )
        .unwrap();
    let server = listener.accept(2_000).unwrap().unwrap();

    assert_eq!(server.peer_addr().unwrap(), client.local_addr().unwrap());
}
