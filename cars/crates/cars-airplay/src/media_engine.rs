// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlayMediaEngine.kt).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use cars_core::net::ScopedAddress;
use cars_core::time::{nano_time, system_nano_clock};
use cars_core::{Closeable, Diag, DuplexStream};
use cars_crypto::hkdf_sha512;
use cars_plist::{Dict, Value};
use parking_lot::{Mutex, ReentrantMutex, RwLock};

use crate::audio_stream::{AudioStream, AudioStreamCodec, AudioStreamListener};
use crate::buffered_audio::BufferedAudioStream;
use crate::feedback_position::FeedbackPositionMonitor;
use crate::iap_tunnel::{IapTunnel, Listener as IapTunnelListener};
use crate::iap_tunnel_stream::AirPlayIapTunnelStream;
use crate::info_plist::AirPlayInfoPlist;
use crate::microphone::MicrophoneStart;
use crate::rtp_clock_probe::RtpClockProbe;
use crate::screen_stream::{ScreenStream, ScreenStreamListener};
use crate::video_in_car::VideoInCar;
use crate::video_settings_channel::VideoSettingsChannel;
use crate::{
    AirPlayError, AirPlayMediaHandler, AudioCodecKind, AudioFormat, AudioStreamId, IapTunnelHandler, MediaSink,
    MicrophoneConfig, MicrophoneUplink, Session, SessionHandle, SessionId, VideoCodec,
};

const STREAM_TYPE_MAIN_SCREEN: i32 = 110;
const STREAM_TYPE_ALT_SCREEN: i32 = 111;
const STREAM_TYPE_MAIN_AUDIO: i32 = 100;
const STREAM_TYPE_DATA: i32 = 130;
const DATASTREAM_OUTPUT_KEY: &str = "DataStream-Output-Encryption-Key";
const DATASTREAM_INPUT_KEY: &str = "DataStream-Input-Encryption-Key";
const IAP_DATASTREAM_UUID: &str = "E9459FD0-BCAD-4C45-820F-1E72447EF2F2";
const VIDEO_SETTINGS_STREAM_ID: i64 = 2;
const FIRST_REMOTE_CONTROL_STREAM_ID: i64 = 3;
const OPUS_24K: u64 = 0x2000_0000;
const OPUS_48K: u64 = 0x4000_0000;

/// Delivers a screen stream's data to the sink only while `is_current`: a replaced stream's thread may still
/// be delivering when its successor starts. The check runs before each delivery, so a callback already past
/// it can still hand over one item; the successor's configuration and keyframe follow it.
pub(crate) struct CurrentScreenListener<F> {
    stream_type: i32,
    sink: Arc<dyn MediaSink>,
    is_current: F,
}

pub(crate) fn current_screen_listener<F>(
    stream_type: i32,
    sink: Arc<dyn MediaSink>,
    is_current: F,
) -> CurrentScreenListener<F>
where
    F: Fn() -> bool + Send + Sync,
{
    CurrentScreenListener {
        stream_type,
        sink,
        is_current,
    }
}

impl<F> ScreenStreamListener for CurrentScreenListener<F>
where
    F: Fn() -> bool + Send + Sync,
{
    fn on_codec(&self, codec: VideoCodec) {
        if (self.is_current)() {
            self.sink.on_video_codec(self.stream_type, codec);
        }
    }

    fn on_view_area(&self, area: Option<[u16; 6]>) {
        if (self.is_current)() {
            self.sink.on_video_view_area(self.stream_type, area);
        }
    }

    fn on_config(&self, codec_data: &[u8]) {
        if (self.is_current)() {
            self.sink.on_video_config(self.stream_type, codec_data);
        }
    }

    fn on_frame(&self, nalu_bytes: Vec<u8>, sender_nanos: u64, arrival_nanos: u64) {
        if (self.is_current)() {
            self.sink
                .on_video_frame(self.stream_type, nalu_bytes, sender_nanos, arrival_nanos);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct StreamKey {
    session: SessionId,
    stream_type: i32,
    audio_type: String,
}

impl StreamKey {
    fn new(session: SessionId, stream_type: i32, audio_type: &str) -> Self {
        Self {
            session,
            stream_type,
            audio_type: audio_type.to_owned(),
        }
    }
}

/// A registered stream; `token` stands in for the Kotlin object identity of the stream.
struct Registered {
    token: u64,
    stream: Arc<dyn Closeable>,
}

struct AudioMeta {
    stream_type: i32,
    format: AudioFormat,
    connection_id: Option<Value>,
    playout_latency_ms: i32,
    started: Mutex<Option<(u32, u64)>>,
    position: FeedbackPositionMonitor,
}

struct PendingIapTunnel {
    stream: Arc<AirPlayIapTunnelStream>,
    handler: IapTunnelHandler,
}

struct BufferedStream {
    token: u64,
    stream: Arc<BufferedAudioStream>,
    connection_id: Option<Value>,
}

struct BufferedTransition {
    id: u64,
    session: SessionId,
    candidate: Option<Arc<BufferedStream>>,
    cancelled: bool,
    retiring: Option<Arc<BufferedStream>>,
}

impl BufferedTransition {
    fn new(session: SessionId, candidate: Option<Arc<BufferedStream>>) -> Self {
        Self {
            id: cars_core::token::next(),
            session,
            candidate,
            cancelled: false,
            retiring: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Owner {
    session: SessionId,
    token: u64,
}

struct OwnedMicrophone {
    session: SessionId,
    config: Arc<MicrophoneConfig>,
    uplink: MicrophoneUplink,
}

/// Which session's stream drives each sink resource. The sink keys screens by stream type and audio and
/// microphones by AudioStreamId, so streams of two control sessions can name the same resource; only the
/// owner's teardown, close or data reaches the sink. Type 103 is owned by BufferedOwnership instead.
#[derive(Default)]
struct SinkOwners {
    screens: HashMap<i32, Owner>,
    audio: HashMap<AudioStreamId, Owner>,
    microphones: HashMap<AudioStreamId, OwnedMicrophone>,
    ducking: Option<SessionId>,
}

impl SinkOwners {
    /// True when `session` may report the screen inactive: it owned it, or nobody does.
    fn release_screen(&mut self, stream_type: i32, session: SessionId) -> bool {
        match self.screens.get(&stream_type) {
            Some(owner) if owner.session != session => false,
            Some(_) => {
                self.screens.remove(&stream_type);
                true
            }
            None => true,
        }
    }

    /// True when `session` may report the audio stopped: it owned it, or nobody does.
    fn release_audio(&mut self, id: &AudioStreamId, session: SessionId) -> bool {
        match self.audio.get(id) {
            Some(owner) if owner.session != session => false,
            Some(_) => {
                self.audio.remove(id);
                true
            }
            None => true,
        }
    }

    fn release_microphone(&mut self, id: &AudioStreamId, session: SessionId) -> bool {
        if self.microphones.get(id).is_some_and(|owned| owned.session == session) {
            self.microphones.remove(id);
            true
        } else {
            false
        }
    }

    fn owns_microphone(&self, id: &AudioStreamId, session: SessionId, config: &Arc<MicrophoneConfig>) -> bool {
        self.owned_microphone(id, session, config).is_some()
    }

    fn owned_microphone(
        &self,
        id: &AudioStreamId,
        session: SessionId,
        config: &Arc<MicrophoneConfig>,
    ) -> Option<&OwnedMicrophone> {
        self.microphones
            .get(id)
            .filter(|owned| owned.session == session && Arc::ptr_eq(&owned.config, config))
    }
}

type SinkCall = Box<dyn FnOnce(&dyn MediaSink) + Send>;

/// Sink control callbacks in the order the engine decided them under its locks, delivered after those
/// locks are released. `turn` guards no state: it orders deliveries across threads and is reentrant, so a
/// sink callback that reenters the engine delivers its own calls inline. A sink callback must not wait for
/// another thread that calls into the engine.
#[derive(Default)]
struct SinkCalls {
    queue: Mutex<VecDeque<SinkCall>>,
    turn: ReentrantMutex<()>,
}

impl SinkCalls {
    fn push(&self, call: impl FnOnce(&dyn MediaSink) + Send + 'static) {
        self.queue.lock().push_back(Box::new(call));
    }

    /// Returns once every call queued before it has been delivered, unless this thread is already
    /// delivering.
    fn deliver(&self, sink: &dyn MediaSink) {
        loop {
            {
                let _turn = self.turn.lock();
                self.run(sink);
            }
            if self.queue.lock().is_empty() {
                return;
            }
        }
    }

    /// For stream threads, which never wait: a busy deliverer rechecks the queue after its turn ends.
    fn try_deliver(&self, sink: &dyn MediaSink) {
        while !self.queue.lock().is_empty() {
            let Some(_turn) = self.turn.try_lock() else {
                return;
            };
            self.run(sink);
        }
    }

    fn run(&self, sink: &dyn MediaSink) {
        loop {
            let next = self.queue.lock().pop_front();
            let Some(call) = next else {
                return;
            };
            call(sink);
        }
    }
}

/// The sink has one type-103 renderer, even while old control sessions remain connected.
/// Never hold this lock when closing or controlling a stream: sink callbacks can reenter the engine.
#[derive(Default)]
struct BufferedOwnership {
    owner: Option<SessionId>,
    transition: Option<BufferedTransition>,
    retired: HashSet<SessionId>,
    streams: HashMap<SessionId, Arc<BufferedStream>>,
}

impl BufferedOwnership {
    fn transition_is(&self, id: u64) -> bool {
        self.transition.as_ref().is_some_and(|transition| transition.id == id)
    }
}

/// The AirPlayMediaHandler that binds the screen, audio and iAP2 DataStream ports, decrypts their payloads
/// and hands media to a MediaSink. Telephony and speech streams can also return a microphone uplink.
pub struct CarPlayMediaEngine {
    me: Weak<Self>,
    sink: Arc<dyn MediaSink>,
    microphone_enabled: bool,
    streams: Mutex<HashMap<StreamKey, Registered>>,
    audio_meta: Mutex<HashMap<StreamKey, Arc<AudioMeta>>>,
    /// Never invoke the sink while holding this lock; queue the call on `sink_calls` instead.
    owners: Mutex<SinkOwners>,
    sink_calls: SinkCalls,
    pending_iap_tunnels: Mutex<HashMap<SessionId, PendingIapTunnel>>,
    video_settings_channels: Mutex<HashMap<SessionId, Arc<VideoSettingsChannel>>>,
    buffered: Mutex<BufferedOwnership>,
    next_remote_control_stream_id: AtomicI64,
    iap_tunnel_handler: RwLock<Option<IapTunnelHandler>>,
    #[cfg(test)]
    screen_listeners: Mutex<HashMap<StreamKey, Arc<dyn ScreenStreamListener>>>,
}

impl CarPlayMediaEngine {
    pub fn new(sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            sink,
            microphone_enabled,
            streams: Mutex::new(HashMap::new()),
            audio_meta: Mutex::new(HashMap::new()),
            owners: Mutex::new(SinkOwners::default()),
            sink_calls: SinkCalls::default(),
            pending_iap_tunnels: Mutex::new(HashMap::new()),
            video_settings_channels: Mutex::new(HashMap::new()),
            buffered: Mutex::new(BufferedOwnership::default()),
            next_remote_control_stream_id: AtomicI64::new(FIRST_REMOTE_CONTROL_STREAM_ID),
            iap_tunnel_handler: RwLock::new(None),
            #[cfg(test)]
            screen_listeners: Mutex::new(HashMap::new()),
        })
    }

    /// Calls and Siri always record. App audio ("default", e.g. a WhatsApp voice note) also carries guidance
    /// prompts, so it records only when the iPhone asks for input: an explicit `input` flag, or, without one,
    /// the uplink port the iPhone sends for a recording stream.
    pub fn wants_microphone(audio_type: &str, stream: &Dict) -> bool {
        match audio_type {
            "telephony" | "speechrecognition" => true,
            "default" | "compatibility" => match stream.get("input") {
                Some(Value::Bool(input)) => *input,
                Some(input @ (Value::Int(_) | Value::UInt(_) | Value::Real(_))) => {
                    input.as_i64().is_some_and(|value| value as i32 != 0)
                }
                _ => plist_i32(stream, "dataPort").is_some_and(|port| (1..=65535).contains(&port)),
            },
            _ => false,
        }
    }

    fn deliver(&self) {
        self.sink_calls.deliver(self.sink.as_ref());
    }

    fn try_deliver(&self) {
        self.sink_calls.try_deliver(self.sink.as_ref());
    }

    /// Callers hold the owners lock, so the stop is ordered with the ownership change that caused it.
    fn queue_audio_stop(&self, id: AudioStreamId, microphone: bool, audio: bool) {
        if microphone || audio {
            self.sink_calls.push(move |sink| {
                if microphone {
                    sink.on_microphone_stopped(&id);
                }
                if audio {
                    sink.on_audio_stopped(&id);
                }
            });
        }
    }

    fn owns_screen(&self, stream_type: i32, owner: Owner) -> bool {
        self.owners.lock().screens.get(&stream_type) == Some(&owner)
    }

    fn owns_audio(&self, id: &AudioStreamId, owner: Owner) -> bool {
        self.owners.lock().audio.get(id) == Some(&owner)
    }

    fn start_microphone(&self, id: &AudioStreamId, session: SessionId, config: &Arc<MicrophoneConfig>) {
        {
            // Queued under the lock TEARDOWN holds while it releases the microphone and queues its stop,
            // so a start is never delivered after that stop.
            let owners = self.owners.lock();
            let Some(owned) = owners.owned_microphone(id, session, config) else {
                return;
            };
            let (id, config, uplink) = (id.clone(), Arc::clone(config), owned.uplink.clone());
            self.sink_calls
                .push(move |sink| sink.on_microphone_started(&id, &config, &uplink));
        }
        self.try_deliver();
    }

    /// Queues the stream's start once, and `rtp` behind it, under the owners lock that TEARDOWN, session close and
    /// a replacing SETUP hold while they release the renderer and queue its stop: the stop is then delivered after
    /// this start, never before it. Nothing is queued once `listener` no longer drives the renderer.
    fn queue_audio(&self, listener: &EngineAudioListener, first_sample: Option<u32>, rtp: Option<(&[u8], u32)>) {
        {
            let owners = self.owners.lock();
            if owners.audio.get(&listener.id) != Some(&listener.owner) {
                return;
            }
            let delivery = &listener.delivery;
            if !delivery.start_queued.load(Ordering::SeqCst) {
                let Some(first_sample) = first_sample else {
                    return;
                };
                delivery.start_queued.store(true, Ordering::SeqCst);
                let (id, format) = (listener.id.clone(), listener.format.clone());
                self.push_audio(delivery, move |sink| {
                    sink.on_audio_started(&id, &format, first_sample);
                });
            }
            if let Some((rtp, sample)) = rtp {
                let (id, format, rtp) = (listener.id.clone(), listener.format.clone(), rtp.to_vec());
                self.push_audio(delivery, move |sink| sink.on_audio_rtp(&id, &format, &rtp, sample));
            }
        }
        self.try_deliver();
    }

    fn push_audio(&self, delivery: &Arc<AudioDelivery>, call: impl FnOnce(&dyn MediaSink) + Send + 'static) {
        delivery.pending.fetch_add(1, Ordering::SeqCst);
        let delivery = Arc::clone(delivery);
        self.sink_calls.push(move |sink| {
            call(sink);
            delivery.pending.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn register(&self, key: StreamKey, token: u64, stream: Arc<dyn Closeable>) -> Option<Registered> {
        self.streams.lock().insert(key, Registered { token, stream })
    }

    fn remove_stream(&self, key: &StreamKey) -> Option<Registered> {
        self.streams.lock().remove(key)
    }

    fn remove_stream_if(&self, key: &StreamKey, token: u64) -> Option<Registered> {
        let mut streams = self.streams.lock();
        if streams.get(key).is_some_and(|registered| registered.token == token) {
            streams.remove(key)
        } else {
            None
        }
    }

    fn session_stream_keys(&self, session: SessionId, matches: impl Fn(i32) -> bool) -> Vec<StreamKey> {
        self.streams
            .lock()
            .keys()
            .filter(|key| key.session == session && matches(key.stream_type))
            .cloned()
            .collect()
    }

    fn screen_diagnostic_handler(&self, session: &Session, stream_type: i32, owner: Owner) -> Diag {
        let engine = self.me.clone();
        let session = Arc::downgrade(session);
        Arc::new(move |message: &str| {
            let Some(session) = session.upgrade() else {
                return;
            };
            if stream_type == STREAM_TYPE_MAIN_SCREEN
                && engine
                    .upgrade()
                    .is_some_and(|engine| engine.owns_screen(stream_type, owner))
                && message == "first frame rendered"
            {
                session.video_frame_rendered();
            }
            session.log_debug(&format!("Video: {message}"));
        })
    }

    fn screen_recovery_handler(
        &self,
        session: &Session,
        stream_type: i32,
        owner: Owner,
    ) -> Arc<dyn Fn() + Send + Sync> {
        let engine = self.me.clone();
        let session = Arc::downgrade(session);
        Arc::new(move || {
            let Some(session) = session.upgrade() else {
                return;
            };
            if !engine
                .upgrade()
                .is_some_and(|engine| engine.owns_screen(stream_type, owner))
            {
                return;
            }
            let mut command = Dict::new();
            command.insert("type".to_owned(), Value::from("forceKeyFrame"));
            // The cluster asks for a keyframe of its own screen; the plain command is the main screen's.
            if stream_type == STREAM_TYPE_ALT_SCREEN {
                let mut params = Dict::new();
                params.insert("uuid".to_owned(), Value::from(AirPlayInfoPlist::ALT_UUID));
                command.insert("params".to_owned(), Value::Dict(params));
            }
            let sent = session.send_command(&command);
            session.log_debug(&format!("Video recovery: requested keyframe sent={sent}"));
        })
    }

    fn microphone_config(
        &self,
        session: &Session,
        stream_type: i32,
        stream: &Dict,
        format: &AudioFormat,
    ) -> Option<(MicrophoneConfig, MicrophoneUplink)> {
        if !self.microphone_enabled || stream_type != STREAM_TYPE_MAIN_AUDIO {
            return None;
        }
        if !Self::wants_microphone(&format.audio_type, stream) {
            return None;
        }
        let port = plist_i32(stream, "dataPort")?;
        if !(1..=65535).contains(&port) {
            return None;
        }
        let port = u16::try_from(port).ok()?;
        let peer = session.remote_scoped_address()?;
        let key = data_stream_key(session, stream, DATASTREAM_INPUT_KEY)?;
        let format_bits = format_bits(stream);
        let frames_per_packet = plist_i32(stream, "framesPerPacket").unwrap_or(0);
        let frame_millis = if format.codec == AudioCodecKind::Opus {
            20
        } else if frames_per_packet > 0 {
            let millis = (f64::from(frames_per_packet) * 1000.0 / f64::from(format.sample_rate)).round() as i64;
            millis.clamp(5, 60) as u32
        } else {
            MicrophoneConfig::pcm_frame_millis(format.sample_rate, format.channels)
        };
        let opus_bitrate = if format_bits & OPUS_48K != 0 {
            96_000
        } else if format_bits & OPUS_24K != 0 {
            64_000
        } else {
            48_000
        };
        let config = MicrophoneConfig {
            audio_type: format.audio_type.clone(),
            sample_rate: format.sample_rate,
            channels: format.channels,
            payload_type: stream_type,
            frame_millis,
            key,
            codec: format.codec,
            bitrate: (format.codec == AudioCodecKind::Opus).then_some(opus_bitrate),
            opus_clock_rate: MicrophoneConfig::opus_clock_rate(format_bits),
        };
        Some((config, MicrophoneUplink::new(session.net(), peer, port)))
    }

    fn schedule_silent_microphone_start(
        &self,
        session: &Session,
        start: &Arc<MicrophoneStart>,
        id: AudioStreamId,
        microphone: Arc<MicrophoneConfig>,
    ) {
        let engine = self.me.clone();
        let session_id = session.id();
        let session = Arc::downgrade(session);
        start.schedule_silent_start(MicrophoneStart::SILENT_START_MILLIS, move |start_now| {
            let Some(engine) = engine.upgrade() else {
                return;
            };
            // The start itself rechecks ownership under the owners lock; this check only keeps the log honest.
            let owned = engine.owners.lock().owns_microphone(&id, session_id, &microphone);
            if owned
                && start_now()
                && let Some(session) = session.upgrade()
            {
                session.log_debug(&format!(
                    "Audio: microphone started without downlink audio type={} audioType={} afterMs={}",
                    id.stream_type,
                    id.audio_type,
                    MicrophoneStart::SILENT_START_MILLIS
                ));
            }
        });
    }

    fn data_stream(&self, session: &Session, uuid: &str, stream: &Dict) -> Option<Dict> {
        let shared = session.shared_secret()?;
        let seed = unsigned_plist_decimal(stream.get("seed"))?;
        let peer = session.remote_address()?;
        session.log_debug(&format!(
            "AirPlay iAP SETUP uuid={uuid} seed={seed} streamConnectionID={}",
            unsigned_plist_decimal(stream.get("streamConnectionID")).unwrap_or_else(|| "none".to_owned())
        ));
        let key = hkdf_sha512(
            &shared,
            format!("DataStream-Salt{seed}").as_bytes(),
            DATASTREAM_OUTPUT_KEY.as_bytes(),
            32,
        );
        let bind_address = session
            .local_scoped_address()
            .unwrap_or(ScopedAddress::unscoped(match peer {
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            }));
        let tunnel = IapTunnel::with_bind_address(key, peer, bind_address, session.net());
        let handler = self.iap_tunnel_handler.read().clone();
        let (port, registered): (u16, Arc<dyn Closeable>) = match handler {
            Some(handler) => {
                let stream = Arc::new(AirPlayIapTunnelStream::new(session, tunnel));
                let port = match stream.listen() {
                    Ok(port) => port,
                    Err(error) => {
                        tracing::warn!("iAP tunnel listen failed: {error}");
                        stream.close();
                        return None;
                    }
                };
                session.log_debug(&format!(
                    "AirPlay iAP tunnel listening address={} port={port}",
                    session
                        .local_scoped_address()
                        .map_or_else(|| "wildcard".to_owned(), |address| address.to_string())
                ));
                self.replace_pending_iap_tunnel(
                    session.id(),
                    PendingIapTunnel {
                        stream: Arc::clone(&stream),
                        handler,
                    },
                );
                (port, stream)
            }
            None => {
                let listener = Arc::new(DirectIapListener {
                    sink: Arc::clone(&self.sink),
                    session: Arc::downgrade(session),
                });
                let tunnel = Arc::new(tunnel);
                match tunnel.listen(listener) {
                    Ok(port) => (port, tunnel),
                    Err(error) => {
                        tracing::warn!("iAP tunnel listen failed: {error}");
                        tunnel.close();
                        return None;
                    }
                }
            }
        };
        let replaced = self.register(
            StreamKey::new(session.id(), STREAM_TYPE_DATA, ""),
            cars_core::token::next(),
            registered,
        );
        drop(replaced);
        let mut response = Dict::new();
        response.insert("type".to_owned(), Value::Int(i64::from(STREAM_TYPE_DATA)));
        response.insert("streamID".to_owned(), Value::Int(1));
        response.insert("dataPort".to_owned(), Value::Int(i64::from(port)));
        if let Some(connection_id) = stream.get("streamConnectionID") {
            response.insert(
                "streamConnectionID".to_owned(),
                Value::unsigned_integer(Some(connection_id)),
            );
        }
        Some(response)
    }

    /// Video in car: the settings channel gets its own encrypted socket; the remote control sessions that
    /// carry playback have none (controlType 1), their messages arrive as commands with X-Apple-StreamID.
    fn video_data_stream(&self, session: &Session, uuid: &str, stream: &Dict) -> Option<Dict> {
        if VideoInCar::REMOTE_CONTROL_UUIDS.contains(&uuid) && plist_i32(stream, "controlType") == Some(1) {
            let stream_id = self.next_remote_control_stream_id.fetch_add(1, Ordering::AcqRel);
            session.log_trace(&format!(
                "video remote-control stream accepted uuid={uuid} streamID={stream_id}"
            ));
            let mut response = Dict::new();
            response.insert("type".to_owned(), Value::Int(i64::from(STREAM_TYPE_DATA)));
            response.insert("streamID".to_owned(), Value::Int(stream_id));
            return Some(response);
        }
        if uuid != VideoInCar::SETTINGS_CHANNEL_UUID {
            return None;
        }
        let shared = session.shared_secret()?;
        let seed = unsigned_plist_decimal(stream.get("seed"))?;
        let peer = session.remote_address()?;
        let key = |label: &str| {
            hkdf_sha512(
                &shared,
                format!("DataStream-Salt{seed}").as_bytes(),
                label.as_bytes(),
                32,
            )
        };
        let channel = VideoSettingsChannel::new(
            key(DATASTREAM_OUTPUT_KEY),
            key(DATASTREAM_INPUT_KEY),
            peer,
            session_log(session),
        );
        let bind_address = session
            .local_scoped_address()
            .unwrap_or(ScopedAddress::unscoped(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
        let port = match channel.listen(session.net().as_ref(), bind_address) {
            Ok(port) => port,
            Err(error) => {
                tracing::warn!("video settings stream listen failed: {error}");
                channel.close();
                return None;
            }
        };
        let previous = self.video_settings_channels.lock().insert(session.id(), channel);
        if let Some(previous) = previous {
            previous.close();
        }
        session.log_trace(&format!("video settings stream listening port={port}"));
        let mut response = Dict::new();
        response.insert("type".to_owned(), Value::Int(i64::from(STREAM_TYPE_DATA)));
        response.insert("streamID".to_owned(), Value::Int(VIDEO_SETTINGS_STREAM_ID));
        response.insert("dataPort".to_owned(), Value::Int(i64::from(port)));
        if let Some(connection_id) = stream.get("streamConnectionID") {
            response.insert(
                "streamConnectionID".to_owned(),
                Value::unsigned_integer(Some(connection_id)),
            );
        }
        Some(response)
    }

    fn may_install_buffered_locked(state: &mut BufferedOwnership, session: &Session) -> bool {
        // A reentrant sink callback cannot wait for itself. Keep its retirement barrier until cleanup
        // completes; the atomic flag needs no reverse stream-lock order.
        if state.transition.as_ref().is_some_and(|transition| {
            transition.candidate.is_none()
                && transition
                    .retiring
                    .as_ref()
                    .is_some_and(|retiring| retiring.stream.output_cleanup_complete())
        }) {
            state.transition = None;
        }
        !session.is_closed() && !state.retired.contains(&session.id()) && state.transition.is_none()
    }

    /// Removes ownership before a close that may block on delivery or invoke the sink.
    fn detach_buffered_locked(&self, state: &mut BufferedOwnership, session: SessionId) -> Option<Arc<BufferedStream>> {
        let previous = state.streams.remove(&session);
        if let Some(previous) = &previous {
            let detached = self.remove_stream_if(
                &StreamKey::new(session, BufferedAudioStream::STREAM_TYPE, "media"),
                previous.token,
            );
            drop(detached);
        }
        if state.owner == Some(session) {
            state.owner = None;
        }
        previous
    }

    fn retire_buffered(&self, session: SessionId) {
        let mut pending = None;
        let mut retirement = None;
        let previous = {
            let mut state = self.buffered.lock();
            if let Some(transition) = state.transition.as_mut()
                && transition.session == session
            {
                transition.cancelled = true;
                pending = transition.candidate.clone();
                // The SETUP thread still owns the barrier while it closes the earlier owner.
            }
            let previous = self.detach_buffered_locked(&mut state, session);
            if previous.is_some() && state.transition.is_none() {
                let mut barrier = BufferedTransition::new(session, None);
                barrier.retiring = previous.clone();
                retirement = Some(barrier.id);
                state.transition = Some(barrier);
            }
            previous
        };
        if let Some(pending) = &pending {
            pending.stream.close();
        }
        if let Some(previous) = &previous {
            previous.stream.close();
        }
        let mut state = self.buffered.lock();
        if let Some(retirement) = retirement
            && state.transition_is(retirement)
            && previous
                .as_ref()
                .is_some_and(|previous| previous.stream.output_cleanup_complete())
        {
            state.transition = None;
        }
    }

    fn replace_pending_iap_tunnel(&self, session: SessionId, next: PendingIapTunnel) {
        let previous = self.pending_iap_tunnels.lock().insert(session, next);
        if let Some(previous) = previous {
            previous.stream.close();
        }
    }

    fn clear_pending_iap_tunnel(&self, session: SessionId) {
        let pending = self.pending_iap_tunnels.lock().remove(&session);
        if let Some(pending) = pending {
            pending.stream.close();
        }
    }

    fn output_key(session: &Session, stream: &Dict) -> Option<Vec<u8>> {
        data_stream_key(session, stream, DATASTREAM_OUTPUT_KEY)
    }
}

impl AirPlayMediaHandler for CarPlayMediaEngine {
    fn on_screen(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<u16> {
        let key = Self::output_key(session, stream)?;
        let peer = session.remote_address()?;
        let stream_key = StreamKey::new(session.id(), stream_type, "");
        tracing::info!(
            "airplay screen key connectionID={}",
            unsigned_plist_decimal(stream.get("streamConnectionID")).unwrap_or_else(|| "null".to_owned())
        );
        let screen = Arc::new(ScreenStream::new(key, peer, session.net(), session_log(session)));
        let owner = Owner {
            session: session.id(),
            token: cars_core::token::next(),
        };
        let engine = self.me.clone();
        let listener: Arc<dyn ScreenStreamListener> = Arc::new(EngineScreenListener {
            current: current_screen_listener(
                stream_type,
                Arc::clone(&self.sink),
                Box::new(move || {
                    engine
                        .upgrade()
                        .is_some_and(|engine| engine.owns_screen(stream_type, owner))
                }),
            ),
            engine: self.me.clone(),
            session: Arc::downgrade(session),
            stream_type,
            key: stream_key.clone(),
            owner,
        });
        let local = session.local_scoped_address()?.socket_addr(7012);
        let port = match screen.listen_on(Arc::clone(&listener), local) {
            Ok(port) => port,
            Err(error) => {
                tracing::warn!("screen stream listen failed type={stream_type}: {error}");
                screen.close();
                return None;
            }
        };
        #[cfg(test)]
        self.screen_listeners
            .lock()
            .insert(stream_key.clone(), Arc::clone(&listener));
        let previous = self.register(stream_key, owner.token, screen);
        if let Some(previous) = previous {
            previous.stream.close();
        }
        let diagnostic = self.screen_diagnostic_handler(session, stream_type, owner);
        let recovery = self.screen_recovery_handler(session, stream_type, owner);
        {
            // The handlers are queued with the claim: a stale owner's queued inactive report clears the
            // sink's handlers for this type, so they must not be installed ahead of it.
            let mut owners = self.owners.lock();
            owners.screens.insert(stream_type, owner);
            self.sink_calls.push(move |sink| {
                sink.set_video_diagnostic_handler(stream_type, Some(diagnostic));
                sink.set_video_recovery_handler(stream_type, Some(recovery));
                sink.on_screen_stream_active(stream_type, true);
            });
        }
        self.deliver();
        Some(port)
    }

    fn on_audio(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<Dict> {
        let audio_type = stream
            .get("audioType")
            .map_or_else(|| "default".to_owned(), |value| plist_text(value).to_lowercase());
        // Concurrent streams may share a type (music, guidance and Siri can all arrive as type 100); only
        // the same (type, audioType) pair replaces a previous stream.
        let stream_key = StreamKey::new(session.id(), stream_type, &audio_type);
        let stream_id = AudioStreamId {
            stream_type,
            audio_type: audio_type.clone(),
        };
        if let Some(previous) = self.remove_stream(&stream_key) {
            previous.stream.close();
        }
        self.audio_meta.lock().remove(&stream_key);
        {
            // The newest SETUP takes the sink's renderer for this id, from whichever session held it.
            let mut owners = self.owners.lock();
            owners.audio.remove(&stream_id);
            let stopped_microphone = owners.microphones.remove(&stream_id).is_some();
            self.queue_audio_stop(stream_id.clone(), stopped_microphone, true);
        }
        self.deliver();

        let key = Self::output_key(session, stream)?;
        let bits = format_bits(stream);
        let format = AudioStreamCodec::from_format_bits(bits, stream_type, &audio_type);
        tracing::info!(
            "airplay audio format type={stream_type} audioType={audio_type} codec={:?} rate={} channels={} \
             formatBits=0x{bits:x} micPort={}",
            format.codec,
            format.sample_rate,
            format.channels,
            plist_i32(stream, "dataPort").unwrap_or(0)
        );
        let connection_id = stream.get("streamConnectionID").cloned();
        let latency_ms = plist_i32(stream, "audioLatencyMs").unwrap_or(0);
        let meta = Arc::new(AudioMeta {
            stream_type,
            format: format.clone(),
            connection_id: connection_id.clone(),
            playout_latency_ms: latency_ms,
            started: Mutex::new(None),
            position: FeedbackPositionMonitor::new(i32::try_from(format.rtp_clock_rate).unwrap_or(i32::MAX).max(1)),
        });
        let (microphone, uplink) = match self.microphone_config(session, stream_type, stream, &format) {
            Some((config, uplink)) => (Some(Arc::new(config)), Some(uplink)),
            None => (None, None),
        };
        if stream_type == STREAM_TYPE_MAIN_AUDIO && audio_type != "media" {
            let mut keys: Vec<&str> = stream.keys().map(String::as_str).collect();
            keys.sort_unstable();
            // An app call (WeChat) carried vocoderInfo; the report showed only its name.
            let vocoder = stream.get("vocoderInfo").map_or_else(String::new, |info| {
                format!(
                    " vocoderInfo={}",
                    plist_text(info).chars().take(200).collect::<String>()
                )
            });
            session.log_debug(&format!(
                "Audio: setup type={stream_type} audioType={audio_type} input={} micPort={} microphone={} keys={}{vocoder}",
                stream.get("input").map_or_else(|| "none".to_owned(), plist_text),
                if plist_i32(stream, "dataPort").is_some_and(|port| port > 0) {
                    "yes"
                } else {
                    "no"
                },
                if microphone.is_some() { "on" } else { "off" },
                keys.join(",")
            ));
        }

        let owner = Owner {
            session: session.id(),
            token: cars_core::token::next(),
        };
        let microphone_start = microphone.as_ref().map(|config| {
            let engine = self.me.clone();
            let id = stream_id.clone();
            let config = Arc::clone(config);
            MicrophoneStart::new(move || {
                if let Some(engine) = engine.upgrade() {
                    engine.start_microphone(&id, owner.session, &config);
                }
            })
        });
        let audio = Arc::new(AudioStream::new(session.net(), key, stream_type, session_log(session))
            .on_interface(session.local_scoped_address().map(|addr| addr.socket_addr(0))));
        let listener = Arc::new(EngineAudioListener {
            meta: Arc::clone(&meta),
            engine: self.me.clone(),
            owner,
            sink: Arc::clone(&self.sink),
            id: stream_id.clone(),
            format,
            microphone_start: microphone_start.clone(),
            delivery: Arc::default(),
            clock_probe: RtpClockProbe::new(),
            session: Arc::downgrade(session),
            format_bits: bits,
            microphone_clock_hz: microphone.as_ref().map(|config| config.rtp_clock_rate()),
        });
        let (data_port, control_port) = match audio.listen(listener) {
            Ok(ports) => ports,
            Err(error) => {
                tracing::warn!("audio stream listen failed type={stream_type}: {error}");
                audio.close();
                return None;
            }
        };
        let replaced = self.register(stream_key.clone(), owner.token, audio);
        drop(replaced);
        self.audio_meta.lock().insert(stream_key, meta);
        {
            let mut owners = self.owners.lock();
            let evicted_audio = owners.audio.insert(stream_id.clone(), owner).is_some();
            let evicted_microphone = match (&microphone, uplink) {
                (Some(config), Some(uplink)) => owners
                    .microphones
                    .insert(
                        stream_id.clone(),
                        OwnedMicrophone {
                            session: owner.session,
                            config: Arc::clone(config),
                            uplink,
                        },
                    )
                    .is_some(),
                _ => owners.microphones.remove(&stream_id).is_some(),
            };
            self.queue_audio_stop(stream_id.clone(), evicted_microphone, evicted_audio);
        }
        self.deliver();
        if let (Some(start), Some(microphone)) = (&microphone_start, &microphone)
            && MicrophoneStart::starts_without_downlink(&audio_type)
        {
            self.schedule_silent_microphone_start(session, start, stream_id, Arc::clone(microphone));
        }
        let mut response = Dict::new();
        response.insert("type".to_owned(), Value::Int(i64::from(stream_type)));
        response.insert("dataPort".to_owned(), Value::Int(i64::from(data_port)));
        response.insert("controlPort".to_owned(), Value::Int(i64::from(control_port)));
        response.insert(
            "streamConnectionID".to_owned(),
            Value::unsigned_integer(connection_id.as_ref()),
        );
        Some(response)
    }

    fn on_data_stream(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        let uuid = stream.get("clientTypeUUID")?.as_str()?.to_uppercase();
        if session.video_in_car()
            && let Some(response) = self.video_data_stream(session, &uuid, stream)
        {
            return Some(response);
        }
        if uuid != IAP_DATASTREAM_UUID {
            return None;
        }
        self.data_stream(session, &uuid, stream)
    }

    fn on_buffered_audio(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        if !Self::may_install_buffered_locked(&mut self.buffered.lock(), session) {
            return None;
        }
        let stream_type = BufferedAudioStream::STREAM_TYPE;
        let stream_key = StreamKey::new(session.id(), stream_type, "media");
        let Some(key) = stream.get("shk").and_then(Value::as_data).filter(|key| key.len() == 32) else {
            tracing::warn!("buffered audio SETUP without a 32-byte shk; declined");
            return None;
        };
        let format = AudioStreamCodec::from_format_bits(format_bits(stream), stream_type, "media");
        if format.codec != AudioCodecKind::AacLc {
            tracing::warn!(
                "buffered audio format {} is not AAC-LC; declined",
                stream.get("audioFormat").map_or_else(|| "null".to_owned(), plist_text)
            );
            return None;
        }
        let mismatched = |name: &str, expected: i32| {
            stream
                .get(name)
                .is_some_and(|value| value.as_i64().map(|value| value as i32) != Some(expected))
        };
        if mismatched("ct", 4) || mismatched("spf", 1024) {
            tracing::warn!("buffered audio requires AAC and 1024 samples per frame; declined");
            return None;
        }
        let peer = session.remote_address()?;
        let sample_rate = format.sample_rate;
        let buffered = match BufferedAudioStream::with_options(
            key.to_vec(),
            format,
            Arc::clone(&self.sink),
            session_log(session),
            system_nano_clock(),
            Arc::new(|millis| std::thread::sleep(Duration::from_millis(millis))),
            session.net(),
            peer,
        ) {
            Ok(buffered) => buffered,
            Err(error) => {
                tracing::warn!("buffered audio listener failed: {error}");
                return None;
            }
        };
        // Validate before retiring a healthy owner. Detach its registry entries first, but keep a
        // transition barrier until close has finished its final sink callback.
        let candidate = Arc::new(BufferedStream {
            token: cars_core::token::next(),
            stream: Arc::clone(&buffered),
            connection_id: stream.get("streamConnectionID").cloned(),
        });
        let transition = BufferedTransition::new(session.id(), Some(Arc::clone(&candidate)));
        let transition_id = transition.id;
        let mut previous = None;
        let accepted = {
            let mut state = self.buffered.lock();
            if Self::may_install_buffered_locked(&mut state, session) {
                state.transition = Some(transition);
                if let Some(old_session) = state.owner {
                    previous = self.detach_buffered_locked(&mut state, old_session);
                    if old_session != session.id() {
                        state.retired.insert(old_session);
                    }
                }
                if let Some(transition) = state.transition.as_mut() {
                    transition.retiring = previous.clone();
                }
                true
            } else {
                false
            }
        };
        if !accepted {
            buffered.close();
            return None;
        }
        let retired = previous.as_ref().is_none_or(|previous| {
            previous.stream.close();
            previous.stream.output_cleanup_complete()
        });
        let installed = {
            let mut state = self.buffered.lock();
            let mine = state.transition_is(transition_id);
            let cancelled = state.transition.as_ref().is_some_and(|transition| transition.cancelled);
            let usable =
                retired && mine && !cancelled && !session.is_closed() && !state.retired.contains(&session.id());
            if usable {
                let replaced = self.register(stream_key, candidate.token, Arc::clone(&buffered) as Arc<dyn Closeable>);
                drop(replaced);
                state.streams.insert(session.id(), Arc::clone(&candidate));
                state.owner = Some(session.id());
            }
            if mine {
                state.transition = if retired {
                    None
                } else {
                    let mut barrier = BufferedTransition::new(session.id(), None);
                    barrier.retiring = previous.clone();
                    Some(barrier)
                };
            }
            usable
        };
        if !installed {
            buffered.close();
            return None;
        }
        buffered.start();
        let still_owner = self
            .buffered
            .lock()
            .streams
            .get(&session.id())
            .is_some_and(|current| Arc::ptr_eq(current, &candidate));
        if !still_owner {
            return None;
        }
        tracing::info!(
            "buffered audio stream client={} rate={sample_rate} port={}",
            stream.get("clientID").map_or_else(|| "null".to_owned(), plist_text),
            buffered.port()
        );
        let mut response = Dict::new();
        response.insert("type".to_owned(), Value::Int(i64::from(stream_type)));
        response.insert("dataPort".to_owned(), Value::Int(i64::from(buffered.port())));
        response.insert(
            "audioBufferSize".to_owned(),
            Value::Int(BufferedAudioStream::AUDIO_BUFFER_BYTES),
        );
        Some(response)
    }

    fn on_buffered_audio_control(&self, session: &Session, method: &str, body: &Dict) -> Option<Dict> {
        let buffered = self
            .buffered
            .lock()
            .streams
            .get(&session.id())
            .map(|entry| Arc::clone(&entry.stream))?;
        let rtp_time = body.get("rtpTime").and_then(Value::as_i64).map(|time| time as u64);
        let rate = match body.get("rate").and_then(Value::as_f64) {
            Some(0.0) => Some(0),
            Some(1.0) => Some(1),
            _ => None,
        };
        match method {
            "SETRATE" | "SETRATEANCHORTIME" => {
                let rate = rate?;
                buffered.set_rate(rtp_time, rate, session.synced_ntp())
            }
            "GETANCHOR" => buffered.anchor(),
            "FLUSHBUFFERED" => {
                if let Some(until) = body.get("flushUntilTS").and_then(Value::as_i64) {
                    buffered.flush(Some(until as u64));
                }
                None
            }
            _ => None,
        }
    }

    fn on_feedback(&self, session: &Session) -> Option<Dict> {
        let active: Vec<Arc<AudioMeta>> = self
            .audio_meta
            .lock()
            .iter()
            .filter(|(key, _)| key.session == session.id())
            .map(|(_, meta)| Arc::clone(meta))
            .collect();
        let buffered = self.buffered.lock().streams.get(&session.id()).cloned();
        if active.is_empty() && buffered.is_none() {
            return None;
        }
        let mut streams: Vec<Value> = active
            .iter()
            .map(|meta| {
                // sampleTime counts on the stream's RTP clock. Counted at the 48 kHz Opus decode rate, a
                // 16 kHz call stream ran 3x ahead of the audio that had arrived.
                let clock_rate = meta.format.rtp_clock_rate;
                let mut entry = Dict::new();
                entry.insert("type".to_owned(), Value::Int(i64::from(meta.stream_type)));
                entry.insert("sampleRate".to_owned(), Value::Int(i64::from(clock_rate)));
                let started = *meta.started.lock();
                if let Some((first_sample, origin_ns)) = started {
                    let now_ns = nano_time();
                    let elapsed_sec = (now_ns.wrapping_sub(origin_ns) as i64 as f64 / 1e9
                        - f64::from(meta.playout_latency_ms) / 1000.0)
                        .max(0.0);
                    let advanced = (elapsed_sec * f64::from(clock_rate)).round() as i64;
                    let sample_time = (i64::from(first_sample).wrapping_add(advanced) & 0xffff_ffff) as u64;
                    let connection_id = Value::unsigned_integer(meta.connection_id.as_ref());
                    let connection_number = connection_id.as_u64();
                    entry.insert("streamConnectionID".to_owned(), connection_id);
                    entry.insert("timestamp".to_owned(), Value::UInt(session.synced_ntp()));
                    entry.insert("timestampRawNs".to_owned(), Value::Int(now_ns as i64));
                    entry.insert("sampleTime".to_owned(), Value::Int(sample_time as i64));
                    if let Some(report) =
                        meta.position
                            .on_feedback(meta.stream_type, connection_number, sample_time, now_ns)
                    {
                        session.log_debug(&report);
                    }
                }
                Value::Dict(entry)
            })
            .collect();
        if let Some(buffered) = buffered {
            streams.push(Value::Dict(
                buffered
                    .stream
                    .feedback(session.synced_ntp(), buffered.connection_id.as_ref()),
            ));
        }
        let mut response = Dict::new();
        response.insert("streams".to_owned(), Value::Array(streams));
        Some(response)
    }

    fn on_teardown(&self, session: &Session, stream_type: i32) {
        let id = session.id();
        if stream_type == STREAM_TYPE_DATA {
            self.clear_pending_iap_tunnel(id);
        }
        if stream_type == BufferedAudioStream::STREAM_TYPE {
            self.retire_buffered(id);
            return;
        }
        // TEARDOWN carries only the stream type; release every audioType variant of it.
        let keys = self.session_stream_keys(id, |kind| kind == stream_type);
        {
            let mut owners = self.owners.lock();
            let mut audio_ids: HashSet<AudioStreamId> = keys
                .iter()
                .filter(|key| !is_screen_stream_type(key.stream_type))
                .map(audio_stream_id)
                .collect();
            audio_ids.extend(
                owners
                    .audio
                    .iter()
                    .filter(|(audio, owner)| owner.session == id && audio.stream_type == stream_type)
                    .map(|(audio, _)| audio.clone()),
            );
            for audio in audio_ids {
                let stopped_microphone = owners.release_microphone(&audio, id);
                let stopped_audio = owners.release_audio(&audio, id);
                self.queue_audio_stop(audio, stopped_microphone, stopped_audio);
            }
            if is_screen_stream_type(stream_type) && owners.release_screen(stream_type, id) {
                self.sink_calls
                    .push(move |sink| sink.on_screen_stream_active(stream_type, false));
            }
        }
        self.deliver();
        for key in keys {
            self.audio_meta.lock().remove(&key);
            if let Some(removed) = self.remove_stream(&key) {
                removed.stream.close();
            }
        }
    }

    fn on_session_closed(&self, session: &Session) {
        let id = session.id();
        {
            // A phone that disconnects during a prompt never sends unduckAudio.
            let mut owners = self.owners.lock();
            if owners.ducking == Some(id) {
                owners.ducking = None;
                self.sink_calls.push(|sink| sink.on_audio_duck(false, &Dict::new()));
            }
        }
        self.deliver();
        self.clear_pending_iap_tunnel(id);
        self.retire_buffered(id);
        let channel = self.video_settings_channels.lock().remove(&id);
        if let Some(channel) = channel {
            channel.close();
        }
        let session_streams = self.session_stream_keys(id, |kind| kind != BufferedAudioStream::STREAM_TYPE);
        {
            let mut owners = self.owners.lock();
            let mut screen_types: HashSet<i32> = session_streams
                .iter()
                .map(|key| key.stream_type)
                .filter(|kind| is_screen_stream_type(*kind))
                .collect();
            screen_types.extend(
                owners
                    .screens
                    .iter()
                    .filter(|(_, owner)| owner.session == id)
                    .map(|(kind, _)| *kind),
            );
            let mut audio_ids: HashSet<AudioStreamId> = session_streams
                .iter()
                .filter(|key| !is_screen_stream_type(key.stream_type))
                .map(audio_stream_id)
                .collect();
            audio_ids.extend(
                owners
                    .audio
                    .iter()
                    .filter(|(_, owner)| owner.session == id)
                    .map(|(audio, _)| audio.clone()),
            );
            audio_ids.extend(
                owners
                    .microphones
                    .iter()
                    .filter(|(_, owned)| owned.session == id)
                    .map(|(audio, _)| audio.clone()),
            );
            for stream_type in screen_types {
                if owners.release_screen(stream_type, id) {
                    self.sink_calls
                        .push(move |sink| sink.on_screen_stream_active(stream_type, false));
                }
            }
            for audio in audio_ids {
                let stopped_microphone = owners.release_microphone(&audio, id);
                let stopped_audio = owners.release_audio(&audio, id);
                self.queue_audio_stop(audio, stopped_microphone, stopped_audio);
            }
        }
        self.deliver();
        for key in &session_streams {
            if let Some(removed) = self.remove_stream(key) {
                removed.stream.close();
            }
        }
        self.audio_meta.lock().retain(|key, _| key.session != id);
        self.buffered.lock().retired.remove(&id);
    }

    fn set_iap_tunnel_handler(&self, handler: Option<IapTunnelHandler>) {
        *self.iap_tunnel_handler.write() = handler;
    }

    fn on_setup_response_sent(&self, session: &Session) {
        let Some(pending) = self.pending_iap_tunnels.lock().remove(&session.id()) else {
            return;
        };
        let stream: Arc<dyn DuplexStream> = Arc::clone(&pending.stream) as Arc<dyn DuplexStream>;
        let attached = match catch_unwind(AssertUnwindSafe(|| (pending.handler)(stream))) {
            Ok(attached) => attached,
            Err(_) => {
                tracing::warn!("iAP tunnel relay attachment failed");
                false
            }
        };
        if !attached {
            tracing::warn!("iAP tunnel relay attachment was rejected after SETUP");
            pending.stream.close();
            session.close();
        }
    }

    fn on_audio_duck(&self, session: &Session, ducked: bool, params: &Dict) {
        {
            let mut owners = self.owners.lock();
            if ducked {
                owners.ducking = Some(session.id());
            } else if owners.ducking == Some(session.id()) {
                owners.ducking = None;
            } else {
                // Another session ducked since, or nothing is ducked: this unduck would undo its prompt.
                return;
            }
            let params = params.clone();
            self.sink_calls.push(move |sink| sink.on_audio_duck(ducked, &params));
        }
        self.deliver();
    }
}

struct EngineScreenListener {
    current: CurrentScreenListener<Box<dyn Fn() -> bool + Send + Sync>>,
    engine: Weak<CarPlayMediaEngine>,
    session: Weak<dyn SessionHandle>,
    stream_type: i32,
    key: StreamKey,
    owner: Owner,
}

impl ScreenStreamListener for EngineScreenListener {
    fn on_codec(&self, codec: VideoCodec) {
        self.current.on_codec(codec);
    }

    fn on_view_area(&self, area: Option<[u16; 6]>) {
        self.current.on_view_area(area);
    }

    fn on_config(&self, codec_data: &[u8]) {
        self.current.on_config(codec_data);
    }

    fn on_frame(&self, nalu_bytes: Vec<u8>, sender_nanos: u64, arrival_nanos: u64) {
        self.current.on_frame(nalu_bytes, sender_nanos, arrival_nanos);
    }

    fn on_closed(&self, cause: Option<AirPlayError>) {
        tracing::warn!(
            "screen stream ended type={} reason={}",
            self.stream_type,
            cause.map_or_else(|| "peer EOF".to_owned(), |cause| cause.to_string())
        );
        if let Some(engine) = self.engine.upgrade()
            && engine.remove_stream_if(&self.key, self.owner.token).is_some()
        {
            {
                let mut owners = engine.owners.lock();
                let stream_type = self.stream_type;
                if owners.screens.get(&stream_type) == Some(&self.owner) {
                    owners.screens.remove(&stream_type);
                    engine
                        .sink_calls
                        .push(move |sink| sink.on_screen_stream_active(stream_type, false));
                }
            }
            engine.try_deliver();
        }
        if let Some(session) = self.session.upgrade() {
            session.close();
        }
    }
}

/// A stream thread's start and the RTP queued behind it. While any is still queued, later RTP queues too, so no
/// packet overtakes the start; once all are delivered, RTP goes to the sink directly again.
#[derive(Default)]
struct AudioDelivery {
    start_queued: AtomicBool,
    pending: AtomicUsize,
}

struct EngineAudioListener {
    meta: Arc<AudioMeta>,
    engine: Weak<CarPlayMediaEngine>,
    owner: Owner,
    sink: Arc<dyn MediaSink>,
    id: AudioStreamId,
    format: AudioFormat,
    microphone_start: Option<Arc<MicrophoneStart>>,
    delivery: Arc<AudioDelivery>,
    clock_probe: RtpClockProbe,
    session: Weak<dyn SessionHandle>,
    format_bits: u64,
    microphone_clock_hz: Option<u32>,
}

impl EngineAudioListener {
    /// Like the screen listener, a callback already past this check can still hand over one item.
    fn owns_renderer(&self) -> bool {
        self.engine
            .upgrade()
            .is_some_and(|engine| engine.owns_audio(&self.id, self.owner))
    }
}

impl AudioStreamListener for EngineAudioListener {
    fn on_started(&self, first_sample: u32) {
        *self.meta.started.lock() = Some((first_sample, nano_time()));
        if let Some(engine) = self.engine.upgrade() {
            engine.queue_audio(self, Some(first_sample), None);
        }
        if let Some(start) = &self.microphone_start {
            start.on_downlink();
        }
    }

    fn on_rtp(&self, rtp: &[u8], sample: u32) {
        self.meta.position.observe_rtp(sample);
        if let Some(hz) = self.clock_probe.observe(sample, nano_time())
            && let Some(session) = self.session.upgrade()
        {
            session.log_debug(&format!(
                "Audio: rtp clock type={} audioType={} audioFormat=0x{:x} measuredHz={hz} microphoneClockHz={}",
                self.id.stream_type,
                self.id.audio_type,
                self.format_bits,
                self.microphone_clock_hz
                    .map_or_else(|| "none".to_owned(), |rate| rate.to_string())
            ));
        }
        let delivery = &self.delivery;
        if delivery.start_queued.load(Ordering::SeqCst) && delivery.pending.load(Ordering::SeqCst) == 0 {
            if self.owns_renderer() {
                self.sink.on_audio_rtp(&self.id, &self.format, rtp, sample);
            }
        } else if let Some(engine) = self.engine.upgrade() {
            // A start missed while the SETUP that spawned this stream had not yet claimed the renderer goes out
            // with the first packet after the claim.
            let first_sample = self.meta.started.lock().map(|(first_sample, _)| first_sample);
            engine.queue_audio(self, first_sample, Some((rtp, sample)));
        }
    }
}

struct DirectIapListener {
    sink: Arc<dyn MediaSink>,
    session: Weak<dyn SessionHandle>,
}

impl IapTunnelListener for DirectIapListener {
    fn on_iap(&self, bytes: Vec<u8>) {
        self.sink.on_iap_message(&bytes);
    }

    fn on_closed(&self, cause: Option<AirPlayError>) {
        tracing::warn!(
            "iAP tunnel ended reason={}",
            cause.map_or_else(|| "peer EOF".to_owned(), |cause| cause.to_string())
        );
        if let Some(session) = self.session.upgrade() {
            session.close();
        }
    }
}

fn audio_stream_id(key: &StreamKey) -> AudioStreamId {
    AudioStreamId {
        stream_type: key.stream_type,
        audio_type: key.audio_type.clone(),
    }
}

fn is_screen_stream_type(stream_type: i32) -> bool {
    stream_type == STREAM_TYPE_MAIN_SCREEN || stream_type == STREAM_TYPE_ALT_SCREEN
}

fn session_log(session: &Session) -> Diag {
    let session = Arc::downgrade(session);
    Arc::new(move |message: &str| {
        if let Some(session) = session.upgrade() {
            session.log_debug(message);
        }
    })
}

fn data_stream_key(session: &Session, stream: &Dict, label: &str) -> Option<Vec<u8>> {
    let shared = session.shared_secret()?;
    let connection_id = unsigned_plist_decimal(stream.get("streamConnectionID"))?;
    Some(hkdf_sha512(
        &shared,
        format!("DataStream-Salt{connection_id}").as_bytes(),
        label.as_bytes(),
        32,
    ))
}

fn unsigned_plist_decimal(value: Option<&Value>) -> Option<String> {
    value?.unsigned_decimal()
}

fn format_bits(stream: &Dict) -> u64 {
    stream.get("audioFormat").and_then(Value::as_u64).unwrap_or(0)
}

fn plist_i32(stream: &Dict, key: &str) -> Option<i32> {
    stream.get(key)?.as_i64().map(|value| value as i32)
}

/// Kotlin `toString()` of a plist value, for logs and the audio type.
fn plist_text(value: &Value) -> String {
    match value {
        Value::Bool(value) => value.to_string(),
        Value::Int(value) => value.to_string(),
        Value::UInt(value) => value.to_string(),
        Value::Real(value) | Value::Date(value) => format!("{value:?}"),
        Value::Data(bytes) => format!("[{} bytes]", bytes.len()),
        Value::String(text) => text.clone(),
        Value::Array(items) => format!("[{}]", items.iter().map(plist_text).collect::<Vec<_>>().join(", ")),
        Value::Dict(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(key, value)| format!("{key}={}", plist_text(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use std::time::Instant;

    use cars_core::net::{NetStack, OsNetStack};
    use cars_crypto::{chacha_seal, nonce64};
    use crossbeam_channel::{Receiver, Sender, unbounded};
    use parking_lot::Condvar;

    use super::*;

    struct FakeSession {
        id: SessionId,
        closed: AtomicBool,
        remote: Option<IpAddr>,
        scoped_remote: Option<ScopedAddress>,
        scoped_local: Option<ScopedAddress>,
        net: Arc<dyn NetStack>,
        secret: Option<Vec<u8>>,
        video_in_car: bool,
        commands: Mutex<Vec<Dict>>,
        rendered: AtomicUsize,
        rendered_main_frame: AtomicBool,
    }

    impl FakeSession {
        fn build(secret: Option<Vec<u8>>, video_in_car: bool) -> Arc<Self> {
            Arc::new(Self {
                id: SessionId::next(),
                closed: AtomicBool::new(false),
                remote: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                scoped_remote: None,
                scoped_local: None,
                net: OsNetStack::shared(),
                secret,
                video_in_car,
                commands: Mutex::new(Vec::new()),
                rendered: AtomicUsize::new(0),
                rendered_main_frame: AtomicBool::new(false),
            })
        }

        fn new() -> Arc<Self> {
            Self::build(Some(secret()), false)
        }

        fn reached_over(net: Arc<dyn NetStack>, peer: ScopedAddress) -> Arc<Self> {
            let mut session = Arc::into_inner(Self::new()).unwrap();
            session.remote = Some(peer.address());
            session.scoped_remote = Some(peer);
            session.net = net;
            Arc::new(session)
        }

        fn has_rendered_main_frame(&self) -> bool {
            !self.is_closed() && self.rendered_main_frame.load(Ordering::SeqCst)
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
            self.rendered_main_frame.store(false, Ordering::SeqCst);
        }

        fn net(&self) -> Arc<dyn NetStack> {
            Arc::clone(&self.net)
        }

        fn remote_address(&self) -> Option<IpAddr> {
            self.remote
        }

        fn remote_scoped_address(&self) -> Option<ScopedAddress> {
            self.scoped_remote.or_else(|| self.remote.map(ScopedAddress::unscoped))
        }

        fn local_address(&self) -> Option<IpAddr> {
            self.scoped_local.map(|address| address.address())
        }

        fn local_scoped_address(&self) -> Option<ScopedAddress> {
            self.scoped_local
        }

        fn shared_secret(&self) -> Option<Vec<u8>> {
            self.secret.clone()
        }

        fn video_in_car(&self) -> bool {
            self.video_in_car
        }

        fn synced_ntp(&self) -> u64 {
            0xe000_0000_0000_0000
        }

        fn send_command(&self, command: &Dict) -> bool {
            self.commands.lock().push(command.clone());
            true
        }

        fn send_iap_message(&self, _data: &[u8], _timeout_millis: u64) -> bool {
            true
        }

        fn video_frame_rendered(&self) {
            if !self.is_closed() {
                self.rendered_main_frame.store(true, Ordering::SeqCst);
                self.rendered.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn log_debug(&self, _message: &str) {}

        fn log_trace(&self, _message: &str) {}
    }

    #[derive(Clone, Debug, PartialEq)]
    enum VideoEvent {
        Codec(i32, VideoCodec),
        Config(i32, Vec<u8>),
        Frame(i32, Vec<u8>, u64, u64),
    }

    type Hook = Box<dyn Fn() + Send + Sync>;

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<String>>,
        screen_active: Mutex<Vec<(i32, bool)>>,
        stopped: Mutex<Vec<AudioStreamId>>,
        video: Mutex<Vec<VideoEvent>>,
        frames: OnceLock<Sender<Vec<u8>>>,
        diagnostics: Mutex<HashMap<i32, Diag>>,
        recovery: Mutex<HashMap<i32, Arc<dyn Fn() + Send + Sync>>>,
        microphones: Mutex<Vec<(MicrophoneConfig, MicrophoneUplink)>>,
        microphones_stopped: Mutex<Vec<AudioStreamId>>,
        ducks: Mutex<Vec<bool>>,
        on_start: OnceLock<Hook>,
        on_duck: OnceLock<Hook>,
        on_rtp: OnceLock<Hook>,
        on_stop: OnceLock<Hook>,
        on_microphone: OnceLock<Hook>,
    }

    impl RecordingSink {
        fn take_video(&self) -> Vec<VideoEvent> {
            std::mem::take(&mut *self.video.lock())
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().clone()
        }
    }

    impl MediaSink for RecordingSink {
        fn on_video_codec(&self, stream_type: i32, codec: VideoCodec) {
            self.video.lock().push(VideoEvent::Codec(stream_type, codec));
        }

        fn on_video_config(&self, stream_type: i32, codec_data: &[u8]) {
            self.video
                .lock()
                .push(VideoEvent::Config(stream_type, codec_data.to_vec()));
        }

        fn on_video_frame(&self, stream_type: i32, annex_b: Vec<u8>, sender_nanos: u64, arrival_nanos: u64) {
            if let Some(frames) = self.frames.get() {
                frames.send(annex_b.clone()).unwrap();
            }
            self.video
                .lock()
                .push(VideoEvent::Frame(stream_type, annex_b, sender_nanos, arrival_nanos));
        }

        fn set_video_recovery_handler(&self, stream_type: i32, handler: Option<Arc<dyn Fn() + Send + Sync>>) {
            if let Some(handler) = handler {
                self.recovery.lock().insert(stream_type, handler);
            }
        }

        fn set_video_diagnostic_handler(&self, stream_type: i32, handler: Option<Diag>) {
            if let Some(handler) = handler {
                self.diagnostics.lock().insert(stream_type, handler);
            }
        }

        fn on_screen_stream_active(&self, stream_type: i32, active: bool) {
            self.screen_active.lock().push((stream_type, active));
        }

        fn on_audio_started(&self, _id: &AudioStreamId, _format: &AudioFormat, first_sample: u32) {
            self.events.lock().push(format!("start:{first_sample}"));
            if let Some(hook) = self.on_start.get() {
                hook();
            }
        }

        fn on_audio_rtp(&self, _id: &AudioStreamId, _format: &AudioFormat, _rtp: &[u8], sample: u32) {
            self.events.lock().push(format!("rtp:{sample}"));
            if let Some(hook) = self.on_rtp.get() {
                hook();
            }
        }

        fn on_audio_stopped(&self, id: &AudioStreamId) {
            self.stopped.lock().push(id.clone());
            self.events.lock().push("stop".to_owned());
            if let Some(hook) = self.on_stop.get() {
                hook();
            }
        }

        fn on_microphone_started(&self, _id: &AudioStreamId, config: &MicrophoneConfig, uplink: &MicrophoneUplink) {
            self.microphones.lock().push((config.clone(), uplink.clone()));
            if let Some(hook) = self.on_microphone.get() {
                hook();
            }
        }

        fn on_microphone_stopped(&self, id: &AudioStreamId) {
            self.microphones_stopped.lock().push(id.clone());
        }

        fn on_audio_duck(&self, ducked: bool, _params: &Dict) {
            self.ducks.lock().push(ducked);
            if let Some(hook) = self.on_duck.get() {
                hook();
            }
        }
    }

    struct NoopCloseable;

    impl Closeable for NoopCloseable {
        fn close(&self) {}
    }

    fn secret() -> Vec<u8> {
        (0..32u8).collect()
    }

    fn session_of(fake: &Arc<FakeSession>) -> Session {
        Arc::clone(fake) as Session
    }

    fn dict(entries: &[(&str, Value)]) -> Dict {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    fn engine_with(sink: &Arc<RecordingSink>) -> Arc<CarPlayMediaEngine> {
        CarPlayMediaEngine::new(Arc::clone(sink) as Arc<dyn MediaSink>, false)
    }

    fn token_of(engine: &CarPlayMediaEngine, key: &StreamKey) -> Option<u64> {
        engine.streams.lock().get(key).map(|registered| registered.token)
    }

    fn wait_for(seconds: u64, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !condition() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(condition(), "condition not met in time");
    }

    #[test]
    fn stream_connection_id_uses_unsigned_decimal_for_hkdf_salt() {
        assert_eq!(
            Some("18446744073709551615"),
            unsigned_plist_decimal(Some(&Value::Int(-1))).as_deref()
        );
        assert_eq!(Value::UInt(u64::MAX), Value::unsigned_integer(Some(&Value::Int(-1))));
    }

    #[test]
    fn screen_stream_teardown_reports_inactive() {
        let sink = Arc::new(RecordingSink::default());
        let fake = FakeSession::new();
        let session = session_of(&fake);
        let engine = engine_with(&sink);
        engine.on_teardown(&session, 110);
        engine.on_teardown(&session, 100);
        session.close();
        assert_eq!(vec![(110, false)], *sink.screen_active.lock());
    }

    #[test]
    fn session_close_reports_all_screen_streams_inactive() {
        let sink = Arc::new(RecordingSink::default());
        let fake = FakeSession::new();
        let session = session_of(&fake);
        let engine = engine_with(&sink);
        for stream_type in [110, 111, 100] {
            drop(engine.register(
                StreamKey::new(session.id(), stream_type, ""),
                1,
                Arc::new(NoopCloseable),
            ));
        }

        engine.on_session_closed(&session);
        session.close();

        let events: HashSet<(i32, bool)> = sink.screen_active.lock().iter().copied().collect();
        assert_eq!(HashSet::from([(110, false), (111, false)]), events);
        assert!(engine.streams.lock().is_empty());
    }

    #[test]
    fn video_remote_control_sessions_are_accepted_only_with_video_in_car() {
        let stream = dict(&[
            ("type", Value::Int(130)),
            ("clientTypeUUID", Value::from("A6B27562-B43A-4F2D-B75F-82391E250194")),
            ("controlType", Value::Int(1)),
        ]);
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let plain = session_of(&FakeSession::new());
        let video = session_of(&FakeSession::build(Some(secret()), true));
        assert_eq!(None, engine.on_data_stream(&plain, &stream));
        let first = engine.on_data_stream(&video, &stream).unwrap();
        assert_eq!(Some(&Value::Int(130)), first.get("type"));
        assert_eq!(Some(&Value::Int(3)), first.get("streamID"));
        assert_eq!(
            Some(&Value::Int(4)),
            engine.on_data_stream(&video, &stream).unwrap().get("streamID")
        );
    }

    fn audio_setup(audio_type: &str) -> Dict {
        dict(&[
            ("audioType", Value::from(audio_type)),
            ("audioFormat", Value::Int(0x8000)),
            ("streamConnectionID", Value::Int(42)),
        ])
    }

    #[test]
    fn guidance_setup_and_media_replacement_keep_the_other_audio_stream_alive() {
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let session = session_of(&FakeSession::new());
        assert!(engine.on_audio(&session, 100, &audio_setup("media")).is_some());
        let media_key = StreamKey::new(session.id(), 100, "media");
        let first_media = token_of(&engine, &media_key);
        assert!(engine.on_audio(&session, 100, &audio_setup("default")).is_some());
        let guidance_key = StreamKey::new(session.id(), 100, "default");
        let guidance = token_of(&engine, &guidance_key);
        assert_eq!(first_media, token_of(&engine, &media_key));
        assert_eq!(2, engine.streams.lock().len());
        assert!(engine.on_audio(&session, 100, &audio_setup("MEDIA")).is_some());
        assert_ne!(first_media, token_of(&engine, &media_key));
        assert_eq!(guidance, token_of(&engine, &guidance_key));
        assert_eq!(2, engine.streams.lock().len());
        engine.on_session_closed(&session);
    }

    #[test]
    fn type_teardown_closes_every_variant_but_keeps_other_types() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        assert!(engine.on_audio(&session, 100, &audio_setup("media")).is_some());
        assert!(engine.on_audio(&session, 100, &audio_setup("default")).is_some());
        assert!(engine.on_audio(&session, 102, &audio_setup("media")).is_some());
        sink.stopped.lock().clear();
        engine.on_teardown(&session, 100);
        let stopped: HashSet<AudioStreamId> = sink.stopped.lock().iter().cloned().collect();
        let expected = HashSet::from([
            AudioStreamId {
                stream_type: 100,
                audio_type: "media".to_owned(),
            },
            AudioStreamId {
                stream_type: 100,
                audio_type: "default".to_owned(),
            },
        ]);
        assert_eq!(expected, stopped);
        let keys: HashSet<StreamKey> = engine.streams.lock().keys().cloned().collect();
        assert_eq!(HashSet::from([StreamKey::new(session.id(), 102, "media")]), keys);
        engine.on_session_closed(&session);
    }

    #[test]
    fn a_silent_speech_stream_starts_its_microphone_and_teardown_stops_it() {
        let sink = Arc::new(RecordingSink::default());
        let engine = CarPlayMediaEngine::new(Arc::clone(&sink) as Arc<dyn MediaSink>, true);
        let session = session_of(&FakeSession::new());
        let setup = dict(&[
            ("audioType", Value::from("speechrecognition")),
            ("audioFormat", Value::Int(0x4000_0000)),
            ("streamConnectionID", Value::Int(42)),
            ("dataPort", Value::Int(50_000)),
        ]);
        assert!(engine.on_audio(&session, 100, &setup).is_some());
        wait_for(5, || !sink.microphones.lock().is_empty());
        let (config, uplink) = sink.microphones.lock()[0].clone();
        assert_eq!("127.0.0.1:50000".parse::<SocketAddr>().unwrap(), uplink.destination());
        assert_eq!(20, config.frame_millis);
        assert_eq!(Some(96_000), config.bitrate);
        assert_eq!(AudioCodecKind::Opus, config.codec);
        assert_eq!(
            hkdf_sha512(&secret(), b"DataStream-Salt42", DATASTREAM_INPUT_KEY.as_bytes(), 32),
            config.key
        );
        engine.on_teardown(&session, 100);
        assert_eq!(
            vec![AudioStreamId {
                stream_type: 100,
                audio_type: "speechrecognition".to_owned(),
            }],
            *sink.microphones_stopped.lock()
        );
    }

    fn wants(audio_type: &str, entries: &[(&str, Value)]) -> bool {
        CarPlayMediaEngine::wants_microphone(audio_type, &dict(entries))
    }

    #[test]
    fn calls_and_siri_always_record() {
        assert!(wants("telephony", &[]));
        assert!(wants("speechrecognition", &[]));
    }

    #[test]
    fn app_audio_records_only_when_the_iphone_asks_for_input() {
        let port = ("dataPort", Value::Int(50_000));
        assert!(wants("default", std::slice::from_ref(&port)));
        assert!(wants("compatibility", std::slice::from_ref(&port)));
        assert!(wants("default", &[("input", Value::Bool(true))]));
        assert!(wants("default", &[("input", Value::Int(1)), port.clone()]));
        assert!(!wants("default", &[]));
        assert!(!wants("default", &[("dataPort", Value::Int(0))]));
        assert!(!wants("default", &[("input", Value::Bool(false)), port.clone()]));
        assert!(!wants("default", &[("input", Value::Int(0)), port]));
    }

    #[test]
    fn media_and_alerts_never_record() {
        assert!(!wants("media", &[("dataPort", Value::Int(50_000))]));
        assert!(!wants(
            "alert",
            &[("input", Value::Bool(true)), ("dataPort", Value::Int(50_000))]
        ));
    }

    const CONFIG: [u8; 6] = [0, 0, 0, 1, 0x67, 0x42];
    const FRAME: [u8; 6] = [0, 0, 0, 1, 0x65, 0x11];
    const TIMED_FRAME: [u8; 6] = [0, 0, 0, 1, 0x41, 0x22];

    fn deliver_all(listener: &dyn ScreenStreamListener, codec: VideoCodec) {
        listener.on_codec(codec);
        listener.on_config(&CONFIG);
        listener.on_frame(FRAME.to_vec(), 0, 0);
        listener.on_frame(TIMED_FRAME.to_vec(), 1_234_567_890, 9_876_543_210);
    }

    fn expected(stream_type: i32, codec: VideoCodec) -> Vec<VideoEvent> {
        vec![
            VideoEvent::Codec(stream_type, codec),
            VideoEvent::Config(stream_type, CONFIG.to_vec()),
            VideoEvent::Frame(stream_type, FRAME.to_vec(), 0, 0),
            VideoEvent::Frame(stream_type, TIMED_FRAME.to_vec(), 1_234_567_890, 9_876_543_210),
        ]
    }

    #[test]
    fn current_stream_delivers_every_callback_with_its_type_and_times() {
        let sink = Arc::new(RecordingSink::default());
        let current = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&current);
        let listener = current_screen_listener(111, Arc::clone(&sink) as Arc<dyn MediaSink>, move || {
            flag.load(Ordering::SeqCst)
        });
        deliver_all(&listener, VideoCodec::H265);
        assert_eq!(expected(111, VideoCodec::H265), sink.take_video());
    }

    #[test]
    fn replaced_stream_delivers_nothing() {
        let sink = Arc::new(RecordingSink::default());
        let current = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&current);
        let listener = current_screen_listener(110, Arc::clone(&sink) as Arc<dyn MediaSink>, move || {
            flag.load(Ordering::SeqCst)
        });
        deliver_all(&listener, VideoCodec::H264);
        assert_eq!(expected(110, VideoCodec::H264), sink.take_video());

        current.store(false, Ordering::SeqCst);
        deliver_all(&listener, VideoCodec::H264);

        assert!(sink.take_video().is_empty());
    }

    #[test]
    fn currency_is_checked_at_each_delivery_not_once() {
        let sink = Arc::new(RecordingSink::default());
        let current = Arc::new(AtomicBool::new(true));
        let checks = Arc::new(AtomicUsize::new(0));
        let (flag, counter) = (Arc::clone(&current), Arc::clone(&checks));
        let listener = current_screen_listener(110, Arc::clone(&sink) as Arc<dyn MediaSink>, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            flag.load(Ordering::SeqCst)
        });

        listener.on_codec(VideoCodec::H264);
        listener.on_config(&CONFIG);
        current.store(false, Ordering::SeqCst);
        listener.on_frame(FRAME.to_vec(), 0, 0);
        listener.on_frame(TIMED_FRAME.to_vec(), 1, 2);

        assert_eq!(4, checks.load(Ordering::SeqCst));
        assert_eq!(
            vec![
                VideoEvent::Codec(110, VideoCodec::H264),
                VideoEvent::Config(110, CONFIG.to_vec())
            ],
            sink.take_video()
        );
    }

    fn screen_listener_of(engine: &CarPlayMediaEngine, key: &StreamKey) -> Arc<dyn ScreenStreamListener> {
        Arc::clone(engine.screen_listeners.lock().get(key).unwrap())
    }

    #[test]
    fn on_screen_stops_the_replaced_streams_listener_for_the_same_key() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        let main_key = StreamKey::new(session.id(), 110, "");
        let cluster_key = StreamKey::new(session.id(), 111, "");

        let connection = |id: i64| dict(&[("streamConnectionID", Value::Int(id))]);
        assert!(engine.on_screen(&session, 110, &connection(1)).is_some());
        let first = token_of(&engine, &main_key);
        let first_listener = screen_listener_of(&engine, &main_key);
        deliver_all(first_listener.as_ref(), VideoCodec::H265);
        assert_eq!(expected(110, VideoCodec::H265), sink.take_video());

        assert!(engine.on_screen(&session, 111, &connection(3)).is_some());
        let cluster_listener = screen_listener_of(&engine, &cluster_key);

        assert!(engine.on_screen(&session, 110, &connection(2)).is_some());
        assert_ne!(first, token_of(&engine, &main_key));
        let second_listener = screen_listener_of(&engine, &main_key);

        deliver_all(first_listener.as_ref(), VideoCodec::H265);
        assert!(sink.take_video().is_empty());

        deliver_all(second_listener.as_ref(), VideoCodec::H264);
        assert_eq!(expected(110, VideoCodec::H264), sink.take_video());
        deliver_all(cluster_listener.as_ref(), VideoCodec::H265);
        assert_eq!(expected(111, VideoCodec::H265), sink.take_video());
        engine.on_session_closed(&session);
    }

    #[test]
    fn only_the_current_main_streams_rendered_frame_marks_the_session_ready() {
        let sink = Arc::new(RecordingSink::default());
        let fake = FakeSession::new();
        let session = session_of(&fake);
        let engine = engine_with(&sink);
        let diagnostic = |stream_type: i32| Arc::clone(sink.diagnostics.lock().get(&stream_type).unwrap());
        let connection = |id: i64| dict(&[("streamConnectionID", Value::Int(id))]);

        engine.on_screen(&session, 111, &connection(1)).unwrap();
        diagnostic(111)("first frame rendered");
        assert!(!fake.has_rendered_main_frame());
        assert_eq!(0, fake.rendered.load(Ordering::SeqCst));

        engine.on_screen(&session, 110, &connection(2)).unwrap();
        let replaced = diagnostic(110);
        engine.on_screen(&session, 110, &connection(3)).unwrap();
        replaced("first frame rendered");
        assert!(!fake.has_rendered_main_frame());
        diagnostic(110)("decoder configured");
        assert!(!fake.has_rendered_main_frame());
        diagnostic(110)("first frame rendered");
        assert!(fake.has_rendered_main_frame());
        assert_eq!(1, fake.rendered.load(Ordering::SeqCst));

        session.close();
        assert!(!fake.has_rendered_main_frame());
        diagnostic(110)("first frame rendered");
        assert_eq!(1, fake.rendered.load(Ordering::SeqCst));
        engine.on_session_closed(&session);
    }

    #[test]
    fn recovery_requests_a_keyframe_and_the_cluster_names_its_screen() {
        let sink = Arc::new(RecordingSink::default());
        let fake = FakeSession::new();
        let session = session_of(&fake);
        let engine = engine_with(&sink);
        let connection = |id: i64| dict(&[("streamConnectionID", Value::Int(id))]);
        engine.on_screen(&session, 110, &connection(1)).unwrap();
        engine.on_screen(&session, 111, &connection(2)).unwrap();
        let recovery = |stream_type: i32| Arc::clone(sink.recovery.lock().get(&stream_type).unwrap());

        recovery(110)();
        recovery(111)();

        let mut cluster_params = Dict::new();
        cluster_params.insert("uuid".to_owned(), Value::from(AirPlayInfoPlist::ALT_UUID));
        assert_eq!(
            vec![
                dict(&[("type", Value::from("forceKeyFrame"))]),
                dict(&[
                    ("type", Value::from("forceKeyFrame")),
                    ("params", Value::Dict(cluster_params))
                ]),
            ],
            *fake.commands.lock()
        );
        engine.on_teardown(&session, 110);
        recovery(110)();
        assert_eq!(2, fake.commands.lock().len());
        engine.on_session_closed(&session);
    }

    fn sealed_screen_frame(key: &[u8], counter: u64, nal: &[u8]) -> Vec<u8> {
        let mut plain = (nal.len() as u32).to_be_bytes().to_vec();
        plain.extend_from_slice(nal);
        let mut message = vec![0u8; 128];
        message[0..4].copy_from_slice(&((plain.len() + 16) as u32).to_le_bytes());
        let sealed = chacha_seal(key, &nonce64(counter), &plain, &message);
        message.extend_from_slice(&sealed);
        message
    }

    #[test]
    fn a_sealed_frame_reaches_the_sink_as_annex_b_until_teardown() {
        let sink = Arc::new(RecordingSink::default());
        let (frames, received): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = unbounded();
        sink.frames.set(frames).unwrap();
        let session = session_of(&FakeSession::new());
        let engine = engine_with(&sink);

        let port = engine
            .on_screen(&session, 110, &dict(&[("streamConnectionID", Value::Int(-1))]))
            .unwrap();
        assert_eq!(vec![(110, true)], *sink.screen_active.lock());
        let key = hkdf_sha512(
            &secret(),
            b"DataStream-Salt18446744073709551615",
            DATASTREAM_OUTPUT_KEY.as_bytes(),
            32,
        );
        let mut socket = TcpStream::connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap();
        socket.write_all(&sealed_screen_frame(&key, 0, &[0x65, 0x11])).unwrap();
        assert_eq!(
            vec![0, 0, 0, 1, 0x65, 0x11],
            received.recv_timeout(Duration::from_secs(5)).unwrap()
        );

        engine.on_teardown(&session, 110);
        assert_eq!(vec![(110, true), (110, false)], *sink.screen_active.lock());
        let _ = socket.write_all(&sealed_screen_frame(&key, 1, &[0x41, 0x22]));
        assert!(received.recv_timeout(Duration::from_millis(700)).is_err());
        assert!(!session.is_closed());
    }

    #[test]
    fn the_iap_tunnel_is_handed_to_the_handler_after_the_setup_response() {
        let iap = dict(&[
            ("clientTypeUUID", Value::from(IAP_DATASTREAM_UUID.to_lowercase())),
            ("seed", Value::Int(7)),
            ("streamConnectionID", Value::Int(-1)),
        ]);
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let attached = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attached);
        engine.set_iap_tunnel_handler(Some(Arc::new(move |_stream| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        })));
        let session = session_of(&FakeSession::new());
        let response = engine.on_data_stream(&session, &iap).unwrap();
        assert_eq!(Some(&Value::Int(130)), response.get("type"));
        assert_eq!(Some(&Value::Int(1)), response.get("streamID"));
        assert_eq!(Some(&Value::UInt(u64::MAX)), response.get("streamConnectionID"));
        assert!(
            response
                .get("dataPort")
                .and_then(Value::as_i64)
                .is_some_and(|port| port > 0)
        );
        assert_eq!(0, attached.load(Ordering::SeqCst));
        engine.on_setup_response_sent(&session);
        engine.on_setup_response_sent(&session);
        assert_eq!(1, attached.load(Ordering::SeqCst));
        assert!(!session.is_closed());

        engine.set_iap_tunnel_handler(Some(Arc::new(|_stream| false)));
        let rejected = session_of(&FakeSession::new());
        assert!(engine.on_data_stream(&rejected, &iap).is_some());
        engine.on_setup_response_sent(&rejected);
        assert!(rejected.is_closed());
        engine.on_session_closed(&session);
    }

    fn iap_setup() -> Dict {
        dict(&[
            ("clientTypeUUID", Value::from(IAP_DATASTREAM_UUID.to_lowercase())),
            ("seed", Value::Int(7)),
            ("streamConnectionID", Value::Int(5)),
        ])
    }

    #[test]
    fn the_handed_off_iap_stream_closes_on_teardown_without_keeping_its_session_alive() {
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let handed: Arc<Mutex<Option<Arc<dyn DuplexStream>>>> = Arc::default();
        let slot = Arc::clone(&handed);
        engine.set_iap_tunnel_handler(Some(Arc::new(move |stream| {
            *slot.lock() = Some(stream);
            true
        })));
        let fake = FakeSession::new();
        let weak = Arc::downgrade(&fake);
        let session = session_of(&fake);
        drop(fake);
        assert!(engine.on_data_stream(&session, &iap_setup()).is_some());
        engine.on_setup_response_sent(&session);
        let stream = handed.lock().clone().unwrap();
        assert_eq!(None, stream.recv(16, 0).unwrap());

        engine.on_teardown(&session, STREAM_TYPE_DATA);
        assert_eq!(Some(Vec::new()), stream.recv(16, 1_000).unwrap());
        assert!(stream.send(&[1]).is_err());
        assert!(!session.is_closed());

        engine.on_session_closed(&session);
        drop(session);
        assert!(weak.upgrade().is_none(), "the iAP stream kept its session alive");
    }

    #[derive(Default)]
    struct ListenRecorder {
        binds: Mutex<Vec<SocketAddr>>,
    }

    impl NetStack for ListenRecorder {
        fn tcp_listen(&self, addr: SocketAddr) -> std::io::Result<Box<dyn cars_core::net::TcpListen>> {
            self.binds.lock().push(addr);
            OsNetStack::new().tcp_listen(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        }

        fn tcp_connect(
            &self,
            local: Option<cars_core::net::ScopedAddress>,
            remote: SocketAddr,
            timeout_millis: u64,
        ) -> std::io::Result<Box<dyn cars_core::net::TcpConn>> {
            OsNetStack::new().tcp_connect(local, remote, timeout_millis)
        }

        fn udp_bind(&self, addr: SocketAddr) -> std::io::Result<Box<dyn cars_core::net::UdpSock>> {
            OsNetStack::new().udp_bind(addr)
        }
    }

    #[test]
    fn iap_and_video_settings_listeners_bind_the_scoped_local_address() {
        let net = Arc::new(ListenRecorder::default());
        let local = ScopedAddress::new(IpAddr::V6("fe80::2".parse().unwrap()), 9);
        let mut fake = Arc::into_inner(FakeSession::build(Some(secret()), true)).unwrap();
        fake.net = Arc::clone(&net) as Arc<dyn NetStack>;
        fake.scoped_local = Some(local);
        let session = session_of(&Arc::new(fake));
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        engine.set_iap_tunnel_handler(Some(Arc::new(|_stream| true)));

        assert!(engine.on_data_stream(&session, &iap_setup()).is_some());
        assert_eq!(Some(&local.socket_addr(0)), net.binds.lock().first());

        let settings = dict(&[
            ("clientTypeUUID", Value::from(VideoInCar::SETTINGS_CHANNEL_UUID)),
            ("seed", Value::Int(7)),
            ("streamConnectionID", Value::Int(6)),
        ]);
        assert!(engine.on_data_stream(&session, &settings).is_some());
        assert_eq!(Some(&local.socket_addr(0)), net.binds.lock().last());
        engine.on_session_closed(&session);
    }

    #[test]
    fn closing_the_ducking_session_restores_the_other_audio() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let ducking = session_of(&FakeSession::new());
        let other = session_of(&FakeSession::new());
        engine.on_audio_duck(&ducking, true, &Dict::new());
        engine.on_session_closed(&other);
        engine.on_session_closed(&ducking);
        engine.on_session_closed(&ducking);
        assert_eq!(vec![true, false], *sink.ducks.lock());
    }

    fn speech_setup(port: i64) -> Dict {
        dict(&[
            ("audioType", Value::from("speechrecognition")),
            ("audioFormat", Value::Int(0x4000_0000)),
            ("streamConnectionID", Value::Int(42)),
            ("dataPort", Value::Int(port)),
        ])
    }

    fn audio_id(stream_type: i32, audio_type: &str) -> AudioStreamId {
        AudioStreamId {
            stream_type,
            audio_type: audio_type.to_owned(),
        }
    }

    fn microphone_engine(sink: &Arc<RecordingSink>) -> Arc<CarPlayMediaEngine> {
        CarPlayMediaEngine::new(Arc::clone(sink) as Arc<dyn MediaSink>, true)
    }

    fn feedback_types(engine: &CarPlayMediaEngine, session: &Session) -> Vec<i64> {
        let Some(feedback) = engine.on_feedback(session) else {
            return Vec::new();
        };
        let Some(Value::Array(streams)) = feedback.get("streams") else {
            return Vec::new();
        };
        let mut types: Vec<i64> = streams
            .iter()
            .filter_map(|stream| match stream {
                Value::Dict(entry) => entry.get("type").and_then(Value::as_i64),
                _ => None,
            })
            .collect();
        types.sort_unstable();
        types
    }

    fn audio_listener_of(
        engine: &Arc<CarPlayMediaEngine>,
        session: &Session,
        stream_type: i32,
        audio_type: &str,
    ) -> EngineAudioListener {
        let key = StreamKey::new(session.id(), stream_type, audio_type);
        let format = AudioStreamCodec::from_format_bits(0x8000, stream_type, audio_type);
        EngineAudioListener {
            meta: Arc::clone(engine.audio_meta.lock().get(&key).unwrap()),
            engine: Arc::downgrade(engine),
            owner: Owner {
                session: session.id(),
                token: token_of(engine, &key).unwrap(),
            },
            sink: Arc::clone(&engine.sink),
            id: audio_id(stream_type, audio_type),
            format,
            microphone_start: None,
            delivery: Arc::default(),
            clock_probe: RtpClockProbe::new(),
            session: Arc::downgrade(session),
            format_bits: 0x8000,
            microphone_clock_hz: None,
        }
    }

    #[test]
    fn a_late_close_leaves_another_sessions_microphone_and_feedback_alone() {
        let sink = Arc::new(RecordingSink::default());
        let engine = microphone_engine(&sink);
        let closing = session_of(&FakeSession::new());
        let live = session_of(&FakeSession::new());
        assert!(engine.on_audio(&closing, 102, &audio_setup("media")).is_some());
        assert!(engine.on_audio(&live, 100, &speech_setup(50_000)).is_some());
        assert_eq!(vec![100], feedback_types(&engine, &live));
        assert_eq!(vec![102], feedback_types(&engine, &closing));
        sink.stopped.lock().clear();

        engine.on_session_closed(&closing);
        closing.close();

        assert_eq!(vec![audio_id(102, "media")], *sink.stopped.lock());
        assert!(sink.microphones_stopped.lock().is_empty());
        assert_eq!(None, engine.on_feedback(&closing));
        assert_eq!(vec![100], feedback_types(&engine, &live));
        wait_for(5, || !sink.microphones.lock().is_empty());
        assert_eq!(50_000, sink.microphones.lock()[0].1.destination().port());

        engine.on_teardown(&live, 100);
        assert_eq!(
            vec![audio_id(100, "speechrecognition")],
            *sink.microphones_stopped.lock()
        );
        assert_eq!(None, engine.on_feedback(&live));
        engine.on_session_closed(&live);
    }

    #[test]
    fn a_stale_session_cannot_stop_audio_another_session_now_renders() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let stale = session_of(&FakeSession::new());
        let current = session_of(&FakeSession::new());
        assert!(engine.on_audio(&stale, 100, &audio_setup("media")).is_some());
        let stale_listener = audio_listener_of(&engine, &stale, 100, "media");
        assert!(engine.on_audio(&current, 100, &audio_setup("media")).is_some());
        let current_listener = audio_listener_of(&engine, &current, 100, "media");
        sink.stopped.lock().clear();
        sink.events.lock().clear();

        stale_listener.on_started(1);
        stale_listener.on_rtp(&[0x80, 0, 0, 1], 2);
        current_listener.on_started(10);
        current_listener.on_rtp(&[0x80, 0, 0, 1], 11);
        assert_eq!(vec!["start:10".to_owned(), "rtp:11".to_owned()], sink.events());

        engine.on_teardown(&stale, 100);
        engine.on_session_closed(&stale);
        assert!(sink.stopped.lock().is_empty());
        current_listener.on_rtp(&[0x80, 0, 0, 2], 12);
        assert_eq!(Some("rtp:12".to_owned()), sink.events().last().cloned());

        engine.on_teardown(&current, 100);
        assert_eq!(vec![audio_id(100, "media")], *sink.stopped.lock());
        engine.on_session_closed(&current);
    }

    #[test]
    fn a_replaced_sessions_microphone_neither_starts_nor_stops_the_new_owners() {
        let sink = Arc::new(RecordingSink::default());
        let engine = microphone_engine(&sink);
        let stale = session_of(&FakeSession::new());
        let current = session_of(&FakeSession::new());
        assert!(engine.on_audio(&stale, 100, &speech_setup(50_000)).is_some());
        assert!(engine.on_audio(&current, 100, &speech_setup(50_001)).is_some());
        assert_eq!(
            vec![audio_id(100, "speechrecognition")],
            *sink.microphones_stopped.lock()
        );
        sink.microphones_stopped.lock().clear();

        wait_for(5, || !sink.microphones.lock().is_empty());
        std::thread::sleep(Duration::from_millis(200));
        let ports: Vec<u16> = sink
            .microphones
            .lock()
            .iter()
            .map(|(_, uplink)| uplink.destination().port())
            .collect();
        assert_eq!(vec![50_001], ports);

        engine.on_teardown(&stale, 100);
        engine.on_session_closed(&stale);
        assert!(sink.microphones_stopped.lock().is_empty());

        engine.on_teardown(&current, 100);
        assert_eq!(
            vec![audio_id(100, "speechrecognition")],
            *sink.microphones_stopped.lock()
        );
        engine.on_session_closed(&current);
    }

    #[test]
    fn a_stale_screen_cannot_deliver_or_deactivate_the_screen_another_session_owns() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let stale_fake = FakeSession::new();
        let stale = session_of(&stale_fake);
        let current_fake = FakeSession::new();
        let current = session_of(&current_fake);
        let connection = dict(&[("streamConnectionID", Value::Int(1))]);
        engine.on_screen(&stale, 110, &connection).unwrap();
        let stale_listener = screen_listener_of(&engine, &StreamKey::new(stale.id(), 110, ""));
        let stale_recovery = Arc::clone(sink.recovery.lock().get(&110).unwrap());
        engine.on_screen(&current, 110, &connection).unwrap();
        let current_listener = screen_listener_of(&engine, &StreamKey::new(current.id(), 110, ""));
        assert_eq!(vec![(110, true), (110, true)], *sink.screen_active.lock());

        deliver_all(stale_listener.as_ref(), VideoCodec::H264);
        assert!(sink.take_video().is_empty());
        stale_recovery();
        assert!(stale_fake.commands.lock().is_empty());
        deliver_all(current_listener.as_ref(), VideoCodec::H265);
        assert_eq!(expected(110, VideoCodec::H265), sink.take_video());

        engine.on_teardown(&stale, 110);
        engine.on_session_closed(&stale);
        stale_listener.on_closed(None);
        assert_eq!(vec![(110, true), (110, true)], *sink.screen_active.lock());
        sink.recovery.lock().get(&110).unwrap()();
        assert_eq!(1, current_fake.commands.lock().len());

        engine.on_teardown(&current, 110);
        assert_eq!(vec![(110, true), (110, true), (110, false)], *sink.screen_active.lock());
        engine.on_session_closed(&current);
    }

    #[test]
    fn only_the_ducking_session_can_restore_the_other_audio() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let first = session_of(&FakeSession::new());
        let second = session_of(&FakeSession::new());
        engine.on_audio_duck(&first, true, &Dict::new());
        engine.on_audio_duck(&second, true, &Dict::new());
        engine.on_audio_duck(&first, false, &Dict::new());
        engine.on_session_closed(&first);
        assert_eq!(vec![true, true], *sink.ducks.lock());
        engine.on_audio_duck(&second, false, &Dict::new());
        engine.on_audio_duck(&second, false, &Dict::new());
        engine.on_session_closed(&second);
        assert_eq!(vec![true, true, false], *sink.ducks.lock());
    }

    #[test]
    fn a_microphone_start_callback_may_tear_its_stream_down() {
        let sink = Arc::new(RecordingSink::default());
        let engine = microphone_engine(&sink);
        let session = session_of(&FakeSession::new());
        {
            let engine = Arc::downgrade(&engine);
            let session = Arc::downgrade(&session);
            let hook: Hook = Box::new(move || {
                if let (Some(engine), Some(session)) = (engine.upgrade(), session.upgrade()) {
                    engine.on_teardown(&session, 100);
                }
            });
            assert!(sink.on_microphone.set(hook).is_ok());
        }
        assert!(engine.on_audio(&session, 100, &speech_setup(50_000)).is_some());
        wait_for(5, || !sink.microphones_stopped.lock().is_empty());
        assert_eq!(1, sink.microphones.lock().len());
        assert_eq!(
            vec![audio_id(100, "speechrecognition")],
            *sink.microphones_stopped.lock()
        );
        assert!(engine.streams.lock().is_empty());
    }

    #[test]
    fn a_stop_callback_may_reenter_the_engine_and_its_calls_follow_in_order() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        engine
            .on_screen(&session, 110, &dict(&[("streamConnectionID", Value::Int(1))]))
            .unwrap();
        assert!(engine.on_audio(&session, 100, &audio_setup("media")).is_some());
        sink.stopped.lock().clear();
        let reentered = Arc::new(AtomicBool::new(false));
        {
            let engine = Arc::downgrade(&engine);
            let session = Arc::downgrade(&session);
            let reentered = Arc::clone(&reentered);
            let hook: Hook = Box::new(move || {
                if !reentered.swap(true, Ordering::SeqCst)
                    && let (Some(engine), Some(session)) = (engine.upgrade(), session.upgrade())
                {
                    engine.on_teardown(&session, 110);
                    engine.on_audio_duck(&session, true, &Dict::new());
                }
            });
            assert!(sink.on_stop.set(hook).is_ok());
        }
        let (done, finished) = unbounded();
        {
            let engine = Arc::clone(&engine);
            let session = Arc::clone(&session);
            std::thread::spawn(move || {
                engine.on_teardown(&session, 100);
                done.send(()).unwrap();
            });
        }
        assert!(finished.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(vec![audio_id(100, "media")], *sink.stopped.lock());
        assert_eq!(vec![(110, true), (110, false)], *sink.screen_active.lock());
        assert_eq!(vec![true], *sink.ducks.lock());
        engine.on_session_closed(&session);
    }

    fn hold_delivery(engine: &Arc<CarPlayMediaEngine>, sink: &Arc<RecordingSink>, session: &Session) -> Sender<()> {
        let (holding, held) = unbounded();
        let (release, released) = unbounded::<()>();
        let first = AtomicBool::new(true);
        let hook: Hook = Box::new(move || {
            if first.swap(false, Ordering::SeqCst) {
                holding.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        });
        assert!(sink.on_duck.set(hook).is_ok());
        let (engine, session) = (Arc::clone(engine), Arc::clone(session));
        std::thread::spawn(move || engine.on_audio_duck(&session, true, &Dict::new()));
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        release
    }

    #[test]
    fn a_start_deferred_behind_another_delivery_keeps_its_first_packets_and_precedes_the_teardown_stop() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        assert!(engine.on_audio(&session, 100, &audio_setup("telephony")).is_some());
        let listener = audio_listener_of(&engine, &session, 100, "telephony");
        sink.events.lock().clear();
        sink.stopped.lock().clear();
        let release = hold_delivery(&engine, &sink, &session);

        listener.on_started(5);
        listener.on_rtp(&[0x80, 0, 0, 1], 5);
        listener.on_rtp(&[0x80, 0, 0, 2], 6);
        assert!(sink.events().is_empty());
        let (done, finished) = unbounded();
        {
            let (engine, session) = (Arc::clone(&engine), Arc::clone(&session));
            std::thread::spawn(move || {
                engine.on_teardown(&session, 100);
                done.send(()).unwrap();
            });
        }
        wait_for(5, || engine.sink_calls.queue.lock().len() == 4);
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();

        assert_eq!(vec!["start:5", "rtp:5", "rtp:6", "stop"], sink.events());
        listener.on_rtp(&[0x80, 0, 0, 3], 7);
        assert_eq!(4, sink.events().len());
        engine.on_session_closed(&session);
    }

    #[test]
    fn rtp_goes_straight_to_the_sink_once_the_deferred_start_and_its_packets_are_delivered() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        assert!(engine.on_audio(&session, 100, &audio_setup("media")).is_some());
        let listener = audio_listener_of(&engine, &session, 100, "media");
        sink.events.lock().clear();
        let release = hold_delivery(&engine, &sink, &session);
        listener.on_started(1);
        listener.on_rtp(&[0x80, 0, 0, 1], 1);
        release.send(()).unwrap();
        wait_for(5, || listener.delivery.pending.load(Ordering::SeqCst) == 0);

        listener.on_rtp(&[0x80, 0, 0, 2], 2);
        assert_eq!(vec!["start:1", "rtp:1", "rtp:2"], sink.events());
        assert!(engine.sink_calls.queue.lock().is_empty());
        engine.on_session_closed(&session);
    }

    #[test]
    fn a_start_missed_before_the_setup_claimed_the_renderer_goes_out_with_the_next_packet() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        assert!(engine.on_audio(&session, 100, &audio_setup("media")).is_some());
        let listener = audio_listener_of(&engine, &session, 100, "media");
        sink.events.lock().clear();
        let claim = engine.owners.lock().audio.remove(&listener.id).unwrap();

        listener.on_started(1);
        listener.on_rtp(&[0x80, 0, 0, 1], 1);
        assert!(sink.events().is_empty());
        engine.owners.lock().audio.insert(listener.id.clone(), claim);
        listener.on_rtp(&[0x80, 0, 0, 2], 2);
        listener.on_rtp(&[0x80, 0, 0, 3], 3);
        assert_eq!(vec!["start:1", "rtp:2", "rtp:3"], sink.events());
        engine.on_session_closed(&session);
    }

    #[test]
    fn a_start_callback_on_the_stream_thread_may_tear_its_stream_down() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let session = session_of(&FakeSession::new());
        assert!(engine.on_audio(&session, 100, &audio_setup("telephony")).is_some());
        sink.events.lock().clear();
        {
            let engine = Arc::downgrade(&engine);
            let session = Arc::downgrade(&session);
            let hook: Hook = Box::new(move || {
                if let (Some(engine), Some(session)) = (engine.upgrade(), session.upgrade()) {
                    engine.on_teardown(&session, 100);
                }
            });
            assert!(sink.on_start.set(hook).is_ok());
        }
        let listener = Arc::new(audio_listener_of(&engine, &session, 100, "telephony"));
        let (done, finished) = unbounded();
        {
            let listener = Arc::clone(&listener);
            std::thread::spawn(move || {
                listener.on_started(1);
                listener.on_rtp(&[0x80, 0, 0, 1], 1);
                done.send(()).unwrap();
            });
        }
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(vec!["start:1", "stop"], sink.events());
        assert!(engine.streams.lock().is_empty());
    }

    #[test]
    fn each_microphone_uplink_carries_its_own_sessions_network_and_scoped_peer() {
        let sink = Arc::new(RecordingSink::default());
        let engine = microphone_engine(&sink);
        let usb: Arc<dyn NetStack> = Arc::new(OsNetStack::new());
        let wifi: Arc<dyn NetStack> = Arc::new(OsNetStack::new());
        let link_local: Ipv6Addr = "fe80::1c2:3ff:fe04:506".parse().unwrap();
        let wired = session_of(&FakeSession::reached_over(
            Arc::clone(&usb),
            ScopedAddress::new(IpAddr::V6(link_local), 9),
        ));
        let wireless = session_of(&FakeSession::reached_over(
            Arc::clone(&wifi),
            ScopedAddress::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)), 9),
        ));
        assert!(engine.on_audio(&wired, 100, &speech_setup(50_000)).is_some());
        let mut app_setup = audio_setup("default");
        app_setup.insert("dataPort".to_owned(), Value::Int(50_001));
        assert!(engine.on_audio(&wireless, 100, &app_setup).is_some());
        wait_for(5, || sink.microphones.lock().len() == 2);

        let uplinks: HashMap<String, MicrophoneUplink> = sink
            .microphones
            .lock()
            .iter()
            .map(|(config, uplink)| (config.audio_type.clone(), uplink.clone()))
            .collect();
        let speech = &uplinks["speechrecognition"];
        assert!(Arc::ptr_eq(speech.net(), &usb));
        assert_eq!(
            SocketAddr::V6(std::net::SocketAddrV6::new(link_local, 50_000, 0, 9)),
            speech.destination()
        );
        let app = &uplinks["default"];
        assert!(Arc::ptr_eq(app.net(), &wifi));
        assert_eq!("192.0.2.7:50001".parse::<SocketAddr>().unwrap(), app.destination());
        engine.on_session_closed(&wired);
        engine.on_session_closed(&wireless);
    }

    fn valid_setup() -> Dict {
        dict(&[
            ("type", Value::Int(103)),
            ("shk", Value::Data(vec![0; 32])),
            ("audioFormat", Value::Int(0x80_0000)),
            ("ct", Value::Int(4)),
            ("spf", Value::Int(1024)),
            ("streamConnectionID", Value::Int(1)),
        ])
    }

    fn with(mut setup: Dict, key: &str, value: Value) -> Dict {
        setup.insert(key.to_owned(), value);
        setup
    }

    fn send_buffered_frame(socket: &mut TcpStream, sequence: u16, timestamp: u32) {
        let mut header = vec![0x80, 0x60];
        header.extend_from_slice(&sequence.to_be_bytes());
        header.extend_from_slice(&timestamp.to_be_bytes());
        header.extend_from_slice(&[0; 4]);
        let tail = u64::from(sequence).to_be_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&tail);
        let encrypted = chacha_seal(&[0; 32], &nonce, &[0x21], &header[4..12]);
        let mut body = header;
        body.extend_from_slice(&encrypted);
        body.extend_from_slice(&tail);
        let mut frame = ((body.len() + 2) as u16).to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        socket.write_all(&frame).unwrap();
        socket.flush().unwrap();
    }

    fn connect(setup: &Dict) -> TcpStream {
        let port = setup.get("dataPort").and_then(Value::as_i64).unwrap() as u16;
        TcpStream::connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap()
    }

    fn rate(rate: Value, rtp_time: i64) -> Dict {
        dict(&[("rate", rate), ("rtpTime", Value::Int(rtp_time))])
    }

    fn registered(engine: &CarPlayMediaEngine, session: &Session) -> bool {
        engine.buffered.lock().streams.contains_key(&session.id())
    }

    #[test]
    fn rejected_replacement_preserves_the_existing_buffered_stream() {
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let session = session_of(&FakeSession::new());
        let first = engine.on_buffered_audio(&session, &valid_setup()).unwrap();
        assert_eq!(
            None,
            engine.on_buffered_audio(&session, &with(valid_setup(), "shk", Value::Data(vec![0; 8])))
        );
        assert_eq!(
            None,
            engine.on_buffered_audio(&session, &with(valid_setup(), "spf", Value::Int(960)))
        );
        drop(connect(&first));
        let feedback = engine.on_feedback(&session).unwrap();
        let streams = feedback.get("streams").and_then(Value::as_array).unwrap();
        assert_eq!(1, streams.len());
        assert_eq!(Some(&Value::Int(103)), streams[0].get("type"));
        session.close();
        engine.on_session_closed(&session);
    }

    #[test]
    fn missing_or_invalid_rate_cannot_start_a_valid_stream() {
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let session = session_of(&FakeSession::new());
        assert!(engine.on_buffered_audio(&session, &valid_setup()).is_some());
        assert_eq!(
            None,
            engine.on_buffered_audio_control(&session, "SETRATE", &Dict::new())
        );
        assert_eq!(
            None,
            engine.on_buffered_audio_control(&session, "SETRATEANCHORTIME", &dict(&[("rate", Value::Int(2))]))
        );
        assert_eq!(
            None,
            engine.on_buffered_audio_control(&session, "GETANCHOR", &Dict::new())
        );
        assert_eq!(
            Some(&Value::Int(1)),
            engine
                .on_buffered_audio_control(&session, "SETRATE", &rate(Value::Int(1), 1024))
                .unwrap()
                .get("rate")
        );
        assert_eq!(
            None,
            engine.on_buffered_audio_control(&session, "SETRATEANCHORTIME", &dict(&[("rate", Value::Real(0.5))]))
        );
        assert_eq!(
            Some(&Value::Int(1)),
            engine
                .on_buffered_audio_control(&session, "GETANCHOR", &Dict::new())
                .unwrap()
                .get("rate")
        );
        session.close();
        engine.on_session_closed(&session);
    }

    #[test]
    fn replacing_the_session_closes_old_preload_and_late_old_cleanup_cannot_stop_the_new_output() {
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let old = session_of(&FakeSession::new());
        let replacement = session_of(&FakeSession::new());
        let old_setup = engine.on_buffered_audio(&old, &valid_setup()).unwrap();
        let mut old_socket = connect(&old_setup);
        send_buffered_frame(&mut old_socket, 0, 1024);
        engine.on_buffered_audio_control(&old, "SETRATE", &rate(Value::Int(1), 1024));
        wait_for(10, || sink.events().contains(&"rtp:1024".to_owned()));

        let new_setup = engine.on_buffered_audio(&replacement, &valid_setup()).unwrap();
        old_socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(
            0,
            old_socket.read(&mut byte).unwrap(),
            "The retired TCP preload must be cancelled"
        );

        let mut new_socket = connect(&new_setup);
        send_buffered_frame(&mut new_socket, 1, 100_000);
        engine.on_buffered_audio_control(&replacement, "SETRATE", &rate(Value::Int(1), 100_000));
        wait_for(10, || sink.events().contains(&"rtp:100000".to_owned()));
        let started = sink.events().iter().position(|event| event == "start:100000").unwrap();
        assert_eq!(
            None,
            engine.on_buffered_audio_control(&old, "SETRATEANCHORTIME", &dict(&[("rate", Value::Int(0))]))
        );
        engine.on_teardown(&old, 103);
        old.close();
        send_buffered_frame(&mut new_socket, 2, 101_024);
        wait_for(10, || sink.events().contains(&"rtp:101024".to_owned()));
        assert!(
            sink.events()[started..].iter().all(|event| event != "stop"),
            "Late old cleanup stopped the replacement renderer"
        );
        assert_eq!(
            Some(&Value::Int(1)),
            engine
                .on_buffered_audio_control(&replacement, "GETANCHOR", &Dict::new())
                .unwrap()
                .get("rate")
        );
        replacement.close();
        engine.on_session_closed(&replacement);
    }

    #[test]
    fn a_retired_session_cannot_reclaim_the_buffered_renderer_with_a_late_setup() {
        let engine = engine_with(&Arc::new(RecordingSink::default()));
        let old = session_of(&FakeSession::new());
        let replacement = session_of(&FakeSession::new());
        assert!(engine.on_buffered_audio(&old, &valid_setup()).is_some());
        assert!(engine.on_buffered_audio(&replacement, &valid_setup()).is_some());
        assert_eq!(None, engine.on_buffered_audio(&old, &valid_setup()));
        old.close();
        assert_eq!(None, engine.on_buffered_audio(&old, &valid_setup()));
        assert!(engine.on_feedback(&replacement).is_some());
        replacement.close();
        engine.on_session_closed(&replacement);
    }

    struct Latch {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Latch {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                changed: Condvar::new(),
            })
        }

        fn count_down(&self) {
            *self.open.lock() = true;
            self.changed.notify_all();
        }

        fn wait(&self, seconds: u64) -> bool {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            let mut open = self.open.lock();
            while !*open {
                if self.changed.wait_until(&mut open, deadline).timed_out() {
                    break;
                }
            }
            *open
        }
    }

    fn spawn_setup(engine: &Arc<CarPlayMediaEngine>, session: &Session) -> Receiver<Option<Dict>> {
        let (done, result) = unbounded();
        let engine = Arc::clone(engine);
        let session = Arc::clone(session);
        std::thread::spawn(move || {
            let _ = done.send(engine.on_buffered_audio(&session, &valid_setup()));
        });
        result
    }

    #[test]
    fn replacement_waits_for_delivery_without_holding_the_engine_lock_across_a_reentrant_callback() {
        let entered = Latch::new();
        let release = Latch::new();
        let reentered = Arc::new(AtomicBool::new(false));
        let hold_timed_out = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let old = session_of(&FakeSession::new());
        {
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            let (reentered, hold_timed_out) = (Arc::clone(&reentered), Arc::clone(&hold_timed_out));
            let (engine, old) = (Arc::downgrade(&engine), Arc::clone(&old));
            let hook: Hook = Box::new(move || {
                entered.count_down();
                if !release.wait(30) {
                    hold_timed_out.store(true, Ordering::SeqCst);
                    return;
                }
                let engine = engine.upgrade().unwrap();
                reentered.store(
                    engine
                        .on_buffered_audio_control(&old, "GETANCHOR", &Dict::new())
                        .is_none(),
                    Ordering::SeqCst,
                );
            });
            assert!(sink.on_rtp.set(hook).is_ok());
        }
        let replacement = session_of(&FakeSession::new());
        let third = session_of(&FakeSession::new());

        let setup = engine.on_buffered_audio(&old, &valid_setup()).unwrap();
        let mut socket = connect(&setup);
        send_buffered_frame(&mut socket, 0, 1024);
        engine.on_buffered_audio_control(&old, "SETRATE", &rate(Value::Int(1), 1024));
        assert!(entered.wait(10));
        assert!(registered(&engine, &old));
        let pending = spawn_setup(&engine, &replacement);
        wait_for(10, || !registered(&engine, &old));
        assert!(!hold_timed_out.load(Ordering::SeqCst));
        assert!(
            pending.try_recv().is_err(),
            "Replacement must finish old delivery before publishing its port"
        );
        assert_eq!(None, engine.on_buffered_audio(&third, &valid_setup()));
        release.count_down();
        assert!(pending.recv_timeout(Duration::from_secs(10)).unwrap().is_some());
        assert!(!hold_timed_out.load(Ordering::SeqCst));
        assert!(
            reentered.load(Ordering::SeqCst),
            "Engine lock blocked an old sink callback during retirement"
        );
        release.count_down();
        for session in [&old, &replacement, &third] {
            session.close();
            engine.on_session_closed(session);
        }
    }

    #[test]
    fn closing_the_pending_replacement_cannot_release_the_barrier_before_old_output_cleanup() {
        let stopped = Latch::new();
        let release = Latch::new();
        let hold_timed_out = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::default());
        {
            let (stopped, release, hold_timed_out) =
                (Arc::clone(&stopped), Arc::clone(&release), Arc::clone(&hold_timed_out));
            let hook: Hook = Box::new(move || {
                stopped.count_down();
                hold_timed_out.store(!release.wait(30), Ordering::SeqCst);
            });
            assert!(sink.on_stop.set(hook).is_ok());
        }
        let engine = engine_with(&sink);
        let old = session_of(&FakeSession::new());
        let replacement = session_of(&FakeSession::new());
        let third = session_of(&FakeSession::new());

        let setup = engine.on_buffered_audio(&old, &valid_setup()).unwrap();
        let mut socket = connect(&setup);
        send_buffered_frame(&mut socket, 0, 1024);
        engine.on_buffered_audio_control(&old, "SETRATE", &rate(Value::Int(1), 1024));
        wait_for(10, || sink.events().contains(&"rtp:1024".to_owned()));
        let pending = spawn_setup(&engine, &replacement);
        assert!(stopped.wait(10));
        replacement.close();
        assert!(!hold_timed_out.load(Ordering::SeqCst));
        assert_eq!(None, engine.on_buffered_audio(&third, &valid_setup()));
        release.count_down();
        assert_eq!(None, pending.recv_timeout(Duration::from_secs(10)).unwrap());
        assert!(!hold_timed_out.load(Ordering::SeqCst));
        assert_eq!(None, engine.on_buffered_audio(&replacement, &valid_setup()));
        assert!(engine.on_buffered_audio(&third, &valid_setup()).is_some());
        for session in [&old, &replacement, &third] {
            session.close();
            engine.on_session_closed(session);
        }
    }

    #[test]
    fn teardown_during_a_transition_cancels_the_candidate() {
        let stopped = Latch::new();
        let release = Latch::new();
        let sink = Arc::new(RecordingSink::default());
        {
            let (stopped, release) = (Arc::clone(&stopped), Arc::clone(&release));
            let hook: Hook = Box::new(move || {
                stopped.count_down();
                release.wait(30);
            });
            assert!(sink.on_stop.set(hook).is_ok());
        }
        let engine = engine_with(&sink);
        let old = session_of(&FakeSession::new());
        let replacement = session_of(&FakeSession::new());

        let setup = engine.on_buffered_audio(&old, &valid_setup()).unwrap();
        let mut socket = connect(&setup);
        send_buffered_frame(&mut socket, 0, 1024);
        engine.on_buffered_audio_control(&old, "SETRATE", &rate(Value::Int(1), 1024));
        wait_for(10, || sink.events().contains(&"rtp:1024".to_owned()));
        let pending = spawn_setup(&engine, &replacement);
        assert!(stopped.wait(10));
        let candidate = engine
            .buffered
            .lock()
            .transition
            .as_ref()
            .and_then(|transition| transition.candidate.clone())
            .unwrap();

        engine.on_teardown(&replacement, 103);
        assert!(candidate.stream.output_cleanup_complete());
        assert!(
            TcpStream::connect(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                candidate.stream.port()
            ))
            .is_err()
        );
        release.count_down();

        assert_eq!(None, pending.recv_timeout(Duration::from_secs(10)).unwrap());
        assert!(!registered(&engine, &replacement));
        assert_eq!(None, engine.on_feedback(&replacement));
        assert!(engine.buffered.lock().transition.is_none());
        for session in [&old, &replacement] {
            session.close();
            engine.on_session_closed(session);
        }
    }

    #[test]
    fn reentrant_setup_during_old_stop_is_declined_until_that_callback_completes() {
        let delivered = Latch::new();
        let stopped = Latch::new();
        let declined = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::default());
        let engine = engine_with(&sink);
        let old = session_of(&FakeSession::new());
        let replacement = session_of(&FakeSession::new());
        {
            let delivered = Arc::clone(&delivered);
            let hook: Hook = Box::new(move || delivered.count_down());
            assert!(sink.on_rtp.set(hook).is_ok());
        }
        {
            let (stopped, declined) = (Arc::clone(&stopped), Arc::clone(&declined));
            let (engine, replacement) = (Arc::downgrade(&engine), Arc::clone(&replacement));
            let hook: Hook = Box::new(move || {
                let engine = engine.upgrade().unwrap();
                declined.store(
                    engine.on_buffered_audio(&replacement, &valid_setup()).is_none(),
                    Ordering::SeqCst,
                );
                stopped.count_down();
            });
            assert!(sink.on_stop.set(hook).is_ok());
        }

        let setup = engine.on_buffered_audio(&old, &valid_setup()).unwrap();
        let mut socket = connect(&setup);
        send_buffered_frame(&mut socket, 0, 1024);
        engine.on_buffered_audio_control(&old, "SETRATE", &rate(Value::Int(1), 1024));
        assert!(delivered.wait(10));
        socket.write_all(&2u16.to_be_bytes()).unwrap();
        socket.flush().unwrap();
        assert!(stopped.wait(10));
        assert!(declined.load(Ordering::SeqCst));
        wait_for(10, || engine.on_buffered_audio(&replacement, &valid_setup()).is_some());
        for session in [&old, &replacement] {
            session.close();
            engine.on_session_closed(session);
        }
    }
}
