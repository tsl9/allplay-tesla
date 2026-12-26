// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/trace/Iap2FrameFormatter.kt).

use crate::Iap2Error;
use crate::catalog::endpoint::Iap2Endpoints;
use crate::catalog::{Iap2FieldSpec, Iap2WireType};
use crate::wire::codec::Iap2WireCodec;
use crate::wire::csm_framer::Iap2CsmFramer;
use crate::wire::parameter::{Iap2Frame, Iap2ParameterList};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iap2TraceDirection {
    Tx,
    Rx,
}

impl Iap2TraceDirection {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tx => "TX",
            Self::Rx => "RX",
        }
    }
}

pub struct Iap2FrameFormatter;

impl Iap2FrameFormatter {
    const MAX_PARAMETERS: usize = 80;
    const MAX_STRING_CHARS: usize = 240;
    const MAX_HEX_BYTES: usize = 24;

    pub fn format(direction: Iap2TraceDirection, context: &str, frame: &Iap2Frame) -> String {
        let endpoint = Iap2Endpoints::by_id(frame.message_id());
        let encoded_size = Iap2CsmFramer::HEADER_BYTES + frame.payload().len();
        let parameters = Iap2ParameterList::parse(frame.payload()).ok();
        let mut lines = Vec::new();
        match &parameters {
            None => lines.push("  body=malformed TLV".to_string()),
            Some(parameters) => {
                Self::append_parameters(
                    parameters,
                    endpoint.map_or(&[], |endpoint| endpoint.fields),
                    1,
                    &mut lines,
                );
            }
        }
        lines.push(format!("  raw-body={}", hex_preview(frame.payload())));

        let endpoint_text = endpoint
            .map(|endpoint| format!(" {}", endpoint.name))
            .unwrap_or_default();
        let body_text = match &parameters {
            None => "malformed".to_string(),
            Some(parameters) => format!("{} params", parameters.len()),
        };
        let mut output = format!(
            "IAP2 {} [{}] 0x{:04x}{} frame={}B body={}",
            direction.label(),
            context,
            frame.message_id(),
            endpoint_text,
            encoded_size,
            body_text
        );
        for line in lines {
            output.push('\n');
            output.push_str(&line);
        }
        output
    }

    pub fn format_failure(
        direction: Iap2TraceDirection,
        context: &str,
        message_id: Option<u16>,
        failure: &dyn std::fmt::Display,
    ) -> String {
        let mut output = format!("IAP2 {} [{}]", direction.label(), context);
        if let Some(message_id) = message_id {
            output.push_str(&format!(" 0x{message_id:04x}"));
            if let Some(endpoint) = Iap2Endpoints::by_id(message_id) {
                output.push_str(&format!(" {}", endpoint.name));
            }
        }
        output.push_str(&format!(" FAILED: {failure}"));
        output
    }

    fn append_parameters(
        parameters: &Iap2ParameterList,
        specs: &[Iap2FieldSpec],
        depth: usize,
        lines: &mut Vec<String>,
    ) {
        for parameter in parameters.as_slice().iter().take(Self::MAX_PARAMETERS) {
            let field = specs.iter().rev().find(|spec| spec.id == parameter.id());
            let name = field.map_or("param", |field| field.name);
            let value = match field {
                None => format_opaque(parameter.payload()),
                Some(field) => Self::format_known(parameter.payload(), field, depth),
            };
            lines.push(format!("{}[{}] {}: {}", indent(depth), parameter.id(), name, value));
        }
        if parameters.len() > Self::MAX_PARAMETERS {
            lines.push(format!(
                "{}... {} more parameters",
                indent(depth),
                parameters.len() - Self::MAX_PARAMETERS
            ));
        }
    }

    fn format_known(payload: &[u8], spec: &Iap2FieldSpec, depth: usize) -> String {
        Self::try_format_known(payload, spec, depth).unwrap_or_else(|_| format_opaque(payload))
    }

    fn try_format_known(payload: &[u8], spec: &Iap2FieldSpec, depth: usize) -> Result<String, Iap2Error> {
        Ok(match spec.wire_type {
            Iap2WireType::Void => {
                if payload.is_empty() {
                    "void".to_string()
                } else {
                    format!("void? {}", hex_preview(payload))
                }
            }
            Iap2WireType::U8 => scalar("u8", payload, 1, Iap2WireCodec::read_u8(payload, 0)?)?,
            Iap2WireType::I8 => scalar("i8", payload, 1, Iap2WireCodec::read_i8(payload, 0)?)?,
            Iap2WireType::U16 => scalar("u16", payload, 2, Iap2WireCodec::read_u16(payload, 0)?)?,
            Iap2WireType::I16 => scalar("i16", payload, 2, Iap2WireCodec::read_i16(payload, 0)?)?,
            Iap2WireType::U32 => scalar("u32", payload, 4, Iap2WireCodec::read_u32(payload, 0)?)?,
            Iap2WireType::I32 => scalar("i32", payload, 4, Iap2WireCodec::read_i32(payload, 0)?)?,
            Iap2WireType::U64 => scalar("u64", payload, 8, Iap2WireCodec::read_u64(payload, 0)? as i64)?,
            Iap2WireType::U16List => {
                let values = Iap2WireCodec::read_u16_list(payload)?;
                let items: Vec<String> = values.iter().map(|value| format!("0x{value:04x}")).collect();
                format!("[{}]", items.join(", "))
            }
            Iap2WireType::Bytes => bytes_summary(payload),
            Iap2WireType::String => quote(&truncate(&Iap2WireCodec::read_string(payload)?)),
            Iap2WireType::StringList => {
                let items: Vec<String> = Iap2WireCodec::read_strings(payload)?
                    .iter()
                    .map(|value| quote(&truncate(value)))
                    .collect();
                format!("[{}]", items.join(", "))
            }
            Iap2WireType::Group => {
                let nested = Iap2ParameterList::parse(payload)?;
                let mut nested_lines = Vec::new();
                Self::append_parameters(&nested, spec.children, depth + 1, &mut nested_lines);
                if nested_lines.is_empty() {
                    "{}".to_string()
                } else {
                    format!("{{\n{}\n{}}}", nested_lines.join("\n"), indent(depth))
                }
            }
            Iap2WireType::Opaque => format_opaque(payload),
        })
    }
}

fn format_opaque(payload: &[u8]) -> String {
    if payload.is_empty() {
        return "void".to_string();
    }
    if let Some(text) = readable_string(payload) {
        return quote(&truncate(&text));
    }
    match payload.len() {
        1 => format!("u8={} (0x{})", payload[0], hex_preview(payload)),
        2 => format!(
            "u16={} (0x{})",
            u16::from_be_bytes([payload[0], payload[1]]),
            hex_preview(payload)
        ),
        4 => format!(
            "u32={} (0x{})",
            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]),
            hex_preview(payload)
        ),
        8 => format!(
            "u64={} (0x{})",
            i64::from_be_bytes([
                payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6], payload[7]
            ]),
            hex_preview(payload)
        ),
        _ => bytes_summary(payload),
    }
}

fn scalar(name: &str, payload: &[u8], size: usize, value: impl std::fmt::Display) -> Result<String, Iap2Error> {
    if payload.len() != size {
        return Err(Iap2Error::InvalidArgument(format!("expected {size} bytes")));
    }
    Ok(format!("{name}={value} (0x{})", hex_preview(payload)))
}

fn bytes_summary(payload: &[u8]) -> String {
    format!("bytes={} [{}]", payload.len(), hex_preview(payload))
}

fn readable_string(payload: &[u8]) -> Option<String> {
    let (last, content) = payload.split_last()?;
    if *last != 0 {
        return None;
    }
    if content.iter().any(|byte| *byte < 0x20 && *byte != 0x09) {
        return None;
    }
    let decoded = String::from_utf8_lossy(content).into_owned();
    if decoded.contains('\u{fffd}') {
        return None;
    }
    Some(decoded)
}

fn quote(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\r', "\\r")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
    )
}

fn truncate(value: &str) -> String {
    if value.encode_utf16().count() <= Iap2FrameFormatter::MAX_STRING_CHARS {
        return value.to_string();
    }
    let mut units = 0;
    let mut kept = String::new();
    for character in value.chars() {
        units += character.len_utf16();
        if units > Iap2FrameFormatter::MAX_STRING_CHARS {
            break;
        }
        kept.push(character);
    }
    kept.push_str("...");
    kept
}

fn hex_preview(payload: &[u8]) -> String {
    if payload.is_empty() {
        return "<empty>".to_string();
    }
    let shown = payload
        .iter()
        .take(Iap2FrameFormatter::MAX_HEX_BYTES)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if payload.len() <= Iap2FrameFormatter::MAX_HEX_BYTES {
        shown
    } else {
        format!("{shown} ... (+{}B)", payload.len() - Iap2FrameFormatter::MAX_HEX_BYTES)
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::messages::{Iap2CarPlayMessages, Iap2ControlMessages, Iap2StartSessionParameters};

    #[test]
    fn formatter_falls_back_for_malformed_bodies() {
        let formatted = Iap2FrameFormatter::format(
            Iap2TraceDirection::Rx,
            "wired",
            &Iap2Frame::new(0x4300, vec![0, 1, 2]).unwrap(),
        );

        assert!(formatted.contains("body=malformed TLV"));
        assert!(formatted.contains("raw-body=00 01 02"));
        assert!(formatted.starts_with("IAP2 RX [wired] 0x4300 CarPlayAvailability frame=9B body=malformed"));
    }

    #[test]
    fn formatter_escapes_line_breaks_in_nmea_strings() {
        let frame = Iap2ControlMessages::location_information("$GPGGA,1\r\n").unwrap();
        let formatted = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "wired", &frame);

        assert!(formatted.contains("\\r\\n"));
    }

    #[test]
    fn formatter_renders_groups_with_indentation() {
        let mut parameters = Iap2StartSessionParameters::new(7000, "pub".to_string(), "1.0".to_string());
        parameters.wired_ipv6_addresses = vec!["fe80::2".to_string()];
        let frame = Iap2CarPlayMessages::start_session(&parameters).unwrap();
        let formatted = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "wired", &frame);

        assert!(formatted.contains("\n  [0] wired: {\n    [0] wiredIP: \"fe80::2\"\n  }\n"));
    }

    #[test]
    fn unknown_endpoints_and_parameters_use_opaque_summaries() {
        let frame = Iap2Frame::new(
            0x0777,
            vec![
                0, 5, 0, 1, 7, // u8
                0, 6, 0, 2, 1, 2, // u16
                0, 8, 0, 3, 0, 0, 0, 9, // u32
                0, 7, 0, 4, b'h', b'i', 0, // string
                0, 7, 0, 5, 1, 2, 3, // bytes
                0, 4, 0, 6, // void
            ],
        )
        .unwrap();
        let formatted = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "ctx", &frame);

        assert!(formatted.starts_with("IAP2 TX [ctx] 0x0777 frame="));
        assert!(formatted.contains("[1] param: u8=7 (0x07)"));
        assert!(formatted.contains("[2] param: u16=258 (0x01 02)"));
        assert!(formatted.contains("[3] param: u32=9 (0x00 00 00 09)"));
        assert!(formatted.contains("[4] param: \"hi\""));
        assert!(formatted.contains("[5] param: bytes=3 [01 02 03]"));
        assert!(formatted.contains("[6] param: void"));
    }

    #[test]
    fn long_hex_and_long_bodies_are_truncated() {
        assert_eq!(hex_preview(&[]), "<empty>");
        assert_eq!(hex_preview(&[0xab; 30]), format!("{} ... (+6B)", ["ab"; 24].join(" ")));
        assert_eq!(truncate(&"x".repeat(241)), format!("{}...", "x".repeat(240)));

        let mut payload = Vec::new();
        for _ in 0..82 {
            payload.extend([0, 4, 0, 9]);
        }
        let formatted =
            Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "c", &Iap2Frame::new(0x0777, payload).unwrap());
        assert!(formatted.contains("... 2 more parameters"));
        assert!(formatted.contains("body=82 params"));
    }

    #[test]
    fn format_failure_names_the_endpoint_and_message() {
        let failure = Iap2Error::Protocol("boom".to_string());
        assert_eq!(
            Iap2FrameFormatter::format_failure(Iap2TraceDirection::Rx, "wired", Some(0x4301), &failure),
            "IAP2 RX [wired] 0x4301 CarPlayStartSession FAILED: boom"
        );
        assert_eq!(
            Iap2FrameFormatter::format_failure(Iap2TraceDirection::Tx, "x", None, &failure),
            "IAP2 TX [x] FAILED: boom"
        );
        assert_eq!(
            Iap2FrameFormatter::format_failure(Iap2TraceDirection::Tx, "x", Some(0x0777), &failure),
            "IAP2 TX [x] 0x0777 FAILED: boom"
        );
    }

    #[test]
    fn known_fields_with_the_wrong_size_fall_back_to_opaque() {
        let frame = Iap2Frame::new(0x4301, vec![0, 6, 0, 2, 0, 1]).unwrap();
        let formatted = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "wired", &frame);
        assert!(formatted.contains("[2] airPlayPort: u16=1 (0x00 01)"));
    }
}
