// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/LockdownPlistChannel.kt, com/shilapi/xcertplay/transport/LockdownPairRecord.kt).

#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "../../cars-plist/tests/support/vectors_json.rs"]
mod vectors_json;

use cars_core::testing::duplex_pair;
use cars_usb::LockdownPairRecord;
use cars_usb::lockdown::plist_channel::{
    LockdownPlistChannel, LockdownPlistDict, LockdownPlistValue, encode_xml, parse_xml,
};
use vectors_json::Json;

const LOCKDOWN: &str = include_str!("../../../testdata/vectors/lockdown.json");

#[test]
fn jvm_lockdown_vectors() {
    let mut names = Vec::new();
    for case in Json::cases(LOCKDOWN) {
        let name = case.field("name").text();
        names.push(name);
        let request = dictionary(case.field("inputs").field("request"));
        let xml = case.field("outputs").field("xml").hex();

        case.assert_bytes("xml", encode_xml(&request).unwrap().as_bytes());
        assert_eq!(parse_xml(&xml).unwrap(), request, "{name}");

        let (near, far) = duplex_pair();
        let channel = LockdownPlistChannel::new(near);
        channel.send(&request).unwrap();
        case.assert_bytes("frame", &far.recv(1 << 20, 1_000).unwrap().unwrap());
        far.send(&case.field("outputs").field("frame").hex()).unwrap();
        assert_eq!(channel.receive(1_000).unwrap(), request, "{name}");

        if name == "pair" {
            assert_eq!(request.get("PairRecord"), Some(&pair_record_value()));
        }
    }
    assert_eq!(names, ["pair", "start_session", "start_service"]);
}

fn pair_record_value() -> LockdownPlistValue {
    let bytes = |size: u8, first: u8| (0..size).map(|offset| first + offset).collect::<Vec<_>>();
    let record = LockdownPairRecord::restore(
        "12345678-0000-4000-8000-0123456789AB",
        "87654321-1111-4222-8333-BA9876543210",
        "02:00:00:00:00:01",
        &bytes(1, 0),
        &bytes(8, 0),
        &bytes(1, 0),
        &bytes(9, 20),
        &bytes(1, 0),
        &bytes(64, 192),
    )
    .unwrap();
    LockdownPlistValue::Dictionary(LockdownPlistDict::from_plist(&record.to_pair_request_dictionary()).unwrap())
}

fn dictionary(json: &Json<'_>) -> LockdownPlistDict {
    json.object()
        .iter()
        .fold(LockdownPlistDict::new(), |dict, (key, item)| {
            dict.with(key, value(item))
        })
}

fn value(json: &Json<'_>) -> LockdownPlistValue {
    match json {
        Json::Object(fields) => match fields.as_slice() {
            [("data_hex", data)] => LockdownPlistValue::Data(data.hex()),
            _ => LockdownPlistValue::Dictionary(dictionary(json)),
        },
        Json::String(_) => LockdownPlistValue::Text(json.unescaped()),
        Json::Bool(flag) => LockdownPlistValue::Boolean(*flag),
        Json::Number(_) => LockdownPlistValue::Integer(json.int()),
        Json::Array(_) => panic!("Lockdown plists have no arrays"),
    }
}
