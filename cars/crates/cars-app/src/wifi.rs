// SPDX-License-Identifier: GPL-3.0-only

use std::fmt;
use std::io::{self, Write};
use std::path::Path;

use cars_platform::wifi::{self as platform, CurrentWifi, WifiError};
use cars_session::SessionConfig;

use crate::config::{Choice, Config, Transport, WifiSecurity, valid_passphrase};

const PASSWORD_STORE: &str = if cfg!(target_os = "macos") {
    "the System keychain"
} else if cfg!(windows) {
    "the saved Wi-Fi profile"
} else {
    "NetworkManager"
};

/// The network this computer is on, taken while wifi.ssid is blank, with the password the system saved for it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DetectedWifi {
    ssid: String,
    passphrase: String,
    security: WifiSecurity,
}

impl fmt::Debug for DetectedWifi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DetectedWifi")
            .field("ssid", &self.ssid)
            .field("passphrase", &"<redacted>")
            .field("security", &self.security)
            .finish()
    }
}

impl DetectedWifi {
    /// None when the settings name a network or wireless is not wanted, and in auto when nothing was found; an
    /// error only when the transport is wireless and nothing could be found.
    pub(crate) fn find(config: &Config, config_path: &Path) -> anyhow::Result<Option<Self>> {
        if config.wifi.ssid.is_some() || config.transport == Transport::Wired {
            return Ok(None);
        }
        let fallback = format!(
            "set ssid and passphrase under [wifi] in {} to choose the network yourself",
            config_path.display()
        );
        match Self::detect(
            &config.wifi.passphrase,
            platform::current_network,
            platform::saved_passphrase,
        ) {
            Ok(found) => Ok(Some(found)),
            Err(error) if config.transport == Transport::Wireless => {
                anyhow::bail!("the Wi-Fi network for wireless CarPlay could not be found: {error}; {fallback}")
            }
            Err(error @ (WifiError::NotConnected | WifiError::Unsupported)) => {
                tracing::info!("{error}, so only wired CarPlay ({fallback})");
                Ok(None)
            }
            Err(error) => {
                tracing::warn!("{error}, so only wired CarPlay ({fallback})");
                Ok(None)
            }
        }
    }

    fn detect(
        configured_passphrase: &str,
        current: impl FnOnce() -> Result<CurrentWifi, WifiError>,
        saved: impl FnOnce(&CurrentWifi) -> Result<String, WifiError>,
    ) -> Result<Self, WifiError> {
        let network = current()?;
        let security = from_platform(network.security);
        tracing::info!(
            "wireless CarPlay uses the Wi-Fi network this computer is on: \"{}\" ({})",
            network.ssid,
            security.key()
        );
        let passphrase = if security == WifiSecurity::Open {
            String::new()
        } else if !configured_passphrase.is_empty() {
            configured_passphrase.to_owned()
        } else {
            tracing::info!(
                "reading the password of \"{}\" from {PASSWORD_STORE}; allow it if the system asks",
                network.ssid
            );
            saved(&network)?
        };
        if security != WifiSecurity::Open && !valid_passphrase(&passphrase) {
            return Err(WifiError::Detection(format!(
                "the saved password of \"{}\" is not a WPA password of 8 to 63 characters",
                network.ssid
            )));
        }
        Ok(Self {
            ssid: network.ssid,
            passphrase,
            security,
        })
    }

    pub(crate) fn fill(&self, session: &mut SessionConfig, config: &Config) {
        if session.wifi.is_none() {
            session.wifi = Some(cars_session::WifiConfig {
                ssid: self.ssid.clone(),
                passphrase: self.passphrase.clone(),
                security: self.security.to_iap2(),
                interface: config.wifi.interface.clone(),
            });
        }
    }
}

fn from_platform(security: platform::WifiSecurity) -> WifiSecurity {
    match security {
        platform::WifiSecurity::Open => WifiSecurity::Open,
        platform::WifiSecurity::Wpa2 => WifiSecurity::Wpa2,
        platform::WifiSecurity::Wpa3Transition => WifiSecurity::Wpa3Transition,
    }
}

/// `cars wifi`: the network a blank wifi.ssid stands for, never its password.
pub(crate) fn print_current(
    out: &mut dyn Write,
    current: impl FnOnce() -> Result<CurrentWifi, WifiError>,
) -> io::Result<()> {
    match current() {
        Ok(network) => {
            writeln!(out, "Wi-Fi network: {}", network.ssid)?;
            writeln!(out, "security: {}", from_platform(network.security).key())?;
            if let Some(interface) = &network.interface {
                writeln!(out, "interface: {interface}")?;
            }
            if network.security != platform::WifiSecurity::Open {
                writeln!(out, "password: read from {PASSWORD_STORE} when cars starts")?;
            }
            Ok(())
        }
        Err(error) => writeln!(out, "Wi-Fi network: not found ({error})"),
    }
}

#[cfg(test)]
mod tests {
    use cars_iap2::control::wireless::Iap2WirelessSecurity;

    use super::*;
    use crate::app::session_config;
    use crate::stores::{self, tests::TempDir};

    const PASSWORD: &str = "correct-horse";

    fn home(security: platform::WifiSecurity) -> CurrentWifi {
        CurrentWifi {
            ssid: "Home".to_owned(),
            security,
            interface: Some("en0".to_owned()),
            profile: None,
        }
    }

    fn found(security: platform::WifiSecurity) -> impl FnOnce() -> Result<CurrentWifi, WifiError> {
        move || Ok(home(security))
    }

    fn saved_password(_: &CurrentWifi) -> Result<String, WifiError> {
        Ok(PASSWORD.to_owned())
    }

    fn never_asked(_: &CurrentWifi) -> Result<String, WifiError> {
        panic!("the password store must not be asked")
    }

    #[test]
    fn the_current_network_comes_with_its_saved_password() {
        let detected = DetectedWifi::detect("", found(platform::WifiSecurity::Wpa3Transition), saved_password).unwrap();
        assert_eq!(
            detected,
            DetectedWifi {
                ssid: "Home".to_owned(),
                passphrase: PASSWORD.to_owned(),
                security: WifiSecurity::Wpa3Transition,
            }
        );
        assert!(!format!("{detected:?}").contains(PASSWORD));
    }

    #[test]
    fn an_open_network_or_a_configured_password_never_asks_the_password_store() {
        let open = DetectedWifi::detect("", found(platform::WifiSecurity::Open), never_asked).unwrap();
        assert_eq!(open.passphrase, "");
        let configured = DetectedWifi::detect("typed-in-config", found(platform::WifiSecurity::Wpa2), never_asked);
        assert_eq!(configured.unwrap().passphrase, "typed-in-config");
    }

    #[test]
    fn a_refused_or_unusable_password_is_an_error_that_never_shows_it() {
        let denied = DetectedWifi::detect("", found(platform::WifiSecurity::Wpa2), |network| {
            Err(WifiError::PassphraseDenied(network.ssid.clone()))
        });
        assert!(matches!(denied, Err(WifiError::PassphraseDenied(ssid)) if ssid == "Home"));
        let short = DetectedWifi::detect("", found(platform::WifiSecurity::Wpa2), |_| Ok("short".to_owned()));
        let message = short.unwrap_err().to_string();
        assert!(message.contains("\"Home\"") && !message.contains("short"), "{message}");
        let off = DetectedWifi::detect("", || Err(WifiError::NotConnected), never_asked);
        assert!(matches!(off, Err(WifiError::NotConnected)));
    }

    fn bring_up(config: &Config) -> SessionConfig {
        let dir = TempDir::new();
        session_config(
            config,
            stores::load_identity(dir.path()).unwrap(),
            stores::load_pairings(dir.path()).unwrap(),
        )
    }

    #[test]
    fn a_found_network_fills_only_a_bring_up_without_one() {
        let detected = DetectedWifi::detect("", found(platform::WifiSecurity::Wpa2), saved_password).unwrap();
        let mut config = Config::default();
        config.wifi.interface = Some("en7".to_owned());
        let mut session = bring_up(&config);
        detected.fill(&mut session, &config);
        let wifi = session.wifi.clone().unwrap();
        assert_eq!(
            (
                wifi.ssid.as_str(),
                wifi.passphrase.as_str(),
                wifi.security,
                wifi.interface.as_deref()
            ),
            ("Home", PASSWORD, Iap2WirelessSecurity::WpaWpa2, Some("en7"))
        );

        config.wifi.ssid = Some("Configured".to_owned());
        config.wifi.passphrase = "configured-pass".to_owned();
        let mut configured = bring_up(&config);
        detected.fill(&mut configured, &config);
        assert_eq!(configured.wifi.unwrap().ssid, "Configured");
    }

    #[test]
    fn settings_that_name_a_network_or_go_wired_skip_detection() {
        let path = Path::new("config.toml");
        let wired = Config {
            transport: Transport::Wired,
            ..Config::default()
        };
        assert_eq!(DetectedWifi::find(&wired, path).unwrap(), None);
        let mut named = Config::default();
        named.wifi.ssid = Some("Configured".to_owned());
        assert_eq!(DetectedWifi::find(&named, path).unwrap(), None);
    }

    #[test]
    fn cars_wifi_prints_the_network_but_never_a_password() {
        let mut out = Vec::new();
        print_current(&mut out, found(platform::WifiSecurity::Wpa3Transition)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            format!(
                "Wi-Fi network: Home\nsecurity: wpa3-transition\ninterface: en0\npassword: read from {PASSWORD_STORE} when cars starts\n"
            )
        );
        let mut out = Vec::new();
        print_current(&mut out, || Err(WifiError::NotConnected)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Wi-Fi network: not found (this computer is not connected to a Wi-Fi network)\n"
        );
    }
}
