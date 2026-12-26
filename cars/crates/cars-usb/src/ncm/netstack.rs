// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/Ipv6NcmBridge.kt, com/shilapi/xcertplay/network/CarPlayVpnService.kt).

use std::collections::{HashMap, VecDeque};
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cars_core::net::{NetStack, ScopedAddress, TcpConn, TcpListen, UdpSock};
use cars_core::time::{deadline_after_millis, remaining_millis};
use cars_core::{Closeable, Diag, NO_TIMEOUT_MILLIS};
use crossbeam_channel::{Receiver, RecvTimeoutError, Select, SendTimeoutError, Sender};
use parking_lot::{Condvar, Mutex, MutexGuard};
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{Socket, tcp, udp};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint};
use tracing::{info, warn};

use crate::{EthernetLink, UsbError};

const LINK_PREFIX: u8 = 64;
const IP_MTU: usize = 1500;
const ETHERNET_HEADER_BYTES: usize = 14;
const IPV6_HEADER_BYTES: usize = 40;
const UDP_HEADER_BYTES: usize = 8;
const UDP_MAX_PAYLOAD_BYTES: usize = IP_MTU - IPV6_HEADER_BYTES - UDP_HEADER_BYTES;
const ETHERTYPE_IPV6: [u8; 2] = [0x86, 0xdd];

const LINK_RECV_POLL_MILLIS: u64 = 100;
const WRITE_TIMEOUT_MILLIS: u64 = 2_000;
const JOIN_TIMEOUT_MILLIS: u64 = 2_000;
const WAIT_SLICE_MILLIS: u64 = 100;
const POLL_MAX_WAIT: Duration = Duration::from_millis(WAIT_SLICE_MILLIS);

const RX_QUEUE_FRAMES: usize = 1_024;
const TX_QUEUE_FRAMES: usize = 512;
const TX_REPLY_HEADROOM_FRAMES: usize = 64;

const TCP_RX_BUFFER_BYTES: usize = 256 * 1024;
const TCP_TX_BUFFER_BYTES: usize = 256 * 1024;
const LISTEN_BACKLOG: usize = 4;
const SYN_RECEIVED_TIMEOUT: SmolDuration = SmolDuration::from_secs(10);
const ORPHAN_LINGER: SmolDuration = SmolDuration::from_secs(60);
const CONNECT_DEFAULT_TIMEOUT_MILLIS: u64 = 75_000;
const KEEPALIVE_IDLE: SmolDuration = SmolDuration::from_secs(10);
const KEEPALIVE_DEAD_AFTER: SmolDuration = SmolDuration::from_secs(19);

const UDP_RX_BUFFER_BYTES: usize = 256 * 1024;
const UDP_MIN_RX_BUFFER_BYTES: usize = 4 * 1024;
const UDP_MAX_RX_BUFFER_BYTES: usize = 8 * 1024 * 1024;
const UDP_RX_BYTES_PER_SLOT: usize = 256;
const UDP_MIN_RX_SLOTS: usize = 64;
const UDP_TX_BUFFER_BYTES: usize = 64 * 1024;
const UDP_TX_SLOTS: usize = 128;
const UDP_SEND_BLOCK_MILLIS: u64 = 2_000;

const EPHEMERAL_FIRST: u16 = 49_152;
const EPHEMERAL_LAST: u16 = 65_535;

/// The link-local address SLAAC derives from `mac` (modified EUI-64).
pub fn eui64_link_local(mac: [u8; 6]) -> Ipv6Addr {
    Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        u16::from_be_bytes([mac[0] ^ 0x02, mac[1]]),
        u16::from_be_bytes([mac[2], 0xff]),
        u16::from_be_bytes([0xfe, mac[3]]),
        u16::from_be_bytes([mac[4], mac[5]]),
    )
}

/// A userspace IPv6 stack (smoltcp) over the NCM Ethernet link, for direct USB where no OS network
/// driver owns the phone. Replaces DiPlay's Android VpnService tun and its Ipv6NcmBridge.
pub struct NcmNetStack {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    done: Receiver<()>,
}

impl NcmNetStack {
    pub fn start(link: Arc<dyn EthernetLink>, host_mac: [u8; 6], diag: Diag) -> std::io::Result<Arc<Self>> {
        Self::start_with_address(link, host_mac, None, diag)
    }

    /// Like [`NcmNetStack::start`], with `address` in place of the EUI-64 address of `host_mac`.
    pub fn start_with_address(
        link: Arc<dyn EthernetLink>,
        host_mac: [u8; 6],
        address: Option<Ipv6Addr>,
        diag: Diag,
    ) -> std::io::Result<Arc<Self>> {
        let hardware = EthernetAddress(host_mac);
        if !hardware.is_unicast() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "hostMac must be a unicast MAC address",
            ));
        }
        let host_address = address.unwrap_or_else(|| eui64_link_local(host_mac));
        let (frames_in_tx, frames_in) = crossbeam_channel::bounded::<Vec<u8>>(RX_QUEUE_FRAMES);
        let (frames_out_tx, frames_out) =
            crossbeam_channel::bounded::<Vec<u8>>(TX_QUEUE_FRAMES + TX_REPLY_HEADROOM_FRAMES);
        let (wake_tx, wake) = crossbeam_channel::bounded::<()>(1);
        let (done_tx, done) = crossbeam_channel::unbounded::<()>();
        let tx_stalled = Arc::new(AtomicBool::new(false));

        let mut device = LinkDevice {
            rx: frames_in.clone(),
            tx: frames_out_tx,
            tx_stalled: tx_stalled.clone(),
        };
        let mut config = Config::new(HardwareAddress::Ethernet(hardware));
        config.random_seed = rand::random();
        let mut iface = Interface::new(config, &mut device, SmolInstant::ZERO);
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv6(host_address), LINK_PREFIX));
        });
        let span = u32::from(EPHEMERAL_LAST - EPHEMERAL_FIRST) + 1;
        let first_port = EPHEMERAL_FIRST + u16::try_from(rand::random::<u32>() % span).unwrap_or(0);

        let inner = Arc::new(Inner {
            core: Mutex::new(Core {
                iface,
                device,
                sockets: SocketSet::new(Vec::new()),
                listeners: HashMap::new(),
                udp: HashMap::new(),
                orphans: Vec::new(),
                next_id: 1,
                next_ephemeral: first_port,
            }),
            events: Condvar::new(),
            wake: wake_tx,
            closed: AtomicBool::new(false),
            link,
            diag,
            epoch: Instant::now(),
            host_address,
            host_mac,
        });
        let stack = Arc::new(Self {
            inner: inner.clone(),
            threads: Mutex::new(Vec::new()),
            done,
        });

        let spawned = (|| -> std::io::Result<()> {
            let mut threads = stack.threads.lock();
            {
                let inner = inner.clone();
                let done = DoneSignal(done_tx.clone());
                let tx_stalled = tx_stalled.clone();
                threads.push(
                    std::thread::Builder::new()
                        .name("ncm-netstack-poll".into())
                        .spawn(move || {
                            let _done = done;
                            run_poll(&inner, &frames_in, &wake, &tx_stalled);
                        })?,
                );
            }
            {
                let inner = inner.clone();
                let done = DoneSignal(done_tx.clone());
                threads.push(std::thread::Builder::new().name("ncm-ipv6-in".into()).spawn(move || {
                    let _done = done;
                    run_link_in(&inner, &frames_in_tx);
                })?);
            }
            {
                let inner = inner.clone();
                let done = DoneSignal(done_tx);
                threads.push(std::thread::Builder::new().name("ncm-ipv6-out".into()).spawn(move || {
                    let _done = done;
                    run_link_out(&inner, &frames_out, &tx_stalled);
                })?);
            }
            Ok(())
        })();
        if let Err(error) = spawned {
            stack.close();
            return Err(error);
        }
        info!(
            "ncm netstack started address={} mac={}",
            host_address,
            mac_string(&host_mac)
        );
        Ok(stack)
    }

    pub fn host_address(&self) -> Ipv6Addr {
        self.inner.host_address
    }

    pub fn host_mac(&self) -> [u8; 6] {
        self.inner.host_mac
    }

    pub fn scope_id(&self) -> u32 {
        0
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Idempotent. Closes the Ethernet link, as Ipv6NcmBridge.close closed the NCM bridge, and waits
    /// up to 2 s for the stack's threads to exit. Open sockets fail from then on.
    pub fn close(&self) {
        self.inner.shut_down();
        let threads = std::mem::take(&mut *self.threads.lock());
        let current = std::thread::current().id();
        let mut waiting = threads.iter().filter(|thread| thread.thread().id() != current).count();
        let deadline = deadline_after_millis(JOIN_TIMEOUT_MILLIS);
        while waiting > 0 {
            let left = remaining_millis(deadline);
            if left == 0 || self.done.recv_timeout(Duration::from_millis(left)).is_err() {
                break;
            }
            waiting -= 1;
        }
        for thread in threads {
            if thread.thread().id() != current && thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for NcmNetStack {
    fn drop(&mut self) {
        self.close();
    }
}

impl Closeable for NcmNetStack {
    fn close(&self) {
        NcmNetStack::close(self);
    }
}

impl NetStack for NcmNetStack {
    fn tcp_listen(&self, addr: SocketAddr) -> std::io::Result<Box<dyn TcpListen>> {
        let inner = &self.inner;
        inner.check_open()?;
        let local_ip = inner.bind_address(addr.ip())?;
        let mut core = inner.core.lock();
        let port = match addr.port() {
            0 => core.ephemeral_port(Protocol::Tcp)?,
            port if core.listeners.values().any(|listener| listener.endpoint.port == port) => {
                return Err(Error::new(
                    ErrorKind::AddrInUse,
                    format!("TCP port {port} is already listening"),
                ));
            }
            port => port,
        };
        let endpoint = IpListenEndpoint { addr: local_ip, port };
        let mut listening = Vec::with_capacity(LISTEN_BACKLOG);
        for _ in 0..LISTEN_BACKLOG {
            match listening_socket(&mut core.sockets, endpoint) {
                Some(handle) => listening.push(handle),
                None => {
                    for handle in listening {
                        core.sockets.remove(handle);
                    }
                    return Err(Error::new(ErrorKind::InvalidInput, "cannot listen on this endpoint"));
                }
            }
        }
        let id = core.next_id();
        core.listeners.insert(
            id,
            Listener {
                endpoint,
                listening,
                pending: VecDeque::new(),
            },
        );
        drop(core);
        inner.wake();
        Ok(Box::new(NcmTcpListen {
            inner: inner.clone(),
            id,
            local: SocketAddr::new(addr.ip(), port),
            closed: AtomicBool::new(false),
        }))
    }

    fn tcp_connect(
        &self,
        local: Option<ScopedAddress>,
        remote: SocketAddr,
        timeout_millis: u64,
    ) -> std::io::Result<Box<dyn TcpConn>> {
        let inner = &self.inner;
        inner.check_open()?;
        // The stack has one link, so every zone names it.
        let remote_endpoint = remote_endpoint(remote)?;
        if let Some(local) = local {
            inner.bind_address(local.address())?;
        }
        let timeout_millis = match timeout_millis {
            0 | NO_TIMEOUT_MILLIS => CONNECT_DEFAULT_TIMEOUT_MILLIS,
            millis => millis,
        };
        let deadline = deadline_after_millis(timeout_millis);
        let mut core = inner.core.lock();
        let port = core.ephemeral_port(Protocol::Tcp)?;
        let handle = core.sockets.add(tcp_socket());
        let connected = {
            let Core { iface, sockets, .. } = &mut *core;
            sockets
                .get_mut::<tcp::Socket>(handle)
                .connect(iface.context(), remote_endpoint, port)
        };
        if let Err(error) = connected {
            core.sockets.remove(handle);
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("cannot connect to {remote}: {error}"),
            ));
        }
        inner.wake();
        loop {
            if inner.is_closed() {
                core.sockets.remove(handle);
                return Err(stack_closed());
            }
            match core.sockets.get::<tcp::Socket>(handle).state() {
                tcp::State::Established | tcp::State::CloseWait => break,
                tcp::State::Closed => {
                    core.sockets.remove(handle);
                    return Err(Error::new(
                        ErrorKind::ConnectionRefused,
                        format!("connection to {remote} refused"),
                    ));
                }
                _ => {}
            }
            if inner.wait(&mut core, Some(deadline)) {
                core.sockets.get_mut::<tcp::Socket>(handle).abort();
                let now = inner.now();
                core.orphans.push((handle, now));
                drop(core);
                inner.wake();
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    format!("connect to {remote} timed out"),
                ));
            }
        }
        drop(core);
        Ok(Box::new(NcmTcpConn::new(
            inner.clone(),
            handle,
            SocketAddr::V6(SocketAddrV6::new(inner.host_address, port, 0, 0)),
            socket_addr(remote_endpoint),
        )))
    }

    fn udp_bind(&self, addr: SocketAddr) -> std::io::Result<Box<dyn UdpSock>> {
        let inner = &self.inner;
        inner.check_open()?;
        let local_ip = inner.bind_address(addr.ip())?;
        let mut core = inner.core.lock();
        let port = match addr.port() {
            0 => core.ephemeral_port(Protocol::Udp)?,
            port if core.udp_port_in_use(port) => {
                return Err(Error::new(
                    ErrorKind::AddrInUse,
                    format!("UDP port {port} is already bound"),
                ));
            }
            port => port,
        };
        let endpoint = IpListenEndpoint { addr: local_ip, port };
        let socket = udp_socket(endpoint, UDP_RX_BUFFER_BYTES)?;
        let handle = core.sockets.add(socket);
        let id = core.next_id();
        core.udp.insert(
            id,
            UdpEntry {
                handle,
                endpoint,
                rx_bytes: UDP_RX_BUFFER_BYTES,
            },
        );
        Ok(Box::new(NcmUdpSock {
            inner: inner.clone(),
            id,
            local: SocketAddr::new(addr.ip(), port),
            closed: AtomicBool::new(false),
        }))
    }
}

struct Inner {
    core: Mutex<Core>,
    events: Condvar,
    wake: Sender<()>,
    closed: AtomicBool,
    link: Arc<dyn EthernetLink>,
    diag: Diag,
    epoch: Instant,
    host_address: Ipv6Addr,
    host_mac: [u8; 6],
}

impl Inner {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn check_open(&self) -> std::io::Result<()> {
        if self.is_closed() { Err(stack_closed()) } else { Ok(()) }
    }

    fn now(&self) -> SmolInstant {
        SmolInstant::from_micros(i64::try_from(self.epoch.elapsed().as_micros()).unwrap_or(i64::MAX))
    }

    fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    /// Waits for the poll thread's next pass, at most 100 ms. True when `deadline_nanos` had already
    /// passed, without waiting.
    fn wait(&self, core: &mut MutexGuard<'_, Core>, deadline_nanos: Option<u64>) -> bool {
        let slice = match deadline_nanos {
            None => WAIT_SLICE_MILLIS,
            Some(deadline) => match remaining_millis(deadline) {
                0 => return true,
                left => left.min(WAIT_SLICE_MILLIS),
            },
        };
        self.events.wait_for(core, Duration::from_millis(slice));
        false
    }

    fn shut_down(&self) -> bool {
        let first = !self.closed.swap(true, Ordering::AcqRel);
        if first {
            self.link.close();
        }
        self.events.notify_all();
        self.wake();
        first
    }

    fn fail(&self, message: &str) {
        if self.shut_down() {
            warn!("{message}");
            (self.diag)(message);
        }
    }

    fn bind_address(&self, ip: IpAddr) -> std::io::Result<Option<IpAddress>> {
        if ip.is_unspecified() {
            return Ok(None);
        }
        match ip {
            IpAddr::V6(v6) if v6 == self.host_address => Ok(Some(IpAddress::Ipv6(v6))),
            _ => Err(Error::new(
                ErrorKind::AddrNotAvailable,
                format!("{ip} is not the NCM host address {}", self.host_address),
            )),
        }
    }
}

#[derive(Clone, Copy)]
enum Protocol {
    Tcp,
    Udp,
}

struct Listener {
    endpoint: IpListenEndpoint,
    listening: Vec<SocketHandle>,
    pending: VecDeque<(SocketHandle, SmolInstant)>,
}

struct UdpEntry {
    handle: SocketHandle,
    endpoint: IpListenEndpoint,
    rx_bytes: usize,
}

struct Core {
    iface: Interface,
    device: LinkDevice,
    sockets: SocketSet<'static>,
    listeners: HashMap<u64, Listener>,
    udp: HashMap<u64, UdpEntry>,
    orphans: Vec<(SocketHandle, SmolInstant)>,
    next_id: u64,
    next_ephemeral: u16,
}

impl Core {
    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn tcp_port_in_use(&self, port: u16) -> bool {
        self.listeners.values().any(|listener| listener.endpoint.port == port)
            || self.sockets.iter().any(|(_, socket)| {
                if let Socket::Tcp(tcp) = socket {
                    tcp.listen_endpoint().port == port || tcp.local_endpoint().is_some_and(|local| local.port == port)
                } else {
                    false
                }
            })
    }

    fn udp_port_in_use(&self, port: u16) -> bool {
        self.udp.values().any(|entry| entry.endpoint.port == port)
    }

    fn ephemeral_port(&mut self, protocol: Protocol) -> std::io::Result<u16> {
        for _ in EPHEMERAL_FIRST..=EPHEMERAL_LAST {
            let port = self.next_ephemeral;
            self.next_ephemeral = if port == EPHEMERAL_LAST {
                EPHEMERAL_FIRST
            } else {
                port + 1
            };
            let used = match protocol {
                Protocol::Tcp => self.tcp_port_in_use(port),
                Protocol::Udp => self.udp_port_in_use(port),
            };
            if !used {
                return Ok(port);
            }
        }
        Err(Error::new(ErrorKind::AddrInUse, "no free ephemeral port"))
    }

    /// Keeps every listener at its backlog of listening sockets, retires dead handshakes and closed
    /// orphans.
    fn service(&mut self, now: SmolInstant) -> bool {
        let Core {
            sockets,
            listeners,
            orphans,
            ..
        } = self;
        let mut dead = Vec::new();
        let mut handed_over = false;
        for listener in listeners.values_mut() {
            let mut still_listening = Vec::with_capacity(LISTEN_BACKLOG);
            for handle in listener.listening.drain(..) {
                if sockets.get::<tcp::Socket>(handle).state() == tcp::State::Listen {
                    still_listening.push(handle);
                } else {
                    listener.pending.push_back((handle, now));
                    handed_over = true;
                }
            }
            listener.listening = still_listening;
            while listener.listening.len() < LISTEN_BACKLOG {
                match listening_socket(sockets, listener.endpoint) {
                    Some(handle) => listener.listening.push(handle),
                    None => break,
                }
            }
            listener.pending.retain(|&(handle, since)| {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                match socket.state() {
                    tcp::State::Listen | tcp::State::Closed | tcp::State::TimeWait => {
                        dead.push(handle);
                        false
                    }
                    tcp::State::SynReceived if now >= since + SYN_RECEIVED_TIMEOUT => {
                        socket.abort();
                        orphans.push((handle, now));
                        false
                    }
                    _ => true,
                }
            });
        }
        orphans.retain(|&(handle, since)| {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            let finished = match socket.state() {
                tcp::State::Closed => socket.remote_endpoint().is_none(),
                tcp::State::TimeWait => true,
                _ => false,
            };
            if finished || now >= since + ORPHAN_LINGER {
                dead.push(handle);
                false
            } else {
                true
            }
        });
        let changed = handed_over || !dead.is_empty();
        for handle in dead {
            sockets.remove(handle);
        }
        changed
    }
}

fn tcp_socket() -> tcp::Socket<'static> {
    tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; TCP_RX_BUFFER_BYTES]),
        tcp::SocketBuffer::new(vec![0; TCP_TX_BUFFER_BYTES]),
    )
}

fn listening_socket(sockets: &mut SocketSet<'static>, endpoint: IpListenEndpoint) -> Option<SocketHandle> {
    let mut socket = tcp_socket();
    socket.listen(endpoint).ok()?;
    Some(sockets.add(socket))
}

fn udp_socket(endpoint: IpListenEndpoint, rx_bytes: usize) -> std::io::Result<udp::Socket<'static>> {
    let rx_slots = (rx_bytes / UDP_RX_BYTES_PER_SLOT).max(UDP_MIN_RX_SLOTS);
    let mut socket = udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; rx_slots], vec![0; rx_bytes]),
        udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; UDP_TX_SLOTS],
            vec![0; UDP_TX_BUFFER_BYTES],
        ),
    );
    socket
        .bind(endpoint)
        .map_err(|error| Error::new(ErrorKind::InvalidInput, format!("cannot bind UDP {endpoint}: {error}")))?;
    Ok(socket)
}

fn stack_closed() -> Error {
    Error::new(ErrorKind::NotConnected, "NCM network stack is closed")
}

fn socket_closed() -> Error {
    Error::new(ErrorKind::NotConnected, "socket closed")
}

fn remote_endpoint(addr: SocketAddr) -> std::io::Result<IpEndpoint> {
    match addr {
        SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_none() && !v6.ip().is_unspecified() => {
            Ok(IpEndpoint::new(IpAddress::Ipv6(*v6.ip()), v6.port()))
        }
        _ => Err(Error::new(
            ErrorKind::NetworkUnreachable,
            format!("{addr} is not reachable over the IPv6-only NCM link"),
        )),
    }
}

fn socket_addr(endpoint: IpEndpoint) -> SocketAddr {
    match endpoint.addr {
        IpAddress::Ipv6(ip) => SocketAddr::V6(SocketAddrV6::new(ip, endpoint.port, 0, 0)),
        IpAddress::Ipv4(ip) => SocketAddr::new(IpAddr::V4(ip), endpoint.port),
    }
}

fn poll_wait(duration: Option<SmolDuration>) -> Duration {
    duration.map_or(POLL_MAX_WAIT, |delay| {
        Duration::from_micros(delay.total_micros()).min(POLL_MAX_WAIT)
    })
}

fn mac_string(mac: &[u8]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn ipv6_payload_bytes(frame: &[u8]) -> Option<usize> {
    if frame.get(12..ETHERNET_HEADER_BYTES)? != ETHERTYPE_IPV6 {
        return None;
    }
    Some(frame.len() - ETHERNET_HEADER_BYTES)
}

struct DoneSignal(Sender<()>);

impl Drop for DoneSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn run_poll(inner: &Inner, frames_in: &Receiver<Vec<u8>>, wake: &Receiver<()>, tx_stalled: &AtomicBool) {
    while !inner.is_closed() {
        let delay = {
            let mut core = inner.core.lock();
            let now = inner.now();
            let core = &mut *core;
            let polled = core.iface.poll(now, &mut core.device, &mut core.sockets);
            let serviced = core.service(now);
            let delay = core.iface.poll_delay(now, &core.sockets);
            if polled == PollResult::SocketStateChanged || serviced {
                inner.events.notify_all();
            }
            delay
        };
        let mut wait = poll_wait(delay);
        if wait.is_zero() && tx_stalled.load(Ordering::Acquire) {
            wait = POLL_MAX_WAIT;
        }
        if wait.is_zero() {
            continue;
        }
        let mut select = Select::new();
        select.recv(frames_in);
        let wake_index = select.recv(wake);
        if select.ready_timeout(wait) == Ok(wake_index) {
            let _ = wake.try_recv();
        }
    }
}

fn run_link_in(inner: &Inner, frames_in: &Sender<Vec<u8>>) {
    let mut logged_inbound = false;
    while !inner.is_closed() {
        let frame = match inner.link.recv(LINK_RECV_POLL_MILLIS) {
            Ok(Some(frame)) => frame,
            Ok(None) | Err(UsbError::TimedOut(_)) => continue,
            Err(error) => {
                if !inner.is_closed() {
                    inner.fail(&format!("ncm netstack stopped: {error}"));
                }
                return;
            }
        };
        let Some(payload_bytes) = ipv6_payload_bytes(&frame) else {
            continue;
        };
        if !logged_inbound {
            logged_inbound = true;
            info!(
                "ncm first inbound ipv6 bytes={} peer={}",
                payload_bytes,
                mac_string(frame.get(6..12).unwrap_or_default())
            );
        }
        let mut pending = frame;
        loop {
            match frames_in.send_timeout(pending, POLL_MAX_WAIT) {
                Ok(()) => break,
                Err(SendTimeoutError::Timeout(frame)) => {
                    if inner.is_closed() {
                        return;
                    }
                    pending = frame;
                }
                Err(SendTimeoutError::Disconnected(_)) => return,
            }
        }
    }
}

fn run_link_out(inner: &Inner, frames_out: &Receiver<Vec<u8>>, tx_stalled: &AtomicBool) {
    let mut logged_outbound = false;
    let mut logged_not_ready = false;
    while !inner.is_closed() {
        let frame = match frames_out.recv_timeout(POLL_MAX_WAIT) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if frames_out.len() <= TX_QUEUE_FRAMES / 2 && tx_stalled.swap(false, Ordering::AcqRel) {
            inner.wake();
        }
        if !logged_outbound {
            logged_outbound = true;
            let destination = frame.get(..6).unwrap_or_default();
            info!(
                "ncm first outbound ipv6 bytes={} destination={} multicast={}",
                frame.len().saturating_sub(ETHERNET_HEADER_BYTES),
                mac_string(destination),
                destination.first().is_some_and(|byte| byte & 1 == 1)
            );
        }
        match inner.link.send(&frame, WRITE_TIMEOUT_MILLIS) {
            Ok(()) => logged_not_ready = false,
            Err(UsbError::TimedOut(_)) => {
                if !logged_not_ready {
                    logged_not_ready = true;
                    info!("ncm bulk-out not ready; dropping frames until it accepts them");
                }
            }
            Err(error) => {
                if !inner.is_closed() {
                    inner.fail(&format!("ncm netstack stopped: {error}"));
                }
                return;
            }
        }
    }
}

struct LinkDevice {
    rx: Receiver<Vec<u8>>,
    tx: Sender<Vec<u8>>,
    tx_stalled: Arc<AtomicBool>,
}

struct LinkRxToken(Vec<u8>);

struct LinkTxToken<'a>(&'a Sender<Vec<u8>>);

impl RxToken for LinkRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

impl TxToken for LinkTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        let _ = self.0.try_send(frame);
        result
    }
}

impl Device for LinkDevice {
    type RxToken<'a>
        = LinkRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = LinkTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.rx.try_recv().ok()?;
        Some((LinkRxToken(frame), LinkTxToken(&self.tx)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        if self.tx.len() >= TX_QUEUE_FRAMES {
            self.tx_stalled.store(true, Ordering::Release);
            return None;
        }
        Some(LinkTxToken(&self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = IP_MTU + ETHERNET_HEADER_BYTES;
        capabilities
    }
}

struct NcmTcpListen {
    inner: Arc<Inner>,
    id: u64,
    local: SocketAddr,
    closed: AtomicBool,
}

impl TcpListen for NcmTcpListen {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        if self.closed.load(Ordering::Acquire) {
            return Err(socket_closed());
        }
        Ok(self.local)
    }

    fn accept(&self, timeout_millis: u64) -> std::io::Result<Option<Box<dyn TcpConn>>> {
        let deadline = (timeout_millis != NO_TIMEOUT_MILLIS).then(|| deadline_after_millis(timeout_millis));
        let inner = &self.inner;
        let mut core = inner.core.lock();
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(socket_closed());
            }
            inner.check_open()?;
            let Core { sockets, listeners, .. } = &mut *core;
            let listener = listeners.get_mut(&self.id).ok_or_else(socket_closed)?;
            let ready = listener.pending.iter().position(|&(handle, _)| {
                !matches!(
                    sockets.get::<tcp::Socket>(handle).state(),
                    tcp::State::SynReceived | tcp::State::Listen | tcp::State::Closed | tcp::State::TimeWait
                )
            });
            if let Some((handle, _)) = ready.and_then(|index| listener.pending.remove(index)) {
                let socket = sockets.get_mut::<tcp::Socket>(handle);
                if let (Some(local), Some(peer)) = (socket.local_endpoint(), socket.remote_endpoint()) {
                    socket.set_timeout(None);
                    drop(core);
                    return Ok(Some(Box::new(NcmTcpConn::new(
                        inner.clone(),
                        handle,
                        socket_addr(local),
                        socket_addr(peer),
                    ))));
                }
                socket.abort();
                let now = inner.now();
                core.orphans.push((handle, now));
                continue;
            }
            if inner.wait(&mut core, deadline) {
                return Ok(None);
            }
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = &self.inner;
        let mut core = inner.core.lock();
        if let Some(listener) = core.listeners.remove(&self.id) {
            for handle in listener.listening {
                core.sockets.remove(handle);
            }
            let now = inner.now();
            for (handle, _) in listener.pending {
                core.sockets.get_mut::<tcp::Socket>(handle).abort();
                core.orphans.push((handle, now));
            }
        }
        drop(core);
        inner.events.notify_all();
        inner.wake();
    }
}

impl Drop for NcmTcpListen {
    fn drop(&mut self) {
        TcpListen::close(self);
    }
}

struct NcmTcpConn {
    inner: Arc<Inner>,
    handle: SocketHandle,
    local: SocketAddr,
    peer: SocketAddr,
    read_timeout_millis: AtomicU64,
    shut: AtomicBool,
    linger_zero: AtomicBool,
}

impl NcmTcpConn {
    fn new(inner: Arc<Inner>, handle: SocketHandle, local: SocketAddr, peer: SocketAddr) -> Self {
        Self {
            inner,
            handle,
            local,
            peer,
            read_timeout_millis: AtomicU64::new(0),
            shut: AtomicBool::new(false),
            linger_zero: AtomicBool::new(false),
        }
    }

    fn with_socket<R>(&self, f: impl FnOnce(&mut tcp::Socket<'static>) -> R) -> std::io::Result<R> {
        self.inner.check_open()?;
        let mut core = self.inner.core.lock();
        let result = f(core.sockets.get_mut::<tcp::Socket>(self.handle));
        drop(core);
        self.inner.wake();
        Ok(result)
    }
}

impl TcpConn for NcmTcpConn {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.peer)
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let deadline = match self.read_timeout_millis.load(Ordering::Acquire) {
            0 => None,
            millis => Some(deadline_after_millis(millis)),
        };
        let inner = &self.inner;
        let mut core = inner.core.lock();
        loop {
            inner.check_open()?;
            if self.shut.load(Ordering::Acquire) {
                return Ok(0);
            }
            let socket = core.sockets.get_mut::<tcp::Socket>(self.handle);
            let queued_before = socket.recv_queue();
            let capacity = socket.recv_capacity();
            match socket.recv_slice(buf) {
                Ok(0) => {}
                Ok(read) => {
                    drop(core);
                    if queued_before >= capacity / 2 {
                        inner.wake();
                    }
                    return Ok(read);
                }
                Err(tcp::RecvError::Finished) => return Ok(0),
                Err(tcp::RecvError::InvalidState) => {
                    return Err(Error::new(ErrorKind::ConnectionReset, "connection reset"));
                }
            }
            if inner.wait(&mut core, deadline) {
                return Err(Error::new(ErrorKind::TimedOut, "read timed out"));
            }
        }
    }

    fn write_all(&self, data: &[u8]) -> std::io::Result<()> {
        let inner = &self.inner;
        let mut written = 0;
        let mut core = inner.core.lock();
        while written < data.len() {
            inner.check_open()?;
            if self.shut.load(Ordering::Acquire) {
                return Err(Error::new(ErrorKind::BrokenPipe, "socket is shut down"));
            }
            let socket = core.sockets.get_mut::<tcp::Socket>(self.handle);
            if !socket.may_send() {
                return Err(match socket.state() {
                    tcp::State::Closed => Error::new(ErrorKind::ConnectionReset, "connection reset"),
                    _ => Error::new(ErrorKind::BrokenPipe, "connection closed for sending"),
                });
            }
            let sent = socket.send_slice(data.get(written..).unwrap_or_default()).unwrap_or(0);
            if sent > 0 {
                written += sent;
                inner.wake();
                continue;
            }
            inner.wait(&mut core, None);
        }
        Ok(())
    }

    fn set_read_timeout_millis(&self, timeout_millis: Option<u64>) -> std::io::Result<()> {
        self.read_timeout_millis
            .store(timeout_millis.unwrap_or(0), Ordering::Release);
        Ok(())
    }

    fn set_nodelay(&self, on: bool) -> std::io::Result<()> {
        self.with_socket(|socket| socket.set_nagle_enabled(!on))
    }

    /// With `on`, probes after 10 s idle and gives up after 19 s of silence, the timing OsNetStack
    /// applies through TcpLiveness.
    fn set_keepalive(&self, on: bool) -> std::io::Result<()> {
        self.with_socket(|socket| {
            socket.set_keep_alive(on.then_some(KEEPALIVE_IDLE));
            socket.set_timeout(on.then_some(KEEPALIVE_DEAD_AFTER));
        })
    }

    fn set_linger_zero(&self) -> std::io::Result<()> {
        self.linger_zero.store(true, Ordering::Release);
        Ok(())
    }

    fn shutdown(&self) {
        if self.shut.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = &self.inner;
        let mut core = inner.core.lock();
        core.sockets.get_mut::<tcp::Socket>(self.handle).close();
        drop(core);
        inner.events.notify_all();
        inner.wake();
    }
}

impl Drop for NcmTcpConn {
    fn drop(&mut self) {
        let inner = &self.inner;
        let mut core = inner.core.lock();
        let socket = core.sockets.get_mut::<tcp::Socket>(self.handle);
        if self.linger_zero.load(Ordering::Acquire) {
            socket.abort();
        } else {
            socket.close();
        }
        let now = inner.now();
        core.orphans.push((self.handle, now));
        drop(core);
        inner.wake();
    }
}

struct NcmUdpSock {
    inner: Arc<Inner>,
    id: u64,
    local: SocketAddr,
    closed: AtomicBool,
}

impl NcmUdpSock {
    fn check_open(&self) -> std::io::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(socket_closed());
        }
        self.inner.check_open()
    }
}

impl UdpSock for NcmUdpSock {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.check_open()?;
        Ok(self.local)
    }

    fn recv_from(&self, buf: &mut [u8], timeout_millis: u64) -> std::io::Result<Option<(usize, SocketAddr)>> {
        let deadline = (timeout_millis != NO_TIMEOUT_MILLIS).then(|| deadline_after_millis(timeout_millis));
        let inner = &self.inner;
        let mut core = inner.core.lock();
        loop {
            self.check_open()?;
            let Core { sockets, udp, .. } = &mut *core;
            let entry = udp.get(&self.id).ok_or_else(socket_closed)?;
            if let Ok((payload, meta)) = sockets.get_mut::<udp::Socket>(entry.handle).recv() {
                let length = payload.len().min(buf.len());
                buf[..length].copy_from_slice(&payload[..length]);
                return Ok(Some((length, socket_addr(meta.endpoint))));
            }
            if inner.wait(&mut core, deadline) {
                return Ok(None);
            }
        }
    }

    fn send_to(&self, data: &[u8], to: SocketAddr) -> std::io::Result<usize> {
        self.check_open()?;
        let endpoint = remote_endpoint(to)?;
        if data.len() > UDP_MAX_PAYLOAD_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "datagram of {} bytes exceeds the NCM limit of {UDP_MAX_PAYLOAD_BYTES}",
                    data.len()
                ),
            ));
        }
        let deadline = deadline_after_millis(UDP_SEND_BLOCK_MILLIS);
        let inner = &self.inner;
        let mut core = inner.core.lock();
        loop {
            self.check_open()?;
            let Core { sockets, udp, .. } = &mut *core;
            let entry = udp.get(&self.id).ok_or_else(socket_closed)?;
            match sockets.get_mut::<udp::Socket>(entry.handle).send_slice(data, endpoint) {
                Ok(()) => {
                    drop(core);
                    inner.wake();
                    return Ok(data.len());
                }
                Err(udp::SendError::BufferFull) => {}
                Err(udp::SendError::Unaddressable) => {
                    return Err(Error::new(ErrorKind::AddrNotAvailable, format!("cannot send to {to}")));
                }
            }
            inner.wake();
            if inner.wait(&mut core, Some(deadline)) {
                return Err(Error::new(ErrorKind::WouldBlock, "UDP send buffer is full"));
            }
        }
    }

    /// Replaces the socket with one of the new size; datagrams queued in the old one are dropped.
    fn set_recv_buffer_bytes(&self, bytes: usize) -> std::io::Result<usize> {
        self.check_open()?;
        let size = bytes.clamp(UDP_MIN_RX_BUFFER_BYTES, UDP_MAX_RX_BUFFER_BYTES);
        let mut core = self.inner.core.lock();
        let Core { sockets, udp, .. } = &mut *core;
        let entry = udp.get_mut(&self.id).ok_or_else(socket_closed)?;
        if entry.rx_bytes != size {
            let replacement = sockets.add(udp_socket(entry.endpoint, size)?);
            sockets.remove(std::mem::replace(&mut entry.handle, replacement));
            entry.rx_bytes = size;
        }
        Ok(size)
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = &self.inner;
        let mut core = inner.core.lock();
        if let Some(entry) = core.udp.remove(&self.id) {
            core.sockets.remove(entry.handle);
        }
        drop(core);
        inner.events.notify_all();
    }
}

impl Drop for NcmUdpSock {
    fn drop(&mut self) {
        UdpSock::close(self);
    }
}

#[cfg(test)]
mod tests {
    use cars_core::no_diag;

    use super::*;

    const MAC_A: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
    const MAC_B: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
    const MEM_LINK_FRAMES: usize = 4_096;

    struct MemLink {
        mac: [u8; 6],
        tx: Sender<Vec<u8>>,
        rx: Receiver<Vec<u8>>,
        closed: AtomicBool,
        nak_frames: Mutex<usize>,
    }

    impl EthernetLink for MemLink {
        fn host_mac(&self) -> Option<[u8; 6]> {
            Some(self.mac)
        }

        fn send(&self, frame: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(UsbError::DeviceUnavailable("link closed".into()));
            }
            {
                let mut naks = self.nak_frames.lock();
                if *naks > 0 {
                    *naks -= 1;
                    return Err(UsbError::TimedOut("bulk-out NAK".into()));
                }
            }
            self.tx
                .send_timeout(frame.to_vec(), Duration::from_millis(timeout_millis))
                .map_err(|_| UsbError::TimedOut("peer queue full".into()))
        }

        fn recv(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(UsbError::DeviceUnavailable("link closed".into()));
            }
            match self.rx.recv_timeout(Duration::from_millis(timeout_millis)) {
                Ok(frame) => Ok(Some(frame)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Err(UsbError::DeviceUnavailable("peer gone".into())),
            }
        }

        fn link_opened_at_nanos(&self) -> Option<u64> {
            None
        }

        fn traffic_summary(&self, _air_play_port: Option<u16>) -> String {
            String::new()
        }

        fn connection_attempt_since(&self, _port: u16, _since_nanos: u64) -> bool {
            false
        }

        fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }
    }

    struct Pair {
        a: Arc<NcmNetStack>,
        b: Arc<NcmNetStack>,
        link_a: Arc<MemLink>,
        inject_a: Sender<Vec<u8>>,
    }

    fn link_pair(nak_a: usize) -> (Arc<MemLink>, Arc<MemLink>, Sender<Vec<u8>>) {
        let (to_a, from_b) = crossbeam_channel::bounded(MEM_LINK_FRAMES);
        let (to_b, from_a) = crossbeam_channel::bounded(MEM_LINK_FRAMES);
        let a = Arc::new(MemLink {
            mac: MAC_A,
            tx: to_b,
            rx: from_b,
            closed: AtomicBool::new(false),
            nak_frames: Mutex::new(nak_a),
        });
        let b = Arc::new(MemLink {
            mac: MAC_B,
            tx: to_a.clone(),
            rx: from_a,
            closed: AtomicBool::new(false),
            nak_frames: Mutex::new(0),
        });
        (a, b, to_a)
    }

    fn pair_with(nak_a: usize, before_b: impl FnOnce(&Sender<Vec<u8>>)) -> Pair {
        let (link_a, link_b, inject_a) = link_pair(nak_a);
        let a = NcmNetStack::start(link_a.clone(), MAC_A, no_diag()).unwrap();
        before_b(&inject_a);
        let b = NcmNetStack::start(link_b, MAC_B, no_diag()).unwrap();
        Pair { a, b, link_a, inject_a }
    }

    fn pair() -> Pair {
        pair_with(0, |_| {})
    }

    fn any_port(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port)
    }

    fn at(stack: &NcmNetStack, port: u16) -> SocketAddr {
        SocketAddr::V6(SocketAddrV6::new(stack.host_address(), port, 0, 0))
    }

    fn connected(pair: &Pair) -> (Arc<dyn TcpConn>, Arc<dyn TcpConn>) {
        let listener = pair.b.tcp_listen(any_port(0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = pair.a.tcp_connect(None, at(&pair.b, port), 10_000).unwrap();
        let server = listener.accept(10_000).unwrap().unwrap();
        (Arc::from(client), Arc::from(server))
    }

    struct Pattern(u64);

    impl Pattern {
        fn fill(&mut self, buf: &mut [u8]) {
            for byte in buf {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                *byte = self.0 as u8;
            }
        }
    }

    fn fnv1a(hash: u64, data: &[u8]) -> u64 {
        data.iter().fold(hash, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

    fn send_pattern(conn: &dyn TcpConn, total: usize, seed: u64) -> u64 {
        let mut pattern = Pattern(seed);
        let mut chunk = vec![0; 64 * 1024];
        let mut hash = FNV_OFFSET;
        let mut sent = 0;
        while sent < total {
            let length = chunk.len().min(total - sent);
            pattern.fill(&mut chunk[..length]);
            hash = fnv1a(hash, &chunk[..length]);
            conn.write_all(&chunk[..length]).unwrap();
            sent += length;
        }
        hash
    }

    fn recv_exact(conn: &dyn TcpConn, total: usize) -> u64 {
        let mut buf = vec![0; 64 * 1024];
        let mut hash = FNV_OFFSET;
        let mut received = 0;
        while received < total {
            let read = conn.read(&mut buf).unwrap();
            assert!(read > 0, "stream ended after {received} of {total} bytes");
            hash = fnv1a(hash, &buf[..read]);
            received += read;
        }
        hash
    }

    fn transfer_both_ways(client: &Arc<dyn TcpConn>, server: &Arc<dyn TcpConn>, total: usize) {
        let threads = [
            (client.clone(), server.clone(), 1_u64),
            (server.clone(), client.clone(), 2_u64),
        ]
        .map(|(writer, reader, seed)| {
            let sender = std::thread::spawn(move || send_pattern(&*writer, total, seed));
            let receiver = std::thread::spawn(move || recv_exact(&*reader, total));
            (sender, receiver)
        });
        for (sender, receiver) in threads {
            assert_eq!(sender.join().unwrap(), receiver.join().unwrap());
        }
    }

    #[test]
    fn eui64_link_local_follows_the_mac() {
        assert_eq!(
            eui64_link_local([0x02, 0x00, 0x00, 0x00, 0x00, 0x0a]),
            "fe80::ff:fe00:a".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(
            eui64_link_local([0x5c, 0x1b, 0xf4, 0x12, 0x34, 0x56]),
            "fe80::5e1b:f4ff:fe12:3456".parse::<Ipv6Addr>().unwrap()
        );
    }

    #[test]
    fn start_uses_a_given_address_and_scope_zero() {
        let (link, _peer, _inject) = link_pair(0);
        let address = "fe80::1234".parse().unwrap();
        let stack = NcmNetStack::start_with_address(link, MAC_A, Some(address), no_diag()).unwrap();
        assert_eq!(stack.host_address(), address);
        assert_eq!(stack.scope_id(), 0);
        assert_eq!(stack.host_mac(), MAC_A);
        stack.close();
    }

    #[test]
    fn multicast_host_mac_is_refused() {
        let (link, _peer, _inject) = link_pair(0);
        let error = NcmNetStack::start(link, [0x33, 0x33, 0, 0, 0, 1], no_diag())
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn tcp_connect_and_accept_exchange_data() {
        let pair = pair();
        let listener = pair.b.tcp_listen(any_port(7000)).unwrap();
        assert_eq!(listener.local_addr().unwrap(), any_port(7000));
        let client = pair.a.tcp_connect(None, at(&pair.b, 7000), 10_000).unwrap();
        let server = listener.accept(10_000).unwrap().unwrap();
        assert_eq!(server.peer_addr().unwrap(), client.local_addr().unwrap());
        assert_eq!(client.peer_addr().unwrap(), at(&pair.b, 7000));
        assert_eq!(server.local_addr().unwrap(), at(&pair.b, 7000));
        client.set_nodelay(true).unwrap();
        client.set_keepalive(true).unwrap();

        client.write_all(b"GET /info RTSP/1.0\r\n\r\n").unwrap();
        let mut buf = [0; 64];
        let read = server.read(&mut buf).unwrap();
        assert_eq!(&buf[..read], b"GET /info RTSP/1.0\r\n\r\n");
        server.write_all(b"RTSP/1.0 200 OK\r\n\r\n").unwrap();
        let read = client.read(&mut buf).unwrap();
        assert_eq!(&buf[..read], b"RTSP/1.0 200 OK\r\n\r\n");
    }

    #[test]
    fn a_connect_from_the_scoped_host_address_reaches_a_scoped_peer() {
        let pair = pair();
        let listener = pair.b.tcp_listen(any_port(7001)).unwrap();
        let local = ScopedAddress::new(IpAddr::V6(pair.a.host_address()), 7);
        let SocketAddr::V6(mut remote) = at(&pair.b, 7001) else {
            unreachable!()
        };
        remote.set_scope_id(7);

        let client = pair.a.tcp_connect(Some(local), SocketAddr::V6(remote), 10_000).unwrap();
        let server = listener.accept(10_000).unwrap().unwrap();

        assert_eq!(server.peer_addr().unwrap().ip(), IpAddr::V6(pair.a.host_address()));
        assert_eq!(client.peer_addr().unwrap(), at(&pair.b, 7001));
    }

    #[test]
    fn tcp_transfers_16_mib_each_way_intact() {
        let pair = pair();
        let (client, server) = connected(&pair);
        transfer_both_ways(&client, &server, 16 * 1024 * 1024);
    }

    #[test]
    fn concurrent_connections_stay_separate() {
        let pair = pair();
        let listener: Arc<dyn TcpListen> = Arc::from(pair.b.tcp_listen(any_port(7100)).unwrap());
        let echo = {
            let listener = listener.clone();
            std::thread::spawn(move || {
                let mut workers = Vec::new();
                for _ in 0..8 {
                    let conn: Arc<dyn TcpConn> = Arc::from(listener.accept(10_000).unwrap().unwrap());
                    workers.push(std::thread::spawn(move || {
                        let mut buf = vec![0; 16 * 1024];
                        loop {
                            let read = conn.read(&mut buf).unwrap();
                            if read == 0 {
                                break;
                            }
                            conn.write_all(&buf[..read]).unwrap();
                        }
                        conn.shutdown();
                    }));
                }
                for worker in workers {
                    worker.join().unwrap();
                }
            })
        };
        let clients: Vec<_> = (0..8_u64)
            .map(|seed| {
                let conn: Arc<dyn TcpConn> = Arc::from(pair.a.tcp_connect(None, at(&pair.b, 7100), 10_000).unwrap());
                std::thread::spawn(move || {
                    let total = 1024 * 1024;
                    let writer = {
                        let conn = conn.clone();
                        std::thread::spawn(move || send_pattern(&*conn, total, seed + 10))
                    };
                    let echoed = recv_exact(&*conn, total);
                    assert_eq!(writer.join().unwrap(), echoed);
                    conn.shutdown();
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }
        echo.join().unwrap();
    }

    #[test]
    fn udp_datagrams_flow_both_ways() {
        let pair = pair();
        let a = pair.a.udp_bind(any_port(0)).unwrap();
        let b = pair.b.udp_bind(any_port(6000)).unwrap();
        assert_eq!(b.local_addr().unwrap(), any_port(6000));
        let a_port = a.local_addr().unwrap().port();
        assert!(a_port >= EPHEMERAL_FIRST);

        let mut buf = [0; 2048];
        for index in 0..20_u8 {
            assert_eq!(a.send_to(&[index; 100], at(&pair.b, 6000)).unwrap(), 100);
        }
        for index in 0..20_u8 {
            let (length, from) = b.recv_from(&mut buf, 5_000).unwrap().unwrap();
            assert_eq!(&buf[..length], &[index; 100]);
            assert_eq!(from, at(&pair.a, a_port));
        }
        b.send_to(&[7; UDP_MAX_PAYLOAD_BYTES], at(&pair.a, a_port)).unwrap();
        let (length, from) = a.recv_from(&mut buf, 5_000).unwrap().unwrap();
        assert_eq!(length, UDP_MAX_PAYLOAD_BYTES);
        assert_eq!(from, at(&pair.b, 6000));

        b.send_to(&[1; 64], at(&pair.a, a_port)).unwrap();
        let mut small = [0; 16];
        assert_eq!(a.recv_from(&mut small, 5_000).unwrap().unwrap().0, 16);

        assert!(a.recv_from(&mut buf, 50).unwrap().is_none());
        let too_big = a
            .send_to(&[0; UDP_MAX_PAYLOAD_BYTES + 1], at(&pair.b, 6000))
            .unwrap_err();
        assert_eq!(too_big.kind(), ErrorKind::InvalidInput);
        let v4 = a.send_to(&[0; 4], "192.0.2.1:9".parse().unwrap()).unwrap_err();
        assert_eq!(v4.kind(), ErrorKind::NetworkUnreachable);
        assert_eq!(
            pair.b.udp_bind(any_port(6000)).err().unwrap().kind(),
            ErrorKind::AddrInUse
        );
    }

    #[test]
    fn udp_receive_buffer_can_grow() {
        let pair = pair();
        let a = pair.a.udp_bind(any_port(0)).unwrap();
        let b = pair.b.udp_bind(any_port(0)).unwrap();
        assert_eq!(b.set_recv_buffer_bytes(1024 * 1024).unwrap(), 1024 * 1024);
        assert_eq!(b.set_recv_buffer_bytes(1).unwrap(), UDP_MIN_RX_BUFFER_BYTES);
        let port = b.local_addr().unwrap().port();
        a.send_to(b"after resize", at(&pair.b, port)).unwrap();
        let mut buf = [0; 64];
        let (length, _) = b.recv_from(&mut buf, 5_000).unwrap().unwrap();
        assert_eq!(&buf[..length], b"after resize");
    }

    #[test]
    fn closed_udp_socket_fails() {
        let pair = pair();
        let sock: Arc<dyn UdpSock> = Arc::from(pair.a.udp_bind(any_port(0)).unwrap());
        let receiver = {
            let sock = sock.clone();
            std::thread::spawn(move || sock.recv_from(&mut [0; 16], NO_TIMEOUT_MILLIS))
        };
        std::thread::sleep(Duration::from_millis(50));
        sock.close();
        assert_eq!(receiver.join().unwrap().unwrap_err().kind(), ErrorKind::NotConnected);
        assert!(sock.local_addr().is_err());
    }

    #[test]
    fn accept_times_out_without_a_connection() {
        let pair = pair();
        let listener = pair.b.tcp_listen(any_port(0)).unwrap();
        let started = Instant::now();
        assert!(listener.accept(200).unwrap().is_none());
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(190), "{waited:?}");
        assert!(waited < Duration::from_secs(2), "{waited:?}");
        assert!(listener.accept(0).unwrap().is_none());
    }

    #[test]
    fn read_timeout_surfaces_as_timed_out() {
        let pair = pair();
        let (client, _server) = connected(&pair);
        client.set_read_timeout_millis(Some(100)).unwrap();
        let error = client.read(&mut [0; 16]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn shutdown_unblocks_a_blocked_reader() {
        let pair = pair();
        let (client, _server) = connected(&pair);
        let reader = {
            let client = client.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                (client.read(&mut [0; 16]).unwrap(), started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        client.shutdown();
        client.shutdown();
        let (read, waited) = reader.join().unwrap();
        assert_eq!(read, 0);
        assert!(waited < Duration::from_secs(1), "{waited:?}");
        assert_eq!(client.write_all(b"x").unwrap_err().kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn peer_close_ends_the_stream() {
        let pair = pair();
        let (client, server) = connected(&pair);
        server.write_all(b"last words").unwrap();
        drop(server);
        let mut buf = [0; 64];
        let mut received = Vec::new();
        loop {
            let read = client.read(&mut buf).unwrap();
            if read == 0 {
                break;
            }
            received.extend_from_slice(&buf[..read]);
        }
        assert_eq!(received, b"last words");
    }

    #[test]
    fn linger_zero_close_resets_the_peer() {
        let pair = pair();
        let (client, server) = connected(&pair);
        server.set_linger_zero().unwrap();
        drop(server);
        let error = client.read(&mut [0; 16]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);
    }

    #[test]
    fn closed_listener_refuses_new_connections() {
        let pair = pair();
        let listener = pair.b.tcp_listen(any_port(7200)).unwrap();
        let first = pair.a.tcp_connect(None, at(&pair.b, 7200), 10_000).unwrap();
        assert!(listener.accept(10_000).unwrap().is_some());
        listener.close();
        assert!(listener.accept(0).is_err());
        let started = Instant::now();
        let error = pair.a.tcp_connect(None, at(&pair.b, 7200), 10_000).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(first);
        let again = pair.b.tcp_listen(any_port(7200)).unwrap();
        drop(again);
    }

    #[test]
    fn listener_ports_conflict_and_ephemeral_ports_differ() {
        let pair = pair();
        let fixed = pair.a.tcp_listen(any_port(7300)).unwrap();
        assert_eq!(
            pair.a.tcp_listen(any_port(7300)).err().unwrap().kind(),
            ErrorKind::AddrInUse
        );
        let first = pair.a.tcp_listen(any_port(0)).unwrap();
        let second = pair.a.tcp_listen(any_port(0)).unwrap();
        assert_ne!(first.local_addr().unwrap().port(), second.local_addr().unwrap().port());
        let specific = pair.a.tcp_listen(at(&pair.a, 0)).unwrap();
        assert_eq!(specific.local_addr().unwrap().ip(), IpAddr::V6(pair.a.host_address()));
        let foreign = pair.a.tcp_listen("[fe80::99]:0".parse().unwrap()).err().unwrap();
        assert_eq!(foreign.kind(), ErrorKind::AddrNotAvailable);
        drop(fixed);
        assert!(pair.a.tcp_listen(any_port(7300)).is_ok());
    }

    #[test]
    fn listener_bound_to_the_host_address_accepts() {
        let pair = pair();
        let listener = pair.b.tcp_listen(at(&pair.b, 7400)).unwrap();
        let client = pair.a.tcp_connect(None, at(&pair.b, 7400), 10_000).unwrap();
        let server = listener.accept(10_000).unwrap().unwrap();
        client.write_all(b"ping").unwrap();
        let mut buf = [0; 4];
        assert_eq!(server.read(&mut buf).unwrap(), 4);
    }

    #[test]
    fn connect_to_a_closed_port_is_refused() {
        let pair = pair();
        let error = pair.a.tcp_connect(None, at(&pair.b, 7500), 10_000).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
        let v4 = pair
            .a
            .tcp_connect(None, "192.0.2.1:80".parse().unwrap(), 100)
            .err()
            .unwrap();
        assert_eq!(v4.kind(), ErrorKind::NetworkUnreachable);
    }

    #[test]
    fn connect_to_a_silent_peer_times_out() {
        let pair = pair();
        let started = Instant::now();
        let error = pair
            .a
            .tcp_connect(None, "[fe80::99]:80".parse().unwrap(), 300)
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    fn junk_frames() -> Vec<Vec<u8>> {
        let mut frames = vec![
            Vec::new(),
            vec![0xff; 5],
            [
                MAC_A.as_slice(),
                &[0x02, 0, 0, 0, 0, 0x99],
                &[0x86, 0xdd],
                &[0x60, 0, 0],
            ]
            .concat(),
            [MAC_A.as_slice(), &[0x02, 0, 0, 0, 0, 0x99], &[0x08, 0x00], &[0x45; 40]].concat(),
            [
                [0xff; 6].as_slice(),
                &[0x02, 0, 0, 0, 0, 0x99],
                &[0x86, 0xdd],
                &[0x60; 60],
            ]
            .concat(),
            [
                [0x33, 0x33, 0, 0, 0, 1].as_slice(),
                &[0x02, 0, 0, 0, 0, 0x99],
                &[0x86, 0xdd],
                &[0; 60],
            ]
            .concat(),
        ];
        let mut udp_from_stranger = Vec::new();
        udp_from_stranger.extend_from_slice(&MAC_A);
        udp_from_stranger.extend_from_slice(&[0x02, 0, 0, 0, 0, 0x99]);
        udp_from_stranger.extend_from_slice(&ETHERTYPE_IPV6);
        udp_from_stranger.extend_from_slice(&[0x60, 0, 0, 0, 0, 12, 17, 64]);
        udp_from_stranger.extend_from_slice(&"fe80::99".parse::<Ipv6Addr>().unwrap().octets());
        udp_from_stranger.extend_from_slice(&eui64_link_local(MAC_A).octets());
        udp_from_stranger.extend_from_slice(&[0x13, 0x88, 0x13, 0x88, 0, 12, 0, 0, 1, 2, 3, 4]);
        frames.push(udp_from_stranger);
        let mut random = vec![0; 1514];
        Pattern(99).fill(&mut random);
        random[..6].copy_from_slice(&MAC_A);
        random[12..14].copy_from_slice(&ETHERTYPE_IPV6);
        frames.push(random);
        frames
    }

    #[test]
    fn frames_before_neighbor_discovery_do_not_break_the_stack() {
        let pair = pair_with(0, |inject| {
            for frame in junk_frames() {
                inject.send(frame).unwrap();
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        for frame in junk_frames() {
            pair.inject_a.send(frame).unwrap();
        }
        let (client, server) = connected(&pair);
        client.write_all(b"still alive").unwrap();
        let mut buf = [0; 32];
        let read = server.read(&mut buf).unwrap();
        assert_eq!(&buf[..read], b"still alive");
        assert!(!pair.a.is_closed());
    }

    #[test]
    fn link_that_naks_at_first_still_connects() {
        let pair = pair_with(5, |_| {});
        let (client, server) = connected(&pair);
        server.write_all(b"opened").unwrap();
        let mut buf = [0; 16];
        let read = client.read(&mut buf).unwrap();
        assert_eq!(&buf[..read], b"opened");
        assert_eq!(*pair.link_a.nak_frames.lock(), 0);
    }

    #[test]
    fn close_stops_the_threads_and_fails_sockets() {
        let pair = pair();
        let (client, _server) = connected(&pair);
        let listener = pair.a.tcp_listen(any_port(0)).unwrap();
        let blocked = {
            let client = client.clone();
            std::thread::spawn(move || client.read(&mut [0; 16]))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        pair.a.close();
        pair.a.close();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(pair.a.is_closed());
        assert!(pair.link_a.closed.load(Ordering::Acquire));
        assert_eq!(blocked.join().unwrap().unwrap_err().kind(), ErrorKind::NotConnected);
        assert!(pair.a.threads.lock().is_empty());
        assert!(listener.accept(10).is_err());
        assert!(pair.a.tcp_listen(any_port(0)).is_err());
        drop(listener);
        drop(client);
        assert_eq!(Arc::strong_count(&pair.a.inner), 1);
    }

    #[test]
    fn link_failure_closes_the_stack_and_reports_it() {
        let (link_a, _link_b, _inject) = link_pair(0);
        let reports = Arc::new(Mutex::new(Vec::<String>::new()));
        let diag: Diag = {
            let reports = reports.clone();
            Arc::new(move |message: &str| reports.lock().push(message.to_string()))
        };
        let stack = NcmNetStack::start(link_a.clone(), MAC_A, diag).unwrap();
        drop(_link_b);
        drop(_inject);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !stack.is_closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(stack.is_closed());
        assert_eq!(reports.lock().len(), 1);
        assert!(reports.lock()[0].starts_with("ncm netstack stopped"));
    }

    #[test]
    fn throughput_over_a_loopback_pair() {
        let total = if cfg!(debug_assertions) { 32 } else { 256 } * 1024 * 1024;
        let pair = pair();
        let (client, server) = connected(&pair);
        let started = Instant::now();
        let writer = {
            let client = client.clone();
            std::thread::spawn(move || send_pattern(&*client, total, 5))
        };
        let received = recv_exact(&*server, total);
        assert_eq!(writer.join().unwrap(), received);
        let elapsed = started.elapsed().as_secs_f64();
        let mib_per_second = total as f64 / (1024.0 * 1024.0) / elapsed;
        println!("ncm netstack loopback throughput: {mib_per_second:.1} MiB/s");
        if !cfg!(debug_assertions) {
            assert!(mib_per_second >= 50.0, "{mib_per_second:.1} MiB/s");
        }
    }
}
