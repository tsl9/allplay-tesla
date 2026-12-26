// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/WirelessBootstrapFixture.kt).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use cars_airplay::{
    AirPlayConfig, AirPlayDisplayConfig, AirPlayIdentity, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener,
    CarPlayMediaEngine, IapTunnelHandler, MediaSink, PairingStore, Session,
};
use cars_core::net::ScopedAddress;
use cars_core::{Closeable, DuplexStream};
use cars_iap2::{
    CsmSession, Iap2Frame, Iap2IdentificationConfig, Iap2StartSessionSent, Iap2WirelessControlClient,
    Iap2WirelessControlResult, Iap2WirelessSecurity, WirelessControlArgs,
};
use cars_mfi::MfiAuthenticator;
use cars_platform::{PairingObserver, PairingPrompt};
use cars_plist::Dict;
use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Condvar, Mutex};

use super::{LinkCallback, ReadConfig, WirelessBootstrap, WirelessCarPlay};
use crate::data::feed::{NoPhoneDataTap, PhoneDataTap};
use crate::phone::{Dock, Insets, TouchMode};
use crate::{
    LinkStatus, PhoneConnection, ScreenSpec, SessionConfig, SessionError, WifiConfig, WirelessHotspotBackend,
    WirelessHotspotInfo, WirelessHotspotManager, WirelessParts,
};

pub const POWER_UPDATE: u16 = 0xae01;
pub const TIMEOUT: Duration = Duration::from_secs(10);
pub const RADIO: &str = "02:00:00:00:00:01";

pub fn loopback() -> ScopedAddress {
    ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

pub fn info(addresses: Vec<ScopedAddress>) -> WirelessHotspotInfo {
    WirelessHotspotInfo {
        ssid: "Home".to_owned(),
        passphrase: "secret123".to_owned(),
        security: Iap2WirelessSecurity::WpaWpa2,
        channel: 36,
        frequency_mhz: Some(5180),
        bssid: None,
        interface_name: Some("wlan0".to_owned()),
        host_address: addresses.first().copied(),
        band_label: "5GHz".to_owned(),
        backend: WirelessHotspotBackend::ExistingWifi,
        host_addresses: addresses,
        access_point_bssid: None,
    }
}

pub fn session_config(join_timeout_millis: u64) -> SessionConfig {
    SessionConfig {
        device_name: "cars".to_owned(),
        car_label: "cars".to_owned(),
        car_icons: Vec::new(),
        screen: ScreenSpec {
            width: 1280,
            height: 720,
            fps: 60,
            physical_mm: (0, 0),
            safe: Insets::default(),
            rounded_corners: false,
            dock: Dock::Auto,
            touch: TouchMode::Swipe,
            draw_outside_safe: false,
        },
        cluster: None,
        identity: AirPlayIdentity {
            private_key: [0; 32],
            public_key: [7; 32],
            pairing_id: "receiver".to_owned(),
        },
        pairings: Arc::new(PairingStore::new(None)),
        wifi: Some(WifiConfig {
            ssid: "Home".to_owned(),
            passphrase: "secret123".to_owned(),
            security: Iap2WirelessSecurity::WpaWpa2,
            interface: None,
        }),
        iphone_bluetooth_address: None,
        hevc: false,
        microphone: true,
        buffered_music: false,
        speech_without_8_and_16_khz: false,
        right_hand_drive: false,
        join_timeout_millis,
    }
}

/// CarPlayConfig's part for the tests: the settings' screen on an ephemeral port, so parallel tests never collide.
pub fn air_play(config: &SessionConfig) -> AirPlayConfig {
    let mut air_play = AirPlayConfig::new(
        &config.device_name,
        RADIO,
        "",
        "950.7.1",
        AirPlayDisplayConfig::new(config.screen.width, config.screen.height),
    );
    air_play.port = 0;
    air_play.microphone = config.microphone;
    air_play
}

pub fn carplay(known_iphone: bool) -> WirelessCarPlay {
    WirelessCarPlay {
        air_play: Arc::new(|config| Ok(air_play(config))),
        keyframes: Arc::new(|_| {}),
        iphone_known: Arc::new(move || known_iphone),
    }
}

pub fn await_true(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "condition not met in 10 s");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn bindable(port: u16) -> bool {
    TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).is_ok()
}

pub fn assert_ok(status: &str) {
    assert!(status.starts_with("RTSP/1.0 200"), "{status}");
}

/// Hears the debug log, and passes every call on to `inner`.
pub struct RecordingListener {
    pub logs: Arc<Mutex<Vec<String>>>,
    inner: Arc<dyn AirPlaySessionListener>,
}

pub struct NoListener;
impl AirPlaySessionListener for NoListener {}

impl AirPlaySessionListener for RecordingListener {
    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        self.inner.on_session_active(session);
    }

    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        self.inner.on_session_ended(session);
    }

    fn on_command(&self, session: &Arc<AirPlaySession>, command_type: &str, params: &Dict) {
        self.inner.on_command(session, command_type, params);
    }

    fn on_debug_log(&self, message: &str) {
        self.logs.lock().push(message.to_owned());
        self.inner.on_debug_log(message);
    }
}

pub struct NoSink;
impl MediaSink for NoSink {}

/// Where each fake bring-up blocks until the test lets it go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    MakeParts,
    Network,
    Media,
    Radio,
    Advertise,
    ConnectIphone,
}

pub struct Gate {
    pub stage: Stage,
    reached: Sender<()>,
    release: Receiver<()>,
}

pub struct GateHandle {
    pub reached: Receiver<()>,
    pub release: Sender<()>,
}

pub fn gate(stage: Stage) -> (Arc<Gate>, GateHandle) {
    let (reached_tx, reached_rx) = crossbeam_channel::unbounded();
    let (release_tx, release_rx) = crossbeam_channel::unbounded();
    (
        Arc::new(Gate {
            stage,
            reached: reached_tx,
            release: release_rx,
        }),
        GateHandle {
            reached: reached_rx,
            release: release_tx,
        },
    )
}

impl Gate {
    pub fn pass(&self, stage: Stage) {
        if stage == self.stage {
            let _ = self.reached.send(());
            let _ = self.release.recv_timeout(TIMEOUT);
        }
    }
}

/// Never speaks; `end_from_peer` is the iPhone dropping the link, `close` is ours.
#[derive(Default)]
pub struct SilentStream {
    pub closes: AtomicUsize,
    ended: Mutex<bool>,
    changed: Condvar,
}

impl SilentStream {
    pub fn end_from_peer(&self) {
        *self.ended.lock() = true;
        self.changed.notify_all();
    }
}

impl DuplexStream for SilentStream {
    fn send(&self, _data: &[u8]) -> std::io::Result<()> {
        Ok(())
    }

    fn recv(&self, _max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>> {
        let mut ended = self.ended.lock();
        if !*ended {
            let _ = self
                .changed
                .wait_for(&mut ended, Duration::from_millis(timeout_millis.min(100)));
        }
        Ok(if *ended { Some(Vec::new()) } else { None })
    }

    fn close(&self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
        self.end_from_peer();
    }
}

pub struct FakeNetwork {
    info: WirelessHotspotInfo,
    on_start: Arc<dyn Fn() + Send + Sync>,
    gate: Option<Arc<Gate>>,
    pub closes: Arc<AtomicUsize>,
}

impl WirelessHotspotManager for FakeNetwork {
    fn start(&self, _timeout_millis: u64) -> Result<WirelessHotspotInfo, SessionError> {
        if let Some(gate) = &self.gate {
            gate.pass(Stage::Network);
        }
        (self.on_start)();
        Ok(self.info.clone())
    }

    fn close(&self) {
        self.closes.fetch_add(1, Ordering::SeqCst);
    }
}

/// The media engine, its tunnel handler kept for the test.
struct CapturingMedia {
    engine: Arc<dyn AirPlayMediaHandler>,
    tunnel_handler: Arc<Mutex<Option<IapTunnelHandler>>>,
}

impl AirPlayMediaHandler for CapturingMedia {
    fn on_screen(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<u16> {
        self.engine.on_screen(session, stream_type, stream)
    }

    fn on_audio(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<Dict> {
        self.engine.on_audio(session, stream_type, stream)
    }

    fn on_data_stream(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        self.engine.on_data_stream(session, stream)
    }

    fn on_buffered_audio(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        self.engine.on_buffered_audio(session, stream)
    }

    fn on_buffered_audio_control(&self, session: &Session, method: &str, body: &Dict) -> Option<Dict> {
        self.engine.on_buffered_audio_control(session, method, body)
    }

    fn on_feedback(&self, session: &Session) -> Option<Dict> {
        self.engine.on_feedback(session)
    }

    fn on_teardown(&self, session: &Session, stream_type: i32) {
        self.engine.on_teardown(session, stream_type);
    }

    fn on_session_closed(&self, session: &Session) {
        self.engine.on_session_closed(session);
    }

    fn set_iap_tunnel_handler(&self, handler: Option<IapTunnelHandler>) {
        self.tunnel_handler.lock().clone_from(&handler);
        self.engine.set_iap_tunnel_handler(handler);
    }

    fn on_setup_response_sent(&self, session: &Session) {
        self.engine.on_setup_response_sent(session);
    }

    fn on_audio_duck(&self, session: &Session, ducked: bool, params: &Dict) {
        self.engine.on_audio_duck(session, ducked, params);
    }
}

/// No Wi-Fi, Bluetooth or MFi. Each iAP2 run reports ready, then lasts as long as its link.
pub struct FakeParts {
    info: WirelessHotspotInfo,
    on_network_start: Arc<dyn Fn() + Send + Sync>,
    on_advertise: Arc<dyn Fn(&AirPlayConfig) + Send + Sync>,
    gate: Option<Arc<Gate>>,
    pub link: Arc<SilentStream>,
    pub tunnel_handler: Arc<Mutex<Option<IapTunnelHandler>>>,
    pub ready_runs: AtomicUsize,
    pub bootstrap_timeouts: Mutex<Vec<u64>>,
    /// Each iAP2 run's identification and whether it had a location provider, Bluetooth's first.
    pub runs: Mutex<Vec<(Iap2IdentificationConfig, bool)>>,
    /// The Wi-Fi network each start of the network was given.
    pub networks: Mutex<Vec<String>>,
    pub network_closes: Arc<AtomicUsize>,
    pub advertisement_closes: Arc<AtomicUsize>,
    pub connected: AtomicBool,
    /// The Bluetooth run sends CarPlayStartSession as the iPhone asks for it.
    pub start_session: bool,
    /// What calling the iPhone asks the user, as a Bluetooth pairing would.
    pub pairing_prompts: Vec<PairingPrompt>,
}

impl FakeParts {
    pub fn tunnel_handler(&self) -> Option<IapTunnelHandler> {
        self.tunnel_handler.lock().clone()
    }
}

struct CountedCloseable(Arc<AtomicUsize>);

impl Closeable for CountedCloseable {
    fn close(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl WirelessParts for FakeParts {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        None
    }

    fn network(&self, now: &SessionConfig) -> Result<Box<dyn WirelessHotspotManager>, SessionError> {
        if let Some(wifi) = &now.wifi {
            self.networks.lock().push(wifi.ssid.clone());
        }
        Ok(Box::new(FakeNetwork {
            info: self.info.clone(),
            on_start: self.on_network_start.clone(),
            gate: self.gate.clone(),
            closes: self.network_closes.clone(),
        }))
    }

    fn radio_address(&self) -> Result<String, SessionError> {
        if let Some(gate) = &self.gate {
            gate.pass(Stage::Radio);
        }
        Ok(RADIO.to_owned())
    }

    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
        if let Some(gate) = &self.gate {
            gate.pass(Stage::Media);
        }
        Arc::new(CapturingMedia {
            engine: CarPlayMediaEngine::new(sink, microphone_enabled),
            tunnel_handler: self.tunnel_handler.clone(),
        })
    }

    fn advertise(
        &self,
        config: &AirPlayConfig,
        _identity: &AirPlayIdentity,
        _addresses: &[ScopedAddress],
    ) -> Result<Box<dyn Closeable>, SessionError> {
        if let Some(gate) = &self.gate {
            gate.pass(Stage::Advertise);
        }
        (self.on_advertise)(config);
        Ok(Box::new(CountedCloseable(self.advertisement_closes.clone())))
    }

    fn connect_iphone(
        &self,
        _now: &SessionConfig,
        on_pairing: PairingObserver,
    ) -> Result<Arc<dyn DuplexStream>, SessionError> {
        if let Some(gate) = &self.gate {
            gate.pass(Stage::ConnectIphone);
        }
        for prompt in &self.pairing_prompts {
            on_pairing(*prompt);
        }
        self.connected.store(true, Ordering::SeqCst);
        Ok(self.link.clone())
    }

    fn control(
        &self,
        session: Arc<dyn CsmSession>,
        args: WirelessControlArgs,
    ) -> Result<Iap2WirelessControlResult, SessionError> {
        self.runs
            .lock()
            .push((args.identification.clone(), args.location_provider.is_some()));
        let tunnel = args.timeout_millis == Iap2WirelessControlClient::NO_TIMEOUT_MILLIS;
        if !tunnel {
            self.bootstrap_timeouts.lock().push(args.timeout_millis);
            if self.start_session {
                (args.before_start_session)()?;
                (args.on_start_session_sent)(Iap2StartSessionSent {
                    sent_at_nanos: cars_core::time::nano_time(),
                });
            }
        }
        if let Ok(frame) = Iap2Frame::new(POWER_UPDATE, Vec::new()) {
            (args.on_incoming)(&frame);
        }
        // Only the tunnel runs without a deadline.
        if tunnel {
            self.ready_runs.fetch_add(1, Ordering::SeqCst);
            (args.on_ready)();
        }
        // Like the real client, a dead link ends the run with an error.
        while !session.is_closed() {
            if session.recv(50).is_err() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Err(SessionError::Io(std::io::Error::other("iAP2 link ended")))
    }
}

pub struct HarnessOptions {
    pub tap: Arc<dyn PhoneDataTap>,
    pub known_iphone: bool,
    pub join_timeout_millis: u64,
    pub sink: Arc<dyn MediaSink>,
    pub sessions: Arc<dyn AirPlaySessionListener>,
    pub on_link: LinkCallback,
    pub gate: Option<Arc<Gate>>,
    pub retry_millis: u64,
    pub read_config: Option<ReadConfig>,
    pub start_session: bool,
    pub first_tcp_millis: Option<u64>,
    pub pairing_prompts: Vec<PairingPrompt>,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            tap: Arc::new(NoPhoneDataTap),
            known_iphone: false,
            join_timeout_millis: 30_000,
            sink: Arc::new(NoSink),
            sessions: Arc::new(NoListener),
            on_link: Arc::new(|_| {}),
            gate: None,
            retry_millis: super::RETRY_DELAY_MILLIS,
            read_config: None,
            start_session: false,
            first_tcp_millis: None,
            pairing_prompts: Vec::new(),
        }
    }
}

/// A bootstrap over fakes on 127.0.0.1; each stack's parts and advertised port are recorded.
pub struct Harness {
    pub logs: Arc<Mutex<Vec<String>>>,
    pub stacks: Arc<AtomicUsize>,
    pub parts: Arc<Mutex<Vec<Arc<FakeParts>>>>,
    pub previous_port_free: Arc<AtomicBool>,
    pub statuses: Receiver<LinkStatus>,
    pub advertised: Receiver<AirPlayConfig>,
    advertised_ports: Receiver<u16>,
    pub bootstrap: Arc<WirelessBootstrap>,
}

impl Harness {
    pub fn new() -> Self {
        Self::with(HarnessOptions::default())
    }

    pub fn with(options: HarnessOptions) -> Self {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let stacks = Arc::new(AtomicUsize::new(0));
        let parts = Arc::new(Mutex::new(Vec::<Arc<FakeParts>>::new()));
        let previous_port_free = Arc::new(AtomicBool::new(false));
        let previous_port = Arc::new(AtomicU16::new(0));
        let (status_tx, statuses) = crossbeam_channel::unbounded();
        let (advertised_tx, advertised) = crossbeam_channel::unbounded();
        let (port_tx, advertised_ports) = crossbeam_channel::unbounded();
        let listener = Arc::new(RecordingListener {
            logs: logs.clone(),
            inner: options.sessions.clone(),
        });
        let made = (stacks.clone(), parts.clone(), previous_port_free.clone(), previous_port);
        let gate = options.gate.clone();
        let start_session = options.start_session;
        let pairing_prompts = options.pairing_prompts.clone();
        let bootstrap = WirelessBootstrap::new(
            session_config(options.join_timeout_millis),
            options.sink.clone(),
            listener,
            options.tap.clone(),
            carplay(options.known_iphone),
            options.retry_millis,
            Arc::new(move || {
                let (stacks, parts, previous_free, previous_port) = &made;
                if stacks.fetch_add(1, Ordering::SeqCst) + 1 > 1 {
                    previous_free.store(bindable(previous_port.load(Ordering::SeqCst)), Ordering::SeqCst);
                }
                if let Some(gate) = &gate {
                    gate.pass(Stage::MakeParts);
                }
                let previous_port = previous_port.clone();
                let advertised_tx = advertised_tx.clone();
                let port_tx = port_tx.clone();
                let made = Arc::new(FakeParts {
                    info: info(vec![loopback()]),
                    on_network_start: Arc::new(|| {}),
                    on_advertise: Arc::new(move |config: &AirPlayConfig| {
                        previous_port.store(config.port, Ordering::SeqCst);
                        let _ = port_tx.send(config.port);
                        let _ = advertised_tx.send(config.clone());
                    }),
                    gate: gate.clone(),
                    link: Arc::new(SilentStream::default()),
                    tunnel_handler: Arc::new(Mutex::new(None)),
                    ready_runs: AtomicUsize::new(0),
                    bootstrap_timeouts: Mutex::new(Vec::new()),
                    runs: Mutex::new(Vec::new()),
                    networks: Mutex::new(Vec::new()),
                    network_closes: Arc::new(AtomicUsize::new(0)),
                    advertisement_closes: Arc::new(AtomicUsize::new(0)),
                    connected: AtomicBool::new(false),
                    start_session,
                    pairing_prompts: pairing_prompts.clone(),
                });
                parts.lock().push(made.clone());
                Ok(made as Arc<dyn WirelessParts>)
            }),
        );
        bootstrap.set_on_status(Arc::new(move |status| {
            let _ = status_tx.send(status);
        }));
        bootstrap.set_on_link(options.on_link.clone());
        if let Some(millis) = options.first_tcp_millis {
            bootstrap.set_first_tcp_millis(millis);
        }
        if let Some(read_config) = options.read_config.clone() {
            bootstrap.set_read_config(read_config);
        }
        bootstrap.start();
        Self {
            logs,
            stacks,
            parts,
            previous_port_free,
            statuses,
            advertised,
            advertised_ports,
            bootstrap,
        }
    }

    /// Reconnect: ends this bring-up and starts the next.
    pub fn restart(&self) {
        self.bootstrap.restart();
    }

    pub fn next_port(&self) -> u16 {
        self.advertised_ports.recv_timeout(TIMEOUT).unwrap()
    }

    pub fn last_parts(&self) -> Arc<FakeParts> {
        await_true(|| !self.parts.lock().is_empty());
        self.parts.lock().last().cloned().unwrap()
    }

    pub fn first_parts(&self) -> Arc<FakeParts> {
        await_true(|| !self.parts.lock().is_empty());
        self.parts.lock().first().cloned().unwrap()
    }

    pub fn status(&self) -> Option<LinkStatus> {
        self.statuses.recv_timeout(TIMEOUT).ok()
    }

    pub fn logged(&self, line: &str) -> bool {
        self.logs.lock().iter().any(|logged| logged == line)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.bootstrap.close();
    }
}

/// Plain RTSP as an iPhone sends it before pairing; reads each response whole.
pub struct RtspClient {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    cseq: u32,
}

impl RtspClient {
    pub fn new(port: u16) -> Self {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Self {
            stream,
            reader,
            cseq: 0,
        }
    }

    pub fn request(&mut self, method: &str, path: &str, body: &[u8]) -> String {
        self.cseq += 1;
        let head = format!(
            "{method} {path} RTSP/1.0\r\nCSeq: {}\r\nContent-Length: {}\r\n\r\n",
            self.cseq,
            body.len()
        );
        let mut request = head.into_bytes();
        request.extend_from_slice(body);
        self.stream.write_all(&request).unwrap();
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            assert!(self.reader.read_line(&mut line).unwrap() > 0, "connection closed");
            let line = line.trim_end_matches(['\r', '\n']).to_owned();
            if line.is_empty() {
                break;
            }
            lines.push(line);
        }
        let length = lines
            .iter()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut content = vec![0; length];
        self.reader.read_exact(&mut content).unwrap();
        lines.first().cloned().unwrap_or_default()
    }
}
