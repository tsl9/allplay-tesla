// SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::process::Command;

use super::{CurrentWifi, WifiError, classify, run, run_ok, security_or_error};

pub(super) fn current_network() -> Result<CurrentWifi, WifiError> {
    let interfaces = run_ok(Command::new("netsh").args(["wlan", "show", "interfaces"]), "netsh")?;
    connected_interface(&interfaces)
}

pub(super) fn saved_passphrase(network: &CurrentWifi) -> Result<String, WifiError> {
    let profile = network.profile.as_deref().unwrap_or(&network.ssid);
    let mut command = Command::new("netsh");
    command.args(["wlan", "show", "profile"]);
    name_argument(&mut command, profile);
    command.arg("key=clear");
    let ran = run(&mut command, "netsh")?;
    if !ran.success {
        return Err(if ran.stdout.to_ascii_lowercase().contains("not found") {
            WifiError::PassphraseNotFound(network.ssid.clone())
        } else {
            WifiError::Detection(format!(
                "netsh could not read the Wi-Fi profile \"{profile}\": {}",
                ran.stderr
            ))
        });
    }
    profile_key(&ran.stdout).ok_or_else(|| WifiError::PassphraseNotFound(network.ssid.clone()))
}

/// netsh reads name="My Network" itself; the standard library's quoting would hand it backslash-escaped quotes.
#[cfg(windows)]
fn name_argument(command: &mut Command, profile: &str) {
    use std::os::windows::process::CommandExt;
    command.raw_arg(format!("name=\"{profile}\""));
}

#[cfg(not(windows))]
fn name_argument(command: &mut Command, profile: &str) {
    command.arg(format!("name={profile}"));
}

fn blocks(text: &str) -> Vec<HashMap<String, String>> {
    let mut blocks: Vec<HashMap<String, String>> = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key == "Name" || blocks.is_empty() {
            blocks.push(HashMap::new());
        }
        if let Some(block) = blocks.last_mut() {
            block.entry(key.to_owned()).or_insert_with(|| value.to_owned());
        }
    }
    blocks
}

fn connected_interface(text: &str) -> Result<CurrentWifi, WifiError> {
    let block = blocks(text)
        .into_iter()
        .find(|block| {
            block
                .get("State")
                .is_some_and(|state| state.eq_ignore_ascii_case("connected"))
                && block.get("SSID").is_some_and(|ssid| !ssid.is_empty())
        })
        .ok_or(WifiError::NotConnected)?;
    let ssid = block.get("SSID").cloned().unwrap_or_default();
    let security = security_or_error(&ssid, block.get("Authentication").and_then(|auth| classify(auth)))?;
    Ok(CurrentWifi {
        security,
        interface: block.get("Name").cloned(),
        profile: block.get("Profile").cloned().filter(|profile| !profile.is_empty()),
        ssid,
    })
}

fn profile_key(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Key Content").then(|| value.trim_start().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wifi::WifiSecurity;

    const INTERFACES: &str = "
There are 2 interfaces on the system:

    Name                   : Wi-Fi 2
    Description            : USB Wireless Adapter
    GUID                   : 11111111-2222-3333-4444-555555555555
    Physical address       : 00:11:22:33:44:55
    State                  : disconnected
    Radio status           : Hardware On
                             Software On

    Name                   : Wi-Fi
    Description            : Intel(R) Wi-Fi 6 AX201 160MHz
    GUID                   : 66666666-7777-8888-9999-000000000000
    Physical address       : aa:bb:cc:dd:ee:ff
    Interface type         : Primary
    State                  : connected
    SSID                   : Home: 5G
    AP BSSID               : 12:34:56:78:9a:bc
    Band                   : 5 GHz
    Channel                : 36
    Network type           : Infrastructure
    Radio type             : 802.11ax
    Authentication         : WPA3-Personal
    Cipher                 : CCMP
    Connection mode        : Auto Connect
    Receive rate (Mbps)    : 1201
    Transmit rate (Mbps)   : 1201
    Signal                 : 99%
    Profile                : Home 5G profile

    Hosted network status  : Not available
";

    const PROFILE: &str = "
Profile Home 5G profile on interface Wi-Fi:
=======================================================================

Applied: All User Profile

Profile information
-------------------
    Version                : 1
    Type                   : Wireless LAN
    Name                   : Home 5G profile

Security settings
-----------------
    Authentication         : WPA3-Personal
    Cipher                 : CCMP
    Security key           : Present
    Key Content            : pass: word\u{20}
";

    #[test]
    fn the_connected_interface_gives_ssid_security_and_profile() {
        assert_eq!(
            connected_interface(INTERFACES).unwrap(),
            CurrentWifi {
                ssid: "Home: 5G".to_owned(),
                security: WifiSecurity::Wpa3Transition,
                interface: Some("Wi-Fi".to_owned()),
                profile: Some("Home 5G profile".to_owned()),
            }
        );
    }

    #[test]
    fn no_connected_interface_is_not_connected() {
        let disconnected = INTERFACES.replace("State                  : connected", "State : disconnected");
        assert!(matches!(
            connected_interface(&disconnected),
            Err(WifiError::NotConnected)
        ));
        assert!(matches!(
            connected_interface("There is no wireless interface on the system."),
            Err(WifiError::NotConnected)
        ));
    }

    #[test]
    fn enterprise_networks_are_refused_by_name() {
        let enterprise = INTERFACES.replace("WPA3-Personal", "WPA2-Enterprise");
        assert!(matches!(
            connected_interface(&enterprise),
            Err(WifiError::UnsupportedSecurity { ssid, .. }) if ssid == "Home: 5G"
        ));
    }

    #[test]
    fn the_profile_gives_its_key_content_as_saved() {
        assert_eq!(profile_key(PROFILE).as_deref(), Some("pass: word "));
        let without = PROFILE.replace("    Key Content            : pass: word \n", "");
        assert_eq!(profile_key(&without), None);
    }
}
