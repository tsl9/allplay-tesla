// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt) and ChairPlay (gradle/upstream.gradle.kts).

mod cluster;
mod events;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use cars_core::DuplexStream;
use cars_core::bytes::to_hex_string;
use cars_core::net::{NetStack, ScopedAddress, TcpConn, TcpListen, UdpSock};
use cars_core::time::nano_time;
use cars_crypto::RandomSource;
use cars_mfi::MfiAuthenticator;
use cars_plist::{Dict, Value, bplist, dict};
use parking_lot::{Mutex, ReentrantMutex};

use self::cluster::ClusterState;
use self::events::EventState;
use crate::auth_setup::MfiSapAuthSetup;
use crate::control_cipher::ControlCipher;
use crate::diagnostics::{AirPlayControlDiagnostics, AirPlayPeerDiagnostics};
use crate::hid::AirPlayHid;
use crate::ntp_clock::NtpClock;
use crate::pairing::pair_setup::PairSetup;
use crate::pairing::pair_verify::PairVerify;
use crate::rtsp::{HeaderMap, Request, Response, RtspMessage};
use crate::touch_slots::AirPlayTouchSlots;
use crate::video_in_car::{VideoInCar, VideoPlaybackAvailability, VideoPlaybackDelivery};
use crate::{
    AirPlayConfig, AirPlayContact, AirPlayError, AirPlayIdentity, AirPlayInfoPlist, AirPlayKnobState,
    AirPlayTcpAccepted, PairingStore, SessionId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AirPlayDeviceInfo {
    pub name: String,
    pub device_id: String,
    pub wifi_mac: String,
    pub model: String,
}

/// The part of a session the media engine uses; lets the engine be tested with a fake.
pub trait SessionHandle: Send + Sync {
    fn id(&self) -> SessionId;
    fn is_closed(&self) -> bool;
    fn close(&self);
    fn net(&self) -> Arc<dyn NetStack>;
    fn remote_address(&self) -> Option<IpAddr>;
    /// The control connection's peer with its IPv6 zone: the OS stack cannot reach a link-local peer without it.
    fn remote_scoped_address(&self) -> Option<ScopedAddress> {
        self.remote_address().map(ScopedAddress::unscoped)
    }
    fn local_address(&self) -> Option<IpAddr>;
    /// The control connection's local end with its IPv6 zone, for binding a link-local listener.
    fn local_scoped_address(&self) -> Option<ScopedAddress> {
        self.local_address().map(ScopedAddress::unscoped)
    }
    fn shared_secret(&self) -> Option<Vec<u8>>;
    fn video_in_car(&self) -> bool;
    /// Unsigned NTP 32.32.
    fn synced_ntp(&self) -> u64;
    fn send_command(&self, command: &Dict) -> bool;
    fn send_iap_message(&self, data: &[u8], timeout_millis: u64) -> bool;
    fn video_frame_rendered(&self);
    fn log_debug(&self, message: &str);
    fn log_trace(&self, message: &str);
}

pub type Session = Arc<dyn SessionHandle>;

pub type IapTunnelHandler = Arc<dyn Fn(Arc<dyn DuplexStream>) -> bool + Send + Sync>;

/// Stream transport seam; media decode and render come from a later layer. Every method has the Kotlin default.
pub trait AirPlayMediaHandler: Send + Sync {
    fn on_screen(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<u16> {
        let _ = (session, stream_type, stream);
        None
    }

    fn on_audio(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<Dict> {
        let _ = (session, stream_type, stream);
        None
    }

    fn on_data_stream(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        let _ = (session, stream);
        None
    }

    /// CarPlay's main buffered audio (type 103): the SETUP response, or None to decline it.
    fn on_buffered_audio(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        let _ = (session, stream);
        None
    }

    /// SETRATE, SETRATEANCHORTIME, GETANCHOR and FLUSHBUFFERED for the buffered stream: the response plist
    /// (the anchor), or None for an empty 200.
    fn on_buffered_audio_control(&self, session: &Session, method: &str, body: &Dict) -> Option<Dict> {
        let _ = (session, method, body);
        None
    }

    fn on_feedback(&self, session: &Session) -> Option<Dict> {
        let _ = session;
        None
    }

    fn on_teardown(&self, session: &Session, stream_type: i32) {
        let _ = (session, stream_type);
    }

    fn on_session_closed(&self, session: &Session) {
        let _ = session;
    }

    fn set_iap_tunnel_handler(&self, handler: Option<IapTunnelHandler>) {
        let _ = handler;
    }

    fn on_setup_response_sent(&self, session: &Session) {
        let _ = session;
    }

    /// duckAudio (true) and unduckAudio (false): the start and end of a navigation prompt.
    fn on_audio_duck(&self, session: &Session, ducked: bool, params: &Dict) {
        let _ = (session, ducked, params);
    }
}

/// Session lifecycle and command callbacks for the driver and UI layer. Every method has the Kotlin default.
pub trait AirPlaySessionListener: Send + Sync {
    fn on_tcp_accepted(&self, event: &AirPlayTcpAccepted) {
        let _ = event;
    }

    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        let _ = session;
    }

    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        let _ = session;
    }

    /// The serialized main /info entry or an explicit main-screen SETUP field.
    fn on_main_display_limit(&self, _from_setup: bool, _max_fps: Option<u64>) {}

    fn on_video_frame_rendered(&self, session: &Arc<AirPlaySession>) {
        let _ = session;
    }

    /// A validated copy of the iPhone's top-left grayscale coverage PNG.
    fn on_corner_mask(&self, session: &Arc<AirPlaySession>, png: &[u8], display_width: u32) {
        let _ = (session, png, display_width);
    }

    fn on_transport_error(&self, message: &str) {
        let _ = message;
    }

    fn on_device_info(&self, session: &Arc<AirPlaySession>, info: &AirPlayDeviceInfo) {
        let _ = (session, info);
    }

    fn on_host_ui_requested(&self, session: &Arc<AirPlaySession>) {
        let _ = session;
    }

    fn on_command(&self, session: &Arc<AirPlaySession>, command_type: &str, params: &Dict) {
        let _ = (session, command_type, params);
    }

    /// ChairPlay: a plist body for the command's response, or None for an empty 200.
    fn on_command_response(&self, session: &Arc<AirPlaySession>, command_type: &str, params: &Dict) -> Option<Dict> {
        let _ = (session, command_type, params);
        None
    }

    /// Video in car: a playback message on a remote control session (X-Apple-StreamID).
    fn on_remote_control_message(&self, session: &Arc<AirPlaySession>, stream_id: i64, message: &Dict) {
        let _ = (session, stream_id, message);
    }

    /// Video in car: requestUI "videoplayback:", the iPhone asks the car to show its video player.
    fn on_video_playback_ui_requested(&self, session: &Arc<AirPlaySession>) {
        let _ = session;
    }

    /// False when this listener drops "TRACE " lines: the session then skips building their hex dumps.
    fn wants_trace(&self) -> bool {
        true
    }

    /// The session does not log these lines itself, so the listener is their only log.
    fn on_debug_log(&self, message: &str) {
        let _ = message;
    }
}

const PLIST_CONTENT_TYPE: &str = "application/x-apple-binary-plist";
const PAIRING_CONTENT_TYPE: &str = "application/pairing+tlv8";
const OCTET_CONTENT_TYPE: &str = "application/octet-stream";

pub const STREAM_TYPE_MAIN_SCREEN: i32 = 110;
pub const STREAM_TYPE_ALT_SCREEN: i32 = 111;
pub const STREAM_TYPE_MAIN_AUDIO: i32 = 100;
pub const STREAM_TYPE_ALT_AUDIO: i32 = 101;
pub const STREAM_TYPE_MAIN_HIGH_AUDIO: i32 = 102;
pub const STREAM_TYPE_DATA: i32 = 130;
pub const STREAM_TYPE_MAIN_BUFFERED_AUDIO: i32 = 103;
const BUFFERED_AUDIO_METHODS: [&str; 4] = ["SETRATE", "SETRATEANCHORTIME", "GETANCHOR", "FLUSHBUFFERED"];

const READ_CHUNK_BYTES: usize = 16 * 1024;
const ZOOM_DIRECTION_IN: i32 = 0;
const ZOOM_DIRECTION_OUT: i32 = 1;
const EVENT_READY_POLL_MILLIS: u64 = 25;
const NANOS_PER_MILLISECOND: u64 = 1_000_000;
const KEEP_ALIVE_POLL_MILLIS: u64 = 100;
const KEEP_ALIVE_MAX_FAILURES: u32 = 10;
const MIN_CORNER_MASK_BYTES: usize = 45;
const CORNER_MASK_SEARCH_DEPTH: usize = 6;

/// The session feature the iPhone proposes for main buffered audio.
pub const MAIN_BUFFERED_FEATURE: &str = "mainBuffered";

pub struct IPhoneCornerMaskWireLimit;

impl IPhoneCornerMaskWireLimit {
    pub const MAX_PNG_BYTES: usize = 512 * 1024;
}

struct Pairing {
    setup: PairSetup,
    verify: PairVerify,
}

/// One CarPlay AirPlay control connection: RTSP framing, pairing, auth and info routing, the encrypted
/// event channel for HID input, stream SETUP and TEARDOWN, NTP timing and the keep-alive socket.
pub struct AirPlaySession {
    this: Weak<AirPlaySession>,
    id: SessionId,
    conn: Arc<dyn TcpConn>,
    net: Arc<dyn NetStack>,
    config: AirPlayConfig,
    mfi: Option<Arc<dyn MfiAuthenticator>>,
    listener: Arc<dyn AirPlaySessionListener>,
    media: Arc<dyn AirPlayMediaHandler>,
    rng: Arc<dyn RandomSource>,
    pairing: Mutex<Pairing>,
    device_bt_mac: Mutex<String>,
    active_streams: Mutex<Vec<i32>>,
    cluster_stream: AtomicU32,
    cluster: Mutex<ClusterState>,
    cluster_command: ReentrantMutex<()>,
    main_screen_token: Mutex<Option<u64>>,
    areas_supported: AtomicBool,
    main_frame_rendered: AtomicBool,
    closed: AtomicBool,
    notified: AtomicBool,
    event: ReentrantMutex<RefCell<EventState>>,
    event_server: Mutex<Option<Arc<dyn TcpListen>>>,
    /// The accepted event socket, kept outside the event lock: close() shuts it down to interrupt a writer
    /// that is blocked while holding that lock.
    event_conn: Mutex<Option<Arc<dyn TcpConn>>>,
    first_touch_send_logged: AtomicBool,
    touch_send_failure_logged: AtomicBool,
    touch_slots: Mutex<AirPlayTouchSlots>,
    ntp: NtpClock,
    keep_alive_socket: Mutex<Option<Arc<dyn UdpSock>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    host: String,
    local_address: Option<ScopedAddress>,
    peer_address: Option<ScopedAddress>,
    video_playback_availability: VideoPlaybackAvailability,
}

impl AirPlaySession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn: Box<dyn TcpConn>,
        net: Arc<dyn NetStack>,
        config: AirPlayConfig,
        identity: AirPlayIdentity,
        pairings: Arc<PairingStore>,
        mfi: Option<Arc<dyn MfiAuthenticator>>,
        listener: Arc<dyn AirPlaySessionListener>,
        media: Arc<dyn AirPlayMediaHandler>,
        rng: Arc<dyn RandomSource>,
    ) -> Arc<Self> {
        let conn: Arc<dyn TcpConn> = Arc::from(conn);
        let peer_address = conn.peer_addr().ok().map(scoped);
        let local_address = conn.local_addr().ok().map(scoped);
        Arc::new_cyclic(|this: &Weak<Self>| {
            let sender = this.clone();
            Self {
                this: this.clone(),
                id: SessionId::next(),
                host: peer_address
                    .map(|address| address.address().to_string())
                    .unwrap_or_default(),
                local_address,
                peer_address,
                conn,
                ntp: NtpClock::new(net.clone()),
                net,
                pairing: Mutex::new(Pairing {
                    setup: PairSetup::new(identity.clone(), pairings.clone(), rng.clone()),
                    verify: PairVerify::new(identity, pairings, rng.clone()),
                }),
                cluster: Mutex::new(ClusterState::new(
                    config.cluster.as_ref().and_then(|cluster| cluster.initial_url.clone()),
                )),
                config,
                mfi,
                listener,
                media,
                rng,
                device_bt_mac: Mutex::new(String::new()),
                active_streams: Mutex::new(Vec::new()),
                cluster_stream: AtomicU32::new(0),
                cluster_command: ReentrantMutex::new(()),
                main_screen_token: Mutex::new(None),
                areas_supported: AtomicBool::new(false),
                main_frame_rendered: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                notified: AtomicBool::new(false),
                event: ReentrantMutex::new(RefCell::new(EventState::default())),
                event_server: Mutex::new(None),
                event_conn: Mutex::new(None),
                first_touch_send_logged: AtomicBool::new(false),
                touch_send_failure_logged: AtomicBool::new(false),
                touch_slots: Mutex::new(AirPlayTouchSlots::new(AirPlayHid::TOUCH_CONTACTS)),
                keep_alive_socket: Mutex::new(None),
                threads: Mutex::new(Vec::new()),
                video_playback_availability: VideoPlaybackAvailability::new(move |allowed| {
                    sender.upgrade().is_some_and(|session| {
                        session.send_command(&dict! {
                            "type" => "setVideoPlaybackAllowed",
                            "params" => dict! { "videoPlaybackAllowed" => allowed },
                        })
                    })
                }),
            }
        })
    }

    pub fn start(self: &Arc<Self>) {
        let session = self.clone();
        self.spawn("airplay-control", move || session.run_control());
    }

    pub fn host(&self) -> String {
        self.host.clone()
    }

    pub fn controller_id(&self) -> Option<String> {
        self.pairing.lock().verify.verified_controller_id().map(str::to_owned)
    }

    pub fn has_rendered_main_frame(&self) -> bool {
        self.main_frame_rendered.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire)
    }

    pub fn keyboard_input_enabled(&self) -> bool {
        self.config.keyboard_input
    }

    /// Counts the iPhone's cluster stream setups; 0 while no cluster stream is up.
    pub fn cluster_stream(&self) -> u32 {
        self.cluster_stream.load(Ordering::Acquire)
    }

    /// Stable identity of the usable primary screen; replaced on SETUP, absent after teardown or close.
    pub fn main_screen_session_token(&self) -> Option<u64> {
        if self.closed.load(Ordering::Acquire) {
            None
        } else {
            *self.main_screen_token.lock()
        }
    }

    /// Zooms CarPlay's dashboard map one step, as a car's own zoom controls do. With Apple Maps on a Tang,
    /// zoomDirection 0 zooms in and 1 zooms out.
    pub fn change_map_zoom_level(&self, zoom_in: bool) -> bool {
        self.cluster_stream() > 0
            && self.send_command(&dict! {
                "type" => "changeMapZoomLevel",
                "params" => dict! {
                    "uuid" => AirPlayInfoPlist::ALT_UUID,
                    "zoomDirection" => if zoom_in { ZOOM_DIRECTION_IN } else { ZOOM_DIRECTION_OUT },
                },
            })
    }

    /// Moves CarPlay on the main screen to one of its declared view areas, without reconnecting.
    pub fn initial_region(&self) -> usize { self.config.main.initial_view_area }

    pub fn area_updates(&self) -> bool { self.areas_supported.load(Ordering::Acquire) }

    pub fn display_regions(&self) -> Vec<(i32,i32)> {
        self.config.main.view_areas.iter().flatten().map(|a| (a.width, a.height)).collect()
    }

    pub fn show_view_area(&self, index: usize) -> bool {
        let count = self.config.main.view_areas.as_ref().map_or(1, Vec::len);
        if !self.area_updates() || index >= count { return false; }
        let cmd = AirPlayInfoPlist::view_area_command(index, count);
        let sent = {
            let guard = self.event.lock();
            let sent = self.send_command_locked(&guard, &cmd, "");
            let mut state = guard.borrow_mut();
            let seq = state.cseq;
            state.area_request = (sent == events::EventSend::Sent).then_some((seq, index, None));
            tracing::info!("CarPlay updateViewArea seq={seq} index={index} send={sent:?}");
            sent
        };
        self.finish_event_send(sent)
    }

    pub fn area_request(&self) -> Option<(u32, usize, Option<u16>)> {
        self.event.try_lock()?.borrow().area_request
    }

    /// A message on a video in car remote control session, framed like the iPhone's own: POST /command with
    /// X-Apple-StreamID and {params: {data: bplist(message)}}.
    pub fn send_remote_control_message(&self, stream_id: i64, message: &Dict) -> bool {
        let Ok(data) = bplist::encode(&Value::Dict(message.clone())) else {
            return false;
        };
        let sent = {
            let guard = self.event.lock();
            self.send_command_locked(
                &guard,
                &dict! { "params" => dict! { "data" => data } },
                &format!("X-Apple-StreamID: {stream_id}\r\n"),
            )
        };
        self.finish_event_send(sent)
    }

    /// Video in car: keeps whether video may play now and sends the latest value once SETUP has enabled video
    /// and the event channel is ready. An iPhone without the feature gets no command.
    pub fn set_video_playback_allowed(&self, allowed: bool) -> VideoPlaybackDelivery {
        self.video_playback_availability.set_desired(allowed)
    }

    /// An empty `contacts` releases every finger.
    pub fn send_touch(&self, contacts: &[AirPlayContact]) -> bool {
        let width = f64::from(self.config.main.width_pixels);
        let height = f64::from(self.config.main.height_pixels);
        let scaled: Vec<AirPlayContact> = self
            .touch_slots
            .lock()
            .assign(contacts)
            .into_iter()
            .map(|contact| AirPlayContact {
                x: contact.x * width,
                y: contact.y * height,
                ..contact
            })
            .collect();
        let report = AirPlayHid::touch_report(&scaled);
        let sent = self.send_hid_report(AirPlayHid::TOUCH_HID_UID, report.clone());
        if sent && !self.first_touch_send_logged.swap(true, Ordering::AcqRel) {
            let first = scaled.first();
            tracing::info!(
                "airplay touch report sent contacts={} first=({},{},down={}) report={}",
                scaled.len(),
                first.map_or("null".to_owned(), |contact| format!("{:?}", contact.x)),
                first.map_or("null".to_owned(), |contact| format!("{:?}", contact.y)),
                first.map_or("null".to_owned(), |contact| contact.down.to_string()),
                to_hex_string(&report),
            );
        } else if !sent && !self.touch_send_failure_logged.swap(true, Ordering::AcqRel) {
            tracing::warn!("airplay touch dropped: event channel is not ready");
        }
        sent
    }

    pub fn send_knob(&self, state: &AirPlayKnobState, momentary: bool) {
        self.send_hid_report(AirPlayHid::KNOB_HID_UID, AirPlayHid::knob_report(state));
        if momentary {
            self.send_hid_report(
                AirPlayHid::KNOB_HID_UID,
                AirPlayHid::knob_report(&AirPlayKnobState::default()),
            );
        }
    }

    pub fn send_knob_select(&self, down: bool) -> bool {
        let state = AirPlayKnobState {
            select: down,
            ..AirPlayKnobState::default()
        };
        self.send_hid_report(AirPlayHid::KNOB_HID_UID, AirPlayHid::knob_report(&state))
    }

    pub fn send_media(&self, index: u8) {
        self.send_hid_report(AirPlayHid::MEDIA_HID_UID, AirPlayHid::media_report(i32::from(index)));
        self.send_hid_report(AirPlayHid::MEDIA_HID_UID, AirPlayHid::media_report(0));
    }

    pub fn send_telephony(&self, index: u8) {
        self.send_hid_report(
            AirPlayHid::TELEPHONY_HID_UID,
            AirPlayHid::telephony_report(i32::from(index)),
        );
        self.send_hid_report(AirPlayHid::TELEPHONY_HID_UID, AirPlayHid::telephony_report(0));
    }

    pub fn invoke_siri(&self) {
        self.send_command(&dict! { "type" => "requestSiri", "params" => dict! { "siriAction" => 2 } });
        self.send_command(&dict! { "type" => "requestSiri", "params" => dict! { "siriAction" => 3 } });
    }

    pub fn set_night_mode(&self, night: bool) -> bool {
        let sent = {
            let guard = self.event.lock();
            guard.borrow_mut().pending_night_mode = Some(night);
            self.send_pending_night_mode_locked(&guard)
        };
        self.finish_event_send(sent)
    }

    fn send_hid_report(&self, uid: i32, report: Vec<u8>) -> bool {
        let hex = to_hex_string(&report);
        let sent = self.send_command(&dict! {
            "type" => "hidSendReport",
            "uuid" => format!("{uid:x}"),
            "hidReport" => report,
        });
        tracing::debug!("airplay hid report uuid={uid:x} report={hex} sent={sent}");
        sent
    }

    fn arc(&self) -> Option<Arc<Self>> {
        self.this.upgrade()
    }

    fn spawn(&self, name: &str, body: impl FnOnce() + Send + 'static) {
        match std::thread::Builder::new().name(name.to_owned()).spawn(body) {
            Ok(handle) => {
                let mut threads = self.threads.lock();
                threads.retain(|thread| !thread.is_finished());
                threads.push(handle);
            }
            Err(error) => tracing::error!("airplay thread {name} failed to start: {error}"),
        }
    }

    fn run_control(self: Arc<Self>) {
        match self.conn.set_keepalive(true) {
            Ok(()) => self.debug_log(
                "TCP peer health enabled idle=10s interval=3s count=3 deadline=20000ms; no video-idle timeout",
                true,
            ),
            Err(error) => self.debug_log(&format!("TCP peer health tuning unavailable: {error}"), true),
        }
        let mut cipher: Option<ControlCipher> = None;
        let mut enc_buf = Vec::new();
        let mut accumulated = Vec::new();
        let mut buffer = vec![0u8; READ_CHUNK_BYTES];
        let mut close_reason = "session closed".to_owned();
        'control: while !self.closed.load(Ordering::Acquire) {
            let count = match self.conn.read(&mut buffer) {
                Ok(0) => {
                    close_reason = "peer EOF".to_owned();
                    break;
                }
                Ok(count) => count,
                Err(error) => {
                    close_reason = format!("control I/O failed: {error}");
                    if !self.closed.load(Ordering::Acquire) {
                        tracing::error!("airplay {close_reason}");
                    }
                    break;
                }
            };
            let mut plaintext = buffer[..count].to_vec();
            if let Some(active) = cipher.as_mut() {
                enc_buf.extend_from_slice(&plaintext);
                match active.decrypt(&enc_buf) {
                    Ok(decrypted) => {
                        enc_buf = decrypted.rest;
                        plaintext = decrypted.data;
                    }
                    Err(error) => {
                        close_reason = format!("control decrypt failed: {error}");
                        tracing::error!("airplay {close_reason} encrypted={}", enc_buf.len());
                        break;
                    }
                }
            }
            accumulated.extend_from_slice(&plaintext);
            let parsed = match RtspMessage::parse_messages(&accumulated) {
                Ok(parsed) => parsed,
                Err(error) => {
                    close_reason = format!("control I/O failed: {error}");
                    if !self.closed.load(Ordering::Acquire) {
                        tracing::error!("airplay {close_reason}");
                    }
                    break;
                }
            };
            accumulated = parsed.rest;
            for request in parsed.messages {
                let wire = self.answer(&request);
                let output = match cipher.as_mut() {
                    Some(active) => active.encrypt(&wire),
                    None => wire,
                };
                if let Err(error) = self.conn.write_all(&output) {
                    close_reason = format!("control I/O failed: {error}");
                    if !self.closed.load(Ordering::Acquire) {
                        tracing::error!("airplay {close_reason}");
                    }
                    break 'control;
                }
                if cipher.is_none()
                    && let Some(keys) = self.pairing.lock().verify.control_keys()
                {
                    cipher = Some(ControlCipher::new(keys.read_key.clone(), keys.write_key.clone()));
                    self.debug_log("airplay control encryption enabled", true);
                }
            }
            self.notify_setup_response_sent();
        }
        self.debug_log(
            &format!(
                "airplay control closing reason={close_reason} activeStreams={:?}",
                self.active_streams.lock()
            ),
            true,
        );
        self.close();
    }

    fn answer(self: &Arc<Self>, request: &Request) -> Vec<u8> {
        let cseq = request.headers.get("cseq").unwrap_or("-");
        let path = request.path.to_lowercase();
        let show_in_debug_overlay =
            !path.ends_with("/feedback") && !(request.method == "POST" && path.ends_with("/command"));
        self.debug_log(
            &format!(
                "airplay rx {} {} cseq={cseq} body={}",
                request.method,
                request.path,
                request.body.len()
            ),
            show_in_debug_overlay,
        );
        if show_in_debug_overlay {
            self.debug_log(
                &AirPlayControlDiagnostics::request(&request.method, &request.path, request.body.len()),
                false,
            );
        }
        self.trace(|| {
            format!(
                "airplay control rx headers={} bodyHex={}",
                headers_text(&request.headers),
                to_hex_string(&request.body)
            )
        });
        let response = match catch_unwind(AssertUnwindSafe(|| self.handle(request))) {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                tracing::error!(
                    "airplay handler failed {} {} cseq={cseq}: {error}",
                    request.method,
                    request.path
                );
                status(500)
            }
            Err(_) => {
                tracing::error!("airplay handler failed {} {} cseq={cseq}", request.method, request.path);
                status(500)
            }
        };
        let status_code = response.status.unwrap_or(200);
        self.debug_log(
            &format!(
                "airplay tx status={status_code} cseq={cseq} body={}",
                response.body.len()
            ),
            show_in_debug_overlay,
        );
        if show_in_debug_overlay {
            self.debug_log(
                &format!(
                    "airplay control response status={status_code} contentBytes={}",
                    response.body.len()
                ),
                false,
            );
        }
        let wire = RtspMessage::build_response(request, &response);
        self.trace(|| format!("airplay control tx wireHex={}", to_hex_string(&wire)));
        wire
    }

    fn handle(self: &Arc<Self>, request: &Request) -> Result<Response, AirPlayError> {
        match request.method.as_str() {
            "SETUP" => return self.handle_setup(request),
            "SET_PARAMETER" => {
                if self.config.main.use_iphone_corner_mask
                    && request.body.len() <= IPhoneCornerMaskWireLimit::MAX_PNG_BYTES + 64 * 1024
                    && let Ok(value) = bplist::decode(&request.body)
                    && let Some(mask) = find_iphone_corner_mask(&value)
                {
                    self.notify_corner_mask(mask);
                }
                return Ok(status(200));
            }
            "RECORD" => {
                self.listener.on_session_active(self);
                return Ok(status(200));
            }
            "TEARDOWN" => return Ok(self.handle_teardown(request)),
            _ => {}
        }

        if self.config.buffered_audio_output_enabled() && BUFFERED_AUDIO_METHODS.contains(&request.method.as_str()) {
            let body = if request.body.is_empty() && request.method == "GETANCHOR" {
                Dict::new()
            } else {
                match bplist::decode(&request.body) {
                    Ok(Value::Dict(body)) => body,
                    _ => return Ok(status(400)),
                }
            };
            let response = self
                .media
                .on_buffered_audio_control(&self.session(), &request.method, &body);
            if request.method != "GETANCHOR" {
                self.debug_log(
                    &format!(
                        "airplay {} {} -> {}",
                        request.method,
                        dict_text(&body),
                        response.as_ref().map_or("ok".to_owned(), dict_text)
                    ),
                    true,
                );
            }
            return match response {
                None => Ok(status(200)),
                Some(response) => plist_response(response),
            };
        }

        let path = request.path.to_lowercase();
        if path.ends_with("/pair-setup") {
            let body = self.pairing.lock().setup.handle(&request.body);
            return Ok(content(PAIRING_CONTENT_TYPE, body));
        }
        if path.ends_with("/pair-verify") {
            let body = self.pairing.lock().verify.handle(&request.body);
            return Ok(content(PAIRING_CONTENT_TYPE, body));
        }
        if path.ends_with("/auth-setup") {
            let body = match &self.mfi {
                Some(mfi) => MfiSapAuthSetup::handle(&request.body, mfi.as_ref(), self.rng.as_ref())?,
                None => None,
            };
            return Ok(match body {
                None => status(400),
                Some(body) => content(OCTET_CONTENT_TYPE, body),
            });
        }
        if path.ends_with("/info") {
            return self.handle_info(request);
        }
        if request.method == "POST" && path.ends_with("/command") {
            return self.handle_command(request);
        }
        if request.method == "POST" && path.ends_with("/feedback") {
            return match self.media.on_feedback(&self.session()) {
                None => Ok(status(200)),
                Some(body) => plist_response(body),
            };
        }
        Ok(status(200))
    }

    fn handle_info(&self, request: &Request) -> Result<Response, AirPlayError> {
        let info = AirPlayInfoPlist::build(&self.config);
        if !request.body.is_empty() {
            let request_info = match bplist::decode(&request.body) {
                Ok(value) => value_text(&value),
                Err(_) => format!("<unparseable {} bytes>", request.body.len()),
            };
            self.debug_log(&format!("airplay /info request={request_info}"), true);
        }
        let count = |key: &str| info.get(key).and_then(Value::as_array).map_or(0, <[Value]>::len);
        tracing::info!(
            "airplay /info features={} audioFormats={} audioLatencies={}",
            option_text(info.get("features")),
            count("audioFormats"),
            count("audioLatencies"),
        );
        self.debug_log(
            &format!(
                "airplay /info videoInCar={} videoPlaybackAllowed={}",
                self.config.video_in_car,
                if self.config.video_in_car {
                    VideoInCar::allowed().to_string()
                } else {
                    "not-offered".to_owned()
                }
            ),
            true,
        );
        self.debug_log(
            &format!("airplay /info displays={}", option_text(info.get("displays"))),
            true,
        );
        let fps = info.get("displays").and_then(Value::as_array)
            .and_then(|d| d.first()).and_then(Value::as_dict)
            .and_then(|main| main.get("maxFPS")).and_then(Value::as_u64);
        let reply = plist_response(info)?;
        self.listener.on_main_display_limit(false, fps);
        Ok(reply)
    }

    fn handle_setup(self: &Arc<Self>, request: &Request) -> Result<Response, AirPlayError> {
        let dict = match bplist::decode(&request.body) {
            Ok(Value::Dict(dict)) => dict,
            Ok(_) => return Ok(status(400)),
            Err(error) => {
                tracing::error!("airplay SETUP plist decode failed body={}: {error}", request.body.len());
                return Ok(status(400));
            }
        };
        self.debug_log(&format!("airplay SETUP keys={}", sorted_keys(&dict)), true);
        if let Some(streams) = dict.get("streams").and_then(Value::as_array) {
            let response_streams = self.handle_streams(streams);
            self.debug_log(
                &format!(
                    "airplay SETUP response streams={}",
                    list_text(response_streams.iter().map(value_text))
                ),
                true,
            );
            let body = bplist::encode(&Value::Dict(dict! { "streams" => response_streams }))?;
            self.trace(|| format!("airplay SETUP response bplistHex={}", to_hex_string(&body)));
            return Ok(content(PLIST_CONTENT_TYPE, body));
        }

        let name = string(dict.get("name"));
        let device_id = string(dict.get("deviceID"));
        let wifi_mac = string(dict.get("macAddress")).to_lowercase();
        let model = string(dict.get("model"));
        self.debug_log(
            &AirPlayPeerDiagnostics::summary(
                &model,
                &string(dict.get("osVersion")),
                &string(dict.get("sourceVersion")),
            ),
            true,
        );
        if !device_id.is_empty() {
            *self.device_bt_mac.lock() = device_id.clone();
        }
        if !name.is_empty() || !device_id.is_empty() || !wifi_mac.is_empty() {
            self.listener.on_device_info(
                self,
                &AirPlayDeviceInfo {
                    name,
                    device_id,
                    wifi_mac,
                    model,
                },
            );
        }

        let peer_timing_port = dict
            .get("timingPort")
            .and_then(Value::as_i64)
            .map_or(0, |port| port as i32);
        let mut response = dict! {
            "timingPort" => self.open_timing(peer_timing_port)?,
            "eventPort" => self.open_event()?,
        };
        if matches!(
            dict.get("keepAliveLowPower"),
            Some(Value::Bool(true) | Value::Int(1) | Value::UInt(1))
        ) {
            response.insert("keepAlivePort".into(), Value::from(self.open_keep_alive()?));
        }
        let proposed = dict.get("features").and_then(Value::as_array);
        self.areas_supported.store(proposed.is_some_and(|v| v.iter().any(|x| x.as_str() == Some("viewAreas"))), Ordering::Release);
        let features = setup_enabled_features(&self.config, proposed);
        let video_playback_enabled = features.iter().any(|feature| feature == VideoInCar::FEATURE);
        let video_delivery = self
            .video_playback_availability
            .set_feature_enabled(video_playback_enabled);
        self.debug_log(
            &format!(
                "airplay video playback negotiated={video_playback_enabled} availability={}",
                delivery_text(video_delivery)
            ),
            true,
        );
        response.insert(
            "enabledFeatures".into(),
            Value::Array(features.into_iter().map(Value::String).collect()),
        );
        plist_response(response)
    }

    fn handle_streams(self: &Arc<Self>, streams: &[Value]) -> Vec<Value> {
        let mut result = Vec::new();
        for entry in streams {
            let Some(stream) = entry.as_dict() else {
                continue;
            };
            let Some(stream_type) = stream.get("type").and_then(Value::as_i64).map(|value| value as i32) else {
                continue;
            };
            self.debug_log(
                &format!("airplay SETUP stream type={stream_type} payload={}", dict_text(stream)),
                true,
            );
            match stream_type {
                STREAM_TYPE_MAIN_SCREEN | STREAM_TYPE_ALT_SCREEN => {
                    let port = self.media.on_screen(&self.session(), stream_type, stream);
                    if stream_type == STREAM_TYPE_MAIN_SCREEN && port.is_some() {
                        self.listener.on_main_display_limit(true, stream.get("maxFPS").and_then(Value::as_u64));
                    }
                    self.debug_log(
                        &format!(
                            "airplay screen stream type={stream_type} dataPort={}",
                            port.map_or("rejected".to_owned(), |port| port.to_string())
                        ),
                        true,
                    );
                    if let Some(port) = port {
                        if stream_type == STREAM_TYPE_MAIN_SCREEN
                            && self.config.main.use_iphone_corner_mask
                            && let Some(mask) = find_mask_in_dict(stream, 0)
                        {
                            self.notify_corner_mask(mask);
                        }
                        self.add_active_stream(stream_type);
                        if stream_type == STREAM_TYPE_ALT_SCREEN {
                            self.begin_cluster_content();
                        } else {
                            *self.main_screen_token.lock() = Some(cars_core::token::next());
                        }
                        result.push(Value::Dict(dict! { "type" => stream_type, "dataPort" => port }));
                    }
                }
                STREAM_TYPE_MAIN_AUDIO | STREAM_TYPE_ALT_AUDIO | STREAM_TYPE_MAIN_HIGH_AUDIO => {
                    let response = self.media.on_audio(&self.session(), stream_type, stream);
                    self.debug_log(
                        &format!(
                            "airplay audio stream type={stream_type} accepted={} dataPort={} controlPort={}",
                            response.is_some(),
                            port_text(response.as_ref(), "dataPort"),
                            port_text(response.as_ref(), "controlPort"),
                        ),
                        true,
                    );
                    if let Some(response) = response {
                        self.add_active_stream(stream_type);
                        result.push(Value::Dict(response));
                    }
                }
                STREAM_TYPE_MAIN_BUFFERED_AUDIO => {
                    let response = if self.config.buffered_audio_output_enabled() {
                        self.media.on_buffered_audio(&self.session(), stream)
                    } else {
                        None
                    };
                    self.debug_log(
                        &format!(
                            "airplay buffered audio stream accepted={} dataPort={}",
                            response.is_some(),
                            port_text(response.as_ref(), "dataPort"),
                        ),
                        true,
                    );
                    if let Some(response) = response {
                        self.add_active_stream(stream_type);
                        result.push(Value::Dict(response));
                    }
                }
                STREAM_TYPE_DATA => {
                    let response = self.media.on_data_stream(&self.session(), stream);
                    self.debug_log(
                        &format!(
                            "airplay data stream type={stream_type} accepted={} dataPort={}",
                            response.is_some(),
                            port_text(response.as_ref(), "dataPort"),
                        ),
                        true,
                    );
                    if let Some(response) = response {
                        self.add_active_stream(stream_type);
                        result.push(Value::Dict(response));
                    }
                }
                _ => self.debug_log(&format!("airplay unsupported stream type={stream_type}"), true),
            }
        }
        result
    }

    fn handle_command(self: &Arc<Self>, request: &Request) -> Result<Response, AirPlayError> {
        let body = match bplist::decode(&request.body) {
            Ok(Value::Dict(body)) => body,
            _ => Dict::new(),
        };
        let command_type = string(body.get("type"));
        let params = body.get("params").and_then(Value::as_dict).cloned().unwrap_or_default();
        self.debug_log(
            &format!("airplay command type={command_type} keys={}", sorted_keys(&params)),
            true,
        );
        let stream_id = request
            .headers
            .get("x-apple-streamid")
            .and_then(|value| value.parse::<i64>().ok());
        if let (Some(stream_id), Some(data)) = (stream_id, params.get("data").and_then(Value::as_data)) {
            if let Ok(Value::Dict(message)) = bplist::decode(data) {
                self.listener.on_remote_control_message(self, stream_id, &message);
            }
            return Ok(status(200));
        }
        match command_type.as_str() {
            "duckAudio" => self.media.on_audio_duck(&self.session(), true, &params),
            "unduckAudio" => self.media.on_audio_duck(&self.session(), false, &params),
            _ => {}
        }
        if command_type == "requestUI" && string(params.get("url")) == VideoInCar::UI_URL {
            self.listener.on_video_playback_ui_requested(self);
        } else if command_type == "requestUI" {
            self.listener.on_host_ui_requested(self);
        }
        self.listener.on_command(self, &command_type, &params);
        match self.listener.on_command_response(self, &command_type, &params) {
            None => Ok(status(200)),
            Some(response) => {
                let mut response = plist_response(response)?;
                response.status = Some(200);
                Ok(response)
            }
        }
    }

    fn handle_teardown(self: &Arc<Self>, request: &Request) -> Response {
        let decoded_body = bplist::decode(&request.body).ok();
        let types = teardown_stream_types(decoded_body.as_ref());

        self.debug_log(
            &format!(
                "airplay TEARDOWN types={} activeBefore={:?} body={} bytes payload={}",
                types.as_ref().map_or("all".to_owned(), |types| format!("{types:?}")),
                self.active_streams.lock(),
                request.body.len(),
                option_text(decoded_body.as_ref()),
            ),
            true,
        );
        self.trace(|| {
            format!(
                "airplay TEARDOWN raw{}Hex={}",
                request.body.len(),
                to_hex_string(&request.body)
            )
        });

        if types
            .as_ref()
            .is_none_or(|types| types.contains(&STREAM_TYPE_MAIN_SCREEN))
        {
            *self.main_screen_token.lock() = None;
        }
        if types
            .as_ref()
            .is_none_or(|types| types.contains(&STREAM_TYPE_ALT_SCREEN))
        {
            self.clear_cluster_content();
        }
        let session = self.session();
        match &types {
            None => {
                let streams = self.active_streams.lock().clone();
                for stream_type in streams {
                    self.media.on_teardown(&session, stream_type);
                }
                self.active_streams.lock().clear();
            }
            Some(types) => {
                for &stream_type in types {
                    if self.remove_active_stream(stream_type) {
                        self.media.on_teardown(&session, stream_type);
                    }
                }
            }
        }
        if !self.active_streams.lock().contains(&STREAM_TYPE_ALT_SCREEN) {
            self.clear_cluster_content();
        }
        status(200)
    }

    fn add_active_stream(&self, stream_type: i32) {
        let mut streams = self.active_streams.lock();
        if !streams.contains(&stream_type) {
            streams.push(stream_type);
        }
    }

    fn remove_active_stream(&self, stream_type: i32) -> bool {
        let mut streams = self.active_streams.lock();
        let before = streams.len();
        streams.retain(|existing| *existing != stream_type);
        streams.len() != before
    }

    fn notify_setup_response_sent(&self) {
        if let Some(session) = self.arc() {
            let session: Session = session;
            if catch_unwind(AssertUnwindSafe(|| self.media.on_setup_response_sent(&session))).is_err() {
                tracing::warn!("airplay SETUP response callback failed");
            }
        }
        self.reapply_cluster_content();
    }

    fn notify_corner_mask(self: &Arc<Self>, png: &[u8]) {
        if !(MIN_CORNER_MASK_BYTES..=IPhoneCornerMaskWireLimit::MAX_PNG_BYTES).contains(&png.len()) {
            return;
        }
        let width = u32::try_from(self.config.main.width_pixels).unwrap_or(0);
        self.listener.on_corner_mask(self, png, width);
    }

    fn session(self: &Arc<Self>) -> Session {
        self.clone()
    }

    fn debug_log(&self, message: &str, ui_visible: bool) {
        if !ui_visible {
            tracing::debug!("{message}");
            return;
        }
        if catch_unwind(AssertUnwindSafe(|| self.listener.on_debug_log(message))).is_err() {
            tracing::warn!("debug log callback failed");
        }
    }

    fn trace(&self, message: impl FnOnce() -> String) {
        if !self.listener.wants_trace() {
            return;
        }
        let line = format!("TRACE {}", message());
        if catch_unwind(AssertUnwindSafe(|| self.listener.on_debug_log(&line))).is_err() {
            tracing::warn!("trace log callback failed");
        }
    }

    fn open_timing(&self, peer_port: i32) -> Result<u16, AirPlayError> {
        let port = self.ntp.listen()?;
        if self.closed.load(Ordering::Acquire) {
            self.ntp.close();
            return Err(AirPlayError::Closed("session closed".into()));
        }
        if peer_port > 0
            && let Some(peer) = self.peer_address
        {
            let peer_port = u16::try_from(peer_port)
                .map_err(|_| AirPlayError::InvalidArgument(format!("port out of range:{peer_port}")))?;
            self.ntp.start(peer, peer_port)?;
        }
        Ok(port)
    }

    fn open_keep_alive(&self) -> Result<u16, AirPlayError> {
        let socket: Arc<dyn UdpSock> = Arc::from(
            self.net
                .udp_bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))?,
        );
        let port = socket.local_addr()?.port();
        {
            let mut current = self.keep_alive_socket.lock();
            if self.closed.load(Ordering::Acquire) {
                return Err(AirPlayError::Closed("session closed".into()));
            }
            if current.is_some() {
                return Err(AirPlayError::IllegalState("keep-alive socket is already open".into()));
            }
            *current = Some(socket.clone());
        }
        let session = self.this.clone();
        self.spawn("airplay-keepalive", move || run_keep_alive(&session, socket.as_ref()));
        Ok(port)
    }

    fn teardown(&self) {
        self.video_playback_availability.set_event_ready(false);
        self.video_playback_availability.set_feature_enabled(false);
        self.ntp.close();
        if let Some(socket) = self.keep_alive_socket.lock().take() {
            socket.close();
        }
        if let Some(server) = self.event_server.lock().take() {
            server.close();
        }
        let event_conn = self.event_conn.lock().take();
        if let Some(socket) = event_conn {
            socket.shutdown();
        }
        // A writer blocked on a stalled peer holds the event lock until the shutdown above fails its write; it
        // then sees `closed`, and the event reader clears the state on its way out.
        if let Some(guard) = self.event.try_lock() {
            let mut state = guard.borrow_mut();
            state.cipher = None;
            state.socket = None;
        }
    }

    #[cfg(test)]
    fn threads_finished(&self) -> bool {
        self.threads.lock().iter().all(JoinHandle::is_finished) && self.ntp.threads_finished()
    }
}

/// Drains low-power keep-alives. Persistent receive errors end the loop after a bounded number
/// of retries, with a delay between failures to avoid spinning.
fn run_keep_alive(session: &Weak<AirPlaySession>, socket: &dyn UdpSock) {
    let active = || {
        session
            .upgrade()
            .is_some_and(|session| !session.closed.load(Ordering::Acquire))
    };
    let mut buffer = [0u8; 512];
    let mut failures = 0u32;
    while active() {
        match socket.recv_from(&mut buffer, KEEP_ALIVE_POLL_MILLIS) {
            Ok(_) => failures = 0,
            Err(error) => {
                if !active() {
                    return;
                }
                failures += 1;
                if failures >= KEEP_ALIVE_MAX_FAILURES {
                    tracing::warn!("airplay keep-alive receive stopped after {failures} failures: {error}");
                    return;
                }
                std::thread::sleep(Duration::from_millis(KEEP_ALIVE_POLL_MILLIS));
            }
        }
    }
}

impl SessionHandle for AirPlaySession {
    fn id(&self) -> SessionId {
        self.id
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        *self.main_screen_token.lock() = None;
        self.clear_cluster_content();
        self.conn.shutdown();
        let session = self.arc();
        if let Some(session) = &session {
            let handle: Session = session.clone();
            if catch_unwind(AssertUnwindSafe(|| self.media.on_session_closed(&handle))).is_err() {
                tracing::warn!("airplay media stream teardown failed");
            }
        }
        self.teardown();
        if let Some(session) = &session
            && !self.notified.swap(true, Ordering::AcqRel)
        {
            self.listener.on_session_ended(session);
        }
    }

    fn net(&self) -> Arc<dyn NetStack> {
        self.net.clone()
    }

    fn remote_address(&self) -> Option<IpAddr> {
        self.peer_address.map(|address| address.address())
    }

    fn remote_scoped_address(&self) -> Option<ScopedAddress> {
        self.peer_address
    }

    fn local_address(&self) -> Option<IpAddr> {
        self.local_address.map(|address| address.address())
    }

    fn local_scoped_address(&self) -> Option<ScopedAddress> {
        self.local_address
    }

    fn shared_secret(&self) -> Option<Vec<u8>> {
        self.pairing.lock().verify.shared().map(|shared| shared.to_vec())
    }

    fn video_in_car(&self) -> bool {
        self.config.video_in_car
    }

    fn synced_ntp(&self) -> u64 {
        self.ntp.synced_ntp()
    }

    fn send_command(&self, command: &Dict) -> bool {
        let sent = {
            let guard = self.event.lock();
            self.send_command_locked(&guard, command, "")
        };
        self.finish_event_send(sent)
    }

    fn send_iap_message(&self, data: &[u8], timeout_millis: u64) -> bool {
        let command = dict! {
            "type" => "iAPSendMessage",
            "params" => dict! { "data" => data },
        };
        if timeout_millis == 0 {
            return self.send_command(&command);
        }
        let deadline = nano_time().saturating_add(timeout_millis.saturating_mul(NANOS_PER_MILLISECOND));
        loop {
            let sent = {
                let guard = self.event.lock();
                let ready = {
                    let state = guard.borrow();
                    state.socket.is_some() && state.cipher.is_some()
                };
                ready.then(|| self.send_command_locked(&guard, &command, ""))
            };
            if let Some(sent) = sent {
                return self.finish_event_send(sent);
            }
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            let remaining = deadline.saturating_sub(nano_time());
            if remaining == 0 {
                return false;
            }
            let sleep_millis = EVENT_READY_POLL_MILLIS
                .min(remaining.div_ceil(NANOS_PER_MILLISECOND))
                .max(1);
            std::thread::sleep(Duration::from_millis(sleep_millis));
        }
    }

    fn video_frame_rendered(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        self.main_frame_rendered.store(true, Ordering::Release);
        if let Some(session) = self.arc() {
            self.listener.on_video_frame_rendered(&session);
        }
    }

    fn log_debug(&self, message: &str) {
        self.debug_log(message, true);
    }

    fn log_trace(&self, message: &str) {
        self.trace(|| message.to_owned());
    }
}

/// The mask may arrive inside the screen stream SETUP entry or in a runtime parameter plist.
pub fn find_iphone_corner_mask(value: &Value) -> Option<&[u8]> {
    find_mask(value, 0)
}

fn find_mask(value: &Value, depth: usize) -> Option<&[u8]> {
    if depth > CORNER_MASK_SEARCH_DEPTH {
        return None;
    }
    match value {
        Value::Dict(dict) => find_mask_in_dict(dict, depth),
        Value::Array(items) => items.iter().find_map(|item| find_mask(item, depth + 1)),
        _ => None,
    }
}

fn find_mask_in_dict(dict: &Dict, depth: usize) -> Option<&[u8]> {
    if depth > CORNER_MASK_SEARCH_DEPTH {
        return None;
    }
    if let Some(candidate) = dict.get("topLeftCornerMask").and_then(Value::as_data) {
        return Some(candidate);
    }
    dict.values().find_map(|item| find_mask(item, depth + 1))
}

/// The features SETUP enables; video in car only when configured and the iPhone proposed it.
pub fn setup_enabled_features(config: &AirPlayConfig, proposed: Option<&[Value]>) -> Vec<String> {
    let proposes = |feature: &str| {
        proposed
            .unwrap_or_default()
            .iter()
            .any(|item| item.as_str() == Some(feature))
    };
    let mut features = Vec::new();
    if config.hevc {
        features.push("hevc".to_owned());
    }
    features.push("iAPChannel".to_owned());
    features.push("viewAreas".to_owned());
    if config.cluster.is_some() {
        features.push("altScreen".to_owned());
    }
    if config.main.use_iphone_corner_mask && proposes("cornerMasks") {
        features.push("cornerMasks".to_owned());
    }
    if config.video_in_car && proposes(VideoInCar::FEATURE) {
        features.push(VideoInCar::FEATURE.to_owned());
    }
    if config.buffered_audio_output_enabled() && proposes(MAIN_BUFFERED_FEATURE) {
        features.push(MAIN_BUFFERED_FEATURE.to_owned());
    }
    features
}

/// The stream types a TEARDOWN body closes, or None when it names none (the whole session). Several type-130
/// streams can be open, the iAP tunnel (streamID 1) and video in car's data streams; tearing down one of the
/// latter must not close the iAP tunnel.
pub fn teardown_stream_types(body: Option<&Value>) -> Option<Vec<i32>> {
    let entries: Vec<(i32, Option<i64>)> = body
        .and_then(|body| body.get("streams"))
        .and_then(Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            let stream = entry.as_dict()?;
            let stream_type = stream.get("type").and_then(Value::as_i64)? as i32;
            Some((stream_type, stream.get("streamID").and_then(Value::as_i64)))
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    Some(
        entries
            .into_iter()
            .filter(|(stream_type, stream_id)| {
                !(*stream_type == STREAM_TYPE_DATA && stream_id.is_some_and(|stream_id| stream_id != 1))
            })
            .map(|(stream_type, _)| stream_type)
            .collect(),
    )
}

fn scoped(address: SocketAddr) -> ScopedAddress {
    match address {
        SocketAddr::V4(v4) => ScopedAddress::unscoped(IpAddr::V4(*v4.ip())),
        SocketAddr::V6(v6) => ScopedAddress::new(IpAddr::V6(*v6.ip()), v6.scope_id()),
    }
}

fn status(code: i32) -> Response {
    Response {
        status: Some(code),
        ..Response::default()
    }
}

fn content(content_type: &str, body: Vec<u8>) -> Response {
    Response {
        headers: HeaderMap::from([("Content-Type", content_type)]),
        body,
        ..Response::default()
    }
}

fn plist_response(body: Dict) -> Result<Response, AirPlayError> {
    Ok(content(PLIST_CONTENT_TYPE, bplist::encode(&Value::Dict(body))?))
}

fn string(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn port_text(response: Option<&Dict>, key: &str) -> String {
    response
        .and_then(|response| response.get(key))
        .map_or("none".to_owned(), value_text)
}

fn delivery_text(delivery: VideoPlaybackDelivery) -> &'static str {
    match delivery {
        VideoPlaybackDelivery::Sent => "SENT",
        VideoPlaybackDelivery::Queued => "QUEUED",
        VideoPlaybackDelivery::Unchanged => "UNCHANGED",
    }
}

fn headers_text(headers: &HeaderMap) -> String {
    let entries: Vec<String> = headers.iter().map(|(name, value)| format!("{name}={value}")).collect();
    format!("{{{}}}", entries.join(", "))
}

fn sorted_keys(dict: &Dict) -> String {
    let mut keys: Vec<&str> = dict.keys().map(String::as_str).collect();
    keys.sort_unstable();
    list_text(keys.into_iter().map(str::to_owned))
}

fn list_text(items: impl Iterator<Item = String>) -> String {
    format!("[{}]", items.collect::<Vec<_>>().join(", "))
}

fn option_text(value: Option<&Value>) -> String {
    value.map_or("null".to_owned(), value_text)
}

fn dict_text(dict: &Dict) -> String {
    let entries: Vec<String> = dict
        .iter()
        .map(|(key, value)| format!("{key}={}", value_text(value)))
        .collect();
    format!("{{{}}}", entries.join(", "))
}

/// Kotlin's toString of a decoded plist, except that data shows only its length, never its bytes.
fn value_text(value: &Value) -> String {
    match value {
        Value::Bool(value) => value.to_string(),
        Value::Int(value) => value.to_string(),
        Value::UInt(value) => value.to_string(),
        Value::Real(value) | Value::Date(value) => format!("{value:?}"),
        Value::Data(data) => format!("<{} bytes>", data.len()),
        Value::String(text) => text.clone(),
        Value::Array(items) => list_text(items.iter().map(value_text)),
        Value::Dict(dict) => dict_text(dict),
    }
}
