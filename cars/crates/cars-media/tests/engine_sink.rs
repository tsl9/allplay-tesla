// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

#![allow(clippy::unwrap_used)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cars_airplay::microphone::{MicrophoneCounters, MicrophonePacketizer};
use cars_airplay::{
    AirPlayMediaHandler, AudioFormat, AudioStreamId, CarPlayMediaEngine, MediaSink, MicrophoneConfig, MicrophoneUplink,
    Session, SessionHandle, SessionId, VideoCodec,
};
use cars_core::net::{NetStack, ScopedAddress, TcpConn, TcpListen, UdpSock};
use cars_core::{Closeable, Diag};
use cars_media::microphone::microphone_opener;
use cars_media::{
    CarPlayMediaSink, MediaError, MicrophoneSource, PcmLine, PcmLineFactory, ScreenKind, VideoFrame, VideoOutput,
};
use cars_plist::{Dict, Value};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use parking_lot::Mutex;

const CONNECTION_ID: i64 = 42;
const LPCM_16K_MONO: i64 = 0x10;
const SAMPLES_PER_PACKET: u32 = 160;

static NEXT_PORT: AtomicU16 = AtomicU16::new(40_000);

struct FakeUdp {
    port: u16,
    inbound: (Sender<Vec<u8>>, Receiver<Vec<u8>>),
    consumed: AtomicUsize,
    idle_after: AtomicUsize,
    sent: Mutex<Vec<SocketAddr>>,
    closed: AtomicBool,
}

impl FakeUdp {
    fn deliver(&self, packet: Vec<u8>) {
        let before = self.consumed.load(Ordering::SeqCst);
        self.inbound.0.send(packet).unwrap();
        wait_for("the stream thread to take the packet in", || {
            self.idle_after.load(Ordering::SeqCst) > before
        });
    }
}

struct SharedUdp(Arc<FakeUdp>);

impl UdpSock for SharedUdp {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), self.0.port))
    }

    fn recv_from(&self, buf: &mut [u8], timeout_millis: u64) -> std::io::Result<Option<(usize, SocketAddr)>> {
        let udp = &self.0;
        if udp.closed.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("closed"));
        }
        udp.idle_after
            .store(udp.consumed.load(Ordering::SeqCst), Ordering::SeqCst);
        match udp
            .inbound
            .1
            .recv_timeout(Duration::from_millis(timeout_millis.min(20)))
        {
            Ok(packet) => {
                buf[..packet.len()].copy_from_slice(&packet);
                udp.consumed.fetch_add(1, Ordering::SeqCst);
                Ok(Some((packet.len(), "[fe80::1]:7000".parse().unwrap())))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(std::io::Error::other("closed")),
        }
    }

    fn send_to(&self, data: &[u8], to: SocketAddr) -> std::io::Result<usize> {
        self.0.sent.lock().push(to);
        Ok(data.len())
    }

    fn set_recv_buffer_bytes(&self, bytes: usize) -> std::io::Result<usize> {
        Ok(bytes)
    }

    fn close(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeNet {
    sockets: Mutex<Vec<Arc<FakeUdp>>>,
}

impl FakeNet {
    fn socket(&self, port: u16) -> Arc<FakeUdp> {
        let sockets = self.sockets.lock();
        Arc::clone(sockets.iter().find(|socket| socket.port == port).unwrap())
    }

    fn sent(&self) -> Vec<SocketAddr> {
        self.sockets
            .lock()
            .iter()
            .flat_map(|socket| socket.sent.lock().clone())
            .collect()
    }
}

impl NetStack for FakeNet {
    fn tcp_listen(&self, _addr: SocketAddr) -> std::io::Result<Box<dyn TcpListen>> {
        Err(std::io::Error::other("no TCP in this fake"))
    }

    fn tcp_connect(
        &self,
        _local: Option<cars_core::net::ScopedAddress>,
        _remote: SocketAddr,
        _timeout_millis: u64,
    ) -> std::io::Result<Box<dyn TcpConn>> {
        Err(std::io::Error::other("no TCP in this fake"))
    }

    fn udp_bind(&self, _addr: SocketAddr) -> std::io::Result<Box<dyn UdpSock>> {
        let socket = Arc::new(FakeUdp {
            port: NEXT_PORT.fetch_add(1, Ordering::SeqCst),
            inbound: unbounded(),
            consumed: AtomicUsize::new(0),
            idle_after: AtomicUsize::new(usize::MAX),
            sent: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        self.sockets.lock().push(Arc::clone(&socket));
        Ok(Box::new(SharedUdp(socket)))
    }
}

struct FakeSession {
    id: SessionId,
    closed: AtomicBool,
    net: Arc<FakeNet>,
    peer: ScopedAddress,
}

impl FakeSession {
    fn reached_over(net: &Arc<FakeNet>, peer: ScopedAddress) -> Session {
        Arc::new(Self {
            id: SessionId::next(),
            closed: AtomicBool::new(false),
            net: Arc::clone(net),
            peer,
        })
    }
}

impl SessionHandle for FakeSession {
    fn id(&self) -> SessionId {
        self.id
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn net(&self) -> Arc<dyn NetStack> {
        Arc::clone(&self.net) as Arc<dyn NetStack>
    }

    fn remote_address(&self) -> Option<IpAddr> {
        Some(self.peer.address())
    }

    fn remote_scoped_address(&self) -> Option<ScopedAddress> {
        Some(self.peer)
    }

    fn local_address(&self) -> Option<IpAddr> {
        None
    }

    fn shared_secret(&self) -> Option<Vec<u8>> {
        Some(secret())
    }

    fn video_in_car(&self) -> bool {
        false
    }

    fn synced_ntp(&self) -> u64 {
        0
    }

    fn send_command(&self, _command: &Dict) -> bool {
        true
    }

    fn send_iap_message(&self, _data: &[u8], _timeout_millis: u64) -> bool {
        true
    }

    fn video_frame_rendered(&self) {}

    fn log_debug(&self, _message: &str) {}

    fn log_trace(&self, _message: &str) {}
}

#[derive(Default)]
struct RecordingLine {
    written: Mutex<Vec<i16>>,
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

    fn close(&self) {}
}

struct OneLine(Arc<RecordingLine>);

impl PcmLineFactory for OneLine {
    fn open(&self, _sample_rate: u32, _channels: u16, _buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        Ok(Arc::clone(&self.0) as Arc<dyn PcmLine>)
    }
}

struct NoVideo;

impl VideoOutput for NoVideo {
    fn present(&self, _screen: ScreenKind, _frame: VideoFrame) {}

    fn active(&self, _screen: ScreenKind, _active: bool) {}
}

type Hook = Box<dyn Fn() + Send + Sync>;

struct Probe {
    sink: Arc<CarPlayMediaSink>,
    events: Mutex<Vec<String>>,
    on_duck: OnceLock<Hook>,
}

impl Probe {
    fn events(&self) -> Vec<String> {
        self.events.lock().clone()
    }
}

impl MediaSink for Probe {
    fn on_video_codec(&self, stream_type: i32, codec: VideoCodec) {
        self.sink.on_video_codec(stream_type, codec);
    }

    fn on_audio_started(&self, id: &AudioStreamId, format: &AudioFormat, first_sample: u32) {
        self.events.lock().push(format!("start:{first_sample}"));
        self.sink.on_audio_started(id, format, first_sample);
    }

    fn on_audio_rtp(&self, id: &AudioStreamId, format: &AudioFormat, rtp: &[u8], sample: u32) {
        self.events.lock().push(format!("rtp:{sample}"));
        self.sink.on_audio_rtp(id, format, rtp, sample);
    }

    fn on_audio_stopped(&self, id: &AudioStreamId) {
        self.events.lock().push("stop".to_owned());
        self.sink.on_audio_stopped(id);
    }

    fn on_microphone_started(&self, id: &AudioStreamId, config: &MicrophoneConfig, uplink: &MicrophoneUplink) {
        self.sink.on_microphone_started(id, config, uplink);
    }

    fn on_microphone_stopped(&self, id: &AudioStreamId) {
        self.sink.on_microphone_stopped(id);
    }

    fn on_audio_duck(&self, ducked: bool, params: &Dict) {
        if let Some(hook) = self.on_duck.get() {
            hook();
        }
        self.sink.on_audio_duck(ducked, params);
    }
}

type VoiceHook = Arc<Mutex<Option<Arc<dyn Fn(bool) + Send + Sync>>>>;

struct Rig {
    engine: Arc<CarPlayMediaEngine>,
    probe: Arc<Probe>,
    sink: Arc<CarPlayMediaSink>,
    voice: Arc<Mutex<Vec<bool>>>,
    voice_hook: VoiceHook,
    line: Arc<RecordingLine>,
}

fn rig(microphone: Option<Arc<dyn MicrophoneSource>>) -> Rig {
    let line = Arc::new(RecordingLine::default());
    let quiet: Diag = Arc::new(|_: &str| {});
    let sink = CarPlayMediaSink::new(
        Arc::new(NoVideo),
        Arc::new(OneLine(Arc::clone(&line))),
        microphone.clone().map(microphone_opener),
        quiet,
    )
    .unwrap();
    let voice = Arc::new(Mutex::new(Vec::new()));
    let voice_hook: VoiceHook = Arc::new(Mutex::new(None));
    let (heard, hook) = (Arc::clone(&voice), Arc::clone(&voice_hook));
    let sink = Arc::new(Arc::into_inner(sink).unwrap().with_voice(Arc::new(move |on| {
        heard.lock().push(on);
        let hook = hook.lock().clone();
        if let Some(hook) = hook {
            hook(on);
        }
    })));
    let probe = Arc::new(Probe {
        sink: Arc::clone(&sink),
        events: Mutex::new(Vec::new()),
        on_duck: OnceLock::new(),
    });
    let engine = CarPlayMediaEngine::new(Arc::clone(&probe) as Arc<dyn MediaSink>, microphone.is_some());
    Rig {
        engine,
        probe,
        sink,
        voice,
        voice_hook,
        line,
    }
}

fn secret() -> Vec<u8> {
    (0..32u8).collect()
}

fn setup(audio_type: &str, data_port: Option<i64>) -> Dict {
    let mut setup = Dict::new();
    setup.insert("audioType".to_owned(), Value::from(audio_type));
    setup.insert("audioFormat".to_owned(), Value::Int(LPCM_16K_MONO));
    setup.insert("streamConnectionID".to_owned(), Value::Int(CONNECTION_ID));
    if let Some(port) = data_port {
        setup.insert("dataPort".to_owned(), Value::Int(port));
    }
    setup
}

fn call() -> AudioStreamId {
    AudioStreamId {
        stream_type: 100,
        audio_type: "telephony".to_owned(),
    }
}

/// What the iPhone sends on a downlink: `index` 10 ms LPCM packets in, sealed with the stream's output key.
fn downlink_packet(index: u32) -> Vec<u8> {
    let key = cars_crypto::hkdf_sha512(
        &secret(),
        format!("DataStream-Salt{CONNECTION_ID}").as_bytes(),
        b"DataStream-Output-Encryption-Key",
        32,
    );
    let mut counters = MicrophoneCounters {
        sequence: index as u16,
        timestamp: index * SAMPLES_PER_PACKET,
        nonce: u64::from(index),
    };
    let body: Vec<u8> = (0..SAMPLES_PER_PACKET * 2).map(|byte| (byte as u8) | 1).collect();
    MicrophonePacketizer::seal_packet(&key, 96, &mut counters, &body, SAMPLES_PER_PACKET).unwrap()
}

fn telephony_downlink(rig: &Rig, net: &Arc<FakeNet>, session: &Session) -> Arc<FakeUdp> {
    let response = rig.engine.on_audio(session, 100, &setup("telephony", None)).unwrap();
    let port = response.get("dataPort").and_then(Value::as_i64).unwrap();
    rig.probe.events.lock().clear();
    net.socket(u16::try_from(port).unwrap())
}

/// Holds the engine's sink delivery turn on another thread, inside a duck callback, until `go` fires; then runs
/// `then` on that thread, still inside the turn.
fn hold_delivery(rig: &Rig, session: &Session, then: Hook) -> (Sender<()>, Receiver<()>) {
    let (holding, held) = unbounded();
    let (go, gone) = unbounded::<()>();
    let first = AtomicBool::new(true);
    let hook: Hook = Box::new(move || {
        if first.swap(false, Ordering::SeqCst) {
            holding.send(()).unwrap();
            gone.recv_timeout(Duration::from_secs(5)).unwrap();
            then();
        }
    });
    assert!(rig.probe.on_duck.set(hook).is_ok());
    let (done, finished) = unbounded();
    let (engine, session) = (Arc::clone(&rig.engine), Arc::clone(session));
    std::thread::spawn(move || {
        engine.on_audio_duck(&session, true, &Dict::new());
        done.send(()).unwrap();
    });
    held.recv_timeout(Duration::from_secs(5)).unwrap();
    (go, finished)
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wired_peer() -> ScopedAddress {
    ScopedAddress::new(IpAddr::V6("fe80::1c2:3ff:fe04:506".parse().unwrap()), 9)
}

#[test]
fn a_teardown_overlapping_a_deferred_start_leaves_no_renderer_or_voice_and_the_first_packet_in_order() {
    let rig = rig(None);
    let net = Arc::new(FakeNet::default());
    let session = FakeSession::reached_over(&net, wired_peer());
    let downlink = telephony_downlink(&rig, &net, &session);
    let teardown: Hook = {
        let (engine, session) = (Arc::downgrade(&rig.engine), Arc::downgrade(&session));
        Box::new(move || {
            if let (Some(engine), Some(session)) = (engine.upgrade(), session.upgrade()) {
                engine.on_teardown(&session, 100);
            }
        })
    };
    let (go, finished) = hold_delivery(&rig, &session, teardown);

    downlink.deliver(downlink_packet(0));
    assert!(rig.probe.events().is_empty());
    assert!(rig.voice.lock().is_empty());
    go.send(()).unwrap();
    finished.recv_timeout(Duration::from_secs(5)).unwrap();

    assert_eq!(vec!["start:0", "rtp:0", "stop"], rig.probe.events());
    assert!(!rig.sink.audio().is_playing(&call()));
    assert_eq!(vec![true, false], *rig.voice.lock());
    rig.engine.on_session_closed(&session);
    rig.sink.close();
}

#[test]
fn a_start_deferred_behind_another_delivery_plays_from_its_first_packet() {
    let rig = rig(None);
    let net = Arc::new(FakeNet::default());
    let session = FakeSession::reached_over(&net, wired_peer());
    let downlink = telephony_downlink(&rig, &net, &session);
    let (go, finished) = hold_delivery(&rig, &session, Box::new(|| {}));

    downlink.deliver(downlink_packet(0));
    downlink.deliver(downlink_packet(1));
    assert!(rig.probe.events().is_empty());
    go.send(()).unwrap();
    finished.recv_timeout(Duration::from_secs(5)).unwrap();
    downlink.deliver(downlink_packet(2));

    assert_eq!(vec!["start:0", "rtp:0", "rtp:160", "rtp:320"], rig.probe.events());
    assert!(rig.sink.audio().is_playing(&call()));
    wait_for("three packets of playback", || {
        rig.line.written.lock().len() >= 3 * SAMPLES_PER_PACKET as usize
    });
    assert_eq!(0, rig.sink.audio().dropped_packets(&call()));

    rig.engine.on_teardown(&session, 100);
    assert!(!rig.sink.audio().is_playing(&call()));
    assert_eq!(vec![true, false], *rig.voice.lock());
    rig.engine.on_session_closed(&session);
    rig.sink.close();
}

#[test]
fn a_voice_listener_may_tear_the_call_down_from_the_stream_thread_that_started_it() {
    let rig = rig(None);
    let net = Arc::new(FakeNet::default());
    let session = FakeSession::reached_over(&net, wired_peer());
    let downlink = telephony_downlink(&rig, &net, &session);
    {
        let (engine, session) = (Arc::downgrade(&rig.engine), Arc::downgrade(&session));
        *rig.voice_hook.lock() = Some(Arc::new(move |on| {
            if on && let (Some(engine), Some(session)) = (engine.upgrade(), session.upgrade()) {
                engine.on_teardown(&session, 100);
            }
        }));
    }

    downlink.inbound.0.send(downlink_packet(0)).unwrap();
    wait_for("the call to stop and its stream to close", || {
        downlink.closed.load(Ordering::SeqCst)
    });

    assert_eq!(vec!["start:0", "stop"], rig.probe.events());
    assert!(!rig.sink.audio().is_playing(&call()));
    assert_eq!(vec![true, false], *rig.voice.lock());
    rig.engine.on_session_closed(&session);
    rig.sink.close();
}

struct FakeMicrophone;

struct Capturing(Arc<AtomicBool>);

impl Closeable for Capturing {
    fn close(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl MicrophoneSource for FakeMicrophone {
    fn start(
        &self,
        sample_rate: u32,
        channels: u16,
        frame_millis: u32,
        mut on_frame: Box<dyn FnMut(&[i16]) + Send>,
    ) -> Result<Box<dyn Closeable>, MediaError> {
        let closed = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&closed);
        let frame = vec![0x0101_i16; (sample_rate * frame_millis / 1000) as usize * usize::from(channels)];
        std::thread::spawn(move || {
            while !ended.load(Ordering::SeqCst) {
                on_frame(&frame);
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Ok(Box::new(Capturing(closed)))
    }
}

#[test]
fn two_sessions_send_their_microphones_over_their_own_networks_and_the_link_local_zone_reaches_the_send() {
    let rig = rig(Some(Arc::new(FakeMicrophone)));
    let usb = Arc::new(FakeNet::default());
    let wifi = Arc::new(FakeNet::default());
    let wired = FakeSession::reached_over(&usb, wired_peer());
    let wireless = FakeSession::reached_over(&wifi, ScopedAddress::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)), 9));
    assert!(
        rig.engine
            .on_audio(&wired, 100, &setup("speechrecognition", Some(50_000)))
            .is_some()
    );
    let mut app = setup("default", Some(50_001));
    app.insert("input".to_owned(), Value::Bool(true));
    assert!(rig.engine.on_audio(&wireless, 100, &app).is_some());

    wait_for("both uplinks to send", || {
        !usb.sent().is_empty() && !wifi.sent().is_empty()
    });
    let link_local = SocketAddr::V6(SocketAddrV6::new(
        "fe80::1c2:3ff:fe04:506".parse().unwrap(),
        50_000,
        0,
        9,
    ));
    assert!(usb.sent().iter().all(|to| *to == link_local), "{:?}", usb.sent());
    let ipv4: SocketAddr = "192.0.2.7:50001".parse().unwrap();
    assert!(wifi.sent().iter().all(|to| *to == ipv4), "{:?}", wifi.sent());
    assert_eq!(3, usb.sockets.lock().len());
    assert_eq!(3, wifi.sockets.lock().len());

    rig.engine.on_session_closed(&wired);
    rig.engine.on_session_closed(&wireless);
    for net in [&usb, &wifi] {
        assert!(
            net.sockets
                .lock()
                .iter()
                .all(|socket| socket.closed.load(Ordering::SeqCst))
        );
    }
    rig.sink.close();
}
