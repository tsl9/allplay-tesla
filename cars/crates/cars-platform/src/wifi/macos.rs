// SPDX-License-Identifier: GPL-3.0-only

use std::process::Command;

use serde_json::Value;

use super::{CurrentWifi, WifiError, classify, run, run_ok, security_or_error, strip_line_end};

const KEYCHAIN_KIND: &str = "AirPort network password";
const KEYCHAIN_SERVICE: &str = "AirPort";

#[derive(Debug, PartialEq, Eq)]
struct Associated {
    interface: String,
    ssid: String,
    security: Option<String>,
    scanned_security: Option<String>,
}

/// system_profiler is the one place a command-line tool still reads the real SSID on current macOS without
/// Location access: CoreWLAN, ipconfig, scutil and networksetup all redact it.
pub(super) fn current_network() -> Result<CurrentWifi, WifiError> {
    let json = run_ok(
        Command::new("/usr/sbin/system_profiler").args(["SPAirPortDataType", "-json"]),
        "system_profiler",
    )?;
    let associated = parse_system_profiler(&json)?;
    let ipconfig = run_ok(
        Command::new("/usr/sbin/ipconfig").args(["getsummary", &associated.interface]),
        "ipconfig",
    )
    .ok()
    .and_then(|summary| ipconfig_security(&summary));
    let found = associated
        .security
        .as_deref()
        .and_then(classify)
        .or_else(|| ipconfig.as_deref().and_then(classify))
        .or_else(|| associated.scanned_security.as_deref().and_then(classify));
    Ok(CurrentWifi {
        security: security_or_error(&associated.ssid, found)?,
        ssid: associated.ssid,
        interface: Some(associated.interface),
        profile: None,
    })
}

pub(super) fn saved_passphrase(network: &CurrentWifi) -> Result<String, WifiError> {
    let ran = run(
        Command::new("/usr/bin/security").args([
            "find-generic-password",
            "-D",
            KEYCHAIN_KIND,
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            &network.ssid,
            "-w",
        ]),
        "security",
    )?;
    if ran.success {
        return Ok(strip_line_end(&ran.stdout).to_owned());
    }
    Err(keychain_error(&network.ssid, &ran.stderr))
}

fn keychain_error(ssid: &str, stderr: &str) -> WifiError {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("could not be found") {
        WifiError::PassphraseNotFound(ssid.to_owned())
    } else if lower.contains("cancel") || lower.contains("denied") || lower.contains("not allowed") {
        WifiError::PassphraseDenied(ssid.to_owned())
    } else {
        WifiError::Detection(format!(
            "the keychain did not give the password of the Wi-Fi network \"{ssid}\": {stderr}"
        ))
    }
}

fn parse_system_profiler(json: &str) -> Result<Associated, WifiError> {
    let root: Value = serde_json::from_str(json)
        .map_err(|error| WifiError::Detection(format!("system_profiler printed something unexpected: {error}")))?;
    let interfaces = root["SPAirPortDataType"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["spairport_airport_interfaces"].as_array())
        .flatten();
    for interface in interfaces {
        let current = &interface["spairport_current_network_information"];
        let Some(ssid) = current["_name"].as_str().filter(|ssid| !ssid.is_empty()) else {
            continue;
        };
        if ssid.contains("<redacted>") {
            return Err(WifiError::Detection(
                "macOS hid the name of the Wi-Fi network this Mac is on".to_owned(),
            ));
        }
        let security_mode = |network: &Value| network["spairport_security_mode"].as_str().map(str::to_owned);
        let scanned_security = interface["spairport_airport_other_local_wireless_networks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|network| network["_name"].as_str() == Some(ssid))
            .find_map(security_mode);
        return Ok(Associated {
            interface: interface["_name"].as_str().unwrap_or("en0").to_owned(),
            ssid: ssid.to_owned(),
            security: security_mode(current),
            scanned_security,
        });
    }
    Err(WifiError::NotConnected)
}

fn ipconfig_security(summary: &str) -> Option<String> {
    summary.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Security").then(|| value.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILER: &str = r#"{
  "SPAirPortDataType" : [
    {
      "spairport_airport_interfaces" : [
        {
          "_name" : "en0",
          "spairport_current_network_information" : {
            "_name" : "Home: 5G",
            "spairport_network_channel" : "36 (5GHz, 20MHz)",
            "spairport_network_type" : "spairport_network_type_station"
          },
          "spairport_airport_other_local_wireless_networks" : [
            {
              "_name" : "Neighbour",
              "spairport_security_mode" : "spairport_security_mode_wpa2_personal"
            },
            {
              "_name" : "Home: 5G",
              "spairport_security_mode" : "pairport_security_mode_wpa3_transition"
            }
          ],
          "spairport_status_information" : "spairport_status_connected"
        },
        {
          "_name" : "awdl0",
          "spairport_current_network_information" : {
            "spairport_network_type" : "spairport_network_type_station"
          }
        }
      ]
    }
  ]
}"#;

    const IPCONFIG: &str = "<dictionary> {
  InterfaceType : WiFi
  BSSID : <redacted>
  SSID : <redacted>
  Security : FT_SAE
}";

    #[test]
    fn system_profiler_gives_the_associated_network_and_its_scanned_security() {
        assert_eq!(
            parse_system_profiler(PROFILER).unwrap(),
            Associated {
                interface: "en0".to_owned(),
                ssid: "Home: 5G".to_owned(),
                security: None,
                scanned_security: Some("pairport_security_mode_wpa3_transition".to_owned()),
            }
        );
    }

    #[test]
    fn system_profiler_reads_the_current_networks_own_security_mode() {
        let json = PROFILER.replace(
            "\"spairport_network_channel\" : \"36 (5GHz, 20MHz)\",",
            "\"spairport_security_mode\" : \"spairport_security_mode_wpa2_personal\",",
        );
        let associated = parse_system_profiler(&json).unwrap();
        assert_eq!(
            associated.security.as_deref(),
            Some("spairport_security_mode_wpa2_personal")
        );
    }

    #[test]
    fn a_mac_off_wifi_or_with_the_name_hidden_is_reported() {
        let off = r#"{"SPAirPortDataType":[{"spairport_airport_interfaces":[{"_name":"en0",
            "spairport_status_information":"spairport_status_disconnected"}]}]}"#;
        assert!(matches!(parse_system_profiler(off), Err(WifiError::NotConnected)));
        let hidden = PROFILER.replace(
            "\"_name\" : \"Home: 5G\",\n            \"spairport_network_channel\"",
            "\"_name\" : \"<redacted>\",\n            \"spairport_network_channel\"",
        );
        assert!(matches!(parse_system_profiler(&hidden), Err(WifiError::Detection(_))));
        assert!(matches!(
            parse_system_profiler("not json"),
            Err(WifiError::Detection(_))
        ));
    }

    #[test]
    fn ipconfig_names_the_security_even_with_the_ssid_redacted() {
        assert_eq!(ipconfig_security(IPCONFIG).as_deref(), Some("FT_SAE"));
        assert_eq!(ipconfig_security("<dictionary> {\n}"), None);
    }

    #[test]
    fn keychain_failures_say_whether_the_password_is_missing_or_was_refused() {
        let missing = "security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.";
        assert!(matches!(keychain_error("Home", missing), WifiError::PassphraseNotFound(ssid) if ssid == "Home"));
        let canceled = "security: SecKeychainItemCopyContent: User canceled the operation.";
        assert!(matches!(
            keychain_error("Home", canceled),
            WifiError::PassphraseDenied(_)
        ));
        let other = keychain_error("Home", "security: something else");
        assert!(other.to_string().ends_with("something else"));
    }
}
