// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

#[cfg(all(windows, feature = "usb-libusb"))]
pub mod libusb_host;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod nusb_host;
