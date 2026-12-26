// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/platform/Bluetooth.kt).

pub mod duplex;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod select;
#[cfg(windows)]
pub mod windows;

use std::sync::Arc;

/// What the user has to do on the phone while the PC pairs with it over Bluetooth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PairingPrompt {
    /// The pairing request is on its way; a locked phone does not show it.
    Unlock,
    /// Numeric comparison: the PC has confirmed this code; the phone shows the same one and asks to pair.
    ConfirmCode(u32),
    /// Passkey entry: the phone asks for this code.
    EnterPasskey(u32),
}

/// Told each prompt of a pairing that a connect starts, on the thread that drives the pairing.
pub type PairingObserver = Arc<dyn Fn(PairingPrompt) + Send + Sync>;

/// A device paired with the PC; `connected` while a Bluetooth link to it is up.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PairedDevice {
    pub name: String,
    pub address: String,
    pub class_of_device: u32,
    pub connected: bool,
}

/// An open RFCOMM channel; closing it ends the channel.
pub trait RfcommLink: Send + Sync {
    /// Blocking; Ok(0) when the peer closed the channel.
    fn read(&self, buf: &mut [u8]) -> std::io::Result<usize>;
    fn write_all(&self, data: &[u8]) -> std::io::Result<()>;
    fn close(&self);
}

/// The PC's Bluetooth: its radio, the devices paired with it, and RFCOMM to a service on one of them.
pub trait Bluetooth: Send + Sync {
    /// The radio's address, written AA:BB:CC:DD:EE:FF.
    fn radio_address(&self) -> std::io::Result<String>;
    fn paired_devices(&self) -> std::io::Result<Vec<PairedDevice>>;
    /// Connects to `service` on the device at `address`; the system finds the service's channel. A connect that has
    /// to pair first tells `on_pairing` what the phone will ask.
    fn connect_rfcomm(
        &self,
        address: &str,
        service: uuid::Uuid,
        on_pairing: PairingObserver,
    ) -> std::io::Result<Box<dyn RfcommLink>>;
}
