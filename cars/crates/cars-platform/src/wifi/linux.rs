// SPDX-License-Identifier: GPL-3.0-only

use std::process::Command;

use super::{CurrentWifi, WifiError, WifiSecurity, classify, run, security_or_error};

const WIRELESS_TYPE: &str = "802-11-wireless";
const SSID_FIELD: &str = "802-11-wireless.ssid";
const KEY_MGMT_FIELD: &str = "802-11-wireless-security.key-mgmt";
const PSK_FIELD: &str = "802-11-wireless-security.psk";

#[derive(Debug, PartialEq, Eq)]
struct ActiveWifi {
    uuid: String,
    device: String,
}

pub(super) fn current_network() -> Result<CurrentWifi, WifiError> {
    let active = nmcli(&["-t", "-f", "UUID,TYPE,DEVICE", "connection", "show", "--active"])?;
    let wifi = active_wifi(&active).ok_or(WifiError::NotConnected)?;
    let details = nmcli(&[
        "-t",
        "-e",
        "no",
        "-f",
        &format!("{SSID_FIELD},{KEY_MGMT_FIELD}"),
        "connection",
        "show",
        "uuid",
        &wifi.uuid,
    ])?;
    let ssid = field(&details, SSID_FIELD)
        .filter(|ssid| !ssid.is_empty())
        .ok_or_else(|| WifiError::Detection("NetworkManager did not name the active Wi-Fi network".to_owned()))?;
    let security = security_or_error(&ssid, key_mgmt_security(field(&details, KEY_MGMT_FIELD).as_deref()))?;
    Ok(CurrentWifi {
        ssid,
        security,
        interface: Some(wifi.device),
        profile: Some(wifi.uuid),
    })
}

pub(super) fn saved_passphrase(network: &CurrentWifi) -> Result<String, WifiError> {
    let uuid = network
        .profile
        .as_deref()
        .ok_or_else(|| WifiError::PassphraseNotFound(network.ssid.clone()))?;
    let ran = run(
        Command::new("nmcli").args([
            "-s",
            "-t",
            "-e",
            "no",
            "-f",
            PSK_FIELD,
            "connection",
            "show",
            "uuid",
            uuid,
        ]),
        "nmcli",
    )?;
    if !ran.success {
        let lower = ran.stderr.to_ascii_lowercase();
        return Err(if lower.contains("not authorized") || lower.contains("permission") {
            WifiError::PassphraseDenied(network.ssid.clone())
        } else {
            WifiError::Detection(format!("nmcli could not read the saved password: {}", ran.stderr))
        });
    }
    field(&ran.stdout, PSK_FIELD)
        .filter(|psk| !psk.is_empty())
        .ok_or_else(|| WifiError::PassphraseNotFound(network.ssid.clone()))
}

fn nmcli(args: &[&str]) -> Result<String, WifiError> {
    let ran = run(Command::new("nmcli").args(args), "nmcli (NetworkManager)")?;
    if ran.success {
        Ok(ran.stdout)
    } else {
        Err(WifiError::Detection(format!("nmcli failed: {}", ran.stderr)))
    }
}

fn active_wifi(terse: &str) -> Option<ActiveWifi> {
    terse.lines().find_map(|line| {
        let fields = split_terse(line);
        match fields.as_slice() {
            [uuid, kind, device] if kind == WIRELESS_TYPE && !device.is_empty() => Some(ActiveWifi {
                uuid: uuid.clone(),
                device: device.clone(),
            }),
            _ => None,
        }
    })
}

fn split_terse(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => current.extend(chars.next()),
            ':' => fields.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    fields.push(current);
    fields
}

fn field(terse: &str, name: &str) -> Option<String> {
    terse.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key == name).then(|| value.to_owned())
    })
}

/// NetworkManager's key-mgmt "none" is static WEP; an open network has no security setting at all.
fn key_mgmt_security(key_mgmt: Option<&str>) -> Option<Result<WifiSecurity, String>> {
    match key_mgmt.map(str::trim) {
        None | Some("") => Some(Ok(WifiSecurity::Open)),
        Some("none") => Some(Err("WEP".to_owned())),
        Some(other) => classify(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_active_wifi_connection_is_found_among_the_others() {
        let active = "0b1c2d3e-0000-4000-8000-000000000001:802-3-ethernet:enp3s0\n\
                      lo-uuid:loopback:lo\n\
                      5a6b7c8d-0000-4000-8000-000000000002:802-11-wireless:wlan0\n";
        assert_eq!(
            active_wifi(active),
            Some(ActiveWifi {
                uuid: "5a6b7c8d-0000-4000-8000-000000000002".to_owned(),
                device: "wlan0".to_owned(),
            })
        );
        assert_eq!(active_wifi("abc:802-3-ethernet:eth0\n"), None);
        assert_eq!(active_wifi(""), None);
    }

    #[test]
    fn terse_fields_keep_escaped_colons_and_backslashes() {
        assert_eq!(split_terse(r"a\:b:c\\d:"), ["a:b", r"c\d", ""]);
    }

    #[test]
    fn connection_details_give_the_ssid_and_security_unescaped() {
        let details = "802-11-wireless.ssid:Home: 5G\n802-11-wireless-security.key-mgmt:sae\n";
        assert_eq!(field(details, SSID_FIELD).as_deref(), Some("Home: 5G"));
        assert_eq!(
            key_mgmt_security(field(details, KEY_MGMT_FIELD).as_deref()),
            Some(Ok(WifiSecurity::Wpa3Transition))
        );
        let psk = "802-11-wireless-security.psk:pass:word with spaces \n";
        assert_eq!(field(psk, PSK_FIELD).as_deref(), Some("pass:word with spaces "));
    }

    #[test]
    fn key_management_maps_open_wep_and_enterprise() {
        assert_eq!(key_mgmt_security(None), Some(Ok(WifiSecurity::Open)));
        assert_eq!(key_mgmt_security(Some("")), Some(Ok(WifiSecurity::Open)));
        assert_eq!(key_mgmt_security(Some("wpa-psk")), Some(Ok(WifiSecurity::Wpa2)));
        assert!(matches!(key_mgmt_security(Some("none")), Some(Err(_))));
        assert!(matches!(key_mgmt_security(Some("wpa-eap")), Some(Err(_))));
    }
}
