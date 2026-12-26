// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Ch341DeviceMatcher.kt).

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UsbDeviceId {
    pub vendor_id: u16,
    pub product_id: u16,
}

pub struct Ch341DeviceMatcher {
    allowed_devices: HashSet<UsbDeviceId>,
}

impl Ch341DeviceMatcher {
    pub fn new(allowed_devices: impl IntoIterator<Item = UsbDeviceId>) -> Self {
        Self {
            allowed_devices: allowed_devices.into_iter().collect(),
        }
    }

    pub fn matches(&self, vendor_id: u16, product_id: u16) -> bool {
        self.allowed_devices.contains(&UsbDeviceId { vendor_id, product_id })
    }
}

#[cfg(test)]
mod tests {
    use super::{Ch341DeviceMatcher, UsbDeviceId};

    #[test]
    fn matches_only_configured_usb_identities() {
        let matcher = Ch341DeviceMatcher::new([UsbDeviceId {
            vendor_id: 0x1a86,
            product_id: 0x5512,
        }]);

        assert!(matcher.matches(0x1a86, 0x5512));
        assert!(!matcher.matches(0x1a86, 0x5513));
        assert!(!matcher.matches(0x1234, 0x5512));
    }
}
