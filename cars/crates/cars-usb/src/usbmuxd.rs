// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use cars_core::DuplexStream;
use cars_plist::{Dict, Value};
use parking_lot::Mutex;
use x509_cert::Certificate;
use x509_cert::der::Decode;

use crate::{DeviceConnector, LockdownPairRecord, PairRecordSource, UsbError};

pub const USBMUXD_SOCKET_PATH: &str = "/var/run/usbmuxd";
pub const USBMUXD_TCP_PORT: u16 = 27015;

const HEADER_LEN: usize = 16;
const PROTOCOL_VERSION: u32 = 1;
const MESSAGE_PLIST: u32 = 8;
const MAX_MESSAGE_LEN: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT_MILLIS: u64 = 5_000;
const POLL_MILLIS: u64 = 100;
const MAX_PLIST_DEPTH: usize = 64;

const PROG_NAME: &str = "cars";
const CLIENT_VERSION: &str = concat!("cars-", env!("CARGO_PKG_VERSION"));
const LIB_USBMUX_VERSION: i64 = 3;

const RESULT_OK: i64 = 0;
const RESULT_BAD_COMMAND: i64 = 1;
const RESULT_BAD_DEVICE: i64 = 2;
const RESULT_CONNECTION_REFUSED: i64 = 3;
const RESULT_BAD_VERSION: i64 = 6;

const CONNECTION_TYPE_USB: &str = "USB";

/// Where the system usbmuxd listens.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum UsbmuxdAddr {
    UnixSocket(PathBuf),
    Tcp(SocketAddr),
}

impl Default for UsbmuxdAddr {
    /// The platform's usual address: /var/run/usbmuxd on Unix, 127.0.0.1:27015 on Windows.
    fn default() -> Self {
        if cfg!(windows) {
            UsbmuxdAddr::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, USBMUXD_TCP_PORT)))
        } else {
            UsbmuxdAddr::UnixSocket(PathBuf::from(USBMUXD_SOCKET_PATH))
        }
    }
}

impl std::fmt::Display for UsbmuxdAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UsbmuxdAddr::UnixSocket(path) => write!(f, "{}", path.display()),
            UsbmuxdAddr::Tcp(addr) => write!(f, "{addr}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UsbmuxdDevice {
    pub device_id: u32,
    pub udid: String,
    pub connection_type: String,
}

/// The iPhones usbmuxd sees over USB (network-attached ones are left out).
pub fn list_devices(addr: &UsbmuxdAddr) -> Result<Vec<UsbmuxdDevice>, UsbError> {
    let mut connection = Connection::open(addr, REQUEST_TIMEOUT_MILLIS)?;
    let response = connection.request("ListDevices", Dict::new(), REQUEST_TIMEOUT_MILLIS)?;
    check_result(&response, "ListDevices")?;
    let entries = response
        .get("DeviceList")
        .and_then(Value::as_array)
        .ok_or_else(|| UsbError::Protocol("usbmuxd ListDevices answer has no DeviceList".into()))?;
    let devices = entries
        .iter()
        .filter_map(parse_device)
        .filter(|device| device.connection_type == CONNECTION_TYPE_USB)
        .collect();
    Ok(devices)
}

/// The host identity usbmuxd uses in the pair records it owns.
pub fn read_buid(addr: &UsbmuxdAddr) -> Result<String, UsbError> {
    let mut connection = Connection::open(addr, REQUEST_TIMEOUT_MILLIS)?;
    let response = connection.request("ReadBUID", Dict::new(), REQUEST_TIMEOUT_MILLIS)?;
    check_result(&response, "ReadBUID")?;
    response
        .get("BUID")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| UsbError::Protocol("usbmuxd ReadBUID answer has no BUID".into()))
}

/// The pair record usbmuxd keeps for `udid`, or None when the phone was never paired with this host.
pub fn read_pair_record(addr: &UsbmuxdAddr, udid: &str) -> Result<Option<Dict>, UsbError> {
    let mut connection = Connection::open(addr, REQUEST_TIMEOUT_MILLIS)?;
    let mut fields = Dict::new();
    fields.insert("PairRecordID".into(), Value::String(udid.to_owned()));
    let response = connection.request("ReadPairRecord", fields, REQUEST_TIMEOUT_MILLIS)?;
    if result_number(&response) == Some(RESULT_BAD_DEVICE) {
        return Ok(None);
    }
    check_result(&response, "ReadPairRecord")?;
    let data = response
        .get("PairRecordData")
        .and_then(Value::as_data)
        .ok_or_else(|| UsbError::Protocol("usbmuxd ReadPairRecord answer has no PairRecordData".into()))?;
    match parse_plist(data)? {
        Value::Dict(record) => Ok(Some(record)),
        _ => Err(UsbError::Protocol("usbmuxd pair record is not a dictionary".into())),
    }
}

/// Opens a raw stream to `port` on the phone through usbmuxd.
pub fn connect(
    addr: &UsbmuxdAddr,
    device_id: u32,
    port: u16,
    timeout_millis: u64,
) -> Result<Arc<UsbmuxdStream>, UsbError> {
    let mut connection = Connection::open(addr, timeout_millis)?;
    let mut fields = Dict::new();
    fields.insert("DeviceID".into(), Value::Int(i64::from(device_id)));
    // usbmuxd reads PortNumber as a network-order u16 stored in a host integer, that is htons(port).
    fields.insert("PortNumber".into(), Value::Int(i64::from(port.to_be())));
    let response = connection.request("Connect", fields, timeout_millis)?;
    match result_number(&response) {
        Some(RESULT_OK) => {}
        Some(number) => return Err(result_error(number, &format!("Connect to port {port}"))),
        None => {
            return Err(UsbError::Protocol(
                "usbmuxd Connect answer is not a Result message".into(),
            ));
        }
    }
    connection.socket.set_read_timeout(None);
    Ok(Arc::new(UsbmuxdStream {
        socket: connection.socket,
        closed: AtomicBool::new(false),
    }))
}

/// Connects to ports on one phone through the system usbmuxd; each connect opens a new socket.
pub struct UsbmuxdConnector {
    addr: UsbmuxdAddr,
    device_id: u32,
    state: Mutex<ConnectorState>,
}

struct ConnectorState {
    closed: bool,
    streams: Vec<Weak<UsbmuxdStream>>,
}

impl UsbmuxdConnector {
    pub fn new(addr: UsbmuxdAddr, device_id: u32) -> Self {
        Self {
            addr,
            device_id,
            state: Mutex::new(ConnectorState {
                closed: false,
                streams: Vec::new(),
            }),
        }
    }

    pub fn device_id(&self) -> u32 {
        self.device_id
    }
}

impl DeviceConnector for UsbmuxdConnector {
    fn connect(&self, port: u16, timeout_millis: u64) -> Result<Arc<dyn DuplexStream>, UsbError> {
        if self.state.lock().closed {
            return Err(UsbError::DeviceUnavailable("usbmuxd connector is closed".into()));
        }
        let stream = connect(&self.addr, self.device_id, port, timeout_millis)?;
        let mut state = self.state.lock();
        if state.closed {
            drop(state);
            stream.close();
            return Err(UsbError::DeviceUnavailable("usbmuxd connector is closed".into()));
        }
        state.streams.retain(|weak| weak.strong_count() > 0);
        state.streams.push(Arc::downgrade(&stream));
        Ok(stream)
    }

    fn close(&self) {
        let streams = {
            let mut state = self.state.lock();
            state.closed = true;
            std::mem::take(&mut state.streams)
        };
        for stream in streams.iter().filter_map(Weak::upgrade) {
            stream.close();
        }
    }
}

/// The pair records usbmuxd owns for one phone. They are read only: pairing belongs to the OS.
pub struct SystemPairRecords {
    addr: UsbmuxdAddr,
    udid: String,
}

impl SystemPairRecords {
    pub fn new(addr: UsbmuxdAddr, udid: impl Into<String>) -> Self {
        Self {
            addr,
            udid: udid.into(),
        }
    }
}

impl PairRecordSource for SystemPairRecords {
    fn load(&self) -> Result<Option<LockdownPairRecord>, UsbError> {
        match read_pair_record(&self.addr, &self.udid)? {
            Some(record) => pair_record_from_dict(&record, || read_buid(&self.addr)).map(Some),
            None => Ok(None),
        }
    }

    fn save(&self, _record: &LockdownPairRecord) -> Result<(), UsbError> {
        Err(UsbError::Unsupported(
            "pair records belong to the system usbmuxd".into(),
        ))
    }

    fn clear(&self) -> Result<(), UsbError> {
        Err(UsbError::Unsupported(
            "pair records belong to the system usbmuxd".into(),
        ))
    }

    fn can_pair(&self) -> bool {
        false
    }
}

fn pair_record_from_dict(
    record: &Dict,
    read_buid: impl FnOnce() -> Result<String, UsbError>,
) -> Result<LockdownPairRecord, UsbError> {
    let text = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| UsbError::Protocol(format!("usbmuxd pair record has no {key}")))
    };
    let data = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_data)
            .ok_or_else(|| UsbError::Protocol(format!("usbmuxd pair record has no {key}")))
    };
    let host_id = text("HostID")?;
    let system_buid = match record.get("SystemBUID").and_then(Value::as_str) {
        Some(buid) => buid.to_owned(),
        None => read_buid()?,
    };
    let wifi_mac_address = text("WiFiMACAddress")?;
    let device_certificate_pem = data("DeviceCertificate")?;
    let device_public_key_pem = match record.get("DevicePublicKey").and_then(Value::as_data) {
        Some(key) if !key.is_empty() => key.to_vec(),
        _ => device_public_key_from_certificate(device_certificate_pem)?,
    };
    LockdownPairRecord::restore(
        host_id,
        &system_buid,
        wifi_mac_address,
        &device_public_key_pem,
        device_certificate_pem,
        data("HostPrivateKey")?,
        data("HostCertificate")?,
        data("RootPrivateKey")?,
        data("RootCertificate")?,
    )
}

/// System pair records carry no DevicePublicKey; the PKCS#1 key is the device certificate's subject key.
fn device_public_key_from_certificate(certificate: &[u8]) -> Result<Vec<u8>, UsbError> {
    let der = match pem::parse(certificate) {
        Ok(parsed) => parsed.contents().to_vec(),
        Err(_) => certificate.to_vec(),
    };
    let certificate = Certificate::from_der(&der)
        .map_err(|error| UsbError::Protocol(format!("usbmuxd pair record DeviceCertificate is invalid: {error}")))?;
    let key = certificate
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| UsbError::Protocol("usbmuxd pair record device key is not byte aligned".into()))?;
    let encoded = pem::encode_config(
        &pem::Pem::new("RSA PUBLIC KEY", key),
        pem::EncodeConfig::new().set_line_ending(pem::LineEnding::LF),
    );
    Ok(encoded.into_bytes())
}

fn parse_device(entry: &Value) -> Option<UsbmuxdDevice> {
    let properties = entry.get("Properties").and_then(Value::as_dict);
    let property = |key: &str| properties.and_then(|properties| properties.get(key));
    let device_id = property("DeviceID")
        .or_else(|| entry.get("DeviceID"))
        .and_then(Value::as_u64)
        .and_then(|id| u32::try_from(id).ok());
    let udid = property("SerialNumber").and_then(Value::as_str);
    let connection_type = property("ConnectionType").and_then(Value::as_str);
    match (device_id, udid, connection_type) {
        (Some(device_id), Some(udid), Some(connection_type)) => Some(UsbmuxdDevice {
            device_id,
            udid: udid.to_owned(),
            connection_type: connection_type.to_owned(),
        }),
        _ => {
            tracing::debug!("usbmuxd: skipping a device entry without DeviceID, SerialNumber or ConnectionType");
            None
        }
    }
}

fn result_number(response: &Dict) -> Option<i64> {
    if response.get("MessageType").and_then(Value::as_str) != Some("Result") {
        return None;
    }
    response.get("Number").and_then(Value::as_i64)
}

fn check_result(response: &Dict, context: &str) -> Result<(), UsbError> {
    match result_number(response) {
        Some(RESULT_OK) | None => Ok(()),
        Some(number) => Err(result_error(number, context)),
    }
}

fn result_error(number: i64, context: &str) -> UsbError {
    match number {
        RESULT_BAD_DEVICE => UsbError::DeviceUnavailable(format!(
            "usbmuxd {context}: the device is not attached (result {number})"
        )),
        RESULT_CONNECTION_REFUSED => UsbError::DeviceUnavailable(format!(
            "usbmuxd {context}: the device refused the connection (result {number})"
        )),
        RESULT_BAD_COMMAND => UsbError::Protocol(format!("usbmuxd {context}: bad command (result {number})")),
        RESULT_BAD_VERSION => UsbError::Protocol(format!("usbmuxd {context}: bad protocol version (result {number})")),
        _ => UsbError::Protocol(format!("usbmuxd {context} failed with result {number}")),
    }
}

enum Socket {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Socket {
    fn open(addr: &UsbmuxdAddr, timeout_millis: u64) -> Result<Self, UsbError> {
        let unreachable = |error: io::Error| match error.kind() {
            io::ErrorKind::PermissionDenied => {
                UsbError::PermissionDenied(format!("usbmuxd at {addr} refused access: {error}"))
            }
            _ => UsbError::DeviceUnavailable(format!("usbmuxd is not reachable at {addr}: {error}")),
        };
        match addr {
            #[cfg(unix)]
            UsbmuxdAddr::UnixSocket(path) => UnixStream::connect(path).map(Socket::Unix).map_err(unreachable),
            #[cfg(not(unix))]
            UsbmuxdAddr::UnixSocket(_) => Err(UsbError::Unsupported(format!(
                "usbmuxd Unix socket {addr} is not supported on this platform"
            ))),
            UsbmuxdAddr::Tcp(socket_addr) => TcpStream::connect_timeout(socket_addr, poll_duration(timeout_millis))
                .and_then(|stream| {
                    stream.set_nodelay(true)?;
                    Ok(Socket::Tcp(stream))
                })
                .map_err(unreachable),
        }
    }

    // macOS fails setsockopt with EINVAL once the peer has closed; the next read then reports the end of
    // stream at once, so the error is not worth surfacing.
    fn set_read_timeout(&self, timeout: Option<Duration>) {
        let _ = match self {
            #[cfg(unix)]
            Socket::Unix(stream) => stream.set_read_timeout(timeout),
            Socket::Tcp(stream) => stream.set_read_timeout(timeout),
        };
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) {
        let _ = match self {
            #[cfg(unix)]
            Socket::Unix(stream) => stream.set_write_timeout(timeout),
            Socket::Tcp(stream) => stream.set_write_timeout(timeout),
        };
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Socket::Unix(stream) => Read::read(&mut &*stream, buf),
            Socket::Tcp(stream) => Read::read(&mut &*stream, buf),
        }
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Socket::Unix(stream) => Write::write_all(&mut &*stream, data),
            Socket::Tcp(stream) => Write::write_all(&mut &*stream, data),
        }
    }

    fn shutdown(&self) {
        let _ = match self {
            #[cfg(unix)]
            Socket::Unix(stream) => stream.shutdown(Shutdown::Both),
            Socket::Tcp(stream) => stream.shutdown(Shutdown::Both),
        };
    }
}

fn poll_duration(millis: u64) -> Duration {
    Duration::from_millis(millis.max(1))
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

struct Connection {
    socket: Socket,
    next_tag: u32,
}

impl Connection {
    fn open(addr: &UsbmuxdAddr, timeout_millis: u64) -> Result<Self, UsbError> {
        Ok(Self {
            socket: Socket::open(addr, timeout_millis)?,
            next_tag: 1,
        })
    }

    fn request(&mut self, message_type: &str, fields: Dict, timeout_millis: u64) -> Result<Dict, UsbError> {
        let tag = self.next_tag;
        self.next_tag = self.next_tag.wrapping_add(1);
        let mut body = Dict::new();
        body.insert("MessageType".into(), Value::String(message_type.to_owned()));
        body.insert("ProgName".into(), Value::String(PROG_NAME.into()));
        body.insert("ClientVersionString".into(), Value::String(CLIENT_VERSION.into()));
        body.insert("kLibUSBMuxVersion".into(), Value::Int(LIB_USBMUX_VERSION));
        body.extend(fields);
        let frame = encode_message(tag, &Value::Dict(body))?;
        let deadline = Instant::now() + poll_duration(timeout_millis);
        self.socket.set_write_timeout(Some(poll_duration(timeout_millis)));
        self.socket.write_all(&frame).map_err(|error| {
            if is_timeout(&error) {
                UsbError::TimedOut(format!("usbmuxd {message_type} request timed out"))
            } else {
                UsbError::DeviceUnavailable(format!("usbmuxd {message_type} request failed: {error}"))
            }
        })?;
        self.socket.set_write_timeout(None);
        loop {
            let (response_tag, response) = read_message(&self.socket, deadline, message_type)?;
            if response_tag != tag {
                tracing::debug!("usbmuxd: ignoring a message with tag {response_tag} while waiting for {tag}");
                continue;
            }
            return match response {
                Value::Dict(dict) => Ok(dict),
                _ => Err(UsbError::Protocol(format!(
                    "usbmuxd {message_type} answer is not a dictionary"
                ))),
            };
        }
    }
}

fn encode_message(tag: u32, body: &Value) -> Result<Vec<u8>, UsbError> {
    let plist = encode_plist(body);
    let total = u32::try_from(HEADER_LEN + plist.len())
        .map_err(|_| UsbError::InvalidArgument("usbmuxd message is too large".into()))?;
    let mut frame = Vec::with_capacity(HEADER_LEN + plist.len());
    frame.extend_from_slice(&total.to_le_bytes());
    frame.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    frame.extend_from_slice(&MESSAGE_PLIST.to_le_bytes());
    frame.extend_from_slice(&tag.to_le_bytes());
    frame.extend_from_slice(&plist);
    Ok(frame)
}

fn read_message(socket: &Socket, deadline: Instant, context: &str) -> Result<(u32, Value), UsbError> {
    let mut header = [0u8; HEADER_LEN];
    read_exact(socket, &mut header, deadline, context)?;
    let field = |index: usize| {
        header
            .get(index * 4..index * 4 + 4)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .map(u32::from_le_bytes)
            .unwrap_or_default()
    };
    let (length, version, message, tag) = (field(0), field(1), field(2), field(3));
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    if !(HEADER_LEN..=MAX_MESSAGE_LEN).contains(&length) {
        return Err(UsbError::Protocol(format!(
            "usbmuxd {context} answer has an invalid length {length}"
        )));
    }
    if version != PROTOCOL_VERSION || message != MESSAGE_PLIST {
        return Err(UsbError::Protocol(format!(
            "usbmuxd {context} answer has version {version} and message type {message}, expected a plist"
        )));
    }
    let mut body = vec![0u8; length - HEADER_LEN];
    read_exact(socket, &mut body, deadline, context)?;
    Ok((tag, parse_plist(&body)?))
}

fn read_exact(socket: &Socket, buf: &mut [u8], deadline: Instant, context: &str) -> Result<(), UsbError> {
    let mut filled = 0;
    while filled < buf.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(UsbError::TimedOut(format!("usbmuxd {context} answer timed out")));
        }
        socket.set_read_timeout(Some(remaining.max(Duration::from_millis(1))));
        let Some(target) = buf.get_mut(filled..) else {
            break;
        };
        match socket.read(target) {
            Ok(0) => {
                return Err(UsbError::DeviceUnavailable(format!(
                    "usbmuxd closed the connection during {context}"
                )));
            }
            Ok(read) => filled += read,
            Err(error) if is_timeout(&error) || error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(UsbError::DeviceUnavailable(format!(
                    "usbmuxd {context} answer failed: {error}"
                )));
            }
        }
    }
    Ok(())
}

/// A connected usbmuxd socket that now carries the raw stream to the phone's port.
pub struct UsbmuxdStream {
    socket: Socket,
    closed: AtomicBool,
}

fn stream_closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "stream closed")
}

impl DuplexStream for UsbmuxdStream {
    fn send(&self, data: &[u8]) -> io::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(stream_closed());
        }
        self.socket.write_all(data)
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> io::Result<Option<Vec<u8>>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_millis);
        let mut buf = vec![0u8; max_bytes.max(1)];
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(stream_closed());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let slice = remaining
                .min(Duration::from_millis(POLL_MILLIS))
                .max(Duration::from_millis(1));
            self.socket.set_read_timeout(Some(slice));
            match self.socket.read(&mut buf) {
                Ok(read) => {
                    if read == 0 && self.closed.load(Ordering::Acquire) {
                        return Err(stream_closed());
                    }
                    buf.truncate(read);
                    return Ok(Some(buf));
                }
                Err(error) if is_timeout(&error) || error.kind() == io::ErrorKind::Interrupted => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.socket.shutdown();
        }
    }
}

fn encode_plist(root: &Value) -> Vec<u8> {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n",
    );
    encode_value(root, &mut out);
    out.push_str("</plist>\n");
    out.into_bytes()
}

fn encode_value(value: &Value, out: &mut String) {
    match value {
        Value::Bool(true) => out.push_str("<true/>\n"),
        Value::Bool(false) => out.push_str("<false/>\n"),
        Value::Int(number) => out.push_str(&format!("<integer>{number}</integer>\n")),
        Value::UInt(number) => out.push_str(&format!("<integer>{number}</integer>\n")),
        Value::Real(number) => out.push_str(&format!("<real>{number}</real>\n")),
        Value::Date(seconds) => out.push_str(&format!("<date>{}</date>\n", format_date(*seconds))),
        Value::Data(bytes) => out.push_str(&format!("<data>{}</data>\n", BASE64.encode(bytes))),
        Value::String(text) => {
            out.push_str("<string>");
            escape_into(text, out);
            out.push_str("</string>\n");
        }
        Value::Array(items) => {
            out.push_str("<array>\n");
            for item in items {
                encode_value(item, out);
            }
            out.push_str("</array>\n");
        }
        Value::Dict(dict) => {
            out.push_str("<dict>\n");
            for (key, item) in dict {
                out.push_str("<key>");
                escape_into(key, out);
                out.push_str("</key>\n");
                encode_value(item, out);
            }
            out.push_str("</dict>\n");
        }
    }
}

fn escape_into(text: &str, out: &mut String) {
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(character),
        }
    }
}

fn parse_plist(bytes: &[u8]) -> Result<Value, UsbError> {
    if bytes.starts_with(b"bplist") {
        return cars_plist::bplist::decode(bytes)
            .map_err(|error| UsbError::Protocol(format!("usbmuxd binary plist is invalid: {error}")));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| UsbError::Protocol("usbmuxd plist is not valid UTF-8".into()))?;
    XmlParser { rest: text }.parse_document()
}

fn plist_error(message: impl Into<String>) -> UsbError {
    UsbError::Protocol(format!("usbmuxd plist is invalid: {}", message.into()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Open,
    Close,
    Empty,
}

struct Tag<'a> {
    name: &'a str,
    kind: TagKind,
}

struct XmlParser<'a> {
    rest: &'a str,
}

impl<'a> XmlParser<'a> {
    fn parse_document(&mut self) -> Result<Value, UsbError> {
        let root = self.next_tag()?;
        if root.name != "plist" || root.kind != TagKind::Open {
            return Err(plist_error("missing <plist> root"));
        }
        let first = self.next_tag()?;
        let value = self.parse_value(first, 0)?;
        let close = self.next_tag()?;
        if close.name != "plist" || close.kind != TagKind::Close {
            return Err(plist_error("missing </plist>"));
        }
        Ok(value)
    }

    fn skip_space_and_markup(&mut self) -> Result<(), UsbError> {
        loop {
            self.rest = self.rest.trim_start();
            let terminator = if self.rest.starts_with("<?") {
                "?>"
            } else if self.rest.starts_with("<!--") {
                "-->"
            } else if self.rest.starts_with("<!") {
                ">"
            } else {
                return Ok(());
            };
            let end = self
                .rest
                .find(terminator)
                .ok_or_else(|| plist_error("unterminated markup"))?;
            self.rest = self.rest.get(end + terminator.len()..).unwrap_or_default();
        }
    }

    fn next_tag(&mut self) -> Result<Tag<'a>, UsbError> {
        self.skip_space_and_markup()?;
        let rest = self
            .rest
            .strip_prefix('<')
            .ok_or_else(|| plist_error("expected an element"))?;
        let end = rest.find('>').ok_or_else(|| plist_error("unterminated element"))?;
        let inner = rest.get(..end).unwrap_or_default();
        self.rest = rest.get(end + 1..).unwrap_or_default();
        let (inner, kind) = if let Some(name) = inner.strip_prefix('/') {
            (name, TagKind::Close)
        } else if let Some(name) = inner.strip_suffix('/') {
            (name, TagKind::Empty)
        } else {
            (inner, TagKind::Open)
        };
        let name = inner.split_whitespace().next().unwrap_or_default();
        if name.is_empty() {
            return Err(plist_error("empty element name"));
        }
        Ok(Tag { name, kind })
    }

    fn text_until_close(&mut self, name: &str) -> Result<String, UsbError> {
        let end = self
            .rest
            .find('<')
            .ok_or_else(|| plist_error(format!("unterminated <{name}>")))?;
        let raw = self.rest.get(..end).unwrap_or_default();
        self.rest = self.rest.get(end..).unwrap_or_default();
        let close = self.next_tag()?;
        if close.name != name || close.kind != TagKind::Close {
            return Err(plist_error(format!("expected </{name}>")));
        }
        unescape(raw)
    }

    fn element_text(&mut self, tag: &Tag<'_>) -> Result<String, UsbError> {
        match tag.kind {
            TagKind::Empty => Ok(String::new()),
            TagKind::Open => self.text_until_close(tag.name),
            TagKind::Close => Err(plist_error(format!("unexpected </{}>", tag.name))),
        }
    }

    fn parse_value(&mut self, tag: Tag<'_>, depth: usize) -> Result<Value, UsbError> {
        if depth > MAX_PLIST_DEPTH {
            return Err(plist_error("nesting is too deep"));
        }
        if tag.kind == TagKind::Close {
            return Err(plist_error(format!("unexpected </{}>", tag.name)));
        }
        match tag.name {
            "dict" => {
                let mut dict = Dict::new();
                if tag.kind == TagKind::Empty {
                    return Ok(Value::Dict(dict));
                }
                loop {
                    let next = self.next_tag()?;
                    match (next.name, next.kind) {
                        ("dict", TagKind::Close) => return Ok(Value::Dict(dict)),
                        ("key", _) => {
                            let key = self.element_text(&next)?;
                            let value_tag = self.next_tag()?;
                            let value = self.parse_value(value_tag, depth + 1)?;
                            dict.insert(key, value);
                        }
                        _ => return Err(plist_error(format!("expected <key>, found <{}>", next.name))),
                    }
                }
            }
            "array" => {
                let mut items = Vec::new();
                if tag.kind == TagKind::Empty {
                    return Ok(Value::Array(items));
                }
                loop {
                    let next = self.next_tag()?;
                    if next.name == "array" && next.kind == TagKind::Close {
                        return Ok(Value::Array(items));
                    }
                    items.push(self.parse_value(next, depth + 1)?);
                }
            }
            "true" | "false" => {
                if tag.kind == TagKind::Open {
                    self.text_until_close(tag.name)?;
                }
                Ok(Value::Bool(tag.name == "true"))
            }
            "string" => Ok(Value::String(self.element_text(&tag)?)),
            "integer" => {
                let text = self.element_text(&tag)?;
                let text = text.trim();
                if let Ok(number) = text.parse::<i64>() {
                    Ok(Value::Int(number))
                } else if let Ok(number) = text.parse::<u64>() {
                    Ok(Value::UInt(number))
                } else {
                    Err(plist_error(format!("bad integer {text:?}")))
                }
            }
            "real" => {
                let text = self.element_text(&tag)?;
                text.trim()
                    .parse::<f64>()
                    .map(Value::Real)
                    .map_err(|_| plist_error(format!("bad real {text:?}")))
            }
            "data" => {
                let text = self.element_text(&tag)?;
                let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
                BASE64
                    .decode(compact.as_bytes())
                    .map(Value::Data)
                    .map_err(|_| plist_error("bad base64 data"))
            }
            "date" => {
                let text = self.element_text(&tag)?;
                parse_date(text.trim())
                    .map(Value::Date)
                    .ok_or_else(|| plist_error(format!("bad date {text:?}")))
            }
            other => Err(plist_error(format!("unsupported element <{other}>"))),
        }
    }
}

fn unescape(raw: &str) -> Result<String, UsbError> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('&') {
        out.push_str(rest.get(..start).unwrap_or_default());
        let after = rest.get(start + 1..).unwrap_or_default();
        let end = after.find(';').ok_or_else(|| plist_error("unterminated entity"))?;
        let entity = after.get(..end).unwrap_or_default();
        let character = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(decimal) = entity.strip_prefix('#') {
                    decimal.parse::<u32>().ok()
                } else {
                    None
                };
                code.and_then(char::from_u32)
                    .ok_or_else(|| plist_error(format!("unknown entity &{entity};")))?
            }
        };
        out.push(character);
        rest = after.get(end + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    Ok(out)
}

const SECONDS_PER_DAY: i64 = 86_400;
const DAYS_FROM_UNIX_TO_2001: i64 = 11_323;

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn parse_date(text: &str) -> Option<f64> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.splitn(3, '-').map(str::parse::<i64>);
    let mut time_parts = time.splitn(3, ':').map(str::parse::<i64>);
    let (year, month, day) = (
        date_parts.next()?.ok()?,
        date_parts.next()?.ok()?,
        date_parts.next()?.ok()?,
    );
    let (hour, minute, second) = (
        time_parts.next()?.ok()?,
        time_parts.next()?.ok()?,
        time_parts.next()?.ok()?,
    );
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day) - DAYS_FROM_UNIX_TO_2001;
    Some((days * SECONDS_PER_DAY + hour * 3600 + minute * 60 + second) as f64)
}

fn format_date(seconds: f64) -> String {
    let total = seconds.floor() as i64;
    let days = total.div_euclid(SECONDS_PER_DAY);
    let of_day = total.rem_euclid(SECONDS_PER_DAY);
    let (year, month, day) = civil_from_days(days + DAYS_FROM_UNIX_TO_2001);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::thread::JoinHandle;

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

    struct FakeUsbmuxd {
        addr: UsbmuxdAddr,
        thread: Option<JoinHandle<()>>,
    }

    impl FakeUsbmuxd {
        fn spawn(connections: usize, handler: impl Fn(usize, Socket) + Send + 'static) -> Self {
            #[cfg(unix)]
            let (addr, accept): (UsbmuxdAddr, Box<dyn Fn() -> Socket + Send>) = {
                let path = std::env::temp_dir().join(format!(
                    "cars-usbmuxd-{}-{}.sock",
                    std::process::id(),
                    NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
                ));
                let _ = std::fs::remove_file(&path);
                let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
                (
                    UsbmuxdAddr::UnixSocket(path),
                    Box::new(move || Socket::Unix(listener.accept().unwrap().0)),
                )
            };
            #[cfg(not(unix))]
            let (addr, accept): (UsbmuxdAddr, Box<dyn Fn() -> Socket + Send>) = {
                let _ = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                (
                    UsbmuxdAddr::Tcp(listener.local_addr().unwrap()),
                    Box::new(move || Socket::Tcp(listener.accept().unwrap().0)),
                )
            };
            let thread = std::thread::spawn(move || {
                for index in 0..connections {
                    handler(index, accept());
                }
            });
            Self {
                addr,
                thread: Some(thread),
            }
        }

        fn finish(mut self) {
            if let Some(thread) = self.thread.take()
                && let Err(panic) = thread.join()
            {
                std::panic::resume_unwind(panic);
            }
        }
    }

    impl Drop for FakeUsbmuxd {
        fn drop(&mut self) {
            if let UsbmuxdAddr::UnixSocket(path) = &self.addr {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn read_request(socket: &Socket) -> (u32, Dict) {
        let mut header = [0u8; HEADER_LEN];
        let deadline = Instant::now() + Duration::from_secs(5);
        read_exact(socket, &mut header, deadline, "test").unwrap();
        let word = |index: usize| u32::from_le_bytes(header[index * 4..index * 4 + 4].try_into().unwrap());
        assert_eq!(word(1), PROTOCOL_VERSION);
        assert_eq!(word(2), MESSAGE_PLIST);
        let mut body = vec![0u8; word(0) as usize - HEADER_LEN];
        read_exact(socket, &mut body, deadline, "test").unwrap();
        match parse_plist(&body).unwrap() {
            Value::Dict(dict) => (word(3), dict),
            other => panic!("request is not a dict: {other:?}"),
        }
    }

    fn reply(socket: &Socket, tag: u32, body: Dict) {
        socket
            .write_all(&encode_message(tag, &Value::Dict(body)).unwrap())
            .unwrap();
    }

    fn dict(entries: Vec<(&str, Value)>) -> Dict {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect()
    }

    fn result(number: i64) -> Dict {
        dict(vec![
            ("MessageType", Value::String("Result".into())),
            ("Number", Value::Int(number)),
        ])
    }

    fn message_type(request: &Dict) -> &str {
        request.get("MessageType").and_then(Value::as_str).unwrap()
    }

    fn device_entry(device_id: i64, udid: &str, connection_type: &str) -> Value {
        Value::Dict(dict(vec![
            ("DeviceID", Value::Int(device_id)),
            ("MessageType", Value::String("Attached".into())),
            (
                "Properties",
                Value::Dict(dict(vec![
                    ("ConnectionType", Value::String(connection_type.into())),
                    ("DeviceID", Value::Int(device_id)),
                    ("LocationID", Value::Int(0x0011_0000)),
                    ("ProductID", Value::Int(0x12a8)),
                    ("SerialNumber", Value::String(udid.into())),
                ])),
            ),
        ]))
    }

    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len < 0x100 {
            out.extend([0x81, len as u8]);
        } else {
            out.extend([0x82, (len >> 8) as u8, len as u8]);
        }
        out.extend_from_slice(content);
        out
    }

    fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
        tlv(0x30, &parts.concat())
    }

    fn test_pkcs1_key() -> Vec<u8> {
        let modulus: Vec<u8> = std::iter::once(0x00).chain((1..=64u8).map(|b| b | 0x80)).collect();
        seq(&[tlv(0x02, &modulus), tlv(0x02, &[0x01, 0x00, 0x01])])
    }

    fn test_certificate_pem(pkcs1: &[u8]) -> Vec<u8> {
        let algorithm = |oid_last: u8| {
            seq(&[
                tlv(0x06, &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, oid_last]),
                tlv(0x05, &[]),
            ])
        };
        let name = seq(&[]);
        let validity = seq(&[tlv(0x17, b"250101000000Z"), tlv(0x17, b"350101000000Z")]);
        let spki = seq(&[algorithm(0x01), tlv(0x03, &[&[0u8][..], pkcs1].concat())]);
        let tbs = seq(&[
            tlv(0xa0, &tlv(0x02, &[0x02])),
            tlv(0x02, &[0x01]),
            algorithm(0x0b),
            name.clone(),
            validity,
            name,
            spki,
        ]);
        let der = seq(&[tbs, algorithm(0x0b), tlv(0x03, &[0x00, 0x01, 0x02, 0x03])]);
        pem::encode(&pem::Pem::new("CERTIFICATE", der)).into_bytes()
    }

    fn system_pair_record(certificate_pem: Vec<u8>, with_buid: bool) -> Dict {
        let mut record = dict(vec![
            ("DeviceCertificate", Value::Data(certificate_pem)),
            ("EscrowBag", Value::Data(vec![0x11; 8])),
            ("HostCertificate", Value::Data(b"host certificate pem".to_vec())),
            ("HostID", Value::String("HOST-ID".into())),
            ("HostPrivateKey", Value::Data(b"host key pem".to_vec())),
            ("RootCertificate", Value::Data(b"root certificate pem".to_vec())),
            ("RootPrivateKey", Value::Data(b"root key pem".to_vec())),
            ("WiFiMACAddress", Value::String("aa:bb:cc:dd:ee:ff".into())),
        ]);
        if with_buid {
            record.insert("SystemBUID".into(), Value::String("RECORD-BUID".into()));
        }
        record
    }

    #[test]
    fn default_address_follows_the_platform() {
        let expected = if cfg!(windows) {
            UsbmuxdAddr::Tcp("127.0.0.1:27015".parse().unwrap())
        } else {
            UsbmuxdAddr::UnixSocket(PathBuf::from("/var/run/usbmuxd"))
        };
        assert_eq!(UsbmuxdAddr::default(), expected);
    }

    #[test]
    fn list_devices_returns_usb_devices_only() {
        let fake = FakeUsbmuxd::spawn(1, |_, socket| {
            let (tag, request) = read_request(&socket);
            assert_eq!(message_type(&request), "ListDevices");
            assert_eq!(request.get("kLibUSBMuxVersion"), Some(&Value::Int(3)));
            assert!(request.get("ProgName").and_then(Value::as_str).is_some());
            reply(
                &socket,
                tag,
                dict(vec![(
                    "DeviceList",
                    Value::Array(vec![
                        device_entry(7, "00008030-0001", "USB"),
                        device_entry(9, "00008030-0002", "Network"),
                        Value::Dict(dict(vec![("DeviceID", Value::Int(11))])),
                    ]),
                )]),
            );
        });
        let devices = list_devices(&fake.addr).unwrap();
        fake.finish();
        assert_eq!(
            devices,
            vec![UsbmuxdDevice {
                device_id: 7,
                udid: "00008030-0001".into(),
                connection_type: "USB".into(),
            }]
        );
    }

    #[test]
    fn read_buid_returns_the_host_identity() {
        let fake = FakeUsbmuxd::spawn(1, |_, socket| {
            let (tag, request) = read_request(&socket);
            assert_eq!(message_type(&request), "ReadBUID");
            reply(&socket, tag, dict(vec![("BUID", Value::String("SYSTEM-BUID".into()))]));
        });
        assert_eq!(read_buid(&fake.addr).unwrap(), "SYSTEM-BUID");
        fake.finish();
    }

    #[test]
    fn read_pair_record_decodes_binary_plist_data() {
        let record = system_pair_record(b"device certificate pem".to_vec(), true);
        let data = cars_plist::bplist::encode(&Value::Dict(record.clone())).unwrap();
        let fake = FakeUsbmuxd::spawn(1, move |_, socket| {
            let (tag, request) = read_request(&socket);
            assert_eq!(message_type(&request), "ReadPairRecord");
            reply(&socket, tag, dict(vec![("PairRecordData", Value::Data(data.clone()))]));
        });

        assert_eq!(read_pair_record(&fake.addr, "00008030-0001").unwrap(), Some(record));
        fake.finish();
    }

    #[test]
    fn load_reads_the_system_pair_record_and_derives_the_device_key() {
        let pkcs1 = test_pkcs1_key();
        let certificate = test_certificate_pem(&pkcs1);
        let record_plist = encode_plist(&Value::Dict(system_pair_record(certificate.clone(), false)));
        let fake = FakeUsbmuxd::spawn(2, move |index, socket| {
            let (tag, request) = read_request(&socket);
            if index == 0 {
                assert_eq!(message_type(&request), "ReadPairRecord");
                assert_eq!(
                    request.get("PairRecordID").and_then(Value::as_str),
                    Some("00008030-0001")
                );
                reply(
                    &socket,
                    tag,
                    dict(vec![("PairRecordData", Value::Data(record_plist.clone()))]),
                );
            } else {
                assert_eq!(message_type(&request), "ReadBUID");
                reply(&socket, tag, dict(vec![("BUID", Value::String("SYSTEM-BUID".into()))]));
            }
        });
        let source = SystemPairRecords::new(fake.addr.clone(), "00008030-0001");
        let record = source.load().unwrap().unwrap();
        fake.finish();
        assert_eq!(record.host_id(), "HOST-ID");
        assert_eq!(record.system_buid(), "SYSTEM-BUID");
        assert_eq!(record.wifi_mac_address(), "aa:bb:cc:dd:ee:ff");
        assert_eq!(record.device_certificate_pem(), certificate.as_slice());
        assert_eq!(record.host_certificate_pem(), b"host certificate pem");
        assert_eq!(record.host_private_key_pem(), b"host key pem");
        assert_eq!(record.root_certificate_pem(), b"root certificate pem");
        assert_eq!(record.root_private_key_pem(), b"root key pem");
        let device_key = pem::parse(record.device_public_key_pem()).unwrap();
        assert_eq!(device_key.tag(), "RSA PUBLIC KEY");
        assert_eq!(device_key.contents(), pkcs1.as_slice());
    }

    #[test]
    fn load_prefers_the_record_buid_and_device_public_key() {
        let mut record = system_pair_record(b"not a certificate".to_vec(), true);
        record.insert("DevicePublicKey".into(), Value::Data(b"device key pem".to_vec()));
        let parsed = pair_record_from_dict(&record, || panic!("ReadBUID must not be needed")).unwrap();
        assert_eq!(parsed.system_buid(), "RECORD-BUID");
        assert_eq!(parsed.device_public_key_pem(), b"device key pem");
    }

    #[test]
    fn load_rejects_records_with_missing_fields() {
        let mut record = system_pair_record(b"pem".to_vec(), true);
        record.shift_remove("HostID");
        record.insert("DevicePublicKey".into(), Value::Data(b"key".to_vec()));
        assert!(matches!(
            pair_record_from_dict(&record, || Ok("BUID".into())),
            Err(UsbError::Protocol(message)) if message == "usbmuxd pair record has no HostID"
        ));
        let record = system_pair_record(b"not a certificate".to_vec(), true);
        assert!(matches!(
            pair_record_from_dict(&record, || Ok("BUID".into())),
            Err(UsbError::Protocol(_))
        ));
    }

    #[test]
    fn load_returns_none_when_usbmuxd_has_no_record() {
        let fake = FakeUsbmuxd::spawn(1, |_, socket| {
            let (tag, _) = read_request(&socket);
            reply(&socket, tag, result(RESULT_BAD_DEVICE));
        });
        let source = SystemPairRecords::new(fake.addr.clone(), "unknown");
        assert!(source.load().unwrap().is_none());
        fake.finish();
    }

    #[test]
    fn system_records_cannot_be_written() {
        let source = SystemPairRecords::new(UsbmuxdAddr::default(), "udid");
        assert!(!source.can_pair());
        assert!(matches!(source.clear(), Err(UsbError::Unsupported(_))));
        let mut record = system_pair_record(b"pem".to_vec(), true);
        record.insert("DevicePublicKey".into(), Value::Data(b"key".to_vec()));
        let record = pair_record_from_dict(&record, || Ok("BUID".into())).unwrap();
        assert!(matches!(source.save(&record), Err(UsbError::Unsupported(_))));
    }

    #[test]
    fn connect_sends_the_port_in_network_order_and_exchanges_bytes() {
        let fake = FakeUsbmuxd::spawn(1, |_, socket| {
            let (tag, request) = read_request(&socket);
            assert_eq!(message_type(&request), "Connect");
            assert_eq!(request.get("DeviceID"), Some(&Value::Int(7)));
            let port_number = request.get("PortNumber").and_then(Value::as_i64).unwrap();
            assert_eq!(u16::from_be(port_number as u16), 62078);
            if cfg!(target_endian = "little") {
                assert_eq!(port_number, 0x7ef2);
            }
            reply(&socket, tag, result(RESULT_OK));
            let mut ping = [0u8; 4];
            read_exact(&socket, &mut ping, Instant::now() + Duration::from_secs(5), "test").unwrap();
            assert_eq!(&ping, b"ping");
            socket.write_all(b"pong").unwrap();
        });
        let connector = UsbmuxdConnector::new(fake.addr.clone(), 7);
        let stream = connector.connect(62078, 2_000).unwrap();
        stream.send(b"ping").unwrap();
        let mut received = Vec::new();
        while received.len() < 4 {
            let chunk = stream.recv(16, 2_000).unwrap().unwrap();
            assert!(!chunk.is_empty());
            received.extend(chunk);
        }
        assert_eq!(received, b"pong");
        fake.finish();
        assert_eq!(stream.recv(16, 2_000).unwrap(), Some(Vec::new()));
        stream.close();
        assert_eq!(stream.recv(16, 10).unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn error_results_map_to_errors() {
        let numbers = [
            RESULT_CONNECTION_REFUSED,
            RESULT_BAD_DEVICE,
            RESULT_BAD_COMMAND,
            RESULT_BAD_VERSION,
            42,
        ];
        let fake = FakeUsbmuxd::spawn(numbers.len() + 1, move |index, socket| {
            let (tag, _) = read_request(&socket);
            let number = numbers.get(index).copied().unwrap_or(RESULT_BAD_VERSION);
            reply(&socket, tag, result(number));
        });
        let connector = UsbmuxdConnector::new(fake.addr.clone(), 7);
        let outcomes: Vec<UsbError> = numbers
            .iter()
            .map(|_| connector.connect(62078, 1_000).err().unwrap())
            .collect();
        let listed = list_devices(&fake.addr).unwrap_err();
        fake.finish();
        assert!(matches!(&outcomes[0], UsbError::DeviceUnavailable(message) if message.contains("refused")));
        assert!(matches!(&outcomes[1], UsbError::DeviceUnavailable(message) if message.contains("not attached")));
        assert!(matches!(&outcomes[2], UsbError::Protocol(message) if message.contains("bad command")));
        assert!(matches!(&outcomes[3], UsbError::Protocol(message) if message.contains("version")));
        assert!(matches!(&outcomes[4], UsbError::Protocol(message) if message.contains("result 42")));
        assert!(matches!(listed, UsbError::Protocol(message) if message.contains("ListDevices")));
    }

    #[test]
    fn absent_daemon_gives_device_unavailable() {
        #[cfg(unix)]
        let addr = UsbmuxdAddr::UnixSocket(
            std::env::temp_dir().join(format!("cars-usbmuxd-absent-{}.sock", std::process::id())),
        );
        #[cfg(not(unix))]
        let addr = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            UsbmuxdAddr::Tcp(listener.local_addr().unwrap())
        };
        assert!(matches!(list_devices(&addr), Err(UsbError::DeviceUnavailable(_))));
        assert!(matches!(read_buid(&addr), Err(UsbError::DeviceUnavailable(_))));
        let connector = UsbmuxdConnector::new(addr.clone(), 1);
        assert!(matches!(
            connector.connect(62078, 500),
            Err(UsbError::DeviceUnavailable(_))
        ));
        let source = SystemPairRecords::new(addr, "udid");
        assert!(matches!(source.load(), Err(UsbError::DeviceUnavailable(_))));
    }

    #[test]
    fn silent_daemon_times_out() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let fake = FakeUsbmuxd::spawn(1, move |_, socket| {
            let _ = read_request(&socket);
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        let connector = UsbmuxdConnector::new(fake.addr.clone(), 7);
        assert!(matches!(connector.connect(62078, 200), Err(UsbError::TimedOut(_))));
        release_tx.send(()).unwrap();
        fake.finish();
    }

    #[test]
    fn malformed_headers_are_protocol_errors() {
        let fake = FakeUsbmuxd::spawn(2, |index, socket| {
            let (tag, _) = read_request(&socket);
            let mut frame = encode_message(tag, &Value::Dict(result(RESULT_OK))).unwrap();
            if index == 0 {
                frame[8..12].copy_from_slice(&3u32.to_le_bytes());
            } else {
                frame[0..4].copy_from_slice(&(MAX_MESSAGE_LEN as u32 + 1).to_le_bytes());
            }
            let _ = socket.write_all(&frame);
        });
        assert!(
            matches!(list_devices(&fake.addr), Err(UsbError::Protocol(message)) if message.contains("message type 3"))
        );
        assert!(
            matches!(list_devices(&fake.addr), Err(UsbError::Protocol(message)) if message.contains("invalid length"))
        );
        fake.finish();
    }

    #[test]
    fn stream_recv_times_out_and_close_unblocks_it() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let fake = FakeUsbmuxd::spawn(1, move |_, socket| {
            let (tag, _) = read_request(&socket);
            reply(&socket, tag, result(RESULT_OK));
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        let connector = Arc::new(UsbmuxdConnector::new(fake.addr.clone(), 7));
        let stream = connector.connect(1234, 2_000).unwrap();
        assert_eq!(stream.recv(16, 50).unwrap(), None);
        let reader = {
            let stream = stream.clone();
            std::thread::spawn(move || stream.recv(16, 10_000))
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        connector.close();
        let outcome = reader.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(stream.send(b"x").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert!(matches!(
            connector.connect(1234, 100),
            Err(UsbError::DeviceUnavailable(_))
        ));
        release_tx.send(()).unwrap();
        fake.finish();
    }

    #[test]
    fn xml_plist_round_trips() {
        let value = Value::Dict(dict(vec![
            ("Text", Value::String("a < b & c > \"d\" 'e'".into())),
            ("Negative", Value::Int(-5)),
            ("Big", Value::UInt(u64::MAX)),
            ("Real", Value::Real(1.5)),
            ("Yes", Value::Bool(true)),
            ("No", Value::Bool(false)),
            ("Data", Value::Data((0u8..=200).collect())),
            ("Date", Value::Date(718_496_100.0)),
            ("Empty", Value::Array(Vec::new())),
            (
                "Nested",
                Value::Array(vec![Value::Dict(Dict::new()), Value::String(String::new())]),
            ),
        ]));
        assert_eq!(parse_plist(&encode_plist(&value)).unwrap(), value);
    }

    #[test]
    fn xml_plist_parser_accepts_apple_formatting() {
        let text = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
            <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
            <plist version=\"1.0\">\n<!-- comment -->\n<dict>\n\
            \t<key>A&amp;B</key>\n\t<string>&#x41;&#66;&lt;</string>\n\
            \t<key>Blob</key>\n\t<data>\n\tAAEC\n\tAw==\n\t</data>\n\
            \t<key>When</key>\n\t<date>2001-01-02T00:00:01Z</date>\n\
            \t<key>Nothing</key>\n\t<dict/>\n\
            </dict>\n</plist>\n";
        let value = parse_plist(text.as_bytes()).unwrap();
        assert_eq!(value.get("A&B").and_then(Value::as_str), Some("AB<"));
        assert_eq!(value.get("Blob").and_then(Value::as_data), Some(&[0u8, 1, 2, 3][..]));
        assert_eq!(value.get("When"), Some(&Value::Date(86_401.0)));
        assert_eq!(value.get("Nothing"), Some(&Value::Dict(Dict::new())));
    }

    #[test]
    fn xml_plist_parser_rejects_malformed_input() {
        let cases: [&[u8]; 6] = [
            b"",
            b"<plist><dict><key>a</key></dict></plist>",
            b"<plist><integer>x</integer></plist>",
            b"<plist><string>&bogus;</string></plist>",
            b"<plist><dict><string>a</string></dict></plist>",
            b"<plist><string>open</plist>",
        ];
        for case in cases {
            assert!(matches!(parse_plist(case), Err(UsbError::Protocol(_))), "{case:?}");
        }
        let deep = format!("<plist>{}{}</plist>", "<array>".repeat(100), "</array>".repeat(100));
        assert!(matches!(parse_plist(deep.as_bytes()), Err(UsbError::Protocol(_))));
    }
}
