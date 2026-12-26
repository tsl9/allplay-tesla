// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/orchestration/CarPlayController.kt, com/shilapi/xcertplay/transport/Ch341UsbHost.kt).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use cars_core::net::NetStack;
use cars_core::{Closeable, Diag};
use cars_mfi::I2cError;
use cars_mfi::ch341::matcher::{Ch341DeviceMatcher, UsbDeviceId};
use cars_mfi::ch341::transport::Ch341Pipe;
use parking_lot::Mutex;

use crate::iphone::configuration::{
    USB_DIR_IN, USB_DIR_OUT, USB_ENDPOINT_XFER_BULK, endpoint_direction, endpoint_type,
};
use crate::iphone::configuration_action::WiredSessionMemory;
use crate::iphone::host::{CarPlayOpenTimeouts, IphoneCarPlayDevice, IphoneUsbHost, IphoneUsbMatcher};
use crate::mux::host::{DEFAULT_READ_TIMEOUT_MILLIS, Iap2UsbMuxHost};
use crate::ncm::bridge::NcmUsbBridge;
use crate::ncm::discovery::NcmFunctionDiscovery;
use crate::ncm::netstack::NcmNetStack;
use crate::{
    DeviceConnector, EthernetLink, LockdownPairRecord, PairRecordSource, UsbDeviceHandle, UsbEndpointDesc, UsbError,
    UsbHost, UsbInterfaceHandle, UsbPipe, WiredAttachment, WiredLink, WiredSessionRecorder,
};

/// How long [`attach_direct`] waits for an iPhone to appear, and again for each CarPlay re-enumeration.
pub const DIRECT_ATTACH_TIMEOUT_MILLIS: u64 = 30_000;

pub const CH341_VENDOR_ID: u16 = 0x1a86;
pub const CH341_PRODUCT_ID: u16 = 0x5512;

const PAIR_RECORD_EXTENSION: &str = "pairrecord";
const UNKNOWN_DEVICE_PAIR_RECORD: &str = "iphone";
const SERIAL_LENGTH_WITHOUT_DASH: usize = 24;
const SERIAL_DASH_OFFSET: usize = 8;
const HOST_MAC_LABEL: &[u8] = b"cars wired NCM host MAC ";

const CH341_TAG: &str = "Ch341UsbHost";
const CH341_MAX_USB_PACKET_BYTES: usize = 32;
const CH341_RECOVERY_TIMEOUT_MILLIS: u64 = 200;
const USB_RECIP_ENDPOINT_OUT: u8 = 0x02;
const USB_REQUEST_CLEAR_FEATURE: u8 = 0x01;
const USB_FEATURE_ENDPOINT_HALT: u16 = 0x0000;

/// How a direct attachment waits, and what it remembers about wired sessions.
#[derive(Clone, Debug)]
pub struct DirectAttachOptions {
    pub timeouts: CarPlayOpenTimeouts,
    /// Shared by every attachment of a process, so a later attachment sees the enumeration an
    /// earlier session started on.
    pub session_memory: Arc<WiredSessionMemory>,
}

impl Default for DirectAttachOptions {
    fn default() -> Self {
        Self::within(DIRECT_ATTACH_TIMEOUT_MILLIS)
    }
}

impl DirectAttachOptions {
    /// The process-wide session memory, with `timeout_millis` for each phase of the wait.
    pub fn within(timeout_millis: u64) -> Self {
        Self {
            timeouts: CarPlayOpenTimeouts::uniform(timeout_millis),
            session_memory: process_session_memory().clone(),
        }
    }
}

/// The DirectUsb strategy: mode switch, CarPlay configuration, our own USBMUX and userspace NCM.
pub fn attach_direct(host: Arc<dyn UsbHost>, store_dir: &Path, diag: Diag) -> Result<WiredAttachment, UsbError> {
    attach_direct_with(host, store_dir, DirectAttachOptions::default(), diag, &|| false)
}

/// [`attach_direct`] with its own limit on each phase of the wait for the iPhone.
pub fn attach_direct_within(
    host: Arc<dyn UsbHost>,
    store_dir: &Path,
    timeout_millis: u64,
    diag: Diag,
) -> Result<WiredAttachment, UsbError> {
    attach_direct_with(
        host,
        store_dir,
        DirectAttachOptions::within(timeout_millis),
        diag,
        &|| false,
    )
}

/// [`attach_direct`] that gives up with [`UsbError::Cancelled`] once `is_cancelled` returns true,
/// closing whatever it opened. It is polled while waiting for the iPhone and between USB steps;
/// see [`IphoneUsbHost::open_carplay_within`] for what cannot be interrupted.
pub fn attach_direct_with(
    host: Arc<dyn UsbHost>,
    store_dir: &Path,
    options: DirectAttachOptions,
    diag: Diag,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WiredAttachment, UsbError> {
    let pair_records = |udid: Option<&str>| {
        DirectPairRecords::new(store_dir, udid).map(|records| Arc::new(records) as Arc<dyn PairRecordSource>)
    };
    attach_direct_using(host, &pair_records, options, diag, is_cancelled)
}

/// [`attach_direct_with`] that keeps each iPhone's Lockdown pair record in the source `pair_records` gives for it.
pub fn attach_direct_using(
    host: Arc<dyn UsbHost>,
    pair_records: &dyn Fn(Option<&str>) -> Result<Arc<dyn PairRecordSource>, UsbError>,
    options: DirectAttachOptions,
    diag: Diag,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WiredAttachment, UsbError> {
    check_cancelled(is_cancelled)?;
    let iphone_host = IphoneUsbHost::new(host, IphoneUsbMatcher::apple_vendor(), diag.clone())
        .with_session_memory(options.session_memory.clone());
    report_discovery(&iphone_host, &diag)?;
    diag("wired opening iPhone USB data paths");
    let device = iphone_host.open_carplay_within(options.timeouts, is_cancelled)?;
    let mut parts = DirectAttachmentParts {
        device: device.device.clone(),
        pipe: device.pipe.clone(),
        ncm: None,
        mux: None,
        net: None,
        closed: AtomicBool::new(false),
    };
    match open_data_paths(&mut parts, &device, pair_records, &diag, is_cancelled) {
        Ok(opened) => {
            let sessions = Arc::new(DirectSessionRecorder {
                memory: options.session_memory,
                device_key: device.key,
            });
            Ok(opened.into_attachment(parts, sessions))
        }
        Err(error) => {
            parts.close();
            Err(error)
        }
    }
}

/// Marks the enumeration one attachment opened as one a wired session started on, so the next
/// attachment there asks the iPhone for CarPlay mode again.
struct DirectSessionRecorder {
    memory: Arc<WiredSessionMemory>,
    device_key: String,
}

impl WiredSessionRecorder for DirectSessionRecorder {
    fn session_started(&self) {
        self.memory.started(&self.device_key);
    }
}

fn process_session_memory() -> &'static Arc<WiredSessionMemory> {
    static MEMORY: OnceLock<Arc<WiredSessionMemory>> = OnceLock::new();
    MEMORY.get_or_init(|| Arc::new(WiredSessionMemory::new()))
}

fn check_cancelled(is_cancelled: &dyn Fn() -> bool) -> Result<(), UsbError> {
    if is_cancelled() {
        return Err(UsbError::Cancelled(
            "The direct USB attachment was cancelled".to_string(),
        ));
    }
    Ok(())
}

fn report_discovery(iphone_host: &IphoneUsbHost, diag: &Diag) -> Result<(), UsbError> {
    match iphone_host.discover()?.first() {
        Some(device) => diag(&format!(
            "wired iPhone discovered vid=0x{:x} pid=0x{:x}",
            device.vendor_id, device.product_id
        )),
        None => {
            let listed = iphone_host
                .listed_devices()
                .map_or_else(|_| "unavailable".to_string(), |listed| listed.join(", "));
            diag(&format!(
                "wired iPhone not listed by the USB host; USB devices=[{listed}]"
            ));
        }
    }
    Ok(())
}

struct OpenedDataPaths {
    udid: Option<String>,
    pair_records: Arc<dyn PairRecordSource>,
    host_mac: [u8; 6],
    ncm: Arc<NcmUsbBridge>,
    mux: Arc<Iap2UsbMuxHost>,
    net: Arc<NcmNetStack>,
}

impl OpenedDataPaths {
    fn into_attachment(self, parts: DirectAttachmentParts, sessions: Arc<dyn WiredSessionRecorder>) -> WiredAttachment {
        let connector: Arc<dyn DeviceConnector> = self.mux;
        let ethernet: Arc<dyn EthernetLink> = self.ncm;
        let host_address = self.net.host_address();
        let scope_id = self.net.scope_id();
        let net: Arc<dyn NetStack> = self.net;
        WiredAttachment {
            udid: self.udid,
            connector,
            pair_records: self.pair_records,
            link: WiredLink {
                net,
                host_address,
                scope_id,
                host_mac: self.host_mac,
                interface_name: None,
                ethernet: Some(ethernet),
                closer: Arc::new(parts),
            },
            sessions,
        }
    }
}

fn open_data_paths(
    parts: &mut DirectAttachmentParts,
    device: &IphoneCarPlayDevice,
    pair_records: &dyn Fn(Option<&str>) -> Result<Arc<dyn PairRecordSource>, UsbError>,
    diag: &Diag,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<OpenedDataPaths, UsbError> {
    let udid = device.serial.as_deref().map(udid_from_serial);
    let pair_records = pair_records(udid.as_deref())?;

    check_cancelled(is_cancelled)?;
    let ncm = open_ncm(device, diag)?;
    parts.ncm = Some(ncm.clone());

    check_cancelled(is_cancelled)?;
    let mux = Iap2UsbMuxHost::open(device.pipe.clone(), DEFAULT_READ_TIMEOUT_MILLIS, diag.clone())?;
    parts.mux = Some(mux.clone());
    diag("wired USBMUX host opened");

    let host_mac = ncm
        .host_mac()
        .unwrap_or_else(|| stable_host_mac(udid.as_deref().unwrap_or(&device.key)));
    diag(&format!("ncm using hostMac={}", mac_string(&host_mac)));
    check_cancelled(is_cancelled)?;
    let net = NcmNetStack::start(ncm.clone(), host_mac, diag.clone())
        .map_err(|error| UsbError::DeviceUnavailable(format!("Could not attach the NCM AirPlay transport: {error}")))?;
    parts.net = Some(net.clone());
    diag("wired NCM AirPlay transport attached");
    check_cancelled(is_cancelled)?;

    Ok(OpenedDataPaths {
        udid,
        pair_records,
        host_mac,
        ncm,
        mux,
        net,
    })
}

fn open_ncm(device: &IphoneCarPlayDevice, diag: &Diag) -> Result<Arc<NcmUsbBridge>, UsbError> {
    let configuration = &device.configuration;
    let function = NcmFunctionDiscovery::find(configuration)
        .ok_or_else(|| UsbError::Protocol("iPhone configuration does not expose an NCM function".to_string()))?;
    diag(&format!(
        "ncm config={} control={}/{} data={}/{} status={} in=0x{:x} out=0x{:x}",
        configuration.value,
        function.control.number,
        function.control.alternate_setting,
        function.data.number,
        function.data.alternate_setting,
        function
            .status_in
            .map_or("none".to_string(), |it| format!("0x{:x}", it.address)),
        function.bulk_in.address,
        function.bulk_out.address,
    ));
    NcmUsbBridge::open(device.device.clone(), configuration, &function, diag.clone())
}

/// Everything a direct attachment opened, closed in reverse order of opening.
struct DirectAttachmentParts {
    device: Arc<dyn UsbDeviceHandle>,
    pipe: Arc<dyn UsbPipe>,
    ncm: Option<Arc<NcmUsbBridge>>,
    mux: Option<Arc<Iap2UsbMuxHost>>,
    net: Option<Arc<NcmNetStack>>,
    closed: AtomicBool,
}

impl Closeable for DirectAttachmentParts {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(net) = &self.net {
            net.close();
        }
        if let Some(mux) = &self.mux {
            mux.close();
        }
        if let Some(ncm) = &self.ncm {
            EthernetLink::close(ncm.as_ref());
        }
        self.pipe.close();
        self.device.close();
    }
}

/// The UDID usbmuxd reports for this USB serial: 24-character serials of newer iPhones gain a dash after
/// the eighth character; the 40-character serials of older ones are the UDID as they are.
pub fn udid_from_serial(serial: &str) -> String {
    if serial.len() == SERIAL_LENGTH_WITHOUT_DASH
        && let Some((head, tail)) = serial.split_at_checked(SERIAL_DASH_OFFSET)
    {
        return format!("{head}-{tail}");
    }
    serial.to_string()
}

/// A locally administered unicast MAC that stays the same for the same `identity`.
pub fn stable_host_mac(identity: &str) -> [u8; 6] {
    let digest = cars_crypto::sha256(&[HOST_MAC_LABEL, identity.as_bytes()]);
    let mut mac = [0u8; 6];
    for (slot, byte) in mac.iter_mut().zip(digest.iter()) {
        *slot = *byte;
    }
    mac[0] = (mac[0] & 0xfc) | 0x02;
    mac
}

fn mac_string(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// One Lockdown pair record per iPhone, in `<store_dir>/<udid>.pairrecord`.
pub struct DirectPairRecords {
    path: PathBuf,
}

impl DirectPairRecords {
    pub fn new(store_dir: &Path, udid: Option<&str>) -> Result<Self, UsbError> {
        let name = udid.unwrap_or(UNKNOWN_DEVICE_PAIR_RECORD);
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
            return Err(UsbError::InvalidArgument(format!(
                "iPhone UDID {:?} cannot name a pair record file",
                name.escape_debug().to_string()
            )));
        }
        Ok(Self {
            path: store_dir.join(format!("{name}.{PAIR_RECORD_EXTENSION}")),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl PairRecordSource for DirectPairRecords {
    fn load(&self) -> Result<Option<LockdownPairRecord>, UsbError> {
        match std::fs::read(&self.path) {
            Ok(stored) => LockdownPairRecord::restore_stored(&stored).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(UsbError::Io(error)),
        }
    }

    fn save(&self, record: &LockdownPairRecord) -> Result<(), UsbError> {
        write_private_file(&self.path, &record.to_stored()).map_err(UsbError::Io)
    }

    fn clear(&self) -> Result<(), UsbError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(UsbError::Io(error)),
        }
    }

    fn can_pair(&self) -> bool {
        true
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static SAVES: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(
        ".{}.{}.saving",
        std::process::id(),
        SAVES.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// The first CH341 (1a86:5512) the host lists, with its bulk interface claimed, for the MFi coprocessor route.
pub fn ch341_pipe(host: &dyn UsbHost) -> Option<Ch341UsbSession> {
    match open_ch341(host) {
        Ok(session) => Some(session),
        Err(error) => {
            tracing::warn!(target: CH341_TAG, "CH341 unavailable: {error}");
            None
        }
    }
}

/// Like [`ch341_pipe`], with the reason when no CH341 can be used.
pub fn open_ch341(host: &dyn UsbHost) -> Result<Ch341UsbSession, I2cError> {
    let matcher = Ch341DeviceMatcher::new([UsbDeviceId {
        vendor_id: CH341_VENDOR_ID,
        product_id: CH341_PRODUCT_ID,
    }]);
    let devices = host
        .devices()
        .map_err(|error| I2cError::DeviceUnavailable(format!("USB devices could not be listed: {error}")))?;
    let device = devices
        .into_iter()
        .find(|it| matcher.matches(it.vendor_id, it.product_id))
        .ok_or_else(|| I2cError::DeviceUnavailable("No configured CH341 USB device is attached".to_string()))?;
    let handle = host.open(&device).map_err(|error| match error {
        UsbError::PermissionDenied(_) => I2cError::PermissionDenied("USB permission has not been granted".to_string()),
        other => I2cError::DeviceUnavailable(format!("Could not open the CH341 device: {other}")),
    })?;
    let Some((interface_number, input, output)) = find_bulk_endpoints(handle.as_ref()) else {
        handle.close();
        return Err(I2cError::DeviceUnavailable(
            "No USB interface has both bulk IN and OUT endpoints".to_string(),
        ));
    };
    let interface = match handle.claim_interface(interface_number) {
        Ok(interface) => interface,
        Err(UsbError::PermissionDenied(_)) => {
            handle.close();
            return Err(I2cError::PermissionDenied(
                "USB permission has not been granted".to_string(),
            ));
        }
        Err(_) => {
            handle.close();
            return Err(I2cError::DeviceUnavailable(
                "Could not claim CH341 USB interface".to_string(),
            ));
        }
    };
    Ok(Ch341UsbSession {
        device: handle,
        interface,
        input,
        output,
        closed: Mutex::new(false),
    })
}

fn find_bulk_endpoints(handle: &dyn UsbDeviceHandle) -> Option<(u8, UsbEndpointDesc, UsbEndpointDesc)> {
    let configurations = handle.configurations().ok()?;
    let active = handle.active_configuration().ok();
    let configuration = configurations
        .iter()
        .find(|it| Some(it.value) == active)
        .or_else(|| configurations.first())?;
    configuration.interfaces.iter().find_map(|usb_interface| {
        let bulk_toward = |direction: u8| {
            usb_interface
                .endpoints
                .iter()
                .find(|it| endpoint_type(it) == USB_ENDPOINT_XFER_BULK && endpoint_direction(it) == direction)
                .copied()
        };
        Some((
            usb_interface.number,
            bulk_toward(USB_DIR_IN)?,
            bulk_toward(USB_DIR_OUT)?,
        ))
    })
}

/// Claimed CH341 USB resources. Transfers block; closing releases the interface and the device.
pub struct Ch341UsbSession {
    device: Arc<dyn UsbDeviceHandle>,
    interface: Arc<dyn UsbInterfaceHandle>,
    input: UsbEndpointDesc,
    output: UsbEndpointDesc,
    closed: Mutex<bool>,
}

impl Ch341UsbSession {
    pub fn input_endpoint(&self) -> UsbEndpointDesc {
        self.input
    }

    pub fn output_endpoint(&self) -> UsbEndpointDesc {
        self.output
    }

    pub fn close(&self) {
        let mut closed = self.closed.lock();
        if *closed {
            return;
        }
        *closed = true;
        self.interface.release();
        self.device.close();
    }

    fn check_transfer(closed: bool, empty: bool, timeout_millis: u64, operation: &str) -> Result<(), I2cError> {
        if closed {
            return Err(I2cError::DeviceUnavailable("CH341 USB session is closed".to_string()));
        }
        if empty {
            return Err(I2cError::InvalidRequest(format!(
                "Bulk {operation} data must not be empty"
            )));
        }
        if timeout_millis == 0 {
            return Err(I2cError::InvalidRequest(
                "Bulk transfer timeout must be positive".to_string(),
            ));
        }
        Ok(())
    }

    /// A USB stall stays latched per endpoint, so once one transfer fails every later one fails the same way
    /// until the halt is cleared. Clearing an endpoint that was never halted is harmless.
    fn failed_transfer(&self, endpoint: u8, operation: &str) -> I2cError {
        let result = match self.device.control_out(
            USB_RECIP_ENDPOINT_OUT,
            USB_REQUEST_CLEAR_FEATURE,
            USB_FEATURE_ENDPOINT_HALT,
            u16::from(endpoint),
            &[],
            CH341_RECOVERY_TIMEOUT_MILLIS,
        ) {
            Ok(()) => 0,
            Err(_) => -1,
        };
        tracing::warn!(
            target: CH341_TAG,
            "bulk {operation} failed; halt clear on endpoint {endpoint} returned {result}"
        );
        I2cError::DeviceUnavailable(format!("CH341 bulk {operation} failed or timed out"))
    }
}

impl Ch341Pipe for Ch341UsbSession {
    fn bulk_out(&self, data: &[u8], timeout_millis: u64) -> Result<(), I2cError> {
        let closed = self.closed.lock();
        Self::check_transfer(*closed, data.is_empty(), timeout_millis, "write")?;
        match self.interface.bulk_out(self.output.address, data, timeout_millis) {
            Ok(()) => Ok(()),
            Err(UsbError::ShortWrite { transferred, total }) => {
                tracing::warn!(target: CH341_TAG, "bulk write sent {transferred} of {total} bytes");
                Err(I2cError::Protocol(format!(
                    "CH341 bulk write transferred {transferred} of {total} bytes"
                )))
            }
            Err(UsbError::PermissionDenied(_)) => Err(I2cError::PermissionDenied(
                "USB permission was denied during bulk write".to_string(),
            )),
            Err(_) => Err(self.failed_transfer(self.output.address, "write")),
        }
    }

    /// One transfer of at most one packet: a full-size packet does not end a bulk transfer, so asking past a
    /// packet boundary waits for data that never comes and loses what already arrived.
    fn bulk_in(&self, max: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, I2cError> {
        let closed = self.closed.lock();
        Self::check_transfer(*closed, max == 0, timeout_millis, "read")?;
        let packet_size = usize::from(self.input.max_packet_size.max(1)).min(CH341_MAX_USB_PACKET_BYTES);
        match self
            .interface
            .bulk_in(self.input.address, max.min(packet_size), timeout_millis)
        {
            Ok(Some(data)) => Ok(Some(data)),
            Err(UsbError::PermissionDenied(_)) => Err(I2cError::PermissionDenied(
                "USB permission was denied during bulk read".to_string(),
            )),
            Ok(None) | Err(_) => Err(self.failed_transfer(self.input.address, "read")),
        }
    }
}

impl Drop for Ch341UsbSession {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::io::Read as _;
    use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
    use std::sync::atomic::AtomicU16;
    use std::time::{Duration, Instant};

    use cars_core::DuplexStream;
    use cars_core::net::TcpConn;
    use cars_core::no_diag;
    use cars_mfi::I2cTransport;
    use cars_mfi::ch341::encoder::Ch341I2cSpeed;
    use cars_mfi::ch341::transport::Ch341I2cTransport;
    use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
    use parking_lot::Condvar;

    use super::*;
    use crate::mux::host::LOCKDOWN_PORT;
    use crate::ncm::netstack::eui64_link_local;
    use crate::ncm::ntb16::Ntb16Codec;
    use crate::{UsbConfigurationDesc, UsbDeviceInfo, UsbInterfaceDesc};

    const SERIAL: &str = "00008110001A2B3C4D5E801E";
    const UDID: &str = "00008110-001A2B3C4D5E801E";
    const INITIAL_KEY: &str = "1-1";
    const CARPLAY_KEY_FOR_DEFAULT_PORT: &str = "1-1.4";
    const DESCRIPTOR_MAC: [u8; 6] = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
    const PHONE_MAC: [u8; 6] = [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
    const MAC_STRING_INDEX: u8 = 5;

    const USBMUX_OUT: u8 = 0x04;
    const USBMUX_IN: u8 = 0x85;
    const NCM_STATUS: u8 = 0x86;
    const NCM_IN: u8 = 0x87;
    const NCM_OUT: u8 = 0x08;
    const BULK: u8 = 0x02;
    const INTERRUPT: u8 = 0x03;

    const MUX_HEADER: usize = 16;
    const TCP_HEADER: usize = 20;
    const TCP_FIN: u8 = 0x01;
    const TCP_SYN: u8 = 0x02;
    const TCP_RST: u8 = 0x04;
    const TCP_ACK: u8 = 0x10;
    const DEVICE_ISN: u32 = 9_000;
    const LOCKDOWN_REPLY: &[u8] = b"lockdownd:";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Scenario {
        Normal,
        NoMacDescriptor,
        Locked,
        UnplugAtUsbmux,
        Absent,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Mode {
        Absent,
        Initial,
        Reenumerating,
        CarPlay,
        Unplugged,
    }

    struct FakeState {
        mode: Mode,
        appears_at: Option<Instant>,
        reenumeration_delay: Option<Duration>,
        returns_at: Option<Instant>,
        active: u8,
        mux_in: VecDeque<Vec<u8>>,
        device_sequence: HashMap<u16, u32>,
        handles: Vec<Arc<FakeHandle>>,
        interfaces: Vec<Arc<FakeInterface>>,
    }

    struct FakeIphone {
        scenario: Scenario,
        initial_key: String,
        carplay_key: String,
        state: Mutex<FakeState>,
        changed: Condvar,
        frames_to_phone: Sender<Vec<u8>>,
        blocks_to_host: Receiver<Vec<u8>>,
        peer_ends: Mutex<Option<(Receiver<Vec<u8>>, Sender<Vec<u8>>)>>,
        usb_calls: AtomicU64,
    }

    impl FakeIphone {
        fn new(scenario: Scenario) -> Arc<Self> {
            Self::on_port(scenario, INITIAL_KEY, None, Some(Duration::ZERO))
        }

        /// An iPhone enumerated as `port` until the CarPlay mode request, then as `port.4` after
        /// `reenumeration_delay` (never when None). With `appears_after` it is plugged in late.
        fn on_port(
            scenario: Scenario,
            port: &str,
            appears_after: Option<Duration>,
            reenumeration_delay: Option<Duration>,
        ) -> Arc<Self> {
            let (frames_to_phone, frames_at_phone) = crossbeam_channel::bounded(4_096);
            let (blocks_from_phone, blocks_to_host) = crossbeam_channel::bounded(4_096);
            Arc::new(Self {
                scenario,
                initial_key: port.to_string(),
                carplay_key: format!("{port}.4"),
                state: Mutex::new(FakeState {
                    mode: if scenario == Scenario::Absent || appears_after.is_some() {
                        Mode::Absent
                    } else {
                        Mode::Initial
                    },
                    appears_at: appears_after.map(|after| Instant::now() + after),
                    reenumeration_delay,
                    returns_at: None,
                    active: 1,
                    mux_in: VecDeque::new(),
                    device_sequence: HashMap::new(),
                    handles: Vec::new(),
                    interfaces: Vec::new(),
                }),
                changed: Condvar::new(),
                frames_to_phone,
                blocks_to_host,
                peer_ends: Mutex::new(Some((frames_at_phone, blocks_from_phone))),
                usb_calls: AtomicU64::new(0),
            })
        }

        fn host(self: &Arc<Self>) -> Arc<dyn UsbHost> {
            Arc::new(FakeHost(self.clone()))
        }

        fn peer_stack(&self) -> Arc<NcmNetStack> {
            let (frames, blocks) = self.peer_ends.lock().take().unwrap();
            let link = Arc::new(PeerLink {
                frames,
                blocks,
                sequence: AtomicU16::new(0),
                closed: AtomicBool::new(false),
            });
            NcmNetStack::start(link, PHONE_MAC, no_diag()).unwrap()
        }

        fn info(key: &str) -> UsbDeviceInfo {
            UsbDeviceInfo {
                key: key.to_string(),
                vendor_id: 0x05ac,
                product_id: 0x12a8,
                serial: Some(SERIAL.to_string()),
                device_class: 0,
            }
        }

        fn settle(state: &mut FakeState) {
            let now = Instant::now();
            if state.mode == Mode::Absent && state.appears_at.is_some_and(|at| now >= at) {
                state.mode = Mode::Initial;
            }
            if state.mode == Mode::Reenumerating && state.returns_at.is_some_and(|at| now >= at) {
                state.mode = Mode::CarPlay;
            }
        }

        fn present_key(&self, state: &mut FakeState) -> Option<&str> {
            Self::settle(state);
            match state.mode {
                Mode::Initial => Some(&self.initial_key),
                Mode::CarPlay => Some(&self.carplay_key),
                Mode::Absent | Mode::Reenumerating | Mode::Unplugged => None,
            }
        }

        fn unplugged(&self) -> bool {
            self.state.lock().mode == Mode::Unplugged
        }

        fn counted_call(&self) -> Result<(), UsbError> {
            self.usb_calls.fetch_add(1, Ordering::SeqCst);
            if self.unplugged() {
                return Err(UsbError::DeviceUnavailable("LIBUSB_ERROR_NO_DEVICE".into()));
            }
            Ok(())
        }

        fn push_mux(&self, state: &mut FakeState, frame: Vec<u8>) {
            state.mux_in.push_back(frame);
            self.changed.notify_all();
        }

        fn mux_received(&self, written: &[u8]) {
            let mut state = self.state.lock();
            match be_u32(written, 0) {
                0 => {
                    let mut reply = vec![0u8; 20];
                    reply[4..8].copy_from_slice(&20u32.to_be_bytes());
                    reply[8..12].copy_from_slice(&2u32.to_be_bytes());
                    self.push_mux(&mut state, reply);
                }
                6 => {
                    let tcp = &written[MUX_HEADER..];
                    let flags = tcp[13];
                    let host_port = be_u16(tcp, 0);
                    let device_port = be_u16(tcp, 2);
                    let sequence = be_u32(tcp, 4);
                    let payload = &tcp[TCP_HEADER..];
                    if flags & TCP_SYN != 0 {
                        let reply = if device_port == LOCKDOWN_PORT {
                            state.device_sequence.insert(host_port, DEVICE_ISN.wrapping_add(1));
                            device_tcp(
                                device_port,
                                host_port,
                                DEVICE_ISN,
                                sequence.wrapping_add(1),
                                TCP_SYN | TCP_ACK,
                                &[],
                            )
                        } else {
                            device_tcp(
                                device_port,
                                host_port,
                                0,
                                sequence.wrapping_add(1),
                                TCP_RST | TCP_ACK,
                                &[],
                            )
                        };
                        self.push_mux(&mut state, reply);
                    } else if !payload.is_empty() && device_port == LOCKDOWN_PORT {
                        let answer = [LOCKDOWN_REPLY, payload].concat();
                        let device_sequence = state.device_sequence.get(&host_port).copied().unwrap_or(0);
                        state
                            .device_sequence
                            .insert(host_port, device_sequence.wrapping_add(answer.len() as u32));
                        let acknowledgement = sequence.wrapping_add(payload.len() as u32);
                        let reply = device_tcp(
                            device_port,
                            host_port,
                            device_sequence,
                            acknowledgement,
                            TCP_ACK,
                            &answer,
                        );
                        self.push_mux(&mut state, reply);
                    } else if flags & TCP_FIN != 0 {
                        state.device_sequence.remove(&host_port);
                    }
                }
                _ => {}
            }
        }

        fn mux_read(&self, timeout_millis: u64) -> Option<Vec<u8>> {
            let deadline = Instant::now() + Duration::from_millis(timeout_millis);
            let mut state = self.state.lock();
            loop {
                if let Some(frame) = state.mux_in.pop_front() {
                    return Some(frame);
                }
                let now = Instant::now();
                if now >= deadline || state.mode == Mode::Unplugged {
                    return None;
                }
                self.changed.wait_for(&mut state, deadline - now);
            }
        }

        fn assert_everything_released(&self) {
            let state = self.state.lock();
            for handle in &state.handles {
                assert!(
                    handle.closed.load(Ordering::SeqCst),
                    "handle {} left open",
                    handle.info.key
                );
            }
            for interface in &state.interfaces {
                assert!(
                    interface.released.load(Ordering::SeqCst),
                    "interface {} left claimed",
                    interface.number
                );
            }
        }

        fn claimed_interfaces(&self) -> Vec<u8> {
            self.state.lock().interfaces.iter().map(|it| it.number).collect()
        }

        fn opened_handles(&self) -> usize {
            self.state.lock().handles.len()
        }

        fn assert_quiet(&self) {
            std::thread::sleep(Duration::from_millis(300));
            let before = self.usb_calls.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            assert_eq!(
                before,
                self.usb_calls.load(Ordering::SeqCst),
                "a thread still polls the device"
            );
        }
    }

    struct FakeHost(Arc<FakeIphone>);

    impl UsbHost for FakeHost {
        fn devices(&self) -> Result<Vec<UsbDeviceInfo>, UsbError> {
            let keyboard = UsbDeviceInfo {
                key: "3-2".to_string(),
                vendor_id: 0x046d,
                product_id: 0xc31c,
                serial: None,
                device_class: 0,
            };
            let mut state = self.0.state.lock();
            Ok(match self.0.present_key(&mut state) {
                None => vec![keyboard],
                Some(key) => vec![FakeIphone::info(key), keyboard],
            })
        }

        fn open(&self, device: &UsbDeviceInfo) -> Result<Arc<dyn UsbDeviceHandle>, UsbError> {
            let mut state = self.0.state.lock();
            if self.0.present_key(&mut state) != Some(device.key.as_str()) {
                return Err(UsbError::DeviceUnavailable(format!("{} is not attached", device.key)));
            }
            let handle = Arc::new(FakeHandle {
                fake: self.0.clone(),
                info: device.clone(),
                closed: AtomicBool::new(false),
            });
            state.handles.push(handle.clone());
            Ok(handle)
        }
    }

    struct FakeHandle {
        fake: Arc<FakeIphone>,
        info: UsbDeviceInfo,
        closed: AtomicBool,
    }

    impl UsbDeviceHandle for FakeHandle {
        fn info(&self) -> UsbDeviceInfo {
            self.info.clone()
        }

        fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError> {
            if self.info.key == self.fake.carplay_key {
                Ok(vec![
                    ptp(),
                    car_play(4, self.fake.scenario != Scenario::NoMacDescriptor),
                ])
            } else {
                Ok(vec![ptp()])
            }
        }

        fn active_configuration(&self) -> Result<u8, UsbError> {
            Ok(self.fake.state.lock().active)
        }

        fn set_configuration(&self, value: u8) -> Result<(), UsbError> {
            self.fake.state.lock().active = value;
            Ok(())
        }

        fn control_in(
            &self,
            _request_type: u8,
            request: u8,
            value: u16,
            _index: u16,
            _length: usize,
            _timeout_millis: u64,
        ) -> Result<Vec<u8>, UsbError> {
            match request {
                0x52 if self.fake.scenario == Scenario::Locked => Err(UsbError::Protocol("LIBUSB_ERROR_PIPE".into())),
                0x52 => {
                    let mut state = self.fake.state.lock();
                    state.active = 1;
                    match state.reenumeration_delay {
                        Some(Duration::ZERO) => state.mode = Mode::CarPlay,
                        delay => {
                            state.mode = Mode::Reenumerating;
                            state.returns_at = delay.map(|delay| Instant::now() + delay);
                        }
                    }
                    Ok(vec![1])
                }
                0x45 => Ok(vec![3, 3, 3, 0]),
                0x06 if value == (0x0300 | u16::from(MAC_STRING_INDEX)) => {
                    let text: String = DESCRIPTOR_MAC.iter().map(|byte| format!("{byte:02X}")).collect();
                    let mut descriptor = vec![0u8, 0x03];
                    for unit in text.encode_utf16() {
                        descriptor.extend_from_slice(&unit.to_le_bytes());
                    }
                    descriptor[0] = descriptor.len() as u8;
                    Ok(descriptor)
                }
                _ => Err(UsbError::Protocol("LIBUSB_ERROR_PIPE".into())),
            }
        }

        fn control_out(
            &self,
            _request_type: u8,
            _request: u8,
            _value: u16,
            _index: u16,
            _data: &[u8],
            _timeout_millis: u64,
        ) -> Result<(), UsbError> {
            Ok(())
        }

        fn claim_interface(&self, number: u8) -> Result<Arc<dyn UsbInterfaceHandle>, UsbError> {
            if self.closed.load(Ordering::SeqCst) || self.fake.unplugged() {
                return Err(UsbError::DeviceUnavailable("LIBUSB_ERROR_NO_DEVICE".into()));
            }
            let interface = Arc::new(FakeInterface {
                fake: self.fake.clone(),
                number,
                released: AtomicBool::new(false),
            });
            self.fake.state.lock().interfaces.push(interface.clone());
            Ok(interface)
        }

        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct FakeInterface {
        fake: Arc<FakeIphone>,
        number: u8,
        released: AtomicBool,
    }

    impl FakeInterface {
        fn check(&self) -> Result<(), UsbError> {
            self.fake.counted_call()?;
            if self.released.load(Ordering::SeqCst) {
                return Err(UsbError::DeviceUnavailable("interface released".into()));
            }
            Ok(())
        }
    }

    impl UsbInterfaceHandle for FakeInterface {
        fn set_alt_setting(&self, _alternate_setting: u8) -> Result<(), UsbError> {
            Ok(())
        }

        fn bulk_out(&self, endpoint: u8, data: &[u8], _timeout_millis: u64) -> Result<(), UsbError> {
            self.check()?;
            match endpoint {
                USBMUX_OUT if self.fake.scenario == Scenario::UnplugAtUsbmux => {
                    self.fake.state.lock().mode = Mode::Unplugged;
                    self.fake.changed.notify_all();
                    Err(UsbError::DeviceUnavailable("LIBUSB_ERROR_NO_DEVICE".into()))
                }
                USBMUX_OUT => {
                    self.fake.mux_received(data);
                    Ok(())
                }
                NCM_OUT => {
                    for frame in Ntb16Codec::parse(data) {
                        let _ = self.fake.frames_to_phone.try_send(frame);
                    }
                    Ok(())
                }
                _ => Err(UsbError::Protocol(format!("no endpoint 0x{endpoint:x}"))),
            }
        }

        fn bulk_in(&self, endpoint: u8, max_len: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            self.check()?;
            let read = match endpoint {
                USBMUX_IN => self.fake.mux_read(timeout_millis),
                NCM_IN => self
                    .fake
                    .blocks_to_host
                    .recv_timeout(Duration::from_millis(timeout_millis))
                    .ok(),
                _ => return Err(UsbError::Protocol(format!("no endpoint 0x{endpoint:x}"))),
            };
            if let Some(data) = &read {
                assert!(data.len() <= max_len);
            }
            Ok(read)
        }

        fn interrupt_in(
            &self,
            _endpoint: u8,
            _max_len: usize,
            timeout_millis: u64,
        ) -> Result<Option<Vec<u8>>, UsbError> {
            self.check()?;
            std::thread::sleep(Duration::from_millis(timeout_millis.min(20)));
            Ok(None)
        }

        fn release(&self) {
            self.released.store(true, Ordering::SeqCst);
        }
    }

    struct PeerLink {
        frames: Receiver<Vec<u8>>,
        blocks: Sender<Vec<u8>>,
        sequence: AtomicU16,
        closed: AtomicBool,
    }

    impl EthernetLink for PeerLink {
        fn host_mac(&self) -> Option<[u8; 6]> {
            Some(PHONE_MAC)
        }

        fn send(&self, frame: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
            if self.closed.load(Ordering::SeqCst) {
                return Err(UsbError::DeviceUnavailable("peer closed".into()));
            }
            let block = Ntb16Codec::build(frame, self.sequence.fetch_add(1, Ordering::SeqCst))?;
            self.blocks
                .send_timeout(block, Duration::from_millis(timeout_millis))
                .map_err(|_| UsbError::TimedOut("host queue full".into()))
        }

        fn recv(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            if self.closed.load(Ordering::SeqCst) {
                return Err(UsbError::DeviceUnavailable("peer closed".into()));
            }
            match self.frames.recv_timeout(Duration::from_millis(timeout_millis)) {
                Ok(frame) => Ok(Some(frame)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Err(UsbError::DeviceUnavailable("host gone".into())),
            }
        }

        fn link_opened_at_nanos(&self) -> Option<u64> {
            None
        }

        fn traffic_summary(&self, _air_play_port: Option<u16>) -> String {
            String::new()
        }

        fn connection_attempt_since(&self, _port: u16, _since_nanos: u64) -> bool {
            false
        }

        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn be_u16(bytes: &[u8], offset: usize) -> u16 {
        u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
    }

    fn be_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn device_tcp(
        device_port: u16,
        host_port: u16,
        sequence: u32,
        acknowledgement: u32,
        flags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut frame = vec![0u8; MUX_HEADER + TCP_HEADER];
        frame[0..4].copy_from_slice(&6u32.to_be_bytes());
        let length = (frame.len() + payload.len()) as u32;
        frame[4..8].copy_from_slice(&length.to_be_bytes());
        frame[8..12].copy_from_slice(&0xfaceface_u32.to_be_bytes());
        let tcp = &mut frame[MUX_HEADER..];
        tcp[0..2].copy_from_slice(&device_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&host_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&sequence.to_be_bytes());
        tcp[8..12].copy_from_slice(&acknowledgement.to_be_bytes());
        tcp[12] = 0x50;
        tcp[13] = flags;
        tcp[14..16].copy_from_slice(&0x0200u16.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn endpoint(address: u8, attributes: u8) -> UsbEndpointDesc {
        UsbEndpointDesc {
            address,
            attributes,
            max_packet_size: 512,
        }
    }

    fn interface(
        number: u8,
        alternate_setting: u8,
        class: u8,
        subclass: u8,
        protocol: u8,
        endpoints: Vec<UsbEndpointDesc>,
    ) -> UsbInterfaceDesc {
        UsbInterfaceDesc {
            number,
            alternate_setting,
            class,
            subclass,
            protocol,
            endpoints,
        }
    }

    fn ptp() -> UsbConfigurationDesc {
        UsbConfigurationDesc {
            value: 1,
            interfaces: vec![interface(
                0,
                0,
                0x06,
                0x01,
                0x01,
                vec![endpoint(0x02, BULK), endpoint(0x81, BULK), endpoint(0x83, INTERRUPT)],
            )],
            raw: Vec::new(),
        }
    }

    fn car_play(value: u8, with_mac_descriptor: bool) -> UsbConfigurationDesc {
        let mut raw = vec![9, 0x02, 0, 0, 4, value, 0, 0xc0, 0];
        raw.extend_from_slice(&[9, 0x04, 2, 0, 1, 0x02, 0x0d, 0x00, 0]);
        if with_mac_descriptor {
            raw.extend_from_slice(&[13, 0x24, 0x0f, MAC_STRING_INDEX, 0, 0, 0, 0, 0xea, 0x05, 0, 0, 0]);
        }
        raw.extend_from_slice(&[9, 0x04, 3, 1, 2, 0x0a, 0x00, 0x01, 0]);
        UsbConfigurationDesc {
            value,
            interfaces: vec![
                interface(
                    1,
                    0,
                    0xff,
                    0xfe,
                    0x02,
                    vec![endpoint(USBMUX_OUT, BULK), endpoint(USBMUX_IN, BULK)],
                ),
                interface(2, 0, 0x02, 0x0d, 0x00, vec![endpoint(NCM_STATUS, INTERRUPT)]),
                interface(3, 0, 0x0a, 0x00, 0x01, vec![]),
                interface(
                    3,
                    1,
                    0x0a,
                    0x00,
                    0x01,
                    vec![endpoint(NCM_IN, BULK), endpoint(NCM_OUT, BULK)],
                ),
                interface(4, 0, 0xff, 0xfd, 0x01, vec![endpoint(0x09, BULK), endpoint(0x8a, BULK)]),
            ],
            raw,
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "cars-usb-direct-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn recording_diag() -> (Diag, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        (Arc::new(move |line: &str| sink.lock().push(line.to_string())), lines)
    }

    fn assert_logged(lines: &Mutex<Vec<String>>, expected: &str) {
        let lines = lines.lock();
        assert!(
            lines.iter().any(|line| line.contains(expected)),
            "missing diagnostic {expected:?} in {lines:#?}"
        );
    }

    fn recv_exactly(stream: &dyn DuplexStream, length: usize) -> Vec<u8> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = Vec::new();
        while received.len() < length {
            assert!(Instant::now() < deadline, "timed out after {} bytes", received.len());
            if let Some(chunk) = stream.recv(length - received.len(), 200).unwrap() {
                assert!(!chunk.is_empty(), "stream ended");
                received.extend(chunk);
            }
        }
        received
    }

    fn read_exactly(conn: &dyn TcpConn, length: usize) -> Vec<u8> {
        conn.set_read_timeout_millis(Some(5_000)).unwrap();
        let mut received = vec![0u8; length];
        let mut filled = 0;
        while filled < length {
            let read = conn.read(&mut received[filled..]).unwrap();
            assert!(read > 0, "connection ended");
            filled += read;
        }
        received
    }

    #[test]
    fn attach_direct_switches_the_iphone_and_brings_up_usbmux_and_ncm() {
        let fake = FakeIphone::new(Scenario::Normal);
        let store = TempDir::new();
        let (diag, lines) = recording_diag();
        let attachment = attach_direct_within(fake.host(), store.path(), 10_000, diag).unwrap();

        assert_eq!(attachment.udid.as_deref(), Some(UDID));
        assert!(attachment.pair_records.can_pair());
        assert!(attachment.pair_records.load().unwrap().is_none());
        assert_eq!(attachment.link.host_mac, DESCRIPTOR_MAC);
        assert_eq!(attachment.link.host_address, eui64_link_local(DESCRIPTOR_MAC));
        assert_eq!(attachment.link.scope_id, 0);
        assert!(attachment.link.interface_name.is_none());
        let ethernet = attachment.link.ethernet.clone().unwrap();
        assert_eq!(ethernet.host_mac(), Some(DESCRIPTOR_MAC));

        let lockdown = attachment.connector.connect(LOCKDOWN_PORT, 2_000).unwrap();
        lockdown.send(b"QueryType").unwrap();
        assert_eq!(recv_exactly(lockdown.as_ref(), 19), b"lockdownd:QueryType");
        lockdown.close();
        assert!(attachment.connector.connect(49_152, 2_000).is_err());

        let peer = fake.peer_stack();
        let listener = peer
            .tcp_listen(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 7_000))
            .unwrap();
        let client = attachment
            .link
            .net
            .tcp_connect(
                None,
                SocketAddr::V6(SocketAddrV6::new(peer.host_address(), 7_000, 0, 0)),
                10_000,
            )
            .unwrap();
        let server = listener.accept(10_000).unwrap().unwrap();
        assert_eq!(
            server.peer_addr().unwrap().ip(),
            IpAddr::V6(attachment.link.host_address)
        );
        client.write_all(b"ping").unwrap();
        assert_eq!(read_exactly(server.as_ref(), 4), b"ping");
        server.write_all(b"pong").unwrap();
        assert_eq!(read_exactly(client.as_ref(), 4), b"pong");

        for expected in [
            "wired iPhone discovered vid=0x5ac pid=0x12a8",
            "wired opening iPhone USB data paths",
            "USB transition requested count=1",
            "ncm config=4 control=2/0 data=3/1 status=0x86 in=0x87 out=0x8",
            "wired USBMUX host opened",
            "ncm using hostMac=02:11:22:33:44:55",
            "wired NCM AirPlay transport attached",
        ] {
            assert_logged(&lines, expected);
        }

        drop((client, server, listener));
        attachment.link.closer.close();
        attachment.link.closer.close();
        peer.close();
        let mut claimed = fake.claimed_interfaces();
        claimed.sort_unstable();
        assert_eq!(claimed, [1, 2, 3]);
        fake.assert_everything_released();
        fake.assert_quiet();
        assert!(attachment.connector.connect(LOCKDOWN_PORT, 500).is_err());
    }

    #[test]
    fn without_a_mac_descriptor_the_host_mac_is_stable_and_locally_administered() {
        let fake = FakeIphone::new(Scenario::NoMacDescriptor);
        let store = TempDir::new();
        let (diag, _) = recording_diag();
        let attachment = attach_direct_within(fake.host(), store.path(), 10_000, diag).unwrap();

        let mac = attachment.link.host_mac;
        assert_eq!(mac, stable_host_mac(UDID));
        assert_eq!(mac[0] & 0x03, 0x02);
        assert_eq!(attachment.link.host_address, eui64_link_local(mac));
        assert_ne!(stable_host_mac(UDID), stable_host_mac("another-udid"));

        attachment.link.closer.close();
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    #[test]
    fn an_absent_phone_times_out_and_lists_what_the_host_sees() {
        let fake = FakeIphone::new(Scenario::Absent);
        let store = TempDir::new();
        let (diag, lines) = recording_diag();
        let error = attach_direct_within(fake.host(), store.path(), 300, diag)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::TimedOut(_)), "{error:?}");
        assert_logged(
            &lines,
            "wired iPhone not listed by the USB host; USB devices=[046d:c31c 3-2]",
        );
        assert_eq!(fake.opened_handles(), 0);
        fake.assert_quiet();
    }

    #[test]
    fn a_locked_phone_that_refuses_carplay_mode_gives_a_protocol_error() {
        let fake = FakeIphone::new(Scenario::Locked);
        let store = TempDir::new();
        let (diag, lines) = recording_diag();
        let error = attach_direct_within(fake.host(), store.path(), 10_000, diag)
            .err()
            .unwrap();

        match error {
            UsbError::Protocol(message) => {
                assert_eq!(message, "CarPlay configuration request transferred -1 of 1 bytes");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_logged(&lines, "CarPlay USB mode request rejected; current mode=3:3:3:0");
        assert!(fake.claimed_interfaces().is_empty());
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    #[test]
    fn an_unplug_during_attach_releases_everything_already_opened() {
        let fake = FakeIphone::new(Scenario::UnplugAtUsbmux);
        let store = TempDir::new();
        let (diag, _) = recording_diag();
        let error = attach_direct_within(fake.host(), store.path(), 10_000, diag)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::DeviceUnavailable(_)), "{error:?}");
        let mut claimed = fake.claimed_interfaces();
        claimed.sort_unstable();
        assert_eq!(claimed, [1, 2, 3]);
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    fn options(timeout_millis: u64, memory: &Arc<WiredSessionMemory>) -> DirectAttachOptions {
        DirectAttachOptions {
            timeouts: CarPlayOpenTimeouts::uniform(timeout_millis),
            session_memory: memory.clone(),
        }
    }

    fn cancel_after(millis: u64) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        let setter = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(millis));
            setter.store(true, Ordering::SeqCst);
        });
        flag
    }

    #[test]
    fn overlapping_attachments_each_record_the_enumeration_they_opened() {
        let memory = Arc::new(WiredSessionMemory::new());
        let first = FakeIphone::on_port(Scenario::Normal, "1-1", None, Some(Duration::ZERO));
        let second = FakeIphone::on_port(Scenario::Normal, "2-3", None, Some(Duration::ZERO));
        let (first_store, second_store) = (TempDir::new(), TempDir::new());

        let (first_attachment, second_attachment) = std::thread::scope(|scope| {
            let attach = |fake: &Arc<FakeIphone>, store: &TempDir| {
                let host = fake.host();
                let options = options(10_000, &memory);
                let path = store.path().to_path_buf();
                scope.spawn(move || attach_direct_with(host, &path, options, no_diag(), &|| false))
            };
            let first = attach(&first, &first_store);
            let second = attach(&second, &second_store);
            (first.join().unwrap().unwrap(), second.join().unwrap().unwrap())
        });

        assert!(!memory.started_on("1-1.4") && !memory.started_on("2-3.4"));
        first_attachment.sessions.session_started();
        assert!(memory.started_on("1-1.4"));
        assert!(!memory.started_on("2-3.4"));
        second_attachment.sessions.session_started();
        assert!(memory.started_on("2-3.4"));
        assert!(!memory.started_on("1-1.4"));
        assert!(!process_session_memory().started_on("1-1.4"));
        assert!(!process_session_memory().started_on("2-3.4"));

        first_attachment.link.closer.close();
        second_attachment.link.closer.close();
        for fake in [&first, &second] {
            fake.assert_everything_released();
            fake.assert_quiet();
        }
    }

    #[test]
    fn a_late_phone_still_gets_its_whole_reenumeration_budget() {
        let fake = FakeIphone::on_port(
            Scenario::Normal,
            "4-1",
            Some(Duration::from_millis(500)),
            Some(Duration::from_millis(500)),
        );
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());
        let started = Instant::now();

        let attachment =
            attach_direct_with(fake.host(), store.path(), options(800, &memory), no_diag(), &|| false).unwrap();

        assert!(started.elapsed() >= Duration::from_millis(1_000));
        attachment.link.closer.close();
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    #[test]
    fn injected_pair_records_are_asked_for_by_udid() {
        let fake = FakeIphone::new(Scenario::Normal);
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());
        let asked = Mutex::new(Vec::new());
        let pair_records = |udid: Option<&str>| {
            asked.lock().push(udid.map(str::to_owned));
            DirectPairRecords::new(store.path(), Some("injected"))
                .map(|records| Arc::new(records) as Arc<dyn PairRecordSource>)
        };

        let attachment = attach_direct_using(fake.host(), &pair_records, options(10_000, &memory), no_diag(), &|| {
            false
        })
        .unwrap();

        assert_eq!(*asked.lock(), [Some(UDID.to_owned())]);
        attachment
            .pair_records
            .save(crate::lockdown::plist_channel::scripted::pair_record())
            .unwrap();
        assert!(store.path().join("injected.pairrecord").exists());
        attachment.link.closer.close();
        fake.assert_everything_released();
    }

    #[test]
    fn a_failing_pair_record_source_releases_the_iphone() {
        let fake = FakeIphone::new(Scenario::Normal);
        let memory = Arc::new(WiredSessionMemory::new());
        let pair_records = |_: Option<&str>| -> Result<Arc<dyn PairRecordSource>, UsbError> {
            Err(UsbError::InvalidArgument("no records".to_string()))
        };

        let error = attach_direct_using(fake.host(), &pair_records, options(10_000, &memory), no_diag(), &|| {
            false
        })
        .err()
        .unwrap();

        assert!(matches!(error, UsbError::InvalidArgument(_)), "{error}");
        fake.assert_everything_released();
    }

    #[test]
    fn a_phone_that_never_returns_times_out_on_its_reenumeration_budget() {
        let fake = FakeIphone::on_port(Scenario::Normal, "4-1", None, None);
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());

        let error = attach_direct_with(fake.host(), store.path(), options(300, &memory), no_diag(), &|| false)
            .err()
            .unwrap();

        match error {
            UsbError::TimedOut(message) => assert!(message.contains("did not re-enumerate"), "{message}"),
            other => panic!("unexpected {other:?}"),
        }
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    #[test]
    fn cancelling_while_waiting_for_a_phone_returns_promptly() {
        let fake = FakeIphone::new(Scenario::Absent);
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());
        let cancelled = cancel_after(150);
        let started = Instant::now();

        let error = attach_direct_with(fake.host(), store.path(), options(10_000, &memory), no_diag(), &|| {
            cancelled.load(Ordering::SeqCst)
        })
        .err()
        .unwrap();

        assert!(matches!(error, UsbError::Cancelled(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_millis(1_000));
        assert_eq!(fake.opened_handles(), 0);
        fake.assert_quiet();
    }

    #[test]
    fn cancelling_during_reenumeration_closes_the_phone() {
        let fake = FakeIphone::on_port(Scenario::Normal, "4-1", None, None);
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());
        let cancelled = cancel_after(200);
        let started = Instant::now();

        let error = attach_direct_with(fake.host(), store.path(), options(10_000, &memory), no_diag(), &|| {
            cancelled.load(Ordering::SeqCst)
        })
        .err()
        .unwrap();

        assert!(matches!(error, UsbError::Cancelled(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_millis(1_000));
        assert_eq!(fake.opened_handles(), 1);
        assert!(fake.claimed_interfaces().is_empty());
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    #[test]
    fn cancelling_after_the_usbmux_claim_releases_every_opened_part() {
        let fake = FakeIphone::new(Scenario::Normal);
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());
        let watched = fake.clone();

        let error = attach_direct_with(fake.host(), store.path(), options(10_000, &memory), no_diag(), &|| {
            !watched.claimed_interfaces().is_empty()
        })
        .err()
        .unwrap();

        assert!(matches!(error, UsbError::Cancelled(_)), "{error:?}");
        assert_eq!(fake.claimed_interfaces(), [1]);
        fake.assert_everything_released();
        fake.assert_quiet();
        assert!(!memory.started_on(CARPLAY_KEY_FOR_DEFAULT_PORT));
    }

    #[test]
    fn cancelling_after_ncm_starts_closes_the_attachment() {
        let fake = FakeIphone::new(Scenario::Normal);
        let store = TempDir::new();
        let memory = Arc::new(WiredSessionMemory::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let diag: Diag = Arc::new(move |message| {
            if message == "wired NCM AirPlay transport attached" {
                flag.store(true, Ordering::SeqCst);
            }
        });

        let result = attach_direct_with(fake.host(), store.path(), options(10_000, &memory), diag, &|| {
            cancelled.load(Ordering::SeqCst)
        });

        assert!(matches!(result, Err(UsbError::Cancelled(_))));
        fake.assert_everything_released();
        fake.assert_quiet();
    }

    #[test]
    fn udids_follow_the_usbmuxd_form() {
        assert_eq!(udid_from_serial(SERIAL), UDID);
        let older = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(udid_from_serial(older), older);
        assert_eq!(udid_from_serial("short"), "short");
    }

    #[test]
    fn pair_records_are_one_file_per_udid() {
        let store = TempDir::new();
        let records = DirectPairRecords::new(store.path(), Some(UDID)).unwrap();
        assert_eq!(records.path(), store.path().join(format!("{UDID}.pairrecord")));
        assert!(records.can_pair());
        assert!(records.load().unwrap().is_none());

        let record = crate::lockdown::plist_channel::scripted::pair_record();
        records.save(record).unwrap();
        assert_eq!(records.load().unwrap().as_ref(), Some(record));
        records.save(record).unwrap();
        let names: Vec<_> = std::fs::read_dir(store.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(format!("{UDID}.pairrecord"))]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(records.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let other = DirectPairRecords::new(store.path(), Some("0123456789abcdef0123456789abcdef01234567")).unwrap();
        assert!(other.load().unwrap().is_none());

        records.clear().unwrap();
        records.clear().unwrap();
        assert!(records.load().unwrap().is_none());
    }

    #[test]
    fn pair_record_names_must_be_safe_file_names() {
        let store = TempDir::new();
        assert!(matches!(
            DirectPairRecords::new(store.path(), Some("../escape")),
            Err(UsbError::InvalidArgument(_))
        ));
        assert!(matches!(
            DirectPairRecords::new(store.path(), Some("")),
            Err(UsbError::InvalidArgument(_))
        ));
        let unknown = DirectPairRecords::new(store.path(), None).unwrap();
        assert_eq!(unknown.path(), store.path().join("iphone.pairrecord"));
    }

    #[test]
    fn a_damaged_pair_record_is_an_error() {
        let store = TempDir::new();
        let records = DirectPairRecords::new(store.path(), Some(UDID)).unwrap();
        std::fs::create_dir_all(store.path()).unwrap();
        std::fs::write(records.path(), b"not a record").unwrap();
        assert!(records.load().is_err());
        let mut text = String::new();
        std::fs::File::open(records.path())
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "not a record");
    }

    #[derive(Default)]
    struct Ch341State {
        writes: Vec<(u8, Vec<u8>)>,
        reads: VecDeque<Result<Option<Vec<u8>>, UsbError>>,
        write_results: VecDeque<Result<(), UsbError>>,
        read_requests: Vec<(u8, usize)>,
        control_outs: Vec<(u8, u8, u16, u16)>,
        claimed: Vec<u8>,
        releases: u32,
        closes: u32,
        listed: bool,
        open_error: Option<UsbError>,
    }

    struct FakeCh341(Mutex<Ch341State>);

    impl FakeCh341 {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new(Ch341State {
                listed: true,
                ..Ch341State::default()
            })))
        }
    }

    struct Ch341Host(Arc<FakeCh341>);
    struct Ch341Handle(Arc<FakeCh341>);
    struct Ch341Interface(Arc<FakeCh341>);

    impl UsbHost for Ch341Host {
        fn devices(&self) -> Result<Vec<UsbDeviceInfo>, UsbError> {
            let mut devices = vec![UsbDeviceInfo {
                key: "1-3".into(),
                vendor_id: 0x1a86,
                product_id: 0x5523,
                serial: None,
                device_class: 0xff,
            }];
            if self.0.0.lock().listed {
                devices.push(UsbDeviceInfo {
                    key: "1-4".into(),
                    vendor_id: CH341_VENDOR_ID,
                    product_id: CH341_PRODUCT_ID,
                    serial: None,
                    device_class: 0xff,
                });
            }
            Ok(devices)
        }

        fn open(&self, device: &UsbDeviceInfo) -> Result<Arc<dyn UsbDeviceHandle>, UsbError> {
            assert_eq!(device.key, "1-4");
            if let Some(error) = self.0.0.lock().open_error.take() {
                return Err(error);
            }
            Ok(Arc::new(Ch341Handle(self.0.clone())))
        }
    }

    impl UsbDeviceHandle for Ch341Handle {
        fn info(&self) -> UsbDeviceInfo {
            unreachable!()
        }

        fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError> {
            Ok(vec![UsbConfigurationDesc {
                value: 1,
                interfaces: vec![interface(
                    0,
                    0,
                    0xff,
                    0x01,
                    0x02,
                    vec![
                        UsbEndpointDesc {
                            address: 0x82,
                            attributes: BULK,
                            max_packet_size: 32,
                        },
                        UsbEndpointDesc {
                            address: 0x02,
                            attributes: BULK,
                            max_packet_size: 32,
                        },
                        UsbEndpointDesc {
                            address: 0x81,
                            attributes: INTERRUPT,
                            max_packet_size: 8,
                        },
                    ],
                )],
                raw: Vec::new(),
            }])
        }

        fn active_configuration(&self) -> Result<u8, UsbError> {
            Ok(1)
        }

        fn set_configuration(&self, _value: u8) -> Result<(), UsbError> {
            Ok(())
        }

        fn control_in(&self, _: u8, _: u8, _: u16, _: u16, _: usize, _: u64) -> Result<Vec<u8>, UsbError> {
            unreachable!()
        }

        fn control_out(
            &self,
            request_type: u8,
            request: u8,
            value: u16,
            index: u16,
            data: &[u8],
            timeout_millis: u64,
        ) -> Result<(), UsbError> {
            assert!(data.is_empty());
            assert_eq!(timeout_millis, 200);
            self.0.0.lock().control_outs.push((request_type, request, value, index));
            Ok(())
        }

        fn claim_interface(&self, number: u8) -> Result<Arc<dyn UsbInterfaceHandle>, UsbError> {
            self.0.0.lock().claimed.push(number);
            Ok(Arc::new(Ch341Interface(self.0.clone())))
        }

        fn close(&self) {
            self.0.0.lock().closes += 1;
        }
    }

    impl UsbInterfaceHandle for Ch341Interface {
        fn set_alt_setting(&self, _alternate_setting: u8) -> Result<(), UsbError> {
            Ok(())
        }

        fn bulk_out(&self, endpoint: u8, data: &[u8], _timeout_millis: u64) -> Result<(), UsbError> {
            let mut state = self.0.0.lock();
            state.writes.push((endpoint, data.to_vec()));
            state.write_results.pop_front().unwrap_or(Ok(()))
        }

        fn bulk_in(&self, endpoint: u8, max_len: usize, _timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            let mut state = self.0.0.lock();
            state.read_requests.push((endpoint, max_len));
            state.reads.pop_front().unwrap_or(Ok(None))
        }

        fn interrupt_in(&self, _: u8, _: usize, _: u64) -> Result<Option<Vec<u8>>, UsbError> {
            unreachable!()
        }

        fn release(&self) {
            self.0.0.lock().releases += 1;
        }
    }

    #[test]
    fn ch341_pipe_claims_the_bulk_interface_and_carries_an_i2c_read() {
        let fake = FakeCh341::new();
        {
            let mut state = fake.0.lock();
            state.reads.push_back(Ok(Some(vec![0x00, 0x92])));
            state.reads.push_back(Ok(Some(vec![0x34])));
        }
        let pipe = ch341_pipe(&Ch341Host(fake.clone())).unwrap();
        assert_eq!(pipe.input_endpoint().address, 0x82);
        assert_eq!(pipe.output_endpoint().address, 0x02);
        let transport = Ch341I2cTransport::new(pipe, Ch341I2cSpeed::Khz100, 1_000).unwrap();

        assert_eq!(transport.transaction(0x11, &[0x30], 2).unwrap(), [0x92, 0x34]);

        let state = fake.0.lock();
        assert_eq!(state.claimed, [0]);
        assert_eq!(
            state.writes,
            [
                (0x02, vec![0xaa, 0x61, 0x00]),
                (
                    0x02,
                    vec![
                        0xaa, 0x74, 0x80, 0x22, 0x80, 0x30, 0x74, 0x80, 0x23, 0xc1, 0xc0, 0x75, 0x00
                    ]
                ),
            ]
        );
        assert_eq!(state.read_requests, [(0x82, 5), (0x82, 3), (0x82, 2)]);
        assert_eq!(state.control_outs, [(0x02, 0x01, 0x0000, 0x82)]);
    }

    #[test]
    fn ch341_failures_clear_the_halt_and_keep_the_kotlin_errors() {
        let fake = FakeCh341::new();
        let pipe = open_ch341(&Ch341Host(fake.clone())).unwrap();

        fake.0.lock().write_results.push_back(Err(UsbError::ShortWrite {
            transferred: 1,
            total: 3,
        }));
        assert_eq!(
            pipe.bulk_out(&[1, 2, 3], 100),
            Err(I2cError::Protocol("CH341 bulk write transferred 1 of 3 bytes".into()))
        );
        assert!(fake.0.lock().control_outs.is_empty());

        fake.0
            .lock()
            .write_results
            .push_back(Err(UsbError::TimedOut("LIBUSB_ERROR_TIMEOUT".into())));
        assert_eq!(
            pipe.bulk_out(&[1], 100),
            Err(I2cError::DeviceUnavailable(
                "CH341 bulk write failed or timed out".into()
            ))
        );
        assert_eq!(fake.0.lock().control_outs, [(0x02, 0x01, 0x0000, 0x02)]);

        fake.0
            .lock()
            .reads
            .push_back(Err(UsbError::PermissionDenied("LIBUSB_ERROR_ACCESS".into())));
        assert_eq!(
            pipe.bulk_in(32, 100),
            Err(I2cError::PermissionDenied(
                "USB permission was denied during bulk read".into()
            ))
        );
        fake.0.lock().reads.push_back(Ok(Some(vec![7; 32])));
        assert_eq!(pipe.bulk_in(64, 100), Ok(Some(vec![7; 32])));
        assert_eq!(fake.0.lock().read_requests.last(), Some(&(0x82, 32)));

        assert_eq!(
            pipe.bulk_out(&[], 100),
            Err(I2cError::InvalidRequest("Bulk write data must not be empty".into()))
        );
        assert_eq!(
            pipe.bulk_in(1, 0),
            Err(I2cError::InvalidRequest(
                "Bulk transfer timeout must be positive".into()
            ))
        );

        pipe.close();
        pipe.close();
        assert_eq!(
            pipe.bulk_out(&[1], 100),
            Err(I2cError::DeviceUnavailable("CH341 USB session is closed".into()))
        );
        drop(pipe);
        let state = fake.0.lock();
        assert_eq!((state.releases, state.closes), (1, 1));
    }

    #[test]
    fn no_ch341_or_no_permission_gives_no_pipe() {
        let fake = FakeCh341::new();
        fake.0.lock().listed = false;
        assert!(ch341_pipe(&Ch341Host(fake.clone())).is_none());
        assert!(matches!(
            open_ch341(&Ch341Host(fake.clone())),
            Err(I2cError::DeviceUnavailable(_))
        ));

        fake.0.lock().listed = true;
        fake.0.lock().open_error = Some(UsbError::PermissionDenied("LIBUSB_ERROR_ACCESS".into()));
        assert!(matches!(
            open_ch341(&Ch341Host(fake.clone())),
            Err(I2cError::PermissionDenied(message)) if message == "USB permission has not been granted"
        ));
    }
}
