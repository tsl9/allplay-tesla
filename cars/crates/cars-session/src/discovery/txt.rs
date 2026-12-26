// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/CarPlayBonjour.kt) and ChairPlay (io/github/numberonebot/chairplay/discovery/CarPlayTxt.kt).

use cars_airplay::{AirPlayConfig, AirPlayIdentity, AirPlayInfoPlist};

use crate::SessionError;

pub struct CarPlayTxt;

impl CarPlayTxt {
    pub const AIRPLAY_SERVICE_TYPE: &'static str = "_airplay._tcp";
    pub const CARPLAY_CONTROL_SERVICE_TYPE: &'static str = "_carplay-ctrl._tcp";

    pub(crate) fn features_txt(features: u64) -> String {
        let low = format!("0x{:x}", features & 0xffff_ffff);
        let high = features >> 32;
        if high == 0 { low } else { format!("{low},0x{high:x}") }
    }

    /// The `_airplay._tcp` TXT pairs, in the order they are published.
    pub fn air_play_txt_records(config: &AirPlayConfig, identity: &AirPlayIdentity) -> Vec<(String, String)> {
        vec![
            ("deviceid".to_owned(), config.device_id.clone()),
            (
                "features".to_owned(),
                Self::features_txt(AirPlayInfoPlist::features(config)),
            ),
            ("flags".to_owned(), "0x4".to_owned()),
            ("model".to_owned(), config.model.clone()),
            ("srcvers".to_owned(), config.source_version.clone()),
            ("protovers".to_owned(), "1.1".to_owned()),
            ("pi".to_owned(), identity.pairing_id.clone()),
            ("pk".to_owned(), identity.public_key_hex()),
        ]
    }

    /// Asks the iPhone's control service to connect back.
    pub fn connect_request(
        host: &str,
        port: u16,
        source_version: &str,
        device_id: &str,
    ) -> Result<String, SessionError> {
        let unbracketed = host
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host);
        let unbracketed_host = unbracketed.split('%').next().unwrap_or_default();
        require(!unbracketed_host.trim().is_empty(), "host must not be blank")?;
        require(port >= 1, "port must be in 1..65535")?;
        require(!source_version.is_empty(), "sourceVersion must not be empty")?;
        require(
            !has_line_break(source_version),
            "sourceVersion must not contain a line break",
        )?;
        require(!has_line_break(unbracketed_host), "host must not contain a line break")?;
        let receiver_device_id = device_id.replace(':', "");
        require(
            !receiver_device_id.is_empty(),
            "deviceId must contain a hexadecimal value",
        )?;
        require(
            !has_line_break(&receiver_device_id),
            "deviceId must not contain a line break",
        )?;
        let host_header = if unbracketed_host.contains(':') {
            format!("[{unbracketed_host}]:{port}")
        } else {
            format!("{unbracketed_host}:{port}")
        };
        Ok(format!(
            "GET /ctrl-int/1/connect HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             User-Agent: AirPlay/{source_version}\r\n\
             AirPlay-Receiver-Device-ID: {receiver_device_id}\r\n\
             Connection: close\r\n\
             \r\n"
        ))
    }
}

fn has_line_break(value: &str) -> bool {
    value.contains('\r') || value.contains('\n')
}

fn require(condition: bool, message: &str) -> Result<(), SessionError> {
    if condition {
        Ok(())
    } else {
        Err(SessionError::InvalidArgument(message.to_owned()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use cars_airplay::AirPlayDisplayConfig;

    use super::*;

    pub(crate) fn config() -> AirPlayConfig {
        AirPlayConfig {
            model: "LIVI".to_owned(),
            ..AirPlayConfig::new(
                "xcertplay",
                "02:00:00:00:00:02",
                "02:00:00:00:00:02",
                "366.0",
                AirPlayDisplayConfig::new(1280, 720),
            )
        }
    }

    pub(crate) fn identity() -> AirPlayIdentity {
        let mut public_key = [0u8; 32];
        public_key[..3].copy_from_slice(&[0x01, 0x23, 0xab]);
        AirPlayIdentity {
            private_key: [0u8; 32],
            public_key,
            pairing_id: "pairing-1".to_owned(),
        }
    }

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn txt_records_match_upstream() {
        let pk = format!("0123ab{}", "00".repeat(29));
        assert_eq!(
            pairs(&[
                ("deviceid", "02:00:00:00:00:02"),
                ("features", "0x5653aee2,0x61"),
                ("flags", "0x4"),
                ("model", "LIVI"),
                ("srcvers", "366.0"),
                ("protovers", "1.1"),
                ("pi", "pairing-1"),
                ("pk", &pk),
            ]),
            CarPlayTxt::air_play_txt_records(&config(), &identity()),
        );
    }

    #[test]
    fn discovery_features_agree_with_info_for_audio_enabled_and_disabled() {
        for disabled in [false, true] {
            let receiver = AirPlayConfig {
                disable_audio_output: disabled,
                ..config()
            };
            let records = CarPlayTxt::air_play_txt_records(&receiver, &identity());
            let features = &records.iter().find(|(key, _)| key == "features").unwrap().1;
            let parts: Vec<u64> = features
                .split(',')
                .map(|part| u64::from_str_radix(part.trim_start_matches("0x"), 16).unwrap())
                .collect();
            let decoded = parts[0] | (parts.get(1).copied().unwrap_or(0) << 32);
            assert_eq!(AirPlayInfoPlist::features(&receiver), decoded);
        }
        assert_eq!("0xffffffff", CarPlayTxt::features_txt(0xffff_ffff));
    }

    #[test]
    fn connect_request_matches_upstream() {
        assert_eq!(
            "GET /ctrl-int/1/connect HTTP/1.1\r\n\
             Host: [fe80::1]:7000\r\n\
             User-Agent: AirPlay/366.0\r\n\
             AirPlay-Receiver-Device-ID: 020000000002\r\n\
             Connection: close\r\n\
             \r\n",
            CarPlayTxt::connect_request("fe80::1%wlan0", 7000, "366.0", "02:00:00:00:00:02").unwrap(),
        );
    }

    #[test]
    fn connect_request_names_an_ipv4_host_without_brackets() {
        let request = CarPlayTxt::connect_request("192.168.0.211", 49152, "366.0", "02:00:00:00:00:02").unwrap();
        assert!(request.contains("\r\nHost: 192.168.0.211:49152\r\n"), "{request}");
        let bracketed = CarPlayTxt::connect_request("[fe80::1]", 7000, "366.0", "02:00:00:00:00:02").unwrap();
        assert!(bracketed.contains("\r\nHost: [fe80::1]:7000\r\n"), "{bracketed}");
    }

    #[test]
    fn connect_request_rejects_unusable_values() {
        let cases = [
            (" ", 7000, "366.0", "02:00", "host must not be blank"),
            ("[]", 7000, "366.0", "02:00", "host must not be blank"),
            ("10.0.0.1", 0, "366.0", "02:00", "port must be in 1..65535"),
            ("10.0.0.1", 7000, "", "02:00", "sourceVersion must not be empty"),
            (
                "10.0.0.1",
                7000,
                "366\r\nX: y",
                "02:00",
                "sourceVersion must not contain a line break",
            ),
            (
                "10.0.0.1\n",
                7000,
                "366.0",
                "02:00",
                "host must not contain a line break",
            ),
            (
                "10.0.0.1",
                7000,
                "366.0",
                ":::",
                "deviceId must contain a hexadecimal value",
            ),
            (
                "10.0.0.1",
                7000,
                "366.0",
                "02\n00",
                "deviceId must not contain a line break",
            ),
        ];
        for (host, port, source_version, device_id, message) in cases {
            match CarPlayTxt::connect_request(host, port, source_version, device_id) {
                Err(SessionError::InvalidArgument(actual)) => assert_eq!(message, actual),
                other => panic!("{host:?}: expected {message:?}, got {other:?}"),
            }
        }
    }
}
