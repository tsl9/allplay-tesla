// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayConfig.kt, io/github/numberonebot/chairplay/carplay/CarPlayProtocol.kt).

use cars_airplay::{AirPlayConfig, AirPlayIdentity};
use cars_crypto::sha256;
use cars_iap2::Iap2IdentificationConfig;

use crate::carplay::experiments::{bootstrap_route_guidance, car_play_availability, source_version};
use crate::{ClusterSpec, SessionConfig, SessionError};

/// What the iPhone is told of the receiver and its screens, from the app's settings ([SessionConfig]).
pub struct CarPlayConfig;

impl CarPlayConfig {
    /// What both links identify with in iAP2, under `name` and with a serial number keyed to `address`, a hardware
    /// address: the radio's for wireless, the USB network's host MAC for wired.
    pub fn identification(name: &str, address: &str) -> Iap2IdentificationConfig {
        let serial = address.replace(':', "");
        // The USB interface is read by the wired link only; 3 matches DiPlay's head-unit build.
        Iap2IdentificationConfig::new(name, "cars", "cars", &format!("CARS-{serial}"), "0.1.0", "1.0", 3)
    }

    /// [Self::identification] keyed to `radio`, with the route guidance and CarPlay availability switches.
    pub fn wireless_identification(name: &str, radio: &str) -> Result<Iap2IdentificationConfig, SessionError> {
        let mut config = Self::identification(name, radio);
        config.bootstrap_route_guidance = bootstrap_route_guidance()?;
        config.car_play_availability_enabled = car_play_availability()?;
        Ok(config)
    }

    /// The AirPlay port the receiver listens on first, which the firewall rule lets in.
    pub const PORT: u16 = 7000;

    /// DiPlay's production value (CarPlayHostActivity.airPlayConfig), unless the environment overrides it
    /// ([`crate::carplay::experiments::SOURCE_VERSION_VARIABLE`]).
    pub const SOURCE_VERSION: &'static str = "950.7.1";

    /// DiPlay's production values with `config`'s; btMac is replaced by the radio's. The CarPlay home screen shows
    /// the car's label and icon where a car shows its maker's; no icon leaves the button out of /info, as a car
    /// without one does.
    pub fn air_play(config: &SessionConfig) -> Result<AirPlayConfig, SessionError> {
        Ok(Self::build(
            config,
            cars_media::video::screens::supports_hevc(),
            &source_version()?,
        ))
    }

    /// [Self::air_play] for the next connection: what the iPhone learns of its screens, which it asks at each
    /// connection, as `now` has it; the name as the app started with it (`config`), as the radio keeps it.
    pub fn air_play_now(config: &SessionConfig, now: &SessionConfig) -> Result<AirPlayConfig, SessionError> {
        Ok(AirPlayConfig {
            device_name: config.device_name.clone(),
            ..Self::air_play(now)?
        })
    }

    /// The AirPlay version and the identification's switches, for the start-up log.
    pub fn summary() -> Result<String, SessionError> {
        Ok(format!(
            "airplay sourceVersion={} bootstrapRouteGuidance={} carPlayAvailability={}",
            source_version()?,
            bootstrap_route_guidance()?,
            car_play_availability()?
        ))
    }

    /// DiPlayBootstrap.deviceId: a locally administered MAC derived from the AirPlay public key.
    pub fn device_id(identity: &AirPlayIdentity) -> String {
        let digest = sha256(&[&identity.public_key]);
        let mut bytes = [0u8; 6];
        bytes.copy_from_slice(&digest[..6]);
        bytes[0] = (bytes[0] & 0xfc) | 0x02;
        bytes
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    fn build(config: &SessionConfig, hevc_supported: bool, source_version: &str) -> AirPlayConfig {
        let device_id = Self::device_id(&config.identity);
        AirPlayConfig {
            keyboard_input: false,
            right_hand_drive: config.right_hand_drive,
            port: Self::PORT,
            hevc: config.hevc && hevc_supported,
            microphone: true,
            // Without Opus the wireless iPhone opens no audio stream at all and plays on its own speaker.
            microphone_opus: true,
            video_in_car: false,
            main_buffered_audio: config.buffered_music,
            speech_without_8_and_16_khz: config.speech_without_8_and_16_khz,
            cluster: config.cluster.as_ref().map(ClusterSpec::to_air_play),
            oem_label: config.car_label.clone(),
            icons: config.car_icons.clone(),
            ..AirPlayConfig::new(
                &config.device_name,
                &device_id,
                &device_id,
                source_version,
                config.screen.to_air_play(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cars_airplay::session::setup_enabled_features;
    use cars_airplay::{AirPlayIcon, AirPlayInfoPlist, PairingStore};
    use cars_plist::Value;

    use super::*;
    use crate::phone::{AltscreenCards, AltscreenContent, Dock, Insets, ScreenArea, ScreenSpec, TouchMode};

    fn identity(public_key: [u8; 32]) -> AirPlayIdentity {
        AirPlayIdentity {
            private_key: [7; 32],
            public_key,
            pairing_id: "pairing".to_owned(),
        }
    }

    fn session_config() -> SessionConfig {
        SessionConfig {
            device_name: "cars".to_owned(),
            car_label: "cars".to_owned(),
            car_icons: Vec::new(),
            screen: ScreenSpec {
                width: 1280,
                height: 720,
                fps: 60,
                physical_mm: (200, 113),
                safe: Insets::default(),
                rounded_corners: false,
                dock: Dock::Auto,
                touch: TouchMode::Swipe,
                draw_outside_safe: true,
            },
            cluster: None,
            identity: identity([1; 32]),
            pairings: Arc::new(PairingStore::new(None)),
            wifi: None,
            iphone_bluetooth_address: None,
            hevc: false,
            microphone: false,
            buffered_music: true,
            speech_without_8_and_16_khz: false,
            right_hand_drive: false,
            join_timeout_millis: 60_000,
        }
    }

    #[test]
    fn identifies_as_cars_with_a_serial_keyed_to_the_address() {
        let wireless = CarPlayConfig::identification("Гараж", "10:5A:95:75:B2:AA");
        assert_eq!(wireless.name, "Гараж");
        assert_eq!(wireless.model_identifier, "cars");
        assert_eq!(wireless.manufacturer, "cars");
        assert_eq!(wireless.serial_number, "CARS-105A9575B2AA");
        assert_eq!(wireless.car_play_usb_interface_number, 3);
        assert!(wireless.wireless.is_none());
        assert!(!wireless.location_information_enabled);
        assert!(wireless.route_guidance_enabled);
        wireless.validate().unwrap();
        assert_eq!(
            CarPlayConfig::identification("cars", "020000000002").serial_number,
            "CARS-020000000002"
        );
    }

    #[test]
    fn the_wireless_identification_takes_the_switches() {
        let wireless = CarPlayConfig::wireless_identification("cars", "10:5A:95:75:B2:AA").unwrap();
        assert_eq!(wireless.serial_number, "CARS-105A9575B2AA");
        assert_eq!(wireless.bootstrap_route_guidance, bootstrap_route_guidance().unwrap());
        assert_eq!(wireless.car_play_availability_enabled, car_play_availability().unwrap());
    }

    #[test]
    fn the_device_id_is_a_locally_administered_mac_of_the_public_key() {
        let id = CarPlayConfig::device_id(&identity([1; 32]));
        let digest = sha256(&[&[1u8; 32]]);

        let parts: Vec<&str> = id.split(':').collect();
        assert_eq!(parts.len(), 6);
        assert!(parts.iter().all(|part| part.len() == 2 && part.to_uppercase() == *part));
        let first = u8::from_str_radix(parts[0], 16).unwrap();
        assert_eq!(first, (digest[0] & 0xfc) | 0x02);
        assert_eq!(first & 0x03, 0x02);
        for (part, byte) in parts[1..].iter().zip(&digest[1..6]) {
            assert_eq!(u8::from_str_radix(part, 16).unwrap(), *byte);
        }
        assert_ne!(id, CarPlayConfig::device_id(&identity([2; 32])));
    }

    #[test]
    fn what_the_phone_is_told_comes_from_the_settings() {
        let config = SessionConfig {
            right_hand_drive: true,
            ..session_config()
        };

        let air_play = CarPlayConfig::air_play(&config).unwrap();

        let id = CarPlayConfig::device_id(&config.identity);
        assert_eq!(air_play.device_name, "cars");
        assert_eq!(
            (air_play.device_id.as_str(), air_play.bt_mac.as_str()),
            (id.as_str(), id.as_str())
        );
        assert_eq!(air_play.source_version, source_version().unwrap());
        assert_eq!(air_play.port, 7000);
        assert!(air_play.microphone && air_play.microphone_opus);
        assert!(air_play.right_hand_drive && air_play.main_buffered_audio);
        assert!(!air_play.video_in_car && !air_play.keyboard_input);
        assert!(air_play.cluster.is_none());
        assert!(air_play.icons.is_empty());
        assert_eq!(air_play.oem_label, "cars");
        assert_eq!(air_play.main, config.screen.to_air_play());
    }

    #[test]
    fn the_phone_is_told_the_source_version_it_is_given() {
        let air_play = CarPlayConfig::build(&session_config(), false, "320.17");
        assert_eq!(air_play.source_version, "320.17");
    }

    #[test]
    fn hevc_is_offered_only_when_asked_for_and_decodable() {
        let asked = SessionConfig {
            hevc: true,
            ..session_config()
        };
        let version = CarPlayConfig::SOURCE_VERSION;
        assert!(CarPlayConfig::build(&asked, true, version).hevc);
        assert!(!CarPlayConfig::build(&asked, false, version).hevc);
        assert!(!CarPlayConfig::build(&session_config(), true, version).hevc);
    }

    #[test]
    fn the_next_connection_keeps_the_name_the_app_started_with() {
        let started = session_config();
        let now = SessionConfig {
            device_name: "renamed".to_owned(),
            buffered_music: false,
            ..session_config()
        };

        let air_play = CarPlayConfig::air_play_now(&started, &now).unwrap();

        assert_eq!(air_play.device_name, "cars");
        assert!(!air_play.main_buffered_audio);
    }

    #[test]
    fn navigation_prompts_are_offered_without_8_and_16_khz_only_when_asked() {
        let default_outputs = |config: &SessionConfig| {
            let air_play = CarPlayConfig::air_play(config).unwrap();
            let info = cars_airplay::AirPlayInfoPlist::build(&air_play);
            info["audioFormats"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|format| format.as_dict())
                .find(|format| format["type"].as_i64() == Some(101) && format["audioType"].as_str() == Some("default"))
                .and_then(|format| format["audioOutputFormats"].as_i64())
                .unwrap()
        };
        let asked = SessionConfig {
            speech_without_8_and_16_khz: true,
            ..session_config()
        };

        assert_eq!(default_outputs(&session_config()) & 0x3c, 0x3c);
        assert_eq!(default_outputs(&asked) & 0x3c, 0);
    }

    #[test]
    fn the_car_button_carries_the_label_and_icons_of_the_settings() {
        let icon = AirPlayIcon {
            width_pixels: 120,
            height_pixels: 120,
            data: vec![1, 2, 3],
        };
        let config = SessionConfig {
            car_label: "Car".to_owned(),
            car_icons: vec![icon.clone()],
            ..session_config()
        };

        let air_play = CarPlayConfig::air_play(&config).unwrap();

        assert_eq!(air_play.oem_label, "Car");
        assert_eq!(air_play.icons, vec![icon]);
    }

    #[test]
    fn a_cluster_in_the_settings_is_offered_as_the_alt_screen() {
        let cluster = ClusterSpec {
            width: 1440,
            height: 540,
            physical_mm: None,
            safe: Insets::default(),
            areas: vec![ScreenArea {
                width: 1440,
                height: 540,
                x: 0,
                y: 0,
                safe: None,
            }],
            content: AltscreenContent::MapCard,
            cards: AltscreenCards::Top,
        };
        let config = SessionConfig {
            cluster: Some(cluster.clone()),
            ..session_config()
        };

        let air_play = CarPlayConfig::air_play(&config).unwrap();

        assert_eq!(air_play.cluster, Some(cluster.to_air_play()));
        let info = AirPlayInfoPlist::build(&air_play);
        let displays = info["displays"].as_array().unwrap();
        assert_eq!(displays.len(), 2);
        let alt = displays[1].as_dict().unwrap();
        assert_eq!(alt["type"], Value::Int(111));
        assert_eq!(alt["uuid"].as_str(), Some(AirPlayInfoPlist::ALT_UUID));
        assert_eq!(
            (alt["widthPixels"].clone(), alt["heightPixels"].clone()),
            (Value::Int(1440), Value::Int(540))
        );
        assert_eq!(
            (alt["widthPhysical"].clone(), alt["heightPhysical"].clone()),
            (Value::Int(292), Value::Int(110))
        );
        assert_eq!(alt["features"], Value::Int(0));
        assert_eq!(alt["primaryInputDevice"], Value::Int(0));
        assert_eq!(
            alt["initialURL"].as_str(),
            Some("maps:/car/instrumentcluster?showETA=yes&maneuverLayout=topAligned")
        );
        assert!(setup_enabled_features(&air_play, None).contains(&"altScreen".to_owned()));
        assert!(
            !setup_enabled_features(&CarPlayConfig::air_play(&session_config()).unwrap(), None)
                .contains(&"altScreen".to_owned())
        );
    }
}
