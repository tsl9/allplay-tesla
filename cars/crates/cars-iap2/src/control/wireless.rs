// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2WirelessControlClient.kt).

use std::sync::Arc;

use cars_core::Diag;
use cars_core::time::nano_time;

use crate::control::deadline::WirelessControlDeadline;
use crate::control::location::{Iap2LocationMessages, Iap2LocationReporter};
use crate::control::rx_log::Iap2RxLog;
use crate::control::vehicle_status::{Iap2VehicleStatus, Iap2VehicleStatusReporter};
use crate::control::wired::{
    Iap2WiredControlClient, StopLocationOnExit, availability_text, validate, validate_no_nul, validate_timeout,
};
use crate::message::messages::{
    Iap2CarPlayMessages, Iap2StartSessionParameters, Iap2WirelessMessages, Iap2WirelessSessionParameters,
};
use crate::{
    CsmSession, Iap2Error, Iap2Frame, Iap2IdentificationClient, Iap2IdentificationConfig, Iap2LocationProvider,
    Iap2MfiAuthenticationClient, VehicleStatusProvider,
};

const REQUEST_ACCESSORY_WIFI_CONFIGURATION: u16 = 0x5702;
const CARPLAY_AVAILABILITY: u16 = 0x4300;
const WIRELESS_CARPLAY_UPDATE: u16 = 0x4e0d;
const DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION: u16 = 0x4e0e;
const MAX_PRE_TRANSPORT_WIFI_CONFIGURATION_SENDS: usize = 5;
const MAX_POST_TRANSPORT_WIFI_CONFIGURATION_SENDS: usize = 2;

/// Wireless 0x5703 security values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2WirelessSecurity {
    None,
    Wep,
    WpaWpa2,
    Wpa3Transition,
    Wpa3Only,
}

impl Iap2WirelessSecurity {
    pub fn wire_value(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Wep => 1,
            Self::WpaWpa2 => 2,
            Self::Wpa3Transition => 3,
            Self::Wpa3Only => 4,
        }
    }
}

/// Wireless hotspot and AirPlay endpoint sent in 0x5703 and 0x4301.
#[derive(Clone, PartialEq, Eq)]
pub struct Iap2WirelessCarPlayEndpoint {
    pub ssid: String,
    pub passphrase: String,
    pub channel: u8,
    pub security: Iap2WirelessSecurity,
    pub ip_addresses: Vec<String>,
    pub air_play_port: u16,
    pub device_identifier: String,
    pub public_key: String,
    pub source_version: String,
    pub access_point_bssid: Option<[u8; 6]>,
}

impl Iap2WirelessCarPlayEndpoint {
    pub fn validate(&self) -> Result<(), Iap2Error> {
        validate(!self.ssid.trim().is_empty(), "ssid is required and must not be blank")?;
        validate_no_nul(&self.ssid, "ssid")?;
        validate_no_nul(&self.passphrase, "passphrase")?;
        validate(
            self.security == Iap2WirelessSecurity::None || !self.passphrase.is_empty(),
            "passphrase is required for secured Wi-Fi",
        )?;
        validate(
            !self.ip_addresses.is_empty(),
            "At least one wireless IP address is required",
        )?;
        validate(
            self.ip_addresses
                .iter()
                .all(|address| !address.trim().is_empty() && !address.contains('\0')),
            "Every wireless IP address must be non-blank and must not contain U+0000",
        )?;
        validate(self.air_play_port != 0, "airPlayPort must be in 1..65535")?;
        validate(
            !self.device_identifier.trim().is_empty(),
            "deviceIdentifier is required and must not be blank",
        )?;
        validate_no_nul(&self.device_identifier, "deviceIdentifier")?;
        validate(
            !self.public_key.is_empty(),
            "publicKey is required and must not be empty",
        )?;
        validate_no_nul(&self.public_key, "publicKey")?;
        validate(
            !self.source_version.is_empty(),
            "sourceVersion is required and must not be empty",
        )?;
        validate_no_nul(&self.source_version, "sourceVersion")
    }
}

impl std::fmt::Debug for Iap2WirelessCarPlayEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Iap2WirelessCarPlayEndpoint")
            .field("ssid", &self.ssid)
            .field("passphrase", &"<redacted>")
            .field("channel", &self.channel)
            .field("security", &self.security)
            .field("ip_addresses", &self.ip_addresses)
            .field("air_play_port", &self.air_play_port)
            .field("device_identifier", &self.device_identifier)
            .field("public_key", &self.public_key)
            .field("source_version", &self.source_version)
            .field("access_point_bssid", &self.access_point_bssid)
            .finish()
    }
}

pub struct WirelessControlArgs {
    /// Apply `Iap2IdentificationConfig::for_wireless_link` for the caller's link role before running.
    pub identification: Iap2IdentificationConfig,
    pub endpoint: Iap2WirelessCarPlayEndpoint,
    pub timeout_millis: u64,
    pub location_provider: Option<Arc<dyn Iap2LocationProvider>>,
    pub vehicle_status_provider: Option<Arc<dyn VehicleStatusProvider>>,
    pub on_ready: Arc<dyn Fn() + Send + Sync>,
    /// Runs before each CarPlayStartSession; an error ends the run without sending it.
    pub before_start_session: Arc<dyn Fn() -> Result<(), Iap2Error> + Send + Sync>,
    pub on_start_session_sent: Arc<dyn Fn(Iap2StartSessionSent) + Send + Sync>,
    /// Evaluated only in the authenticated control loop when its original deadline expires; the caller must
    /// prove that the current CarPlay session is usable before keeping it alive.
    pub keep_alive_after_deadline: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_incoming: Arc<dyn Fn(&Iap2Frame) + Send + Sync>,
    pub on_progress: Diag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Iap2WirelessControlStage {
    Identified,
    Authenticated,
    Subscribed,
    WifiConfigSent,
    CarplayStartSent,
    TransportNotified,
    PostTransportWifiConfigSent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2WirelessControlTerminal {
    ChannelClosed,
    TimedOut,
}

/// End state of the control loop only; it is not evidence of a live Wi-Fi or AirPlay session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2WirelessControlResult {
    pub terminal: Iap2WirelessControlTerminal,
    pub stage: Iap2WirelessControlStage,
    pub forwarded_frames: usize,
    pub wifi_configurations_sent: usize,
    pub car_play_start_sessions_sent: usize,
    pub transport_notification_seen: bool,
    pub post_transport_wifi_configurations_sent: usize,
    pub wireless_car_play_available_seen: bool,
}

/// Produced only after StartSession was sent successfully.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Iap2StartSessionSent {
    pub sent_at_nanos: u64,
}

pub(crate) fn send_start_session(
    endpoint: &Iap2WirelessCarPlayEndpoint,
    send: impl FnOnce(&Iap2Frame) -> Result<(), Iap2Error>,
    on_sent: impl FnOnce(Iap2StartSessionSent),
) -> Result<(), Iap2Error> {
    send(&Iap2WirelessControlClient::car_play_start_session(endpoint)?)?;
    on_sent(Iap2StartSessionSent {
        sent_at_nanos: nano_time(),
    });
    Ok(())
}

pub struct Iap2WirelessControlClient {
    session: Arc<dyn CsmSession>,
    mfi: Iap2MfiAuthenticationClient,
}

impl Iap2WirelessControlClient {
    pub const NO_TIMEOUT_MILLIS: u64 = u64::MAX;
    pub const DEFAULT_TIMEOUT_MILLIS: u64 = 60_000;

    pub fn new(session: Arc<dyn CsmSession>, mfi: Iap2MfiAuthenticationClient) -> Self {
        Self { session, mfi }
    }

    pub fn run(&self, args: WirelessControlArgs) -> Result<Iap2WirelessControlResult, Iap2Error> {
        args.endpoint.validate()?;
        validate(
            args.identification.wireless.is_some(),
            "Wireless control requires an Iap2IdentificationConfig with wireless transport",
        )?;
        validate_timeout(args.timeout_millis)?;

        let deadline = WirelessControlDeadline::new(args.timeout_millis);
        let on_progress = &args.on_progress;
        let identification = args
            .identification
            .with_vehicle_status_from(args.vehicle_status_provider.as_deref());
        if identification.vehicle_status_enabled != args.identification.vehicle_status_enabled {
            on_progress("iap2 no battery reading: not declaring an electric vehicle");
        }
        let session = self.session.as_ref();
        Iap2IdentificationClient::identify(
            session,
            &identification,
            deadline.require_remaining(&|| false)?,
            on_progress,
        )?;
        on_progress("iap2 identification accepted");
        self.mfi
            .run(session, deadline.require_remaining(&|| false)?, on_progress)?;
        on_progress("iap2 authentication accepted");

        for subscription in Iap2WiredControlClient::subscriptions()? {
            session.send(&subscription, deadline.require_remaining(&|| false)?)?;
        }
        let mut stage = Iap2WirelessControlStage::Subscribed;
        on_progress("iap2 subscriptions sent");
        (args.on_ready)();

        let keep_alive = args.keep_alive_after_deadline.as_ref();
        let send = |frame: &Iap2Frame| session.send(frame, deadline.require_remaining(keep_alive)?);
        let mut forwarded_frames = 0;
        let mut rx_log = Iap2RxLog::default();
        let mut wifi_configurations_sent = 0;
        let mut car_play_start_sessions_sent = 0;
        let mut pre_transport_wifi_configurations_sent = 0;
        let mut post_transport_wifi_configurations_sent = 0;
        let mut transport_notification_seen = false;
        let mut wireless_car_play_available_seen = false;
        let mut location = Iap2LocationReporter::new(args.location_provider.clone(), on_progress.clone());
        let mut vehicle_status = Iap2VehicleStatusReporter::new(args.vehicle_status_provider, on_progress.clone());
        let _stop_location = StopLocationOnExit(args.location_provider.as_deref());

        let terminal = loop {
            let remaining = deadline.remaining_millis(keep_alive);
            if remaining == 0 {
                break Iap2WirelessControlTerminal::TimedOut;
            }
            location.tick(send)?;
            vehicle_status.tick(send)?;

            let poll_timeout = vehicle_status.poll_timeout(location.poll_timeout(remaining));
            let Some(incoming) = session.recv(poll_timeout)? else {
                if session.is_closed() {
                    break Iap2WirelessControlTerminal::ChannelClosed;
                }
                if deadline.remaining_millis(keep_alive) == 0 {
                    break Iap2WirelessControlTerminal::TimedOut;
                }
                continue;
            };

            match incoming.message_id() {
                REQUEST_ACCESSORY_WIFI_CONFIGURATION => {
                    on_progress("iap2 rx=0x5702 request-wifi-configuration");
                    let (sent, limit, next_stage) = if transport_notification_seen {
                        (
                            &mut post_transport_wifi_configurations_sent,
                            MAX_POST_TRANSPORT_WIFI_CONFIGURATION_SENDS,
                            Iap2WirelessControlStage::PostTransportWifiConfigSent,
                        )
                    } else {
                        (
                            &mut pre_transport_wifi_configurations_sent,
                            MAX_PRE_TRANSPORT_WIFI_CONFIGURATION_SENDS,
                            Iap2WirelessControlStage::WifiConfigSent,
                        )
                    };
                    if *sent >= limit {
                        on_progress("iap2 0x5703 ignored: maximum Wi-Fi configuration sends reached");
                    } else {
                        send(&Self::accessory_wifi_configuration(&args.endpoint)?)?;
                        stage = stage.max(next_stage);
                        wifi_configurations_sent += 1;
                        *sent += 1;
                        on_progress("iap2 tx=0x5703 accessory-wifi-configuration");
                    }
                }
                CARPLAY_AVAILABILITY => {
                    on_progress("iap2 rx=0x4300 carplay-availability");
                    on_progress(&Self::car_play_availability_diagnostic(&incoming));
                    (args.before_start_session)()?;
                    send_start_session(&args.endpoint, send, |sent| (args.on_start_session_sent)(sent))?;
                    stage = stage.max(Iap2WirelessControlStage::CarplayStartSent);
                    car_play_start_sessions_sent += 1;
                    on_progress("iap2 tx=0x4301 carplay-start-session");
                }
                WIRELESS_CARPLAY_UPDATE => {
                    let available = Iap2WirelessMessages::wireless_carplay_availability(&incoming)?;
                    wireless_car_play_available_seen |= available;
                    on_progress(&format!("iap2 rx=0x4e0d wireless-carplay-update available={available}"));
                }
                DEVICE_TRANSPORT_IDENTIFIER_NOTIFICATION => {
                    transport_notification_seen = true;
                    let identifiers = Iap2WirelessMessages::device_transport_identifier(&incoming)?;
                    stage = stage.max(Iap2WirelessControlStage::TransportNotified);
                    on_progress(&format!(
                        "iap2 rx=0x4e0e device-transport-identifier bluetooth={} usb={}; resending 0x5703",
                        identifiers.bluetooth_mac.as_deref().unwrap_or("none"),
                        identifiers.usb_transport_identifier.as_deref().unwrap_or("none"),
                    ));
                    if post_transport_wifi_configurations_sent >= MAX_POST_TRANSPORT_WIFI_CONFIGURATION_SENDS {
                        on_progress("iap2 post-transport 0x5703 ignored: maximum Wi-Fi configuration sends reached");
                    } else {
                        send(&Self::accessory_wifi_configuration(&args.endpoint)?)?;
                        stage = stage.max(Iap2WirelessControlStage::PostTransportWifiConfigSent);
                        wifi_configurations_sent += 1;
                        post_transport_wifi_configurations_sent += 1;
                        on_progress("iap2 tx=0x5703 post-transport accessory-wifi-configuration");
                    }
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
        Ok(Iap2WirelessControlResult {
            terminal,
            stage,
            forwarded_frames,
            wifi_configurations_sent,
            car_play_start_sessions_sent,
            transport_notification_seen,
            post_transport_wifi_configurations_sent,
            wireless_car_play_available_seen,
        })
    }

    pub fn car_play_availability_diagnostic(frame: &Iap2Frame) -> String {
        match Iap2CarPlayMessages::availability(frame) {
            Ok(availability) => {
                let wired = availability_text(availability.wired.and_then(|state| state.available), "unknown");
                let wireless = availability_text(availability.wireless.and_then(|state| state.available), "unknown");
                let theme_assets =
                    availability_text(availability.theme_assets.and_then(|state| state.available), "unknown");
                format!("iap2 availability wired={wired} wireless={wireless} themeAssets={theme_assets}")
            }
            Err(error) => {
                let failure_class = match error {
                    Iap2Error::InvalidArgument(_) => "IllegalArgumentException",
                    _ => "Iap2ProtocolException",
                };
                format!("iap2 availability decode=failed failureClass={failure_class}")
            }
        }
    }

    pub fn accessory_wifi_configuration(endpoint: &Iap2WirelessCarPlayEndpoint) -> Result<Iap2Frame, Iap2Error> {
        endpoint.validate()?;
        Iap2WirelessMessages::accessory_wifi_configuration(
            &endpoint.ssid,
            &endpoint.passphrase,
            endpoint.channel,
            endpoint.security.wire_value(),
            endpoint.access_point_bssid.as_ref().map(<[u8; 6]>::as_slice),
        )
    }

    pub fn car_play_start_session(endpoint: &Iap2WirelessCarPlayEndpoint) -> Result<Iap2Frame, Iap2Error> {
        endpoint.validate()?;
        let mut parameters = Iap2StartSessionParameters::new(
            endpoint.air_play_port,
            endpoint.public_key.clone(),
            endpoint.source_version.clone(),
        );
        parameters.device_identifier = Some(endpoint.device_identifier.clone());
        parameters.wireless = Some(Iap2WirelessSessionParameters::new(
            endpoint.ssid.clone(),
            endpoint.passphrase.clone(),
            endpoint.channel,
            endpoint.ip_addresses.clone(),
            endpoint.security.wire_value(),
        )?);
        Iap2CarPlayMessages::start_session(&parameters)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::control::identification::Iap2WirelessIdentification;
    use crate::control::wired::tests::{
        BRING_UP_SENT, DrainThenClosed, FakeLocation, Progress, bring_up_script, count, empty, fake_mfi, frame,
        start_location, subscription_ids,
    };
    use crate::testing::ScriptedSession;
    use crate::{Iap2Parameter, Iap2ParameterList};

    fn endpoint_with(ap: Option<[u8; 6]>) -> Iap2WirelessCarPlayEndpoint {
        Iap2WirelessCarPlayEndpoint {
            ssid: "LIVI".into(),
            passphrase: "secret123".into(),
            channel: 36,
            security: Iap2WirelessSecurity::Wpa3Transition,
            ip_addresses: vec!["192.168.2.1".into()],
            air_play_port: 49152,
            device_identifier: "dev-1".into(),
            public_key: "aabbcc".into(),
            source_version: "1.0".into(),
            access_point_bssid: ap,
        }
    }

    fn endpoint() -> Iap2WirelessCarPlayEndpoint {
        endpoint_with(None)
    }

    fn parameters(bytes: &[u8]) -> Vec<Iap2Parameter> {
        Iap2ParameterList::parse(bytes).unwrap().as_slice().to_vec()
    }

    fn single(parameters: &[Iap2Parameter], id: u16) -> Vec<u8> {
        let matching: Vec<_> = parameters.iter().filter(|parameter| parameter.id() == id).collect();
        assert_eq!(matching.len(), 1, "parameter {id}");
        matching[0].payload().to_vec()
    }

    fn ids(parameters: &[Iap2Parameter]) -> Vec<u16> {
        parameters.iter().map(Iap2Parameter::id).collect()
    }

    fn u16_values(bytes: &[u8]) -> Vec<u16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn wifi_configuration(endpoint: &Iap2WirelessCarPlayEndpoint) -> Iap2Frame {
        Iap2WirelessControlClient::accessory_wifi_configuration(endpoint).unwrap()
    }

    fn start_session(endpoint: &Iap2WirelessCarPlayEndpoint) -> Iap2Frame {
        Iap2WirelessControlClient::car_play_start_session(endpoint).unwrap()
    }

    fn identification() -> Iap2IdentificationConfig {
        Iap2IdentificationConfig::new_wireless(
            "LIVI",
            "LIVI",
            "LIVI",
            "0123456",
            "1.0.0",
            "1.0",
            Iap2WirelessIdentification::new("AA:BB:CC:DD:EE:FF", "LIVI").unwrap(),
        )
    }

    fn args(progress: &Arc<Progress>) -> WirelessControlArgs {
        WirelessControlArgs {
            identification: identification(),
            endpoint: endpoint(),
            timeout_millis: 5_000,
            location_provider: None,
            vehicle_status_provider: None,
            on_ready: Arc::new(|| {}),
            before_start_session: Arc::new(|| Ok(())),
            on_start_session_sent: Arc::new(|_| {}),
            keep_alive_after_deadline: Arc::new(|| false),
            on_incoming: Arc::new(|_| {}),
            on_progress: progress.diag(),
        }
    }

    fn client(session: Arc<dyn CsmSession>) -> Iap2WirelessControlClient {
        Iap2WirelessControlClient::new(session, fake_mfi())
    }

    fn rejection(endpoint: Iap2WirelessCarPlayEndpoint) -> String {
        match endpoint.validate() {
            Err(Iap2Error::InvalidArgument(message)) => message,
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    #[test]
    fn start_session_event_requires_successful_send_and_follows_the_write() {
        let sent = AtomicBool::new(false);
        let mut events = 0;
        send_start_session(
            &endpoint(),
            |frame| {
                assert_eq!(frame.message_id(), 0x4301);
                sent.store(true, Ordering::SeqCst);
                Ok(())
            },
            |event| {
                assert!(sent.load(Ordering::SeqCst));
                assert!(event.sent_at_nanos > 0);
                events += 1;
            },
        )
        .unwrap();
        assert_eq!(events, 1);
        let failed = send_start_session(
            &endpoint(),
            |_| Err(Iap2Error::Closed("write failed".into())),
            |_| events += 1,
        );
        assert!(matches!(failed, Err(Iap2Error::Closed(_))));
        assert_eq!(events, 1);
    }

    #[test]
    fn availability_flags_do_not_export_transport_identifiers() {
        let wireless = Iap2ParameterList::of(vec![
            Iap2Parameter::new(0, vec![1]).unwrap(),
            Iap2Parameter::new(1, b"Jane's iPhone\0".to_vec()).unwrap(),
        ])
        .encode()
        .unwrap();
        let frame = frame(0x4300, vec![(1, wireless)]);
        assert_eq!(
            Iap2WirelessControlClient::car_play_availability_diagnostic(&frame),
            "iap2 availability wired=unknown wireless=true themeAssets=unknown"
        );
        let malformed = Iap2Frame::new(0x4300, vec![0]).unwrap();
        let diagnostic = Iap2WirelessControlClient::car_play_availability_diagnostic(&malformed);
        assert!(diagnostic.contains("decode=failed"));
        assert!(!diagnostic.contains("Jane"));
    }

    #[test]
    fn accessory_wifi_configuration_matches_livi_vector() {
        let frame = wifi_configuration(&endpoint());

        assert_eq!(
            hex(&frame.encoded_frame().unwrap()),
            "404000275703000900014c49564900000e00027365637265743132330000050003030005000424"
        );
    }

    #[test]
    fn car_play_start_session_matches_livi_wireless_vector() {
        let frame = start_session(&endpoint());

        assert_eq!(
            hex(&frame.encoded_frame().unwrap()),
            concat!(
                "40400060430100350001000900004c49564900000e000173656372657431323300000500022400100003",
                "3139322e3136382e322e31000005000403000800020000c000000a00036465762d3100000b000461",
                "61626263630000080005312e3000",
            )
        );
    }

    #[test]
    fn wireless_identification_advertises_transport_components_without_usb_host() {
        let frame = Iap2IdentificationClient::identification_information(&identification(), &BTreeSet::new()).unwrap();
        let parameters = parameters(frame.payload());

        assert!(!parameters.iter().any(|parameter| parameter.id() == 16));
        assert_eq!(single(&parameters, 8), [0]);

        let bluetooth = self::parameters(&single(&parameters, 17));
        assert_eq!(single(&bluetooth, 1), b"blue\0");
        assert_eq!(single(&bluetooth, 3), [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);

        let wireless = self::parameters(&single(&parameters, 24));
        assert_eq!(single(&wireless, 1), b"LIVI\0");

        let sent = u16_values(&single(&parameters, 6));
        let received = u16_values(&single(&parameters, 7));
        assert!(sent.contains(&0x5703));
        assert!(sent.contains(&0x4301));
        assert!(!sent.contains(&0xae03));
        for id in [0x4300, 0x4e0d, 0x4e0e, 0x5702] {
            assert!(received.contains(&id), "{id:#06x}");
        }
    }

    #[test]
    fn wireless_car_play_update_reads_boolean_availability() {
        let frame = frame(0x4e0d, vec![(0, vec![1])]);

        assert!(Iap2WirelessMessages::wireless_carplay_availability(&frame).unwrap());
    }

    #[test]
    fn wired_identification_keeps_car_play_start_session_declaration() {
        let config = Iap2IdentificationConfig::new("wired", "wired", "test", "1", "1.0", "1.0", 4);
        let frame = Iap2IdentificationClient::identification_information(&config, &BTreeSet::new()).unwrap();
        let parameters = parameters(frame.payload());

        assert!(u16_values(&single(&parameters, 6)).contains(&0x4301));
        assert!(u16_values(&single(&parameters, 7)).contains(&0x4300));
    }

    #[test]
    fn ap_hint_is_encoded_only_in_wifi_configuration_and_does_not_change_receiver_start_identity() {
        let mut ap = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let configured = endpoint_with(Some(ap));
        ap[0] = 0x04;
        assert_eq!(ap[0], 0x04);
        let frame = wifi_configuration(&configured);
        assert_eq!(
            single(&parameters(frame.payload()), 0),
            [0x02, 0x11, 0x22, 0x33, 0x44, 0x55]
        );
        assert_eq!(
            start_session(&endpoint()).encoded_frame().unwrap(),
            start_session(&configured).encoded_frame().unwrap()
        );
        assert!(
            !parameters(wifi_configuration(&endpoint()).payload())
                .iter()
                .any(|parameter| parameter.id() == 0)
        );
    }

    #[test]
    fn same_lan_hint_does_not_leak_into_subsequent_p2p_frames() {
        let before = wifi_configuration(&endpoint()).encoded_frame().unwrap();
        let lan = endpoint_with(Some([2, 3, 4, 5, 6, 7]));
        for _ in 0..2 {
            assert_eq!(ids(&parameters(wifi_configuration(&lan).payload())), [0, 1, 2, 3, 4]);
        }
        assert_eq!(before, wifi_configuration(&endpoint()).encoded_frame().unwrap());
        assert_eq!(
            ids(&parameters(wifi_configuration(&endpoint()).payload())),
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn open_network_encodes_an_empty_credential_in_both_bootstrap_messages() {
        let open = Iap2WirelessCarPlayEndpoint {
            ssid: "Guest".into(),
            passphrase: String::new(),
            channel: 36,
            security: Iap2WirelessSecurity::None,
            ip_addresses: vec!["fe80::1234".into()],
            air_play_port: 7000,
            device_identifier: "dev-1".into(),
            public_key: "aabbcc".into(),
            source_version: "1.0".into(),
            access_point_bssid: None,
        };
        let configuration = parameters(wifi_configuration(&open).payload());
        assert_eq!(single(&configuration, 2), [0]);
        assert_eq!(single(&configuration, 3), [0]);
        let start = parameters(start_session(&open).payload());
        let wireless = parameters(&single(&start, 1));
        assert_eq!(single(&wireless, 1), [0]);
        assert_eq!(single(&wireless, 4), [0]);
    }

    #[test]
    fn secured_session_still_rejects_an_empty_credential() {
        let result =
            Iap2WirelessSessionParameters::new("Guest".into(), String::new(), 36, vec!["fe80::1234".into()], 2);
        assert!(matches!(result, Err(Iap2Error::InvalidArgument(_))));
    }

    #[test]
    fn endpoint_rejects_blank_empty_and_nul_values_and_zero_port() {
        let cases = [
            (
                Iap2WirelessCarPlayEndpoint {
                    ssid: " ".into(),
                    ..endpoint()
                },
                "ssid is required and must not be blank",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    ssid: "LI\0".into(),
                    ..endpoint()
                },
                "ssid must not contain U+0000",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    passphrase: "se\0".into(),
                    ..endpoint()
                },
                "passphrase must not contain U+0000",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    passphrase: String::new(),
                    ..endpoint()
                },
                "passphrase is required for secured Wi-Fi",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    ip_addresses: Vec::new(),
                    ..endpoint()
                },
                "At least one wireless IP address is required",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    ip_addresses: vec!["  ".into()],
                    ..endpoint()
                },
                "Every wireless IP address must be non-blank and must not contain U+0000",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    ip_addresses: vec!["192.168.2.1\0".into()],
                    ..endpoint()
                },
                "Every wireless IP address must be non-blank and must not contain U+0000",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    air_play_port: 0,
                    ..endpoint()
                },
                "airPlayPort must be in 1..65535",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    device_identifier: " ".into(),
                    ..endpoint()
                },
                "deviceIdentifier is required and must not be blank",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    device_identifier: "dev\0".into(),
                    ..endpoint()
                },
                "deviceIdentifier must not contain U+0000",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    public_key: String::new(),
                    ..endpoint()
                },
                "publicKey is required and must not be empty",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    public_key: "aa\0".into(),
                    ..endpoint()
                },
                "publicKey must not contain U+0000",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    source_version: String::new(),
                    ..endpoint()
                },
                "sourceVersion is required and must not be empty",
            ),
            (
                Iap2WirelessCarPlayEndpoint {
                    source_version: "1\0".into(),
                    ..endpoint()
                },
                "sourceVersion must not contain U+0000",
            ),
        ];
        for (endpoint, message) in cases {
            assert_eq!(rejection(endpoint), message);
        }
        let open = Iap2WirelessCarPlayEndpoint {
            security: Iap2WirelessSecurity::None,
            passphrase: String::new(),
            ..endpoint()
        };
        assert!(open.validate().is_ok());
    }

    #[test]
    fn run_requires_a_wireless_identification() {
        let session = ScriptedSession::new();
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.identification = Iap2IdentificationConfig::new("wired", "wired", "test", "1", "1.0", "1.0", 4);

        assert!(matches!(
            client(session.clone()).run(args),
            Err(Iap2Error::InvalidArgument(message))
                if message == "Wireless control requires an Iap2IdentificationConfig with wireless transport"
        ));
        assert!(session.sent().is_empty());
    }

    #[test]
    fn wifi_configuration_requests_are_capped_before_and_after_the_transport_notification() {
        let mut script = bring_up_script();
        script.extend((0..6).map(|_| empty(0x5702)));
        script.extend([
            empty(0x4300),
            frame(0x4e0d, vec![(0, vec![1])]),
            empty(0x4e0e),
            empty(0x5702),
            empty(0x5702),
            empty(0x4e0e),
            empty(0x5000),
        ]);
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let ready = Arc::new(AtomicUsize::new(0));
        let ready_calls = Arc::clone(&ready);
        let forwarded = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen = Arc::clone(&forwarded);
        let mut args = args(&progress);
        args.on_ready = Arc::new(move || {
            ready_calls.fetch_add(1, Ordering::SeqCst);
        });
        args.on_incoming = Arc::new(move |frame| seen.lock().push(frame.message_id()));

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(
            result,
            Iap2WirelessControlResult {
                terminal: Iap2WirelessControlTerminal::ChannelClosed,
                stage: Iap2WirelessControlStage::PostTransportWifiConfigSent,
                forwarded_frames: 1,
                wifi_configurations_sent: 7,
                car_play_start_sessions_sent: 1,
                transport_notification_seen: true,
                post_transport_wifi_configurations_sent: 2,
                wireless_car_play_available_seen: true,
            }
        );
        let mut expected = BRING_UP_SENT.to_vec();
        expected.extend(subscription_ids());
        expected.extend([0x5703; 5]);
        expected.extend([0x4301, 0x5703, 0x5703]);
        assert_eq!(session.inner.sent_ids(), expected);
        assert_eq!(ready.load(Ordering::SeqCst), 1);
        assert_eq!(*forwarded.lock(), [0x5000]);
        assert_eq!(progress.count("iap2 subscriptions sent"), 1);
        assert_eq!(
            progress.count("iap2 0x5703 ignored: maximum Wi-Fi configuration sends reached"),
            2
        );
        assert_eq!(
            progress.count("iap2 post-transport 0x5703 ignored: maximum Wi-Fi configuration sends reached"),
            1
        );
        assert_eq!(
            progress.count("iap2 rx=0x4e0d wireless-carplay-update available=true"),
            1
        );
        assert_eq!(
            progress.count("iap2 rx=0x4e0e device-transport-identifier bluetooth=none usb=none; resending 0x5703"),
            2
        );
    }

    #[test]
    fn the_stage_never_moves_backwards() {
        let mut script = bring_up_script();
        script.extend([empty(0x4300), empty(0x5702)]);
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());

        let result = client(session).run(args(&progress)).unwrap();

        assert_eq!(result.stage, Iap2WirelessControlStage::CarplayStartSent);
        assert_eq!(result.wifi_configurations_sent, 1);
    }

    #[test]
    fn each_start_session_is_checked_before_it_goes_out_and_reported_after() {
        let mut script = bring_up_script();
        script.extend([empty(0x4300), empty(0x4300)]);
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let order = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mut args = args(&progress);
        let checked = Arc::clone(&order);
        args.before_start_session = Arc::new(move || {
            checked.lock().push("check");
            Ok(())
        });
        let reported = Arc::clone(&order);
        args.on_start_session_sent = Arc::new(move |sent| {
            assert!(sent.sent_at_nanos > 0);
            reported.lock().push("sent");
        });

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.car_play_start_sessions_sent, 2);
        assert_eq!(*order.lock(), ["check", "sent", "check", "sent"]);
    }

    #[test]
    fn a_failed_check_ends_the_run_without_a_start_session() {
        let mut script = bring_up_script();
        script.push(empty(0x4300));
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let sent = Arc::new(AtomicUsize::new(0));
        let mut args = args(&progress);
        args.before_start_session = Arc::new(|| Err(Iap2Error::IllegalState("Network is closed".into())));
        let counted = Arc::clone(&sent);
        args.on_start_session_sent = Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
        });

        let result = client(session.clone()).run(args);

        assert!(matches!(result, Err(Iap2Error::IllegalState(message)) if message == "Network is closed"));
        assert!(!session.inner.sent_ids().contains(&0x4301));
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_loop_times_out_without_a_keep_alive() {
        let session = ScriptedSession::new();
        session.deliver_all(bring_up_script());
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.timeout_millis = 200;

        let result = client(session).run(args).unwrap();

        assert_eq!(result.terminal, Iap2WirelessControlTerminal::TimedOut);
        assert_eq!(result.stage, Iap2WirelessControlStage::Subscribed);
    }

    #[test]
    fn a_keep_alive_extends_the_loop_past_its_deadline_until_it_lapses() {
        let session = ScriptedSession::new();
        session.deliver_all(bring_up_script());
        let progress = Arc::new(Progress::default());
        let alive = Arc::new(AtomicBool::new(true));
        let keep_alive = Arc::clone(&alive);
        let mut args = args(&progress);
        args.timeout_millis = 100;
        args.keep_alive_after_deadline = Arc::new(move || keep_alive.load(Ordering::SeqCst));
        let late = Arc::clone(&session);
        let lapse = Arc::clone(&alive);
        let feeder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            lapse.store(false, Ordering::SeqCst);
            late.deliver(empty(0x5000));
        });

        let result = client(session).run(args).unwrap();
        feeder.join().unwrap();

        assert_eq!(result.terminal, Iap2WirelessControlTerminal::TimedOut);
        assert_eq!(result.forwarded_frames, 1);
    }

    #[test]
    fn the_provider_stops_on_a_malformed_notification() {
        let mut script = bring_up_script();
        script.extend([start_location(), frame(0x4e0d, vec![(0, vec![2])])]);
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let location = FakeLocation::new();
        let mut args = args(&progress);
        args.location_provider = Some(location.clone());

        let error = client(session.clone()).run(args).unwrap_err();

        assert!(matches!(error, Iap2Error::Protocol(_)));
        assert_eq!(count(&session.inner.sent_ids(), 0xfffb), 1);
        assert_eq!(location.stops(), 1);
    }

    #[test]
    fn the_provider_stops_when_the_channel_closes() {
        let mut script = bring_up_script();
        script.push(start_location());
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let location = FakeLocation::new();
        let mut args = args(&progress);
        args.location_provider = Some(location.clone());

        let result = client(session).run(args).unwrap();

        assert_eq!(result.terminal, Iap2WirelessControlTerminal::ChannelClosed);
        assert_eq!(location.stops(), 1);
    }

    #[test]
    fn vehicle_status_requests_get_an_immediate_update() {
        let mut script = bring_up_script();
        script.push(empty(0xa100));
        let session = DrainThenClosed::new(script);
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.identification.vehicle_status_enabled = true;
        args.vehicle_status_provider = Some(Arc::new(|| Some(crate::control::wired::tests::snapshot())));

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.forwarded_frames, 0);
        assert_eq!(count(&session.inner.sent_ids(), 0xa101), 1);
    }

    #[test]
    fn unlimited_bring_up_hands_identification_and_mfi_their_maximum_budget() {
        let session = DrainThenClosed::new(bring_up_script());
        let progress = Arc::new(Progress::default());
        let mut args = args(&progress);
        args.timeout_millis = Iap2WirelessControlClient::NO_TIMEOUT_MILLIS;

        let result = client(session.clone()).run(args).unwrap();

        assert_eq!(result.terminal, Iap2WirelessControlTerminal::ChannelClosed);
        let timeouts = session.recv_timeouts.lock().clone();
        assert!(!timeouts.is_empty());
        assert!(timeouts.iter().all(|timeout| *timeout == 300_000));
    }

    #[test]
    fn mfi_rejection_ends_the_run_before_subscriptions_and_on_ready() {
        let session = ScriptedSession::new();
        session.deliver_all([empty(0x1d00), empty(0x1d02), empty(0xaa00), empty(0xaa04)]);
        let progress = Arc::new(Progress::default());
        let ready = Arc::new(AtomicBool::new(false));
        let mut args = args(&progress);
        let signal = Arc::clone(&ready);
        args.on_ready = Arc::new(move || signal.store(true, Ordering::SeqCst));

        let error = client(session.clone()).run(args).unwrap_err();

        assert!(matches!(
            error,
            Iap2Error::Mfi(cars_mfi::MfiError::Iap2Authentication(message))
                if message == "iPhone sent AuthenticationFailed"
        ));
        assert_eq!(session.sent_ids(), [0x1d01, 0xaa01]);
        assert!(!ready.load(Ordering::SeqCst));
    }
}
