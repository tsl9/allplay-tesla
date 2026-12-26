// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/WirelessHotspotManager.kt).

use cars_core::net::ScopedAddress;
use cars_iap2::Iap2WirelessSecurity;

use crate::SessionError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WirelessHotspotBackend {
    WifiP2p,
    LocalOnlyHotspot,
    ManualHotspot,
    ExistingWifi,
}

impl WirelessHotspotBackend {
    pub fn label(self) -> &'static str {
        match self {
            Self::WifiP2p => "Wi-Fi P2P",
            Self::LocalOnlyHotspot => "LocalOnlyHotspot",
            Self::ManualHotspot => "Manual hotspot",
            Self::ExistingWifi => "Existing Wi-Fi / Same LAN",
        }
    }
}

/// The live Wi-Fi credentials and interface details for a wireless CarPlay network.
#[derive(Clone, PartialEq, Eq)]
pub struct WirelessHotspotInfo {
    pub ssid: String,
    pub passphrase: String,
    pub security: Iap2WirelessSecurity,
    pub channel: u8,
    pub frequency_mhz: Option<u32>,
    pub bssid: Option<String>,
    pub interface_name: Option<String>,
    pub host_address: Option<ScopedAddress>,
    pub band_label: String,
    pub backend: WirelessHotspotBackend,
    /// Addresses on the selected interface that discovery and TCP must both serve.
    pub host_addresses: Vec<ScopedAddress>,
    /// Wi-Fi AP hint for 0x5703; independent of the receiver's AirPlay identity in `bssid`.
    pub access_point_bssid: Option<[u8; 6]>,
}

impl std::fmt::Debug for WirelessHotspotInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "WirelessHotspotInfo(backend={}, ssid='{}', passphrase=<redacted>, security={:?}, channel={}, \
             frequencyMHz={:?}, bssid='{:?}', interfaceName={:?}, hostAddress={:?}, bandLabel='{}')",
            self.backend.label(),
            self.ssid,
            self.security,
            self.channel,
            self.frequency_mhz,
            self.bssid,
            self.interface_name,
            self.host_address,
            self.band_label,
        )
    }
}

/// Prepares a wireless network and owns only the resources acquired by this manager.
pub trait WirelessHotspotManager: Send + Sync {
    /// Creates or attaches to a wireless network and waits up to `timeout_millis` for its live configuration
    /// and interface.
    fn start(&self, timeout_millis: u64) -> Result<WirelessHotspotInfo, SessionError>;

    /// Before publishing, confirms the interface and addresses chosen for this round are still usable.
    fn validate_ready(&self) -> Result<(), SessionError> {
        Ok(())
    }

    /// The authenticated wireless session has rendered CarPlay; creating the network alone is not enough.
    fn on_car_play_confirmed(&self) {}

    /// Counts reported by the system, when available; never contains station identities.
    fn connection_diagnostic_snapshot(&self) -> String {
        "association=not_exposed".to_owned()
    }

    fn close(&self);
}

pub fn wifi_frequency_mhz_to_channel(frequency_mhz: u32) -> Option<u8> {
    let channel = match frequency_mhz {
        2412..=2472 if (frequency_mhz - 2407).is_multiple_of(5) => (frequency_mhz - 2407) / 5,
        2484 => 14,
        5160..=5895 if (frequency_mhz - 5000).is_multiple_of(5) => (frequency_mhz - 5000) / 5,
        5955..=7115 if (frequency_mhz - 5950).is_multiple_of(5) => (frequency_mhz - 5950) / 5,
        _ => return None,
    };
    u8::try_from(channel).ok()
}

pub fn wifi_channel_to_frequency_mhz(channel: u8, band: Option<i32>) -> Option<u32> {
    let channel = u32::from(channel);
    match band {
        _ if channel == 0 => None,
        Some(1) if (1..=13).contains(&channel) => Some(2407 + channel * 5),
        Some(1) if channel == 14 => Some(2484),
        Some(2) if (32..=177).contains(&channel) => Some(5000 + channel * 5),
        Some(4) if (1..=233).contains(&channel) => Some(5950 + channel * 5),
        _ => None,
    }
}

pub fn wifi_band_label(band: Option<i32>) -> Option<&'static str> {
    match band? {
        1 => Some("2.4 GHz"),
        2 => Some("5 GHz"),
        3 => Some("2.4 / 5 GHz (auto)"),
        4 => Some("6 GHz"),
        _ => None,
    }
}

pub fn legacy_hotspot_band_to_soft_ap_band(band: Option<i32>) -> Option<i32> {
    match band? {
        0 => Some(1),
        1 => Some(2),
        -1 => Some(3),
        _ => None,
    }
}

pub fn observed_manual_hotspot_channel(
    ap_channel: u8,
    connection_frequency_mhz: Option<u32>,
    scan_frequency_mhz: Option<u32>,
    ap_frequency_mhz: Option<u32>,
) -> u8 {
    if ap_channel > 0 {
        return ap_channel;
    }
    [connection_frequency_mhz, scan_frequency_mhz, ap_frequency_mhz]
        .into_iter()
        .flatten()
        .find_map(wifi_frequency_mhz_to_channel)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_wifi_p2p_frequency_to_iap2_channel() {
        assert_eq!(wifi_frequency_mhz_to_channel(2412), Some(1));
        assert_eq!(wifi_frequency_mhz_to_channel(2437), Some(6));
        assert_eq!(wifi_frequency_mhz_to_channel(2484), Some(14));
        assert_eq!(wifi_frequency_mhz_to_channel(5180), Some(36));
        assert_eq!(wifi_frequency_mhz_to_channel(5745), Some(149));
        assert_eq!(wifi_frequency_mhz_to_channel(5885), Some(177));
        assert_eq!(wifi_frequency_mhz_to_channel(5955), Some(1));
    }

    #[test]
    fn rejects_unsupported_or_invalid_frequencies() {
        assert_eq!(wifi_frequency_mhz_to_channel(0), None);
        assert_eq!(wifi_frequency_mhz_to_channel(2413), None);
        assert_eq!(wifi_frequency_mhz_to_channel(6001), None);
    }

    #[test]
    fn converts_known_channel_and_band_to_frequency() {
        assert_eq!(wifi_channel_to_frequency_mhz(1, Some(1)), Some(2412));
        assert_eq!(wifi_channel_to_frequency_mhz(36, Some(2)), Some(5180));
        assert_eq!(wifi_channel_to_frequency_mhz(1, Some(4)), Some(5955));
        assert_eq!(wifi_channel_to_frequency_mhz(1, Some(3)), None);
        assert_eq!(wifi_channel_to_frequency_mhz(0, Some(2)), None);
        assert_eq!(wifi_channel_to_frequency_mhz(36, None), None);
    }

    #[test]
    fn legacy_hotspot_band_uses_its_own_constants() {
        assert_eq!(
            wifi_channel_to_frequency_mhz(1, legacy_hotspot_band_to_soft_ap_band(Some(0))),
            Some(2412)
        );
        assert_eq!(
            wifi_channel_to_frequency_mhz(149, legacy_hotspot_band_to_soft_ap_band(Some(1))),
            Some(5745)
        );
        assert_eq!(
            wifi_channel_to_frequency_mhz(1, legacy_hotspot_band_to_soft_ap_band(Some(-1))),
            None
        );
        assert_eq!(wifi_band_label(Some(3)), Some("2.4 / 5 GHz (auto)"));
        assert_eq!(wifi_band_label(Some(4)), Some("6 GHz"));
        assert_eq!(legacy_hotspot_band_to_soft_ap_band(None), None);
    }

    #[test]
    fn does_not_report_desired_channel_when_android_does_not_expose_one() {
        assert_eq!(observed_manual_hotspot_channel(0, None, None, None), 0);
    }

    #[test]
    fn reports_only_an_observed_active_channel() {
        assert_eq!(observed_manual_hotspot_channel(36, None, None, None), 36);
        assert_eq!(observed_manual_hotspot_channel(0, Some(5220), None, None), 44);
    }
}
