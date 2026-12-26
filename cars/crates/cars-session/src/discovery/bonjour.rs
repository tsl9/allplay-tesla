// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/CarPlayBonjour.kt) and ChairPlay (io/github/numberonebot/chairplay/discovery/DesktopBonjour.kt).

use std::collections::HashSet;
use std::io::{self, BufReader, ErrorKind, Read};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cars_airplay::{AirPlayConfig, AirPlayIdentity};
use cars_core::net::{NetStack, ScopedAddress, TcpConn};
use cars_core::{Closeable, Diag};
use cars_platform::{Mdns, MdnsEvent, MdnsService};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;

use super::txt::CarPlayTxt;
use crate::SessionError;

const MAX_STATUS_LINE_BYTES: usize = 512;
/// The first goodbye goes within milliseconds of a close; this leaves it room on a busy machine.
const FIRST_GOODBYE_MILLIS: u64 = 300;
const MAX_PROBE_ATTEMPTS: u32 = 7;
const PROBE_RETRY_DELAY_MILLIS: u64 = 1_500;
const CONNECT_TIMEOUT_MILLIS: u64 = 3_000;
const READ_TIMEOUT_MILLIS: u64 = 3_000;
const WORKER_POLL_MILLIS: u64 = 100;

/// Whether a resolved control service may be probed from the registry bound to `local`: any host on the
/// LAN can publish one, so only a unicast address of the same family qualifies, loopback only on loopback.
pub fn is_probe_target(address: IpAddr, local: IpAddr) -> bool {
    let address = address.to_canonical();
    let local = local.to_canonical();
    address.is_ipv4() == local.is_ipv4()
        && !address.is_multicast()
        && !address.is_unspecified()
        && (!address.is_loopback() || local.is_loopback())
}

/// Reads one CRLF- or LF-terminated line of at most [`MAX_STATUS_LINE_BYTES`].
pub(crate) fn read_status_line(input: &mut dyn Read) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let count = match input.read(&mut byte) {
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if count == 0 {
            if line.is_empty() {
                return Err(io::Error::other("no status line"));
            }
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        if line.len() >= MAX_STATUS_LINE_BYTES {
            return Err(io::Error::other("status line too long"));
        }
        line.push(byte[0]);
    }
    let text: String = line
        .iter()
        .map(|&value| {
            if value.is_ascii() {
                char::from(value)
            } else {
                '\u{fffd}'
            }
        })
        .collect();
    Ok(text.trim_end_matches('\r').to_owned())
}

fn error_class(error: &io::Error) -> &'static str {
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "SocketTimeoutException",
        ErrorKind::ConnectionRefused => "ConnectException",
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => "SocketException",
        _ => "IOException",
    }
}

struct ConnReader<'a>(&'a dyn TcpConn);

impl Read for ConnReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

struct ProbeJob {
    name: String,
    address: IpAddr,
    port: u16,
    source: ScopedAddress,
}

enum ProbeError {
    Io(io::Error),
    Request(SessionError),
}

impl From<io::Error> for ProbeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

struct Shared {
    config: AirPlayConfig,
    log: Diag,
    net: Arc<dyn NetStack>,
    closed: AtomicBool,
    seen: Mutex<HashSet<String>>,
    active: Mutex<Option<Arc<dyn TcpConn>>>,
    jobs: Sender<ProbeJob>,
}

impl Shared {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn on_event(&self, event: MdnsEvent, locals: &[ScopedAddress]) {
        match event {
            MdnsEvent::Resolved { name, addresses, port } => {
                for &local in locals {
                    self.on_resolved(&name, &addresses, port, local);
                }
            }
            MdnsEvent::Removed { name } => {
                let mut seen = self.seen.lock();
                for local in locals {
                    seen.remove(&seen_key(&name, local.address()));
                }
            }
        }
    }

    fn on_resolved(&self, name: &str, addresses: &[IpAddr], port: u16, source: ScopedAddress) {
        if self.is_closed() {
            return;
        }
        let local = source.address();
        let ipv4 = local.to_canonical().is_ipv4();
        let address = addresses
            .iter()
            .map(|address| address.to_canonical())
            .find(|address| is_probe_target(*address, local));
        let address = match address {
            Some(address) if port != 0 => address,
            _ => {
                (self.log)(&format!(
                    "bonjour: CarPlay control service {name} has no usable {} endpoint",
                    if ipv4 { "IPv4" } else { "IPv6" }
                ));
                return;
            }
        };
        // A failed probe on one family must not suppress the other family's endpoint.
        if !self.seen.lock().insert(seen_key(name, local)) {
            return;
        }
        (self.log)(&format!(
            "bonjour: CarPlay control service {name} at {address} port {port}"
        ));
        let _ = self.jobs.send(ProbeJob {
            name: name.to_owned(),
            address,
            port,
            source,
        });
    }

    fn run_worker(&self, jobs: Receiver<ProbeJob>) {
        while !self.is_closed() {
            match jobs.recv_timeout(Duration::from_millis(WORKER_POLL_MILLIS)) {
                Ok(job) => {
                    if !self.is_closed() {
                        self.probe(&job);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn probe(&self, job: &ProbeJob) {
        for attempt in 0..MAX_PROBE_ATTEMPTS {
            if self.is_closed() {
                return;
            }
            match self.probe_once(job) {
                Ok(status) => {
                    (self.log)(&format!(
                        "bonjour: connect request to {} answered \"{status}\" (attempt {})",
                        job.name,
                        attempt + 1
                    ));
                    return;
                }
                Err(ProbeError::Io(error)) => {
                    if self.is_closed() {
                        return;
                    }
                    (self.log)(&format!(
                        "bonjour: connect request to {} failed (attempt {}): {}: {error}",
                        job.name,
                        attempt + 1,
                        error_class(&error)
                    ));
                }
                Err(ProbeError::Request(error)) => {
                    tracing::warn!("bonjour: connect request to {} not sent: {error}", job.name);
                    return;
                }
            }
            if attempt + 1 < MAX_PROBE_ATTEMPTS && !self.sleep_unless_closed(PROBE_RETRY_DELAY_MILLIS) {
                return;
            }
        }
    }

    fn sleep_unless_closed(&self, millis: u64) -> bool {
        let mut left = millis;
        while left > 0 {
            if self.is_closed() {
                return false;
            }
            let slice = left.min(WORKER_POLL_MILLIS);
            std::thread::sleep(Duration::from_millis(slice));
            left -= slice;
        }
        !self.is_closed()
    }

    fn probe_once(&self, job: &ProbeJob) -> Result<String, ProbeError> {
        let conn: Arc<dyn TcpConn> = Arc::from(self.net.tcp_connect(
            Some(job.source),
            SocketAddr::new(job.address, job.port),
            CONNECT_TIMEOUT_MILLIS,
        )?);
        {
            let mut active = self.active.lock();
            if self.is_closed() {
                conn.shutdown();
                return Err(io::Error::new(ErrorKind::NotConnected, "socket closed").into());
            }
            *active = Some(conn.clone());
        }
        let result = self.exchange(conn.as_ref(), job);
        *self.active.lock() = None;
        conn.shutdown();
        result
    }

    fn exchange(&self, conn: &dyn TcpConn, job: &ProbeJob) -> Result<String, ProbeError> {
        conn.set_read_timeout_millis(Some(READ_TIMEOUT_MILLIS))?;
        let request = CarPlayTxt::connect_request(
            &job.address.to_string(),
            job.port,
            &self.config.source_version,
            &self.config.device_id,
        )
        .map_err(ProbeError::Request)?;
        conn.write_all(request.as_bytes())?;
        Ok(read_status_line(&mut BufReader::new(ConnReader(conn)))?)
    }
}

fn seen_key(name: &str, local: IpAddr) -> String {
    format!("{name}|{}", local.to_canonical().is_ipv4())
}

#[derive(Default)]
struct Lifecycle {
    browse: Option<Box<dyn Closeable>>,
    instances: Vec<Box<dyn Closeable>>,
}

/// Publishes the receiver's `_airplay._tcp` service once per address, browses for the iPhone's
/// `_carplay-ctrl._tcp` service and asks it to connect. Probes run one at a time on one worker, off
/// the mDNS callback thread.
pub struct DesktopBonjour {
    shared: Arc<Shared>,
    identity: AirPlayIdentity,
    addresses: Vec<ScopedAddress>,
    mdns: Arc<dyn Mdns>,
    jobs: Mutex<Option<Receiver<ProbeJob>>>,
    lifecycle: Mutex<Lifecycle>,
}

impl DesktopBonjour {
    pub fn new(
        config: AirPlayConfig,
        identity: AirPlayIdentity,
        addresses: Vec<ScopedAddress>,
        log: Diag,
        mdns: Arc<dyn Mdns>,
        net: Arc<dyn NetStack>,
    ) -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded();
        Self {
            shared: Arc::new(Shared {
                config,
                log,
                net,
                closed: AtomicBool::new(false),
                seen: Mutex::new(HashSet::new()),
                active: Mutex::new(None),
                jobs: sender,
            }),
            identity,
            addresses,
            mdns,
            jobs: Mutex::new(Some(receiver)),
            lifecycle: Mutex::new(Lifecycle::default()),
        }
    }

    pub fn start(&self) -> io::Result<()> {
        let mut lifecycle = self.lifecycle.lock();
        if let Some(receiver) = self.jobs.lock().take() {
            let shared = self.shared.clone();
            std::thread::Builder::new()
                .name("chairplay-carplay-ctrl".to_owned())
                .spawn(move || shared.run_worker(receiver))?;
        }
        if !self.addresses.is_empty() && lifecycle.browse.is_none() {
            let shared = self.shared.clone();
            let locals = self.addresses.clone();
            lifecycle.browse = Some(self.mdns.browse(
                CarPlayTxt::CARPLAY_CONTROL_SERVICE_TYPE,
                Arc::new(move |event| shared.on_event(event, &locals)),
            )?);
        }
        let config = &self.shared.config;
        let txt = CarPlayTxt::air_play_txt_records(config, &self.identity);
        for &address in &self.addresses {
            lifecycle.instances.push(self.mdns.advertise(&MdnsService {
                service_type: CarPlayTxt::AIRPLAY_SERVICE_TYPE.to_owned(),
                instance_name: config.device_name.clone(),
                port: config.port,
                txt: txt.clone(),
                addresses: vec![address.address()],
            })?);
        }
        Ok(())
    }

    /// Each address's service is withdrawn on its own thread; only its first goodbye is waited for, the
    /// mDNS layer's repeats go on in the background.
    pub fn close(&self) {
        let mut lifecycle = self.lifecycle.lock();
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(conn) = self.shared.active.lock().take() {
            conn.shutdown();
        }
        if let Some(browse) = lifecycle.browse.take() {
            browse.close();
        }
        let mut pending = Vec::new();
        for instance in std::mem::take(&mut lifecycle.instances) {
            let (done, finished) = crossbeam_channel::bounded::<()>(1);
            let instance = Arc::new(instance);
            let closing = instance.clone();
            let spawned = std::thread::Builder::new()
                .name("bonjour-close".to_owned())
                .spawn(move || {
                    closing.close();
                    let _ = done.send(());
                });
            match spawned {
                Ok(_) => pending.push(finished),
                Err(_) => instance.close(),
            }
        }
        for finished in pending {
            let _ = finished.recv_timeout(Duration::from_millis(FIRST_GOODBYE_MILLIS));
        }
    }
}

impl Closeable for DesktopBonjour {
    fn close(&self) {
        DesktopBonjour::close(self);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, Cursor, Write};
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use cars_core::net::OsNetStack;

    use super::*;
    use crate::discovery::txt::tests::{config, identity};

    type Listener = Arc<dyn Fn(MdnsEvent) + Send + Sync>;

    #[derive(Default)]
    struct FakeMdns {
        advertised: Mutex<Vec<MdnsService>>,
        browsers: Mutex<Vec<(String, Listener)>>,
        close_millis: u64,
        closed: Arc<AtomicUsize>,
    }

    impl FakeMdns {
        fn emit(&self, event: MdnsEvent) {
            let browsers: Vec<Listener> = self.browsers.lock().iter().map(|(_, on)| on.clone()).collect();
            for on_event in browsers {
                on_event(event.clone());
            }
        }

        fn handle(&self, millis: u64) -> Box<dyn Closeable> {
            Box::new(FakeHandle {
                millis,
                closed: self.closed.clone(),
            })
        }
    }

    impl Mdns for FakeMdns {
        fn advertise(&self, service: &MdnsService) -> io::Result<Box<dyn Closeable>> {
            self.advertised.lock().push(service.clone());
            Ok(self.handle(self.close_millis))
        }

        fn browse(&self, service_type: &str, on_event: Listener) -> io::Result<Box<dyn Closeable>> {
            self.browsers.lock().push((service_type.to_owned(), on_event));
            Ok(self.handle(0))
        }
    }

    struct FakeHandle {
        millis: u64,
        closed: Arc<AtomicUsize>,
    }

    impl Closeable for FakeHandle {
        fn close(&self) {
            std::thread::sleep(Duration::from_millis(self.millis));
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Logged(Arc<Mutex<Vec<String>>>);

    impl Logged {
        fn new() -> (Self, Diag) {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let sink = lines.clone();
            (
                Self(lines),
                Arc::new(move |line: &str| sink.lock().push(line.to_owned())),
            )
        }

        fn lines(&self) -> Vec<String> {
            self.0.lock().clone()
        }

        fn count(&self, needle: &str) -> usize {
            self.0.lock().iter().filter(|line| line.contains(needle)).count()
        }

        fn wait_for(&self, needle: &str, count: usize) -> bool {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if self.count(needle) >= count {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            false
        }
    }

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const LOOPBACK_V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

    fn bonjour(addresses: Vec<IpAddr>, log: Diag, mdns: Arc<FakeMdns>) -> DesktopBonjour {
        let addresses = addresses.into_iter().map(ScopedAddress::unscoped).collect();
        DesktopBonjour::new(config(), identity(), addresses, log, mdns, OsNetStack::shared())
    }

    fn accept_within(listener: &TcpListener, millis: u64) -> Option<TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_millis(millis);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return Some(stream);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
        None
    }

    fn read_request(stream: &TcpStream) -> Vec<String> {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = std::io::BufReader::new(stream);
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let line = line.trim_end_matches(['\r', '\n']).to_owned();
            if line.is_empty() {
                break;
            }
            lines.push(line);
        }
        lines
    }

    fn answer_ok(stream: &mut TcpStream) {
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
    }

    fn resolved(name: &str, addresses: Vec<IpAddr>, port: u16) -> MdnsEvent {
        MdnsEvent::Resolved {
            name: name.to_owned(),
            addresses,
            port,
        }
    }

    #[test]
    fn probes_only_unicast_peers_in_the_registrys_scope() {
        let lan: IpAddr = "192.168.0.141".parse().unwrap();
        assert!(is_probe_target("192.168.0.211".parse().unwrap(), lan));
        assert!(is_probe_target("fe80::1".parse().unwrap(), "fe80::2".parse().unwrap()));
        assert!(!is_probe_target(LOOPBACK, lan));
        assert!(!is_probe_target("224.0.0.251".parse().unwrap(), lan));
        assert!(!is_probe_target("0.0.0.0".parse().unwrap(), lan));
        assert!(is_probe_target(LOOPBACK, LOOPBACK));
    }

    #[test]
    fn gives_up_on_an_endless_status_line() {
        let mut endless = Cursor::new(vec![b'A'; 4096]);

        let error = read_status_line(&mut endless).unwrap_err();
        assert!(error.to_string().contains("too long"), "{error}");
    }

    #[test]
    fn reads_a_status_line_up_to_its_line_end() {
        let mut answer = Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec());

        assert_eq!("HTTP/1.1 200 OK", read_status_line(&mut answer).unwrap());
    }

    #[test]
    fn reports_a_peer_that_sends_no_status_line() {
        let error = read_status_line(&mut Cursor::new(Vec::new())).unwrap_err();
        assert_eq!("no status line", error.to_string());
        assert_eq!(
            "partial",
            read_status_line(&mut Cursor::new(b"partial".to_vec())).unwrap()
        );
    }

    #[test]
    fn advertises_its_service_on_each_address_and_browses_for_the_control_service() {
        let mdns = Arc::new(FakeMdns::default());
        let bonjour = bonjour(vec![LOOPBACK, LOOPBACK_V6], cars_core::no_diag(), mdns.clone());
        bonjour.start().unwrap();

        let advertised = mdns.advertised.lock().clone();
        let txt = CarPlayTxt::air_play_txt_records(&config(), &identity());
        let expected: Vec<MdnsService> = [LOOPBACK, LOOPBACK_V6]
            .into_iter()
            .map(|address| MdnsService {
                service_type: "_airplay._tcp".to_owned(),
                instance_name: "xcertplay".to_owned(),
                port: 7000,
                txt: txt.clone(),
                addresses: vec![address],
            })
            .collect();
        assert_eq!(expected, advertised);
        let browsed: Vec<String> = mdns.browsers.lock().iter().map(|(ty, _)| ty.clone()).collect();
        assert_eq!(vec!["_carplay-ctrl._tcp".to_owned()], browsed);
        bonjour.close();
        assert_eq!(3, mdns.closed.load(Ordering::SeqCst));
    }

    #[test]
    fn asks_a_discovered_carplay_control_service_to_connect() {
        let phone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = phone.local_addr().unwrap().port();
        let mdns = Arc::new(FakeMdns::default());
        let (logged, log) = Logged::new();
        let bonjour = bonjour(vec![LOOPBACK], log, mdns.clone());
        bonjour.start().unwrap();

        mdns.emit(resolved("iPhone", vec![LOOPBACK], port));
        let mut socket = accept_within(&phone, 20_000).expect("no connect request");
        let request = read_request(&socket);
        answer_ok(&mut socket);
        assert_eq!("GET /ctrl-int/1/connect HTTP/1.1", request[0]);
        assert!(
            request.contains(&"AirPlay-Receiver-Device-ID: 020000000002".to_owned()),
            "{request:?}"
        );
        assert!(logged.wait_for("HTTP/1.1 200 OK", 1), "{:?}", logged.lines());
        assert!(
            logged.count(&format!(
                "bonjour: CarPlay control service iPhone at 127.0.0.1 port {port}"
            )) == 1,
            "{:?}",
            logged.lines()
        );
        assert!(
            logged.count("bonjour: connect request to iPhone answered \"HTTP/1.1 200 OK\" (attempt 1)") == 1,
            "{:?}",
            logged.lines()
        );
        bonjour.close();
    }

    #[test]
    fn probes_each_address_family_once_until_the_service_is_removed() {
        let net = OsNetStack::shared();
        let phone = net.tcp_listen("[::]:0".parse().unwrap()).unwrap();
        let port = phone.local_addr().unwrap().port();
        let mdns = Arc::new(FakeMdns::default());
        let (logged, log) = Logged::new();
        let bonjour = bonjour(vec![LOOPBACK, LOOPBACK_V6], log, mdns.clone());
        bonjour.start().unwrap();
        let serve = |expected: usize| {
            let mut peers = Vec::new();
            for _ in 0..expected {
                let conn = phone.accept(10_000).unwrap().expect("no connect request");
                peers.push(conn.peer_addr().unwrap().ip());
                let mut buf = [0u8; 1024];
                let _ = conn.read(&mut buf).unwrap();
                conn.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
            }
            peers.sort();
            peers
        };

        mdns.emit(resolved("iPhone", vec![LOOPBACK, LOOPBACK_V6], port));
        assert_eq!(vec![LOOPBACK, LOOPBACK_V6], serve(2));
        assert!(logged.wait_for("answered", 2), "{:?}", logged.lines());

        mdns.emit(resolved("iPhone", vec![LOOPBACK, LOOPBACK_V6], port));
        assert!(phone.accept(500).unwrap().is_none());

        mdns.emit(MdnsEvent::Removed {
            name: "iPhone".to_owned(),
        });
        mdns.emit(resolved("iPhone", vec![LOOPBACK, LOOPBACK_V6], port));
        assert_eq!(vec![LOOPBACK, LOOPBACK_V6], serve(2));
        assert!(logged.wait_for("answered", 4), "{:?}", logged.lines());
        bonjour.close();
        phone.close();
    }

    #[test]
    fn ignores_a_control_service_with_no_usable_endpoint() {
        let lan: IpAddr = "192.168.0.141".parse().unwrap();
        let mdns = Arc::new(FakeMdns::default());
        let (logged, log) = Logged::new();
        let bonjour = bonjour(vec![lan], log, mdns.clone());
        bonjour.start().unwrap();

        mdns.emit(resolved(
            "Neighbour",
            vec![LOOPBACK, "224.0.0.251".parse().unwrap(), LOOPBACK_V6],
            7000,
        ));
        mdns.emit(resolved("Portless", vec!["192.168.0.211".parse().unwrap()], 0));

        assert_eq!(
            vec![
                "bonjour: CarPlay control service Neighbour has no usable IPv4 endpoint".to_owned(),
                "bonjour: CarPlay control service Portless has no usable IPv4 endpoint".to_owned(),
            ],
            logged.lines()
        );
        assert!(bonjour.shared.seen.lock().is_empty());
        bonjour.close();
    }

    #[test]
    fn retries_a_connect_request_that_got_no_status_line() {
        let phone = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = phone.local_addr().unwrap().port();
        let mdns = Arc::new(FakeMdns::default());
        let (logged, log) = Logged::new();
        let bonjour = bonjour(vec![LOOPBACK], log, mdns.clone());
        bonjour.start().unwrap();

        mdns.emit(resolved("iPhone", vec![LOOPBACK], port));
        let first = accept_within(&phone, 10_000).expect("no first attempt");
        read_request(&first);
        drop(first);
        let mut second = accept_within(&phone, 10_000).expect("no second attempt");
        read_request(&second);
        answer_ok(&mut second);

        assert!(logged.wait_for("(attempt 2)", 1), "{:?}", logged.lines());
        assert_eq!(
            1,
            logged.count("bonjour: connect request to iPhone failed (attempt 1): IOException: no status line"),
            "{:?}",
            logged.lines()
        );
        assert_eq!(
            1,
            logged.count("bonjour: connect request to iPhone answered \"HTTP/1.1 200 OK\" (attempt 2)"),
            "{:?}",
            logged.lines()
        );
        bonjour.close();
    }

    #[test]
    fn stops_probing_once_closed() {
        let port = {
            let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            unused.local_addr().unwrap().port()
        };
        let mdns = Arc::new(FakeMdns::default());
        let (logged, log) = Logged::new();
        let bonjour = bonjour(vec![LOOPBACK], log, mdns.clone());
        bonjour.start().unwrap();

        mdns.emit(resolved("iPhone", vec![LOOPBACK], port));
        assert!(logged.wait_for("failed (attempt 1)", 1), "{:?}", logged.lines());
        bonjour.close();
        std::thread::sleep(Duration::from_millis(2_000));

        assert_eq!(1, logged.count("failed"), "{:?}", logged.lines());
        mdns.emit(resolved("Late", vec![LOOPBACK], port));
        assert_eq!(0, logged.count("Late"), "{:?}", logged.lines());
    }

    #[test]
    fn closes_its_addresses_instances_at_once() {
        let mdns = Arc::new(FakeMdns {
            close_millis: 2_000,
            ..FakeMdns::default()
        });
        let bonjour = bonjour(vec![LOOPBACK, LOOPBACK_V6], cars_core::no_diag(), mdns.clone());
        bonjour.start().unwrap();

        let started = Instant::now();
        bonjour.close();
        let millis = started.elapsed().as_millis();

        assert!(millis < 1000, "closing took {millis} ms");
    }

    fn probe_line(serve: impl FnOnce(&mut TcpStream) + Send + 'static) -> Result<String, ProbeError> {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            if let Some(mut socket) = accept_within(&server, 5_000) {
                let mut buf = [0u8; 1024];
                let _ = std::io::Read::read(&mut socket, &mut buf);
                serve(&mut socket);
            }
        });
        let bonjour = bonjour(vec![LOOPBACK], cars_core::no_diag(), Arc::new(FakeMdns::default()));
        let result = bonjour.shared.probe_once(&ProbeJob {
            name: "phone".to_owned(),
            address: LOOPBACK,
            port,
            source: ScopedAddress::unscoped(LOOPBACK),
        });
        bonjour.close();
        worker.join().unwrap();
        result
    }

    #[test]
    fn endless_line_without_newline_is_rejected_before_the_read_timeout() {
        let sent = Arc::new(AtomicUsize::new(0));
        let counter = sent.clone();
        let started = Instant::now();
        let result = probe_line(move |socket| {
            let chunk = [b'a'; 8192];
            for _ in 0..8192 {
                if socket.write_all(&chunk).is_err() {
                    break;
                }
                counter.fetch_add(chunk.len(), Ordering::SeqCst);
            }
        });
        let elapsed = started.elapsed().as_millis();
        match result {
            Err(ProbeError::Io(error)) => {
                assert_ne!(
                    ErrorKind::TimedOut,
                    error.kind(),
                    "read {} bytes then timed out after {elapsed} ms",
                    sent.load(Ordering::SeqCst)
                );
                assert!(error.to_string().contains("too long"), "{error}");
            }
            Err(ProbeError::Request(error)) => panic!("unexpected {error}"),
            Ok(line) => panic!("expected an error, but the probe returned a {}-char line", line.len()),
        }
    }

    #[test]
    fn real_status_line_is_returned() {
        let result = probe_line(|socket| {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap()
        });
        match result {
            Ok(line) => assert_eq!("HTTP/1.1 200 OK", line),
            Err(_) => panic!("probe failed"),
        }
    }
}
