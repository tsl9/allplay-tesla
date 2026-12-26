// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/platform/Bluetooth.kt, io/github/numberonebot/chairplay/platform/PcNetwork.kt).

pub mod bluetooth;
#[cfg(target_os = "macos")]
pub mod macos_ncm;
pub mod mdns;
pub mod network;
pub mod usb;
pub mod wifi;

use std::net::IpAddr;
use std::sync::Arc;

use cars_core::Closeable;

pub use bluetooth::{Bluetooth, PairedDevice, PairingObserver, PairingPrompt, RfcommLink};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdnsService {
    pub service_type: String,
    pub instance_name: String,
    pub port: u16,
    pub txt: Vec<(String, String)>,
    pub addresses: Vec<IpAddr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MdnsEvent {
    Resolved {
        name: String,
        addresses: Vec<IpAddr>,
        port: u16,
    },
    Removed {
        name: String,
    },
}

pub trait Mdns: Send + Sync {
    fn advertise(&self, service: &MdnsService) -> std::io::Result<Box<dyn Closeable>>;
    fn browse(
        &self,
        service_type: &str,
        on_event: Arc<dyn Fn(MdnsEvent) + Send + Sync>,
    ) -> std::io::Result<Box<dyn Closeable>>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NicSnapshot {
    pub name: String,
    pub display_name: String,
    pub addresses: Vec<IpAddr>,
    pub mac: Option<[u8; 6]>,
    pub index: u32,
    pub up: bool,
    pub is_p2p: bool,
}

pub trait PcNetwork: Send + Sync {
    fn interfaces(&self) -> std::io::Result<Vec<NicSnapshot>>;
}

#[cfg(target_os = "linux")]
pub fn bluetooth() -> std::io::Result<Arc<dyn Bluetooth>> {
    bluetooth::linux::open()
}

#[cfg(windows)]
pub fn bluetooth() -> std::io::Result<Arc<dyn Bluetooth>> {
    bluetooth::windows::open()
}

#[cfg(target_os = "macos")]
pub fn bluetooth() -> std::io::Result<Arc<dyn Bluetooth>> {
    bluetooth::macos::open()
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub fn bluetooth() -> std::io::Result<Arc<dyn Bluetooth>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no Bluetooth backend for this system",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn usb_host() -> Result<Arc<dyn cars_usb::UsbHost>, cars_usb::UsbError> {
    usb::nusb_host::open()
}

#[cfg(all(windows, feature = "usb-libusb"))]
pub fn usb_host() -> Result<Arc<dyn cars_usb::UsbHost>, cars_usb::UsbError> {
    usb::libusb_host::open()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", all(windows, feature = "usb-libusb"))))]
pub fn usb_host() -> Result<Arc<dyn cars_usb::UsbHost>, cars_usb::UsbError> {
    Err(cars_usb::UsbError::Unsupported("no USB backend for this system".into()))
}

pub fn mdns() -> std::io::Result<Arc<dyn Mdns>> {
    mdns::open()
}

pub fn pc_network() -> Arc<dyn PcNetwork> {
    network::open()
}

#[cfg(target_os = "macos")]
pub fn system_ncm_lookup() -> Option<Arc<dyn cars_usb::SystemNcmLookup>> {
    Some(macos_ncm::open())
}

#[cfg(not(target_os = "macos"))]
pub fn system_ncm_lookup() -> Option<Arc<dyn cars_usb::SystemNcmLookup>> {
    None
}
