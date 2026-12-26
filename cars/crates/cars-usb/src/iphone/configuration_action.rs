// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/orchestration/WiredConfigurationAction.kt, com/shilapi/xcertplay/orchestration/WiredSessionMemory.kt).

use parking_lot::Mutex;

/// What to do with the configurations a wired iPhone offers.
///
/// iOS 17 and later offer USBMUX and NCM outside CarPlay mode too, without the Apple Ethernet
/// interface. On such a configuration iAP2 and StartSession succeed but the iPhone never opens
/// AirPlay; after one CarPlay mode request it re-enumerates in CarPlay mode and works. So a
/// configuration without Apple Ethernet is used only after the mode request was tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WiredConfigurationAction {
    Use,
    UseWithoutAppleEthernet,
    RequestTransition,
    Reject,
}

impl WiredConfigurationAction {
    pub fn diagnostic(self) -> &'static str {
        match self {
            WiredConfigurationAction::Use => "reuse-descriptors",
            WiredConfigurationAction::UseWithoutAppleEthernet => "reuse-without-apple-ethernet",
            WiredConfigurationAction::RequestTransition => "request-transition",
            WiredConfigurationAction::Reject => "reject-missing-configuration",
        }
    }

    /// `found` is a configuration with USBMUX and NCM, and `car_play_mode` says that it also has
    /// Apple Ethernet. A rejected request falls back to `found` (see `fallback_after_rejection`).
    pub fn choose(
        found: bool,
        car_play_mode: bool,
        transitions_tried: u32,
        maximum_transitions: u32,
        session_already_started: bool,
    ) -> WiredConfigurationAction {
        if found && car_play_mode && session_already_started && transitions_tried == 0 {
            // The mode a session we ended ourselves left behind takes no new session (WiredSessionMemory).
            WiredConfigurationAction::RequestTransition
        } else if found && car_play_mode {
            WiredConfigurationAction::Use
        } else if found && transitions_tried > 0 {
            WiredConfigurationAction::UseWithoutAppleEthernet
        } else if transitions_tried < maximum_transitions {
            WiredConfigurationAction::RequestTransition
        } else {
            WiredConfigurationAction::Reject
        }
    }

    /// An iPhone that rejects the mode request (iOS 12 and 15 do, and so does a locked one) is
    /// still tried on the configuration it offered.
    pub fn fallback_after_rejection(found: bool, car_play_mode: bool, session_already_started: bool) -> bool {
        found && (!car_play_mode || session_already_started)
    }
}

/// The USB enumeration (device key) of the iPhone on which we last started a wired CarPlay session.
///
/// After we end that session ourselves, the iPhone stays in CarPlay mode on the same enumeration.
/// A new session there passes iAP2 and StartSession, but the iPhone opens no AirPlay connection
/// until it resets USB 30 to 150 s later; a fresh CarPlay mode request instead connects within
/// seconds. The key changes whenever the iPhone re-enumerates, so a match means it is still in
/// that session's mode.
#[derive(Debug, Default)]
pub struct WiredSessionMemory {
    started_on: Mutex<Option<String>>,
}

impl WiredSessionMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn started(&self, device_name: &str) {
        *self.started_on.lock() = Some(device_name.to_string());
    }

    pub fn started_on(&self, device_name: &str) -> bool {
        self.started_on.lock().as_deref() == Some(device_name)
    }

    pub fn clear(&self) {
        *self.started_on.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choose(found: bool, car_play_mode: bool, tried: u32) -> WiredConfigurationAction {
        WiredConfigurationAction::choose(found, car_play_mode, tried, 2, false)
    }

    #[test]
    fn car_play_mode_is_used_as_it_is() {
        assert_eq!(WiredConfigurationAction::Use, choose(true, true, 0));
        assert_eq!(WiredConfigurationAction::Use, choose(true, true, 1));
    }

    #[test]
    fn usbmux_and_ncm_without_apple_ethernet_ask_for_car_play_mode_first() {
        assert_eq!(WiredConfigurationAction::RequestTransition, choose(true, false, 0));
        assert!(WiredConfigurationAction::fallback_after_rejection(true, false, false));
    }

    #[test]
    fn usbmux_and_ncm_without_apple_ethernet_are_used_after_the_mode_request() {
        assert_eq!(
            WiredConfigurationAction::UseWithoutAppleEthernet,
            choose(true, false, 1)
        );
    }

    #[test]
    fn no_usable_configuration_requests_the_transition_until_the_limit() {
        assert_eq!(WiredConfigurationAction::RequestTransition, choose(false, false, 0));
        assert_eq!(WiredConfigurationAction::RequestTransition, choose(false, false, 1));
        assert_eq!(WiredConfigurationAction::Reject, choose(false, false, 2));
        assert!(!WiredConfigurationAction::fallback_after_rejection(false, false, false));
    }

    #[test]
    fn diagnostic_names_keep_the_existing_report_wording() {
        assert_eq!("reuse-descriptors", WiredConfigurationAction::Use.diagnostic());
        assert_eq!(
            "request-transition",
            WiredConfigurationAction::RequestTransition.diagnostic()
        );
        assert_eq!(
            "reject-missing-configuration",
            WiredConfigurationAction::Reject.diagnostic()
        );
    }

    #[test]
    fn the_mode_a_session_we_ended_left_behind_is_requested_again_once() {
        assert_eq!(
            WiredConfigurationAction::RequestTransition,
            WiredConfigurationAction::choose(true, true, 0, 2, true)
        );
        assert_eq!(
            WiredConfigurationAction::Use,
            WiredConfigurationAction::choose(true, true, 1, 2, true)
        );
        assert!(WiredConfigurationAction::fallback_after_rejection(true, true, true));
        assert!(!WiredConfigurationAction::fallback_after_rejection(true, true, false));
    }

    #[test]
    fn the_memory_matches_only_the_same_enumeration() {
        let memory = WiredSessionMemory::new();
        assert!(!memory.started_on("/dev/bus/usb/001/005"));
        memory.started("/dev/bus/usb/001/005");
        assert!(memory.started_on("/dev/bus/usb/001/005"));
        assert!(!memory.started_on("/dev/bus/usb/001/006"));
        memory.clear();
        assert!(!memory.started_on("/dev/bus/usb/001/005"));
    }
}
