// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlaySession.kt, com/shilapi/xcertplay/airplay/CarPlayMediaEngine.kt).

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cars_airplay::ntp_clock::NtpClock;
use cars_airplay::rtsp::HeaderMap;
use cars_airplay::{AirPlayError, AirPlayIdentity};
use cars_core::net::{NetStack, ScopedAddress, TcpConn};
use cars_crypto::{RandomSource, hkdf_sha512};
use cars_plist::{Dict, Value, bplist};
use crossbeam_channel::RecvTimeoutError;

#[path = "fake_phone_media.rs"]
mod media;
#[path = "fake_phone_pairing.rs"]
mod pairing;
#[path = "fake_phone_rtsp.rs"]
mod rtsp;
#[cfg(test)]
#[path = "fake_phone_tests.rs"]
mod tests;

pub use media::{AudioSender, IapSender, ScreenSender, build_audio_packet, build_screen_config, build_screen_frame};
pub use pairing::{AccessoryPairing, AuthSetupResponse};
use rtsp::{EventChannel, RtspChannel};
pub use rtsp::{EventCommand, RtspReply};

const REQUEST_TIMEOUT_MILLIS: u64 = 15_000;
const PLIST: &str = "application/x-apple-binary-plist";
const MAIN_SCREEN: u8 = 110;
const ALT_SCREEN: u8 = 111;
const IAP_DATA: u8 = 130;
const IAP_DATA_UUID: &str = "E9459FD0-BCAD-4C45-820F-1E72447EF2F2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSetup {
    pub timing_port: u16,
    pub event_port: u16,
    pub keep_alive_port: Option<u16>,
    pub enabled_features: Vec<String>,
}

/// A scripted AirPlay controller for receiver tests. Tests select the transport, identity,
/// and order of requests. A saved accessory pairing can be reused on a new connection.
pub struct FakePhone {
    net: Arc<dyn NetStack>,
    local: SocketAddr,
    remote: SocketAddr,
    identity: AirPlayIdentity,
    rng: Arc<dyn RandomSource>,
    control: RtspChannel,
    shared: Option<[u8; 32]>,
    timing: Option<(NtpClock, u16)>,
    events: Option<EventChannel>,
}

impl FakePhone {
    pub fn connect(
        net: Arc<dyn NetStack>,
        remote: SocketAddr,
        rng: Arc<dyn RandomSource>,
    ) -> Result<Self, AirPlayError> {
        let identity = AirPlayIdentity::generate(rng.as_ref());
        Self::connect_with_identity(net, None, remote, identity, rng)
    }

    pub fn connect_with_identity(
        net: Arc<dyn NetStack>,
        local: Option<ScopedAddress>,
        remote: SocketAddr,
        identity: AirPlayIdentity,
        rng: Arc<dyn RandomSource>,
    ) -> Result<Self, AirPlayError> {
        let conn = net.tcp_connect(local, remote, REQUEST_TIMEOUT_MILLIS)?;
        Self::from_connection(net, conn, identity, rng)
    }

    pub fn from_connection(
        net: Arc<dyn NetStack>,
        conn: Box<dyn TcpConn>,
        identity: AirPlayIdentity,
        rng: Arc<dyn RandomSource>,
    ) -> Result<Self, AirPlayError> {
        let control = RtspChannel::new(conn)?;
        let (mut local, remote) = control.addresses()?;
        local.set_port(0);
        Ok(Self {
            net,
            local,
            remote,
            identity,
            rng,
            control,
            shared: None,
            timing: None,
            events: None,
        })
    }

    pub fn identity(&self) -> &AirPlayIdentity {
        &self.identity
    }

    /// Sends a raw request body and returns the status even if the receiver rejects it.
    pub fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<RtspReply, AirPlayError> {
        self.control
            .request(method, path, headers, body, request_deadline())
            .inspect_err(|_| self.close())
    }

    pub fn info(&mut self) -> Result<Dict, AirPlayError> {
        let reply = self.request("GET", "/info", &HeaderMap::new(), &[])?.ok()?;
        decode_dict(reply.body)
    }

    pub fn start_timing(&mut self) -> Result<u16, AirPlayError> {
        self.control.ensure_open()?;
        if let Some((_, port)) = &self.timing {
            return Ok(*port);
        }
        let clock = NtpClock::new(self.net.clone());
        let port = clock.listen()?;
        self.timing = Some((clock, port));
        Ok(port)
    }

    pub fn setup_session(
        &mut self,
        keep_alive_low_power: bool,
        features: &[&str],
    ) -> Result<SessionSetup, AirPlayError> {
        self.shared_secret()?;
        let timing_port = self.start_timing()?;
        let body = Dict::from_iter([
            ("timingPort".into(), Value::UInt(timing_port.into())),
            ("keepAliveLowPower".into(), Value::Bool(keep_alive_low_power)),
            (
                "features".into(),
                Value::Array(features.iter().map(|feature| Value::from(*feature)).collect()),
            ),
        ]);
        let reply = self.plist_request("SETUP", "/", body)?.ok()?;
        let result = decode_dict(reply.body)?;
        let features = result
            .get("enabledFeatures")
            .and_then(Value::as_array)
            .ok_or_else(|| protocol("SETUP response has no enabledFeatures array"))?;
        let enabled_features = features
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| protocol("Invalid SETUP feature"))
            })
            .collect::<Result<_, _>>()?;
        Ok(SessionSetup {
            timing_port: port(&result, "timingPort")?,
            event_port: port(&result, "eventPort")?,
            keep_alive_port: result
                .get("keepAlivePort")
                .map(|_| port(&result, "keepAlivePort"))
                .transpose()?,
            enabled_features,
        })
    }

    pub fn connect_events(&mut self, event_port: u16) -> Result<(), AirPlayError> {
        if self.events.is_some() {
            return Err(AirPlayError::IllegalState("Event channel is already connected".into()));
        }
        let shared = self.shared_secret()?;
        let read = hkdf_sha512(shared, b"Events-Salt", b"Events-Write-Encryption-Key", 32);
        let write = hkdf_sha512(shared, b"Events-Salt", b"Events-Read-Encryption-Key", 32);
        self.events = Some(EventChannel::start(self.connect_stream(event_port)?, read, write)?);
        Ok(())
    }

    /// Waits for the next queued command. All commands are acknowledged on the event socket.
    pub fn recv_event(&self, timeout: Duration) -> Result<Option<EventCommand>, AirPlayError> {
        self.events
            .as_ref()
            .ok_or_else(|| AirPlayError::IllegalState("Event channel is not connected".into()))?
            .recv(timeout)
    }

    /// Use a distinct connection ID for each media stream so each gets its own key.
    pub fn setup_screen(&mut self, connection_id: u64) -> Result<ScreenSender, AirPlayError> {
        self.setup_screen_stream(MAIN_SCREEN, connection_id)
    }

    /// The instrument cluster's screen stream, the AltScreen.
    pub fn setup_alt_screen(&mut self, connection_id: u64) -> Result<ScreenSender, AirPlayError> {
        self.setup_screen_stream(ALT_SCREEN, connection_id)
    }

    fn setup_screen_stream(&mut self, stream_type: u8, connection_id: u64) -> Result<ScreenSender, AirPlayError> {
        let key = stream_key(self.shared_secret()?, connection_id);
        let stream = Dict::from_iter([("streamConnectionID".into(), Value::UInt(connection_id))]);
        let reply = self.setup_stream(stream_type, stream)?;
        Ok(ScreenSender::new(self.connect_stream(port(&reply, "dataPort")?)?, key))
    }

    pub fn setup_audio(
        &mut self,
        stream_type: u8,
        connection_id: u64,
        audio_type: &str,
        format_bits: u64,
    ) -> Result<AudioSender, AirPlayError> {
        if !matches!(stream_type, 100 | 101) {
            return Err(AirPlayError::InvalidArgument(
                "Audio stream type must be 100 or 101".into(),
            ));
        }
        let key = stream_key(self.shared_secret()?, connection_id);
        let stream = Dict::from_iter([
            ("streamConnectionID".into(), Value::UInt(connection_id)),
            ("audioType".into(), Value::from(audio_type)),
            ("audioFormat".into(), Value::UInt(format_bits)),
        ]);
        let reply = self.setup_stream(stream_type, stream)?;
        let destination = self.stream_address(port(&reply, "dataPort")?);
        let socket = self.net.udp_bind(self.local)?;
        Ok(AudioSender::new(socket, destination, key, stream_type))
    }

    pub fn setup_iap(&mut self, connection_id: u64, seed: u64) -> Result<IapSender, AirPlayError> {
        let key = stream_key(self.shared_secret()?, seed);
        let stream = Dict::from_iter([
            ("streamConnectionID".into(), Value::UInt(connection_id)),
            ("seed".into(), Value::UInt(seed)),
            ("clientTypeUUID".into(), Value::from(IAP_DATA_UUID)),
        ]);
        let reply = self.setup_stream(IAP_DATA, stream)?;
        Ok(IapSender::new(self.connect_stream(port(&reply, "dataPort")?)?, key))
    }

    pub fn record(&mut self) -> Result<(), AirPlayError> {
        self.request("RECORD", "/", &HeaderMap::new(), &[])?.ok()?;
        Ok(())
    }

    pub fn feedback(&mut self) -> Result<Option<Dict>, AirPlayError> {
        let reply = self.request("POST", "/feedback", &HeaderMap::new(), &[])?.ok()?;
        optional_dict(reply.body)
    }

    pub fn command(&mut self, command_type: &str, params: Dict) -> Result<Option<Dict>, AirPlayError> {
        let command = Dict::from_iter([
            ("type".into(), Value::from(command_type)),
            ("params".into(), Value::Dict(params)),
        ]);
        let reply = self.plist_request("POST", "/command", command)?.ok()?;
        optional_dict(reply.body)
    }

    /// Tears down the listed streams. An empty list leaves the session open.
    pub fn teardown_streams(&mut self, stream_types: &[u8]) -> Result<(), AirPlayError> {
        if stream_types.is_empty() {
            return Ok(());
        }
        let streams = stream_types
            .iter()
            .map(|&stream_type| Value::Dict(Dict::from_iter([("type".into(), Value::UInt(stream_type.into()))])))
            .collect();
        self.plist_request(
            "TEARDOWN",
            "/",
            Dict::from_iter([("streams".into(), Value::Array(streams))]),
        )?
        .ok()?;
        Ok(())
    }

    /// Tears down all streams and closes the session upon receiving the reply.
    pub fn teardown(mut self) -> Result<(), AirPlayError> {
        self.request("TEARDOWN", "/", &HeaderMap::new(), &[])?.ok()?;
        Ok(())
    }

    pub fn close(&mut self) {
        self.control.close();
        self.shared = None;
        self.events.take();
        self.timing.take();
    }

    fn plist_request(&mut self, method: &str, path: &str, body: Dict) -> Result<RtspReply, AirPlayError> {
        self.request(
            method,
            path,
            &HeaderMap::from([("Content-Type", PLIST)]),
            &bplist::encode(&Value::Dict(body))?,
        )
    }

    fn setup_stream(&mut self, stream_type: u8, mut stream: Dict) -> Result<Dict, AirPlayError> {
        stream.insert("type".into(), Value::UInt(stream_type.into()));
        let body = Dict::from_iter([("streams".into(), Value::Array(vec![Value::Dict(stream)]))]);
        let reply = self.plist_request("SETUP", "/", body)?.ok()?;
        let mut result = decode_dict(reply.body)?;
        if let Some(Value::Array(streams)) = result.shift_remove("streams") {
            for stream in streams {
                if let Value::Dict(stream) = stream
                    && stream.get("type").and_then(Value::as_u64) == Some(u64::from(stream_type))
                {
                    return Ok(stream);
                }
            }
        }
        Err(protocol(format!("SETUP rejected stream type {stream_type}")))
    }

    fn connect_stream(&self, port: u16) -> Result<Box<dyn TcpConn>, AirPlayError> {
        let local = match self.local {
            SocketAddr::V6(local) => ScopedAddress::new(IpAddr::V6(*local.ip()), local.scope_id()),
            local => ScopedAddress::unscoped(local.ip()),
        };
        Ok(self
            .net
            .tcp_connect(Some(local), self.stream_address(port), REQUEST_TIMEOUT_MILLIS)?)
    }

    fn stream_address(&self, port: u16) -> SocketAddr {
        let mut address = self.remote;
        address.set_port(port);
        address
    }

    fn shared_secret(&self) -> Result<&[u8; 32], AirPlayError> {
        self.shared
            .as_ref()
            .ok_or_else(|| AirPlayError::IllegalState("Pair-verify has not completed".into()))
    }
}

impl Drop for FakePhone {
    fn drop(&mut self) {
        self.close();
    }
}

fn request_deadline() -> Instant {
    Instant::now() + Duration::from_millis(REQUEST_TIMEOUT_MILLIS)
}

/// Shuts down the socket on expiry so a stalled TCP write or read can return.
fn run_tcp_until<T>(
    conn: &dyn TcpConn,
    deadline: Instant,
    operation: impl FnOnce() -> Result<T, AirPlayError>,
) -> Result<T, AirPlayError> {
    let timeout = || AirPlayError::TimedOut("FakePhone TCP operation timed out".into());
    if Instant::now() >= deadline {
        conn.shutdown();
        return Err(timeout());
    }

    thread::scope(|scope| {
        let (completed, pending) = crossbeam_channel::bounded::<()>(0);
        let watchdog = thread::Builder::new()
            .name("fake-phone-tcp-deadline".into())
            .spawn_scoped(scope, move || {
                let timed_out = pending.recv_deadline(deadline) == Err(RecvTimeoutError::Timeout);
                if timed_out {
                    conn.shutdown();
                }
                timed_out
            })?;
        let result = operation();
        let expired = Instant::now() >= deadline;
        drop(completed);
        let cancelled = watchdog.join().map_err(|_| protocol("TCP deadline worker panicked"))?;
        if cancelled || expired {
            conn.shutdown();
            return Err(timeout());
        }
        result
    })
}

fn port(dict: &Dict, name: &str) -> Result<u16, AirPlayError> {
    dict.get(name)
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok())
        .filter(|&value| value != 0)
        .ok_or_else(|| protocol(format!("Invalid {name} in SETUP response")))
}

fn stream_key(shared: &[u8; 32], salt_id: u64) -> Vec<u8> {
    hkdf_sha512(
        shared,
        format!("DataStream-Salt{salt_id}").as_bytes(),
        b"DataStream-Output-Encryption-Key",
        32,
    )
}

fn decode_dict(body: Vec<u8>) -> Result<Dict, AirPlayError> {
    match bplist::decode(&body)? {
        Value::Dict(dict) => Ok(dict),
        _ => Err(protocol("Expected a binary plist dictionary")),
    }
}

fn optional_dict(body: Vec<u8>) -> Result<Option<Dict>, AirPlayError> {
    if body.is_empty() {
        Ok(None)
    } else {
        decode_dict(body).map(Some)
    }
}

fn protocol(message: impl Into<String>) -> AirPlayError {
    AirPlayError::Protocol(message.into())
}
