// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt and its tests AirPlayEventPeerTest.kt,
// ControlReceiveBoundsTest.kt, AudioDuckCommandTest.kt, ClusterContentTest.kt, IphoneCornerMaskProtocolTest.kt,
// IphoneCornerMaskSessionTest.kt, VideoInCarTest.kt, BufferedAudioStreamTest.kt).

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::Instant;

use cars_core::net::OsNetStack;
use cars_crypto::{FixedRandom, OsRandom};

use super::*;
use crate::AirPlayDisplayConfig;
use crate::display::cluster::{CarPlayClusterDisplay, Content};

mod event_close;
mod log_once;

struct DetachedConn;

impl TcpConn for DetachedConn {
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

type WriteHook = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct EventSocket {
    bytes: Mutex<Vec<u8>>,
    writes: AtomicUsize,
    on_write: Mutex<Option<WriteHook>>,
}

impl EventSocket {
    fn writes(&self) -> usize {
        self.writes.load(Ordering::Acquire)
    }
}

impl TcpConn for EventSocket {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::ErrorKind::NotConnected.into())
    }
    fn read(&self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
    fn write_all(&self, data: &[u8]) -> std::io::Result<()> {
        self.bytes.lock().extend_from_slice(data);
        if self.writes.fetch_add(1, Ordering::AcqRel) == 0
            && let Some(hook) = self.on_write.lock().as_ref()
        {
            hook();
        }
        Ok(())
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
struct Recorder {
    logs: Mutex<Vec<String>>,
    commands: Mutex<Vec<String>>,
    corner_masks: Mutex<Vec<(Vec<u8>, u32)>>,
    devices: Mutex<Vec<AirPlayDeviceInfo>>,
    active: AtomicUsize,
    ended: AtomicUsize,
}

impl Recorder {
    fn logged(&self, text: &str) -> bool {
        self.logs.lock().iter().any(|line| line.contains(text))
    }
}

impl AirPlaySessionListener for Recorder {
    fn on_session_active(&self, _session: &Arc<AirPlaySession>) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }
    fn on_session_ended(&self, _session: &Arc<AirPlaySession>) {
        self.ended.fetch_add(1, Ordering::AcqRel);
    }
    fn on_corner_mask(&self, _session: &Arc<AirPlaySession>, png: &[u8], display_width: u32) {
        self.corner_masks.lock().push((png.to_vec(), display_width));
    }
    fn on_device_info(&self, _session: &Arc<AirPlaySession>, info: &AirPlayDeviceInfo) {
        self.devices.lock().push(info.clone());
    }
    fn on_command(&self, _session: &Arc<AirPlaySession>, command_type: &str, _params: &Dict) {
        self.commands.lock().push(command_type.to_owned());
    }
    fn on_debug_log(&self, message: &str) {
        self.logs.lock().push(message.to_owned());
    }
}

#[derive(Default)]
struct Media {
    screen_port: Option<u16>,
    screen_only_main: bool,
    ducks: Mutex<Vec<bool>>,
    teardown_hook: Mutex<Option<Box<dyn Fn(&Session) + Send + Sync>>>,
}

impl AirPlayMediaHandler for Media {
    fn on_screen(&self, _session: &Session, stream_type: i32, _stream: &Dict) -> Option<u16> {
        if self.screen_only_main && stream_type != STREAM_TYPE_MAIN_SCREEN {
            return None;
        }
        self.screen_port
    }
    fn on_teardown(&self, session: &Session, _stream_type: i32) {
        if let Some(hook) = self.teardown_hook.lock().as_ref() {
            hook(session);
        }
    }
    fn on_audio_duck(&self, _session: &Session, ducked: bool, _params: &Dict) {
        self.ducks.lock().push(ducked);
    }
}

fn config() -> AirPlayConfig {
    AirPlayConfig::new(
        "test",
        "02:00:00:00:00:02",
        "02:00:00:00:00:01",
        "1.0",
        AirPlayDisplayConfig::new(800, 480),
    )
}

fn detached(
    config: AirPlayConfig,
    listener: Arc<dyn AirPlaySessionListener>,
    media: Arc<dyn AirPlayMediaHandler>,
) -> Arc<AirPlaySession> {
    AirPlaySession::new(
        Box::new(DetachedConn),
        OsNetStack::shared(),
        config,
        AirPlayIdentity::generate(&OsRandom),
        Arc::new(PairingStore::new(None)),
        None,
        listener,
        media,
        Arc::new(OsRandom),
    )
}

fn request(method: &str, path: &str, headers: HeaderMap, body: Vec<u8>) -> Request {
    Request {
        method: method.to_owned(),
        path: path.to_owned(),
        protocol: "RTSP/1.0".to_owned(),
        headers,
        body,
    }
}

fn plist(value: Dict) -> Vec<u8> {
    bplist::encode(&Value::Dict(value)).unwrap()
}

fn handle(session: &Arc<AirPlaySession>, method: &str, payload: Dict) -> Response {
    session
        .handle(&request(method, "rtsp://test", HeaderMap::new(), plist(payload)))
        .unwrap()
}

fn ipv6_loopback_available() -> bool {
    std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok()
}

fn wait_until(timeout_millis: u64, condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_millis);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    condition()
}

mod event_peer {
    use super::*;

    fn with_session(block: impl FnOnce(&Arc<AirPlaySession>, &Recorder)) {
        let net = OsNetStack::shared();
        let control = net.tcp_listen(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).unwrap();
        let client = net.tcp_connect(None, control.local_addr().unwrap(), 2_000).unwrap();
        let accepted = control.accept(2_000).unwrap().unwrap();
        let recorder = Arc::new(Recorder::default());
        let session = AirPlaySession::new(
            client,
            net,
            config(),
            AirPlayIdentity::generate(&OsRandom),
            Arc::new(PairingStore::new(None)),
            None,
            recorder.clone(),
            Arc::new(Media::default()),
            Arc::new(OsRandom),
        );
        block(&session, &recorder);
        session.close();
        accepted.shutdown();
    }

    fn connect_peer(port: u16) -> std::io::Result<TcpStream> {
        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
    }

    trait ConnectOutcome {
        fn is_ok_or_reset(&self) -> bool;
    }

    // The session resets the accepted connection at once (no pair-verify secret), which can surface in connect.
    impl ConnectOutcome for Result<&TcpStream, &std::io::Error> {
        fn is_ok_or_reset(&self) -> bool {
            match self {
                Ok(_) => true,
                Err(error) => error.kind() == std::io::ErrorKind::ConnectionReset,
            }
        }
    }

    #[test]
    fn a_stranger_cannot_take_the_event_slot() {
        if !ipv6_loopback_available() {
            return;
        }
        with_session(|session, recorder| {
            let port = session.open_event().unwrap();
            let stranger = TcpStream::connect((Ipv6Addr::LOCALHOST, port)).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            drop(stranger);
            let peer = connect_peer(port);
            assert!(
                peer.as_ref().is_ok_or_reset(),
                "control peer could not connect after a stranger took the slot: {peer:?}"
            );
            assert!(
                wait_until(2_000, || recorder.logged("accepted from /127.0.0.1")),
                "control peer was not accepted: {:?}",
                recorder.logs.lock()
            );
            drop(peer);
            assert!(
                !recorder.logged("accepted from /[::1]"),
                "stranger was accepted: {:?}",
                recorder.logs.lock()
            );
        });
    }

    #[test]
    fn the_control_peer_is_accepted() {
        with_session(|session, recorder| {
            let port = session.open_event().unwrap();
            let peer = connect_peer(port);
            assert!(peer.as_ref().is_ok_or_reset(), "{peer:?}");
            assert!(
                wait_until(2_000, || recorder.logged("accepted from /127.0.0.1")),
                "control peer was not accepted: {:?}",
                recorder.logs.lock()
            );
            drop(peer);
        });
    }
}

mod control_receive_bounds {
    use super::*;

    fn request_bytes(content_length: usize, body: &[u8]) -> Vec<u8> {
        let mut bytes = format!("POST /x RTSP/1.0\r\nCSeq: 1\r\nContent-Length: {content_length}\r\n\r\n").into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn parser_rejects_huge_content_length() {
        assert!(RtspMessage::parse_messages(&request_bytes(1_500_000_000, &[])).is_err());
    }

    #[test]
    fn parser_rejects_header_without_terminator() {
        let mut bytes = b"GET /info RTSP/1.0\r\nX: ".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', 64 * 1024));
        assert!(RtspMessage::parse_messages(&bytes).is_err());
    }

    #[test]
    fn parser_keeps_real_sized_messages() {
        let setup_body: Vec<u8> = (0..756).map(|index| index as u8).collect();
        let mask: Vec<u8> = (0..IPhoneCornerMaskWireLimit::MAX_PNG_BYTES + 64 * 1024)
            .map(|index| index as u8)
            .collect();
        let mut bytes = request_bytes(756, &setup_body);
        bytes.extend(request_bytes(mask.len(), &mask));
        bytes.extend_from_slice(b"GET /in");
        let parsed = RtspMessage::parse_messages(&bytes).unwrap();
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].body.len(), 756);
        assert_eq!(parsed.messages[1].body, mask);
        assert_eq!(parsed.rest, b"GET /in");
    }

    #[test]
    fn parser_waits_for_partial_body_under_the_cap() {
        let parsed = RtspMessage::parse_messages(&request_bytes(756, &[0; 100])).unwrap();
        assert!(parsed.messages.is_empty());
    }

    fn with_control_peer(block: impl FnOnce(&mut TcpStream)) {
        let net = OsNetStack::shared();
        let server = net.tcp_listen(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).unwrap();
        let mut client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let accepted = server.accept(2_000).unwrap().unwrap();
        let session = AirPlaySession::new(
            accepted,
            net,
            AirPlayConfig::new(
                "test",
                "02:00:00:00:00:02",
                "02:00:00:00:00:01",
                "366.0",
                AirPlayDisplayConfig::new(1280, 720),
            ),
            AirPlayIdentity::generate(&OsRandom),
            Arc::new(PairingStore::new(None)),
            None,
            Arc::new(Recorder::default()),
            Arc::new(Media::default()),
            Arc::new(OsRandom),
        );
        session.start();
        block(&mut client);
        session.close();
        server.close();
    }

    fn assert_closed_within(client: &mut TcpStream) {
        if client.set_read_timeout(Some(Duration::from_secs(3))).is_err() {
            return;
        }
        let mut byte = [0u8; 1];
        match client.read(&mut byte) {
            Ok(read) => assert_eq!(read, 0, "expected EOF"),
            Err(error) => assert!(
                !matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ),
                "control connection still open 3 s after an oversized request"
            ),
        }
    }

    #[test]
    fn control_connection_closes_on_huge_content_length() {
        with_control_peer(|client| {
            client.write_all(&request_bytes(1_500_000_000, &[])).unwrap();
            assert_closed_within(client);
        });
    }

    #[test]
    fn control_connection_closes_when_header_never_ends() {
        with_control_peer(|client| {
            client.write_all(b"GET /info RTSP/1.0\r\nX: ").unwrap();
            let chunk = vec![b'a'; 16 * 1024];
            for _ in 0..256 {
                if client.write_all(&chunk).is_err() {
                    break;
                }
            }
            assert_closed_within(client);
        });
    }

    #[test]
    fn control_connection_stays_open_and_answers_real_sized_request() {
        with_control_peer(|client| {
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            client.write_all(&request_bytes(756, &[0; 756])).unwrap();
            let mut status = [0u8; 15];
            client.read_exact(&mut status).unwrap();
            assert_eq!(&status[..9], b"RTSP/1.0 ");
        });
    }
}

#[test]
fn duck_commands_reach_the_media_handler_and_other_commands_do_not() {
    let media = Arc::new(Media::default());
    let recorder = Arc::new(Recorder::default());
    let session = detached(config(), recorder.clone(), media.clone());
    for command_type in ["duckAudio", "modesChanged", "unduckAudio", "requestUI"] {
        let body = plist(dict! { "type" => command_type, "params" => dict! { "durationMs" => 500 } });
        session
            .handle(&request("POST", "/command", HeaderMap::new(), body))
            .unwrap();
    }
    session.close();
    assert_eq!(*media.ducks.lock(), [true, false]);
    assert_eq!(
        *recorder.commands.lock(),
        ["duckAudio", "modesChanged", "unduckAudio", "requestUI"]
    );
}

mod cluster_content {
    use super::*;

    fn session(initial_url: &str, media: Arc<Media>) -> Arc<AirPlaySession> {
        let mut cluster = AirPlayDisplayConfig::new(1600, 600);
        cluster.initial_url = Some(initial_url.to_owned());
        let config = AirPlayConfig {
            cluster: Some(cluster),
            ..AirPlayConfig::new(
                "test",
                "02:00:00:00:00:02",
                "02:00:00:00:00:01",
                "1",
                AirPlayDisplayConfig::new(800, 480),
            )
        };
        detached(config, Arc::new(Recorder::default()), media)
    }

    fn screen_media() -> Arc<Media> {
        Arc::new(Media {
            screen_port: Some(1),
            ..Media::default()
        })
    }

    fn setup(session: &Arc<AirPlaySession>) {
        session.handle_streams(&[Value::Dict(dict! { "type" => 111 })]);
    }

    fn teardown(session: &Arc<AirPlaySession>) {
        let body = plist(dict! { "streams" => vec![Value::Dict(dict! { "type" => 111 })] });
        session.handle_teardown(&request("TEARDOWN", "*", HeaderMap::new(), body));
    }

    fn event_ready(session: &Arc<AirPlaySession>, event: Arc<EventSocket>) -> Arc<EventSocket> {
        let guard = session.event.lock();
        let mut state = guard.borrow_mut();
        state.socket = Some(event.clone());
        state.cipher = Some(ControlCipher::new(vec![0; 32], vec![0; 32]));
        event
    }

    fn hooked_event(session: &Arc<AirPlaySession>) -> Arc<EventSocket> {
        let event = Arc::new(EventSocket::default());
        let weak = Arc::downgrade(session);
        *event.on_write.lock() = Some(Box::new(move || {
            if let Some(session) = weak.upgrade() {
                setup(&session);
            }
        }));
        event
    }

    fn ready_after_setup(session: &Arc<AirPlaySession>) {
        session.notify_setup_response_sent();
    }

    fn commands(event: &EventSocket) -> Vec<Dict> {
        let plaintext = ControlCipher::new(vec![0; 32], vec![0; 32])
            .decrypt(&event.bytes.lock())
            .unwrap()
            .data;
        RtspMessage::parse_messages(&plaintext)
            .unwrap()
            .messages
            .iter()
            .map(|message| bplist::decode(&message.body).unwrap().as_dict().unwrap().clone())
            .collect()
    }

    fn types(commands: &[Dict]) -> Vec<String> {
        commands.iter().map(|command| string(command.get("type"))).collect()
    }

    const TURN_CARD: &str = "maps:/car/instrumentcluster/instructioncard";

    #[test]
    fn turn_card_url_matches_the_display_catalog() {
        assert_eq!(Content::TurnCard.url(), TURN_CARD);
    }

    #[test]
    fn a_failed_show_ui_must_not_claim_that_a_turn_card_has_become_a_map() {
        let session = session(TURN_CARD, screen_media());
        setup(&session);
        assert!(!session.set_cluster_url(CarPlayClusterDisplay::MAP_URL, true));
        assert_eq!(
            session.cluster_url().as_deref(),
            Some(TURN_CARD),
            "No command was delivered, so map zoom must not become eligible"
        );
        session.close();
    }

    #[test]
    fn a_recreated_stream_must_not_report_the_previous_streams_url_as_already_shown() {
        let session = session(CarPlayClusterDisplay::MAP_URL, screen_media());
        setup(&session);
        assert!(session.set_cluster_url(TURN_CARD, false));
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        teardown(&session);
        assert_eq!(session.cluster_stream(), 0);
        setup(&session);
        assert_eq!(session.cluster_stream(), 2);
        assert_eq!(
            session.cluster_url().as_deref(),
            Some(CarPlayClusterDisplay::MAP_URL),
            "A new cluster stream starts at its configured initialURL"
        );
        session.close();
    }

    #[test]
    fn a_successful_switch_publishes_the_delivered_url_and_invalidates_the_old_route() {
        let session = session(TURN_CARD, screen_media());
        setup(&session);
        let before = session.cluster_content_route().unwrap().2;
        let event = event_ready(&session, Arc::default());
        assert!(session.set_cluster_url(CarPlayClusterDisplay::MAP_URL, true));
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        assert_ne!(before, session.cluster_content_route().unwrap().2);
        let commands = commands(&event);
        assert_eq!(types(&commands), ["showUI", "forceKeyFrame"]);
        assert_eq!(
            commands[0]["params"].get("url").and_then(Value::as_str),
            Some(CarPlayClusterDisplay::MAP_URL)
        );
        session.close();
    }

    #[test]
    fn a_paused_selection_stays_pending_until_resume() {
        let session = session(CarPlayClusterDisplay::MAP_URL, screen_media());
        setup(&session);
        let event = event_ready(&session, Arc::default());
        assert!(session.set_cluster_ui_shown(false));
        assert!(session.set_cluster_url(TURN_CARD, false));
        ready_after_setup(&session);
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        assert_eq!(event.writes(), 1);
        assert!(session.set_cluster_ui_shown(true));
        assert_eq!(session.cluster_url().as_deref(), Some(TURN_CARD));
        assert_eq!(types(&commands(&event)), ["stopUI", "showUI", "forceKeyFrame"]);
        session.close();
    }

    #[test]
    fn an_unavailable_event_channel_keeps_the_old_url_until_retry_actually_delivers() {
        let session = session(TURN_CARD, screen_media());
        setup(&session);
        assert!(!session.set_cluster_url(CarPlayClusterDisplay::MAP_URL, true));
        assert_eq!(session.cluster_url().as_deref(), Some(TURN_CARD));
        event_ready(&session, Arc::default());
        ready_after_setup(&session);
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        session.close();
    }

    #[test]
    fn a_recreated_stream_reapplies_the_selection_after_setup_without_claiming_it_early() {
        let session = session(CarPlayClusterDisplay::MAP_URL, screen_media());
        setup(&session);
        event_ready(&session, Arc::default());
        assert!(session.set_cluster_url(TURN_CARD, true));
        teardown(&session);
        assert!(session.cluster_content_route().is_none());
        setup(&session);
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        ready_after_setup(&session);
        assert_eq!(session.cluster_url().as_deref(), Some(TURN_CARD));
        session.close();
    }

    #[test]
    fn a_stream_replacement_during_delivery_cannot_publish_the_old_result_for_the_new_stream() {
        let session = session(TURN_CARD, screen_media());
        setup(&session);
        event_ready(&session, hooked_event(&session));
        assert!(!session.set_cluster_url(CarPlayClusterDisplay::MAP_URL, true));
        assert_eq!(session.cluster_stream(), 2);
        assert_eq!(session.cluster_url(), None);
        ready_after_setup(&session);
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        session.close();
    }

    #[test]
    fn a_closed_session_has_no_content_route_and_cannot_accept_selections() {
        let session = session(CarPlayClusterDisplay::MAP_URL, screen_media());
        setup(&session);
        let event = event_ready(&session, Arc::default());
        session.close();
        assert_eq!(session.cluster_stream(), 0);
        assert!(session.cluster_content_route().is_none());
        assert!(!session.set_cluster_url(TURN_CARD, false));
        assert_eq!(event.writes(), 0);
    }

    #[test]
    fn a_stop_ui_that_outlasts_stream_replacement_invalidates_the_new_route() {
        let session = session(CarPlayClusterDisplay::MAP_URL, screen_media());
        setup(&session);
        let event = event_ready(&session, hooked_event(&session));
        assert!(!session.set_cluster_ui_shown(false));
        assert_eq!(session.cluster_stream(), 2);
        assert_eq!(session.cluster_url(), None);
        ready_after_setup(&session);
        assert_eq!(
            event.writes(),
            1,
            "An uncertain stop cannot be silently undone by a ready event"
        );
        assert!(session.set_cluster_ui_shown(true));
        assert_eq!(session.cluster_url().as_deref(), Some(CarPlayClusterDisplay::MAP_URL));
        session.close();
    }

    #[test]
    fn teardown_invalidates_the_route_before_an_unsuccessful_media_callback() {
        let media = screen_media();
        let checked = Arc::new(AtomicBool::new(false));
        let session = session(CarPlayClusterDisplay::MAP_URL, media.clone());
        let flag = checked.clone();
        let weak = Arc::downgrade(&session);
        *media.teardown_hook.lock() = Some(Box::new(move |_| {
            let session = weak.upgrade().unwrap();
            assert_eq!(session.cluster_stream(), 0);
            assert!(session.cluster_content_route().is_none());
            flag.store(true, Ordering::Release);
            panic!("media teardown failed");
        }));
        setup(&session);
        assert!(catch_unwind(AssertUnwindSafe(|| teardown(&session))).is_err());
        assert!(checked.load(Ordering::Acquire));
        assert!(session.cluster_content_route().is_none());
        *media.teardown_hook.lock() = None;
        session.close();
    }
}

mod corner_mask {
    use super::*;

    fn main_display(native: bool) -> AirPlayDisplayConfig {
        AirPlayDisplayConfig {
            main_display_corner_masks: Some(true),
            main_display_disable_safe_area: true,
            use_iphone_corner_mask: native,
            ..AirPlayDisplayConfig::new(1280, 720)
        }
    }

    fn config_for(display: AirPlayDisplayConfig) -> AirPlayConfig {
        AirPlayConfig::new("test", "02:00:00:00:00:02", "02:00:00:00:00:02", "366.0", display)
    }

    fn strings(items: &[&str]) -> Vec<Value> {
        items.iter().map(|item| Value::from(*item)).collect()
    }

    #[test]
    fn feature_is_gated_by_explicit_user_opt_in_and_phone_offer() {
        let proposed = strings(&["viewAreas", "iAPChannel", "cornerMasks"]);
        let has = |config: &AirPlayConfig, proposed: &[Value]| {
            setup_enabled_features(config, Some(proposed)).contains(&"cornerMasks".to_owned())
        };
        assert!(has(&config_for(main_display(true)), &proposed));
        assert!(!has(&config_for(main_display(true)), &strings(&["viewAreas"])));
        assert!(!has(&config_for(main_display(false)), &proposed));
        let legacy = AirPlayDisplayConfig {
            main_display_corner_masks: None,
            ..main_display(false)
        };
        assert!(!has(&config_for(legacy), &proposed));
    }

    #[test]
    fn opt_in_declares_corner_masks_only_on_main_display_and_no_safe_area() {
        let info = AirPlayInfoPlist::build(&config_for(main_display(true)));
        let displays = info["displays"].as_array().unwrap();
        let main = displays[0].as_dict().unwrap();
        assert_eq!(main.get("cornerMasks"), Some(&Value::Bool(true)));
        let area = main["viewAreas"].as_array().unwrap()[0].as_dict().unwrap();
        assert!(!area.contains_key("safeArea"));
    }

    #[test]
    fn extracts_opaque_png_data_from_screen_setup_or_nested_runtime_update() {
        let example = vec![1u8, 2, 3, 4];
        let setup = Value::Dict(dict! {
            "streams" => vec![Value::Dict(dict! { "type" => 110, "topLeftCornerMask" => example.clone() })],
        });
        assert_eq!(find_iphone_corner_mask(&setup), Some(example.as_slice()));
        let runtime = Value::Dict(dict! {
            "params" => dict! { "display" => dict! { "topLeftCornerMask" => example.clone() } },
        });
        assert_eq!(find_iphone_corner_mask(&runtime), Some(example.as_slice()));
        let not_data = Value::Dict(dict! { "topLeftCornerMask" => "not a byte array" });
        assert_eq!(find_iphone_corner_mask(&not_data), None);
        let unrelated = Value::Dict(dict! { "unrelated" => example.clone() });
        assert_eq!(find_iphone_corner_mask(&unrelated), None);
    }

    fn session(native: bool, recorder: Arc<Recorder>) -> Arc<AirPlaySession> {
        let display = AirPlayDisplayConfig {
            main_display_corner_masks: Some(true),
            use_iphone_corner_mask: native,
            ..AirPlayDisplayConfig::new(1280, 720)
        };
        let config = AirPlayConfig::new("test", "02:00:00:00:00:02", "02:00:00:00:00:01", "366.0", display);
        let media = Arc::new(Media {
            screen_port: Some(43210),
            screen_only_main: true,
            ..Media::default()
        });
        detached(config, recorder, media)
    }

    #[test]
    fn receives_mask_from_main_screen_setup_only_when_explicitly_enabled() {
        let sample: Vec<u8> = (0..96).map(|index| index as u8).collect();
        for native in [false, true] {
            let recorder = Arc::new(Recorder::default());
            let session = session(native, recorder.clone());
            let response = handle(
                &session,
                "SETUP",
                dict! {
                    "streams" => vec![Value::Dict(dict! { "type" => 110, "topLeftCornerMask" => sample.clone() })],
                },
            );
            assert_eq!(response.status.unwrap_or(200), 200);
            let seen = recorder.corner_masks.lock();
            if native {
                assert_eq!(seen.len(), 1);
                assert_eq!(seen[0].1, 1280);
                assert_eq!(seen[0].0, sample);
            } else {
                assert!(seen.is_empty());
            }
            drop(seen);
            session.close();
        }
    }

    #[test]
    fn receives_runtime_mask_update_and_ignores_malformed_or_oversized_data() {
        let sample: Vec<u8> = (0..96).map(|index| index as u8).collect();
        let recorder = Arc::new(Recorder::default());
        let session = session(true, recorder.clone());
        handle(
            &session,
            "SET_PARAMETER",
            dict! { "update" => dict! { "topLeftCornerMask" => sample.clone() } },
        );
        assert_eq!(recorder.corner_masks.lock().len(), 1);
        assert_eq!(recorder.corner_masks.lock()[0].0, sample);
        handle(
            &session,
            "SET_PARAMETER",
            dict! { "update" => dict! { "unrelated" => true } },
        );
        assert_eq!(recorder.corner_masks.lock().len(), 1);
        handle(
            &session,
            "SET_PARAMETER",
            dict! { "topLeftCornerMask" => vec![0u8; IPhoneCornerMaskWireLimit::MAX_PNG_BYTES + 1] },
        );
        assert_eq!(recorder.corner_masks.lock().len(), 1);
        session.close();
    }
}

#[test]
fn setup_enables_video_only_when_configured_and_proposed() {
    let proposed = [Value::from("iAPChannel"), Value::from("videoPlayback")];
    let video = AirPlayConfig {
        video_in_car: true,
        ..config()
    };
    let has = |config: &AirPlayConfig, proposed: &[Value]| {
        setup_enabled_features(config, Some(proposed)).contains(&"videoPlayback".to_owned())
    };
    assert!(!has(&config(), &proposed));
    assert!(!has(&video, &[Value::from("iAPChannel")]));
    assert!(has(&video, &proposed));
}

#[test]
fn teardown_of_a_video_data_stream_keeps_the_iap_tunnel() {
    let body = |streams: Vec<Dict>| {
        Value::Dict(dict! { "streams" => streams.into_iter().map(Value::Dict).collect::<Vec<_>>() })
    };
    assert_eq!(
        teardown_stream_types(Some(&body(vec![dict! { "type" => 130, "streamID" => 3 }]))),
        Some(vec![])
    );
    assert_eq!(
        teardown_stream_types(Some(&body(vec![dict! { "type" => 130, "streamID" => 1 }]))),
        Some(vec![130])
    );
    assert_eq!(
        teardown_stream_types(Some(&body(vec![dict! { "type" => 130 }, dict! { "type" => 110 }]))),
        Some(vec![130, 110])
    );
    assert_eq!(teardown_stream_types(Some(&Value::Dict(Dict::new()))), None);
    assert_eq!(teardown_stream_types(None), None);
}

#[test]
fn the_buffered_offer_is_negotiated_only_when_enabled() {
    let proposed = [Value::from("mainBuffered"), Value::from("iAPChannel")];
    let has = |config: &AirPlayConfig, proposed: &[Value]| {
        setup_enabled_features(config, Some(proposed)).contains(&MAIN_BUFFERED_FEATURE.to_owned())
    };
    assert!(!has(&config(), &proposed));
    let on = AirPlayConfig {
        main_buffered_audio: true,
        ..config()
    };
    assert!(has(&on, &proposed));
    assert!(!has(&on, &[Value::from("iAPChannel")]));
}

#[test]
fn disabling_audio_output_also_disables_buffered_setup_negotiation() {
    let muted = AirPlayConfig {
        main_buffered_audio: true,
        disable_audio_output: true,
        ..config()
    };
    assert!(
        !setup_enabled_features(&muted, Some(&[Value::from(MAIN_BUFFERED_FEATURE)]))
            .contains(&MAIN_BUFFERED_FEATURE.to_owned())
    );
}

mod loopback {
    use super::*;

    const PAIR_SETUP: &str = include_str!("../../../../testdata/vectors/pair_setup.json");
    const PAIR_VERIFY: &str = include_str!("../../../../testdata/vectors/pair_verify.json");

    fn field(text: &str, key: &str) -> Vec<u8> {
        let marker = format!("\"{key}\": \"");
        let start = text.find(&marker).unwrap_or_else(|| panic!("missing {key}")) + marker.len();
        let end = start + text[start..].find('"').unwrap();
        cars_core::bytes::from_hex(&text[start..end]).unwrap()
    }

    fn text_field(text: &str, key: &str) -> String {
        let marker = format!("\"{key}\": \"");
        let start = text.find(&marker).unwrap() + marker.len();
        let end = start + text[start..].find('"').unwrap();
        text[start..end].to_owned()
    }

    struct Wire {
        stream: TcpStream,
        cipher: Option<ControlCipher>,
        encrypted: Vec<u8>,
        plaintext: Vec<u8>,
        queue: std::collections::VecDeque<Request>,
    }

    impl Wire {
        fn new(stream: TcpStream) -> Self {
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            Self {
                stream,
                cipher: None,
                encrypted: Vec::new(),
                plaintext: Vec::new(),
                queue: std::collections::VecDeque::new(),
            }
        }

        fn send(&mut self, bytes: &[u8]) {
            let bytes = match self.cipher.as_mut() {
                Some(cipher) => cipher.encrypt(bytes),
                None => bytes.to_vec(),
            };
            self.stream.write_all(&bytes).unwrap();
        }

        fn receive(&mut self) -> Request {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                let parsed = RtspMessage::parse_messages(&self.plaintext).unwrap();
                self.plaintext = parsed.rest;
                self.queue.extend(parsed.messages);
                if let Some(message) = self.queue.pop_front() {
                    return message;
                }
                let read = self.stream.read(&mut buffer).unwrap();
                assert!(read > 0, "peer closed");
                match self.cipher.as_mut() {
                    Some(cipher) => {
                        self.encrypted.extend_from_slice(&buffer[..read]);
                        let decrypted = cipher.decrypt(&self.encrypted).unwrap();
                        self.encrypted = decrypted.rest;
                        self.plaintext.extend(decrypted.data);
                    }
                    None => self.plaintext.extend_from_slice(&buffer[..read]),
                }
            }
        }
    }

    struct Controller {
        control: Wire,
        cseq: u32,
    }

    impl Controller {
        fn request(&mut self, method: &str, path: &str, content_type: &str, body: &[u8]) -> Request {
            self.cseq += 1;
            let mut bytes = format!(
                "{method} {path} RTSP/1.0\r\nCSeq: {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                self.cseq,
                body.len()
            )
            .into_bytes();
            bytes.extend_from_slice(body);
            self.control.send(&bytes);
            let response = self.control.receive();
            assert_eq!(response.headers.get("cseq"), Some(self.cseq.to_string().as_str()));
            response
        }
    }

    struct Fixture {
        session: Arc<AirPlaySession>,
        recorder: Arc<Recorder>,
        controller: Controller,
        shared: Vec<u8>,
    }

    fn connect() -> (Arc<AirPlaySession>, Arc<Recorder>, Controller) {
        let net = OsNetStack::shared();
        let server = net.tcp_listen(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).unwrap();
        let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let accepted = server.accept(2_000).unwrap().unwrap();
        server.close();
        let mut random = field(PAIR_SETUP, "random");
        random.extend(field(PAIR_VERIFY, "random"));
        let identity = AirPlayIdentity {
            private_key: field(PAIR_SETUP, "accessory_private_key").try_into().unwrap(),
            public_key: field(PAIR_SETUP, "accessory_public_key").try_into().unwrap(),
            pairing_id: text_field(PAIR_SETUP, "accessory_id"),
        };
        let recorder = Arc::new(Recorder::default());
        let session = AirPlaySession::new(
            accepted,
            net,
            config(),
            identity,
            Arc::new(PairingStore::new(None)),
            None,
            recorder.clone(),
            Arc::new(Media::default()),
            Arc::new(FixedRandom::new(random)),
        );
        session.start();
        let controller = Controller {
            control: Wire::new(client),
            cseq: 0,
        };
        (session, recorder, controller)
    }

    fn paired() -> Fixture {
        let (session, recorder, mut controller) = connect();

        let info = controller.request("GET", "/info", PLIST_CONTENT_TYPE, &[]);
        assert_eq!(info.path, "200");
        let info = bplist::decode(&info.body).unwrap();
        assert_eq!(info.get("name").and_then(Value::as_str), Some("test"));

        for (request, response) in [("m1", "m2"), ("m3", "m4"), ("m5", "m6")] {
            let reply = controller.request("POST", "/pair-setup", PAIRING_CONTENT_TYPE, &field(PAIR_SETUP, request));
            assert_eq!(reply.body, field(PAIR_SETUP, response), "pair-setup {response}");
        }
        for (request, response) in [("m1", "m2"), ("m3", "m4")] {
            let reply = controller.request(
                "POST",
                "/pair-verify",
                PAIRING_CONTENT_TYPE,
                &field(PAIR_VERIFY, request),
            );
            assert_eq!(reply.body, field(PAIR_VERIFY, response), "pair-verify {response}");
        }
        assert_eq!(
            session.controller_id().as_deref(),
            Some(text_field(PAIR_VERIFY, "controller_id").as_str())
        );
        controller.control.cipher = Some(ControlCipher::new(
            field(PAIR_VERIFY, "write_key"),
            field(PAIR_VERIFY, "read_key"),
        ));
        let shared = field(PAIR_VERIFY, "shared");
        assert_eq!(session.shared_secret(), Some(shared.clone()));
        Fixture {
            session,
            recorder,
            controller,
            shared,
        }
    }

    fn setup_session(fixture: &mut Fixture, keep_alive: bool) -> Dict {
        let mut body = dict! {
            "name" => "iPhone",
            "deviceID" => "AA:BB:CC:DD:EE:FF",
            "macAddress" => "AA:BB:CC:00:11:22",
            "model" => "iPhone15,2",
        };
        if keep_alive {
            body.insert("keepAliveLowPower".into(), Value::Bool(true));
        }
        let response = fixture
            .controller
            .request("SETUP", "rtsp://test/1", PLIST_CONTENT_TYPE, &plist(body));
        assert_eq!(response.path, "200");
        bplist::decode(&response.body).unwrap().as_dict().unwrap().clone()
    }

    fn event_wire(fixture: &Fixture, port: u16) -> Wire {
        let mut wire = Wire::new(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap());
        wire.cipher = Some(ControlCipher::new(
            hkdf_sha512(&fixture.shared, b"Events-Salt", b"Events-Write-Encryption-Key", 32),
            hkdf_sha512(&fixture.shared, b"Events-Salt", b"Events-Read-Encryption-Key", 32),
        ));
        wire
    }

    use cars_crypto::hkdf_sha512;

    fn port(response: &Dict, key: &str) -> u16 {
        u16::try_from(response[key].as_i64().unwrap()).unwrap()
    }

    #[test]
    fn a_controller_pairs_sets_up_records_touches_and_tears_down() {
        let mut fixture = paired();
        let response = setup_session(&mut fixture, false);
        assert!(port(&response, "timingPort") > 0);
        let event_port = port(&response, "eventPort");
        assert!(event_port > 0);
        assert_eq!(
            response["enabledFeatures"],
            Value::Array(vec!["iAPChannel".into(), "viewAreas".into()])
        );
        assert_eq!(
            fixture.recorder.devices.lock()[0],
            AirPlayDeviceInfo {
                name: "iPhone".into(),
                device_id: "AA:BB:CC:DD:EE:FF".into(),
                wifi_mac: "aa:bb:cc:00:11:22".into(),
                model: "iPhone15,2".into(),
            }
        );

        let record = fixture
            .controller
            .request("RECORD", "rtsp://test/1", PLIST_CONTENT_TYPE, &[]);
        assert_eq!(record.path, "200");
        assert_eq!(fixture.recorder.active.load(Ordering::Acquire), 1);

        let mut event = event_wire(&fixture, event_port);
        let contact = AirPlayContact {
            id: 7,
            x: 0.5,
            y: 0.25,
            down: true,
        };
        assert!(wait_until(2_000, || fixture.session.send_touch(&[contact])));
        let command = event.receive();
        assert_eq!(command.method, "POST");
        assert_eq!(command.path, "/command");
        assert_eq!(command.headers.get("cseq"), Some("1"));
        let body = bplist::decode(&command.body).unwrap();
        assert_eq!(body.get("type").and_then(Value::as_str), Some("hidSendReport"));
        assert_eq!(body.get("uuid").and_then(Value::as_str), Some("2a2a2a2a"));
        let expected = AirPlayHid::touch_report(&[AirPlayContact {
            id: 0,
            x: 400.0,
            y: 120.0,
            down: true,
        }]);
        assert_eq!(
            body.get("hidReport").and_then(Value::as_data),
            Some(expected.as_slice())
        );

        event.send(b"POST /ping RTSP/1.0\r\nCSeq: 9\r\nContent-Length: 0\r\n\r\n");
        let reply = event.receive();
        assert_eq!(reply.path, "200");
        assert_eq!(reply.headers.get("cseq"), Some("9"));

        let teardown = fixture
            .controller
            .request("TEARDOWN", "rtsp://test/1", PLIST_CONTENT_TYPE, &[]);
        assert_eq!(teardown.path, "200");
        assert!(!fixture.session.is_closed());

        fixture.session.close();
        fixture.session.close();
        drop(fixture.controller);
        drop(event);
        assert!(wait_until(500, || fixture.session.threads_finished()));
        assert_eq!(fixture.recorder.ended.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_night_mode_set_before_the_event_channel_opens_is_sent_and_logged_once_it_does() {
        let mut fixture = paired();
        let response = setup_session(&mut fixture, true);
        assert!(!fixture.session.set_night_mode(true));
        assert!(!fixture.session.set_night_mode(false));

        let mut event = event_wire(&fixture, port(&response, "eventPort"));
        let command = event.receive();
        assert_eq!(command.path, "/command");
        let body = bplist::decode(&command.body).unwrap();
        assert_eq!(body.get("type").and_then(Value::as_str), Some("setNightMode"));
        assert_eq!(
            body.get("params")
                .and_then(|params| params.get("nightMode"))
                .and_then(Value::as_bool),
            Some(false)
        );
        assert!(wait_until(2_000, || fixture.recorder.logged(
            "airplay queued night mode light sent=true as the event channel opened"
        )));

        assert!(fixture.session.set_night_mode(true));
        let body = bplist::decode(&event.receive().body).unwrap();
        assert_eq!(
            body.get("params")
                .and_then(|params| params.get("nightMode"))
                .and_then(Value::as_bool),
            Some(true)
        );
        fixture.session.close();
        assert!(wait_until(500, || fixture.session.threads_finished()));
    }

    #[test]
    fn a_repeated_session_setup_leaves_the_existing_event_channel_open() {
        let mut fixture = paired();
        let first = setup_session(&mut fixture, true);
        let _first_event = event_wire(&fixture, port(&first, "eventPort"));
        assert!(wait_until(2_000, || fixture.session.set_night_mode(true)));
        let threads = fixture.session.threads.lock().len();

        let second = fixture.controller.request(
            "SETUP",
            "rtsp://test/1",
            PLIST_CONTENT_TYPE,
            &plist(dict! { "keepAliveLowPower" => true, "timingPort" => 5555_i64 }),
        );

        assert_eq!(second.path, "500");
        assert!(!fixture.session.is_closed());
        assert_eq!(fixture.session.threads.lock().len(), threads);
        assert!(fixture.session.set_night_mode(false));
        fixture.session.close();
        assert!(wait_until(500, || fixture.session.threads_finished()));
        assert_eq!(fixture.recorder.ended.load(Ordering::Acquire), 1);
    }

    #[test]
    fn garbage_after_encryption_closes_the_session_without_panic() {
        let mut fixture = paired();
        let mut garbage = vec![0x05, 0x00];
        garbage.extend([0xa5u8; 21]);
        fixture.controller.control.stream.write_all(&garbage).unwrap();
        assert!(wait_until(2_000, || fixture.session.is_closed()));
        assert!(wait_until(500, || fixture.session.threads_finished()));
        assert_eq!(fixture.recorder.ended.load(Ordering::Acquire), 1);
        assert!(fixture.recorder.logged("control decrypt failed"));
    }

    #[test]
    fn close_from_another_thread_ends_every_session_thread_quickly() {
        let mut fixture = paired();
        let response = setup_session(&mut fixture, true);
        assert!(port(&response, "keepAlivePort") > 0);
        let event = event_wire(&fixture, port(&response, "eventPort"));
        assert!(wait_until(2_000, || fixture.session.set_night_mode(true)));
        assert!(fixture.session.threads.lock().len() >= 3);

        let session = fixture.session.clone();
        let started = Instant::now();
        std::thread::spawn(move || session.close()).join().unwrap();
        assert!(wait_until(500, || fixture.session.threads_finished()));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(fixture.recorder.ended.load(Ordering::Acquire), 1);
        drop(event);
    }
}
