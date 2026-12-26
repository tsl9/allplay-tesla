// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (com/shilapi/xcertplay/transport/Iap2IdentificationClient.kt).

use std::collections::BTreeSet;

use cars_core::Diag;
use cars_core::time::{deadline_after_millis, remaining_millis};

use crate::catalog::endpoint::Iap2Endpoints;
use crate::control::location::Iap2LocationMessages;
use crate::control::vehicle_status::{EvChargingConnectors, Iap2VehicleStatus};
use crate::message::messages::Iap2Messages;
use crate::{CsmSession, Iap2Error, Iap2Frame, Iap2ParameterList};

const MAXIMUM_TIMEOUT_MILLIS: u64 = 5 * 60 * 1_000;
const MAX_REJECTED_MESSAGE_IDS: usize = 32;
const POWER_SOURCE_UPDATE: u16 = 0xae03;
const CARPLAY_AVAILABILITY: u16 = 0x4300;
const CARPLAY_START_SESSION: u16 = 0x4301;
const ACCESSORY_WIFI_CONFIGURATION_INFORMATION: u16 = 0x5703;
const WIRELESS_PHONE_MESSAGES: [u16; 3] = [0x4e0d, 0x4e0e, 0x5702];
const ROUTE_GUIDANCE_MESSAGES: [u16; 5] = [0x5200, 0x5201, 0x5202, 0x5203, 0x5204];
const AUTHENTICATION_MESSAGES: std::ops::RangeInclusive<u16> = 0xaa00..=0xaa05;

const MESSAGES_SENT_BY_ACCESSORY: [u16; 14] = [
    0xaa01,
    0xaa03,
    0x5000,
    0x5002,
    0x5200,
    0x5203,
    0xae00,
    0xae02,
    0x4157,
    0x4159,
    0x4154,
    0x4156,
    POWER_SOURCE_UPDATE,
    CARPLAY_START_SESSION,
];
const MESSAGES_RECEIVED_FROM_PHONE: [u16; 14] = [
    0xaa00,
    0xaa02,
    0xaa04,
    0xaa05,
    0xea00,
    0xea01,
    0x5001,
    0x5201,
    0x5202,
    0x5204,
    0xae01,
    0x4158,
    0x4155,
    CARPLAY_AVAILABILITY,
];

/// The wireless transport identity advertised on the Bluetooth identification session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2WirelessIdentification {
    bluetooth_mac: String,
    ssid: String,
    mac_bytes: [u8; 6],
}

impl Iap2WirelessIdentification {
    pub fn new(bluetooth_mac: &str, ssid: &str) -> Result<Self, Iap2Error> {
        let mac_bytes = parse_mac(bluetooth_mac).ok_or_else(|| {
            Iap2Error::InvalidArgument("bluetoothMac must be six colon-separated hexadecimal bytes".into())
        })?;
        if ssid.trim().is_empty() {
            return Err(Iap2Error::InvalidArgument("Wireless SSID must not be blank".into()));
        }
        if ssid.contains('\0') {
            return Err(Iap2Error::InvalidArgument(
                "Wireless SSID must not contain U+0000".into(),
            ));
        }
        Ok(Self {
            bluetooth_mac: bluetooth_mac.to_owned(),
            ssid: ssid.to_owned(),
            mac_bytes,
        })
    }

    pub fn bluetooth_mac(&self) -> &str {
        &self.bluetooth_mac
    }

    pub fn ssid(&self) -> &str {
        &self.ssid
    }

    pub fn bluetooth_mac_bytes(&self) -> [u8; 6] {
        self.mac_bytes
    }
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes = text.as_bytes();
    if bytes.len() != 17 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (index, byte) in mac.iter_mut().enumerate() {
        let start = index * 3;
        if index < 5 && bytes[start + 2] != b':' {
            return None;
        }
        let pair = text.get(start..start + 2)?;
        if !pair.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(mac)
}

/// Identity for the wired or wireless iAP2 identification exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2IdentificationConfig {
    pub name: String,
    pub model_identifier: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub firmware_version: String,
    pub hardware_version: String,
    /// The iPhone USB interface used by CarPlay, supplied explicitly by the deployment.
    pub car_play_usb_interface_number: u8,
    pub language: String,
    /// This app's own EA protocol identifier; it deliberately does not claim a CarPlay EA flag.
    pub external_accessory_protocol: String,
    /// Some selects the wireless Bluetooth and WirelessCarPlay transport components.
    pub wireless: Option<Iap2WirelessIdentification>,
    /// Advertises and enables iAP2 LocationInformation from the accessory to the phone.
    pub location_information_enabled: bool,
    /// Declares an electric vehicle and answers the phone's vehicle-status subscription.
    pub vehicle_status_enabled: bool,
    /// The charging inlets declared with `vehicle_status_enabled`.
    pub charging_connectors: EvChargingConnectors,
    /// Also offer wheel speed ($PASCD) in the location component; needs `location_information_enabled`.
    pub vehicle_speed_enabled: bool,
    /// ChairPlay: false leaves route guidance out of the Bluetooth link's identification.
    pub bootstrap_route_guidance: bool,
    /// ChairPlay: declares the RouteGuidanceDisplayComponent and its messages; `for_wireless_link` sets it per link.
    pub route_guidance_enabled: bool,
    /// ChairPlay: false leaves 0x4300/0x4301 out on every link, as for an older iOS.
    pub car_play_availability_enabled: bool,
}

impl Iap2IdentificationConfig {
    pub const DEFAULT_LANGUAGE: &'static str = "en";
    pub const DEFAULT_EXTERNAL_ACCESSORY_PROTOCOL: &'static str = "com.shilapi.xcertplay";

    pub fn new(
        name: &str,
        model_identifier: &str,
        manufacturer: &str,
        serial_number: &str,
        firmware_version: &str,
        hardware_version: &str,
        car_play_usb_interface_number: u8,
    ) -> Self {
        Self {
            name: name.to_owned(),
            model_identifier: model_identifier.to_owned(),
            manufacturer: manufacturer.to_owned(),
            serial_number: serial_number.to_owned(),
            firmware_version: firmware_version.to_owned(),
            hardware_version: hardware_version.to_owned(),
            car_play_usb_interface_number,
            language: Self::DEFAULT_LANGUAGE.to_owned(),
            external_accessory_protocol: Self::DEFAULT_EXTERNAL_ACCESSORY_PROTOCOL.to_owned(),
            wireless: None,
            location_information_enabled: false,
            vehicle_status_enabled: false,
            charging_connectors: EvChargingConnectors::default(),
            vehicle_speed_enabled: false,
            bootstrap_route_guidance: true,
            route_guidance_enabled: true,
            car_play_availability_enabled: true,
        }
    }

    /// The Kotlin secondary constructor: wireless transport, USB interface 0.
    pub fn new_wireless(
        name: &str,
        model_identifier: &str,
        manufacturer: &str,
        serial_number: &str,
        firmware_version: &str,
        hardware_version: &str,
        wireless: Iap2WirelessIdentification,
    ) -> Self {
        Self {
            wireless: Some(wireless),
            ..Self::new(
                name,
                model_identifier,
                manufacturer,
                serial_number,
                firmware_version,
                hardware_version,
                0,
            )
        }
    }

    /// The checks of the Kotlin constructor.
    pub fn validate(&self) -> Result<(), Iap2Error> {
        let identity = [
            &self.name,
            &self.model_identifier,
            &self.manufacturer,
            &self.serial_number,
            &self.firmware_version,
            &self.hardware_version,
        ];
        if identity.iter().any(|value| value.trim().is_empty()) {
            return Err(Iap2Error::InvalidArgument(
                "Identification identity strings must not be blank".into(),
            ));
        }
        if self.language.trim().is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "Identification language must not be blank".into(),
            ));
        }
        if self.external_accessory_protocol.trim().is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "External accessory protocol must not be blank".into(),
            ));
        }
        let nul_terminated = identity
            .iter()
            .copied()
            .chain([&self.language, &self.external_accessory_protocol]);
        if nul_terminated.into_iter().any(|value| value.contains('\0')) {
            return Err(Iap2Error::InvalidArgument(
                "NUL-terminated identification strings must not contain U+0000".into(),
            ));
        }
        Ok(())
    }

    /// Identification for one wireless link: long-lived accessory data is not advertised on Bluetooth.
    pub fn for_wireless_link(&self, role: Iap2WirelessLinkRole, wireless: &Iap2WirelessIdentification) -> Self {
        let mut config = self.clone();
        config.wireless = Some(wireless.clone());
        if role == Iap2WirelessLinkRole::BluetoothBootstrap {
            config.location_information_enabled = false;
            config.vehicle_status_enabled = false;
            config.vehicle_speed_enabled = false;
            config.route_guidance_enabled = self.bootstrap_route_guidance;
        }
        config
    }
}

/// The two iAP2 links of one wireless CarPlay connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2WirelessLinkRole {
    /// Short-lived RFCOMM link used only to authenticate and hand the iPhone the Wi-Fi endpoint.
    BluetoothBootstrap,
    /// Long-lived iAP2 DataStream inside the active Wi-Fi AirPlay session.
    RuntimeTunnel,
}

/// Bounded diagnostic values from IdentificationRejected parameter 6 or 7, not negotiated features.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2RejectedMessageList {
    pub message_ids: Vec<u16>,
    pub payload_count: usize,
    pub empty_payload_count: usize,
    pub malformed_payload_count: usize,
    pub omitted_message_count: usize,
}

fn hexadecimal_ids<'a>(ids: impl IntoIterator<Item = &'a u16>) -> String {
    let parts: Vec<String> = ids.into_iter().map(|id| format!("0x{id:04x}")).collect();
    format!("[{}]", parts.join(", "))
}

impl Iap2RejectedMessageList {
    pub fn diagnostic(&self) -> String {
        let distinct: BTreeSet<u16> = self.message_ids.iter().copied().collect();
        format!(
            "{} payloads={} empty={} malformed={} duplicateParameters={} duplicateRetainedIds={} omitted={}",
            hexadecimal_ids(&self.message_ids),
            self.payload_count,
            self.empty_payload_count,
            self.malformed_payload_count,
            self.payload_count > 1,
            self.message_ids.len() != distinct.len(),
            self.omitted_message_count,
        )
    }
}

/// Identification failures distinguished from the underlying iAP2 transport failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Iap2IdentificationError {
    Rejected {
        /// In wire order, without repeats.
        parameter_ids: Vec<u16>,
        unsupported_messages_sent: Option<Iap2RejectedMessageList>,
        unsupported_messages_received: Option<Iap2RejectedMessageList>,
    },
    UnexpectedMessage(u16),
}

impl std::fmt::Display for Iap2IdentificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected {
                parameter_ids,
                unsupported_messages_sent,
                unsupported_messages_received,
            } => {
                let sorted: BTreeSet<u16> = parameter_ids.iter().copied().collect();
                let describe = |list: &Option<Iap2RejectedMessageList>| {
                    list.as_ref()
                        .map_or_else(|| "absent".to_owned(), Iap2RejectedMessageList::diagnostic)
                };
                write!(
                    f,
                    "iAP2 identification rejected before MFi authentication; parameters {}; \
                     unsupported messages sent={} received={}",
                    hexadecimal_ids(&sorted),
                    describe(unsupported_messages_sent),
                    describe(unsupported_messages_received),
                )
            }
            Self::UnexpectedMessage(message_id) => {
                write!(f, "Unexpected iAP2 identification message 0x{message_id:04x}")
            }
        }
    }
}

impl std::error::Error for Iap2IdentificationError {}

impl Iap2IdentificationError {
    pub fn omittable_messages(&self) -> Option<BTreeSet<u16>> {
        let Self::Rejected {
            parameter_ids,
            unsupported_messages_sent,
            unsupported_messages_received,
        } = self
        else {
            return None;
        };
        if parameter_ids.is_empty() || parameter_ids.iter().any(|id| !matches!(id, 6 | 7)) {
            return None;
        }
        let mut ids = BTreeSet::new();
        for list in [unsupported_messages_sent, unsupported_messages_received]
            .into_iter()
            .flatten()
        {
            if list.malformed_payload_count > 0 || list.omitted_message_count > 0 {
                return None;
            }
            ids.extend(list.message_ids.iter().copied());
        }
        if ids.is_empty() || ids.iter().any(|id| AUTHENTICATION_MESSAGES.contains(id)) {
            return None;
        }
        Some(ids)
    }
}

fn rejected_message_list(parameters: &Iap2ParameterList, id: u16) -> Option<Iap2RejectedMessageList> {
    let mut list = Iap2RejectedMessageList {
        message_ids: Vec::new(),
        payload_count: 0,
        empty_payload_count: 0,
        malformed_payload_count: 0,
        omitted_message_count: 0,
    };
    for parameter in parameters.as_slice().iter().filter(|parameter| parameter.id() == id) {
        list.payload_count += 1;
        let payload = parameter.payload();
        if payload.is_empty() {
            list.empty_payload_count += 1;
        } else if !payload.len().is_multiple_of(2) {
            list.malformed_payload_count += 1;
        } else {
            // Rejection parameters 6 and 7 carry big-endian message IDs, including repeats.
            let remaining = MAX_REJECTED_MESSAGE_IDS - list.message_ids.len();
            list.omitted_message_count += (payload.len() / 2).saturating_sub(remaining);
            list.message_ids.extend(
                payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .take(remaining)
                    .copied()
                    .map(u16::from_be_bytes),
            );
        }
    }
    (list.payload_count > 0).then_some(list)
}

/// Accessory-side wired or wireless identification over an already owned CSM session. It neither invokes
/// MFi nor starts any CarPlay, subscription, power, media or UI service.
pub struct Iap2IdentificationClient;

impl Iap2IdentificationClient {
    pub const START_IDENTIFICATION: u16 = 0x1d00;
    pub const IDENTIFICATION_INFORMATION: u16 = 0x1d01;
    pub const IDENTIFICATION_ACCEPTED: u16 = 0x1d02;
    pub const IDENTIFICATION_REJECTED: u16 = 0x1d03;
    pub const DEFAULT_TIMEOUT_MILLIS: u64 = 10_000;

    /// Waits for link negotiation, then completes the 1D00/1D01/1D02 exchange, retrying once without
    /// messages an older iOS rejects.
    pub fn identify(
        session: &dyn CsmSession,
        config: &Iap2IdentificationConfig,
        timeout_millis: u64,
        on_progress: &Diag,
    ) -> Result<(), Iap2Error> {
        if !(1..=MAXIMUM_TIMEOUT_MILLIS).contains(&timeout_millis) {
            return Err(Iap2Error::InvalidArgument(format!(
                "timeoutMillis must be in 1..{MAXIMUM_TIMEOUT_MILLIS}"
            )));
        }
        let deadline = deadline_after_millis(timeout_millis);
        let remaining = || match remaining_millis(deadline) {
            0 => Err(Iap2Error::TimedOut("iAP2 identification timed out".into())),
            millis => Ok(millis.min(MAXIMUM_TIMEOUT_MILLIS)),
        };
        if !session.await_ready(remaining()?) {
            return Err(Iap2Error::TimedOut(
                "Timed out waiting for iAP2 control session readiness".into(),
            ));
        }

        let mut omitted = BTreeSet::new();
        loop {
            let frame = session
                .recv(remaining()?)?
                .ok_or_else(|| Iap2Error::TimedOut("Timed out waiting for iAP2 identification".into()))?;
            match frame.message_id() {
                Self::START_IDENTIFICATION => {}
                Self::IDENTIFICATION_ACCEPTED => return Ok(()),
                Self::IDENTIFICATION_REJECTED => {
                    let rejection = Self::identification_rejection(&frame)?;
                    if !omitted.is_empty() {
                        return Err(rejection.into());
                    }
                    omitted = rejection.omittable_messages().ok_or(rejection)?;
                    on_progress(&format!(
                        "iap2 identification retry without unsupported messages {}",
                        hexadecimal_ids(&omitted)
                    ));
                }
                id => return Err(Iap2IdentificationError::UnexpectedMessage(id).into()),
            }
            let response = Self::identification_information(config, &omitted)?;
            session.send(&response, remaining()?)?;
        }
    }

    pub fn identification_rejection(frame: &Iap2Frame) -> Result<Iap2IdentificationError, Iap2Error> {
        let parameters = frame.body()?;
        let mut seen = BTreeSet::new();
        let parameter_ids = parameters
            .as_slice()
            .iter()
            .map(|parameter| parameter.id())
            .filter(|id| seen.insert(*id))
            .collect();
        Ok(Iap2IdentificationError::Rejected {
            parameter_ids,
            unsupported_messages_sent: rejected_message_list(&parameters, 6),
            unsupported_messages_received: rejected_message_list(&parameters, 7),
        })
    }

    pub fn identification_information(
        config: &Iap2IdentificationConfig,
        rejected: &BTreeSet<u16>,
    ) -> Result<Iap2Frame, Iap2Error> {
        config.validate()?;
        let wireless = config.wireless.as_ref();
        let mut sent = MESSAGES_SENT_BY_ACCESSORY.to_vec();
        let mut received = MESSAGES_RECEIVED_FROM_PHONE.to_vec();
        if config.location_information_enabled {
            sent.push(Iap2LocationMessages::LOCATION_INFORMATION);
            received.extend([
                Iap2LocationMessages::START_LOCATION_INFORMATION,
                Iap2LocationMessages::STOP_LOCATION_INFORMATION,
            ]);
        }
        if config.vehicle_status_enabled {
            sent.push(Iap2VehicleStatus::VEHICLE_STATUS_UPDATE);
            received.extend([
                Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES,
                Iap2VehicleStatus::STOP_VEHICLE_STATUS_UPDATES,
            ]);
        }
        if wireless.is_some() {
            sent.retain(|&id| id != POWER_SOURCE_UPDATE);
            sent.push(ACCESSORY_WIFI_CONFIGURATION_INFORMATION);
            received.extend(WIRELESS_PHONE_MESSAGES);
        }
        let is_offered = |id: &u16| {
            !rejected.contains(id)
                && (config.car_play_availability_enabled
                    || !matches!(*id, CARPLAY_AVAILABILITY | CARPLAY_START_SESSION))
                && (config.route_guidance_enabled || !ROUTE_GUIDANCE_MESSAGES.contains(id))
        };
        sent.retain(is_offered);
        received.retain(is_offered);

        Iap2Messages::build(Iap2Endpoints::IDENTIFICATION_INFORMATION, |body| {
            body.string(0, &config.name)
                .string(1, &config.model_identifier)
                .string(2, &config.manufacturer)
                .string(3, &config.serial_number)
                .string(4, &config.firmware_version)
                .string(5, &config.hardware_version)
                .u16_list(6, &sent)
                .u16_list(7, &received)
                .u8(8, if wireless.is_none() { 2 } else { 0 })
                .u16(9, 20)
                .group(10, |group| {
                    group.u8(0, 1).string(1, &config.external_accessory_protocol).u8(2, 0);
                })
                .string(12, &config.language)
                .strings(13, &[&config.language]);
            if let Some(wireless) = wireless {
                body.group(17, |group| {
                    group
                        .u16(0, 0)
                        .string(1, "blue")
                        .void(2)
                        .bytes(3, &wireless.bluetooth_mac_bytes())
                        .string(4, "blue")
                        .void(5);
                });
                body.group(24, |group| {
                    group
                        .u16(0, 1)
                        .string(1, wireless.ssid())
                        .void(2)
                        .u16(3, 1)
                        .void(4)
                        .void(5);
                });
            } else {
                body.group(16, |group| {
                    group
                        .u16(0, 0)
                        .string(1, "USBHostTransport")
                        .void(2)
                        .u8(3, config.car_play_usb_interface_number)
                        .void(4);
                });
            }
            if config.vehicle_status_enabled {
                Iap2VehicleStatus::electric_vehicle_components(body, &config.manufacturer, config.charging_connectors);
            }
            if config.location_information_enabled {
                body.group(22, |group| {
                    group
                        .u16(0, 0)
                        .string(1, &config.name)
                        .void(17)
                        .void(18)
                        .optional_void(20, config.vehicle_speed_enabled);
                });
            }
            if config.route_guidance_enabled {
                body.group(30, |group| {
                    // Without the road name and lane limits, iOS can omit those guidance updates.
                    group
                        .u16(0, 42)
                        .string(1, "RouteGuidanceDisplayComponent")
                        .u16(2, 256)
                        .u16(3, 256)
                        .u16(4, 256)
                        .u16(5, 256)
                        .u16(6, 6)
                        .u16(7, 256)
                        .u16(8, 6);
                });
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cars_core::diag::no_diag;
    use parking_lot::Mutex;

    use super::*;
    use crate::body::reader::Iap2BodyReader;
    use crate::message::messages::Iap2ControlMessages;
    use crate::testing::ScriptedSession;

    use Iap2IdentificationClient as Client;
    use Iap2WirelessLinkRole::{BluetoothBootstrap, RuntimeTunnel};

    fn config(name: &str, manufacturer: &str) -> Iap2IdentificationConfig {
        Iap2IdentificationConfig::new(name, name, manufacturer, "test", "1", "1", 3)
    }

    fn wireless(ssid: &str) -> Iap2WirelessIdentification {
        Iap2WirelessIdentification::new("AA:BB:CC:DD:EE:FF", ssid).unwrap()
    }

    fn identification(config: &Iap2IdentificationConfig) -> Iap2BodyReader {
        Iap2BodyReader::of(&Client::identification_information(config, &BTreeSet::new()).unwrap()).unwrap()
    }

    fn empty_frame(id: u16) -> Iap2Frame {
        Iap2Frame::new(id, Vec::new()).unwrap()
    }

    fn rejected(parameters: &[(u16, &[u8])]) -> Iap2Frame {
        Iap2Messages::build_raw(Client::IDENTIFICATION_REJECTED, |body| {
            for &(id, payload) in parameters {
                body.bytes(id, payload);
            }
        })
        .unwrap()
    }

    fn rejection_fields(
        error: &Iap2IdentificationError,
    ) -> (
        &[u16],
        Option<&Iap2RejectedMessageList>,
        Option<&Iap2RejectedMessageList>,
    ) {
        let Iap2IdentificationError::Rejected {
            parameter_ids,
            unsupported_messages_sent,
            unsupported_messages_received,
        } = error
        else {
            panic!("expected a rejection")
        };
        (
            parameter_ids,
            unsupported_messages_sent.as_ref(),
            unsupported_messages_received.as_ref(),
        )
    }

    fn older_ios() -> Iap2Frame {
        rejected(&[(6, &[0x43, 0x01]), (7, &[0x43, 0x00])])
    }

    fn sent_messages(session: &ScriptedSession, index: usize) -> Vec<u16> {
        Iap2BodyReader::of(&session.sent()[index]).unwrap().u16_list(6).unwrap()
    }

    fn is_rejected(result: Result<(), Iap2Error>) -> bool {
        matches!(result, Err(Iap2Error::Identification(error)) if matches!(*error, Iap2IdentificationError::Rejected { .. }))
    }

    #[test]
    fn wireless_identification_validates_mac_and_ssid() {
        let wireless = Iap2WirelessIdentification::new("aa:BB:0c:dd:ee:01", "Car").unwrap();
        assert_eq!(wireless.bluetooth_mac_bytes(), [0xaa, 0xbb, 0x0c, 0xdd, 0xee, 0x01]);
        assert!(Iap2WirelessIdentification::new("aa:bb:cc:dd:ee", "Car").is_err());
        assert!(Iap2WirelessIdentification::new("aa-bb-cc-dd-ee-ff", "Car").is_err());
        assert!(Iap2WirelessIdentification::new("aa:bb:cc:dd:ee:fg", "Car").is_err());
        assert!(Iap2WirelessIdentification::new("aa:bb:cc:dd:ee:ff", " ").is_err());
        assert!(Iap2WirelessIdentification::new("aa:bb:cc:dd:ee:ff", "a\0b").is_err());
    }

    #[test]
    fn config_defaults_and_validation() {
        let config = Iap2IdentificationConfig::new("cars", "cars", "cars", "1", "1.0", "1.0", 2);
        assert_eq!(config.language, "en");
        assert_eq!(config.external_accessory_protocol, "com.shilapi.xcertplay");
        assert!(
            config.bootstrap_route_guidance && config.route_guidance_enabled && config.car_play_availability_enabled
        );
        assert_eq!(config.charging_connectors, EvChargingConnectors::Ccs2Type2);
        assert!(config.validate().is_ok());
        let blank = Iap2IdentificationConfig {
            serial_number: " ".into(),
            ..config.clone()
        };
        assert!(blank.validate().is_err());
        let nul = Iap2IdentificationConfig {
            language: "e\0n".into(),
            ..config
        };
        assert!(nul.validate().is_err());
    }

    #[test]
    fn rejection_messages_match_the_kotlin() {
        let error = Iap2IdentificationError::Rejected {
            parameter_ids: vec![7, 6],
            unsupported_messages_sent: None,
            unsupported_messages_received: Some(Iap2RejectedMessageList {
                message_ids: vec![0x4300, 0x4301, 0x4300],
                payload_count: 2,
                empty_payload_count: 0,
                malformed_payload_count: 1,
                omitted_message_count: 0,
            }),
        };
        assert_eq!(
            error.to_string(),
            "iAP2 identification rejected before MFi authentication; parameters [0x0006, 0x0007]; \
             unsupported messages sent=absent received=[0x4300, 0x4301, 0x4300] payloads=2 empty=0 malformed=1 \
             duplicateParameters=true duplicateRetainedIds=true omitted=0"
        );
        assert_eq!(
            Iap2IdentificationError::UnexpectedMessage(0xaa00).to_string(),
            "Unexpected iAP2 identification message 0xaa00"
        );
    }

    #[test]
    fn protocol_fixture_retains_unsupported_messages_instead_of_only_parameter_ids() {
        let frame = Iap2Frame::new(
            Client::IDENTIFICATION_REJECTED,
            vec![0, 4, 0, 30, 0, 6, 0, 6, 0x41, 0x5a, 0, 4, 0, 20],
        )
        .unwrap();
        let error = Client::identification_rejection(&frame).unwrap();
        let (ids, sent, received) = rejection_fields(&error);
        assert_eq!(ids, &[30, 6, 20]);
        assert_eq!(sent.unwrap().message_ids, [0x415a]);
        assert!(received.is_none());
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("before MFi authentication"));
        assert!(diagnostic.contains("sent=[0x415a]"));
        assert!(!diagnostic.contains("no optional components"));
    }

    #[test]
    fn received_message_ids_are_unsigned_big_endian_and_separate_from_sent_messages() {
        let error =
            Client::identification_rejection(&rejected(&[(6, &[0x50, 1]), (7, &[0xaa, 0, 0xff, 0xff])])).unwrap();
        let (_, sent, received) = rejection_fields(&error);
        assert_eq!(sent.unwrap().message_ids, [0x5001]);
        assert_eq!(received.unwrap().message_ids, [0xaa00, 0xffff]);
        assert!(error.to_string().contains("received=[0xaa00, 0xffff]"));
    }

    #[test]
    fn empty_and_odd_length_payloads_remain_distinct_and_do_not_invent_message_ids() {
        let error = Client::identification_rejection(&rejected(&[(6, &[]), (7, &[0x41, 0x5a, 0x50])])).unwrap();
        let (_, sent, received) = rejection_fields(&error);
        let sent = sent.unwrap();
        let received = received.unwrap();
        assert!(sent.message_ids.is_empty());
        assert_eq!((sent.empty_payload_count, sent.malformed_payload_count), (1, 0));
        assert!(received.message_ids.is_empty());
        assert_eq!((received.empty_payload_count, received.malformed_payload_count), (0, 1));
        assert!(error.to_string().contains("sent=[] payloads=1 empty=1 malformed=0"));
        assert!(error.to_string().contains("received=[] payloads=1 empty=0 malformed=1"));
    }

    #[test]
    fn repeated_parameters_and_message_ids_are_visible_in_wire_order() {
        let error = Client::identification_rejection(&rejected(&[
            (6, &[0x50, 0, 0x50, 0]),
            (6, &[]),
            (6, &[0x52, 0]),
            (7, &[0]),
            (7, &[0x4e, 0x0d]),
        ]))
        .unwrap();
        let (_, sent, received) = rejection_fields(&error);
        let sent = sent.unwrap();
        let received = received.unwrap();
        assert_eq!(sent.message_ids, [0x5000, 0x5000, 0x5200]);
        assert_eq!((sent.payload_count, sent.empty_payload_count), (3, 1));
        assert_eq!(received.message_ids, [0x4e0d]);
        assert_eq!((received.payload_count, received.malformed_payload_count), (2, 1));
        assert!(
            sent.diagnostic()
                .contains("duplicateParameters=true duplicateRetainedIds=true")
        );
        assert!(
            received
                .diagnostic()
                .contains("duplicateParameters=true duplicateRetainedIds=false")
        );
    }

    #[test]
    fn message_id_diagnostics_are_bounded_across_repeated_parameters_in_each_direction() {
        let values: Vec<_> = (0u16..40).flat_map(u16::to_be_bytes).collect();
        let error =
            Client::identification_rejection(&rejected(&[(6, &values[..40]), (6, &values[40..]), (7, &values)]))
                .unwrap();
        let (_, sent, received) = rejection_fields(&error);
        for list in [sent.unwrap(), received.unwrap()] {
            assert_eq!(list.message_ids, (0..32).collect::<Vec<_>>());
            assert_eq!(list.omitted_message_count, 8);
            assert!(list.diagnostic().contains("omitted=8"));
            assert!(!list.diagnostic().contains("0x0020"));
        }
        assert!(error.omittable_messages().is_none());
    }

    #[test]
    fn other_rejected_parameter_payloads_are_not_exported() {
        let error = Client::identification_rejection(&rejected(&[(1, b"private phone name")])).unwrap();
        assert_eq!(rejection_fields(&error), (&[1][..], None, None));
        assert!(!error.to_string().contains("private phone name"));
    }

    #[test]
    fn rejected_constructor_owns_parameter_ids() {
        let mut ids = vec![6, 7];
        let rejected = Iap2IdentificationError::Rejected {
            parameter_ids: ids.clone(),
            unsupported_messages_sent: None,
            unsupported_messages_received: None,
        };
        ids.clear();
        assert_eq!(rejection_fields(&rejected), (&[6, 7][..], None, None));
    }

    #[test]
    fn only_message_list_rejections_can_be_corrected() {
        assert_eq!(
            Client::identification_rejection(&older_ios())
                .unwrap()
                .omittable_messages(),
            Some(BTreeSet::from([0x4300, 0x4301]))
        );
        for frame in [
            rejected(&[(16, &[])]),
            rejected(&[(6, &[0x43, 0x01]), (16, &[])]),
            rejected(&[(6, &[0xaa, 0x01])]),
            rejected(&[(7, &[0x43, 0x00, 0x50])]),
            rejected(&[(6, &[])]),
        ] {
            assert!(
                Client::identification_rejection(&frame)
                    .unwrap()
                    .omittable_messages()
                    .is_none()
            );
        }
    }

    #[test]
    fn omitted_messages_leave_both_lists_in_every_transport() {
        let wired = config("DiPlay", "BYD");
        let wireless = Iap2IdentificationConfig {
            wireless: Some(wireless("DiPlay")),
            ..wired.clone()
        };
        for config in [&wired, &wireless] {
            let frame = Client::identification_information(config, &BTreeSet::from([0x4300, 0x4301])).unwrap();
            let body = Iap2BodyReader::of(&frame).unwrap();
            let sent = body.u16_list(6).unwrap();
            let received = body.u16_list(7).unwrap();
            assert!(!sent.contains(&0x4301));
            assert!(!received.contains(&0x4300));
            assert!(sent.contains(&0xaa03));
            assert!(received.contains(&0xaa05));
        }
    }

    #[test]
    fn older_ios_is_identified_on_the_second_attempt() {
        let phone = ScriptedSession::new();
        phone.deliver_all([
            empty_frame(Client::START_IDENTIFICATION),
            older_ios(),
            empty_frame(Client::IDENTIFICATION_ACCEPTED),
        ]);
        let progress = Arc::new(Mutex::new(Vec::new()));
        let record = progress.clone();
        let on_progress: Diag = Arc::new(move |line| record.lock().push(line.to_owned()));
        Client::identify(phone.as_ref(), &config("DiPlay", "BYD"), 1_000, &on_progress).unwrap();
        assert_eq!(phone.sent().len(), 2);
        assert!(sent_messages(&phone, 0).contains(&0x4301));
        assert!(!sent_messages(&phone, 1).contains(&0x4301));
        assert_eq!(
            *progress.lock(),
            ["iap2 identification retry without unsupported messages [0x4300, 0x4301]"]
        );
    }

    #[test]
    fn a_second_rejection_still_fails() {
        let phone = ScriptedSession::new();
        phone.deliver_all([empty_frame(Client::START_IDENTIFICATION), older_ios(), older_ios()]);
        assert!(is_rejected(Client::identify(
            phone.as_ref(),
            &config("DiPlay", "BYD"),
            1_000,
            &no_diag()
        )));
        assert_eq!(phone.sent().len(), 2);
    }

    #[test]
    fn a_rejection_that_cannot_be_corrected_fails_without_resending() {
        let phone = ScriptedSession::new();
        phone.deliver_all([
            empty_frame(Client::START_IDENTIFICATION),
            rejected(&[(16, &[])]),
            empty_frame(Client::IDENTIFICATION_ACCEPTED),
        ]);
        assert!(is_rejected(Client::identify(
            phone.as_ref(),
            &config("DiPlay", "BYD"),
            1_000,
            &no_diag()
        )));
        assert_eq!(phone.sent().len(), 1);
    }

    #[test]
    fn a_restarted_identification_keeps_the_correction() {
        let phone = ScriptedSession::new();
        phone.deliver_all([
            empty_frame(Client::START_IDENTIFICATION),
            older_ios(),
            empty_frame(Client::START_IDENTIFICATION),
            empty_frame(Client::IDENTIFICATION_ACCEPTED),
        ]);
        Client::identify(phone.as_ref(), &config("DiPlay", "BYD"), 1_000, &no_diag()).unwrap();
        assert_eq!(phone.sent().len(), 3);
        assert!(!sent_messages(&phone, 2).contains(&0x4301));
    }

    fn full_vehicle_config() -> Iap2IdentificationConfig {
        Iap2IdentificationConfig {
            location_information_enabled: true,
            vehicle_status_enabled: true,
            vehicle_speed_enabled: true,
            ..config("DiPlay", "BYD")
        }
    }

    #[test]
    fn bluetooth_bootstrap_omits_long_lived_vehicle_data() {
        let bootstrap = full_vehicle_config().for_wireless_link(BluetoothBootstrap, &wireless("DiPlay"));
        let body = identification(&bootstrap);
        let sent = body.u16_list(6).unwrap();
        let received = body.u16_list(7).unwrap();
        assert!(!bootstrap.location_information_enabled);
        assert!(!bootstrap.vehicle_speed_enabled);
        assert!(!bootstrap.vehicle_status_enabled);
        assert!([20, 21, 22].iter().all(|&id| !body.has(id)));
        assert!(!sent.contains(&Iap2LocationMessages::LOCATION_INFORMATION));
        assert!(!received.contains(&Iap2LocationMessages::START_LOCATION_INFORMATION));
        assert!(!sent.contains(&Iap2VehicleStatus::VEHICLE_STATUS_UPDATE));
        assert!(!received.contains(&Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES));
        assert!(sent.contains(&0x5703));
    }

    #[test]
    fn wifi_runtime_retains_configured_vehicle_data() {
        let runtime = full_vehicle_config().for_wireless_link(RuntimeTunnel, &wireless("DiPlay"));
        let body = identification(&runtime);
        let sent = body.u16_list(6).unwrap();
        let received = body.u16_list(7).unwrap();
        assert!(runtime.location_information_enabled);
        assert!(runtime.vehicle_speed_enabled);
        assert!(runtime.vehicle_status_enabled);
        assert!([20, 21, 22].iter().all(|&id| body.has(id)));
        assert!(sent.contains(&Iap2LocationMessages::LOCATION_INFORMATION));
        assert!(received.contains(&Iap2LocationMessages::START_LOCATION_INFORMATION));
        assert!(sent.contains(&Iap2VehicleStatus::VEHICLE_STATUS_UPDATE));
        assert!(received.contains(&Iap2VehicleStatus::START_VEHICLE_STATUS_UPDATES));
    }

    fn messages(body: &Iap2BodyReader) -> BTreeSet<u16> {
        body.u16_list(6)
            .unwrap()
            .into_iter()
            .chain(body.u16_list(7).unwrap())
            .collect()
    }

    #[test]
    fn every_link_can_leave_carplay_availability_and_carplay_start_session_out() {
        let config = Iap2IdentificationConfig {
            car_play_availability_enabled: false,
            ..config("ChairPlay", "ChairPlay")
        };
        for role in [BluetoothBootstrap, RuntimeTunnel] {
            let body = identification(&config.for_wireless_link(role, &wireless("ChairPlay")));
            let messages = messages(&body);
            assert!(messages.is_disjoint(&BTreeSet::from([0x4300, 0x4301])));
            assert!(messages.contains(&0x5703));
        }
    }

    #[test]
    fn both_carplay_availability_messages_are_declared_by_default() {
        let config = config("ChairPlay", "ChairPlay");
        for role in [BluetoothBootstrap, RuntimeTunnel] {
            let body = identification(&config.for_wireless_link(role, &wireless("ChairPlay")));
            assert!(BTreeSet::from([0x4300, 0x4301]).is_subset(&messages(&body)));
        }
    }

    fn route_guidance_bootstrap_config() -> Iap2IdentificationConfig {
        Iap2IdentificationConfig {
            bootstrap_route_guidance: false,
            ..config("ChairPlay", "ChairPlay")
        }
    }

    #[test]
    fn the_bluetooth_link_can_leave_route_guidance_out() {
        let config = route_guidance_bootstrap_config().for_wireless_link(BluetoothBootstrap, &wireless("ChairPlay"));
        let body = identification(&config);
        assert!(!body.has(30));
        assert!(messages(&body).is_disjoint(&BTreeSet::from([0x5200, 0x5201, 0x5202, 0x5203, 0x5204])));
    }

    #[test]
    fn the_tunnel_keeps_route_guidance() {
        let config = route_guidance_bootstrap_config().for_wireless_link(RuntimeTunnel, &wireless("ChairPlay"));
        let body = identification(&config);
        assert!(body.has(30));
        assert!(BTreeSet::from([0x5200, 0x5201, 0x5202, 0x5203, 0x5204]).is_subset(&messages(&body)));
    }

    fn location_fields(config: &Iap2IdentificationConfig) -> Option<Vec<u16>> {
        identification(config)
            .optional_group(22)
            .unwrap()
            .map(|group| group.list().iter().map(|parameter| parameter.id()).collect())
    }

    #[test]
    fn the_location_component_offers_wheel_speed_when_turned_on() {
        let config = Iap2IdentificationConfig {
            location_information_enabled: true,
            vehicle_speed_enabled: true,
            ..config("ChairPlay", "ChairPlay")
        };
        let runtime = config.for_wireless_link(RuntimeTunnel, &wireless("ChairPlay"));
        assert_eq!(location_fields(&runtime), Some(vec![0, 1, 17, 18, 20]));
        let without_speed = Iap2IdentificationConfig {
            vehicle_speed_enabled: false,
            ..config
        };
        assert_eq!(location_fields(&without_speed), Some(vec![0, 1, 17, 18]));
    }

    #[test]
    fn the_bluetooth_link_offers_no_location() {
        let config = Iap2IdentificationConfig {
            location_information_enabled: true,
            vehicle_speed_enabled: true,
            ..config("ChairPlay", "ChairPlay")
        };
        let bootstrap = config.for_wireless_link(BluetoothBootstrap, &wireless("ChairPlay"));
        assert_eq!(location_fields(&bootstrap), None);
        assert!(!bootstrap.vehicle_speed_enabled);
    }

    #[test]
    fn identification_offers_speed_only_when_enabled() {
        for enabled in [false, true] {
            let config =
                Iap2IdentificationConfig::new("xcertplay", "xcertplay", "xcertplay", "xcertplay", "1.0.0", "1.0", 3);
            let config = Iap2IdentificationConfig {
                location_information_enabled: true,
                vehicle_speed_enabled: enabled,
                ..config
            };
            assert_eq!(location_fields(&config).unwrap().contains(&20), enabled);
        }
    }

    fn chairplay_transports() -> [Iap2IdentificationConfig; 2] {
        let wired = config("ChairPlay", "ChairPlay");
        let wireless = Iap2IdentificationConfig {
            wireless: Some(wireless("ChairPlay")),
            ..wired.clone()
        };
        [wired, wireless]
    }

    #[test]
    fn the_iphone_may_send_lane_guidance() {
        for config in chairplay_transports() {
            assert!(identification(&config).u16_list(7).unwrap().contains(&0x5204));
        }
    }

    #[test]
    fn the_route_guidance_component_gives_the_lane_limits_lukas_project_gives() {
        for config in chairplay_transports() {
            let component = identification(&config).group(30).unwrap();
            assert_eq!(component.u16(7).unwrap(), 256);
            assert_eq!(component.u16(8).unwrap(), 6);
        }
    }

    #[test]
    fn the_route_guidance_component_is_lukas_in_every_limit() {
        let [_, wireless] = chairplay_transports();
        let component = identification(&wireless).group(30).unwrap();
        assert_eq!(component.u16(0).unwrap(), 42);
        assert_eq!(component.string(1).unwrap(), "RouteGuidanceDisplayComponent");
        for (id, limit) in (2..=8).zip([256, 256, 256, 256, 6, 256, 6]) {
            assert_eq!(component.u16(id).unwrap(), limit);
        }
    }

    #[test]
    fn start_route_guidance_updates_asks_for_the_declared_component() {
        let frame = Iap2ControlMessages::subscriptions()
            .unwrap()
            .into_iter()
            .find(|frame| frame.message_id() == 0x5200)
            .unwrap();
        assert_eq!(frame.payload(), &[0, 6, 0, 0, 0, 42, 0, 4, 0, 1, 0, 4, 0, 2]);
    }
}
