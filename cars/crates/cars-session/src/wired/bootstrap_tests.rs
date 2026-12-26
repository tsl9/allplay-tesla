// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use cars_airplay::{
    AirPlayIdentity, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener, MediaSink, PairingStore,
};
use cars_core::net::{NetStack, TcpConn, TcpListen, UdpSock};
use cars_core::testing::duplex_pair;
use cars_core::{Closeable, Diag, DiagLevel, DuplexStream, NO_TIMEOUT_MILLIS, diag_level};
use cars_crypto::OsRandom;
use cars_iap2::{
    CsmSession, Iap2Session, Iap2WiredCarPlayEndpoint, Iap2WiredControlResult, Iap2WiredControlStage,
    Iap2WiredControlTerminal, StartAgain, WiredControlArgs,
};
use cars_mfi::{MfiAuthenticator, MfiError};
use cars_testkit::fake_phone::FakePhone;
use cars_usb::lockdown::carkit::TlsConnect;
use cars_usb::lockdown::plist_channel::{LockdownPlistChannel, LockdownPlistDict, LockdownPlistValue};
use cars_usb::{
    DeviceConnector, EthernetLink, LockdownPairRecord, PairRecordSource, UsbError, WiredAttachment, WiredLink,
    WiredSessionRecorder,
};
use parking_lot::{Condvar, Mutex};

use super::*;
use crate::phone::{Dock, Insets, ScreenSpec, TouchMode};

const LOCKDOWN_PORT: u16 = 62078;
const SERVICE_PORT: u16 = 49_152;
const HOST_ADDRESS: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2);
const PHONE_ADDRESS: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
const SCOPE_ID: u32 = 7;
const HOST_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
const WAIT: Duration = Duration::from_secs(10);

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

struct MemoryConn {
    stream: Arc<dyn DuplexStream>,
    local: SocketAddr,
    peer: SocketAddr,
    timeout_millis: Mutex<Option<u64>>,
}

impl TcpConn for MemoryConn {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = self.timeout_millis.lock().filter(|millis| *millis != 0);
        match self.stream.recv(buf.len(), timeout.unwrap_or(NO_TIMEOUT_MILLIS))? {
            Some(bytes) => {
                buf[..bytes.len()].copy_from_slice(&bytes);
                Ok(bytes.len())
            }
            None => Err(io::Error::new(io::ErrorKind::TimedOut, "read timed out")),
        }
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        self.stream.send(data)
    }

    fn set_read_timeout_millis(&self, timeout_millis: Option<u64>) -> io::Result<()> {
        *self.timeout_millis.lock() = timeout_millis;
        Ok(())
    }

    fn set_nodelay(&self, _on: bool) -> io::Result<()> {
        Ok(())
    }

    fn set_keepalive(&self, _on: bool) -> io::Result<()> {
        Ok(())
    }

    fn set_linger_zero(&self) -> io::Result<()> {
        Ok(())
    }

    fn shutdown(&self) {
        self.stream.close();
    }
}

struct MemoryListener {
    address: SocketAddr,
    pending: Mutex<VecDeque<Box<dyn TcpConn>>>,
    arrived: Condvar,
    closed: AtomicBool,
}

struct ListenHandle(Arc<MemoryListener>);

impl TcpListen for ListenHandle {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.0.address)
    }

    fn accept(&self, timeout_millis: u64) -> io::Result<Option<Box<dyn TcpConn>>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_millis);
        let mut pending = self.0.pending.lock();
        loop {
            if self.0.closed.load(Ordering::SeqCst) {
                return Err(io::Error::other("listener closed"));
            }
            if let Some(conn) = pending.pop_front() {
                return Ok(Some(conn));
            }
            if self.0.arrived.wait_until(&mut pending, deadline).timed_out() {
                return Ok(None);
            }
        }
    }

    fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
        let _pending = self.0.pending.lock();
        self.0.arrived.notify_all();
    }
}

/// An IP link held in memory: listeners by port, connections over duplex pipes.
#[derive(Default)]
struct MemoryNet {
    listeners: Mutex<Vec<Arc<MemoryListener>>>,
    next_port: AtomicU16,
}

impl MemoryNet {
    fn open_listeners(&self) -> usize {
        self.listeners
            .lock()
            .iter()
            .filter(|listener| !listener.closed.load(Ordering::SeqCst))
            .count()
    }
}

impl NetStack for MemoryNet {
    fn tcp_listen(&self, address: SocketAddr) -> io::Result<Box<dyn TcpListen>> {
        let mut listeners = self.listeners.lock();
        let port = match address.port() {
            0 => 40_000 + self.next_port.fetch_add(1, Ordering::SeqCst),
            port => port,
        };
        if listeners
            .iter()
            .any(|listener| !listener.closed.load(Ordering::SeqCst) && listener.address.port() == port)
        {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "port in use"));
        }
        let mut bound = address;
        bound.set_port(port);
        let listener = Arc::new(MemoryListener {
            address: bound,
            pending: Mutex::new(VecDeque::new()),
            arrived: Condvar::new(),
            closed: AtomicBool::new(false),
        });
        listeners.push(listener.clone());
        Ok(Box::new(ListenHandle(listener)))
    }

    fn tcp_connect(
        &self,
        _local: Option<cars_core::net::ScopedAddress>,
        remote: SocketAddr,
        _timeout_millis: u64,
    ) -> io::Result<Box<dyn TcpConn>> {
        let listener = self
            .listeners
            .lock()
            .iter()
            .find(|listener| !listener.closed.load(Ordering::SeqCst) && listener.address.port() == remote.port())
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "nothing listens there"))?;
        let client_address = SocketAddr::V6(SocketAddrV6::new(
            PHONE_ADDRESS,
            50_000 + self.next_port.fetch_add(1, Ordering::SeqCst),
            0,
            SCOPE_ID,
        ));
        let (client, server) = duplex_pair();
        listener.pending.lock().push_back(Box::new(MemoryConn {
            stream: server,
            local: listener.address,
            peer: client_address,
            timeout_millis: Mutex::new(None),
        }));
        listener.arrived.notify_all();
        Ok(Box::new(MemoryConn {
            stream: client,
            local: client_address,
            peer: remote,
            timeout_millis: Mutex::new(None),
        }))
    }

    fn udp_bind(&self, _address: SocketAddr) -> io::Result<Box<dyn UdpSock>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no UDP in memory"))
    }
}

/// What the scripted lockdownd answers, shared by every attachment of a test.
#[derive(Default)]
struct LockdownScript {
    rejected_hosts: Mutex<HashSet<String>>,
    reject_all: AtomicBool,
    hold_start_session: AtomicBool,
    password_protected: AtomicBool,
    start_sessions: Mutex<Vec<String>>,
}

struct FakeConnector {
    script: Arc<LockdownScript>,
    phone_ends: Mutex<Vec<Arc<dyn DuplexStream>>>,
    closed: Arc<AtomicBool>,
}

impl FakeConnector {
    fn new(script: Arc<LockdownScript>) -> Arc<Self> {
        Arc::new(Self {
            script,
            phone_ends: Mutex::new(Vec::new()),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }
}

fn dict(entries: Vec<(&str, LockdownPlistValue)>) -> LockdownPlistDict {
    entries
        .into_iter()
        .fold(LockdownPlistDict::new(), |dict, (key, value)| dict.with(key, value))
}

fn lockdownd(script: Arc<LockdownScript>, closed: Arc<AtomicBool>, phone: Arc<dyn DuplexStream>) {
    let channel = LockdownPlistChannel::new(phone);
    loop {
        let request = match channel.receive(100) {
            Ok(request) => request,
            Err(UsbError::TimedOut(_)) if !closed.load(Ordering::SeqCst) => continue,
            Err(_) => return,
        };
        let name = request
            .get("Request")
            .and_then(LockdownPlistValue::as_text)
            .unwrap_or("");
        let reply = match name {
            "StartSession" => {
                let host = request
                    .get("HostID")
                    .and_then(LockdownPlistValue::as_text)
                    .unwrap_or("")
                    .to_owned();
                script.start_sessions.lock().push(host.clone());
                while script.hold_start_session.load(Ordering::SeqCst) {
                    if closed.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                if script.reject_all.load(Ordering::SeqCst) || script.rejected_hosts.lock().contains(&host) {
                    dict(vec![("Error", LockdownPlistValue::text("InvalidHostID"))])
                } else {
                    dict(vec![
                        ("Request", LockdownPlistValue::text("StartSession")),
                        ("EnableSessionSSL", LockdownPlistValue::Boolean(true)),
                    ])
                }
            }
            "StartService" if script.password_protected.load(Ordering::SeqCst) => {
                dict(vec![("Error", LockdownPlistValue::text("PasswordProtected"))])
            }
            "StartService" => dict(vec![
                ("Request", LockdownPlistValue::text("StartService")),
                ("Port", LockdownPlistValue::Integer(i64::from(SERVICE_PORT))),
            ]),
            _ => dict(vec![("Error", LockdownPlistValue::text("InvalidRequest"))]),
        };
        if channel.send(&reply).is_err() {
            return;
        }
    }
}

impl DeviceConnector for FakeConnector {
    fn connect(&self, port: u16, _timeout_millis: u64) -> Result<Arc<dyn DuplexStream>, UsbError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(UsbError::DeviceUnavailable("connector closed".into()));
        }
        let (host, phone) = duplex_pair();
        self.phone_ends.lock().push(phone.clone());
        match port {
            LOCKDOWN_PORT => {
                let script = self.script.clone();
                let closed = self.closed.clone();
                thread::spawn(move || lockdownd(script, closed, phone));
            }
            SERVICE_PORT => {}
            _ => return Err(UsbError::DeviceUnavailable(format!("nothing on port {port}"))),
        }
        Ok(host)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for phone in self.phone_ends.lock().drain(..) {
            phone.close();
        }
    }
}

struct FakeRecords {
    record: Mutex<Option<LockdownPairRecord>>,
    can_pair: bool,
    saves: AtomicUsize,
    clears: AtomicUsize,
}

impl PairRecordSource for FakeRecords {
    fn load(&self) -> Result<Option<LockdownPairRecord>, UsbError> {
        Ok(self.record.lock().clone())
    }

    fn save(&self, record: &LockdownPairRecord) -> Result<(), UsbError> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        *self.record.lock() = Some(record.clone());
        Ok(())
    }

    fn clear(&self) -> Result<(), UsbError> {
        self.clears.fetch_add(1, Ordering::SeqCst);
        *self.record.lock() = None;
        Ok(())
    }

    fn can_pair(&self) -> bool {
        self.can_pair
    }
}

fn fake_record(host_id: &str) -> LockdownPairRecord {
    LockdownPairRecord::restore(
        host_id,
        "SYSTEM-BUID",
        "aa:bb:cc:dd:ee:ff",
        b"device public key",
        b"device certificate",
        b"host private key",
        b"host certificate",
        b"root private key",
        b"root certificate",
    )
    .unwrap()
}

/// The claimed USB interfaces and the IP link of one attachment; closing releases them.
struct FakeLink {
    connector: Arc<FakeConnector>,
    closed: AtomicBool,
}

impl Closeable for FakeLink {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.connector.close();
    }
}

#[derive(Default)]
struct Recorder {
    started: AtomicUsize,
}

impl WiredSessionRecorder for Recorder {
    fn session_started(&self) {
        self.started.fetch_add(1, Ordering::SeqCst);
    }
}

struct Authenticator;

impl MfiAuthenticator for Authenticator {
    fn protocol_major(&self) -> Result<u8, MfiError> {
        Ok(3)
    }

    fn read_certificate(&self, _maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        Ok(b"fake certificate".to_vec())
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        Ok(challenge.to_vec())
    }
}

struct NoMedia;

impl AirPlayMediaHandler for NoMedia {}

struct NoSink;

impl MediaSink for NoSink {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Attach,
    Pair,
    Control,
    StartSent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlMode {
    UntilClosed,
    ChannelClosedNow,
}

struct FakeParts {
    net: Arc<MemoryNet>,
    script: Arc<LockdownScript>,
    records: Arc<FakeRecords>,
    recorder: Arc<Recorder>,
    mfi: bool,
    hold: Mutex<Option<Stage>>,
    mode: Mutex<ControlMode>,
    reached: Mutex<Vec<Stage>>,
    links: Mutex<Vec<Arc<FakeLink>>>,
    pairs: AtomicUsize,
    endpoints: Mutex<Vec<Iap2WiredCarPlayEndpoint>>,
    available_currents: Mutex<Vec<u16>>,
    start_again: Mutex<Option<Arc<dyn Fn() -> StartAgain + Send + Sync>>>,
    on_artwork: Mutex<Option<ArtworkSink>>,
    on_incoming: Mutex<Option<Arc<dyn Fn(&Iap2Frame) + Send + Sync>>>,
}

impl FakeParts {
    fn new(record: Option<LockdownPairRecord>, can_pair: bool) -> Arc<Self> {
        Arc::new(Self {
            net: Arc::new(MemoryNet::default()),
            script: Arc::new(LockdownScript::default()),
            records: Arc::new(FakeRecords {
                record: Mutex::new(record),
                can_pair,
                saves: AtomicUsize::new(0),
                clears: AtomicUsize::new(0),
            }),
            recorder: Arc::new(Recorder::default()),
            mfi: true,
            hold: Mutex::new(None),
            mode: Mutex::new(ControlMode::UntilClosed),
            reached: Mutex::new(Vec::new()),
            links: Mutex::new(Vec::new()),
            pairs: AtomicUsize::new(0),
            endpoints: Mutex::new(Vec::new()),
            available_currents: Mutex::new(Vec::new()),
            start_again: Mutex::new(None),
            on_artwork: Mutex::new(None),
            on_incoming: Mutex::new(None),
        })
    }

    fn send_phone_data(&self) {
        if let Some(on_incoming) = self.on_incoming.lock().clone() {
            on_incoming(&Iap2Frame::new(POWER_UPDATE, Vec::new()).unwrap());
        }
        if let Some(on_artwork) = self.on_artwork.lock().clone() {
            on_artwork(Iap2ArtworkTransfer {
                id: ARTWORK_ID,
                bytes: vec![1, 2, 3],
            });
        }
    }

    fn saved() -> Arc<Self> {
        Self::new(Some(fake_record("SAVED-HOST")), true)
    }

    fn reach(&self, stage: Stage, is_cancelled: &dyn Fn() -> bool) -> bool {
        self.reached.lock().push(stage);
        if *self.hold.lock() != Some(stage) {
            return true;
        }
        while !is_cancelled() {
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn reached(&self, stage: Stage) -> bool {
        self.reached.lock().contains(&stage)
    }

    fn attaches(&self) -> usize {
        self.reached
            .lock()
            .iter()
            .filter(|stage| **stage == Stage::Attach)
            .count()
    }

    fn endpoint(&self) -> Iap2WiredCarPlayEndpoint {
        self.endpoints.lock().last().cloned().unwrap()
    }

    fn everything_released(&self) -> bool {
        self.links.lock().iter().all(|link| link.closed.load(Ordering::SeqCst)) && self.net.open_listeners() == 0
    }
}

impl WiredParts for FakeParts {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.mfi.then(|| Arc::new(Authenticator) as Arc<dyn MfiAuthenticator>)
    }

    fn attach(&self, on_progress: &Diag) -> Result<WiredAttachment, SessionError> {
        self.attach_until(on_progress, &|| false)
    }

    fn attach_until(
        &self,
        _on_progress: &Diag,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<WiredAttachment, SessionError> {
        if !self.reach(Stage::Attach, is_cancelled) {
            return Err(UsbError::Cancelled("The fake attachment was cancelled".into()).into());
        }
        let connector = FakeConnector::new(self.script.clone());
        let link = Arc::new(FakeLink {
            connector: connector.clone(),
            closed: AtomicBool::new(false),
        });
        self.links.lock().push(link.clone());
        Ok(WiredAttachment {
            udid: Some("FAKE-UDID".into()),
            connector,
            pair_records: self.records.clone(),
            link: WiredLink {
                net: self.net.clone(),
                host_address: HOST_ADDRESS,
                scope_id: SCOPE_ID,
                host_mac: HOST_MAC,
                interface_name: None,
                ethernet: None,
                closer: link,
            },
            sessions: self.recorder.clone(),
        })
    }

    fn media(&self, _sink: Arc<dyn MediaSink>, _microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
        Arc::new(NoMedia)
    }

    fn tls(&self) -> TlsConnect {
        Arc::new(|stream, _record, _timeout_millis| Ok(stream))
    }

    fn pair(
        &self,
        _connector: Arc<dyn DeviceConnector>,
        label: &str,
        host_id: &str,
        system_buid: &str,
        total_timeout_millis: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<LockdownPairRecord, SessionError> {
        assert_eq!(label, LOCKDOWN_LABEL);
        assert_eq!(total_timeout_millis, PAIR_TIMEOUT_MILLIS);
        self.pairs.fetch_add(1, Ordering::SeqCst);
        if !self.reach(Stage::Pair, is_cancelled) {
            return Err(UsbError::Pairing(cars_usb::LockdownPairingError::Cancelled).into());
        }
        Ok(LockdownPairRecord::restore(
            host_id,
            system_buid,
            "aa:bb:cc:dd:ee:ff",
            b"device public key",
            b"device certificate",
            b"host private key",
            b"host certificate",
            b"root private key",
            b"root certificate",
        )?)
    }

    fn iap2(&self, carkit: Arc<dyn DuplexStream>, on_trace: Diag, on_artwork: ArtworkSink) -> Arc<dyn CsmSession> {
        *self.on_artwork.lock() = Some(on_artwork.clone());
        Iap2Session::open(carkit, "wired", on_trace, on_artwork)
    }

    fn control(
        &self,
        session: Arc<dyn CsmSession>,
        _mfi: Arc<dyn MfiAuthenticator>,
        args: WiredControlArgs,
    ) -> Result<Iap2WiredControlResult, SessionError> {
        let closed_session = session.clone();
        if !self.reach(Stage::Control, &move || closed_session.is_closed()) {
            return Ok(result(Iap2WiredControlStage::Identified));
        }
        self.endpoints.lock().push(args.endpoint.clone());
        self.available_currents.lock().push(args.available_current_milli_amps);
        *self.start_again.lock() = Some(args.start_session_again.clone());
        if *self.mode.lock() == ControlMode::ChannelClosedNow {
            return Ok(result(Iap2WiredControlStage::Subscribed));
        }
        let progress = args.on_progress;
        progress("iap2 identification accepted");
        progress("iap2 authentication accepted");
        progress("iap2 rx=0x4300 carplay-availability");
        progress("iap2 tx=0x4301 carplay-start-session");
        progress(START_SESSION_AGAIN_PROGRESS);
        *self.on_incoming.lock() = Some(args.on_incoming.clone());
        self.send_phone_data();
        self.reached.lock().push(Stage::StartSent);
        while !session.is_closed() {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(result(Iap2WiredControlStage::CarplayStartSent))
    }
}

fn result(stage: Iap2WiredControlStage) -> Iap2WiredControlResult {
    Iap2WiredControlResult {
        terminal: Iap2WiredControlTerminal::ChannelClosed,
        stage,
        forwarded_frames: 0,
        car_play_start_sessions_sent: 0,
    }
}

#[derive(Default)]
struct Events {
    sessions: Mutex<Vec<&'static str>>,
    logs: Mutex<Vec<String>>,
    statuses: Mutex<Vec<LinkStatus>>,
    links: Mutex<Vec<bool>>,
}

impl Events {
    fn statuses(&self) -> Vec<LinkStatus> {
        self.statuses.lock().clone()
    }

    fn failure(&self) -> Option<String> {
        self.statuses().into_iter().find_map(|status| match status {
            LinkStatus::Failed { message, .. } => Some(message),
            _ => None,
        })
    }

    fn logged(&self, line: &str) -> bool {
        self.logs.lock().iter().any(|logged| logged == line)
    }

    fn levels_of(&self, start: &str) -> Vec<DiagLevel> {
        self.logs
            .lock()
            .iter()
            .map(|line| diag_level(line))
            .filter(|(_, text)| text.starts_with(start))
            .map(|(level, _)| level)
            .collect()
    }
}

struct Listener(Arc<Events>);

impl AirPlaySessionListener for Listener {
    fn on_session_active(&self, _session: &Arc<AirPlaySession>) {
        self.0.sessions.lock().push("active");
    }

    fn on_session_ended(&self, _session: &Arc<AirPlaySession>) {
        self.0.sessions.lock().push("ended");
    }

    fn on_debug_log(&self, message: &str) {
        self.0.logs.lock().push(message.to_owned());
    }
}

fn session_config() -> SessionConfig {
    SessionConfig {
        device_name: "Test Car".into(),
        car_label: "Test Car".into(),
        car_icons: Vec::new(),
        screen: ScreenSpec {
            width: 800,
            height: 480,
            fps: 60,
            physical_mm: (160, 96),
            safe: Insets::default(),
            rounded_corners: false,
            dock: Dock::Auto,
            touch: TouchMode::Swipe,
            draw_outside_safe: false,
        },
        cluster: None,
        identity: AirPlayIdentity::generate(&OsRandom),
        pairings: Arc::new(PairingStore::new(None)),
        wifi: None,
        iphone_bluetooth_address: None,
        hevc: false,
        microphone: false,
        buffered_music: false,
        speech_without_8_and_16_khz: false,
        right_hand_drive: false,
        join_timeout_millis: 1_000,
    }
}

fn host_ids() -> HostIds {
    HostIds {
        host_id: "PERSISTED-HOST".into(),
        system_buid: "PERSISTED-BUID".into(),
    }
}

const POWER_UPDATE: u16 = 0xae01;
const ARTWORK_ID: u8 = 0x81;

#[derive(Default)]
struct RecordingTap {
    frames: Mutex<Vec<(DataLink, u16)>>,
    artwork: Mutex<Vec<(DataLink, u8, Vec<u8>)>>,
    ends: AtomicUsize,
}

impl PhoneDataTap for RecordingTap {
    fn on_frame(&self, link: DataLink, frame: &Iap2Frame) {
        self.frames.lock().push((link, frame.message_id()));
    }

    fn on_artwork(&self, link: DataLink, transfer: &Iap2ArtworkTransfer) {
        self.artwork.lock().push((link, transfer.id, transfer.bytes.clone()));
    }

    fn on_session_ended(&self) {
        self.ends.fetch_add(1, Ordering::SeqCst);
    }
}

struct Harness {
    bootstrap: Arc<WiredBootstrap>,
    parts: Arc<FakeParts>,
    events: Arc<Events>,
    tap: Arc<RecordingTap>,
    config: SessionConfig,
}

impl Harness {
    fn new(parts: Arc<FakeParts>, retry_millis: u64) -> Self {
        let events = Arc::new(Events::default());
        let config = session_config();
        let tap = Arc::new(RecordingTap::default());
        let bootstrap = WiredBootstrap::new(
            config.clone(),
            Arc::new(NoSink),
            Arc::new(Listener(events.clone())),
            tap.clone(),
            retry_millis,
            parts.clone(),
            host_ids(),
            Arc::new(|_| {}),
        );
        let statuses = events.clone();
        bootstrap.set_on_status(Arc::new(move |status| statuses.statuses.lock().push(status)));
        let links = events.clone();
        bootstrap.set_on_link(Arc::new(move |link| links.links.lock().push(link.is_some())));
        Self {
            bootstrap,
            parts,
            events,
            tap,
            config,
        }
    }

    fn phone(&self) -> FakePhone {
        let port = self.parts.endpoint().air_play_port;
        FakePhone::connect(
            self.parts.net.clone(),
            SocketAddr::V6(SocketAddrV6::new(HOST_ADDRESS, port, 0, SCOPE_ID)),
            Arc::new(OsRandom),
        )
        .unwrap()
    }

    fn active_phone(&self) -> FakePhone {
        let mut phone = self.phone();
        phone.record().unwrap();
        wait_until("an active session", || self.events.sessions.lock().contains(&"active"));
        phone
    }

    fn stop_and_check_released(&self) {
        self.bootstrap.stop();
        wait_until("every bring-up thread to end", || self.bootstrap.threads_finished());
        wait_until("the attachment and listeners to be released", || {
            self.parts.everything_released()
        });
    }
}

#[test]
fn iap2_data_and_artwork_reach_the_data_tap_until_the_stack_closes() {
    let harness = Harness::new(FakeParts::saved(), 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));

    assert_eq!(*harness.tap.frames.lock(), vec![(DataLink::Usb, POWER_UPDATE)]);
    assert_eq!(
        *harness.tap.artwork.lock(),
        vec![(DataLink::Usb, ARTWORK_ID, vec![1, 2, 3])]
    );

    harness.stop_and_check_released();
    assert_eq!(harness.tap.ends.load(Ordering::SeqCst), 1);
    harness.parts.send_phone_data();
    assert_eq!(harness.tap.frames.lock().len(), 1);
    assert_eq!(harness.tap.artwork.lock().len(), 1);
}

#[test]
fn bring_up_reaches_start_sent_and_the_phone_session_goes_active() {
    let harness = Harness::new(FakeParts::saved(), 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));

    let endpoint = harness.parts.endpoint();
    assert_eq!(endpoint.ipv6_addresses, vec!["fe80::2".to_owned()]);
    assert_eq!(endpoint.air_play_port, 7000);
    assert_eq!(endpoint.public_key, harness.config.identity.public_key_hex());
    assert_eq!(endpoint.source_version, CarPlayConfig::SOURCE_VERSION);
    assert_eq!(endpoint.device_identifier.as_deref(), Some("02:00:00:00:00:02"));
    assert_eq!(
        *harness.parts.available_currents.lock(),
        vec![DEFAULT_AVAILABLE_CURRENT_MILLI_AMPS]
    );
    assert_eq!(harness.parts.recorder.started.load(Ordering::SeqCst), 1);
    assert_eq!(harness.parts.pairs.load(Ordering::SeqCst), 0);
    assert_eq!(
        *harness.parts.script.start_sessions.lock(),
        vec!["SAVED-HOST".to_owned()]
    );
    assert!(harness.events.logged("wired using saved Lockdown pair record"));
    assert!(harness.events.logged("wired iap2 tx=0x4301 carplay-start-session"));

    let _phone = harness.active_phone();
    assert_eq!(
        harness.events.statuses(),
        vec![LinkStatus::Starting, LinkStatus::ConnectingControl]
    );
    assert_eq!(*harness.events.links.lock(), vec![true]);
    let start_again = harness.parts.start_again.lock().clone().unwrap();
    assert_eq!(start_again(), StartAgain::Done);

    harness.stop_and_check_released();
    assert_eq!(*harness.events.sessions.lock(), vec!["active"]);
    assert_eq!(*harness.events.links.lock(), vec![true, false]);
    assert_eq!(harness.parts.attaches(), 1);
}

#[test]
fn link_packets_and_iap2_frames_log_below_info() {
    let harness = Harness::new(FakeParts::saved(), 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    let _phone = harness.active_phone();
    harness.stop_and_check_released();

    let logs = harness.events.logs.lock().clone();
    let marked = |level: DiagLevel, start: &str| {
        logs.iter()
            .map(|line| diag_level(line))
            .filter(|(_, text)| text.starts_with(start))
            .map(|(found, _)| found == level)
            .collect::<Vec<_>>()
    };
    for (level, start) in [
        (DiagLevel::Debug, "wired link "),
        (DiagLevel::Debug, "CONNECTION_DIAGNOSTIC "),
        (DiagLevel::Trace, "IAP2 "),
    ] {
        let found = marked(level, start);
        assert!(!found.is_empty(), "no {start} line in {logs:#?}");
        assert!(
            found.iter().all(|at_level| *at_level),
            "{start} not at {level:?}: {logs:#?}"
        );
    }
    assert!(harness.events.logged("wired using saved Lockdown pair record"));
}

#[test]
fn a_retired_stack_is_freed() {
    let harness = Harness::new(FakeParts::saved(), 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    let stack = {
        let guard = harness.bootstrap.state.lock();
        Arc::downgrade(guard.borrow().current.as_ref().unwrap())
    };
    let _phone = harness.active_phone();
    harness.stop_and_check_released();
    harness.parts.start_again.lock().take();
    wait_until("the retired stack to be dropped", || stack.upgrade().is_none());
}

#[test]
fn a_session_that_ends_starts_the_next_bring_up() {
    let harness = Harness::new(FakeParts::saved(), 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    let mut phone = harness.active_phone();
    phone.close();
    wait_until("the next bring-up", || harness.parts.attaches() == 2);
    wait_until("the next carplay-start-session", || {
        harness
            .parts
            .reached
            .lock()
            .iter()
            .filter(|stage| **stage == Stage::StartSent)
            .count()
            == 2
    });
    assert_eq!(*harness.events.sessions.lock(), vec!["active", "ended"]);
    assert_eq!(*harness.events.links.lock(), vec![true, false]);
    assert_eq!(
        harness.events.statuses(),
        vec![
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
        ]
    );
    harness.stop_and_check_released();
}

#[test]
fn a_new_record_is_paired_and_saved_when_none_is_stored() {
    let harness = Harness::new(FakeParts::new(None, true), 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    assert_eq!(harness.parts.pairs.load(Ordering::SeqCst), 1);
    assert_eq!(harness.parts.records.saves.load(Ordering::SeqCst), 1);
    assert!(harness.events.logged("wired created a new Lockdown pair record"));
    assert_eq!(
        harness.events.statuses()[..3],
        [LinkStatus::Starting, LinkStatus::Pairing, LinkStatus::ConnectingControl]
    );
    let saved = harness.parts.records.record.lock().clone().unwrap();
    assert_eq!(saved.host_id(), "PERSISTED-HOST");
    assert_eq!(saved.system_buid(), "PERSISTED-BUID");
    harness.stop_and_check_released();
}

#[test]
fn a_rejected_saved_pair_record_leads_to_exactly_one_re_pair() {
    let parts = FakeParts::new(Some(fake_record("OLD-HOST")), true);
    parts.script.rejected_hosts.lock().insert("OLD-HOST".into());
    let harness = Harness::new(parts, 60_000);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    assert_eq!(harness.parts.pairs.load(Ordering::SeqCst), 1);
    assert_eq!(harness.parts.records.clears.load(Ordering::SeqCst), 1);
    assert_eq!(harness.parts.records.saves.load(Ordering::SeqCst), 1);
    assert_eq!(
        *harness.parts.script.start_sessions.lock(),
        vec!["OLD-HOST".to_owned(), "PERSISTED-HOST".to_owned()]
    );
    assert!(
        harness
            .events
            .logged("saved Lockdown pair record rejected by Lockdown error=InvalidHostID; clearing and pairing again")
    );
    assert_eq!(harness.events.failure(), None);
    harness.stop_and_check_released();
}

#[test]
fn a_re_paired_record_that_is_rejected_again_fails_without_pairing_twice() {
    let parts = FakeParts::new(Some(fake_record("OLD-HOST")), true);
    parts.script.reject_all.store(true, Ordering::SeqCst);
    let harness = Harness::new(parts, 60_000);
    harness.bootstrap.start();
    wait_until("the failure", || harness.events.failure().is_some());
    assert!(harness.events.failure().unwrap().contains("InvalidHostID"));
    assert_eq!(harness.parts.pairs.load(Ordering::SeqCst), 1);
    assert_eq!(harness.parts.script.start_sessions.lock().len(), 2);
    assert!(!harness.parts.reached(Stage::Control));
    harness.stop_and_check_released();
    assert_eq!(harness.parts.attaches(), 1);
}

#[test]
fn a_source_that_cannot_pair_reports_a_clear_error() {
    let harness = Harness::new(FakeParts::new(None, false), 60_000);
    harness.bootstrap.start();
    wait_until("the failure", || harness.events.failure().is_some());
    let message = harness.events.failure().unwrap();
    assert!(message.contains("cannot pair"), "{message}");
    assert!(message.contains("trust this computer"), "{message}");
    assert_eq!(harness.parts.pairs.load(Ordering::SeqCst), 0);
    assert!(harness.parts.script.start_sessions.lock().is_empty());
    assert!(!harness.events.statuses().contains(&LinkStatus::Pairing));
    harness.stop_and_check_released();
}

#[test]
fn a_rejected_system_record_is_neither_cleared_nor_re_paired() {
    let parts = FakeParts::new(Some(fake_record("OLD-HOST")), false);
    parts.script.reject_all.store(true, Ordering::SeqCst);
    let harness = Harness::new(parts, 60_000);
    harness.bootstrap.start();
    wait_until("the failure", || harness.events.failure().is_some());
    let message = harness.events.failure().unwrap();
    assert!(message.contains("InvalidHostID"), "{message}");
    assert!(message.contains("cannot pair"), "{message}");
    assert_eq!(harness.parts.pairs.load(Ordering::SeqCst), 0);
    assert_eq!(harness.parts.records.clears.load(Ordering::SeqCst), 0);
    harness.stop_and_check_released();
}

#[test]
fn a_closed_control_channel_fails_the_attempt_and_retries() {
    let parts = FakeParts::saved();
    *parts.mode.lock() = ControlMode::ChannelClosedNow;
    let harness = Harness::new(parts, 20);
    harness.bootstrap.start();
    wait_until("a retried bring-up", || harness.parts.attaches() >= 2);
    harness.stop_and_check_released();
    let statuses = harness.events.statuses();
    assert_eq!(
        statuses[..4],
        [
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
            LinkStatus::Failed {
                message: "CarPlay control channel closed".into(),
                retry_millis: 20,
            },
            LinkStatus::Starting,
        ]
    );
}

#[test]
fn an_iphone_that_never_connects_after_the_start_asks_once_for_the_unlock_and_retries_quietly() {
    let harness = Harness::new(FakeParts::saved(), 20);
    harness.bootstrap.start_timeout_millis.store(50, Ordering::Relaxed);
    harness.bootstrap.start();
    wait_until("the third bring-up's start", || {
        harness
            .parts
            .reached
            .lock()
            .iter()
            .filter(|stage| **stage == Stage::StartSent)
            .count()
            >= 3
    });
    wait_until("the third locked bring-up", || {
        harness.events.levels_of("wired start: no AirPlay connection").len() >= 3
    });
    harness.stop_and_check_released();

    assert_eq!(
        harness.events.statuses(),
        [
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
            LinkStatus::Locked { retry_millis: 20 },
        ]
    );
    let tries = harness.events.levels_of("wired start: no AirPlay connection");
    assert_eq!(tries[0], DiagLevel::Info);
    assert!(tries[1..].iter().all(|level| *level == DiagLevel::Debug), "{tries:?}");
}

#[test]
fn an_iphone_that_connects_but_never_starts_still_fails_on_time() {
    let harness = Harness::new(FakeParts::saved(), 60_000);
    harness.bootstrap.start_timeout_millis.store(1_000, Ordering::Relaxed);
    harness.bootstrap.start();
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    let _phone = harness.phone();
    wait_until("the failure", || harness.events.failure().is_some());
    assert_eq!(
        harness.events.failure().as_deref(),
        Some("The iPhone did not open CarPlay over USB in time")
    );
    assert!(
        harness
            .events
            .levels_of("wired start: no AirPlay connection")
            .is_empty()
    );
    harness.stop_and_check_released();
}

#[test]
fn lockdown_refusing_a_locked_iphone_asks_for_the_unlock_until_a_session_goes_active() {
    let parts = FakeParts::saved();
    parts.script.password_protected.store(true, Ordering::SeqCst);
    let harness = Harness::new(parts, 20);
    harness.bootstrap.start();
    wait_until("a quiet retry", || harness.parts.attaches() >= 3);
    assert_eq!(
        harness.events.statuses(),
        [
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
            LinkStatus::Locked { retry_millis: 20 },
        ]
    );
    let tries = harness.events.levels_of("wired bring-up failed");
    assert_eq!(tries[0], DiagLevel::Info);
    assert!(tries[1..].iter().all(|level| *level == DiagLevel::Debug), "{tries:?}");

    harness.parts.script.password_protected.store(false, Ordering::SeqCst);
    wait_until("carplay-start-session", || harness.parts.reached(Stage::StartSent));
    let mut phone = harness.active_phone();
    phone.close();
    wait_until("the next carplay-start-session", || {
        harness
            .parts
            .reached
            .lock()
            .iter()
            .filter(|stage| **stage == Stage::StartSent)
            .count()
            == 2
    });
    harness.stop_and_check_released();
    assert_eq!(
        harness.events.statuses(),
        [
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
            LinkStatus::Locked { retry_millis: 20 },
            LinkStatus::Starting,
            LinkStatus::ConnectingControl,
        ]
    );
}

#[test]
fn a_failed_bring_up_reaches_the_log_only_through_its_status() {
    let parts = FakeParts::saved();
    *parts.mode.lock() = ControlMode::ChannelClosedNow;
    let harness = Harness::new(parts, 60_000);
    harness.bootstrap.start();
    wait_until("the failure", || harness.events.failure().is_some());
    harness.stop_and_check_released();
    let logs = harness.events.logs.lock().clone();
    assert!(
        !logs.iter().any(|line| line.contains("CarPlay control channel closed")),
        "{logs:#?}"
    );
}

#[test]
fn missing_mfi_fails_before_listening() {
    let parts = Arc::new(FakeParts {
        mfi: false,
        ..Arc::into_inner(FakeParts::saved()).unwrap()
    });
    let harness = Harness::new(parts, 60_000);
    harness.bootstrap.start();
    wait_until("the failure", || harness.events.failure().is_some());
    assert_eq!(
        harness.events.failure().as_deref(),
        Some("MFi coprocessor client is unavailable")
    );
    assert_eq!(harness.parts.net.open_listeners(), 0);
    assert!(!harness.parts.reached(Stage::Control));
    harness.stop_and_check_released();
}

#[derive(Clone, Copy, Debug)]
enum StopAt {
    Attach,
    Pair,
    Lockdown,
    Control,
    StartSent,
    Active,
}

#[test]
fn stop_at_each_stage_leaves_no_thread_socket_or_claimed_interface() {
    for stop_at in [
        StopAt::Attach,
        StopAt::Pair,
        StopAt::Lockdown,
        StopAt::Control,
        StopAt::StartSent,
        StopAt::Active,
    ] {
        let parts = match stop_at {
            StopAt::Pair => FakeParts::new(None, true),
            _ => FakeParts::saved(),
        };
        match stop_at {
            StopAt::Attach => *parts.hold.lock() = Some(Stage::Attach),
            StopAt::Pair => *parts.hold.lock() = Some(Stage::Pair),
            StopAt::Lockdown => parts.script.hold_start_session.store(true, Ordering::SeqCst),
            StopAt::Control => *parts.hold.lock() = Some(Stage::Control),
            StopAt::StartSent | StopAt::Active => {}
        }
        let harness = Harness::new(parts, 20);
        harness.bootstrap.start();
        let mut phone = None;
        match stop_at {
            StopAt::Attach => wait_until("attach", || harness.parts.reached(Stage::Attach)),
            StopAt::Pair => wait_until("pairing", || harness.parts.reached(Stage::Pair)),
            StopAt::Lockdown => wait_until("StartSession", || {
                !harness.parts.script.start_sessions.lock().is_empty()
            }),
            StopAt::Control => wait_until("control", || harness.parts.reached(Stage::Control)),
            StopAt::StartSent => wait_until("start sent", || harness.parts.reached(Stage::StartSent)),
            StopAt::Active => {
                wait_until("start sent", || harness.parts.reached(Stage::StartSent));
                phone = Some(harness.active_phone());
            }
        }
        harness.stop_and_check_released();
        thread::sleep(Duration::from_millis(60));
        assert_eq!(harness.parts.attaches(), 1, "{stop_at:?}");
        assert_eq!(harness.events.failure(), None, "{stop_at:?}");
        assert!(harness.bootstrap.threads_finished(), "{stop_at:?}");
        assert!(!harness.events.sessions.lock().contains(&"ended"), "{stop_at:?}");
        drop(phone);
    }
}

#[test]
fn start_after_stop_brings_up_again_and_close_ends_it_for_good() {
    let harness = Harness::new(FakeParts::saved(), 20);
    harness.bootstrap.start();
    wait_until("start sent", || harness.parts.reached(Stage::StartSent));
    harness.bootstrap.stop();
    harness.bootstrap.start();
    wait_until("the second bring-up", || harness.parts.attaches() == 2);
    harness.bootstrap.close();
    wait_until("every bring-up thread to end", || harness.bootstrap.threads_finished());
    wait_until("the attachments to be released", || harness.parts.everything_released());
    harness.bootstrap.start();
    thread::sleep(Duration::from_millis(60));
    assert_eq!(harness.parts.attaches(), 2);
}

#[test]
fn rejected_pair_record_error_reads_the_lockdown_error_codes() {
    let host = UsbError::Protocol("Lockdown StartSession failed: InvalidHostID".into());
    let record = UsbError::Protocol("lockdown startsession failed: invalidpairrecord".into());
    let other = UsbError::Protocol("Lockdown StartSession failed: PasswordProtected".into());
    assert_eq!(rejected_pair_record_error(&host), Some("InvalidHostID"));
    assert_eq!(rejected_pair_record_error(&record), Some("InvalidPairRecord"));
    assert_eq!(rejected_pair_record_error(&other), None);
    let wrapped = SessionError::Usb(host);
    assert_eq!(rejected_pair_record_error(&wrapped), Some("InvalidHostID"));
}

#[test]
fn iphone_locked_reads_password_protected_from_any_lockdown_step() {
    let service = SessionError::Usb(UsbError::Protocol(
        "Lockdown StartService failed: PasswordProtected".into(),
    ));
    let pairing = SessionError::Usb(UsbError::Pairing(cars_usb::LockdownPairingError::PasswordProtected));
    let host = SessionError::Usb(UsbError::Protocol("Lockdown StartSession failed: InvalidHostID".into()));
    let timeout = SessionError::Usb(UsbError::TimedOut(
        "The iPhone did not open CarPlay over USB in time".into(),
    ));
    assert!(iphone_locked(&service));
    assert!(iphone_locked(&pairing));
    assert!(!iphone_locked(&host));
    assert!(!iphone_locked(&timeout));
}

struct FakeEthernet {
    opened_at: Option<u64>,
    attempted: bool,
}

impl EthernetLink for FakeEthernet {
    fn host_mac(&self) -> Option<[u8; 6]> {
        None
    }

    fn send(&self, _frame: &[u8], _timeout_millis: u64) -> Result<(), UsbError> {
        Ok(())
    }

    fn recv(&self, _timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        Ok(None)
    }

    fn link_opened_at_nanos(&self) -> Option<u64> {
        self.opened_at
    }

    fn traffic_summary(&self, _air_play_port: Option<u16>) -> String {
        String::new()
    }

    fn connection_attempt_since(&self, port: u16, _since_nanos: u64) -> bool {
        assert_eq!(port, 7000);
        self.attempted
    }

    fn close(&self) {}
}

#[test]
fn the_start_again_decision_reads_the_usb_network() {
    let second = NANOS_PER_SECOND;
    let now = 100 * second;
    let stack = WiredStack::new();
    assert_eq!(start_again(&stack, None, 7000), StartAgain::Done);
    let closed_link = FakeEthernet {
        opened_at: None,
        attempted: false,
    };
    assert_eq!(start_again_at(now, &stack, Some(&closed_link), 7000), StartAgain::Wait);
    *stack.start_sent_at_nanos.lock() = Some(70 * second);
    let quiet = FakeEthernet {
        opened_at: Some(95 * second),
        attempted: false,
    };
    assert_eq!(start_again_at(now, &stack, Some(&quiet), 7000), StartAgain::Send);
    let opened_before = FakeEthernet {
        opened_at: Some(60 * second),
        attempted: false,
    };
    assert_eq!(
        start_again_at(now, &stack, Some(&opened_before), 7000),
        StartAgain::Done
    );
    let tried = FakeEthernet {
        opened_at: quiet.opened_at,
        attempted: true,
    };
    assert_eq!(start_again_at(now, &stack, Some(&tried), 7000), StartAgain::Done);
    stack.session_active.store(true, Ordering::SeqCst);
    assert_eq!(start_again_at(now, &stack, Some(&closed_link), 7000), StartAgain::Done);
}

#[test]
fn carkit_traces_report_link_headers_only() {
    assert_eq!(
        wire_summary(&[0xff, 0x5a, 0x00, 0x1a, 0x80, 0x2b, 0x07, 0x0a, 0xee, 0x01]),
        "bytes=10 length=26 flags=128 seq=43 ack=7 session=10"
    );
    assert_eq!(wire_summary(&[0x40, 0x40, 0x00]), "bytes=3");
    assert_eq!(wire_summary(&[0xff, 0x5a, 0, 9, 0, 0, 0, 0]), "bytes=8");
}

#[test]
fn carkit_writes_go_out_in_bounded_pieces() {
    let (host, phone) = duplex_pair();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let log: Diag = Arc::new(move |line: &str| sink.lock().push(line.to_owned()));
    let traced = TracedCarkit::new(host, log.clone(), log);
    let payload: Vec<u8> = (0..600u32).map(|value| value as u8).collect();
    traced.send(&payload).unwrap();
    let mut received = Vec::new();
    let mut pieces = 0;
    while received.len() < payload.len() {
        let piece = phone.recv(CARKIT_SEND_CHUNK_BYTES, 1_000).unwrap().unwrap();
        assert!(piece.len() <= CARKIT_SEND_CHUNK_BYTES);
        received.extend(piece);
        pieces += 1;
    }
    assert_eq!(received, payload);
    assert!(pieces >= 3);
    traced.close();
    traced.close();
    let lines = lines.lock();
    assert!(lines.contains(&"wired link TX completed bytes=600".to_owned()));
    assert_eq!(
        lines.iter().filter(|line| line.starts_with("wired io final")).count(),
        1
    );
}
