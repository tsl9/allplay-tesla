// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/platform/windows/WindowsBluetooth.kt).

use std::io;
use std::ptr;
use std::sync::Arc;

use parking_lot::Mutex;
use windows_sys::Win32::Devices::Bluetooth::{
    AF_BTH, BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BLUETOOTH_FIND_RADIO_PARAMS, BLUETOOTH_RADIO_INFO,
    BTHPROTO_RFCOMM, BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
    BluetoothFindNextDevice, BluetoothFindRadioClose, BluetoothGetRadioInfo, HBLUETOOTH_DEVICE_FIND,
    HBLUETOOTH_RADIO_FIND, SOCKADDR_BTH,
};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Networking::WinSock::{
    INVALID_SOCKET, POLLRDNORM, SD_BOTH, SOCK_STREAM, SOCKADDR, SOCKET, SOCKET_ERROR, WSADATA, WSAGetLastError,
    WSAPOLLFD, WSAPoll, WSAStartup, closesocket, connect, recv, send, shutdown, socket,
};
use windows_sys::core::GUID;

use super::{Bluetooth, PairedDevice, PairingObserver, RfcommLink};

const RADIO_PARAMS_SIZE: u32 = size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32;
const RADIO_INFO_SIZE: u32 = size_of::<BLUETOOTH_RADIO_INFO>() as u32;
const DEVICE_INFO_SIZE: u32 = size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
const DEVICE_SEARCH_SIZE: u32 = size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32;
const SOCKADDR_BTH_SIZE: i32 = size_of::<SOCKADDR_BTH>() as i32;
const WINSOCK_VERSION: u16 = 0x0202;
const POLL_MILLIS: i32 = 100;

const _: () = assert!(RADIO_PARAMS_SIZE == 4);
const _: () = assert!(SOCKADDR_BTH_SIZE == 30);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(RADIO_INFO_SIZE == 520 && DEVICE_INFO_SIZE == 560 && DEVICE_SEARCH_SIZE == 40);

static WINSOCK_STARTED: Mutex<bool> = Mutex::new(false);

pub(crate) fn open() -> io::Result<Arc<dyn Bluetooth>> {
    Ok(Arc::new(WindowsBluetooth))
}

struct WindowsBluetooth;

impl Bluetooth for WindowsBluetooth {
    fn radio_address(&self) -> io::Result<String> {
        let params = BLUETOOTH_FIND_RADIO_PARAMS {
            dwSize: RADIO_PARAMS_SIZE,
        };
        let mut radio: HANDLE = ptr::null_mut();
        // SAFETY: params is a live, sized BLUETOOTH_FIND_RADIO_PARAMS and radio is a valid out pointer.
        let find = unsafe { BluetoothFindFirstRadio(&params, &mut radio) };
        if find.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No Bluetooth radio is available",
            ));
        }
        let _find = RadioFind(find);
        let radio = OwnedHandle(radio);
        let mut info = BLUETOOTH_RADIO_INFO {
            dwSize: RADIO_INFO_SIZE,
            ..Default::default()
        };
        // SAFETY: radio.0 came from a successful BluetoothFindFirstRadio and is still open; info is zeroed with
        // dwSize set to its own size.
        let result = unsafe { BluetoothGetRadioInfo(radio.0, &mut info) };
        if result != 0 {
            return Err(io::Error::other(format!("BluetoothGetRadioInfo failed: {result}")));
        }
        // SAFETY: both union members are plain integers over the same zero-initialized bytes.
        Ok(format_address(unsafe { info.address.Anonymous.ullLong }))
    }

    fn paired_devices(&self) -> io::Result<Vec<PairedDevice>> {
        let params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
            dwSize: DEVICE_SEARCH_SIZE,
            fReturnAuthenticated: 1,
            fReturnRemembered: 1,
            fReturnConnected: 1,
            ..Default::default()
        };
        let mut info = empty_device_info();
        // SAFETY: params and info are live, zero-initialized and carry their own sizes in dwSize.
        let find = unsafe { BluetoothFindFirstDevice(&params, &mut info) };
        if find.is_null() {
            return Ok(Vec::new());
        }
        let find = DeviceFind(find);
        let mut devices = Vec::new();
        loop {
            devices.push(PairedDevice {
                name: wide_string(&info.szName),
                address: format_address(device_address(&info)),
                class_of_device: info.ulClassofDevice,
                connected: info.fConnected != 0,
            });
            info = empty_device_info();
            // SAFETY: find.0 is an open handle from BluetoothFindFirstDevice; info is zeroed with dwSize set.
            if unsafe { BluetoothFindNextDevice(find.0, &mut info) } == 0 {
                break;
            }
        }
        Ok(devices)
    }

    fn connect_rfcomm(
        &self,
        address: &str,
        service: uuid::Uuid,
        _on_pairing: PairingObserver,
    ) -> io::Result<Box<dyn RfcommLink>> {
        let bt_addr = parse_address(address)?;
        start_winsock()?;
        // SAFETY: Winsock is started; socket takes no pointers.
        let raw = unsafe { socket(i32::from(AF_BTH), SOCK_STREAM, BTHPROTO_RFCOMM as i32) };
        if raw == INVALID_SOCKET {
            return Err(wsa_error("RFCOMM socket failed", last_wsa_error()));
        }
        let link = RfcommSocket::new(raw);
        let sockaddr = SOCKADDR_BTH {
            addressFamily: AF_BTH,
            btAddr: bt_addr,
            serviceClassId: guid(service),
            port: 0,
        };
        // SAFETY: raw is an open socket owned by link; sockaddr is a live packed SOCKADDR_BTH and the length passed
        // is its exact size, checked at compile time to be 30 bytes.
        let result = unsafe { connect(raw, ptr::from_ref(&sockaddr).cast::<SOCKADDR>(), SOCKADDR_BTH_SIZE) };
        if result != 0 {
            let error = last_wsa_error();
            drop(link);
            return Err(wsa_error(&format!("RFCOMM connect to {address} failed"), error));
        }
        Ok(Box::new(link))
    }
}

struct RadioFind(HBLUETOOTH_RADIO_FIND);

impl Drop for RadioFind {
    fn drop(&mut self) {
        // SAFETY: self.0 is a non-null handle from BluetoothFindFirstRadio, closed only here.
        unsafe { BluetoothFindRadioClose(self.0) };
    }
}

struct DeviceFind(HBLUETOOTH_DEVICE_FIND);

impl Drop for DeviceFind {
    fn drop(&mut self) {
        // SAFETY: self.0 is a non-null handle from BluetoothFindFirstDevice, closed only here.
        unsafe { BluetoothFindDeviceClose(self.0) };
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: self.0 is a radio handle returned to us by BluetoothFindFirstRadio, closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn empty_device_info() -> BLUETOOTH_DEVICE_INFO {
    BLUETOOTH_DEVICE_INFO {
        dwSize: DEVICE_INFO_SIZE,
        ..Default::default()
    }
}

fn device_address(info: &BLUETOOTH_DEVICE_INFO) -> u64 {
    // SAFETY: both union members are plain integers over the same zero-initialized bytes.
    unsafe { info.Address.Anonymous.ullLong }
}

fn wide_string(chars: &[u16]) -> String {
    let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
    String::from_utf16_lossy(chars.get(..end).unwrap_or(chars))
}

fn start_winsock() -> io::Result<()> {
    let mut started = WINSOCK_STARTED.lock();
    if !*started {
        let mut data = WSADATA::default();
        // SAFETY: data is a live WSADATA for WSAStartup to fill.
        let result = unsafe { WSAStartup(WINSOCK_VERSION, &mut data) };
        if result != 0 {
            return Err(io::Error::other(format!("WSAStartup failed: {result}")));
        }
        *started = true;
    }
    Ok(())
}

fn last_wsa_error() -> i32 {
    // SAFETY: takes no arguments; reads this thread's last Winsock error.
    unsafe { WSAGetLastError() }
}

fn wsa_error(context: &str, code: i32) -> io::Error {
    io::Error::new(
        io::Error::from_raw_os_error(code).kind(),
        format!("{context}: WSA {code}"),
    )
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "RFCOMM link closed")
}

struct RfcommSocket {
    socket: SOCKET,
    state: Mutex<SocketState>,
}

#[derive(Default)]
struct SocketState {
    closed: bool,
    in_flight: u32,
    released: bool,
}

struct InFlight<'a>(&'a RfcommSocket);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.closed && state.in_flight == 0 {
            self.0.release(&mut state);
        }
    }
}

impl RfcommSocket {
    fn new(socket: SOCKET) -> Self {
        Self {
            socket,
            state: Mutex::new(SocketState::default()),
        }
    }

    fn enter(&self) -> io::Result<InFlight<'_>> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(closed_error());
        }
        state.in_flight += 1;
        Ok(InFlight(self))
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn release(&self, state: &mut SocketState) {
        if !state.released {
            state.released = true;
            // SAFETY: the socket is open (released was false) and no call is using it (in_flight is 0 or the
            // value is being dropped), so its handle cannot be reused under a pending call.
            unsafe { closesocket(self.socket) };
        }
    }

    fn wait_readable(&self) -> io::Result<()> {
        loop {
            if self.is_closed() {
                return Err(closed_error());
            }
            let mut fd = WSAPOLLFD {
                fd: self.socket,
                events: POLLRDNORM,
                revents: 0,
            };
            // SAFETY: fd is one live WSAPOLLFD and the count passed is 1; the socket stays open while in flight.
            let ready = unsafe { WSAPoll(&mut fd, 1, POLL_MILLIS) };
            if ready == SOCKET_ERROR {
                return Err(wsa_error("RFCOMM recv failed", last_wsa_error()));
            }
            if ready > 0 {
                return Ok(());
            }
        }
    }
}

impl RfcommLink for RfcommSocket {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let _op = self.enter()?;
        self.wait_readable()?;
        let len = i32::try_from(buf.len()).unwrap_or(i32::MAX);
        // SAFETY: buf is writable for len bytes (len <= buf.len()); the socket stays open while in flight.
        let count = unsafe { recv(self.socket, buf.as_mut_ptr(), len, 0) };
        if count < 0 {
            return Err(wsa_error("RFCOMM recv failed", last_wsa_error()));
        }
        Ok(usize::try_from(count).unwrap_or(0))
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let _op = self.enter()?;
        let mut sent = 0usize;
        while let Some(chunk) = data.get(sent..).filter(|rest| !rest.is_empty()) {
            let len = i32::try_from(chunk.len()).unwrap_or(i32::MAX);
            // SAFETY: chunk is readable for len bytes (len <= chunk.len()); the socket stays open while in flight.
            let count = unsafe { send(self.socket, chunk.as_ptr(), len, 0) };
            if count < 0 {
                return Err(wsa_error("RFCOMM send failed", last_wsa_error()));
            }
            sent += usize::try_from(count).unwrap_or(0);
        }
        Ok(())
    }

    fn close(&self) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        if state.in_flight == 0 {
            self.release(&mut state);
        } else {
            // SAFETY: the socket is still open because a call is in flight and release has not run.
            unsafe { shutdown(self.socket, SD_BOTH) };
        }
    }
}

impl Drop for RfcommSocket {
    fn drop(&mut self) {
        let socket = self.socket;
        let state = self.state.get_mut();
        if !state.released {
            state.released = true;
            // SAFETY: the socket is open (released was false) and &mut self rules out any call in flight.
            unsafe { closesocket(socket) };
        }
    }
}

fn format_address(value: u64) -> String {
    (0..6u32)
        .rev()
        .map(|i| format!("{:02X}", (value >> (i * 8)) & 0xff))
        .collect::<Vec<_>>()
        .join(":")
}

fn parse_address(address: &str) -> io::Result<u64> {
    address
        .split(':')
        .try_fold(0i64, |acc, part| {
            i64::from_str_radix(part, 16)
                .map(|byte| acc.wrapping_shl(8) | byte)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Invalid Bluetooth address: {address}"),
                    )
                })
        })
        .map(|value| value as u64)
}

fn guid(uuid: uuid::Uuid) -> GUID {
    GUID::from_u128(uuid.as_u128())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_survives_a_format_and_parse_round_trip() {
        let address = "AA:BB:CC:00:0E:F1";
        assert_eq!(0xAABBCC000EF1u64, parse_address(address).unwrap());
        assert_eq!(address, format_address(parse_address(address).unwrap()));
    }

    #[test]
    fn guid_stores_the_first_three_fields_little_endian() {
        let g = guid(uuid::Uuid::parse_str("00000000-deca-fade-deca-deafdecacafe").unwrap());
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&g.data1.to_le_bytes());
        bytes.extend_from_slice(&g.data2.to_le_bytes());
        bytes.extend_from_slice(&g.data3.to_le_bytes());
        bytes.extend_from_slice(&g.data4);
        let expected = [
            0x00, 0x00, 0x00, 0x00, 0xca, 0xde, 0xde, 0xfa, 0xde, 0xca, 0xde, 0xaf, 0xde, 0xca, 0xca, 0xfe,
        ];
        assert_eq!(expected.as_slice(), bytes.as_slice());
    }
}
