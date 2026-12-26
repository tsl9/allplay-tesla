// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2IdentificationClient.kt, com/shilapi/xcertplay/transport/Iap2WiredControlClient.kt, com/shilapi/xcertplay/transport/Iap2WirelessControlClient.kt, com/shilapi/xcertplay/transport/Iap2LinkEngine.kt).

#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "../../cars-plist/tests/support/vectors_json.rs"]
mod vectors_json;

use std::collections::BTreeSet;

use cars_iap2::link::engine::{Event, Iap2LinkConfig, Iap2LinkEngine, State};
use cars_iap2::wire::csm_framer::Iap2CsmFramer;
use cars_iap2::{
    EvChargingConnectors, Iap2Frame, Iap2IdentificationClient, Iap2IdentificationConfig, Iap2WiredCarPlayEndpoint,
    Iap2WiredControlClient, Iap2WirelessCarPlayEndpoint, Iap2WirelessControlClient, Iap2WirelessIdentification,
    Iap2WirelessLinkRole, Iap2WirelessSecurity,
};
use vectors_json::{Json, decode_hex};

const IAP2: &str = include_str!("../../../testdata/vectors/iap2.json");

#[test]
fn jvm_iap2_vectors() {
    let cases = Json::cases(IAP2);
    let wired = identification_config(cases[0].field("inputs").field("config"));
    let subscriptions = Iap2WiredControlClient::subscriptions().unwrap();
    let mut subscriptions_checked = 0;
    let mut seen = Vec::new();

    for case in &cases {
        let name = case.field("name").text();
        let inputs = case.field("inputs");
        seen.push(name);
        match name {
            "identification_wired" | "identification_bluetooth_bootstrap" | "identification_runtime_tunnel" => {
                let config = identification_config(inputs.field("config"));
                let expected_config = match (name, &config.wireless) {
                    ("identification_wired", _) => wired.clone(),
                    ("identification_bluetooth_bootstrap", Some(radio)) => {
                        wired.for_wireless_link(Iap2WirelessLinkRole::BluetoothBootstrap, radio)
                    }
                    (_, Some(radio)) => wired.for_wireless_link(Iap2WirelessLinkRole::RuntimeTunnel, radio),
                    (_, None) => panic!("{name} has no wireless identity"),
                };
                assert_eq!(config, expected_config, "{name}");
                check_frame(
                    case,
                    &Iap2IdentificationClient::identification_information(&config, &BTreeSet::new()).unwrap(),
                );
            }
            "wifi_5703" => check_frame(
                case,
                &Iap2WirelessControlClient::accessory_wifi_configuration(&wireless_endpoint(inputs.field("endpoint")))
                    .unwrap(),
            ),
            "wireless_4301" => check_frame(
                case,
                &Iap2WirelessControlClient::car_play_start_session(&wireless_endpoint(inputs.field("endpoint")))
                    .unwrap(),
            ),
            "wired_4301" => check_frame(
                case,
                &Iap2WiredControlClient::car_play_start_session(&wired_endpoint(inputs.field("endpoint"))).unwrap(),
            ),
            "power_source_update" => check_frame(
                case,
                &Iap2WiredControlClient::power_source_update(inputs.field("available_current_ma").int()).unwrap(),
            ),
            subscription if subscription.starts_with("subscription_") => {
                let index: usize = inputs.field("index").int();
                assert_eq!(subscription, format!("subscription_{subscriptions_checked}"));
                assert_eq!(index, subscriptions_checked);
                check_frame(case, &subscriptions[index]);
                subscriptions_checked += 1;
            }
            "link_loopback" => link_loopback(case),
            other => panic!("unexpected iAP2 vector {other}"),
        }
    }

    assert_eq!(subscriptions_checked, subscriptions.len());
    assert!(seen.contains(&"link_loopback"));
}

fn check_frame(case: &Json<'_>, frame: &Iap2Frame) {
    let outputs = case.field("outputs");
    let name = case.field("name").text();
    assert_eq!(frame.message_id(), outputs.field("message_id").int::<u16>(), "{name}");
    let encoded = frame.encoded_frame().unwrap();
    case.assert_bytes("frame", &encoded);
    assert_eq!(
        Iap2CsmFramer::new().offer(&encoded).unwrap(),
        vec![frame.clone()],
        "{name}"
    );
}

fn link_loopback(case: &Json<'_>) {
    let inputs = case.field("inputs");
    let config = link_config(inputs.field("config"));
    assert_eq!(config, Iap2LinkConfig::default());
    let times: Vec<u64> = inputs.field("times_millis").array().iter().map(Json::int).collect();
    assert_eq!(times, [0, 1, 2, 3, 4, 5]);
    let control = inputs.field("control").hex();

    let mut engine = Iap2LinkEngine::new(config).unwrap();
    engine.start(inputs.field("wired_initiator").bool(), times[0]);
    let marker = engine.take_output();
    case.assert_bytes("marker", &marker);
    engine.feed(&marker, times[1]);
    let syn = engine.take_output();
    case.assert_bytes("syn", &syn);
    engine.feed(&syn, times[2]);
    let ack = engine.take_output();
    case.assert_bytes("ack", &ack);
    engine.feed(&ack, times[3]);
    assert_eq!(engine.state(), State::Normal);
    assert!(engine.take_output().is_empty());
    engine.send_control(&control, times[4]).unwrap();
    let packet = engine.take_output();
    case.assert_bytes("control_packet", &packet);
    engine.feed(&packet, times[5]);
    let received: Vec<_> = std::iter::from_fn(|| engine.poll_event())
        .filter_map(|event| match event {
            Event::Control(bytes) => Some(bytes),
            _ => None,
        })
        .collect();
    assert_eq!(received, [control]);
}

fn link_config(json: &Json<'_>) -> Iap2LinkConfig {
    Iap2LinkConfig {
        max_outgoing: json.field("maxOutgoing").int(),
        max_outgoing_delta: json.field("maxOutgoingDelta").int(),
        acknowledgement_timeout_millis: json.field("acknowledgementTimeoutMillis").int(),
        zero_acknowledgements: json.field("zeroAcknowledgements").bool(),
        control_session_version: json.field("controlSessionVersion").int(),
        maximum_queued_packets: json.field("maximumQueuedPackets").int(),
        maximum_out_of_order_packets: json.field("maximumOutOfOrderPackets").int(),
        maximum_pending_output_bytes: json.field("maximumPendingOutputBytes").int(),
        maximum_pending_events: json.field("maximumPendingEvents").int(),
    }
}

fn identification_config(json: &Json<'_>) -> Iap2IdentificationConfig {
    let text = |key| json.field(key).text().to_owned();
    let wireless = json.get("wireless").map(|radio| {
        let identity =
            Iap2WirelessIdentification::new(radio.field("bluetoothMac").text(), radio.field("ssid").text()).unwrap();
        assert_eq!(identity.bluetooth_mac_bytes().as_slice(), radio.field("macBytes").hex());
        identity
    });
    Iap2IdentificationConfig {
        name: text("name"),
        model_identifier: text("modelIdentifier"),
        manufacturer: text("manufacturer"),
        serial_number: text("serialNumber"),
        firmware_version: text("firmwareVersion"),
        hardware_version: text("hardwareVersion"),
        car_play_usb_interface_number: json.field("carPlayUsbInterfaceNumber").int(),
        language: text("language"),
        external_accessory_protocol: text("externalAccessoryProtocol"),
        wireless,
        location_information_enabled: json.field("locationInformationEnabled").bool(),
        vehicle_status_enabled: json.field("vehicleStatusEnabled").bool(),
        charging_connectors: match json.field("chargingConnectors").text() {
            "CCS2_TYPE2" => EvChargingConnectors::Ccs2Type2,
            "GB_T" => EvChargingConnectors::GbT,
            "CCS1_J1772" => EvChargingConnectors::Ccs1J1772,
            other => panic!("unknown charging connectors {other}"),
        },
        vehicle_speed_enabled: json.field("vehicleSpeedEnabled").bool(),
        bootstrap_route_guidance: json.field("bootstrapRouteGuidance").bool(),
        route_guidance_enabled: json.field("routeGuidanceEnabled").bool(),
        car_play_availability_enabled: json.field("carPlayAvailabilityEnabled").bool(),
    }
}

fn texts(json: &Json<'_>) -> Vec<String> {
    json.array().iter().map(|item| item.text().to_owned()).collect()
}

fn wired_endpoint(json: &Json<'_>) -> Iap2WiredCarPlayEndpoint {
    Iap2WiredCarPlayEndpoint {
        ipv6_addresses: texts(json.field("ipv6Addresses")),
        air_play_port: json.field("airPlayPort").int(),
        public_key: json.field("publicKey").text().to_owned(),
        source_version: json.field("sourceVersion").text().to_owned(),
        device_identifier: json.get("deviceIdentifier").map(|value| value.text().to_owned()),
    }
}

fn wireless_endpoint(json: &Json<'_>) -> Iap2WirelessCarPlayEndpoint {
    Iap2WirelessCarPlayEndpoint {
        ssid: json.field("ssid").text().to_owned(),
        passphrase: json.field("passphrase").text().to_owned(),
        channel: json.field("channel").int(),
        security: match json.field("security").text() {
            "NONE" => Iap2WirelessSecurity::None,
            "WEP" => Iap2WirelessSecurity::Wep,
            "WPA_WPA2" => Iap2WirelessSecurity::WpaWpa2,
            "WPA3_TRANSITION" => Iap2WirelessSecurity::Wpa3Transition,
            "WPA3_ONLY" => Iap2WirelessSecurity::Wpa3Only,
            other => panic!("unknown security {other}"),
        },
        ip_addresses: texts(json.field("ipAddresses")),
        air_play_port: json.field("airPlayPort").int(),
        device_identifier: json.field("deviceIdentifier").text().to_owned(),
        public_key: json.field("publicKey").text().to_owned(),
        source_version: json.field("sourceVersion").text().to_owned(),
        access_point_bssid: json
            .get("accessPointBssid")
            .map(|bssid| decode_hex(bssid.text()).try_into().unwrap()),
    }
}
