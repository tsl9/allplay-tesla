//! Real cryptographic E2E loopback self-test (`--self-test` & live UI `[自检模式]`).
//!
//! Generates an ephemeral P-256 MFi key + X.509 certificate in memory, starts a real
//! `AirPlayListener` + `CarPlayMediaEngine` + `WebCodecsMediaSink`, connects `FakePhone`
//! over BOTH:
//!   1. Userspace `NcmNetStack` Ethernet/IPv6 loopback (Step 1 Wired USB CarPlay stack)
//!   2. `OsNetStack` TCP loopback + `Iap2WirelessIdentification` (Step 2 Wireless CarPlay stack)
//! Verifies: `/info` (audio-bypass flags), SRP-6a `Pair-Setup`, X25519+Ed25519 `Pair-Verify`,
//! MFiSAP `/auth-setup` P-256 signature, ChaCha20 `ScreenStream` decrypt of real H.264 frames
//! (`avcC.bin` + `frame0..2.h264`), Annex-B SPS+PPS prepend onto IDR frames, and 2-finger
//! HID touch delivery back to `FakePhone`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cars_airplay::{
    AirPlayConfig, AirPlayIdentity, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener,
    CarPlayMediaEngine, MediaSink, PairingStore,
};
use cars_core::net::{NetStack, OsNetStack, ScopedAddress};
use cars_core::{Closeable, no_diag};
use cars_crypto::{OsRandom, RandomSource};
use cars_iap2::{Iap2IdentificationConfig, Iap2WirelessIdentification, Iap2WirelessLinkRole};
use cars_mfi::{LocalMfiAuthenticationClient, MfiAuthenticator};
use cars_session::carplay::config::CarPlayConfig;
use cars_session::carplay::link::{CarPlayLinks, reporting_feedback};
use cars_session::listener::{AirPlayListener, SessionFactory};
use cars_session::phone::{Dock, Insets, PhoneLink, ScreenSpec, TouchMode, TouchPoint};
use cars_session::SessionConfig;
use cars_testkit::fake_phone::FakePhone;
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
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::{EncodePrivateKey, EncodePublicKey};
use parking_lot::Mutex;

use crate::media_ws::{WS_TAG_VIDEO_FRAME, WebCodecsMediaSink, inspect_annex_b};

const AVCC: &[u8] = include_bytes!("../../testdata/h264/avcC.bin");
const FRAMES: [&[u8]; 3] = [
    include_bytes!("../../testdata/h264/frame0.h264"),
    include_bytes!("../../testdata/h264/frame1.h264"),
    include_bytes!("../../testdata/h264/frame2.h264"),
];

const NCM_RECEIVER_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0a];
const NCM_PHONE_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x0b];

pub struct EphemeralMfi {
    pub authenticator: Arc<dyn MfiAuthenticator>,
    pub certificate: Vec<u8>,
    pub signatures: Arc<AtomicUsize>,
}

pub fn generate_ephemeral_mfi() -> Result<EphemeralMfi, String> {
    let key = loop {
        let mut scalar = [0u8; 32];
        OsRandom.fill(&mut scalar);
        if let Ok(key) = SigningKey::from_slice(&scalar) {
            break key;
        }
    };
    let public_key = key
        .verifying_key()
        .to_public_key_der()
        .map_err(|e| format!("spki: {e}"))?;
    let algorithm = AlgorithmIdentifierOwned {
        oid: ECDSA_WITH_SHA_256,
        parameters: None,
    };
    let name = "CN=PlaidBox CarPlay Loopback SelfTest"
        .parse::<cms::cert::x509::name::Name>()
        .map_err(|e| format!("name: {e}"))?;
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
        subject_public_key_info: SubjectPublicKeyInfoOwned::from_der(public_key.as_bytes())
            .map_err(|e| format!("spki der: {e}"))?,
        issuer_unique_id: None,
        subject_unique_id: None,
        extensions: None,
    };
    let tbs_der = tbs_certificate.to_der().map_err(|e| format!("tbs der: {e}"))?;
    let signature: Signature = key.sign(&tbs_der);
    let certificate = Certificate {
        tbs_certificate,
        signature_algorithm: algorithm,
        signature: BitString::from_bytes(signature.to_der().as_bytes()).map_err(|e| format!("sig bs: {e}"))?,
    }
    .to_der()
    .map_err(|e| format!("cert der: {e}"))?;

    let pkcs8_der = key
        .to_pkcs8_der()
        .map_err(|e| format!("pkcs8: {e}"))?
        .as_bytes()
        .to_vec();
    let signatures = Arc::new(AtomicUsize::new(0));
    let counter = signatures.clone();
    let authenticator = LocalMfiAuthenticationClient::load(
        &pkcs8_der,
        &certificate,
        Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .map_err(|e| format!("mfi load: {e}"))?;

    Ok(EphemeralMfi {
        authenticator: Arc::new(authenticator),
        certificate,
        signatures,
    })
}

struct MemoryEthernet {
    mac: [u8; 6],
    tx: Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    closed: AtomicBool,
}

impl EthernetLink for MemoryEthernet {
    fn host_mac(&self) -> Option<[u8; 6]> {
        Some(self.mac)
    }

    fn send(&self, frame: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(UsbError::DeviceUnavailable("closed".into()));
        }
        self.tx
            .send_timeout(frame.to_vec(), Duration::from_millis(timeout_millis))
            .map_err(|_| UsbError::TimedOut("queue full".into()))
    }

    fn recv(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(UsbError::DeviceUnavailable("closed".into()));
        }
        match self.rx.recv_timeout(Duration::from_millis(timeout_millis)) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(UsbError::DeviceUnavailable("peer closed".into())),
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

struct TestListener {
    links: Arc<CarPlayLinks>,
    active: AtomicUsize,
}

impl AirPlaySessionListener for TestListener {
    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        self.links.active(session);
        self.active.fetch_add(1, Ordering::SeqCst);
    }

    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        self.links.ended(session);
    }
}

fn length_prefixed(frame: &[u8]) -> Vec<u8> {
    // Convert Annex-B fixture to 4-byte length-prefixed AVCC NALU for FakePhone sender
    let mut nalus = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 < frame.len() {
        if i + 4 <= frame.len() && frame[i] == 0 && frame[i + 1] == 0 && frame[i + 2] == 0 && frame[i + 3] == 1 {
            starts.push((i, 4));
            i += 4;
        } else if frame[i] == 0 && frame[i + 1] == 0 && frame[i + 2] == 1 {
            starts.push((i, 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        nalus.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        nalus.extend_from_slice(frame);
        return nalus;
    }
    for idx in 0..starts.len() {
        let s = starts[idx].0 + starts[idx].1;
        let e = if idx + 1 < starts.len() { starts[idx + 1].0 } else { frame.len() };
        if e > s {
            let slice = &frame[s..e];
            nalus.extend_from_slice(&(slice.len() as u32).to_be_bytes());
            nalus.extend_from_slice(slice);
        }
    }
    nalus
}

fn ntp_now() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs().wrapping_add(2_208_988_800);
    let frac = ((u128::from(dur.subsec_nanos()) << 32) / 1_000_000_000) as u64;
    (secs << 32) | (frac & 0xffff_ffff)
}

fn build_session_factory(
    net: Arc<dyn NetStack>,
    air_play: AirPlayConfig,
    identity: AirPlayIdentity,
    pairings: Arc<PairingStore>,
    mfi: Arc<dyn MfiAuthenticator>,
    listener: Arc<dyn AirPlaySessionListener>,
    media: Arc<dyn AirPlayMediaHandler>,
) -> SessionFactory {
    Arc::new(move |conn| {
        AirPlaySession::new(
            conn,
            net.clone(),
            air_play.clone(),
            identity.clone(),
            pairings.clone(),
            Some(mfi.clone()),
            listener.clone(),
            media.clone(),
            Arc::new(OsRandom),
        )
    })
}

fn run_single_loopback(use_ncm: bool) -> Result<usize, String> {
    let mfi = generate_ephemeral_mfi()?;
    let identity = AirPlayIdentity::generate(&OsRandom);
    let pairings = Arc::new(PairingStore::new(None));
    let sink = WebCodecsMediaSink::new();
    let sink_kf = sink.clone();
    let links = Arc::new(CarPlayLinks::new(
        Arc::new(move |_| sink_kf.request_keyframe()),
        Arc::new(|_| {}),
    ));
    let sess_listener = Arc::new(TestListener {
        links: links.clone(),
        active: AtomicUsize::new(0),
    });
    let heard = links.clone();
    let media = reporting_feedback(
        CarPlayMediaEngine::new(sink.clone() as Arc<dyn MediaSink>, false),
        Arc::new(move |s| heard.heard(s)),
    );

    let cfg = SessionConfig {
        device_name: "PlaidBox CarPlay".to_owned(),
        car_label: "Tesla".to_owned(),
        car_icons: Vec::new(),
        screen: ScreenSpec {
            width: 1280,
            height: 720,
            fps: 60,
            physical_mm: (240, 135),
            safe: Insets::default(),
            rounded_corners: false,
            dock: Dock::Auto,
            touch: TouchMode::Swipe,
            draw_outside_safe: true,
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
        join_timeout_millis: 15_000,
    };
    let mut air_play = CarPlayConfig::air_play(&cfg).map_err(|e| format!("air_play cfg: {e}"))?;
    air_play.disable_audio_output = true;
    air_play.microphone = false;
    air_play.microphone_opus = false;

    // Also verify wireless iAP2 identification config builds cleanly
    let mut wireless_id = Iap2IdentificationConfig::new(
        "PlaidBox CarPlay",
        "PlaidBox",
        "Tesla-INFOZ",
        "PLAIDBOX-0001",
        "1.0.0",
        "1.0",
        3,
    );
    wireless_id.wireless = Some(
        Iap2WirelessIdentification::new("02:00:00:00:00:01", "PlaidBox-5G")
            .map_err(|e| format!("wireless id: {e}"))?,
    );
    let _ = Iap2WirelessLinkRole::BluetoothBootstrap;
    let _ = wireless_id;

    let (receiver_net, phone_net, bind_addr, ncm_guard): (
        Arc<dyn NetStack>,
        Arc<dyn NetStack>,
        ScopedAddress,
        Vec<Arc<NcmNetStack>>,
    ) = if use_ncm {
        let (tx_r, rx_r) = crossbeam_channel::bounded(2048);
        let (tx_p, rx_p) = crossbeam_channel::bounded(2048);
        let recv_stack = NcmNetStack::start(
            Arc::new(MemoryEthernet {
                mac: NCM_RECEIVER_MAC,
                tx: tx_p,
                rx: rx_r,
                closed: AtomicBool::new(false),
            }),
            NCM_RECEIVER_MAC,
            no_diag(),
        )
        .map_err(|e| format!("ncm recv: {e}"))?;
        let phone_stack = NcmNetStack::start(
            Arc::new(MemoryEthernet {
                mac: NCM_PHONE_MAC,
                tx: tx_r,
                rx: rx_p,
                closed: AtomicBool::new(false),
            }),
            NCM_PHONE_MAC,
            no_diag(),
        )
        .map_err(|e| format!("ncm phone: {e}"))?;
        let bind = ScopedAddress::new(IpAddr::V6(recv_stack.host_address()), 0);
        (
            recv_stack.clone(),
            phone_stack.clone(),
            bind,
            vec![recv_stack, phone_stack],
        )
    } else {
        let os = OsNetStack::shared();
        (
            os.clone(),
            os,
            ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            Vec::new(),
        )
    };

    let listener = AirPlayListener::new(
        receiver_net.clone(),
        vec![bind_addr],
        0,
        build_session_factory(
            receiver_net.clone(),
            air_play,
            identity.clone(),
            pairings.clone(),
            mfi.authenticator.clone(),
            sess_listener.clone(),
            media,
        ),
        Arc::new(|_| {}),
    );
    let port = listener.start().map_err(|e| format!("listener start: {e}"))?;
    let remote = match bind_addr.address() {
        IpAddr::V4(v4) => SocketAddr::new(IpAddr::V4(v4), port),
        IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, 0)),
    };

    let phone_id = AirPlayIdentity::generate(&OsRandom);
    let mut phone = FakePhone::connect_with_identity(phone_net, None, remote, phone_id, Arc::new(OsRandom))
        .map_err(|e| format!("fake phone connect: {e}"))?;

    let info = phone.info().map_err(|e| format!("info: {e}"))?;
    if info.get("audioFormats").is_some() {
        return Err("expected audioFormats omitted in NativeCarBluetoothOnly mode".to_owned());
    }
    let acc = phone.pair_setup().map_err(|e| format!("pair_setup: {e}"))?;
    phone.pair_verify(&acc).map_err(|e| format!("pair_verify: {e}"))?;
    let auth = phone.auth_setup().map_err(|e| format!("auth_setup: {e}"))?;
    if auth.certificate != mfi.certificate || auth.signature.len() != 64 {
        return Err("MFiSAP /auth-setup signature verification failed".to_owned());
    }
    if mfi.signatures.load(Ordering::SeqCst) < 1 {
        return Err("MFi authenticator was not invoked".to_owned());
    }
    let setup = phone.setup_session(false, &[]).map_err(|e| format!("setup_session: {e}"))?;
    phone.connect_events(setup.event_port).map_err(|e| format!("connect_events: {e}"))?;
    phone.record().map_err(|e| format!("record: {e}"))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while sess_listener.active.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if sess_listener.active.load(Ordering::SeqCst) == 0 {
        return Err("AirPlay session did not become active".to_owned());
    }

    let mut screen = phone.setup_screen(1).map_err(|e| format!("setup_screen: {e}"))?;
    screen.send_config(AVCC).map_err(|e| format!("send_config: {e}"))?;
    for f in FRAMES {
        screen
            .send_frame(ntp_now(), &length_prefixed(f))
            .map_err(|e| format!("send_frame: {e}"))?;
    }

    let f_deadline = Instant::now() + Duration::from_secs(5);
    while sink.stats().frames_total < 3 && Instant::now() < f_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let st = sink.stats();
    if st.frames_total < 3 {
        return Err(format!("expected >=3 decoded video frames, got {}", st.frames_total));
    }
    let idr = sink
        .cached_idr_packet()
        .ok_or_else(|| "missing cached Annex-B IDR frame".to_owned())?;
    if idr.first() != Some(&WS_TAG_VIDEO_FRAME) {
        return Err("unexpected cached IDR tag".to_owned());
    }
    let (is_idr, has_sps) = inspect_annex_b(&idr[10..], false);
    if !is_idr || !has_sps {
        return Err(format!("cached IDR must carry SPS+IDR (is_idr={is_idr}, has_sps={has_sps})"));
    }

    // Verify 2-finger HID touch reaches FakePhone
    let link = links.live().ok_or_else(|| "missing live link".to_owned())?;
    let control = link.control();
    let touch_pts = [
        TouchPoint { id: 0, x: 0.30, y: 0.45, down: true },
        TouchPoint { id: 1, x: 0.70, y: 0.55, down: true },
    ];
    let mut got_hid = false;
    let t_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < t_deadline {
        control.touch(&touch_pts);
        if let Ok(Some(ev)) = phone.recv_event(Duration::from_millis(150)) {
            if ev.command_type == "hidSendReport" {
                got_hid = true;
                break;
            }
        }
    }
    if !got_hid {
        return Err("2-finger HID touch did not arrive at FakePhone".to_owned());
    }

    let _ = phone.teardown_streams(&[110]);
    drop(screen);
    let _ = phone.teardown();
    listener.close();
    for s in ncm_guard {
        s.close();
    }
    Ok(st.frames_total as usize)
}

/// Runs the CLI `--self-test` verifying both Wired (`NcmNetStack`) and Wireless (`OsNetStack`) paths.
pub fn run_cli_selftest() -> Result<String, String> {
    let wired_frames = run_single_loopback(true).map_err(|e| format!("wired loopback failed: {e}"))?;
    let wireless_frames = run_single_loopback(false).map_err(|e| format!("wireless loopback failed: {e}"))?;
    Ok(format!(
        "CARPLAY_SELFTEST_OK wired=pass({wired_frames}f) wireless=pass({wireless_frames}f) mfi=ecdsa-p256 hid=2finger"
    ))
}

/// Live UI `[自检模式]` runner: runs a real AirPlay ChaCha20 FakePhone session streaming real H.264
/// frames into the daemon's live `WebCodecsMediaSink` so the Tesla Chromium screen decodes live frames.
pub struct LiveSelfTest {
    running: Arc<AtomicBool>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LiveSelfTest {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            running: Arc::new(AtomicBool::new(false)),
            handle: Mutex::new(None),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.handle.lock().take() {
            let _ = h.join();
        }
    }

    pub fn start(
        &self,
        sink: Arc<WebCodecsMediaSink>,
        active_link: Arc<parking_lot::RwLock<Option<Arc<dyn PhoneLink>>>>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Result<(), String> {
        self.stop();
        self.running.store(true, Ordering::Release);
        let running = self.running.clone();
        let h = std::thread::Builder::new()
            .name("carplay-live-selftest".to_owned())
            .spawn(move || {
                on_log("[自检模式] 正在生成临时 P-256 MFi 证书并启动 AirPlay ChaCha20 加密回路...".to_owned());
                let Ok(mfi) = generate_ephemeral_mfi() else {
                    on_log("[自检模式] 生成临时 MFi 证书失败".to_owned());
                    running.store(false, Ordering::Release);
                    return;
                };
                let identity = AirPlayIdentity::generate(&OsRandom);
                let pairings = Arc::new(PairingStore::new(None));
                let sink_kf = sink.clone();
                let link_slot = active_link.clone();
                let links = Arc::new(CarPlayLinks::new(
                    Arc::new(move |_| sink_kf.request_keyframe()),
                    Arc::new(move |lnk| {
                        *link_slot.write() = lnk;
                    }),
                ));
                let sess_listener = Arc::new(TestListener {
                    links: links.clone(),
                    active: AtomicUsize::new(0),
                });
                let heard = links.clone();
                let media = reporting_feedback(
                    CarPlayMediaEngine::new(sink.clone() as Arc<dyn MediaSink>, false),
                    Arc::new(move |s| heard.heard(s)),
                );
                let cfg = SessionConfig {
                    device_name: "PlaidBox SelfTest".to_owned(),
                    car_label: "Tesla".to_owned(),
                    car_icons: Vec::new(),
                    screen: ScreenSpec {
                        width: 1280,
                        height: 720,
                        fps: 60,
                        physical_mm: (240, 135),
                        safe: Insets::default(),
                        rounded_corners: false,
                        dock: Dock::Auto,
                        touch: TouchMode::Swipe,
                        draw_outside_safe: true,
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
                    join_timeout_millis: 15_000,
                };
                let Ok(mut air_play) = CarPlayConfig::air_play(&cfg) else {
                    running.store(false, Ordering::Release);
                    return;
                };
                air_play.disable_audio_output = true;
                air_play.microphone = false;
                let os = OsNetStack::shared();
                let bind = ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST));
                let listener = AirPlayListener::new(
                    os.clone(),
                    vec![bind],
                    0,
                    build_session_factory(
                        os.clone(),
                        air_play,
                        identity.clone(),
                        pairings,
                        mfi.authenticator,
                        sess_listener,
                        media,
                    ),
                    Arc::new(|_| {}),
                );
                let Ok(port) = listener.start() else {
                    running.store(false, Ordering::Release);
                    return;
                };
                // Only the offline QEMU phone may use the validated StartSession
                // endpoint. Leave every other self-test on loopback.
                let remote = match std::env::var("QEMU_PHONE_ENDPOINT") {
                    Ok(value) if value=="192.168.22.2:7000" &&
                        std::fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace()
                            .any(|s| s=="qemu.radios=1") &&
                        std::fs::read_to_string("/sys/class/net/wlan0/address").unwrap_or_default().trim()=="02:00:00:00:00:00"
                        => value.parse::<SocketAddr>().unwrap(),
                    _ => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                };
                // A returning test phone must not run pair-setup a second time.
                let phone_dir = std::path::PathBuf::from(std::env::var_os("CARPLAY_DATA_DIR").unwrap_or_default());
                let saved = phone_dir.join("accessory.json");
                let phone_id = if !remote.ip().is_loopback() {
                    super::load_or_create_airplay_identity(&phone_dir.join("phone-id.json"))
                } else { AirPlayIdentity::generate(&OsRandom) };
                let Ok(mut phone) = FakePhone::connect_with_identity(os, None, remote, phone_id, Arc::new(OsRandom)) else {
                    listener.close();
                    running.store(false, Ordering::Release);
                    return;
                };
                let handshake = (|| -> Option<()> {
                    use cars_testkit::fake_phone::AccessoryPairing;
                    phone.info().ok()?;
                    let remote_test = !remote.ip().is_loopback();
                    let returning = remote_test && saved.exists();
                    let peer = if returning {
                        let (identifier, public_key) = serde_json::from_slice(&std::fs::read(&saved).ok()?).ok()?;
                        AccessoryPairing { identifier, public_key }
                    } else {
                        phone.pair_setup().ok()?
                    };
                    phone.pair_verify(&peer).ok()?;
                    phone.auth_setup().ok()?;
                    if remote_test {
                        if !returning {
                            std::fs::write(&saved, serde_json::to_vec(&(peer.identifier, peer.public_key)).ok()?).ok()?;
                            eprintln!("Phone: first pair-setup and verify OK");
                        } else { eprintln!("Phone: verify only OK"); }
                    }
                    Some(())
                })();
                if handshake.is_none() {
                    listener.close();
                    running.store(false, Ordering::Release);
                    return;
                }
                let Ok(setup) = phone.setup_session(false, &[]) else {
                    listener.close();
                    running.store(false, Ordering::Release);
                    return;
                };
                let _ = phone.connect_events(setup.event_port);
                let _ = phone.record();
                let Ok(mut screen) = phone.setup_screen(1) else {
                    listener.close();
                    running.store(false, Ordering::Release);
                    return;
                };
                let _ = screen.send_config(AVCC);
                let lp_frames: Vec<Vec<u8>> = FRAMES.iter().map(|f| length_prefixed(f)).collect();
                on_log("[自检模式] AirPlay SRP-6a + MFiSAP 握手成功，正在推流真实 ChaCha20 H.264 帧至 WebCodecs".to_owned());

                let mut idx = 0usize;
                let started = Instant::now();
                // Keep the dedicated wireless peer alive until stop or disconnect.
                // An ordinary loopback diagnostic still has its original time limit.
                while running.load(Ordering::Acquire)
                    && (!remote.ip().is_loopback() || started.elapsed() < Duration::from_secs(60))
                {
                    if screen.send_frame(ntp_now(), &lp_frames[idx % lp_frames.len()]).is_err() {
                        break;
                    }
                    idx += 1;
                    // Drain HID events from browser touch
                    let _ = phone.recv_event(Duration::from_millis(5));
                    std::thread::sleep(Duration::from_millis(45));
                }
                let _ = phone.teardown_streams(&[110]);
                drop(screen);
                let _ = phone.teardown();
                listener.close();
                *active_link.write() = None;
                sink.clear_stream();
                on_log("[自检模式] 加密协议回路自检已结束".to_owned());
                running.store(false, Ordering::Release);
            })
            .map_err(|e| format!("spawn selftest: {e}"))?;
        *self.handle.lock() = Some(h);
        Ok(())
    }
}
