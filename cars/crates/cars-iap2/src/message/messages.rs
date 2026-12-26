// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/message/Iap2Messages.kt).

use crate::Iap2Error;
use crate::body::builder::Iap2BodyBuilder;
use crate::body::reader::Iap2BodyReader;
use crate::catalog::Iap2Endpoint;
use crate::catalog::endpoint::Iap2Endpoints;
use crate::wire::parameter::{Iap2Frame, Iap2ParameterList};

pub struct Iap2Messages;

impl Iap2Messages {
    pub fn build(endpoint: Iap2Endpoint, block: impl FnOnce(&mut Iap2BodyBuilder)) -> Result<Iap2Frame, Iap2Error> {
        let mut builder = Iap2BodyBuilder::of(endpoint);
        block(&mut builder);
        builder.build()
    }

    pub fn build_raw(message_id: u16, block: impl FnOnce(&mut Iap2BodyBuilder)) -> Result<Iap2Frame, Iap2Error> {
        let mut builder = Iap2BodyBuilder::opaque(message_id);
        block(&mut builder);
        builder.build()
    }

    pub fn reader(frame: &Iap2Frame) -> Result<Iap2BodyReader, Iap2Error> {
        Iap2BodyReader::of(frame)
    }
}

fn require_message(frame: &Iap2Frame, endpoint: Iap2Endpoint, label: &str) -> Result<(), Iap2Error> {
    if frame.message_id() != endpoint.id {
        return Err(Iap2Error::InvalidArgument(format!(
            "Expected {label}, got 0x{:x}",
            frame.message_id()
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2WirelessSessionParameters {
    ssid: String,
    passphrase: String,
    channel: u8,
    ip_addresses: Vec<String>,
    security_type: u8,
}

impl Iap2WirelessSessionParameters {
    pub fn new(
        ssid: String,
        passphrase: String,
        channel: u8,
        ip_addresses: Vec<String>,
        security_type: u8,
    ) -> Result<Self, Iap2Error> {
        if ssid.trim().is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "wireless SSID must not be blank".to_string(),
            ));
        }
        if security_type != 0 && passphrase.is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "secured wireless network requires a passphrase".to_string(),
            ));
        }
        if ip_addresses.is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "wireless IP address list must not be empty".to_string(),
            ));
        }
        Ok(Self {
            ssid,
            passphrase,
            channel,
            ip_addresses,
            security_type,
        })
    }

    pub fn ssid(&self) -> &str {
        &self.ssid
    }

    pub fn passphrase(&self) -> &str {
        &self.passphrase
    }

    pub fn channel(&self) -> u8 {
        self.channel
    }

    pub fn ip_addresses(&self) -> &[String] {
        &self.ip_addresses
    }

    pub fn security_type(&self) -> u8 {
        self.security_type
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2ClusterAsset {
    asset_id: String,
    asset_version: u32,
}

impl Iap2ClusterAsset {
    pub fn new(asset_id: String, asset_version: u32) -> Result<Self, Iap2Error> {
        if asset_id.trim().is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "cluster asset ID must not be blank".to_string(),
            ));
        }
        Ok(Self {
            asset_id,
            asset_version,
        })
    }

    pub fn asset_id(&self) -> &str {
        &self.asset_id
    }

    pub fn asset_version(&self) -> u32 {
        self.asset_version
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2StartSessionParameters {
    pub air_play_port: u16,
    pub public_key: String,
    pub source_version: String,
    pub wired_ipv6_addresses: Vec<String>,
    pub wired_reserved: Option<u32>,
    pub wireless: Option<Iap2WirelessSessionParameters>,
    pub device_identifier: Option<String>,
    pub sdk_version: Option<String>,
    pub cluster_asset: Option<Iap2ClusterAsset>,
    pub mutual_auth: Option<bool>,
}

impl Iap2StartSessionParameters {
    pub fn new(air_play_port: u16, public_key: String, source_version: String) -> Self {
        Self {
            air_play_port,
            public_key,
            source_version,
            wired_ipv6_addresses: Vec::new(),
            wired_reserved: None,
            wireless: None,
            device_identifier: None,
            sdk_version: None,
            cluster_asset: None,
            mutual_auth: None,
        }
    }
}

pub struct Iap2CarPlayMessages;

impl Iap2CarPlayMessages {
    pub fn start_session(parameters: &Iap2StartSessionParameters) -> Result<Iap2Frame, Iap2Error> {
        if parameters.air_play_port == 0 {
            return Err(Iap2Error::InvalidArgument(
                "airPlayPort must be in 1..65535".to_string(),
            ));
        }
        if parameters.public_key.is_empty() {
            return Err(Iap2Error::InvalidArgument("publicKey must not be empty".to_string()));
        }
        if parameters.source_version.is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "sourceVersion must not be empty".to_string(),
            ));
        }

        Iap2Messages::build(Iap2Endpoints::CARPLAY_START_SESSION, |body| {
            if !parameters.wired_ipv6_addresses.is_empty() || parameters.wired_reserved.is_some() {
                body.group(0, |wired| {
                    for address in &parameters.wired_ipv6_addresses {
                        wired.string(0, address);
                    }
                    wired.optional_u32(1, parameters.wired_reserved);
                });
            }
            if let Some(wireless) = &parameters.wireless {
                body.group(1, |group| {
                    group.string(0, wireless.ssid());
                    group.string(1, wireless.passphrase());
                    group.u8(2, wireless.channel());
                    for address in wireless.ip_addresses() {
                        group.string(3, address);
                    }
                    group.u8(4, wireless.security_type());
                });
            }
            body.u32(2, u32::from(parameters.air_play_port));
            body.optional_string(3, parameters.device_identifier.as_deref());
            body.string(4, &parameters.public_key);
            body.string(5, &parameters.source_version);
            body.optional_string(6, parameters.sdk_version.as_deref());
            if let Some(asset) = &parameters.cluster_asset {
                body.group(7, |group| {
                    group.string(0, asset.asset_id());
                    group.u32(1, asset.asset_version());
                });
            }
            body.optional_u8(8, parameters.mutual_auth.map(u8::from));
        })
    }

    pub fn availability(frame: &Iap2Frame) -> Result<Iap2CarPlayAvailability, Iap2Error> {
        require_message(frame, Iap2Endpoints::CARPLAY_AVAILABILITY, "CarPlayAvailability")?;
        Self::availability_from_payload(frame.payload())
    }

    pub fn availability_from_payload(payload: &[u8]) -> Result<Iap2CarPlayAvailability, Iap2Error> {
        let body = Iap2BodyReader::of_list(Iap2ParameterList::parse(payload)?);
        let wired = match body.optional_group(0)? {
            Some(group) => Some(Iap2AvailabilityState {
                available: decode_availability(group.optional_u8(0)?, "wired")?,
                identifier: group.optional_string(1)?,
            }),
            None => None,
        };
        let wireless = match body.optional_group(1)? {
            Some(group) => Some(Iap2AvailabilityState {
                available: decode_availability(group.optional_u8(0)?, "wireless")?,
                identifier: group.optional_string(1)?,
            }),
            None => None,
        };
        let theme_assets = match body.optional_group(2)? {
            Some(group) => Some(Iap2AvailabilityState {
                available: decode_availability(group.optional_u8(0)?, "themeAssets")?,
                identifier: None,
            }),
            None => None,
        };
        Ok(Iap2CarPlayAvailability {
            wired,
            wireless,
            theme_assets,
        })
    }
}

fn decode_availability(value: Option<u8>, label: &str) -> Result<Option<bool>, Iap2Error> {
    match value {
        None => Ok(None),
        Some(0) => Ok(Some(false)),
        Some(1) => Ok(Some(true)),
        Some(other) => Err(Iap2Error::Protocol(format!(
            "{label} availability must be 0 or 1, got {other}"
        ))),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2AvailabilityState {
    pub available: Option<bool>,
    pub identifier: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2CarPlayAvailability {
    pub wired: Option<Iap2AvailabilityState>,
    pub wireless: Option<Iap2AvailabilityState>,
    pub theme_assets: Option<Iap2AvailabilityState>,
}

pub struct Iap2WirelessMessages;

impl Iap2WirelessMessages {
    pub fn accessory_wifi_configuration(
        ssid: &str,
        passphrase: &str,
        channel: u8,
        security_type: u8,
        bssid: Option<&[u8]>,
    ) -> Result<Iap2Frame, Iap2Error> {
        Iap2Messages::build(Iap2Endpoints::ACCESSORY_WIFI_CONFIGURATION, |body| {
            body.optional_bytes(0, bssid);
            body.string(1, ssid);
            body.string(2, passphrase);
            body.u8(3, security_type);
            body.u8(4, channel);
        })
    }

    pub fn wifi_information(frame: &Iap2Frame) -> Result<Iap2WifiInformation, Iap2Error> {
        require_message(frame, Iap2Endpoints::WIFI_INFORMATION, "WiFiInformation")?;
        let body = Iap2Messages::reader(frame)?;
        let status = body.u8(0)?;
        if status != 0 {
            return Ok(Iap2WifiInformation::with_status(status));
        }
        Ok(Iap2WifiInformation {
            status,
            security_type: body.optional_u8(1)?,
            ssid: body.optional_string(2)?,
            passphrase: body.optional_string(3)?,
        })
    }

    pub fn wireless_carplay_availability(frame: &Iap2Frame) -> Result<bool, Iap2Error> {
        require_message(frame, Iap2Endpoints::WIRELESS_CARPLAY_UPDATE, "WirelessCarPlayUpdate")?;
        match Iap2Messages::reader(frame)?.u8(0)? {
            0 => Ok(false),
            1 => Ok(true),
            value => Err(Iap2Error::Protocol(format!(
                "WirelessCarPlayUpdate availability must be 0 or 1, got {value}"
            ))),
        }
    }

    pub fn device_transport_identifier(frame: &Iap2Frame) -> Result<Iap2DeviceTransportIdentifier, Iap2Error> {
        require_message(
            frame,
            Iap2Endpoints::DEVICE_TRANSPORT_IDENTIFIER,
            "DeviceTransportIdentifierNotification",
        )?;
        let body = Iap2Messages::reader(frame)?;
        Ok(Iap2DeviceTransportIdentifier {
            bluetooth_mac: body.optional_string(0)?,
            usb_transport_identifier: body.optional_string(1)?,
        })
    }
}

pub struct Iap2AuthenticationMessages;

impl Iap2AuthenticationMessages {
    pub fn accessory_certificate(certificate: &[u8]) -> Result<Iap2Frame, Iap2Error> {
        Iap2Messages::build(Iap2Endpoints::AUTHENTICATION_CERTIFICATE, |body| {
            body.bytes(0, certificate);
        })
    }

    pub fn accessory_certificate_body(body: &[u8]) -> Result<Iap2Frame, Iap2Error> {
        Iap2ParameterList::parse(body)?;
        Iap2Frame::new(Iap2Endpoints::AUTHENTICATION_CERTIFICATE.id, body.to_vec())
    }

    /// The BAA package's three fields are the final 0xAA01 parameters, with a schema variant the baseline
    /// endpoint does not describe, so it goes through the raw builder.
    pub fn baa_certificate_package(leaf: &[u8], intermediate: &[u8]) -> Result<Iap2Frame, Iap2Error> {
        Iap2Messages::build_raw(Iap2Endpoints::AUTHENTICATION_CERTIFICATE.id, |body| {
            body.bytes(0, leaf);
            body.u8(1, 1);
            body.bytes(2, intermediate);
        })
    }

    pub fn response(signature: &[u8]) -> Result<Iap2Frame, Iap2Error> {
        Iap2Messages::build(Iap2Endpoints::AUTHENTICATION_RESPONSE, |body| {
            body.bytes(0, signature);
        })
    }

    pub fn challenge(frame: &Iap2Frame) -> Result<Vec<u8>, Iap2Error> {
        require_message(
            frame,
            Iap2Endpoints::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE,
            "RequestAuthenticationChallengeResponse",
        )?;
        Ok(Iap2Messages::reader(frame)?.bytes(0)?.to_vec())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2WifiInformation {
    pub status: u8,
    pub security_type: Option<u8>,
    pub ssid: Option<String>,
    pub passphrase: Option<String>,
}

impl Iap2WifiInformation {
    pub fn with_status(status: u8) -> Self {
        Self {
            status,
            security_type: None,
            ssid: None,
            passphrase: None,
        }
    }

    pub fn successful(&self) -> bool {
        self.status == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Iap2DeviceTransportIdentifier {
    pub bluetooth_mac: Option<String>,
    pub usb_transport_identifier: Option<String>,
}

pub struct Iap2ControlMessages;

impl Iap2ControlMessages {
    pub fn power_source_update(
        available_current_milli_amps: u16,
        charging: Option<bool>,
        available_siphoning_current_milli_amps: Option<u16>,
        reserve_current_milli_amps: Option<u16>,
        max_non_siphoning_current_exceeded: bool,
    ) -> Result<Iap2Frame, Iap2Error> {
        Iap2Messages::build(Iap2Endpoints::POWER_SOURCE_UPDATE, |body| {
            body.u16(0, available_current_milli_amps);
            body.optional_u8(1, charging.map(u8::from));
            body.optional_u16(3, available_siphoning_current_milli_amps);
            body.optional_u16(4, reserve_current_milli_amps);
            body.optional_void(5, max_non_siphoning_current_exceeded);
        })
    }

    pub fn start_now_playing_updates() -> Result<Iap2Frame, Iap2Error> {
        Iap2Messages::build(Iap2Endpoints::START_NOW_PLAYING_UPDATES, |body| {
            body.group(0, |group| {
                for id in [1, 4, 6, 12, 26] {
                    group.void(id);
                }
            });
            body.group(1, |group| {
                for id in [0, 1, 7] {
                    group.void(id);
                }
            });
        })
    }

    pub fn subscriptions() -> Result<Vec<Iap2Frame>, Iap2Error> {
        Ok(vec![
            Self::start_now_playing_updates()?,
            Iap2Messages::build(Iap2Endpoints::START_ROUTE_GUIDANCE_UPDATES, |body| {
                body.u16(0, 42);
                body.void(1);
                body.void(2);
            })?,
            Iap2Messages::build(Iap2Endpoints::START_POWER_UPDATES, |body| {
                body.void(4);
                body.void(5);
                body.void(6);
            })?,
            Iap2Messages::build(Iap2Endpoints::START_COMMUNICATIONS_UPDATES, |body| {
                body.void(0);
                body.void(4);
                body.void(5);
            })?,
            Iap2Messages::build(Iap2Endpoints::START_CALL_STATE_UPDATES, |body| {
                for id in [0, 1, 2, 3, 4, 11] {
                    body.void(id);
                }
            })?,
        ])
    }

    pub fn location_information(nmea_sentence: &str) -> Result<Iap2Frame, Iap2Error> {
        if nmea_sentence.is_empty() {
            return Err(Iap2Error::InvalidArgument(
                "NMEA sentence must not be empty".to_string(),
            ));
        }
        Iap2Messages::build(Iap2Endpoints::LOCATION_INFORMATION, |body| {
            body.string(0, nmea_sentence);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::formatter::{Iap2FrameFormatter, Iap2TraceDirection};

    #[test]
    fn generic_builder_can_construct_nested_unmodeled_endpoint_body() {
        let frame = Iap2Messages::build_raw(0x0d01, |body| {
            body.u16(0, 1);
            body.group(4, |road_sign| {
                road_sign.u32(0, 7);
                road_sign.u8(1, 2);
            });
        })
        .unwrap();
        let body = Iap2BodyReader::of(&frame).unwrap();
        let road_sign = body.group(4).unwrap();

        assert_eq!(body.u16(0).unwrap(), 1);
        assert_eq!(road_sign.u32(0).unwrap(), 7);
        assert_eq!(road_sign.u8(1).unwrap(), 2);
    }

    #[test]
    fn carplay_start_session_supports_reference_optional_fields() {
        let mut parameters = Iap2StartSessionParameters::new(7000, "pub".to_string(), "1.0".to_string());
        parameters.wired_ipv6_addresses = vec!["fe80::2".to_string()];
        parameters.wired_reserved = Some(3);
        parameters.wireless = Some(
            Iap2WirelessSessionParameters::new(
                "LIVI".to_string(),
                "secret".to_string(),
                36,
                vec!["192.168.1.1".to_string(), "192.168.1.2".to_string()],
                3,
            )
            .unwrap(),
        );
        parameters.device_identifier = Some("dev-1".to_string());
        parameters.sdk_version = Some("27.0".to_string());
        parameters.cluster_asset = Some(Iap2ClusterAsset::new("cluster".to_string(), 4).unwrap());
        parameters.mutual_auth = Some(true);
        let frame = Iap2CarPlayMessages::start_session(&parameters).unwrap();
        let body = Iap2BodyReader::of(&frame).unwrap();
        let wired = body.group(0).unwrap();
        let wireless = body.group(1).unwrap();

        assert_eq!(wired.string(0).unwrap(), "fe80::2");
        assert_eq!(wired.u32(1).unwrap(), 3);
        assert_eq!(wireless.string(0).unwrap(), "LIVI");
        assert_eq!(wireless.all(3).len(), 2);
        assert_eq!(
            String::from_utf8_lossy(wireless.all(3)[1].payload()).trim_end_matches('\u{0}'),
            "192.168.1.2"
        );
        assert_eq!(body.u32(2).unwrap(), 7000);
        assert_eq!(body.string(3).unwrap(), "dev-1");
        assert_eq!(body.string(6).unwrap(), "27.0");
        assert_eq!(body.group(7).unwrap().string(0).unwrap(), "cluster");
        assert_eq!(body.group(7).unwrap().u32(1).unwrap(), 4);
        assert_eq!(body.u8(8).unwrap(), 1);
    }

    #[test]
    fn carplay_start_session_validates_its_arguments() {
        let ok = Iap2StartSessionParameters::new(7000, "pub".to_string(), "1.0".to_string());
        assert!(Iap2CarPlayMessages::start_session(&ok).is_ok());
        for (port, key, version, message) in [
            (0, "pub", "1.0", "airPlayPort must be in 1..65535"),
            (1, "", "1.0", "publicKey must not be empty"),
            (1, "pub", "", "sourceVersion must not be empty"),
        ] {
            let parameters = Iap2StartSessionParameters::new(port, key.to_string(), version.to_string());
            assert!(matches!(
                Iap2CarPlayMessages::start_session(&parameters),
                Err(Iap2Error::InvalidArgument(text)) if text == message
            ));
        }
        assert!(Iap2WirelessSessionParameters::new("  ".into(), "x".into(), 1, vec!["1.1.1.1".into()], 3).is_err());
        assert!(Iap2WirelessSessionParameters::new("a".into(), String::new(), 1, vec!["1.1.1.1".into()], 3).is_err());
        assert!(Iap2WirelessSessionParameters::new("a".into(), String::new(), 1, vec!["1.1.1.1".into()], 0).is_ok());
        assert!(Iap2WirelessSessionParameters::new("a".into(), "x".into(), 1, Vec::new(), 3).is_err());
        assert!(Iap2ClusterAsset::new(" ".to_string(), 1).is_err());
    }

    #[test]
    fn minimal_start_session_omits_optional_groups() {
        let parameters = Iap2StartSessionParameters::new(7000, "pub".to_string(), "1.0".to_string());
        let frame = Iap2CarPlayMessages::start_session(&parameters).unwrap();
        let body = Iap2BodyReader::of(&frame).unwrap();
        assert!(!body.has(0));
        assert!(!body.has(1));
        assert!(!body.has(3));
        assert!(!body.has(6));
        assert!(!body.has(7));
        assert!(!body.has(8));
        assert_eq!(body.size(), 3);
    }

    #[test]
    fn carplay_availability_decodes_groups_and_rejects_non_boolean_values() {
        let frame = Iap2Messages::build(Iap2Endpoints::CARPLAY_AVAILABILITY, |body| {
            body.group(0, |wired| {
                wired.u8(0, 1).string(1, "usb-1");
            });
            body.group(2, |theme| {
                theme.u8(0, 0);
            });
        })
        .unwrap();
        assert_eq!(
            Iap2CarPlayMessages::availability(&frame).unwrap(),
            Iap2CarPlayAvailability {
                wired: Some(Iap2AvailabilityState {
                    available: Some(true),
                    identifier: Some("usb-1".to_string()),
                }),
                wireless: None,
                theme_assets: Some(Iap2AvailabilityState {
                    available: Some(false),
                    identifier: None,
                }),
            }
        );

        let invalid = Iap2Messages::build_raw(0x4300, |body| {
            body.group(1, |wireless| {
                wireless.u8(0, 2);
            });
        })
        .unwrap();
        assert!(matches!(
            Iap2CarPlayMessages::availability_from_payload(invalid.payload()),
            Err(Iap2Error::Protocol(message)) if message == "wireless availability must be 0 or 1, got 2"
        ));
        let wrong = Iap2Frame::new(0x4301, Vec::new()).unwrap();
        assert!(matches!(
            Iap2CarPlayMessages::availability(&wrong),
            Err(Iap2Error::InvalidArgument(message)) if message == "Expected CarPlayAvailability, got 0x4301"
        ));
    }

    #[test]
    fn wireless_carplay_availability_uses_boolean_reference_semantics() {
        assert!(
            !Iap2WirelessMessages::wireless_carplay_availability(
                &Iap2Messages::build_raw(0x4e0d, |body| {
                    body.u8(0, 0);
                })
                .unwrap()
            )
            .unwrap()
        );
        assert!(
            Iap2WirelessMessages::wireless_carplay_availability(
                &Iap2Messages::build_raw(0x4e0d, |body| {
                    body.u8(0, 1);
                })
                .unwrap()
            )
            .unwrap()
        );
        let invalid = Iap2Messages::build_raw(0x4e0d, |body| {
            body.u8(0, 2);
        })
        .unwrap();
        assert!(matches!(
            Iap2WirelessMessages::wireless_carplay_availability(&invalid),
            Err(Iap2Error::Protocol(message))
                if message == "WirelessCarPlayUpdate availability must be 0 or 1, got 2"
        ));
    }

    #[test]
    fn accessory_wifi_configuration_omits_or_includes_optional_bssid() {
        let without_bssid = Iap2WirelessMessages::accessory_wifi_configuration("LIVI", "secret", 36, 3, None).unwrap();
        let with_bssid =
            Iap2WirelessMessages::accessory_wifi_configuration("LIVI", "secret", 36, 3, Some(&[1, 2, 3, 4, 5, 6]))
                .unwrap();

        assert!(Iap2BodyReader::of(&without_bssid).unwrap().first(0).is_none());
        assert_eq!(
            Iap2BodyReader::of(&with_bssid).unwrap().bytes(0).unwrap(),
            &[1, 2, 3, 4, 5, 6]
        );
        let reader = Iap2BodyReader::of(&with_bssid).unwrap();
        assert_eq!(reader.string(1).unwrap(), "LIVI");
        assert_eq!(reader.string(2).unwrap(), "secret");
        assert_eq!(reader.u8(3).unwrap(), 3);
        assert_eq!(reader.u8(4).unwrap(), 36);
    }

    #[test]
    fn wifi_information_and_transport_identifier_decode() {
        let failed = Iap2Messages::build(Iap2Endpoints::WIFI_INFORMATION, |body| {
            body.u8(0, 2);
        })
        .unwrap();
        let info = Iap2WirelessMessages::wifi_information(&failed).unwrap();
        assert_eq!(info, Iap2WifiInformation::with_status(2));
        assert!(!info.successful());

        let ok = Iap2Messages::build(Iap2Endpoints::WIFI_INFORMATION, |body| {
            body.u8(0, 0).u8(1, 3).string(2, "net").string(3, "pw");
        })
        .unwrap();
        let info = Iap2WirelessMessages::wifi_information(&ok).unwrap();
        assert!(info.successful());
        assert_eq!(info.security_type, Some(3));
        assert_eq!(info.ssid.as_deref(), Some("net"));
        assert_eq!(info.passphrase.as_deref(), Some("pw"));

        let transport = Iap2Messages::build(Iap2Endpoints::DEVICE_TRANSPORT_IDENTIFIER, |body| {
            body.string(0, "AA:BB");
        })
        .unwrap();
        assert_eq!(
            Iap2WirelessMessages::device_transport_identifier(&transport).unwrap(),
            Iap2DeviceTransportIdentifier {
                bluetooth_mac: Some("AA:BB".to_string()),
                usb_transport_identifier: None,
            }
        );
    }

    #[test]
    fn authentication_messages_wrap_and_unwrap() {
        let certificate = Iap2AuthenticationMessages::accessory_certificate(&[9, 9]).unwrap();
        assert_eq!(certificate.message_id(), 0xaa01);
        assert_eq!(Iap2BodyReader::of(&certificate).unwrap().bytes(0).unwrap(), &[9, 9]);

        let response = Iap2AuthenticationMessages::response(&[1]).unwrap();
        assert_eq!(response.message_id(), 0xaa03);

        let challenge = Iap2Messages::build(Iap2Endpoints::REQUEST_AUTHENTICATION_CHALLENGE_RESPONSE, |body| {
            body.bytes(0, &[5, 6, 7]);
        })
        .unwrap();
        assert_eq!(
            Iap2AuthenticationMessages::challenge(&challenge).unwrap(),
            vec![5, 6, 7]
        );
        assert!(Iap2AuthenticationMessages::challenge(&certificate).is_err());

        let package = Iap2AuthenticationMessages::baa_certificate_package(&[1], &[2]).unwrap();
        let reader = Iap2BodyReader::of(&package).unwrap();
        assert_eq!(reader.bytes(0).unwrap(), &[1]);
        assert_eq!(reader.u8(1).unwrap(), 1);
        assert_eq!(reader.bytes(2).unwrap(), &[2]);

        let body = package.payload().to_vec();
        let wrapped = Iap2AuthenticationMessages::accessory_certificate_body(&body).unwrap();
        assert_eq!(wrapped.message_id(), 0xaa01);
        assert_eq!(wrapped.payload(), body.as_slice());
        assert!(Iap2AuthenticationMessages::accessory_certificate_body(&[0, 9, 0]).is_err());
    }

    #[test]
    fn control_messages_build_against_their_schemas() {
        let power = Iap2ControlMessages::power_source_update(2400, Some(true), None, Some(100), true).unwrap();
        let reader = Iap2BodyReader::of(&power).unwrap();
        assert_eq!(reader.u16(0).unwrap(), 2400);
        assert_eq!(reader.u8(1).unwrap(), 1);
        assert!(!reader.has(3));
        assert_eq!(reader.u16(4).unwrap(), 100);
        assert!(reader.void(5).unwrap());

        let subscriptions = Iap2ControlMessages::subscriptions().unwrap();
        assert_eq!(
            subscriptions.iter().map(Iap2Frame::message_id).collect::<Vec<_>>(),
            vec![0x5000, 0x5200, 0xae00, 0x4157, 0x4154]
        );
        let now_playing = Iap2BodyReader::of(&subscriptions[0]).unwrap();
        assert_eq!(now_playing.group(0).unwrap().size(), 5);
        assert_eq!(now_playing.group(1).unwrap().size(), 3);
        assert_eq!(Iap2BodyReader::of(&subscriptions[1]).unwrap().u16(0).unwrap(), 42);

        assert!(Iap2ControlMessages::location_information("").is_err());
    }

    #[test]
    fn formatter_shows_endpoint_names_fields_and_nested_groups() {
        let mut parameters = Iap2StartSessionParameters::new(7000, "pub".to_string(), "1.0".to_string());
        parameters.wired_ipv6_addresses = vec!["fe80::2".to_string()];
        let frame = Iap2CarPlayMessages::start_session(&parameters).unwrap();

        let formatted = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "wired", &frame);

        assert!(formatted.starts_with("IAP2 TX [wired] 0x4301 CarPlayStartSession"));
        assert!(formatted.contains("wired:"));
        assert!(formatted.contains("wiredIP: \"fe80::2\""));
        assert!(formatted.contains("airPlayPort: u32=7000"));
        assert!(formatted.contains("raw-body="));
    }
}
