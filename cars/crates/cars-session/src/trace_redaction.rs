// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/TraceRedaction.kt).

use std::sync::Arc;

use cars_core::Diag;
use cars_iap2::Iap2FieldSpec;
use cars_iap2::catalog::endpoint::Iap2Endpoints;

/// The iAP2 trace goes to the console, and Iap2FrameFormatter quotes every string field and appends a hex preview of
/// the body: the Wi-Fi passphrase of 0x4301, 0x5701 and 0x5703 would be printed in clear. A frame whose catalog entry
/// has a passphrase field keeps only its header line. Matching the endpoint rather than the printed field also covers
/// a body the formatter could not parse, shown as hex alone.
pub fn redact_trace(trace: &str) -> String {
    let Some(id) = frame_header_id(trace) else {
        return trace.to_owned();
    };
    if !Iap2Endpoints::by_id(id).is_some_and(|endpoint| carries_passphrase(endpoint.fields)) {
        return trace.to_owned();
    }
    let header = trace.split('\n').next().unwrap_or(trace);
    format!("{header} [body redacted]")
}

/// `log` with each iAP2 trace line passed through [redact_trace].
pub fn redacting(log: Diag) -> Diag {
    Arc::new(move |trace: &str| log(&redact_trace(trace)))
}

/// The id of a trace line `IAP2 TX|RX [<context>] 0x<4 lowercase hex digits>`.
fn frame_header_id(trace: &str) -> Option<u16> {
    let rest = trace.strip_prefix("IAP2 ")?;
    let rest = rest.strip_prefix("TX").or_else(|| rest.strip_prefix("RX"))?;
    let rest = rest.strip_prefix(" [")?;
    let close = rest.find([']', '\n'])?;
    let rest = rest.get(close..)?.strip_prefix("] 0x")?;
    let digits = rest.get(..4)?;
    if !digits.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

fn carries_passphrase(fields: &[Iap2FieldSpec]) -> bool {
    fields
        .iter()
        .any(|field| field.name.eq_ignore_ascii_case("passphrase") || carries_passphrase(field.children))
}

#[cfg(test)]
mod tests {
    use cars_iap2::message::messages::Iap2WirelessMessages;
    use cars_iap2::trace::formatter::{Iap2FrameFormatter, Iap2TraceDirection};

    use super::*;

    const PASSPHRASE: &str = "s3cret-Pass";

    fn passphrase_hex() -> String {
        PASSPHRASE
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn accessory_wi_fi_configuration_keeps_only_its_header() {
        let frame = Iap2WirelessMessages::accessory_wifi_configuration("Home", PASSPHRASE, 36, 3, None).unwrap();
        let trace = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "wireless-rfcomm", &frame);
        let hex = passphrase_hex();
        assert!(trace.contains(PASSPHRASE));
        assert!(trace.contains(&hex[..11]));

        let redacted = redact_trace(&trace);

        assert!(!redacted.contains(PASSPHRASE));
        assert!(!redacted.contains(&hex[..11]));
        assert!(!redacted.contains('\n'));
        assert!(redacted.starts_with("IAP2 TX [wireless-rfcomm] 0x5703"));
        assert!(redacted.ends_with("[body redacted]"));
    }

    #[test]
    fn a_redacting_log_hears_the_redacted_trace() {
        let frame = Iap2WirelessMessages::accessory_wifi_configuration("Home", PASSPHRASE, 36, 3, None).unwrap();
        let trace = Iap2FrameFormatter::format(Iap2TraceDirection::Tx, "wired", &frame);
        let heard = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = heard.clone();

        redacting(Arc::new(move |line: &str| sink.lock().push(line.to_owned())))(&trace);

        assert_eq!(*heard.lock(), vec![redact_trace(&trace)]);
        assert!(!heard.lock()[0].contains(PASSPHRASE));
    }

    #[test]
    fn frames_without_a_passphrase_and_other_lines_pass_unchanged() {
        let other = "IAP2 RX [wireless-rfcomm] 0x5702 RequestAccessoryWiFiConfigurationInformation frame=16B body=0 params\n  raw-body=<empty>";
        assert_eq!(redact_trace(other), other);
        assert_eq!(redact_trace("IAP2 CLOSE [probe]"), "IAP2 CLOSE [probe]");
        assert_eq!(
            redact_trace("iap2 tx=0x5703 accessory-wifi-configuration"),
            "iap2 tx=0x5703 accessory-wifi-configuration"
        );
    }
}
