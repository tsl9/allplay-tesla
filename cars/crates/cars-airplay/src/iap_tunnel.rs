// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/IapTunnel.kt).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cars_core::Closeable;
use cars_core::net::{NetStack, ScopedAddress, TcpConn, TcpListen};
use cars_core::time::{deadline_after_millis, remaining_millis};
use parking_lot::{Condvar, Mutex, RwLock};

use crate::AirPlayError;

const FRAME_HEADER_LEN: usize = 2;
const TAG_SIZE: usize = 16;
const PACKAGE_HEADER_LEN: usize = 32;
const MESSAGE_TYPE_OFFSET: usize = 16;
const MSG_TYPE_COMM: i32 = 0x636f6d6d;
const MAX_PACKAGE: usize = 4 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 16 * 1024;
const ACCEPT_POLL_MILLIS: u64 = 100;

pub trait Listener: Send + Sync {
    fn on_open(&self, remote_address: Option<String>) {
        let _ = remote_address;
    }

    fn on_iap(&self, bytes: Vec<u8>) {
        let _ = bytes;
    }

    fn on_debug(&self, message: String) {
        let _ = message;
    }

    fn on_closed(&self, cause: Option<AirPlayError>) {
        let _ = cause;
    }
}

struct NoopListener;

impl Listener for NoopListener {}

struct Shared {
    read_key: Vec<u8>,
    expected_peer: IpAddr,
    bind_address: ScopedAddress,
    net: Arc<dyn NetStack>,
    closed: AtomicBool,
    read_counter: AtomicU64,
    servers: Mutex<Vec<Arc<dyn TcpListen>>>,
    socket: Mutex<Option<Arc<dyn TcpConn>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    peer_connected: Mutex<bool>,
    peer_changed: Condvar,
    listener: RwLock<Arc<dyn Listener>>,
}

impl Shared {
    fn listener(&self) -> Arc<dyn Listener> {
        self.listener.read().clone()
    }

    fn debug(&self, message: String) {
        self.listener().on_debug(message);
    }
}

pub struct IapTunnel {
    shared: Arc<Shared>,
}

impl IapTunnel {
    pub fn new(read_key: Vec<u8>, expected_peer: IpAddr, net: Arc<dyn NetStack>) -> Self {
        Self::with_bind_address(read_key, expected_peer, IpAddr::V4(Ipv4Addr::UNSPECIFIED), net)
    }

    /// A link-local IPv6 bind address needs its zone: the OS refuses to bind one without it.
    pub fn with_bind_address(
        read_key: Vec<u8>,
        expected_peer: IpAddr,
        bind_address: impl Into<ScopedAddress>,
        net: Arc<dyn NetStack>,
    ) -> Self {
        let bind_address = bind_address.into();
        let bind_address = if bind_address.address().to_canonical().is_ipv4() {
            ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        } else {
            bind_address
        };
        Self {
            shared: Arc::new(Shared {
                read_key,
                expected_peer: expected_peer.to_canonical(),
                bind_address,
                net,
                closed: AtomicBool::new(false),
                read_counter: AtomicU64::new(0),
                servers: Mutex::new(Vec::new()),
                socket: Mutex::new(None),
                threads: Mutex::new(Vec::new()),
                peer_connected: Mutex::new(false),
                peer_changed: Condvar::new(),
                listener: RwLock::new(Arc::new(NoopListener)),
            }),
        }
    }

    pub fn listen(&self, listener: Arc<dyn Listener>) -> std::io::Result<u16> {
        *self.shared.listener.write() = listener;
        let bound = self.bind_any()?;
        let local = bound.local_addr()?;
        let bound_port = local.port();
        self.shared.debug(format!("AirPlay iAP tunnel listener bound={local}"));

        let secondary_address = if self.shared.bind_address.address().is_ipv6() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        };
        let mut servers = vec![bound];
        match self
            .shared
            .net
            .tcp_listen(SocketAddr::new(secondary_address, bound_port))
        {
            Ok(secondary) => {
                let secondary: Arc<dyn TcpListen> = secondary.into();
                match secondary.local_addr() {
                    Ok(address) => {
                        self.shared
                            .debug(format!("AirPlay iAP tunnel secondary listener bound={address}"));
                        servers.push(secondary);
                    }
                    Err(error) => {
                        secondary.close();
                        self.shared.debug(format!(
                            "AirPlay iAP tunnel secondary listener failed address={secondary_address} port={bound_port}: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                self.shared.debug(format!(
                    "AirPlay iAP tunnel secondary listener failed address={secondary_address} port={bound_port}: {error}"
                ));
            }
        }

        let mut spawned = Vec::new();
        for server in &servers {
            let shared = Arc::clone(&self.shared);
            let server = Arc::clone(server);
            match std::thread::Builder::new()
                .name("airplay-iap-tunnel".to_owned())
                .spawn(move || accept(shared, server))
            {
                Ok(thread) => spawned.push(thread),
                Err(error) => {
                    for server in &servers {
                        server.close();
                    }
                    return Err(error);
                }
            }
        }
        self.shared.servers.lock().extend(servers);
        self.shared.threads.lock().extend(spawned);
        Ok(bound_port)
    }

    fn bind_any(&self) -> std::io::Result<Arc<dyn TcpListen>> {
        self.shared
            .net
            .tcp_listen(self.shared.bind_address.socket_addr(0))
            .map(Into::into)
    }

    pub fn await_peer_connection(&self, timeout_millis: u64) -> bool {
        let deadline = deadline_after_millis(timeout_millis);
        let mut connected = self.shared.peer_connected.lock();
        loop {
            if *connected {
                return true;
            }
            let remaining = remaining_millis(deadline);
            if remaining == 0 {
                return false;
            }
            self.shared
                .peer_changed
                .wait_for(&mut connected, Duration::from_millis(remaining.min(100)));
        }
    }

    pub fn close(&self) {
        self.close_inner();
    }

    fn close_inner(&self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(socket) = self.shared.socket.lock().take() {
            socket.shutdown();
        }
        let servers = std::mem::take(&mut *self.shared.servers.lock());
        for server in servers {
            server.close();
        }
        self.shared.threads.lock().clear();
        *self.shared.peer_connected.lock() = true;
        self.shared.peer_changed.notify_all();
    }
}

impl Closeable for IapTunnel {
    fn close(&self) {
        self.close_inner();
    }
}

impl Drop for IapTunnel {
    fn drop(&mut self) {
        self.close_inner();
    }
}

fn accept(shared: Arc<Shared>, bound: Arc<dyn TcpListen>) {
    match bound.local_addr() {
        Ok(local) => shared.debug(format!("AirPlay iAP tunnel accepting local={local}")),
        Err(_) => shared.debug("AirPlay iAP tunnel accepting local=unknown".to_owned()),
    }
    while !shared.closed.load(Ordering::Acquire) {
        let accepted = match bound.accept(ACCEPT_POLL_MILLIS) {
            Ok(Some(accepted)) => accepted,
            Ok(None) => continue,
            Err(error) => {
                if !shared.closed.load(Ordering::Acquire) {
                    let error = AirPlayError::Io(error);
                    shared.listener().on_closed(Some(error));
                }
                return;
            }
        };
        if shared.closed.load(Ordering::Acquire) {
            accepted.shutdown();
            return;
        }
        let peer = accepted.peer_addr().ok().map(|address| address.ip().to_canonical());
        if peer != Some(shared.expected_peer) {
            accepted.shutdown();
            shared.debug("AirPlay iAP tunnel rejected sender outside the control session".to_owned());
            continue;
        }
        if let Err(error) = accepted.set_linger_zero() {
            accepted.shutdown();
            if !shared.closed.load(Ordering::Acquire) {
                let error = AirPlayError::Io(error);
                shared.listener().on_closed(Some(error));
            }
            return;
        }
        let accepted: Arc<dyn TcpConn> = accepted.into();
        *shared.socket.lock() = Some(Arc::clone(&accepted));
        shared.read_counter.store(0, Ordering::Release);
        *shared.peer_connected.lock() = true;
        shared.peer_changed.notify_all();
        let remote = accepted.peer_addr().ok().map(|address| address.to_string());
        shared.listener().on_open(remote);
        run(&shared, accepted);
    }
}

fn run(shared: &Arc<Shared>, sock: Arc<dyn TcpConn>) {
    let mut ciphertext = Vec::new();
    let mut plaintext = Vec::new();
    let mut failure = None;
    let mut announced_data = false;
    let mut buffer = [0u8; READ_CHUNK_BYTES];
    while !shared.closed.load(Ordering::Acquire) {
        let read = match sock.read(&mut buffer) {
            Ok(0) => {
                shared.debug("AirPlay iAP tunnel peer EOF".to_owned());
                break;
            }
            Ok(read) => read,
            Err(error) => {
                failure = Some(AirPlayError::Io(error));
                break;
            }
        };
        if !announced_data {
            announced_data = true;
            shared.debug("AirPlay iAP tunnel received data".to_owned());
        }
        ciphertext.extend_from_slice(&buffer[..read]);
        match decrypt_frames(shared, &ciphertext) {
            Ok((decrypted, remaining)) => {
                plaintext.extend_from_slice(&decrypted);
                ciphertext = remaining;
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
        match parse_packages(&plaintext, &shared.listener()) {
            Ok(remaining) => plaintext = remaining,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    {
        let mut socket = shared.socket.lock();
        if socket.as_ref().is_some_and(|current| Arc::ptr_eq(current, &sock)) {
            socket.take();
        }
    }
    sock.shutdown();
    if !shared.closed.load(Ordering::Acquire)
        && let Some(error) = failure
    {
        shared.listener().on_closed(Some(error));
    }
}

fn decrypt_frames(shared: &Shared, buffer: &[u8]) -> Result<(Vec<u8>, Vec<u8>), AirPlayError> {
    let mut output = Vec::new();
    let mut offset = 0;
    while buffer.len() - offset >= FRAME_HEADER_LEN {
        let length = read_u16_le(buffer, offset);
        let frame_length = FRAME_HEADER_LEN + length + TAG_SIZE;
        if buffer.len() - offset < frame_length {
            break;
        }
        let aad = &buffer[offset..offset + FRAME_HEADER_LEN];
        let sealed = &buffer[offset + FRAME_HEADER_LEN..offset + frame_length];
        let plain = cars_crypto::chacha_open(
            &shared.read_key,
            &cars_crypto::nonce64(shared.read_counter.load(Ordering::Acquire)),
            sealed,
            aad,
        )?;
        shared.read_counter.fetch_add(1, Ordering::AcqRel);
        output.extend_from_slice(&plain);
        offset += frame_length;
    }
    Ok((output, buffer[offset..].to_vec()))
}

fn parse_packages(buffer: &[u8], listener: &Arc<dyn Listener>) -> Result<Vec<u8>, AirPlayError> {
    let mut offset = 0;
    while buffer.len() - offset >= PACKAGE_HEADER_LEN {
        let size_value = read_u32_be(buffer, offset);
        if size_value < PACKAGE_HEADER_LEN as i32 || size_value > MAX_PACKAGE as i32 {
            return Err(AirPlayError::IllegalState(format!("bad package size {size_value}")));
        }
        let size = size_value as usize;
        if buffer.len() - offset < size {
            break;
        }
        let message_type = read_u32_be(buffer, offset + MESSAGE_TYPE_OFFSET);
        if message_type == MSG_TYPE_COMM {
            listener.on_debug(format!(
                "AirPlay iAP tunnel package type=comm body={}",
                size - PACKAGE_HEADER_LEN
            ));
            listener.on_iap(buffer[offset + PACKAGE_HEADER_LEN..offset + size].to_vec());
        }
        offset += size;
    }
    Ok(buffer[offset..].to_vec())
}

fn read_u16_le(source: &[u8], offset: usize) -> usize {
    usize::from(source[offset]) | (usize::from(source[offset + 1]) << 8)
}

fn read_u32_be(source: &[u8], offset: usize) -> i32 {
    i32::from_be_bytes([
        source[offset],
        source[offset + 1],
        source[offset + 2],
        source[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpStream;
    use std::time::Duration;

    use cars_core::net::OsNetStack;
    use crossbeam_channel::{Receiver, Sender, unbounded};

    use super::*;

    struct Events {
        opens: Receiver<Option<String>>,
        iap: Receiver<Vec<u8>>,
        closes: Receiver<String>,
    }

    struct RecordingListener {
        opens: Sender<Option<String>>,
        iap: Sender<Vec<u8>>,
        closes: Sender<String>,
        debug: Sender<String>,
    }

    impl RecordingListener {
        fn new() -> (Arc<Self>, Events) {
            let (opens, open_events) = unbounded();
            let (iap, iap_events) = unbounded();
            let (closes, close_events) = unbounded();
            let (debug, _debug_events) = unbounded();
            (
                Arc::new(Self {
                    opens,
                    iap,
                    closes,
                    debug,
                }),
                Events {
                    opens: open_events,
                    iap: iap_events,
                    closes: close_events,
                },
            )
        }
    }

    impl Listener for RecordingListener {
        fn on_open(&self, remote_address: Option<String>) {
            let _ = self.opens.send(remote_address);
        }

        fn on_iap(&self, bytes: Vec<u8>) {
            let _ = self.iap.send(bytes);
        }

        fn on_debug(&self, message: String) {
            let _ = self.debug.send(message);
        }

        fn on_closed(&self, cause: Option<AirPlayError>) {
            let cause = cause
                .map(|error| error.to_string())
                .unwrap_or_else(|| "peer EOF".to_owned());
            let _ = self.closes.send(cause);
        }
    }

    fn frame(key: &[u8], counter: u64, plain: &[u8]) -> Vec<u8> {
        let length = u16::try_from(plain.len()).unwrap();
        let aad = length.to_le_bytes();
        let mut framed = aad.to_vec();
        framed.extend_from_slice(&cars_crypto::chacha_seal(
            key,
            &cars_crypto::nonce64(counter),
            plain,
            &aad,
        ));
        framed
    }

    fn header(size: u32, message_type: &str) -> Vec<u8> {
        let mut header = vec![0u8; PACKAGE_HEADER_LEN];
        header[..4].copy_from_slice(&size.to_be_bytes());
        let message_type = message_type.as_bytes();
        header[MESSAGE_TYPE_OFFSET..MESSAGE_TYPE_OFFSET + message_type.len()].copy_from_slice(message_type);
        header
    }

    fn comm_package(body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(PACKAGE_HEADER_LEN + body.len()).unwrap();
        let mut package = header(size, "comm");
        package.extend_from_slice(body);
        package
    }

    fn connect_and_send(port: u16, bytes: &[u8]) {
        let mut socket = TcpStream::connect((IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap();
        socket.write_all(bytes).unwrap();
        socket.flush().unwrap();
        std::thread::sleep(Duration::from_millis(700));
    }

    #[test]
    fn iap_tunnel_closes_on_oversized_package_header() {
        let key = vec![7u8; 32];
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (listener, events) = RecordingListener::new();
        let tunnel = IapTunnel::with_bind_address(key.clone(), loopback, loopback, OsNetStack::shared());
        let port = tunnel.listen(listener).unwrap();
        let framed = frame(&key, 0, &header(0x7fffffff, "comm"));
        let mut client = TcpStream::connect((loopback, port)).unwrap();
        client.write_all(&framed).unwrap();
        client.flush().unwrap();
        assert!(
            events.closes.recv_timeout(Duration::from_secs(3)).is_ok(),
            "tunnel still open after oversized package header"
        );
        drop(client);
        tunnel.close();
    }

    #[test]
    fn iap_tunnel_delivers_real_package() {
        let key = vec![7u8; 32];
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (listener, events) = RecordingListener::new();
        let tunnel = IapTunnel::with_bind_address(key.clone(), loopback, loopback, OsNetStack::shared());
        let port = tunnel.listen(listener).unwrap();
        let payload = [1u8, 2, 3];
        let framed = frame(&key, 0, &comm_package(&payload));
        let mut client = TcpStream::connect((loopback, port)).unwrap();
        client.write_all(&framed).unwrap();
        client.flush().unwrap();
        assert_eq!(
            events.iap.recv_timeout(Duration::from_secs(3)).unwrap(),
            payload.to_vec()
        );
        drop(client);
        tunnel.close();
    }

    #[test]
    fn a_strangers_bad_frame_does_not_end_the_tunnel() {
        let key: Vec<u8> = (1u8..=32).collect();
        let expected = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        let (listener, events) = RecordingListener::new();
        let tunnel = IapTunnel::new(key, expected, OsNetStack::shared());
        let port = tunnel.listen(listener).unwrap();
        let mut bad_frame = vec![32u8, 0];
        bad_frame.extend_from_slice(&[9u8; 32 + 16]);
        connect_and_send(port, &bad_frame);
        let close = events.closes.try_recv();
        assert!(close.is_err(), "tunnel closed by stranger: {close:?}");
        let open = events.opens.try_recv();
        assert!(open.is_err(), "stranger was announced as the peer: {open:?}");
        tunnel.close();
    }

    #[test]
    fn await_peer_connection_waits_for_the_control_peer() {
        let key: Vec<u8> = (1u8..=32).collect();
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (listener, _events) = RecordingListener::new();
        let tunnel = IapTunnel::new(key, loopback, OsNetStack::shared());
        let port = tunnel.listen(listener).unwrap();
        assert!(!tunnel.await_peer_connection(0));
        let client = TcpStream::connect((loopback, port)).unwrap();
        assert!(tunnel.await_peer_connection(3_000));
        drop(client);
        tunnel.close();
    }

    #[test]
    fn the_control_peers_sealed_package_is_delivered() {
        let key: Vec<u8> = (1u8..=32).collect();
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (listener, events) = RecordingListener::new();
        let tunnel = IapTunnel::new(key.clone(), loopback, OsNetStack::shared());
        let port = tunnel.listen(listener).unwrap();
        connect_and_send(port, &frame(&key, 0, &comm_package(&[1, 2, 3])));
        assert_eq!(events.iap.recv_timeout(Duration::from_secs(3)).unwrap(), vec![1, 2, 3]);
        tunnel.close();
    }
}
