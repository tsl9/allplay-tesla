// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/BplistCodec.kt).

#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "support/vectors_json.rs"]
mod vectors_json;

use cars_plist::{Value, bplist};
use vectors_json::Json;

fn plist_value(json: &Json<'_>) -> Value {
    match json {
        Json::Bool(value) => Value::Bool(*value),
        Json::Number(text) if text.contains(['.', 'e', 'E']) => Value::Real(text.parse().unwrap()),
        Json::Number(text) => Value::Int(text.parse().unwrap()),
        Json::String(text) => Value::from(*text),
        Json::Array(items) => Value::Array(items.iter().map(plist_value).collect()),
        Json::Object(fields) => match fields.as_slice() {
            [("data_hex", data)] => Value::Data(data.hex()),
            [("uint", number)] => Value::UInt(number.text().parse().unwrap()),
            _ => Value::Dict(
                fields
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), plist_value(value)))
                    .collect(),
            ),
        },
    }
}

#[test]
fn jvm_binary_plist_vectors() {
    for case in Json::cases(include_str!("../../../testdata/vectors/bplist.json")) {
        let inputs = case.field("inputs");
        let outputs = case.field("outputs");
        let name = case.field("name").text();

        let encoded = bplist::encode(&plist_value(inputs.field("value"))).unwrap();
        case.assert_bytes("encoded", &encoded);

        let decoded = bplist::decode(&outputs.field("encoded").hex()).unwrap();
        assert_eq!(decoded, plist_value(outputs.field("decoded")), "{name}");
    }
}
