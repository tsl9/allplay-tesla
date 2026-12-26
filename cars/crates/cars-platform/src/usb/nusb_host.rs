// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use cars_usb::{
    UsbConfigurationDesc, UsbDeviceHandle, UsbDeviceInfo, UsbEndpointDesc, UsbError, UsbHost, UsbInterfaceDesc,
    UsbInterfaceHandle,
};
use nusb::descriptors::ConfigurationDescriptor;
use nusb::transfer::{
    Buffer, Bulk, BulkOrInterrupt, Completion, ControlIn, ControlOut, ControlType, Direction, In, Interrupt, Out,
    Recipient, TransferError,
};
use nusb::{Endpoint, ErrorKind, MaybeFuture};
use parking_lot::Mutex;

const WAIT_SLICE: Duration = Duration::from_millis(100);
const CANCEL_GRACE: Duration = Duration::from_secs(1);
const REQUEST_TYPE_DIRECTION_IN: u8 = 0x80;

pub(crate) fn open() -> Result<Arc<dyn UsbHost>, UsbError> {
    Ok(Arc::new(NusbHost))
}

struct NusbHost;

impl UsbHost for NusbHost {
    fn devices(&self) -> Result<Vec<UsbDeviceInfo>, UsbError> {
        let devices = nusb::list_devices()
            .wait()
            .map_err(|e| map_error("could not list USB devices", e))?;
        Ok(devices.map(|device| device_info(&device)).collect())
    }

    fn open(&self, device: &UsbDeviceInfo) -> Result<Arc<dyn UsbDeviceHandle>, UsbError> {
        let found = nusb::list_devices()
            .wait()
            .map_err(|e| map_error("could not list USB devices", e))?
            .find(|candidate| {
                device_key(candidate) == device.key
                    && candidate.vendor_id() == device.vendor_id
                    && candidate.product_id() == device.product_id
            })
            .ok_or_else(|| UsbError::DeviceUnavailable(format!("USB device {} is no longer attached", device.key)))?;
        let info = device_info(&found);
        let handle = found
            .open()
            .wait()
            .map_err(|e| map_error(&format!("could not open USB device {}", info.key), e))?;
        Ok(Arc::new(NusbDevice {
            info,
            state: Mutex::new(DeviceState {
                device: Some(handle),
                interfaces: Vec::new(),
            }),
        }))
    }
}

fn device_key(device: &nusb::DeviceInfo) -> String {
    format!("{}:{:03}", device.bus_id(), device.device_address())
}

fn device_info(device: &nusb::DeviceInfo) -> UsbDeviceInfo {
    UsbDeviceInfo {
        key: device_key(device),
        vendor_id: device.vendor_id(),
        product_id: device.product_id(),
        serial: device.serial_number().map(str::to_owned),
        device_class: device.class(),
    }
}

fn describe_configurations<'a>(
    configurations: impl Iterator<Item = ConfigurationDescriptor<'a>>,
) -> Vec<UsbConfigurationDesc> {
    configurations.map(|c| describe_configuration(&c)).collect()
}

fn describe_configuration(configuration: &ConfigurationDescriptor<'_>) -> UsbConfigurationDesc {
    UsbConfigurationDesc {
        value: configuration.configuration_value(),
        interfaces: configuration
            .interface_alt_settings()
            .map(|interface| UsbInterfaceDesc {
                number: interface.interface_number(),
                alternate_setting: interface.alternate_setting(),
                class: interface.class(),
                subclass: interface.subclass(),
                protocol: interface.protocol(),
                endpoints: interface
                    .endpoints()
                    .map(|endpoint| UsbEndpointDesc {
                        address: endpoint.address(),
                        attributes: endpoint.attributes(),
                        max_packet_size: u16::try_from(endpoint.max_packet_size()).unwrap_or(u16::MAX),
                    })
                    .collect(),
            })
            .collect(),
        raw: configuration.as_bytes().to_vec(),
    }
}

fn split_request_type(request_type: u8) -> Result<(Direction, ControlType, Recipient), UsbError> {
    let direction = if request_type & REQUEST_TYPE_DIRECTION_IN != 0 {
        Direction::In
    } else {
        Direction::Out
    };
    let control_type = match (request_type >> 5) & 0x03 {
        0 => ControlType::Standard,
        1 => ControlType::Class,
        2 => ControlType::Vendor,
        _ => {
            return Err(UsbError::InvalidArgument(format!(
                "reserved control request type in 0x{request_type:02x}"
            )));
        }
    };
    let recipient = match request_type & 0x1f {
        0 => Recipient::Device,
        1 => Recipient::Interface,
        2 => Recipient::Endpoint,
        3 => Recipient::Other,
        _ => {
            return Err(UsbError::InvalidArgument(format!(
                "reserved control recipient in 0x{request_type:02x}"
            )));
        }
    };
    Ok((direction, control_type, recipient))
}

fn map_error(context: &str, error: nusb::Error) -> UsbError {
    let message = format!("{context}: {error}");
    match error.kind() {
        ErrorKind::PermissionDenied => UsbError::PermissionDenied(message),
        ErrorKind::Disconnected | ErrorKind::NotFound | ErrorKind::Busy => UsbError::DeviceUnavailable(message),
        ErrorKind::Unsupported => UsbError::Unsupported(message),
        _ => UsbError::Protocol(message),
    }
}

fn map_lookup_error(context: &str, error: nusb::Error) -> UsbError {
    if error.kind() == ErrorKind::NotFound {
        UsbError::InvalidArgument(format!("{context}: {error}"))
    } else {
        map_error(context, error)
    }
}

fn map_transfer_error(context: &str, error: TransferError) -> UsbError {
    let message = format!("{context}: {error}");
    match error {
        TransferError::Cancelled => UsbError::TimedOut(message),
        TransferError::Disconnected => UsbError::DeviceUnavailable(message),
        TransferError::InvalidArgument => UsbError::InvalidArgument(message),
        TransferError::Stall | TransferError::Fault | TransferError::Unknown(_) => UsbError::Protocol(message),
    }
}

struct DeviceState {
    device: Option<nusb::Device>,
    interfaces: Vec<Weak<NusbInterface>>,
}

struct NusbDevice {
    info: UsbDeviceInfo,
    state: Mutex<DeviceState>,
}

impl NusbDevice {
    fn device(&self) -> Result<nusb::Device, UsbError> {
        self.state
            .lock()
            .device
            .clone()
            .ok_or_else(|| UsbError::DeviceUnavailable(format!("USB device {} is closed", self.info.key)))
    }
}

impl UsbDeviceHandle for NusbDevice {
    fn info(&self) -> UsbDeviceInfo {
        self.info.clone()
    }

    fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError> {
        Ok(describe_configurations(self.device()?.configurations()))
    }

    fn active_configuration(&self) -> Result<u8, UsbError> {
        let device = self.device()?;
        match device.active_configuration() {
            Ok(configuration) => Ok(configuration.configuration_value()),
            Err(error) if error.to_string() == "device is not configured" => Ok(0),
            Err(error) => Err(UsbError::Protocol(error.to_string())),
        }
    }

    fn set_configuration(&self, value: u8) -> Result<(), UsbError> {
        let device = self.device()?;
        // Linux refuses SETCONFIGURATION while any interface of the active configuration has a driver bound.
        if let Ok(active) = device.active_configuration() {
            for interface in active.interfaces() {
                let _ = device.detach_kernel_driver(interface.interface_number());
            }
        }
        device
            .set_configuration(value)
            .wait()
            .map_err(|e| map_lookup_error(&format!("could not set USB configuration {value}"), e))
    }

    fn control_in(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: usize,
        timeout_millis: u64,
    ) -> Result<Vec<u8>, UsbError> {
        let (direction, control_type, recipient) = split_request_type(request_type)?;
        if direction != Direction::In {
            return Err(UsbError::InvalidArgument(format!(
                "control_in needs a device-to-host request type, got 0x{request_type:02x}"
            )));
        }
        let length = u16::try_from(length)
            .map_err(|_| UsbError::InvalidArgument(format!("control transfer length {length} exceeds 65535")))?;
        self.device()?
            .control_in(
                ControlIn {
                    control_type,
                    recipient,
                    request,
                    value,
                    index,
                    length,
                },
                Duration::from_millis(timeout_millis),
            )
            .wait()
            .map_err(|e| map_transfer_error(&format!("USB control IN request 0x{request:02x} failed"), e))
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
        let (direction, control_type, recipient) = split_request_type(request_type)?;
        if direction != Direction::Out {
            return Err(UsbError::InvalidArgument(format!(
                "control_out needs a host-to-device request type, got 0x{request_type:02x}"
            )));
        }
        if u16::try_from(data.len()).is_err() {
            return Err(UsbError::InvalidArgument(format!(
                "control transfer length {} exceeds 65535",
                data.len()
            )));
        }
        self.device()?
            .control_out(
                ControlOut {
                    control_type,
                    recipient,
                    request,
                    value,
                    index,
                    data,
                },
                Duration::from_millis(timeout_millis),
            )
            .wait()
            .map_err(|e| map_transfer_error(&format!("USB control OUT request 0x{request:02x} failed"), e))
    }

    fn claim_interface(&self, number: u8) -> Result<Arc<dyn UsbInterfaceHandle>, UsbError> {
        let device = self.device()?;
        let claimed = device
            .detach_and_claim_interface(number)
            .wait()
            .map_err(|e| map_lookup_error(&format!("could not claim USB interface {number}"), e))?;
        let interface = Arc::new(NusbInterface {
            number,
            released: AtomicBool::new(false),
            state: Mutex::new(InterfaceState {
                interface: Some(claimed),
                endpoints: EndpointSet::default(),
            }),
        });
        let mut state = self.state.lock();
        if state.device.is_none() {
            drop(state);
            interface.release();
            return Err(UsbError::DeviceUnavailable(format!(
                "USB device {} is closed",
                self.info.key
            )));
        }
        state.interfaces.retain(|weak| weak.strong_count() > 0);
        state.interfaces.push(Arc::downgrade(&interface));
        Ok(interface)
    }

    fn close(&self) {
        let interfaces = {
            let mut state = self.state.lock();
            if state.device.take().is_none() {
                return;
            }
            std::mem::take(&mut state.interfaces)
        };
        for interface in interfaces.iter().filter_map(Weak::upgrade) {
            interface.release();
        }
    }
}

type Shared<T> = Arc<Mutex<T>>;

#[derive(Default)]
struct EndpointSet {
    bulk_in: HashMap<u8, Shared<InEndpoint<Bulk>>>,
    interrupt_in: HashMap<u8, Shared<InEndpoint<Interrupt>>>,
    bulk_out: HashMap<u8, Shared<OutEndpoint>>,
}

impl EndpointSet {
    fn shut_down(self) {
        for endpoint in self.bulk_in.into_values() {
            endpoint.lock().shut_down();
        }
        for endpoint in self.interrupt_in.into_values() {
            endpoint.lock().shut_down();
        }
        for endpoint in self.bulk_out.into_values() {
            endpoint.lock().shut_down();
        }
    }
}

struct InterfaceState {
    interface: Option<nusb::Interface>,
    endpoints: EndpointSet,
}

struct NusbInterface {
    number: u8,
    released: AtomicBool,
    state: Mutex<InterfaceState>,
}

impl NusbInterface {
    fn released_error(&self) -> UsbError {
        UsbError::DeviceUnavailable(format!("USB interface {} was released", self.number))
    }

    fn endpoint<T>(
        &self,
        address: u8,
        select: impl FnOnce(&mut EndpointSet) -> &mut HashMap<u8, Shared<T>>,
        create: impl FnOnce(&nusb::Interface) -> Result<T, nusb::Error>,
    ) -> Result<Shared<T>, UsbError> {
        let mut state = self.state.lock();
        let state = &mut *state;
        let Some(interface) = state.interface.as_ref() else {
            return Err(self.released_error());
        };
        let map = select(&mut state.endpoints);
        if let Some(endpoint) = map.get(&address) {
            return Ok(endpoint.clone());
        }
        let endpoint = Arc::new(Mutex::new(create(interface).map_err(|e| {
            map_lookup_error(
                &format!(
                    "could not open endpoint 0x{address:02x} on USB interface {}",
                    self.number
                ),
                e,
            )
        })?));
        map.insert(address, endpoint.clone());
        Ok(endpoint)
    }

    fn read_in<T: BulkOrInterrupt>(
        &self,
        endpoint: Shared<InEndpoint<T>>,
        max_len: usize,
        timeout_millis: u64,
    ) -> Result<Option<Vec<u8>>, UsbError> {
        endpoint.lock().read(max_len, timeout_millis, &self.released)
    }
}

impl UsbInterfaceHandle for NusbInterface {
    fn set_alt_setting(&self, alternate_setting: u8) -> Result<(), UsbError> {
        let mut state = self.state.lock();
        let Some(interface) = state.interface.as_ref() else {
            return Err(self.released_error());
        };
        let interface = interface.clone();
        let endpoints = std::mem::take(&mut state.endpoints);
        drop(state);
        endpoints.shut_down();
        interface.set_alt_setting(alternate_setting).wait().map_err(|e| {
            map_lookup_error(
                &format!(
                    "could not set alternate setting {alternate_setting} on USB interface {}",
                    self.number
                ),
                e,
            )
        })
    }

    fn bulk_out(&self, endpoint: u8, data: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
        let shared = self.endpoint(
            endpoint,
            |set| &mut set.bulk_out,
            |interface| {
                interface
                    .endpoint::<Bulk, Out>(endpoint)
                    .map(|inner| OutEndpoint { endpoint: inner })
            },
        )?;
        let mut out = shared.lock();
        out.write(data, timeout_millis, &self.released)
    }

    fn bulk_in(&self, endpoint: u8, max_len: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        let shared = self.endpoint(
            endpoint,
            |set| &mut set.bulk_in,
            |interface| interface.endpoint::<Bulk, In>(endpoint).map(InEndpoint::new),
        )?;
        self.read_in(shared, max_len, timeout_millis)
    }

    fn interrupt_in(&self, endpoint: u8, max_len: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        let shared = self.endpoint(
            endpoint,
            |set| &mut set.interrupt_in,
            |interface| interface.endpoint::<Interrupt, In>(endpoint).map(InEndpoint::new),
        )?;
        self.read_in(shared, max_len, timeout_millis)
    }

    fn release(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        let (interface, endpoints) = {
            let mut state = self.state.lock();
            (state.interface.take(), std::mem::take(&mut state.endpoints))
        };
        endpoints.shut_down();
        drop(interface);
    }
}

impl Drop for NusbInterface {
    fn drop(&mut self) {
        self.release();
    }
}

fn wait_completion<T: BulkOrInterrupt, D: nusb::transfer::EndpointDirection>(
    endpoint: &mut Endpoint<T, D>,
    timeout: Duration,
    released: &AtomicBool,
) -> Result<Option<Completion>, ()> {
    let deadline = Instant::now().checked_add(timeout);
    loop {
        if released.load(Ordering::SeqCst) {
            return Err(());
        }
        let slice = deadline.map_or(WAIT_SLICE, |d| {
            d.saturating_duration_since(Instant::now()).min(WAIT_SLICE)
        });
        if let Some(completion) = endpoint.wait_next_complete(slice) {
            return Ok(Some(completion));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(None);
        }
    }
}

fn cancel_and_drain<T: BulkOrInterrupt, D: nusb::transfer::EndpointDirection>(
    endpoint: &mut Endpoint<T, D>,
) -> Option<Completion> {
    endpoint.cancel_all();
    let deadline = Instant::now() + CANCEL_GRACE;
    let mut last = None;
    while endpoint.pending() > 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Some(completion) = endpoint.wait_next_complete(remaining) {
            last = Some(completion);
        }
    }
    last
}

fn transfer_len(max_len: usize, max_packet_size: usize) -> Option<usize> {
    let packet = max_packet_size.max(1);
    let len = max_len.div_ceil(packet).checked_mul(packet)?;
    u32::try_from(len).ok()?;
    Some(len)
}

struct InEndpoint<T: BulkOrInterrupt> {
    endpoint: Endpoint<T, In>,
    leftover: Vec<u8>,
}

impl<T: BulkOrInterrupt> InEndpoint<T> {
    fn new(endpoint: Endpoint<T, In>) -> Self {
        Self {
            endpoint,
            leftover: Vec::new(),
        }
    }

    fn address(&self) -> u8 {
        self.endpoint.endpoint_address()
    }

    fn read(
        &mut self,
        max_len: usize,
        timeout_millis: u64,
        released: &AtomicBool,
    ) -> Result<Option<Vec<u8>>, UsbError> {
        if max_len == 0 {
            return Err(UsbError::InvalidArgument("USB read length must be positive".into()));
        }
        if !self.leftover.is_empty() {
            let take = max_len.min(self.leftover.len());
            let rest = self.leftover.split_off(take);
            return Ok(Some(std::mem::replace(&mut self.leftover, rest)));
        }
        if self.endpoint.pending() == 0 {
            let len = transfer_len(max_len, self.endpoint.max_packet_size())
                .ok_or_else(|| UsbError::InvalidArgument(format!("USB read length {max_len} is too large")))?;
            let buffer = self.endpoint.allocate(len);
            self.endpoint.submit(buffer);
        }
        let address = self.address();
        let completion = wait_completion(&mut self.endpoint, Duration::from_millis(timeout_millis), released)
            .map_err(|()| UsbError::DeviceUnavailable(format!("USB endpoint 0x{address:02x} was released")))?;
        let Some(completion) = completion else {
            return Ok(None);
        };
        if let Err(error) = completion.status {
            let context = format!("USB read from endpoint 0x{address:02x} failed");
            return Err(match error {
                TransferError::Cancelled => UsbError::DeviceUnavailable(format!("{context}: {error}")),
                other => map_transfer_error(&context, other),
            });
        }
        let mut data: Vec<u8> = completion.buffer.iter().take(completion.actual_len).copied().collect();
        if data.len() > max_len {
            self.leftover = data.split_off(max_len);
        }
        Ok(Some(data))
    }

    fn shut_down(&mut self) {
        cancel_and_drain(&mut self.endpoint);
        self.leftover.clear();
    }
}

struct OutEndpoint {
    endpoint: Endpoint<Bulk, Out>,
}

impl OutEndpoint {
    fn write(&mut self, data: &[u8], timeout_millis: u64, released: &AtomicBool) -> Result<(), UsbError> {
        let address = self.endpoint.endpoint_address();
        if u32::try_from(data.len()).is_err() {
            return Err(UsbError::InvalidArgument(format!(
                "USB write of {} bytes is too large",
                data.len()
            )));
        }
        if self.endpoint.pending() > 0 {
            cancel_and_drain(&mut self.endpoint);
            if self.endpoint.pending() > 0 {
                return Err(UsbError::TimedOut(format!(
                    "an earlier USB write to endpoint 0x{address:02x} is still pending"
                )));
            }
        }
        self.endpoint.submit(Buffer::from(data));
        let waited = wait_completion(&mut self.endpoint, Duration::from_millis(timeout_millis), released);
        let completion = match waited {
            Ok(Some(completion)) => completion,
            Ok(None) => match cancel_and_drain(&mut self.endpoint) {
                Some(completion) if completion.status.is_ok() && completion.actual_len == data.len() => {
                    return Ok(());
                }
                _ => {
                    return Err(UsbError::TimedOut(format!(
                        "USB write to endpoint 0x{address:02x} timed out after {timeout_millis} ms"
                    )));
                }
            },
            Err(()) => {
                cancel_and_drain(&mut self.endpoint);
                return Err(UsbError::DeviceUnavailable(format!(
                    "USB endpoint 0x{address:02x} was released"
                )));
            }
        };
        if let Err(error) = completion.status {
            return Err(map_transfer_error(
                &format!("USB write to endpoint 0x{address:02x} failed"),
                error,
            ));
        }
        if completion.actual_len != data.len() {
            return Err(UsbError::ShortWrite {
                transferred: completion.actual_len,
                total: data.len(),
            });
        }
        Ok(())
    }

    fn shut_down(&mut self) {
        cancel_and_drain(&mut self.endpoint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rustfmt::skip]
    const INTEL_AX200_BLUETOOTH: &[u8] = &[
        0x09, 0x02, 0xc8, 0x00, 0x02, 0x01, 0x00, 0xe0, 0x32,
        0x09, 0x04, 0x00, 0x00, 0x03, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x81, 0x03, 0x40, 0x00, 0x01,
        0x07, 0x05, 0x02, 0x02, 0x40, 0x00, 0x01,
        0x07, 0x05, 0x82, 0x02, 0x40, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x00, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x00, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x00, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x01, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x09, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x09, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x02, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x11, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x11, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x03, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x19, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x19, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x04, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x21, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x21, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x05, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x31, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x31, 0x00, 0x01,
        0x09, 0x04, 0x01, 0x06, 0x02, 0xe0, 0x01, 0x01, 0x00,
        0x07, 0x05, 0x03, 0x01, 0x3f, 0x00, 0x01,
        0x07, 0x05, 0x83, 0x01, 0x3f, 0x00, 0x01,
    ];

    #[rustfmt::skip]
    const APPLE_MAGIC_KEYBOARD: &[u8] = &[
        0x09, 0x02, 0x3b, 0x00, 0x02, 0x01, 0x04, 0xa0, 0xfa,
        0x09, 0x04, 0x00, 0x00, 0x01, 0x03, 0x00, 0x00, 0x05,
        0x09, 0x21, 0x10, 0x01, 0x00, 0x01, 0x22, 0x53, 0x00,
        0x07, 0x05, 0x81, 0x03, 0x10, 0x00, 0x08,
        0x09, 0x04, 0x01, 0x00, 0x01, 0x03, 0x01, 0x01, 0x06,
        0x09, 0x21, 0x10, 0x01, 0x21, 0x01, 0x22, 0xcf, 0x00,
        0x07, 0x05, 0x82, 0x03, 0x10, 0x00, 0x08,
    ];

    #[rustfmt::skip]
    const IPHONE_STYLE_CONFIGURATIONS: [&[u8]; 4] = [
        &[
            0x09, 0x02, 0x27, 0x00, 0x01, 0x01, 0x01, 0xc0, 0xfa,
            0x09, 0x04, 0x00, 0x00, 0x03, 0x06, 0x01, 0x01, 0x02,
            0x07, 0x05, 0x02, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x81, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x83, 0x03, 0x40, 0x00, 0x0a,
        ],
        &[
            0x09, 0x02, 0x34, 0x00, 0x02, 0x02, 0x00, 0xc0, 0xfa,
            0x09, 0x04, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00,
            0x09, 0x24, 0x01, 0x00, 0x01, 0x09, 0x00, 0x01, 0x01,
            0x09, 0x04, 0x01, 0x00, 0x00, 0x01, 0x02, 0x00, 0x00,
            0x09, 0x04, 0x01, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00,
            0x07, 0x05, 0x84, 0x05, 0xc0, 0x00, 0x01,
        ],
        &[
            0x09, 0x02, 0x3e, 0x00, 0x02, 0x03, 0x00, 0xc0, 0xfa,
            0x09, 0x04, 0x00, 0x00, 0x03, 0x06, 0x01, 0x01, 0x02,
            0x07, 0x05, 0x02, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x81, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x83, 0x03, 0x40, 0x00, 0x0a,
            0x09, 0x04, 0x01, 0x00, 0x02, 0xff, 0xfe, 0x02, 0x00,
            0x07, 0x05, 0x04, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x85, 0x02, 0x00, 0x02, 0x00,
        ],
        &[
            0x09, 0x02, 0x67, 0x00, 0x03, 0x04, 0x00, 0xc0, 0xfa,
            0x09, 0x04, 0x00, 0x00, 0x03, 0x06, 0x01, 0x01, 0x02,
            0x07, 0x05, 0x02, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x81, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x83, 0x03, 0x40, 0x00, 0x0a,
            0x09, 0x04, 0x01, 0x00, 0x02, 0xff, 0xfe, 0x02, 0x00,
            0x07, 0x05, 0x04, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x85, 0x02, 0x00, 0x02, 0x00,
            0x09, 0x04, 0x02, 0x00, 0x00, 0x0a, 0x00, 0x01, 0x00,
            0x05, 0x24, 0x00, 0x10, 0x01,
            0x09, 0x04, 0x02, 0x01, 0x02, 0x0a, 0x00, 0x01, 0x00,
            0x07, 0x05, 0x06, 0x02, 0x00, 0x02, 0x00,
            0x07, 0x05, 0x86, 0x02, 0x00, 0x02, 0x00,
            0x04, 0x24, 0x77, 0x01,
        ],
    ];

    fn parse(raw: &[u8]) -> UsbConfigurationDesc {
        describe_configuration(&ConfigurationDescriptor::new(raw).unwrap())
    }

    fn endpoint(address: u8, attributes: u8, max_packet_size: u16) -> UsbEndpointDesc {
        UsbEndpointDesc {
            address,
            attributes,
            max_packet_size,
        }
    }

    #[test]
    fn parses_alternate_settings_of_captured_bluetooth_controller() {
        let config = parse(INTEL_AX200_BLUETOOTH);
        assert_eq!(config.value, 1);
        assert_eq!(config.raw, INTEL_AX200_BLUETOOTH);
        assert_eq!(config.interfaces.len(), 8);

        let first = &config.interfaces[0];
        assert_eq!((first.number, first.alternate_setting), (0, 0));
        assert_eq!((first.class, first.subclass, first.protocol), (0xe0, 0x01, 0x01));
        assert_eq!(
            first.endpoints,
            vec![
                endpoint(0x81, 0x03, 64),
                endpoint(0x02, 0x02, 64),
                endpoint(0x82, 0x02, 64)
            ]
        );

        let sizes = [0, 9, 17, 25, 33, 49, 63];
        for (alt, size) in sizes.iter().enumerate() {
            let interface = &config.interfaces[alt + 1];
            assert_eq!(interface.number, 1);
            assert_eq!(usize::from(interface.alternate_setting), alt);
            assert_eq!(
                interface.endpoints,
                vec![endpoint(0x03, 0x01, *size), endpoint(0x83, 0x01, *size)]
            );
        }
    }

    #[test]
    fn keeps_class_specific_descriptors_of_captured_keyboard_in_raw() {
        let config = parse(APPLE_MAGIC_KEYBOARD);
        assert_eq!(config.value, 1);
        assert_eq!(config.raw, APPLE_MAGIC_KEYBOARD);
        assert_eq!(config.raw.windows(2).filter(|w| w == &[0x09, 0x21]).count(), 2);
        assert_eq!(config.interfaces.len(), 2);
        assert_eq!(config.interfaces[0].endpoints, vec![endpoint(0x81, 0x03, 16)]);
        assert_eq!(
            (
                config.interfaces[1].number,
                config.interfaces[1].class,
                config.interfaces[1].subclass
            ),
            (1, 0x03, 0x01)
        );
        assert_eq!(config.interfaces[1].endpoints, vec![endpoint(0x82, 0x03, 16)]);
    }

    #[test]
    fn parses_every_configuration_of_a_multi_configuration_device() {
        let configs = describe_configurations(
            IPHONE_STYLE_CONFIGURATIONS
                .iter()
                .map(|raw| ConfigurationDescriptor::new(raw).unwrap()),
        );
        assert_eq!(configs.iter().map(|c| c.value).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        for (config, raw) in configs.iter().zip(IPHONE_STYLE_CONFIGURATIONS) {
            assert_eq!(config.raw, raw);
        }

        let audio = &configs[1];
        assert_eq!(
            audio
                .interfaces
                .iter()
                .map(|i| (i.number, i.alternate_setting, i.endpoints.len()))
                .collect::<Vec<_>>(),
            vec![(0, 0, 0), (1, 0, 0), (1, 1, 1)]
        );
        assert_eq!(audio.interfaces[2].endpoints, vec![endpoint(0x84, 0x05, 192)]);

        let usbmux = &configs[2].interfaces[1];
        assert_eq!((usbmux.class, usbmux.subclass, usbmux.protocol), (0xff, 0xfe, 0x02));

        let ncm = &configs[3];
        assert_eq!(ncm.interfaces.len(), 4);
        let data = &ncm.interfaces[2..];
        assert_eq!(
            data.iter()
                .map(|i| (i.number, i.alternate_setting, i.class))
                .collect::<Vec<_>>(),
            vec![(2, 0, 0x0a), (2, 1, 0x0a)]
        );
        assert!(data[0].endpoints.is_empty());
        assert_eq!(
            data[1].endpoints,
            vec![endpoint(0x06, 0x02, 512), endpoint(0x86, 0x02, 512)]
        );
        assert_eq!(ncm.raw.last_chunk::<4>(), Some(&[0x04, 0x24, 0x77, 0x01]));
    }

    #[test]
    fn splits_request_type_into_direction_type_and_recipient() {
        assert!(matches!(
            split_request_type(0x80),
            Ok((Direction::In, ControlType::Standard, Recipient::Device))
        ));
        assert!(matches!(
            split_request_type(0x21),
            Ok((Direction::Out, ControlType::Class, Recipient::Interface))
        ));
        assert!(matches!(
            split_request_type(0xc0),
            Ok((Direction::In, ControlType::Vendor, Recipient::Device))
        ));
        assert!(matches!(
            split_request_type(0x42),
            Ok((Direction::Out, ControlType::Vendor, Recipient::Endpoint))
        ));
        assert!(matches!(
            split_request_type(0xa3),
            Ok((Direction::In, ControlType::Class, Recipient::Other))
        ));
        assert!(matches!(split_request_type(0x60), Err(UsbError::InvalidArgument(_))));
        assert!(matches!(split_request_type(0x04), Err(UsbError::InvalidArgument(_))));
    }

    #[test]
    fn rounds_in_transfers_up_to_whole_packets() {
        assert_eq!(transfer_len(65_536, 512), Some(65_536));
        assert_eq!(transfer_len(1, 512), Some(512));
        assert_eq!(transfer_len(513, 512), Some(1024));
        assert_eq!(transfer_len(10, 0), Some(10));
        assert_eq!(transfer_len(usize::MAX, 512), None);
    }

    #[test]
    fn maps_transfer_errors() {
        assert!(matches!(
            map_transfer_error("x", TransferError::Stall),
            UsbError::Protocol(_)
        ));
        assert!(matches!(
            map_transfer_error("x", TransferError::Cancelled),
            UsbError::TimedOut(_)
        ));
        assert!(matches!(
            map_transfer_error("x", TransferError::Disconnected),
            UsbError::DeviceUnavailable(_)
        ));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
    }

    #[test]
    #[ignore = "needs USB hardware"]
    fn usb_list() {
        let host = open().unwrap();
        let devices = host.devices().unwrap();
        println!("{} USB devices", devices.len());
        for info in devices {
            println!(
                "device {} {:04x}:{:04x} class 0x{:02x} serial {:?}",
                info.key, info.vendor_id, info.product_id, info.device_class, info.serial
            );
            let device = match host.open(&info) {
                Ok(device) => device,
                Err(error) => {
                    println!("  open failed: {error}");
                    continue;
                }
            };
            match device.active_configuration() {
                Ok(value) => println!("  active configuration {value}"),
                Err(error) => println!("  active configuration unknown: {error}"),
            }
            match device.control_in(0x80, 0x06, 0x0100, 0, 18, 1000) {
                Ok(descriptor) => println!("  GET_DESCRIPTOR(device) {}", hex(&descriptor)),
                Err(error) => println!("  GET_DESCRIPTOR(device) failed: {error}"),
            }
            match device.configurations() {
                Ok(configs) => {
                    for config in configs {
                        println!("  configuration {} ({} bytes)", config.value, config.raw.len());
                        for interface in &config.interfaces {
                            println!(
                                "    interface {} alt {} class {:02x}/{:02x}/{:02x}",
                                interface.number,
                                interface.alternate_setting,
                                interface.class,
                                interface.subclass,
                                interface.protocol
                            );
                            for ep in &interface.endpoints {
                                println!(
                                    "      endpoint 0x{:02x} attributes 0x{:02x} max packet {}",
                                    ep.address, ep.attributes, ep.max_packet_size
                                );
                            }
                        }
                        println!("    raw {}", hex(&config.raw));
                    }
                }
                Err(error) => println!("  configurations failed: {error}"),
            }
            device.close();
        }
    }
}
