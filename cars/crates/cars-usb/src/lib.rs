// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

pub mod direct;
pub mod iphone;
pub mod lockdown;
pub mod mux;
pub mod ncm;
pub mod system;
pub mod usbmuxd;

use std::net::Ipv6Addr;
use std::sync::Arc;

use cars_core::net::NetStack;
use cars_core::{Closeable, DuplexStream};

pub use direct::attach_direct;
pub use iphone::host::IphoneCarPlayDevice;
pub use lockdown::carkit::LockdownCarKitClient;
pub use lockdown::pair_record::LockdownPairRecord;
pub use lockdown::pairing::{LockdownPairingClient, LockdownPairingError};
pub use system::attach_system;
pub use usbmuxd::UsbmuxdAddr;

#[derive(Debug, thiserror::Error)]
pub enum UsbError {
    #[error("{0}")]
    PermissionDenied(String),
    #[error("{0}")]
    DeviceUnavailable(String),
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    Protocol(String),
    #[error("USB write transferred {transferred} of {total} bytes")]
    ShortWrite { transferred: usize, total: usize },
    #[error("{0}")]
    Unsupported(String),
    #[error(transparent)]
    Pairing(#[from] LockdownPairingError),
    #[error("{0}")]
    Security(String),
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    IllegalState(String),
    #[error("{0}")]
    Cancelled(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UsbDeviceInfo {
    /// Opaque bus and address identity, stable while the device stays attached.
    pub key: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    pub device_class: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UsbEndpointDesc {
    pub address: u8,
    pub attributes: u8,
    pub max_packet_size: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UsbInterfaceDesc {
    pub number: u8,
    pub alternate_setting: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<UsbEndpointDesc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UsbConfigurationDesc {
    pub value: u8,
    pub interfaces: Vec<UsbInterfaceDesc>,
    /// The whole configuration descriptor, class-specific descriptors included.
    pub raw: Vec<u8>,
}

pub trait UsbHost: Send + Sync {
    fn devices(&self) -> Result<Vec<UsbDeviceInfo>, UsbError>;
    fn open(&self, device: &UsbDeviceInfo) -> Result<Arc<dyn UsbDeviceHandle>, UsbError>;
}

pub trait UsbDeviceHandle: Send + Sync {
    fn info(&self) -> UsbDeviceInfo;
    fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError>;
    fn active_configuration(&self) -> Result<u8, UsbError>;
    fn set_configuration(&self, value: u8) -> Result<(), UsbError>;
    fn control_in(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: usize,
        timeout_millis: u64,
    ) -> Result<Vec<u8>, UsbError>;
    fn control_out(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
        timeout_millis: u64,
    ) -> Result<(), UsbError>;
    /// Detaches a kernel driver first where the OS allows it.
    fn claim_interface(&self, number: u8) -> Result<Arc<dyn UsbInterfaceHandle>, UsbError>;
    fn close(&self);
}

pub trait UsbInterfaceHandle: Send + Sync {
    fn set_alt_setting(&self, alternate_setting: u8) -> Result<(), UsbError>;
    fn bulk_out(&self, endpoint: u8, data: &[u8], timeout_millis: u64) -> Result<(), UsbError>;
    /// Ok(None) on timeout. A timed-out read must not lose data (the transfer stays queued).
    fn bulk_in(&self, endpoint: u8, max_len: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError>;
    fn interrupt_in(&self, endpoint: u8, max_len: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError>;
    fn release(&self);
}

/// The USBMUX bulk pipe (replaces Iap2UsbSession).
pub trait UsbPipe: Send + Sync {
    fn write(&self, data: &[u8], timeout_millis: u64) -> Result<(), UsbError>;
    fn read(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError>;
    fn close(&self);
}

/// A TCP-like stream to a port on the phone: our USBMUX host or the system usbmuxd.
pub trait DeviceConnector: Send + Sync {
    fn connect(&self, port: u16, timeout_millis: u64) -> Result<Arc<dyn DuplexStream>, UsbError>;
    fn close(&self);
}

pub trait PairRecordSource: Send + Sync {
    fn load(&self) -> Result<Option<LockdownPairRecord>, UsbError>;
    fn save(&self, record: &LockdownPairRecord) -> Result<(), UsbError>;
    fn clear(&self) -> Result<(), UsbError>;
    /// False when the records belong to the OS (system usbmuxd).
    fn can_pair(&self) -> bool;
}

/// The pair records of the iPhone with a UDID, or of one that gave none.
pub type PairRecordsFor = dyn Fn(Option<&str>) -> Result<Arc<dyn PairRecordSource>, UsbError> + Send + Sync;

/// Ethernet frames over NCM (NcmUsbBridge implements it).
pub trait EthernetLink: Send + Sync {
    fn host_mac(&self) -> Option<[u8; 6]>;
    fn send(&self, frame: &[u8], timeout_millis: u64) -> Result<(), UsbError>;
    fn recv(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError>;
    fn link_opened_at_nanos(&self) -> Option<u64>;
    fn traffic_summary(&self, air_play_port: Option<u16>) -> String;
    fn connection_attempt_since(&self, port: u16, since_nanos: u64) -> bool;
    fn close(&self);
}

/// The IP side of the wired link, whichever way it was made.
pub struct WiredLink {
    pub net: Arc<dyn NetStack>,
    pub host_address: Ipv6Addr,
    pub scope_id: u32,
    pub host_mac: [u8; 6],
    pub interface_name: Option<String>,
    pub ethernet: Option<Arc<dyn EthernetLink>>,
    pub closer: Arc<dyn Closeable>,
}

pub struct WiredAttachment {
    pub udid: Option<String>,
    pub connector: Arc<dyn DeviceConnector>,
    pub pair_records: Arc<dyn PairRecordSource>,
    pub link: WiredLink,
    pub sessions: Arc<dyn WiredSessionRecorder>,
}

/// Remembers wired sessions started on one attachment.
///
/// The wired bring-up (T3-04, `cars_session::wired::bootstrap`) calls `session_started` on the
/// attachment that `WiredParts::attach` returned, right when StartSession goes out on it.
pub trait WiredSessionRecorder: Send + Sync {
    fn session_started(&self);
}

/// For attachments whose USB enumeration belongs to the OS, which has nothing to remember.
pub struct NoSessionRecord;

impl WiredSessionRecorder for NoSessionRecord {
    fn session_started(&self) {}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SystemNcmInterface {
    pub name: String,
    pub scope_id: u32,
    pub host_address: Ipv6Addr,
    pub host_mac: [u8; 6],
}

pub trait SystemNcmLookup: Send + Sync {
    /// The OS network interface of the phone with this UDID: name, scope id, our link-local address, our MAC.
    fn find(&self, udid: &str, timeout_millis: u64) -> Result<SystemNcmInterface, UsbError>;
}
