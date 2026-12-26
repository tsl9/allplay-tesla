// SPDX-License-Identifier: GPL-3.0-only

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos;
#[cfg_attr(not(windows), allow(dead_code))]
mod windows;

use std::fmt;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiSecurity {
    Open,
    Wpa2,
    Wpa3Transition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentWifi {
    pub ssid: String,
    pub security: WifiSecurity,
    pub interface: Option<String>,
    /// The saved profile the system joined it with, where the passphrase lives: a NetworkManager connection UUID
    /// on Linux, a WLAN profile name on Windows.
    pub profile: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum WifiError {
    #[error("this computer is not connected to a Wi-Fi network")]
    NotConnected,
    #[error("the Wi-Fi network \"{ssid}\" uses {security}, which wireless CarPlay cannot hand to the iPhone")]
    UnsupportedSecurity { ssid: String, security: String },
    #[error("{0}")]
    Detection(String),
    #[error("no saved password was found for the Wi-Fi network \"{0}\"")]
    PassphraseNotFound(String),
    #[error("reading the saved password of the Wi-Fi network \"{0}\" was denied")]
    PassphraseDenied(String),
    #[error("finding the current Wi-Fi network is not supported on this system")]
    Unsupported,
}

pub fn current_network() -> Result<CurrentWifi, WifiError> {
    platform::current_network()
}

/// The passphrase the system saved for `network`. On macOS this asks the System keychain, which shows the user an
/// authorization dialog.
pub fn saved_passphrase(network: &CurrentWifi) -> Result<String, WifiError> {
    platform::saved_passphrase(network)
}

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use super::{CurrentWifi, WifiError};

    pub(super) fn current_network() -> Result<CurrentWifi, WifiError> {
        Err(WifiError::Unsupported)
    }

    pub(super) fn saved_passphrase(_network: &CurrentWifi) -> Result<String, WifiError> {
        Err(WifiError::Unsupported)
    }
}

impl fmt::Display for WifiSecurity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Open => "open",
            Self::Wpa2 => "WPA2",
            Self::Wpa3Transition => "WPA3",
        })
    }
}

/// Reads the security names macOS, NetworkManager and Windows print. WPA3-only networks map to the transition mode,
/// which the iPhone joins with SAE as well.
fn classify(text: &str) -> Option<Result<WifiSecurity, String>> {
    let name = text.trim().to_ascii_lowercase().replace('-', "_");
    let has = |part: &str| name.contains(part);
    if has("enterprise") || has("eap") || has("8021x") || has("802.1x") {
        Some(Err("WPA Enterprise (802.1X)".to_owned()))
    } else if has("wep") {
        Some(Err("WEP".to_owned()))
    } else if has("owe") {
        Some(Ok(WifiSecurity::Open))
    } else if has("sae") || has("wpa3") {
        Some(Ok(WifiSecurity::Wpa3Transition))
    } else if has("psk") || has("wpa") || has("personal") {
        Some(Ok(WifiSecurity::Wpa2))
    } else if has("none") || has("open") {
        Some(Ok(WifiSecurity::Open))
    } else {
        None
    }
}

fn security_or_error(ssid: &str, found: Option<Result<WifiSecurity, String>>) -> Result<WifiSecurity, WifiError> {
    match found {
        Some(Ok(security)) => Ok(security),
        Some(Err(security)) => Err(WifiError::UnsupportedSecurity {
            ssid: ssid.to_owned(),
            security,
        }),
        None => Ok(WifiSecurity::Wpa2),
    }
}

struct Ran {
    success: bool,
    stdout: String,
    stderr: String,
}

fn run(command: &mut Command, tool: &str) -> Result<Ran, WifiError> {
    let output = command
        .output()
        .map_err(|error| WifiError::Detection(format!("{tool} could not be started: {error}")))?;
    Ok(Ran {
        success: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

fn run_ok(command: &mut Command, tool: &str) -> Result<String, WifiError> {
    let ran = run(command, tool)?;
    if ran.success {
        Ok(ran.stdout)
    } else {
        Err(WifiError::Detection(format!("{tool} failed: {}", ran.stderr)))
    }
}

fn strip_line_end(text: &str) -> &str {
    text.strip_suffix('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_names_from_every_system_map_to_the_three_carplay_offers() {
        let cases = [
            ("spairport_security_mode_wpa2_personal", WifiSecurity::Wpa2),
            ("pairport_security_mode_wpa3_transition", WifiSecurity::Wpa3Transition),
            ("spairport_security_mode_wpa3_personal", WifiSecurity::Wpa3Transition),
            ("spairport_security_mode_none", WifiSecurity::Open),
            ("FT_SAE", WifiSecurity::Wpa3Transition),
            ("WPA2_PSK", WifiSecurity::Wpa2),
            ("wpa-psk", WifiSecurity::Wpa2),
            ("sae", WifiSecurity::Wpa3Transition),
            ("owe", WifiSecurity::Open),
            ("WPA2-Personal", WifiSecurity::Wpa2),
            ("WPA3-Personal", WifiSecurity::Wpa3Transition),
            ("Open", WifiSecurity::Open),
        ];
        for (name, security) in cases {
            assert_eq!(classify(name), Some(Ok(security)), "{name}");
        }
        for name in [
            "WPA2-Enterprise",
            "wpa-eap",
            "spairport_security_mode_wpa2_enterprise",
            "WEP",
        ] {
            assert!(matches!(classify(name), Some(Err(_))), "{name}");
        }
        assert_eq!(classify("something new"), None);
    }

    #[test]
    fn an_unknown_security_falls_back_to_wpa2_and_an_unsupported_one_names_the_network() {
        assert_eq!(security_or_error("Home", None).unwrap(), WifiSecurity::Wpa2);
        let error = security_or_error("Office", classify("WPA2-Enterprise")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the Wi-Fi network \"Office\" uses WPA Enterprise (802.1X), which wireless CarPlay cannot hand to the iPhone"
        );
    }

    #[test]
    fn only_one_line_ending_comes_off_a_passphrase() {
        assert_eq!(strip_line_end("pass word \n"), "pass word ");
        assert_eq!(strip_line_end("secret\r\n"), "secret");
        assert_eq!(strip_line_end("secret"), "secret");
    }
}
