// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::future::{Future, poll_fn};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bluer::rfcomm::{Profile, ProfileHandle, Role};
use bluer::{Adapter, Address, Session};
use futures_core::Stream as _;
use parking_lot::Mutex;
use uuid::Uuid;

use super::{Bluetooth, PairedDevice, PairingObserver, RfcommLink};

const CONNECT_TIMEOUT_MILLIS: u64 = 30_000;
const SDP_TIMEOUT_MILLIS: u64 = 10_000;
const POLL_MILLIS: i32 = 100;
const SDP_PSM: u16 = 1;
const SDP_MAX_ROUNDS: usize = 32;
const SDP_RECEIVE_BUFFER: usize = 4096;
const SDP_ERROR_RESPONSE: u8 = 0x01;
const SDP_SERVICE_SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
const SDP_SERVICE_SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;
const SDP_ATTRIBUTE_PROTOCOL_DESCRIPTOR_LIST: u16 = 0x0004;
const SDP_MAX_CONTINUATION: usize = 16;
const RFCOMM_PROTOCOL_UUID16: u32 = 0x0003;

pub(crate) fn open() -> io::Result<Arc<dyn Bluetooth>> {
    Ok(Arc::new(BluezBluetooth::open()?))
}

/// How [`BluezBluetooth::connect_rfcomm_with_route`] reached the service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RfcommRoute {
    /// BlueZ connected a client-role profile registered for the UUID.
    Profile,
    /// Our own SDP lookup found the channel, then a direct RFCOMM connect.
    Sdp { channel: u8 },
}

/// BlueZ over D-Bus, served by a private current-thread tokio runtime on its own thread.
pub struct BluezBluetooth {
    runtime: Arc<Runtime>,
    session: Session,
}

impl BluezBluetooth {
    pub fn open() -> io::Result<Self> {
        let runtime = Runtime::start()?;
        let session = runtime.run(async {
            Session::new()
                .await
                .map_err(|e| with_context("BlueZ is not reachable over D-Bus", e))
        })?;
        Ok(Self { runtime, session })
    }

    pub fn connect_rfcomm_with_route(
        &self,
        address: &str,
        service: Uuid,
    ) -> io::Result<(Box<dyn RfcommLink>, RfcommRoute)> {
        let addr: Address = address.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid Bluetooth address {address}"),
            )
        })?;
        let session = self.session.clone();
        let device_address = address.to_owned();
        let profile_result = self.runtime.run(async move {
            let adapter = ready_adapter(&session, addr, &device_address).await?;
            Ok(bounded(
                CONNECT_TIMEOUT_MILLIS,
                "profile connect",
                connect_profile(&session, &adapter, addr, service),
            )
            .await)
        })?;
        let (fd, profile, route) = match profile_result {
            Ok((fd, handle)) => (fd, Some(handle), RfcommRoute::Profile),
            Err(profile_error) => {
                tracing::warn!("RFCOMM profile route to {service} on {address} failed: {profile_error}; trying SDP");
                match connect_by_sdp(addr, address, service) {
                    Ok((fd, channel)) => (fd, None, RfcommRoute::Sdp { channel }),
                    Err(sdp_error) => {
                        let kind = match sdp_error.kind() {
                            io::ErrorKind::NotFound => io::ErrorKind::NotFound,
                            _ => profile_error.kind(),
                        };
                        return Err(io::Error::new(
                            kind,
                            format!(
                                "RFCOMM to {service} on {address} failed: profile route: {profile_error}; \
                                 SDP route: {sdp_error}"
                            ),
                        ));
                    }
                }
            }
        };
        let link = BluezRfcommLink {
            fd,
            closed: AtomicBool::new(false),
            profile: Mutex::new(profile),
            _runtime: self.runtime.clone(),
        };
        Ok((Box::new(link), route))
    }
}

impl Bluetooth for BluezBluetooth {
    fn radio_address(&self) -> io::Result<String> {
        let session = self.session.clone();
        self.runtime.run(async move {
            let adapter = default_adapter(&session).await?;
            let address = adapter
                .address()
                .await
                .map_err(|e| with_context("Bluetooth adapter address", e))?;
            Ok(address.to_string())
        })
    }

    fn paired_devices(&self) -> io::Result<Vec<PairedDevice>> {
        let session = self.session.clone();
        self.runtime.run(async move {
            let adapter = default_adapter(&session).await?;
            let addresses = adapter
                .device_addresses()
                .await
                .map_err(|e| with_context("Bluetooth device list", e))?;
            let mut devices = Vec::new();
            for address in addresses {
                let Ok(device) = adapter.device(address) else { continue };
                if !device.is_paired().await.unwrap_or(false) {
                    continue;
                }
                let name = match device.name().await {
                    Ok(Some(name)) => name,
                    _ => device.alias().await.unwrap_or_else(|_| address.to_string()),
                };
                devices.push(PairedDevice {
                    name,
                    address: address.to_string(),
                    class_of_device: device.class().await.ok().flatten().unwrap_or(0),
                    connected: device.is_connected().await.unwrap_or(false),
                });
            }
            Ok(devices)
        })
    }

    fn connect_rfcomm(
        &self,
        address: &str,
        service: Uuid,
        _on_pairing: PairingObserver,
    ) -> io::Result<Box<dyn RfcommLink>> {
        let (link, route) = self.connect_rfcomm_with_route(address, service)?;
        tracing::info!("RFCOMM to {service} on {address} connected via {route:?}");
        Ok(link)
    }
}

async fn ready_adapter(session: &Session, addr: Address, address: &str) -> io::Result<Adapter> {
    let adapter = default_adapter(session).await?;
    if !adapter.is_powered().await.unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            format!("Bluetooth adapter {} is off", adapter.name()),
        ));
    }
    let device = adapter.device(addr).map_err(|e| with_context("Bluetooth device", e))?;
    if !device.is_paired().await.unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("device {address} is not paired with this PC"),
        ));
    }
    Ok(adapter)
}

async fn connect_profile(
    session: &Session,
    adapter: &Adapter,
    addr: Address,
    service: Uuid,
) -> io::Result<(OwnedFd, Pin<Box<ProfileHandle>>)> {
    let profile = Profile {
        uuid: service,
        role: Some(Role::Client),
        require_authorization: Some(false),
        auto_connect: Some(false),
        ..Default::default()
    };
    let mut handle = Box::pin(
        session
            .register_profile(profile)
            .await
            .map_err(|e| with_context("RFCOMM profile registration", e))?,
    );
    let device = adapter.device(addr).map_err(|e| with_context("Bluetooth device", e))?;
    let connect = device.connect_profile(&service);
    tokio::pin!(connect);

    let request = tokio::select! {
        request = poll_fn(|cx| handle.as_mut().poll_next(cx)) => request,
        result = &mut connect => {
            result.map_err(|e| with_context("BlueZ ConnectProfile", e))?;
            poll_fn(|cx| handle.as_mut().poll_next(cx)).await
        }
    };
    let request = request.ok_or_else(|| io::Error::other("RFCOMM profile closed before a connection arrived"))?;
    let stream = request
        .accept()
        .map_err(|e| with_context("RFCOMM profile connection", e))?;
    let fd = blocking_copy(stream.as_raw_fd())?;
    drop(stream);
    if let Err(e) = (&mut connect).await {
        tracing::warn!("BlueZ ConnectProfile reported {e} after the connection arrived");
    }
    Ok((fd, handle))
}

fn connect_by_sdp(addr: Address, address: &str, service: Uuid) -> io::Result<(OwnedFd, u8)> {
    let attribute_lists = sdp_query(addr, service)?;
    let channel = rfcomm_channel(&attribute_lists)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("SDP response from {address}: {e}")))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("service {service} not found on {address}"),
            )
        })?;
    let fd = rfcomm_connect(addr, channel)
        .map_err(|e| io::Error::new(e.kind(), format!("RFCOMM connect to channel {channel}: {e}")))?;
    Ok((fd, channel))
}

fn sdp_query(addr: Address, service: Uuid) -> io::Result<Vec<u8>> {
    let fd = l2cap_connect(addr, SDP_PSM).map_err(|e| io::Error::new(e.kind(), format!("SDP connect: {e}")))?;
    let mut attribute_lists = Vec::new();
    let mut continuation = Vec::new();
    let mut buf = vec![0u8; SDP_RECEIVE_BUFFER];
    for round in 0..SDP_MAX_ROUNDS {
        let transaction = u16::try_from(round).unwrap_or(u16::MAX).wrapping_add(1);
        let request = service_search_attribute_request(transaction, service, &continuation)?;
        let sent = unsafe {
            libc::send(
                fd.as_raw_fd(),
                request.as_ptr().cast(),
                request.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if sent < 0 || sent.unsigned_abs() != request.len() {
            return Err(os_error("SDP send"));
        }
        let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n < 0 {
            return Err(os_error("SDP receive"));
        }
        let response = buf.get(..n.unsigned_abs()).unwrap_or_default();
        let part = parse_service_search_attribute_response(response, transaction)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        attribute_lists.extend_from_slice(part.attribute_lists);
        if part.continuation.is_empty() {
            return Ok(attribute_lists);
        }
        continuation = part.continuation.to_vec();
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "SDP response did not end"))
}

const BTPROTO_L2CAP: libc::c_int = 0;
const BTPROTO_RFCOMM: libc::c_int = 3;
const BDADDR_BREDR: u8 = 0;

#[repr(C)]
struct SockaddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: [u8; 6],
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

#[repr(C)]
struct SockaddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: [u8; 6],
    rc_channel: u8,
}

fn bdaddr(addr: Address) -> [u8; 6] {
    let mut bytes = addr.0;
    bytes.reverse();
    bytes
}

fn l2cap_connect(addr: Address, psm: u16) -> io::Result<OwnedFd> {
    let fd = bt_socket(libc::SOCK_SEQPACKET, BTPROTO_L2CAP, SDP_TIMEOUT_MILLIS)?;
    let sa = SockaddrL2 {
        l2_family: libc::AF_BLUETOOTH as libc::sa_family_t,
        l2_psm: psm.to_le(),
        l2_bdaddr: bdaddr(addr),
        l2_cid: 0,
        l2_bdaddr_type: BDADDR_BREDR,
    };
    bt_connect(&fd, &sa)?;
    Ok(fd)
}

fn rfcomm_connect(addr: Address, channel: u8) -> io::Result<OwnedFd> {
    let fd = bt_socket(libc::SOCK_STREAM, BTPROTO_RFCOMM, CONNECT_TIMEOUT_MILLIS)?;
    let sa = SockaddrRc {
        rc_family: libc::AF_BLUETOOTH as libc::sa_family_t,
        rc_bdaddr: bdaddr(addr),
        rc_channel: channel,
    };
    bt_connect(&fd, &sa)?;
    set_timeouts(&fd, 0)?;
    Ok(fd)
}

fn bt_socket(kind: libc::c_int, protocol: libc::c_int, timeout_millis: u64) -> io::Result<OwnedFd> {
    let raw = unsafe { libc::socket(libc::AF_BLUETOOTH, kind | libc::SOCK_CLOEXEC, protocol) };
    if raw < 0 {
        return Err(os_error("Bluetooth socket"));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    set_timeouts(&fd, timeout_millis)?;
    Ok(fd)
}

fn set_timeouts(fd: &OwnedFd, timeout_millis: u64) -> io::Result<()> {
    let timeout = libc::timeval {
        tv_sec: libc::time_t::try_from(timeout_millis / 1000).unwrap_or(libc::time_t::MAX),
        tv_usec: libc::suseconds_t::try_from(timeout_millis % 1000 * 1000).unwrap_or(0),
    };
    for option in [libc::SO_SNDTIMEO, libc::SO_RCVTIMEO] {
        let r = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const timeout).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if r < 0 {
            return Err(os_error("Bluetooth socket timeout"));
        }
    }
    Ok(())
}

fn bt_connect<T>(fd: &OwnedFd, sa: &T) -> io::Result<()> {
    let r = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (sa as *const T).cast(),
            std::mem::size_of::<T>() as libc::socklen_t,
        )
    };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn os_error(what: &str) -> io::Error {
    let error = io::Error::last_os_error();
    io::Error::new(error.kind(), format!("{what}: {error}"))
}

fn service_search_attribute_request(transaction: u16, service: Uuid, continuation: &[u8]) -> io::Result<Vec<u8>> {
    if continuation.len() > SDP_MAX_CONTINUATION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SDP continuation state too long",
        ));
    }
    let mut params = vec![0x35, 17, 0x1C];
    params.extend_from_slice(service.as_bytes());
    params.extend_from_slice(&[0xFF, 0xFF]);
    params.extend_from_slice(&[0x35, 0x03, 0x09]);
    params.extend_from_slice(&SDP_ATTRIBUTE_PROTOCOL_DESCRIPTOR_LIST.to_be_bytes());
    params.push(continuation.len() as u8);
    params.extend_from_slice(continuation);
    let mut pdu = vec![SDP_SERVICE_SEARCH_ATTRIBUTE_REQUEST];
    pdu.extend_from_slice(&transaction.to_be_bytes());
    pdu.extend_from_slice(&(params.len() as u16).to_be_bytes());
    pdu.extend_from_slice(&params);
    Ok(pdu)
}

struct SdpResponsePart<'a> {
    attribute_lists: &'a [u8],
    continuation: &'a [u8],
}

fn parse_service_search_attribute_response(pdu: &[u8], transaction: u16) -> Result<SdpResponsePart<'_>, String> {
    let mut reader = Reader::new(pdu);
    let id = reader.u8()?;
    let tid = reader.u16()?;
    let length = usize::from(reader.u16()?);
    let params = reader.take(length)?;
    if tid != transaction {
        return Err(format!("transaction {tid} does not match request {transaction}"));
    }
    let mut params = Reader::new(params);
    match id {
        SDP_SERVICE_SEARCH_ATTRIBUTE_RESPONSE => {}
        SDP_ERROR_RESPONSE => return Err(format!("SDP error 0x{:04x}", params.u16()?)),
        other => return Err(format!("unexpected SDP PDU 0x{other:02x}")),
    }
    let count = usize::from(params.u16()?);
    let attribute_lists = params.take(count)?;
    let continuation_length = usize::from(params.u8()?);
    if continuation_length > SDP_MAX_CONTINUATION {
        return Err("continuation state too long".into());
    }
    let continuation = params.take(continuation_length)?;
    Ok(SdpResponsePart {
        attribute_lists,
        continuation,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum DataElement {
    Uint(u64),
    Uuid(Uuid),
    Sequence(Vec<DataElement>),
    Alternative(Vec<DataElement>),
    Other,
}

fn rfcomm_channel(attribute_lists: &[u8]) -> Result<Option<u8>, String> {
    if attribute_lists.is_empty() {
        return Ok(None);
    }
    let mut reader = Reader::new(attribute_lists);
    let DataElement::Sequence(records) = parse_element(&mut reader, 0)? else {
        return Err("attribute lists are not a sequence".into());
    };
    for record in records {
        let DataElement::Sequence(items) = record else { continue };
        for pair in items.chunks(2) {
            if let [DataElement::Uint(id), value] = pair
                && *id == u64::from(SDP_ATTRIBUTE_PROTOCOL_DESCRIPTOR_LIST)
                && let Some(channel) = channel_in_protocols(value)
            {
                return Ok(Some(channel));
            }
        }
    }
    Ok(None)
}

fn channel_in_protocols(value: &DataElement) -> Option<u8> {
    match value {
        DataElement::Alternative(lists) => lists.iter().find_map(channel_in_protocols),
        DataElement::Sequence(protocols) => protocols.iter().find_map(|protocol| match protocol {
            DataElement::Sequence(parts) => match parts.as_slice() {
                [DataElement::Uuid(uuid), DataElement::Uint(channel), ..]
                    if *uuid == uuid16(RFCOMM_PROTOCOL_UUID16) =>
                {
                    u8::try_from(*channel).ok()
                }
                _ => None,
            },
            _ => None,
        }),
        _ => None,
    }
}

const MAX_ELEMENT_DEPTH: usize = 16;

fn parse_element(reader: &mut Reader<'_>, depth: usize) -> Result<DataElement, String> {
    if depth > MAX_ELEMENT_DEPTH {
        return Err("data elements nested too deeply".into());
    }
    let header = reader.u8()?;
    let kind = header >> 3;
    let size_index = header & 0x07;
    let length = match (kind, size_index) {
        (0, _) => 0,
        (_, 0) => 1,
        (_, 1) => 2,
        (_, 2) => 4,
        (_, 3) => 8,
        (_, 4) => 16,
        (_, 5) => usize::from(reader.u8()?),
        (_, 6) => usize::from(reader.u16()?),
        _ => usize::try_from(reader.u32()?).map_err(|_| "data element too long".to_string())?,
    };
    let body = reader.take(length)?;
    Ok(match kind {
        1 => match body.len() {
            1 | 2 | 4 | 8 => DataElement::Uint(body.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b))),
            _ => DataElement::Other,
        },
        3 => match body.len() {
            2 | 4 => DataElement::Uuid(uuid16(body.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)))),
            16 => {
                let mut bytes = [0u8; 16];
                bytes.copy_from_slice(body);
                DataElement::Uuid(Uuid::from_bytes(bytes))
            }
            _ => DataElement::Other,
        },
        6 | 7 => {
            let mut inner = Reader::new(body);
            let mut elements = Vec::new();
            while !inner.is_empty() {
                elements.push(parse_element(&mut inner, depth + 1)?);
            }
            if kind == 6 {
                DataElement::Sequence(elements)
            } else {
                DataElement::Alternative(elements)
            }
        }
        _ => DataElement::Other,
    })
}

fn uuid16(short: u32) -> Uuid {
    Uuid::from_u128((u128::from(short) << 96) | 0x0000_0000_0000_1000_8000_0080_5F9B_34FB)
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if n > self.bytes.len() {
            return Err(format!("truncated: needed {n} bytes, {} left", self.bytes.len()));
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?.first().copied().unwrap_or_default())
    }

    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(b.iter().fold(0u16, |acc, x| (acc << 8) | u16::from(*x)))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(b.iter().fold(0u32, |acc, x| (acc << 8) | u32::from(*x)))
    }
}

async fn default_adapter(session: &Session) -> io::Result<Adapter> {
    session
        .default_adapter()
        .await
        .map_err(|e| with_context("no Bluetooth adapter", e))
}

async fn bounded<T>(timeout_millis: u64, what: &str, future: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    tokio::time::timeout(Duration::from_millis(timeout_millis), future)
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{what} timed out after {timeout_millis} ms"),
            )
        })?
}

fn with_context(what: &str, error: bluer::Error) -> io::Error {
    let message = format!("{what}: {error}");
    let kind = io::Error::from(error).kind();
    io::Error::new(kind, message)
}

fn blocking_copy(fd: RawFd) -> io::Result<OwnedFd> {
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(copy) };
    let flags = unsafe { libc::fcntl(copy, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(copy, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(owned)
}

struct BluezRfcommLink {
    fd: OwnedFd,
    closed: AtomicBool,
    profile: Mutex<Option<Pin<Box<ProfileHandle>>>>,
    _runtime: Arc<Runtime>,
}

impl BluezRfcommLink {
    fn wait(&self, events: libc::c_short) -> io::Result<bool> {
        let mut poll_fd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut poll_fd, 1, POLL_MILLIS) };
        if r < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            };
        }
        Ok(r > 0)
    }
}

impl RfcommLink for BluezRfcommLink {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Ok(0);
            }
            if !self.wait(libc::POLLIN)? {
                continue;
            }
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n.unsigned_abs());
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected if self.closed.load(Ordering::Acquire) => {
                    return Ok(0);
                }
                _ => return Err(error),
            }
        }
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let mut rest = data;
        while !rest.is_empty() {
            if self.closed.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "RFCOMM link closed"));
            }
            if !self.wait(libc::POLLOUT)? {
                continue;
            }
            let n = unsafe {
                libc::send(
                    self.fd.as_raw_fd(),
                    rest.as_ptr().cast(),
                    rest.len(),
                    libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                    _ => return Err(error),
                }
            }
            rest = rest.get(n.unsigned_abs()..).unwrap_or_default();
        }
        Ok(())
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Only shut down here: closing the descriptor while another thread is in read() could hit a reused fd.
        unsafe { libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR) };
        drop(self.profile.lock().take());
    }
}

impl Drop for BluezRfcommLink {
    fn drop(&mut self) {
        self.close();
    }
}

struct Runtime {
    handle: tokio::runtime::Handle,
    stop: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl Runtime {
    fn start() -> io::Result<Arc<Self>> {
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("bluez-runtime".into())
            .spawn(
                move || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => {
                        let _ = ready_tx.send(Ok(runtime.handle().clone()));
                        runtime.block_on(async {
                            let _ = stop_rx.await;
                        });
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                },
            )?;
        let handle = ready_rx
            .recv()
            .map_err(|_| io::Error::other("Bluetooth runtime thread died"))??;
        Ok(Arc::new(Self {
            handle,
            stop: Mutex::new(Some(stop_tx)),
        }))
    }

    fn run<T: Send + 'static>(&self, future: impl Future<Output = io::Result<T>> + Send + 'static) -> io::Result<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.handle.spawn(async move {
            let _ = tx.send(future.await);
        });
        rx.recv().map_err(|_| io::Error::other("Bluetooth runtime stopped"))?
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.lock().take() {
            let _ = stop.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IAP2_IPHONE_UUID: Uuid = Uuid::from_u128(0x00000000_deca_fade_deca_deafdecacafe);

    fn element(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![(kind << 3) | 5, body.len() as u8];
        out.extend_from_slice(body);
        out
    }

    fn uint16(v: u16) -> Vec<u8> {
        let mut out = vec![0x09];
        out.extend_from_slice(&v.to_be_bytes());
        out
    }

    fn uuid16_element(v: u16) -> Vec<u8> {
        let mut out = vec![0x19];
        out.extend_from_slice(&v.to_be_bytes());
        out
    }

    fn record(channel: u8) -> Vec<u8> {
        let l2cap = element(6, &uuid16_element(0x0100));
        let rfcomm = element(6, &[uuid16_element(0x0003), vec![0x08, channel]].concat());
        let protocols = element(6, &[l2cap, rfcomm].concat());
        element(6, &[uint16(0x0004), protocols].concat())
    }

    #[test]
    fn request_encodes_uuid128_attribute_and_continuation() {
        let request = service_search_attribute_request(0x0102, IAP2_IPHONE_UUID, &[0xAA, 0xBB]).unwrap();
        let mut expected = vec![0x06, 0x01, 0x02, 0x00, 29, 0x35, 17, 0x1C];
        expected.extend_from_slice(IAP2_IPHONE_UUID.as_bytes());
        expected.extend_from_slice(&[0xFF, 0xFF, 0x35, 0x03, 0x09, 0x00, 0x04, 0x02, 0xAA, 0xBB]);
        assert_eq!(request, expected);
    }

    #[test]
    fn request_rejects_long_continuation() {
        assert!(service_search_attribute_request(1, IAP2_IPHONE_UUID, &[0; 17]).is_err());
    }

    #[test]
    fn response_yields_attribute_lists_and_continuation() {
        let lists = element(6, &record(5));
        let mut params = (lists.len() as u16).to_be_bytes().to_vec();
        params.extend_from_slice(&lists);
        params.extend_from_slice(&[0x01, 0x7F]);
        let mut pdu = vec![0x07, 0x00, 0x03];
        pdu.extend_from_slice(&(params.len() as u16).to_be_bytes());
        pdu.extend_from_slice(&params);
        let part = parse_service_search_attribute_response(&pdu, 3).unwrap();
        assert_eq!(part.attribute_lists, lists.as_slice());
        assert_eq!(part.continuation, &[0x7F]);
        assert!(parse_service_search_attribute_response(&pdu, 4).is_err());
    }

    #[test]
    fn error_response_is_reported() {
        let pdu = [0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x03];
        let error = parse_service_search_attribute_response(&pdu, 1).err().unwrap();
        assert_eq!(error, "SDP error 0x0003");
    }

    #[test]
    fn truncated_response_is_an_error() {
        assert!(parse_service_search_attribute_response(&[0x07, 0x00, 0x01, 0x00, 0x09, 0x00], 1).is_err());
    }

    #[test]
    fn channel_is_found_in_protocol_descriptor_list() {
        let lists = element(6, &[record(9), record(3)].concat());
        assert_eq!(rfcomm_channel(&lists).unwrap(), Some(9));
    }

    #[test]
    fn no_record_means_no_channel() {
        assert_eq!(rfcomm_channel(&[]).unwrap(), None);
        assert_eq!(rfcomm_channel(&[0x35, 0x00]).unwrap(), None);
    }

    #[test]
    fn record_without_rfcomm_has_no_channel() {
        let l2cap = element(6, &[uuid16_element(0x0100), uint16(0x0019)].concat());
        let protocols = element(6, &l2cap);
        let lists = element(6, &element(6, &[uint16(0x0004), protocols].concat()));
        assert_eq!(rfcomm_channel(&lists).unwrap(), None);
    }

    #[test]
    fn malformed_elements_do_not_panic() {
        assert!(rfcomm_channel(&[0x35, 0x05, 0x09]).is_err());
        assert!(rfcomm_channel(&[0x37, 0xFF, 0xFF, 0xFF, 0xFF]).is_err());
        let mut deep = vec![0x35, 0x00];
        for _ in 0..20 {
            deep = element(6, &deep);
        }
        assert!(rfcomm_channel(&deep).is_err());
    }

    #[test]
    fn uuid16_uses_bluetooth_base() {
        assert_eq!(uuid16(0x0003).to_string(), "00000003-0000-1000-8000-00805f9b34fb");
    }

    #[test]
    #[ignore = "needs BlueZ and a powered adapter"]
    fn prints_radio_address_and_paired_devices() {
        let bluetooth = open().unwrap();
        println!("radio address: {}", bluetooth.radio_address().unwrap());
        for device in bluetooth.paired_devices().unwrap() {
            println!(
                "paired: {} {} class=0x{:06x} connected={}",
                device.address, device.name, device.class_of_device, device.connected
            );
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
    }

    /// Run as `CARS_BT_ADDRESS=AA:BB:CC:DD:EE:FF [CARS_BT_UUID=<uuid>] cargo test -p cars-platform
    /// connects_and_prints_first_bytes -- --ignored --nocapture`. The UUID defaults to the iPhone's iAP2 service, for
    /// which the iAP2 link detect bytes are sent first (override with `CARS_BT_SEND_HEX`, empty to send nothing); the
    /// read gives up after 15 s.
    #[test]
    #[ignore = "needs a paired device; set CARS_BT_ADDRESS"]
    fn connects_and_prints_first_bytes() {
        let address = std::env::var("CARS_BT_ADDRESS").expect("set CARS_BT_ADDRESS");
        let service = std::env::var("CARS_BT_UUID")
            .map(|s| s.parse::<Uuid>().expect("CARS_BT_UUID is not a UUID"))
            .unwrap_or(IAP2_IPHONE_UUID);
        let send = match std::env::var("CARS_BT_SEND_HEX") {
            Ok(hex) => hex,
            Err(_) if service == IAP2_IPHONE_UUID => "ff550200ee10".to_owned(),
            Err(_) => String::new(),
        };
        let send: Vec<u8> = (0..send.len() / 2)
            .map(|i| u8::from_str_radix(&send[i * 2..i * 2 + 2], 16).expect("CARS_BT_SEND_HEX is not hex"))
            .collect();
        let bluetooth = BluezBluetooth::open().unwrap();
        let (link, route) = bluetooth.connect_rfcomm_with_route(&address, service).unwrap();
        println!("connected to {service} on {address} via {route:?}");
        let link: Arc<dyn RfcommLink> = Arc::from(link);
        if !send.is_empty() {
            link.write_all(&send).unwrap();
            println!("sent {}", hex(&send));
        }
        let closer = link.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(15));
            closer.close();
        });
        let mut buf = [0u8; 256];
        let n = link.read(&mut buf).unwrap();
        println!("first {n} bytes: {}", hex(&buf[..n]));
        link.close();
    }
}
