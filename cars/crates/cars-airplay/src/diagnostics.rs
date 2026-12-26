// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayControlDiagnostics.kt, com/shilapi/xcertplay/airplay/AirPlayPeerDiagnostics.kt).

pub struct AirPlayControlDiagnostics;

impl AirPlayControlDiagnostics {
    pub fn request(method: &str, path: &str, bytes: usize) -> String {
        let verb = match method {
            "GET" | "POST" | "SETUP" | "RECORD" | "TEARDOWN" | "OPTIONS" | "GET_PARAMETER" | "SET_PARAMETER" => method,
            _ => "OTHER",
        };
        let without_query = path.split('?').next().unwrap_or(path);
        let without_fragment = without_query.split('#').next().unwrap_or(without_query);
        let last_segment = without_fragment.rsplit('/').next().unwrap_or(without_fragment);
        let route = match last_segment.to_lowercase().as_str() {
            "info" | "pair-setup" | "pair-verify" | "auth-setup" | "fp-setup" => last_segment.to_lowercase(),
            _ => "other".to_owned(),
        };
        format!("airplay control request method={verb} route={route} contentBytes={bytes}")
    }
}

pub struct AirPlayPeerDiagnostics;

impl AirPlayPeerDiagnostics {
    pub fn summary(model: &str, os_version: &str, source_version: &str) -> String {
        format!(
            "Phone display peer model={} ios={} airplay={}",
            if valid_model_token(model) {
                model
            } else {
                "not_reported"
            },
            if valid_version_token(os_version) {
                os_version
            } else {
                "not_reported"
            },
            if valid_version_token(source_version) {
                source_version
            } else {
                "not_reported"
            },
        )
    }
}

fn valid_model_token(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("iPhone")
        .or_else(|| value.strip_prefix("iPad"))
        .or_else(|| value.strip_prefix("iPod"))
    else {
        return false;
    };
    let Some((major, minor)) = rest.split_once(',') else {
        return false;
    };
    valid_model_number(major) && valid_model_number(minor)
}

fn valid_model_number(value: &str) -> bool {
    !value.is_empty() && value.len() <= 3 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_version_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 40 || !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_negotiation_without_request_headers_queries_or_body_contents() {
        assert_eq!(
            AirPlayControlDiagnostics::request("POST", "rtsp://192.168.49.1/pair-verify?token=secret", 128),
            "airplay control request method=POST route=pair-verify contentBytes=128"
        );
        assert_eq!(
            AirPlayControlDiagnostics::request("SETUP", "rtsp://192.168.49.1/private-session", 64),
            "airplay control request method=SETUP route=other contentBytes=64"
        );
        assert_eq!(
            AirPlayControlDiagnostics::request("Jane's iPhone\npassword=secret", "/private-secret", 0),
            "airplay control request method=OTHER route=other contentBytes=0"
        );
    }

    #[test]
    fn product_and_version_details_are_available_without_identity() {
        assert_eq!(
            AirPlayPeerDiagnostics::summary("iPhone11,2", "18.7.10", "950.7.1"),
            "Phone display peer model=iPhone11,2 ios=18.7.10 airplay=950.7.1"
        );
    }

    #[test]
    fn absent_or_unexpected_fields_cannot_leak_personal_or_multiline_values() {
        assert_eq!(
            AirPlayPeerDiagnostics::summary("Jane's iPhone", "26.0\npassword=secret", ""),
            "Phone display peer model=not_reported ios=not_reported airplay=not_reported"
        );
    }
}
