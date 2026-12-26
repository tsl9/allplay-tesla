// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/bluetooth/IphoneSelection.kt).

use super::PairedDevice;

/// Bluetooth major device class "Phone"; AirPods and iPads report other classes.
const MAJOR_CLASS_PHONE: u32 = 0x02;
const MAJOR_CLASS_MISCELLANEOUS: u32 = 0x00;
const MAJOR_CLASS_UNCATEGORIZED: u32 = 0x1F;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IphoneSelectionError {
    #[error("Bluetooth device {0} is not paired with this computer; pair it, or change bluetooth.iphone_address")]
    NotPaired(String),
    #[error("No paired phone; pair the iPhone in Bluetooth settings, or set bluetooth.iphone_address")]
    NoPairedPhone,
}

/// The name of the phone [`iphone_candidates`] puts first, for the screens: None when none is paired, or the configured
/// one is not.
pub fn paired_iphone_name(paired: &[PairedDevice], configured_address: Option<&str>) -> Option<String> {
    paired_iphone(paired, configured_address).map(|device| device.name.clone())
}

/// That phone's address while Bluetooth has a link to it; None otherwise.
pub fn connected_iphone_address(paired: &[PairedDevice], configured_address: Option<&str>) -> Option<String> {
    paired_iphone(paired, configured_address)
        .filter(|device| device.connected)
        .map(|device| device.address.clone())
}

/// A phone by its major device class, or an iPhone by name when no class was recorded: macOS reports class 0 for an
/// iPhone paired through Continuity rather than in Bluetooth settings.
pub fn is_phone(device: &PairedDevice) -> bool {
    match (device.class_of_device >> 8) & 0x1F {
        MAJOR_CLASS_PHONE => true,
        MAJOR_CLASS_MISCELLANEOUS | MAJOR_CLASS_UNCATEGORIZED => device.name.to_lowercase().contains("iphone"),
        _ => false,
    }
}

fn paired_iphone<'a>(paired: &'a [PairedDevice], configured_address: Option<&str>) -> Option<&'a PairedDevice> {
    match configured_address {
        Some(address) => paired
            .iter()
            .find(|device| device.address.eq_ignore_ascii_case(address)),
        None => phones_in_calling_order(paired).into_iter().next(),
    }
}

fn phones_in_calling_order(paired: &[PairedDevice]) -> Vec<&PairedDevice> {
    let mut phones: Vec<&PairedDevice> = paired.iter().filter(|device| is_phone(device)).collect();
    phones.sort_by_key(|device| !device.connected);
    phones
}

/// The phones a bring-up calls, in turn until one answers: the paired device at `configured_address`, or else every
/// paired phone, those Bluetooth has a link to first. Upstream refused to choose among several phones, but a Mac
/// can keep an old and a new iPhone paired under the same name, and only the one in range answers.
pub fn iphone_candidates(
    paired: &[PairedDevice],
    configured_address: Option<&str>,
) -> Result<Vec<PairedDevice>, IphoneSelectionError> {
    if let Some(address) = configured_address {
        return paired
            .iter()
            .find(|device| device.address.eq_ignore_ascii_case(address))
            .map(|device| vec![device.clone()])
            .ok_or_else(|| IphoneSelectionError::NotPaired(address.to_string()));
    }
    let phones = phones_in_calling_order(paired);
    if phones.is_empty() {
        return Err(IphoneSelectionError::NoPairedPhone);
    }
    Ok(phones.into_iter().cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, address: &str, class_of_device: u32) -> PairedDevice {
        PairedDevice {
            name: name.to_string(),
            address: address.to_string(),
            class_of_device,
            connected: false,
        }
    }

    fn phone() -> PairedDevice {
        device("iPhone", "AA:BB:CC:DD:EE:01", 0x0200)
    }

    fn air_pods() -> PairedDevice {
        device("AirPods", "AA:BB:CC:DD:EE:02", 0x0400)
    }

    fn pixel() -> PairedDevice {
        device("Pixel", "AA:BB:CC:DD:EE:03", 0x020C)
    }

    #[test]
    fn the_paired_iphones_name_is_the_phone_the_bring_up_would_call() {
        assert_eq!(
            paired_iphone_name(&[air_pods(), phone()], None).as_deref(),
            Some("iPhone")
        );
        assert_eq!(
            paired_iphone_name(&[phone(), air_pods()], Some("aa:bb:cc:dd:ee:02")).as_deref(),
            Some("AirPods")
        );
        assert_eq!(paired_iphone_name(&[air_pods()], None), None);
        assert_eq!(paired_iphone_name(&[phone()], Some("AA:BB:CC:DD:EE:09")), None);
        assert_eq!(paired_iphone_name(&[phone(), pixel()], None).as_deref(), Some("iPhone"));
    }

    #[test]
    fn the_iphones_address_is_given_only_while_bluetooth_has_it_connected() {
        let here = PairedDevice {
            connected: true,
            ..phone()
        };
        let connected_air_pods = PairedDevice {
            connected: true,
            ..air_pods()
        };
        assert_eq!(
            connected_iphone_address(&[air_pods(), here.clone()], None).as_deref(),
            Some("AA:BB:CC:DD:EE:01")
        );
        assert_eq!(connected_iphone_address(&[connected_air_pods, phone()], None), None);
        assert_eq!(connected_iphone_address(&[here], Some("AA:BB:CC:DD:EE:09")), None);
    }

    #[test]
    fn configured_address_wins() {
        let chosen = iphone_candidates(&[phone(), air_pods()], Some("aa:bb:cc:dd:ee:02")).unwrap();
        assert_eq!(chosen, vec![air_pods()]);
    }

    #[test]
    fn single_phone_class_device_chosen_without_config() {
        assert_eq!(iphone_candidates(&[air_pods(), phone()], None).unwrap(), vec![phone()]);
    }

    #[test]
    fn several_phones_are_all_called_the_connected_one_first() {
        assert_eq!(
            iphone_candidates(&[phone(), air_pods(), pixel()], None).unwrap(),
            vec![phone(), pixel()]
        );
        let here = PairedDevice {
            connected: true,
            ..pixel()
        };
        assert_eq!(
            iphone_candidates(&[phone(), here.clone()], None).unwrap(),
            vec![here.clone(), phone()]
        );
        assert_eq!(paired_iphone_name(&[phone(), here], None).as_deref(), Some("Pixel"));
    }

    #[test]
    fn two_continuity_iphones_of_the_same_name_are_both_called() {
        let away = device("Jane's iPhone", "AA:BB:CC:DD:EE:02", 0);
        let near = device("Jane's iPhone", "AA:BB:CC:DD:EE:01", 0);
        assert_eq!(
            iphone_candidates(&[away.clone(), air_pods(), near.clone()], None).unwrap(),
            vec![away, near]
        );
    }

    #[test]
    fn configured_address_missing_names_the_setting() {
        let message = iphone_candidates(&[phone()], Some("11:22:33:44:55:66"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            message,
            "Bluetooth device 11:22:33:44:55:66 is not paired with this computer; pair it, or change bluetooth.iphone_address"
        );
    }

    #[test]
    fn no_phone_without_config_throws() {
        let message = iphone_candidates(&[air_pods()], None).unwrap_err().to_string();
        assert_eq!(
            message,
            "No paired phone; pair the iPhone in Bluetooth settings, or set bluetooth.iphone_address"
        );
    }

    #[test]
    fn an_iphone_paired_through_continuity_reports_no_class_and_is_found_by_name() {
        let continuity = device("My iPhone", "AA-BB-CC-DD-EE-01", 0x000000);
        let mac = device("MacBook Pro", "AA-BB-CC-DD-EE-03", 0x000000);
        assert_eq!(
            iphone_candidates(&[air_pods(), mac.clone(), continuity.clone()], None).unwrap(),
            vec![continuity.clone()]
        );
        assert_eq!(
            paired_iphone_name(&[mac.clone(), continuity.clone()], None).as_deref(),
            Some("My iPhone")
        );
        assert!(is_phone(&device("iphone", "AA:BB:CC:DD:EE:04", 0x1F00)));
        assert!(!is_phone(&mac));
        assert!(!is_phone(&device("iPhone speaker", "AA:BB:CC:DD:EE:05", 0x240404)));
    }
}
