// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cars_airplay::{
    AirPlayConfig, AirPlayIdentity, AirPlayInfoPlist, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener,
    CarPlayMediaEngine, IapTunnelHandler, MediaSink, PairingStore,
};
use cars_core::net::{NetStack, OsNetStack, ScopedAddress};
use cars_core::{Closeable, no_diag};
use cars_crypto::{OsRandom, RandomSource};
use cars_iap2::link::engine::{Event, Iap2LinkConfig, Iap2LinkEngine};
use cars_iap2::wire::csm_framer::Iap2CsmFramer;
use cars_iap2::{
    CsmSession, Iap2Frame, Iap2IdentificationClient, Iap2IdentificationConfig, Iap2MfiAuthenticationClient,
    Iap2Parameter, Iap2ParameterList, Iap2Session, Iap2WirelessIdentification, Iap2WirelessLinkRole,
};
use cars_media::{CarPlayMediaSink, MediaError, PcmLine, PcmLineFactory, ScreenKind, VideoFrame, VideoOutput};
use cars_mfi::{LocalMfiAuthenticationClient, MfiAuthenticator};
use cars_plist::Value;
use cars_session::carplay::config::CarPlayConfig;
use cars_session::carplay::link::{CarPlayLinks, reporting_feedback};
use cars_session::listener::{AirPlayListener, SessionFactory};
use cars_session::phone::{AltscreenCards, AltscreenContent, ClusterSpec, Dock, Insets, ScreenArea, TouchMode};
use cars_session::{PhoneControl, PhoneLink, ScreenSpec, SessionConfig, TouchPoint};
use cars_testkit::fake_phone::{AccessoryPairing, EventCommand, FakePhone, IapSender};
use cars_usb::ncm::netstack::NcmNetStack;
use cars_usb::{EthernetLink, UsbError};
use cms::cert::x509::der::asn1::{BitString, GeneralizedTime, UtcTime};
use cms::cert::x509::der::oid::db::rfc5912::ECDSA_WITH_SHA_256;
use cms::cert::x509::der::{Decode, Encode};
use cms::cert::x509::serial_number::SerialNumber;
use cms::cert::x509::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use cms::cert::x509::time::{Time, Validity};
use cms::cert::x509::{Certificate, TbsCertificate, Version};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey};
use parking_lot::{Condvar, Mutex};

const WAIT: Duration = Duration::from_secs(15);
const RADIO: &str = "02:00:00:00:00:01";
const DEVICE_NAME: &str = "cars e2e";
const SCREEN_WIDTH: i32 = 1280;
const SCREEN_HEIGHT: i32 = 720;

const AVCC: &[u8] = include_bytes!("../../../testdata/h264/avcC.bin");
const FRAMES: [&[u8]; 3] = [
    include_bytes!("../../../testdata/h264/frame0.h264"),
    include_bytes!("../../../testdata/h264/frame1.h264"),
    include_bytes!("../../../testdata/h264/frame2.h264"),
];
const FIXTURE_WIDTH: u32 = 320;
const FIXTURE_HEIGHT: u32 = 240;

const MAIN_SCREEN: u8 = 110;
const ALT_SCREEN: u8 = 111;
const CLUSTER_WIDTH: i32 = 1440;
const CLUSTER_HEIGHT: i32 = 540;
const ALT_AUDIO: u8 = 101;
const LPCM_16K_MONO: u64 = 0x10;
const SAMPLES_PER_PACKET: u32 = 160;
const AUDIO_PACKETS: u32 = 40;
const PCM_SAMPLE: i16 = 0x1234;

const SCREEN_CONNECTION: u64 = 0x5c5c_0001;
const CLUSTER_CONNECTION: u64 = 0x5c5c_0004;
const AUDIO_CONNECTION: u64 = 0x5c5c_0002;
const IAP_CONNECTION: u64 = 0x5c5c_0003;
const IAP_SEED: u64 = 0x1a2b_3c4d;

const START_IDENTIFICATION: u16 = Iap2IdentificationClient::START_IDENTIFICATION;
const IDENTIFICATION_INFORMATION: u16 = Iap2IdentificationClient::IDENTIFICATION_INFORMATION;
const IDENTIFICATION_ACCEPTED: u16 = Iap2IdentificationClient::IDENTIFICATION_ACCEPTED;
const REQUEST_CERTIFICATE: u16 = 0xaa00;
const CERTIFICATE: u16 = 0xaa01;
const REQUEST_CHALLENGE: u16 = 0xaa02;
const CHALLENGE_RESPONSE: u16 = 0xaa03;
const AUTHENTICATION_SUCCEEDED: u16 = 0xaa05;

const NCM_RECEIVER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
const NCM_PHONE_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];
const NCM_LINK_FRAMES: usize = 4_096;

#[test]
fn a_phone_connects_streams_touches_tunnels_and_reconnects_over_os_loopback() {
    run_scenario(&os_loopback());
}

#[test]
fn a_phone_connects_streams_touches_tunnels_and_reconnects_over_two_ncm_stacks() {
    let stacks = ncm_pair();
    run_scenario(&stacks);
    stacks.close();
}

#[test]
fn the_cluster_is_declared_and_its_stream_reaches_its_own_screen_beside_the_main_one() {
    let stacks = os_loopback();
    let receiver = HeadUnit::start_with(
        &stacks,
        Some(ClusterSpec {
            width: CLUSTER_WIDTH,
            height: CLUSTER_HEIGHT,
            physical_mm: None,
            safe: Insets::default(),
            areas: vec![ScreenArea {
                width: CLUSTER_WIDTH,
                height: CLUSTER_HEIGHT,
                x: 0,
                y: 0,
                safe: None,
            }],
            content: AltscreenContent::MapCard,
            cards: AltscreenCards::Top,
        }),
    );
    let identity = AirPlayIdentity::generate(&OsRandom);
    let mut phone = FakePhone::connect_with_identity(
        stacks.phone.clone(),
        None,
        stacks.remote(receiver.port),
        identity,
        Arc::new(OsRandom),
    )
    .unwrap();

    let info = phone.info().unwrap();
    let displays = info["displays"].as_array().unwrap();
    assert_eq!(displays.len(), 2);
    let alt = displays[1].as_dict().unwrap();
    assert_eq!(alt["type"].as_i64(), Some(i64::from(ALT_SCREEN)));
    assert_eq!(alt["uuid"].as_str(), Some(AirPlayInfoPlist::ALT_UUID));
    assert_eq!(alt["widthPixels"].as_i64(), Some(i64::from(CLUSTER_WIDTH)));
    assert_eq!(alt["heightPixels"].as_i64(), Some(i64::from(CLUSTER_HEIGHT)));
    assert_ne!(
        displays[0].as_dict().unwrap()["uuid"].as_str(),
        Some(AirPlayInfoPlist::ALT_UUID)
    );

    let accessory = phone.pair_setup().unwrap();
    phone.pair_verify(&accessory).unwrap();
    phone.auth_setup().unwrap();
    let setup = phone.setup_session(false, &[]).unwrap();
    assert!(setup.enabled_features.iter().any(|feature| feature == "altScreen"));
    phone.connect_events(setup.event_port).unwrap();
    phone.record().unwrap();
    receiver.sessions.await_count("active", 1);
    let session = receiver.links.live().unwrap().session().clone();

    let mut main = phone.setup_screen(SCREEN_CONNECTION).unwrap();
    let mut cluster = phone.setup_alt_screen(CLUSTER_CONNECTION).unwrap();
    assert_eq!(session.cluster_stream(), 1);
    assert_eq!(
        session.cluster_url().as_deref(),
        Some("maps:/car/instrumentcluster?showETA=yes&maneuverLayout=topAligned")
    );
    main.send_config(AVCC).unwrap();
    cluster.send_config(AVCC).unwrap();
    for frame in FRAMES {
        main.send_frame(ntp_now(), &length_prefixed(frame)).unwrap();
    }
    for frame in FRAMES.iter().take(2) {
        cluster.send_frame(ntp_now(), &length_prefixed(frame)).unwrap();
    }
    wait_until("the fixture frames on both screens", || {
        receiver.video.presented(ScreenKind::Main).len() == FRAMES.len()
            && receiver.video.presented(ScreenKind::Cluster).len() == 2
    });
    assert!(receiver.video.activity().contains(&(ScreenKind::Cluster, true)));
    for (width, height) in receiver.video.presented(ScreenKind::Cluster) {
        assert_eq!((width, height), (FIXTURE_WIDTH, FIXTURE_HEIGHT));
    }

    assert!(receiver.links.live().unwrap().cluster_ui(false));
    let stop = recv_command(&phone, "stopUI", WAIT).unwrap();
    assert_eq!(
        stop.body
            .get("params")
            .and_then(Value::as_dict)
            .and_then(|params| params.get("uuid"))
            .and_then(Value::as_str),
        Some(AirPlayInfoPlist::ALT_UUID)
    );

    phone.teardown_streams(&[ALT_SCREEN]).unwrap();
    wait_until("the cluster stream to stop", || {
        receiver.video.activity().last() == Some(&(ScreenKind::Cluster, false))
    });
    assert_eq!(session.cluster_stream(), 0);
    assert!(!receiver.links.live().unwrap().cluster_ui(true));
    main.send_frame(ntp_now(), &length_prefixed(FRAMES[0])).unwrap();
    wait_until("the main screen to go on alone", || {
        receiver.video.presented(ScreenKind::Main).len() == FRAMES.len() + 1
    });

    phone.teardown_streams(&[MAIN_SCREEN]).unwrap();
    drop((main, cluster));
    phone.teardown().unwrap();
    receiver.sessions.await_count("ended", 1);
    receiver.close();
}

fn run_scenario(stacks: &Stacks) {
    let receiver = HeadUnit::start(stacks);
    let remote = stacks.remote(receiver.port);
    let identity = AirPlayIdentity::generate(&OsRandom);

    let accessory = first_connection(stacks, &receiver, remote, &identity);
    reconnection(stacks, &receiver, remote, &identity, &accessory);

    assert_eq!(receiver.pairing_saves.load(Ordering::SeqCst), 1);
    assert_eq!(receiver.sessions.transport_errors(), Vec::<String>::new());
    receiver.close();
}

fn first_connection(
    stacks: &Stacks,
    receiver: &HeadUnit,
    remote: SocketAddr,
    identity: &AirPlayIdentity,
) -> AccessoryPairing {
    let mut phone =
        FakePhone::connect_with_identity(stacks.phone.clone(), None, remote, identity.clone(), Arc::new(OsRandom))
            .unwrap();

    let info = phone.info().unwrap();
    assert_eq!(info["name"].as_str(), Some(DEVICE_NAME));
    assert_eq!(
        info["deviceID"].as_str(),
        Some(CarPlayConfig::device_id(&receiver.identity).as_str())
    );

    let accessory = phone.pair_setup().unwrap();
    assert_eq!(accessory.identifier, receiver.identity.pairing_id);
    assert_eq!(accessory.public_key, receiver.identity.public_key);
    assert_eq!(
        receiver.pairings.get(&identity.pairing_id),
        Some(identity.public_key.to_vec())
    );
    phone.pair_verify(&accessory).unwrap();

    let auth = phone.auth_setup().unwrap();
    assert_eq!(auth.certificate, receiver.mfi.certificate);
    assert_eq!(auth.signature.len(), 64);
    assert_eq!(auth.intermediate_certificate, None);
    assert_eq!(receiver.mfi.signatures.load(Ordering::SeqCst), 1);

    let setup = phone.setup_session(false, &[]).unwrap();
    phone.connect_events(setup.event_port).unwrap();
    phone.record().unwrap();
    receiver.sessions.await_count("active", 1);
    let link = receiver.links.live().unwrap();
    let heard = link.heard_nanos();
    phone.feedback().unwrap();
    assert!(link.heard_nanos() > heard);

    let mut iap = phone.setup_iap(IAP_CONNECTION, IAP_SEED).unwrap();
    let mut device = Device::new(&receiver.mfi);
    device.pump_until(
        &phone,
        &mut iap,
        "the tunneled identification and authentication",
        |device| device.authenticated,
    );
    assert_eq!(
        receiver.tunnels.results.1.recv_timeout(WAIT).unwrap(),
        Ok(()),
        "the receiver's side of the tunnel"
    );
    assert_eq!(receiver.mfi.signatures.load(Ordering::SeqCst), 2);
    assert_eq!(
        device.received,
        vec![IDENTIFICATION_INFORMATION, CERTIFICATE, CHALLENGE_RESPONSE]
    );

    let mut screen = phone.setup_screen(SCREEN_CONNECTION).unwrap();
    screen.send_config(AVCC).unwrap();
    for frame in FRAMES {
        screen.send_frame(ntp_now(), &length_prefixed(frame)).unwrap();
    }
    device.pump_until(&phone, &mut iap, "the fixture frames on the main screen", |_| {
        receiver.video.presented(ScreenKind::Main).len() == FRAMES.len()
    });
    for (width, height) in receiver.video.presented(ScreenKind::Main) {
        assert_eq!((width, height), (FIXTURE_WIDTH, FIXTURE_HEIGHT));
    }
    assert!(receiver.video.activity().contains(&(ScreenKind::Main, true)));

    let mut audio = phone
        .setup_audio(ALT_AUDIO, AUDIO_CONNECTION, "default", LPCM_16K_MONO)
        .unwrap();
    let payload: Vec<u8> = (0..SAMPLES_PER_PACKET).flat_map(|_| PCM_SAMPLE.to_be_bytes()).collect();
    for _ in 0..AUDIO_PACKETS {
        audio.send_packet(&payload, SAMPLES_PER_PACKET).unwrap();
        device.pump(&phone, &mut iap);
    }
    device.pump_until(&phone, &mut iap, "the LPCM packets on a line", |_| {
        receiver.lines.written().len() == (SAMPLES_PER_PACKET * AUDIO_PACKETS) as usize
    });
    assert_eq!(receiver.lines.opened(), vec![(16_000, 1)]);
    let written = receiver.lines.written();
    assert!(written.iter().all(|&sample| sample == PCM_SAMPLE), "{written:?}");

    let finger = TouchPoint {
        id: 7,
        x: 0.25,
        y: 0.5,
        down: true,
    };
    let control = link.control();
    let report = touch_until_reported(control.as_ref(), finger, |within| {
        device.take_command(&phone, &mut iap, "hidSendReport", within)
    });
    assert_touch(&report, finger);
    let lifted = TouchPoint { down: false, ..finger };
    control.touch(&[lifted]);
    let report = device.take_command(&phone, &mut iap, "hidSendReport", WAIT).unwrap();
    assert_touch(&report, lifted);

    phone.teardown_streams(&[MAIN_SCREEN, ALT_AUDIO]).unwrap();
    device.pump_until(&phone, &mut iap, "the streams to stop", |_| {
        receiver.video.activity().last() == Some(&(ScreenKind::Main, false)) && receiver.lines.all_closed()
    });

    drop((screen, audio));
    phone.teardown().unwrap();
    drop(iap);
    receiver.sessions.await_count("ended", 1);
    wait_until("the live link to end", || receiver.links.live().is_none());
    wait_until("the tunneled iAP2 link to end", || receiver.tunnels.all_ended());
    accessory
}

fn reconnection(
    stacks: &Stacks,
    receiver: &HeadUnit,
    remote: SocketAddr,
    identity: &AirPlayIdentity,
    accessory: &AccessoryPairing,
) {
    let mut phone =
        FakePhone::connect_with_identity(stacks.phone.clone(), None, remote, identity.clone(), Arc::new(OsRandom))
            .unwrap();
    phone.pair_verify(accessory).unwrap();
    let setup = phone.setup_session(false, &[]).unwrap();
    phone.connect_events(setup.event_port).unwrap();
    phone.record().unwrap();
    receiver.sessions.await_count("active", 2);

    let finger = TouchPoint {
        id: 3,
        x: 0.75,
        y: 0.125,
        down: true,
    };
    let control = receiver.links.live().unwrap().control();
    let report = touch_until_reported(control.as_ref(), finger, |within| {
        recv_command(&phone, "hidSendReport", within)
    });
    assert_touch(&report, finger);

    phone.teardown().unwrap();
    receiver.sessions.await_count("ended", 2);
    wait_until("the live link to end", || receiver.links.live().is_none());
}

/// A touch sent before the receiver has accepted the event channel is dropped, as upstream drops it; the finger
/// stays down until one goes out.
fn touch_until_reported(
    control: &dyn PhoneControl,
    finger: TouchPoint,
    mut reported: impl FnMut(Duration) -> Option<EventCommand>,
) -> EventCommand {
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "no touch reached the phone");
        control.touch(&[finger]);
        if let Some(report) = reported(Duration::from_millis(200)) {
            return report;
        }
    }
}

fn assert_touch(report: &EventCommand, finger: TouchPoint) {
    assert_eq!(report.body["uuid"].as_str(), Some("2a2a2a2a"));
    let bytes = report.body["hidReport"].as_data().unwrap();
    assert_eq!(bytes.len(), 12);
    let expected_x = (finger.x * f64::from(SCREEN_WIDTH)).round() as u16;
    let expected_y = (finger.y * f64::from(SCREEN_HEIGHT)).round() as u16;
    assert_eq!(bytes[0], 0);
    assert_eq!(bytes[1], u8::from(finger.down));
    assert_eq!(u16::from_le_bytes([bytes[2], bytes[3]]), expected_x);
    assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), expected_y);
}

fn recv_command(phone: &FakePhone, command_type: &str, within: Duration) -> Option<EventCommand> {
    let deadline = Instant::now() + within;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match phone.recv_event(remaining).unwrap() {
            Some(event) if event.command_type == command_type => return Some(event),
            Some(_) => {}
            None => return None,
        }
    }
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn ntp_now() -> u64 {
    let since_unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let seconds = since_unix.as_secs() + 2_208_988_800;
    let fraction = (u64::from(since_unix.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds << 32) | fraction
}

fn length_prefixed(annex_b: &[u8]) -> Vec<u8> {
    let nal = annex_b.strip_prefix(&[0, 0, 0, 1]).unwrap();
    [&u32::try_from(nal.len()).unwrap().to_be_bytes()[..], nal].concat()
}

struct Stacks {
    receiver: Arc<dyn NetStack>,
    phone: Arc<dyn NetStack>,
    bind: ScopedAddress,
    ncm: Vec<Arc<NcmNetStack>>,
}

impl Stacks {
    fn remote(&self, port: u16) -> SocketAddr {
        match self.bind.address() {
            IpAddr::V6(address) => SocketAddr::V6(SocketAddrV6::new(address, port, 0, self.bind.scope_id())),
            address => SocketAddr::new(address, port),
        }
    }

    fn close(&self) {
        for stack in &self.ncm {
            stack.close();
        }
    }
}

fn os_loopback() -> Stacks {
    let net = OsNetStack::shared();
    Stacks {
        receiver: net.clone(),
        phone: net,
        bind: ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        ncm: Vec::new(),
    }
}

fn ncm_pair() -> Stacks {
    let (to_receiver, from_phone) = crossbeam_channel::bounded(NCM_LINK_FRAMES);
    let (to_phone, from_receiver) = crossbeam_channel::bounded(NCM_LINK_FRAMES);
    let receiver = NcmNetStack::start(
        Arc::new(MemoryEthernet::new(NCM_RECEIVER_MAC, to_phone, from_phone)),
        NCM_RECEIVER_MAC,
        no_diag(),
    )
    .unwrap();
    let phone = NcmNetStack::start(
        Arc::new(MemoryEthernet::new(NCM_PHONE_MAC, to_receiver, from_receiver)),
        NCM_PHONE_MAC,
        no_diag(),
    )
    .unwrap();
    Stacks {
        bind: ScopedAddress::new(IpAddr::V6(receiver.host_address()), 0),
        receiver: receiver.clone(),
        phone: phone.clone(),
        ncm: vec![receiver, phone],
    }
}

struct MemoryEthernet {
    mac: [u8; 6],
    tx: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    closed: AtomicBool,
}

impl MemoryEthernet {
    fn new(mac: [u8; 6], tx: Sender<Vec<u8>>, rx: Receiver<Vec<u8>>) -> Self {
        Self {
            mac,
            tx,
            rx,
            closed: AtomicBool::new(false),
        }
    }

    fn check_open(&self) -> Result<(), UsbError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(UsbError::DeviceUnavailable("link closed".into()));
        }
        Ok(())
    }
}

impl EthernetLink for MemoryEthernet {
    fn host_mac(&self) -> Option<[u8; 6]> {
        Some(self.mac)
    }

    fn send(&self, frame: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
        self.check_open()?;
        self.tx
            .send_timeout(frame.to_vec(), Duration::from_millis(timeout_millis))
            .map_err(|_| UsbError::TimedOut("peer queue full".into()))
    }

    fn recv(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        self.check_open()?;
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

struct HeadUnit {
    listener: Arc<AirPlayListener>,
    port: u16,
    identity: AirPlayIdentity,
    pairings: Arc<PairingStore>,
    pairing_saves: Arc<AtomicUsize>,
    sink: Arc<CarPlayMediaSink>,
    video: Arc<RecordingVideo>,
    lines: Arc<RecordingLines>,
    sessions: Arc<Sessions>,
    links: Arc<CarPlayLinks>,
    tunnels: Arc<Tunnels>,
    mfi: ThrowawayMfi,
}

impl HeadUnit {
    fn start(stacks: &Stacks) -> Self {
        Self::start_with(stacks, None)
    }

    fn start_with(stacks: &Stacks, cluster: Option<ClusterSpec>) -> Self {
        let mfi = ThrowawayMfi::new();
        let identity = AirPlayIdentity::generate(&OsRandom);
        let pairing_saves = Arc::new(AtomicUsize::new(0));
        let saves = pairing_saves.clone();
        let pairings = Arc::new(PairingStore::new(Some(Arc::new(move |_, _| {
            saves.fetch_add(1, Ordering::SeqCst);
        }))));
        let video = Arc::new(RecordingVideo::default());
        let lines = Arc::new(RecordingLines::default());
        let sink = CarPlayMediaSink::new(video.clone(), lines.clone(), None, no_diag()).unwrap();
        let keyframes_sink = sink.clone();
        let links = Arc::new(CarPlayLinks::new(
            Arc::new(move |screen| keyframes_sink.keyframe(screen)),
            Arc::new(|_| {}),
        ));
        let sessions = Arc::new(Sessions::new(links.clone()));
        let heard = links.clone();
        let media = reporting_feedback(
            CarPlayMediaEngine::new(sink.clone() as Arc<dyn MediaSink>, false),
            Arc::new(move |session| heard.heard(session)),
        );
        let tunnels = Arc::new(Tunnels::default());
        media.set_iap_tunnel_handler(Some(
            tunnels.handler(mfi.authenticator.clone(), runtime_identification()),
        ));

        let config = SessionConfig {
            cluster,
            ..session_config(&identity, &pairings)
        };
        let air_play = CarPlayConfig::air_play(&config).unwrap();
        let listener = AirPlayListener::new(
            stacks.receiver.clone(),
            vec![stacks.bind],
            0,
            session_factory(
                stacks.receiver.clone(),
                air_play,
                identity.clone(),
                pairings.clone(),
                mfi.authenticator.clone(),
                sessions.clone(),
                media,
            ),
            Arc::new(|error| panic!("AirPlay accept failed: {error}")),
        );
        let port = listener.start().unwrap();
        Self {
            listener,
            port,
            identity,
            pairings,
            pairing_saves,
            sink,
            video,
            lines,
            sessions,
            links,
            tunnels,
            mfi,
        }
    }

    fn close(&self) {
        self.listener.close();
        self.tunnels.close();
        self.sink.close();
    }
}

fn session_factory(
    net: Arc<dyn NetStack>,
    air_play: AirPlayConfig,
    identity: AirPlayIdentity,
    pairings: Arc<PairingStore>,
    mfi: Arc<dyn MfiAuthenticator>,
    sessions: Arc<dyn AirPlaySessionListener>,
    media: Arc<dyn AirPlayMediaHandler>,
) -> SessionFactory {
    Arc::new(move |conn| {
        let mut config = air_play.clone();
        if let Ok(local) = conn.local_addr() {
            config.port = local.port();
        }
        AirPlaySession::new(
            conn,
            net.clone(),
            config,
            identity.clone(),
            pairings.clone(),
            Some(mfi.clone()),
            sessions.clone(),
            media.clone(),
            Arc::new(OsRandom),
        )
    })
}

fn session_config(identity: &AirPlayIdentity, pairings: &Arc<PairingStore>) -> SessionConfig {
    SessionConfig {
        device_name: DEVICE_NAME.to_owned(),
        car_label: "cars".to_owned(),
        car_icons: Vec::new(),
        screen: ScreenSpec {
            width: SCREEN_WIDTH,
            height: SCREEN_HEIGHT,
            fps: 60,
            physical_mm: (0, 0),
            safe: Insets::default(),
            rounded_corners: false,
            dock: Dock::Auto,
            touch: TouchMode::Swipe,
            draw_outside_safe: false,
        },
        cluster: None,
        identity: identity.clone(),
        pairings: pairings.clone(),
        wifi: None,
        iphone_bluetooth_address: None,
        hevc: false,
        microphone: false,
        buffered_music: false,
        speech_without_8_and_16_khz: false,
        right_hand_drive: false,
        join_timeout_millis: 30_000,
    }
}

fn runtime_identification() -> Iap2IdentificationConfig {
    let wireless = Iap2WirelessIdentification::new(RADIO, "cars-e2e").unwrap();
    CarPlayConfig::wireless_identification(DEVICE_NAME, RADIO)
        .unwrap()
        .for_wireless_link(Iap2WirelessLinkRole::RuntimeTunnel, &wireless)
}

struct Sessions {
    links: Arc<CarPlayLinks>,
    events: Mutex<Vec<String>>,
    changed: Condvar,
}

impl Sessions {
    fn new(links: Arc<CarPlayLinks>) -> Self {
        Self {
            links,
            events: Mutex::new(Vec::new()),
            changed: Condvar::new(),
        }
    }

    fn push(&self, event: String) {
        self.events.lock().push(event);
        self.changed.notify_all();
    }

    fn await_count(&self, event: &str, count: usize) {
        let deadline = Instant::now() + WAIT;
        let mut events = self.events.lock();
        while events.iter().filter(|seen| *seen == event).count() < count {
            assert!(
                !self.changed.wait_until(&mut events, deadline).timed_out(),
                "no session {event} #{count}; saw {events:?}"
            );
        }
    }

    fn transport_errors(&self) -> Vec<String> {
        self.events
            .lock()
            .iter()
            .filter(|event| event.starts_with("transport error"))
            .cloned()
            .collect()
    }
}

impl AirPlaySessionListener for Sessions {
    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        self.links.active(session);
        self.push("active".to_owned());
    }

    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        self.links.ended(session);
        self.push("ended".to_owned());
    }

    fn on_transport_error(&self, message: &str) {
        self.push(format!("transport error: {message}"));
    }
}

type TunnelResult = Result<(), String>;

struct Tunnels {
    results: (Sender<TunnelResult>, Receiver<TunnelResult>),
    sessions: Mutex<Vec<Arc<Iap2Session>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Default for Tunnels {
    fn default() -> Self {
        Self {
            results: crossbeam_channel::unbounded(),
            sessions: Mutex::new(Vec::new()),
            threads: Mutex::new(Vec::new()),
        }
    }
}

impl Tunnels {
    fn handler(
        self: &Arc<Self>,
        mfi: Arc<dyn MfiAuthenticator>,
        identification: Iap2IdentificationConfig,
    ) -> IapTunnelHandler {
        let tunnels = Arc::downgrade(self);
        Arc::new(move |stream| {
            let Some(tunnels) = tunnels.upgrade() else {
                stream.close();
                return false;
            };
            let session = Iap2Session::open_tunnel(stream, "e2e-tunnel", no_diag(), Arc::new(|_| {}));
            tunnels.sessions.lock().push(session.clone());
            let (results, mfi, identification) = (tunnels.results.0.clone(), mfi.clone(), identification.clone());
            let thread = std::thread::spawn(move || {
                let session: &dyn CsmSession = session.as_ref();
                let result = Iap2IdentificationClient::identify(session, &identification, 10_000, &no_diag())
                    .and_then(|()| Iap2MfiAuthenticationClient::new(mfi).run(session, 10_000, &no_diag()));
                let _ = results.send(result.map_err(|error| error.to_string()));
                // A link's end shows only to a reader, so read on as the runtime control loop does.
                loop {
                    match session.recv(1_000) {
                        Err(_) => break,
                        Ok(None) if session.is_closed() => break,
                        Ok(_) => {}
                    }
                }
            });
            tunnels.threads.lock().push(thread);
            true
        })
    }

    fn all_ended(&self) -> bool {
        self.threads.lock().iter().all(JoinHandle::is_finished)
    }

    fn close(&self) {
        for session in self.sessions.lock().iter() {
            CsmSession::close(session.as_ref());
        }
        for thread in self.threads.lock().drain(..) {
            thread.join().unwrap();
        }
    }
}

struct ThrowawayMfi {
    authenticator: Arc<dyn MfiAuthenticator>,
    certificate: Vec<u8>,
    verifying_key: VerifyingKey,
    signatures: Arc<AtomicUsize>,
}

impl ThrowawayMfi {
    fn new() -> Self {
        let key = loop {
            let mut scalar = [0u8; 32];
            OsRandom.fill(&mut scalar);
            if let Ok(key) = SigningKey::from_slice(&scalar) {
                break key;
            }
        };
        let public_key = key.verifying_key().to_public_key_der().unwrap();
        let algorithm = AlgorithmIdentifierOwned {
            oid: ECDSA_WITH_SHA_256,
            parameters: None,
        };
        let name = "CN=cars e2e throwaway accessory"
            .parse::<cms::cert::x509::name::Name>()
            .unwrap();
        let tbs_certificate = TbsCertificate {
            version: Version::V3,
            serial_number: SerialNumber::from(1u32),
            signature: algorithm.clone(),
            issuer: name.clone(),
            validity: Validity {
                not_before: Time::UtcTime(UtcTime::from_unix_duration(Duration::ZERO).unwrap()),
                not_after: Time::GeneralTime(
                    GeneralizedTime::from_unix_duration(Duration::from_secs(4_102_444_800)).unwrap(),
                ),
            },
            subject: name,
            subject_public_key_info: SubjectPublicKeyInfoOwned::from_der(public_key.as_bytes()).unwrap(),
            issuer_unique_id: None,
            subject_unique_id: None,
            extensions: None,
        };
        let signature: Signature = key.sign(&tbs_certificate.to_der().unwrap());
        let certificate = Certificate {
            tbs_certificate,
            signature_algorithm: algorithm,
            signature: BitString::from_bytes(signature.to_der().as_bytes()).unwrap(),
        }
        .to_der()
        .unwrap();
        let signatures = Arc::new(AtomicUsize::new(0));
        let counter = signatures.clone();
        let authenticator = LocalMfiAuthenticationClient::load(
            key.to_pkcs8_der().unwrap().as_bytes(),
            &certificate,
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
        Self {
            authenticator: Arc::new(authenticator),
            certificate,
            verifying_key: *key.verifying_key(),
            signatures,
        }
    }
}

/// The iPhone's end of the runtime iAP2 tunnel: it reads the accessory on the event channel (iAPSendMessage) and
/// writes on the type-130 socket.
struct Device {
    engine: Iap2LinkEngine,
    framer: Iap2CsmFramer,
    epoch: Instant,
    certificate: Vec<u8>,
    verifying_key: VerifyingKey,
    challenge: [u8; 32],
    identifying: bool,
    authenticated: bool,
    received: Vec<u16>,
    others: VecDeque<EventCommand>,
}

impl Device {
    fn new(mfi: &ThrowawayMfi) -> Self {
        let mut engine = Iap2LinkEngine::new(Iap2LinkConfig {
            max_outgoing: 8,
            acknowledgement_timeout_millis: 200,
            ..Iap2LinkConfig::default()
        })
        .unwrap();
        engine.start(false, 0);
        let mut challenge = [0u8; 32];
        OsRandom.fill(&mut challenge);
        Self {
            engine,
            framer: Iap2CsmFramer::new(),
            epoch: Instant::now(),
            certificate: mfi.certificate.clone(),
            verifying_key: mfi.verifying_key,
            challenge,
            identifying: false,
            authenticated: false,
            received: Vec::new(),
            others: VecDeque::new(),
        }
    }

    fn now(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap()
    }

    fn pump(&mut self, phone: &FakePhone, iap: &mut IapSender) {
        self.engine.advance_time(self.now());
        self.flush(iap);
        if let Some(event) = phone.recv_event(Duration::from_millis(5)).unwrap() {
            match event.iap_message() {
                Some(bytes) => self.engine.feed(bytes, self.now()),
                None => self.others.push_back(event),
            }
        }
        while let Some(event) = self.engine.poll_event() {
            match event {
                Event::Writable(true) if !self.identifying => {
                    self.identifying = true;
                    self.send(START_IDENTIFICATION, None);
                }
                Event::Control(bytes) => {
                    for frame in self.framer.offer(&bytes).unwrap() {
                        self.handle(&frame);
                    }
                }
                Event::Dead(reason) => panic!("the device's iAP2 link died: {reason:?}"),
                _ => {}
            }
        }
        self.flush(iap);
    }

    fn pump_until(&mut self, phone: &FakePhone, iap: &mut IapSender, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.pump(phone, iap);
        }
    }

    fn take_command(
        &mut self,
        phone: &FakePhone,
        iap: &mut IapSender,
        command_type: &str,
        within: Duration,
    ) -> Option<EventCommand> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(index) = self.others.iter().position(|event| event.command_type == command_type) {
                return self.others.remove(index);
            }
            if Instant::now() >= deadline {
                return None;
            }
            self.pump(phone, iap);
        }
    }

    fn handle(&mut self, frame: &Iap2Frame) {
        self.received.push(frame.message_id());
        let parameter = |frame: &Iap2Frame| frame.body().unwrap().require(0).unwrap().payload().to_vec();
        match frame.message_id() {
            IDENTIFICATION_INFORMATION => {
                assert_eq!(parameter(frame), [DEVICE_NAME.as_bytes(), &[0]].concat());
                self.send(IDENTIFICATION_ACCEPTED, None);
                self.send(REQUEST_CERTIFICATE, None);
            }
            CERTIFICATE => {
                assert_eq!(parameter(frame), self.certificate);
                self.send(REQUEST_CHALLENGE, Some(self.challenge.to_vec()));
            }
            CHALLENGE_RESPONSE => {
                let signature = Signature::from_slice(&parameter(frame)).unwrap();
                self.verifying_key.verify_prehash(&self.challenge, &signature).unwrap();
                self.send(AUTHENTICATION_SUCCEEDED, None);
                self.authenticated = true;
            }
            id => panic!("unexpected iAP2 message 0x{id:04x} from the accessory"),
        }
    }

    fn send(&mut self, message_id: u16, parameter: Option<Vec<u8>>) {
        let parameters = parameter
            .map(|payload| vec![Iap2Parameter::new(0, payload).unwrap()])
            .unwrap_or_default();
        let frame = Iap2Frame::new(message_id, Iap2ParameterList::of(parameters).encode().unwrap()).unwrap();
        let now = self.now();
        self.engine.send_control(&frame.encoded_frame().unwrap(), now).unwrap();
    }

    fn flush(&mut self, iap: &mut IapSender) {
        let output = self.engine.take_output();
        if !output.is_empty() {
            iap.send_comm(&output).unwrap();
        }
    }
}

#[derive(Default)]
struct RecordingVideo {
    presented: Mutex<Vec<(ScreenKind, u32, u32)>>,
    activity: Mutex<Vec<(ScreenKind, bool)>>,
}

impl RecordingVideo {
    fn presented(&self, screen: ScreenKind) -> Vec<(u32, u32)> {
        self.presented
            .lock()
            .iter()
            .filter(|(kind, _, _)| *kind == screen)
            .map(|&(_, width, height)| (width, height))
            .collect()
    }

    fn activity(&self) -> Vec<(ScreenKind, bool)> {
        self.activity.lock().clone()
    }
}

impl VideoOutput for RecordingVideo {
    fn present(&self, screen: ScreenKind, frame: VideoFrame) {
        self.presented.lock().push((screen, frame.width, frame.height));
    }

    fn active(&self, screen: ScreenKind, active: bool) {
        self.activity.lock().push((screen, active));
    }
}

#[derive(Default)]
struct RecordingLine {
    written: Mutex<Vec<i16>>,
    closed: AtomicBool,
}

impl PcmLine for RecordingLine {
    fn write(&self, pcm: &[i16]) {
        self.written.lock().extend_from_slice(pcm);
    }

    fn pending_frames(&self) -> u64 {
        0
    }

    fn played_frames(&self) -> u64 {
        0
    }

    fn flush(&self) {}

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct RecordingLines {
    lines: Mutex<Vec<((u32, u16), Arc<RecordingLine>)>>,
}

impl RecordingLines {
    fn opened(&self) -> Vec<(u32, u16)> {
        self.lines.lock().iter().map(|(format, _)| *format).collect()
    }

    fn written(&self) -> Vec<i16> {
        self.lines
            .lock()
            .iter()
            .flat_map(|(_, line)| line.written.lock().clone())
            .collect()
    }

    fn all_closed(&self) -> bool {
        self.lines
            .lock()
            .iter()
            .all(|(_, line)| line.closed.load(Ordering::SeqCst))
    }
}

impl PcmLineFactory for RecordingLines {
    fn open(&self, sample_rate: u32, channels: u16, _buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        let line = Arc::new(RecordingLine::default());
        self.lines.lock().push(((sample_rate, channels), line.clone()));
        Ok(line)
    }
}
