// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2WiredControlClient.kt).

use std::net::Ipv6Addr;
use std::sync::Arc;

use cars_core::Diag;

use crate::control::deadline::Iap2ControlDeadline;
use crate::control::location::{Iap2LocationMessages, Iap2LocationReporter};
use crate::control::rx_log::Iap2RxLog;
use crate::control::vehicle_status::{Iap2VehicleStatus, Iap2VehicleStatusReporter};
use crate::message::messages::{Iap2CarPlayMessages, Iap2ControlMessages, Iap2StartSessionParameters};
use crate::{
    CsmSession, Iap2Error, Iap2Frame, Iap2IdentificationClient, Iap2IdentificationConfig, Iap2LocationProvider,
    Iap2MfiAuthenticationClient, VehicleStatusProvider,
};

const CARPLAY_AVAILABILITY: u16 = 0x4300;
const MAX_TIMEOUT_MILLIS: u64 = 24 * 60 * 60 * 1_000;
const START_AGAIN_POLL_MILLIS: u64 = 500;

/// A configured wired AirPlay endpoint; configuration does not claim that either service is live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2WiredCarPlayEndpoint {
    pub ipv6_addresses: Vec<String>,
    pub air_play_port: u16,
    pub public_key: String,
    pub source_version: String,
    pub device_identifier: Option<String>,
}

impl Iap2WiredCarPlayEndpoint {
    pub fn validate(&self) -> Result<(), Iap2Error> {
        validate(
            !self.ipv6_addresses.is_empty(),
            "At least one wired IPv6 address is required",
        )?;
        validate(
            self.ipv6_addresses.iter().all(|address| {
                let literal = address
                    .strip_prefix('[')
                    .and_then(|value| value.strip_suffix(']'))
                    .unwrap_or(address);
                // InetAddress treats IPv4-mapped literals as IPv4 addresses.
                literal
                    .parse::<Ipv6Addr>()
                    .is_ok_and(|ip| ip.to_ipv4_mapped().is_none())
            }),
            "Every wired address must be an IPv6 text literal",
        )?;
        validate(self.air_play_port != 0, "airPlayPort must be in 1..65535")?;
        validate(
            !self.public_key.is_empty(),
            "publicKey is required and must not be empty",
        )?;
        validate(
            !self.source_version.is_empty(),
            "sourceVersion is required and must not be empty",
        )?;
        validate_no_nul(&self.public_key, "publicKey")?;
        validate_no_nul(&self.source_version, "sourceVersion")?;
        if let Some(identifier) = &self.device_identifier {
            validate(
                !identifier.is_empty(),
                "deviceIdentifier is optional, but must not be empty when provided",
            )?;
            validate_no_nul(identifier, "deviceIdentifier")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StartAgain {
    Wait,
    Send,
    Done,
}

pub struct WiredControlArgs {
    pub identification: Iap2IdentificationConfig,
    pub endpoint: Iap2WiredCarPlayEndpoint,
    pub available_current_milli_amps: u16,
    pub timeout_millis: u64,
    pub location_provider: Option<Arc<dyn Iap2LocationProvider>>,
    pub vehicle_status_provider: Option<Arc<dyn VehicleStatusProvider>>,
    pub on_incoming: Arc<dyn Fn(&Iap2Frame) + Send + Sync>,
    pub on_progress: Diag,
    pub start_session_again: Arc<dyn Fn() -> StartAgain + Send + Sync>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Iap2WiredControlStage {
    Identified,
    Authenticated,
    Subscribed,
    CarplayStartSent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2WiredControlTerminal {
    ChannelClosed,
    TimedOut,
}

/// End state of the control loop only; it is not evidence of NCM or AirPlay availability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2WiredControlResult {
    pub terminal: Iap2WiredControlTerminal,
    pub stage: Iap2WiredControlStage,
    pub forwarded_frames: usize,
    pub car_play_start_sessions_sent: usize,
}

pub struct Iap2WiredControlClient {
    session: Arc<dyn CsmSession>,
    mfi: Iap2MfiAuthenticationClient,
}

impl Iap2WiredControlClient {
    pub const NO_TIMEOUT_MILLIS: u64 = u64::MAX;
    pub const DEFAULT_TIMEOUT_MILLIS: u64 = 60_000;
    pub const START_SESSION_AGAIN_PROGRESS: &str =
        "iap2 tx=0x4301 carplay-start-session again: no AirPlay connection since the USB network opened";

    pub fn new(session: Arc<dyn CsmSession>, mfi: Iap2MfiAuthenticationClient) -> Self {
        Self { session, mfi }
    }

    pub fn run(&self, args: WiredControlArgs) -> Result<Iap2WiredControlResult, Iap2Error> {
        args.endpoint.validate()?;
        validate_timeout(args.timeout_millis)?;

        let deadline = Iap2ControlDeadline::new(args.timeout_millis);
        let on_progress = &args.on_progress;
        let identification = args
            .identification
            .with_vehicle_status_from(args.vehicle_status_provider.as_deref());
        if identification.vehicle_status_enabled != args.identification.vehicle_status_enabled {
            on_progress("iap2 no battery reading: not declaring an electric vehicle");
        }
        let session = self.session.as_ref();
        Iap2IdentificationClient::identify(session, &identification, require_remaining(&deadline)?, on_progress)?;
        on_progress("iap2 identification accepted");
        self.mfi.run(session, require_remaining(&deadline)?, on_progress)?;
        on_progress("iap2 authentication accepted");
        deadline.authenticated();

        let send = |frame: &Iap2Frame| session.send(frame, require_remaining(&deadline)?);
        send(&Self::power_source_update(args.available_current_milli_amps)?)?;
        for subscription in Self::subscriptions()? {
            send(&subscription)?;
        }
        let mut stage = Iap2WiredControlStage::Subscribed;
        on_progress(&format!(
            "iap2 power/subscriptions sent availableCurrentMa={}",
            args.available_current_milli_amps
        ));

        let mut forwarded_frames = 0;
        let mut rx_log = Iap2RxLog::default();
        let mut car_play_start_sessions_sent = 0;
        let mut start_again_decided = false;
        let mut location = Iap2LocationReporter::new(args.location_provider.clone(), on_progress.clone());
        let mut vehicle_status = Iap2VehicleStatusReporter::new(args.vehicle_status_provider, on_progress.clone());
        let _stop_location = StopLocationOnExit(args.location_provider.as_deref());
        let terminal = loop {
            let remaining = deadline.remaining_millis();
            if remaining == 0 {
                break Iap2WiredControlTerminal::TimedOut;
            }
            location.tick(send)?;
            vehicle_status.tick(send)?;

            let mut poll_timeout = vehicle_status.poll_timeout(location.poll_timeout(remaining));
            if !start_again_decided && stage == Iap2WiredControlStage::CarplayStartSent {
                match (args.start_session_again)() {
                    StartAgain::Wait => poll_timeout = poll_timeout.min(START_AGAIN_POLL_MILLIS),
                    StartAgain::Done => start_again_decided = true,
                    StartAgain::Send => {
                        start_again_decided = true;
                        send(&Self::car_play_start_session(&args.endpoint)?)?;
                        car_play_start_sessions_sent += 1;
                        on_progress(Self::START_SESSION_AGAIN_PROGRESS);
                    }
                }
            }

            let Some(incoming) = session.recv(poll_timeout)? else {
                if session.is_closed() {
                    break Iap2WiredControlTerminal::ChannelClosed;
                }
                if deadline.remaining_millis() == 0 {
                    break Iap2WiredControlTerminal::TimedOut;
                }
                continue;
            };
            match incoming.message_id() {
                CARPLAY_AVAILABILITY => {
                    on_progress("iap2 rx=0x4300 carplay-availability");
                    on_progress(&Self::car_play_availability_summary(incoming.payload()));
                    // LIVI replies to every notification regardless of the advertised availability.
                    send(&Self::car_play_start_session(&args.endpoint)?)?;
                    stage = Iap2WiredControlStage::CarplayStartSent;
                    car_play_start_sessions_sent += 1;
                    on_progress("iap2 tx=0x4301 carplay-start-session");
                }
                Iap2LocationMessages::START_LOCATION_INFORMATION | Iap2LocationMessages::STOP_LOCATION_INFORMATION => {
                    location.handle(&incoming, send)?;
                }
                Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES | Iap2VehicleStatus::STOP_VEHICLE_STATUS_UPDATES => {
                    vehicle_status.handle(&incoming, send)?;
                }
                id => {
                    if let Some(line) = rx_log.line(id) {
                        on_progress(&line);
                    }
                    (args.on_incoming)(&incoming);
                    forwarded_frames += 1;
                }
            }
        };
        Ok(Iap2WiredControlResult {
            terminal,
            stage,
            forwarded_frames,
            car_play_start_sessions_sent,
        })
    }

    pub fn power_source_update(available_current_milli_amps: u16) -> Result<Iap2Frame, Iap2Error> {
        Iap2ControlMessages::power_source_update(available_current_milli_amps, Some(true), None, None, false)
    }

    pub fn subscriptions() -> Result<Vec<Iap2Frame>, Iap2Error> {
        Iap2ControlMessages::subscriptions()
    }

    pub fn car_play_start_session(endpoint: &Iap2WiredCarPlayEndpoint) -> Result<Iap2Frame, Iap2Error> {
        endpoint.validate()?;
        let mut parameters = Iap2StartSessionParameters::new(
            endpoint.air_play_port,
            endpoint.public_key.clone(),
            endpoint.source_version.clone(),
        );
        parameters.wired_ipv6_addresses = endpoint.ipv6_addresses.clone();
        parameters.device_identifier = endpoint.device_identifier.clone();
        Iap2CarPlayMessages::start_session(&parameters)
    }

    pub fn car_play_availability_summary(payload: &[u8]) -> String {
        match Iap2CarPlayMessages::availability_from_payload(payload) {
            Ok(availability) => {
                let wired = availability.wired.as_ref();
                let available = availability_text(wired.and_then(|state| state.available), "null");
                let transport = wired.and_then(|state| state.identifier.as_deref()).unwrap_or("none");
                format!("iap2 4300 wiredAvailable={available} usbTransport={transport}")
            }
            Err(error) => format!("iap2 4300 decode failed: {error}"),
        }
    }
}

fn require_remaining(deadline: &Iap2ControlDeadline) -> Result<u64, Iap2Error> {
    match deadline.remaining_millis() {
        0 => Err(Iap2Error::TimedOut(
            "Timed out during wired iAP2 control bring-up".into(),
        )),
        remaining => Ok(remaining),
    }
}

pub(super) fn validate_timeout(timeout_millis: u64) -> Result<(), Iap2Error> {
    if timeout_millis != u64::MAX && !(1..=MAX_TIMEOUT_MILLIS).contains(&timeout_millis) {
        return Err(Iap2Error::InvalidArgument(format!(
            "timeoutMillis must be in 1..{MAX_TIMEOUT_MILLIS} or NO_TIMEOUT_MILLIS"
        )));
    }
    Ok(())
}

pub(super) fn validate(condition: bool, message: &str) -> Result<(), Iap2Error> {
    if condition {
        Ok(())
    } else {
        Err(Iap2Error::InvalidArgument(message.into()))
    }
}

pub(super) fn validate_no_nul(value: &str, field: &str) -> Result<(), Iap2Error> {
    if value.contains('\0') {
        return Err(Iap2Error::InvalidArgument(format!("{field} must not contain U+0000")));
    }
    Ok(())
}

pub(super) fn availability_text(value: Option<bool>, absent: &str) -> &str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => absent,
    }
}

pub(super) struct StopLocationOnExit<'a>(pub(super) Option<&'a dyn Iap2LocationProvider>);

impl Drop for StopLocationOnExit<'_> {
    fn drop(&mut self) {
        if let Some(provider) = self.0 {
            provider.stop();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use cars_mfi::{MfiAuthenticator, MfiError};
    use parking_lot::Mutex;

    use super::*;
    use crate::body::reader::Iap2BodyReader;
    use crate::control::vehicle_status::VehicleStatusSnapshot;
    use crate::testing::ScriptedSession;
    use crate::{Iap2Parameter, Iap2ParameterList};

    struct FakeAuthenticator;

    impl MfiAuthenticator for FakeAuthenticator {
        fn protocol_major(&self) -> Result<u8, MfiError> {
            Ok(3)
        }

        fn read_certificate(&self, _maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
            Ok(vec![0x01, 0x02, 0x03])
        }

        fn sign_challenge(&self, _challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
            Ok(vec![0x04, 0x05])
        }
    }

    pub(crate) fn fake_mfi() -> Iap2MfiAuthenticationClient {
        Iap2MfiAuthenticationClient::new(Arc::new(FakeAuthenticator))
    }

    pub(crate) fn frame(id: u16, parameters: Vec<(u16, Vec<u8>)>) -> Iap2Frame {
        let list = parameters
            .into_iter()
            .map(|(id, payload)| Iap2Parameter::new(id, payload).unwrap())
            .collect();
        Iap2Frame::new(id, Iap2ParameterList::of(list).encode().unwrap()).unwrap()
    }

    pub(crate) fn empty(id: u16) -> Iap2Frame {
        frame(id, Vec::new())
    }

    pub(crate) fn bring_up_script() -> Vec<Iap2Frame> {
        vec![
            empty(0x1d00),
            empty(0x1d02),
            empty(0xaa00),
            frame(0xaa02, vec![(0, vec![0x06, 0x07])]),
            empty(0xaa05),
        ]
    }

    pub(crate) const BRING_UP_SENT: [u16; 3] = [0x1d01, 0xaa01, 0xaa03];

    pub(crate) fn subscription_ids() -> Vec<u16> {
        Iap2WiredControlClient::subscriptions()
            .unwrap()
            .iter()
            .map(Iap2Frame::message_id)
            .collect()
    }

    /// Reports a quiet poll on a closed channel once the script runs out, the race the
    /// CHANNEL_CLOSED terminal exists for.
    pub(crate) struct DrainThenClosed {
        pub(crate) inner: Arc<ScriptedSession>,
        closed: AtomicBool,
        pub(crate) recv_timeouts: Mutex<Vec<u64>>,
    }

    impl DrainThenClosed {
        pub(crate) fn new(script: Vec<Iap2Frame>) -> Arc<Self> {
            let inner = ScriptedSession::new();
            inner.deliver_all(script);
            Arc::new(Self {
                inner,
                closed: AtomicBool::new(false),
                recv_timeouts: Mutex::new(Vec::new()),
            })
        }
    }

    impl CsmSession for DrainThenClosed {
        fn await_ready(&self, timeout_millis: u64) -> bool {
            self.inner.await_ready(timeout_millis)
        }

        fn send(&self, frame: &Iap2Frame, timeout_millis: u64) -> Result<(), Iap2Error> {
            self.inner.send(frame, timeout_millis)
        }

        fn recv(&self, timeout_millis: u64) -> Result<Option<Iap2Frame>, Iap2Error> {
            self.recv_timeouts.lock().push(timeout_millis);
            if self.inner.pending_incoming() == 0 {
                self.closed.store(true, Ordering::SeqCst);
                return Ok(None);
            }
            self.inner.recv(timeout_millis)
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }

        fn close(&self) {
            self.inner.close();
        }
    }

    #[derive(Default)]
    pub(crate) struct Progress(Mutex<Vec<String>>);

    impl Progress {
        pub(crate) fn diag(self: &Arc<Self>) -> Diag {
            let progress = Arc::clone(self);
            Arc::new(move |line| progress.0.lock().push(line.to_owned()))
        }

        pub(crate) fn lines(&self) -> Vec<String> {
            self.0.lock().clone()
        }

        pub(crate) fn count(&self, line: &str) -> usize {
            self.0.lock().iter().filter(|seen| *seen == line).count()
        }
    }

    pub(crate) struct FakeLocation {
        pub(crate) starts: AtomicUsize,
        pub(crate) stops: AtomicUsize,
    }

    impl FakeLocation {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
            })
        }

        pub(crate) fn stops(&self) -> usize {
            self.stops.load(Ordering::SeqCst)
        }
    }

    impl Iap2LocationProvider for FakeLocation {
        fn start(&self) -> bool {
            self.starts.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn stop(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
        }

        fn latest_nmea(&self) -> Option<String> {
            Some("$GPGGA,123519.00,4807.0380,N,01131.0000,E,1,08,1.0,545.4,M,0.0,M,,*00\r\n".into())
        }
    }

    pub(crate) fn start_location() -> Iap2Frame {
        frame(Iap2LocationMessages::START_LOCATION_INFORMATION, vec![(1, Vec::new())])
    }

    pub(crate) fn snapshot() -> VehicleStatusSnapshot {
        VehicleStatusSnapshot {
            range_km: 300,
            range_warning: false,
            battery_percent: 80.0,
            current_charge_wh: None,
            max_charge_wh: None,
            max_range_km: 400,
            charging: false,
        }
    }

    pub(crate) fn count(ids: &[u16], id: u16) -> usize {
        ids.iter().filter(|seen| **seen == id).count()
    }

    fn endpoint() -> Iap2WiredCarPlayEndpoint {
        Iap2WiredCarPlayEndpoint {
            ipv6_addresses: vec!["fe80::2".into()],
            air_play_port: 7000,
            public_key: "abcd".into(),
            source_version: "1.0".into(),
            device_identifier: Some("02:00:00:00:00:02".into()),
        }
    }

    fn args(progress: &Arc<Progress>) -> WiredControlArgs {
        WiredControlArgs {
            identification: Iap2IdentificationConfig::new("wired", "wired", "test", "1", "1.0", "1.0", 4),
            endpoint: endpoint(),
            available_current_milli_amps: 1500,
            timeout_millis: 5_000,
            location_provider: None,
            vehicle_status_provider: None,
            on_incoming: Arc::new(|_| {}),
            on_progress: progress.diag(),
            start_session_again: Arc::new(|| StartAgain::Done),
        }
    }

    fn client(session: Arc<dyn CsmSession>) -> Iap2WiredControlClient {
        Iap2WiredControlClient::new(session, fake_mfi())
    }

    fn rejection(endpoint: Iap2WiredCarPlayEndpoint) -> String {
        match endpoint.validate() {
            Err(Iap2Error::InvalidArgument(message)) => message,
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    #[test]
    fn car_play_start_session_nests_addresses_inside_wired_attributes() {
        let frame = Iap2WiredControlClient::car_play_start_session(&endpoint()).unwrap();

        assert_eq!(frame.message_id(), 0x4301);
        let outer = Iap2BodyReader::of(&frame).unwrap();
        let wired: Vec<_> = outer.list().iter().filter(|parameter| parameter.id() == 0).collect();
        assert_eq!(wired.len(), 1);
        let addresses = Iap2ParameterList::parse(wired[0].payload()).unwrap();
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses.as_slice()[0].id(), 0);
        assert_eq!(addresses.as_slice()[0].payload(), b"fe80::2\0");
    }

    #[test]
    fn power_source_update_offers_the_configured_charging_current() {
        for milli_amps in [2400u16, 1500, 500] {
            let frame = Iap2WiredControlClient::power_source_update(milli_amps).unwrap();

            assert_eq!(frame.message_id(), 0xae03);
            let body = Iap2BodyReader::of(&frame).unwrap();
            let current: Vec<_> = body.list().iter().filter(|parameter| parameter.id() == 0).collect();
            assert_eq!(current.len(), 1);
            assert_eq!(current[0].payload(), milli_amps.to_be_bytes());
        }
    }

    #[test]
    fn endpoint_accepts_ipv6_literals_including_bracketed_ones() {
        for address in ["fe80::2", "[fe80::2]", "::1", "2001:db8::1"] {
            let endpoint = Iap2WiredCarPlayEndpoint {
                ipv6_addresses: vec![address.into()],
                ..endpoint()
            };
            assert!(endpoint.validate().is_ok(), "{address}");
        }
        assert!(
            Iap2WiredCarPlayEndpoint {
                device_identifier: None,
                ..endpoint()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn endpoint_rejects_addresses_that_are_not_ipv6_literals() {
        for address in [
            "192.168.2.1",
            "::ffff:192.168.2.1",
            "fe80::1%en0",
            "localhost",
            "fe80::1\0",
            "[fe80::1",
            "",
        ] {
            let endpoint = Iap2WiredCarPlayEndpoint {
                ipv6_addresses: vec![address.into()],
                ..endpoint()
            };
            assert_eq!(
                rejection(endpoint),
                "Every wired address must be an IPv6 text literal",
                "{address:?}"
            );
        }
        assert_eq!(
            rejection(Iap2WiredCarPlayEndpoint {
                ipv6_addresses: Vec::new(),
                ..endpoint()
            }),
            "At least one wired IPv6 address is required"
        );
    }

    #[test]
    fn endpoint_rejects_zero_port_empty_values_and_nul_characters() {
        let cases = [
            (
                Iap2WiredCarPlayEndpoint {
                    air_play_port: 0,
                    ..endpoint()
                },
                "airPlayPort must be in 1..65535",
            ),
            (
                Iap2WiredCarPlayEndpoint {
                    public_key: String::new(),
                    ..endpoint()
                },
                "publicKey is required and must not be empty",
            ),
            (
                Iap2WiredCarPlayEndpoint {
                    source_version: String::new(),
                    ..endpoint()
                },
                "sourceVersion is required and must not be empty",
            ),
            (
                Iap2WiredCarPlayEndpoint {
                    public_key: "ab\0cd".into(),
                    ..endpoint()
                },
                "publicKey must not contain U+0000",
            ),
            (
                Iap2WiredCarPlayEndpoint {
                    source_version: "1.\0".into(),
                    ..endpoint()
                },
                "sourceVersion must not contain U+0000",
            ),
            (
                Iap2WiredCarPlayEndpoint {
                    device_identifier: Some(String::new()),
                    ..endpoint()
                },
                "deviceIdentifier is optional, but must not be empty when provided",
            ),
            (
                Iap2WiredCarPlayEndpoint {
                    device_identifier: Some("02\0".into()),
                    ..endpoint()
                },
                "deviceIdentifier must not contain U+0000",
            ),
        ];
        for (endpoint, message) in cases {
            assert_eq!(rejection(endpoint), message);
        }
    }

    #[test]
    fn run_rejects_an_invalid_endpoint_or_timeout_before_sending() {
        let session = ScriptedSession::new();
        let progress = Arc::new(Progress::default());
        let mut bad_endpoint = args(&progress);
        bad_endpoint.endpoint.air_play_port = 0;
        assert!(matches!(
            client(session.clone()).run(bad_endpoint),
            Err(Iap2Error::InvalidArgument(message)) if message == "airPlayPort must be in 1..65535"
        ));
        for timeout_millis in [0, MAX_TIMEOUT_MILLIS + 1] {
            let mut bad_timeout = args(&progress);
            bad_timeout.timeout_millis = timeout_millis;
            assert!(matches!(
                client(session.clone()).run(bad_timeout),
                Err(Iap2Error::InvalidArgument(message))
                    if message == "timeoutMillis must be in 1..86400000 or NO_TIMEOUT_MILLIS"
            ));
        }
        assert!(session.sent().is_empty());
    }

    #[test]
    fn answers_every_availability_and_forwards_other_frames() {
        let mut script = bring_up_script();
        script.extend([empty(0x4300), empty(0x5000), empty(0x4300)]);
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let forwarded = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&forwarded);
        let mut args = args(&progress);
        args.on_incoming = Arc::new(move |frame| seen.lock().push(frame.message_id()));

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(
            result,
            Iap2WiredControlResult {
                terminal: Iap2WiredControlTerminal::ChannelClosed,
                stage: Iap2WiredControlStage::CarplayStartSent,
                forwarded_frames: 1,
                car_play_start_sessions_sent: 2,
            }
        );
        let mut expected = BRING_UP_SENT.to_vec();
        expected.push(0xae03);
        expected.extend(subscription_ids());
        expected.extend([0x4301, 0x4301]);
        assert_eq!(session.inner.sent_ids(), expected);
        assert_eq!(*forwarded.lock(), [0x5000]);
        let lines = progress.lines();
        for line in [
            "iap2 identification accepted",
            "iap2 authentication accepted",
            "iap2 power/subscriptions sent availableCurrentMa=1500",
        ] {
            assert!(lines.iter().any(|seen| seen == line), "{line}");
        }
        assert_eq!(progress.count("iap2 rx=0x4300 carplay-availability"), 2);
        assert_eq!(progress.count("iap2 tx=0x4301 carplay-start-session"), 2);
    }

    #[test]
    fn subscribed_without_availability_keeps_the_subscribed_stage() {
        let session = DrainThenClosed::new(bring_up_script());
        let progress = Arc::new(Progress::default());

        let result = client(session.clone()).run(args(&progress)).unwrap();

        assert_eq!(result.stage, Iap2WiredControlStage::Subscribed);
        assert_eq!(result.terminal, Iap2WiredControlTerminal::ChannelClosed);
        assert_eq!(result.car_play_start_sessions_sent, 0);
    }

    #[test]
    fn availability_summary_reports_decode_failures() {
        assert_eq!(
            Iap2WiredControlClient::car_play_availability_summary(&[]),
            "iap2 4300 wiredAvailable=null usbTransport=none"
        );
        assert!(Iap2WiredControlClient::car_play_availability_summary(&[0]).starts_with("iap2 4300 decode failed: "));
    }

    fn run_with_start_again(answers: Vec<StartAgain>, timeout_millis: u64) -> (Iap2WiredControlResult, usize, usize) {
        let mut script = bring_up_script();
        script.push(empty(0x4300));
        let session = ScriptedSession::new();
        session.deliver_all(script);
        let progress = Arc::new(Progress::default());
        let asked = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&asked);
        let mut args = args(&progress);
        args.timeout_millis = timeout_millis;
        args.start_session_again = Arc::new(move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            answers.get(call).copied().unwrap_or(StartAgain::Done)
        });
        let result = client(session).run(args).unwrap();
        (
            result,
            asked.load(Ordering::SeqCst),
            progress.count(Iap2WiredControlClient::START_SESSION_AGAIN_PROGRESS),
        )
    }

    #[test]
    fn start_session_again_send_resends_once() {
        let (result, asked, again) = run_with_start_again(vec![StartAgain::Send], 300);

        assert_eq!(result.terminal, Iap2WiredControlTerminal::TimedOut);
        assert_eq!(result.car_play_start_sessions_sent, 2);
        assert_eq!((asked, again), (1, 1));
    }

    #[test]
    fn start_session_again_done_stops_asking() {
        let (result, asked, again) = run_with_start_again(vec![StartAgain::Done], 300);

        assert_eq!(result.car_play_start_sessions_sent, 1);
        assert_eq!((asked, again), (1, 0));
    }

    #[test]
    fn start_session_again_wait_asks_again_after_a_short_poll() {
        let (result, asked, again) = run_with_start_again(vec![StartAgain::Wait, StartAgain::Send], 1_500);

        assert_eq!(result.terminal, Iap2WiredControlTerminal::TimedOut);
        assert_eq!(result.car_play_start_sessions_sent, 2);
        assert_eq!((asked, again), (2, 1));
    }

    #[test]
    fn location_requests_are_served_and_the_provider_stops_when_the_channel_closes() {
        let mut script = bring_up_script();
        script.push(start_location());
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let location = FakeLocation::new();
        let mut args = args(&progress);
        args.location_provider = Some(location.clone());

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.terminal, Iap2WiredControlTerminal::ChannelClosed);
        assert_eq!(result.forwarded_frames, 0);
        assert_eq!(
            count(&session.inner.sent_ids(), Iap2LocationMessages::LOCATION_INFORMATION),
            1
        );
        assert_eq!(location.starts.load(Ordering::SeqCst), 1);
        assert_eq!(location.stops(), 1);
        assert_eq!(progress.count("iap2 tx=0xfffb location-information"), 1);
    }

    #[test]
    fn active_location_shortens_the_poll_and_the_provider_stops_on_timeout() {
        let mut script = bring_up_script();
        script.push(start_location());
        let session = ScriptedSession::new();
        session.deliver_all(script);
        let progress = Arc::new(Progress::default());
        let location = FakeLocation::new();
        let mut args = args(&progress);
        args.location_provider = Some(location.clone());
        args.timeout_millis = 1_500;

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.terminal, Iap2WiredControlTerminal::TimedOut);
        assert!(count(&session.sent_ids(), Iap2LocationMessages::LOCATION_INFORMATION) >= 2);
        assert_eq!(location.stops(), 1);
    }

    #[test]
    fn the_provider_stops_when_a_send_fails() {
        let mut script = bring_up_script();
        script.extend([start_location(), empty(0x4300)]);
        let session = ScriptedSession::new();
        session.deliver_all(script);
        let breaker = Arc::downgrade(&session);
        session.set_responder(Arc::new(move |sent: &Iap2Frame| {
            if sent.message_id() == Iap2LocationMessages::LOCATION_INFORMATION
                && let Some(session) = breaker.upgrade()
            {
                session.fail_sends("link down");
            }
            Vec::new()
        }));
        let progress = Arc::new(Progress::default());
        let location = FakeLocation::new();
        let mut args = args(&progress);
        args.location_provider = Some(location.clone());

        let error = client(session.clone()).run(args).unwrap_err();

        assert!(matches!(error, Iap2Error::Closed(message) if message == "link down"));
        assert_eq!(location.stops(), 1);
    }

    #[test]
    fn a_stop_request_stops_the_provider_and_the_exit_stops_it_again() {
        let mut script = bring_up_script();
        script.extend([start_location(), empty(Iap2LocationMessages::STOP_LOCATION_INFORMATION)]);
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let location = FakeLocation::new();
        let mut args = args(&progress);
        args.location_provider = Some(location.clone());

        client(session).run(args).unwrap();

        assert_eq!(location.stops(), 2);
    }

    #[test]
    fn vehicle_status_requests_get_an_immediate_update() {
        let mut script = bring_up_script();
        script.push(empty(Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES));
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.identification.vehicle_status_enabled = true;
        args.vehicle_status_provider = Some(Arc::new(|| Some(snapshot())));

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.forwarded_frames, 0);
        assert_eq!(
            count(&session.inner.sent_ids(), Iap2VehicleStatus::VEHICLE_STATUS_UPDATE),
            1
        );
        assert_eq!(
            progress.count("iap2 no battery reading: not declaring an electric vehicle"),
            0
        );
    }

    #[test]
    fn missing_battery_reading_drops_the_electric_vehicle_declaration() {
        let session = DrainThenClosed::new(bring_up_script());
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.identification.vehicle_status_enabled = true;

        client(session).run(args).unwrap();

        assert_eq!(
            progress.count("iap2 no battery reading: not declaring an electric vehicle"),
            1
        );
    }

    #[test]
    fn bring_up_times_out_with_a_timed_out_error() {
        let session = ScriptedSession::new();
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.timeout_millis = 50;

        assert!(matches!(client(session).run(args), Err(Iap2Error::TimedOut(_))));
    }

    #[test]
    fn unlimited_drive_hands_identification_and_mfi_bounded_budgets() {
        let session = DrainThenClosed::new(bring_up_script());
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.timeout_millis = Iap2WiredControlClient::NO_TIMEOUT_MILLIS;

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.terminal, Iap2WiredControlTerminal::ChannelClosed);
        let timeouts = session.recv_timeouts.lock().clone();
        assert!(
            timeouts
                .iter()
                .all(|timeout| (1..=Iap2ControlDeadline::MAX_POLL_MILLIS).contains(timeout))
        );
    }

    #[test]
    fn mfi_rejection_ends_the_run_before_power_and_subscriptions() {
        let session = ScriptedSession::new();
        session.deliver_all([empty(0x1d00), empty(0x1d02), empty(0xaa00), empty(0xaa04)]);
        let progress = Arc::new(Progress::default());

        let error = client(session.clone()).run(args(&progress)).unwrap_err();

        assert!(matches!(
            error,
            Iap2Error::Mfi(MfiError::Iap2Authentication(message)) if message == "iPhone sent AuthenticationFailed"
        ));
        assert_eq!(session.sent_ids(), [0x1d01, 0xaa01]);
        assert_eq!(progress.count("iap2 authentication accepted"), 0);
    }
}
