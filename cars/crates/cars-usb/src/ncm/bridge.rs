// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/NcmUsbBridge.kt).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cars_core::Diag;
use cars_core::time::{deadline_after_millis, nano_time, remaining_millis};
use parking_lot::Mutex;
use tracing::info;

use crate::iphone::configuration::TAG;
use crate::{EthernetLink, UsbConfigurationDesc, UsbDeviceHandle, UsbEndpointDesc, UsbError, UsbInterfaceHandle};

use super::discovery::NcmFunction;
use super::ntb16::{NTH16_SIG, Ntb16Codec, read_u16, read_u32};
use super::traffic::NcmTrafficCounter;

const READ_CHUNK_BYTES: usize = 32 * 1024;
const READ_POLL_MILLIS: u64 = 100;
const USB_PACKET_SIZE: usize = 512;
const NTH16_LENGTH: usize = 12;
const MAX_RESYNCS_PER_WINDOW: usize = 16;
const RESYNC_WINDOW_NANOS: u64 = 10_000_000_000;
const LOGGED_RESYNCS: u64 = 5;
pub(crate) const USB_SETUP_ATTEMPTS: u32 = 5;
const USB_SETUP_RETRY_MILLIS: u64 = 100;
const STATUS_POLL_TIMEOUT_MILLIS: u64 = 20;
const STATUS_POLL_INTERVAL_MILLIS: u64 = 500;
const STATUS_SLEEP_SLICE_MILLIS: u64 = 20;
pub(crate) const NOT_READY_WRITE_TIMEOUT_MILLIS: u64 = 20;
const MAX_QUEUED_FRAMES: usize = 256;
const MAX_QUEUED_BYTES: usize = 1 << 20;

const USB_DIR_IN_STANDARD: u8 = 0x80;
const USB_INTERFACE_DESCRIPTOR_TYPE: u8 = 0x04;
const USB_REQUEST_GET_DESCRIPTOR: u8 = 0x06;
const USB_STRING_DESCRIPTOR_TYPE: u8 = 0x03;
const CDC_FUNCTIONAL_DESCRIPTOR_TYPE: u8 = 0x24;
const CDC_ETHERNET_SUBTYPE: u8 = 0x0f;
const USB_ENGLISH_US: u16 = 0x0409;
const USB_CONTROL_TIMEOUT_MILLIS: u64 = 1_000;

#[derive(Default)]
struct StateLock {
    closed: bool,
    failure: Option<String>,
}

#[derive(Default)]
struct WriteState {
    sequence: u16,
    logged_write_timeout: bool,
    bulk_out_accepted: bool,
    not_ready_frames: u64,
}

#[derive(Default)]
struct ReadState {
    frames: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    buffered: Vec<u8>,
    optional_short_packet_pad: bool,
    resync_times: VecDeque<u64>,
    resync_count: u64,
    resync_reason: Option<String>,
    resync_skipped: usize,
}

/// A blocking NCM data pipe that moves Ethernet frames as NTB16 blocks over bulk endpoints.
///
/// The caller opens the USB device while the CarPlay configuration is already active; this bridge
/// claims only the NCM control/data interfaces and releases them on close. The device handle stays
/// with the caller. All calls may block.
pub struct NcmUsbBridge {
    data: Arc<dyn UsbInterfaceHandle>,
    out_endpoint: u8,
    in_endpoint: u8,
    claimed: Vec<Arc<dyn UsbInterfaceHandle>>,
    descriptor_mac: Option<[u8; 6]>,
    diag: Diag,
    // A full-speed link uses 64-byte packets; the short-packet pad follows the real packet size.
    usb_packet_size: usize,
    state: Mutex<StateLock>,
    read: Mutex<ReadState>,
    write: Mutex<WriteState>,
    // nano_time never returns 0, so 0 means the iPhone has not taken a frame yet.
    link_opened_at_nanos: AtomicU64,
    traffic: NcmTrafficCounter,
    status_running: Arc<AtomicBool>,
    status_thread: Mutex<Option<JoinHandle<()>>>,
}

impl NcmUsbBridge {
    pub(crate) fn new(
        data: Arc<dyn UsbInterfaceHandle>,
        out_endpoint: UsbEndpointDesc,
        in_endpoint: UsbEndpointDesc,
        status: Option<(Arc<dyn UsbInterfaceHandle>, UsbEndpointDesc)>,
        claimed: Vec<Arc<dyn UsbInterfaceHandle>>,
        descriptor_host_mac: Option<[u8; 6]>,
        diag: Diag,
    ) -> Arc<Self> {
        let usb_packet_size = if in_endpoint.max_packet_size > 0 {
            usize::from(in_endpoint.max_packet_size)
        } else {
            USB_PACKET_SIZE
        };
        let status_running = Arc::new(AtomicBool::new(status.is_some()));
        let status_thread = status.and_then(|(interface, endpoint)| {
            let running = status_running.clone();
            std::thread::Builder::new()
                .name("ncm-status-in".to_string())
                .spawn(move || drain_status(interface, endpoint, running))
                .ok()
        });
        Arc::new(Self {
            data,
            out_endpoint: out_endpoint.address,
            in_endpoint: in_endpoint.address,
            claimed,
            descriptor_mac: descriptor_host_mac,
            diag,
            usb_packet_size,
            state: Mutex::new(StateLock::default()),
            read: Mutex::new(ReadState::default()),
            write: Mutex::new(WriteState::default()),
            link_opened_at_nanos: AtomicU64::new(0),
            traffic: NcmTrafficCounter::new(),
            status_running,
            status_thread: Mutex::new(status_thread),
        })
    }

    /// Claims and activates the NCM control/data interfaces. The device handle stays open on failure.
    pub fn open(
        device: Arc<dyn UsbDeviceHandle>,
        configuration: &UsbConfigurationDesc,
        function: &NcmFunction,
        diag: Diag,
    ) -> Result<Arc<Self>, UsbError> {
        let mut claimed: Vec<Arc<dyn UsbInterfaceHandle>> = Vec::with_capacity(2);
        match Self::claim_function(&*device, configuration, function, &mut claimed) {
            Ok((data, status, descriptor_host_mac)) => Ok(Self::new(
                data,
                function.bulk_out,
                function.bulk_in,
                status,
                claimed,
                descriptor_host_mac,
                diag,
            )),
            Err(error) => {
                for interface in claimed.iter().rev() {
                    interface.release();
                }
                Err(error)
            }
        }
    }

    fn claim_function(
        device: &dyn UsbDeviceHandle,
        configuration: &UsbConfigurationDesc,
        function: &NcmFunction,
        claimed: &mut Vec<Arc<dyn UsbInterfaceHandle>>,
    ) -> Result<
        (
            Arc<dyn UsbInterfaceHandle>,
            Option<(Arc<dyn UsbInterfaceHandle>, UsbEndpointDesc)>,
            Option<[u8; 6]>,
        ),
        UsbError,
    > {
        let descriptor_host_mac = read_ncm_host_mac(device, &configuration.raw, function.control.number);
        info!(
            target: TAG,
            "ncm descriptor hostMac={}",
            descriptor_host_mac.map_or("unavailable".to_string(), |mac| mac_string(&mac))
        );
        // Apple's Ethernet function exposes control and data as alternate settings of the
        // same interface id, so it must be claimed once and switched with set_alt_setting.
        let same_interface = function.control.number == function.data.number;
        let first = if same_interface {
            &function.data
        } else {
            &function.control
        };
        let first_claimed = retry_usb_setup(USB_SETUP_ATTEMPTS, pause_millis, || {
            device.claim_interface(first.number).ok()
        });
        info!(
            target: TAG,
            "claim iface={}/{} class={} subclass={} proto={} ok={} attempts={}",
            first.number,
            first.alternate_setting,
            first.class,
            first.subclass,
            first.protocol,
            first_claimed.is_some(),
            first_claimed.as_ref().map_or(USB_SETUP_ATTEMPTS, |(attempts, _)| *attempts),
        );
        let Some((_, first_handle)) = first_claimed else {
            return Err(UsbError::DeviceUnavailable(format!(
                "could not claim the NCM interface {}",
                first.number
            )));
        };
        claimed.push(first_handle.clone());
        let data_handle = if same_interface {
            first_handle.clone()
        } else {
            let data_claimed = retry_usb_setup(USB_SETUP_ATTEMPTS, pause_millis, || {
                device.claim_interface(function.data.number).ok()
            });
            info!(
                target: TAG,
                "claim iface={}/{} class={} ok={} attempts={}",
                function.data.number,
                function.data.alternate_setting,
                function.data.class,
                data_claimed.is_some(),
                data_claimed.as_ref().map_or(USB_SETUP_ATTEMPTS, |(attempts, _)| *attempts),
            );
            let Some((_, data_handle)) = data_claimed else {
                return Err(UsbError::DeviceUnavailable(format!(
                    "could not claim the NCM data interface {}",
                    function.data.number
                )));
            };
            claimed.push(data_handle.clone());
            data_handle
        };
        let alt_selected = retry_usb_setup(USB_SETUP_ATTEMPTS, pause_millis, || {
            data_handle.set_alt_setting(function.data.alternate_setting).ok()
        });
        info!(
            target: TAG,
            "setInterface iface={}/{} ok={} attempts={}",
            function.data.number,
            function.data.alternate_setting,
            alt_selected.is_some(),
            alt_selected.as_ref().map_or(USB_SETUP_ATTEMPTS, |(attempts, _)| *attempts),
        );
        if alt_selected.is_none() {
            return Err(UsbError::DeviceUnavailable(
                "could not select the NCM data alternate setting".to_string(),
            ));
        }
        info!(
            target: TAG,
            "ncm status endpoint={}",
            function
                .status_in
                .map_or("none".to_string(), |endpoint| format!("0x{:x}", endpoint.address))
        );
        Ok((
            data_handle,
            function.status_in.map(|endpoint| (first_handle, endpoint)),
            descriptor_host_mac,
        ))
    }

    fn check_open(&self) -> Result<(), UsbError> {
        let state = self.state.lock();
        if let Some(failure) = &state.failure {
            return Err(UsbError::DeviceUnavailable(failure.clone()));
        }
        if state.closed {
            return Err(UsbError::DeviceUnavailable("NCM bridge is closed".to_string()));
        }
        Ok(())
    }

    fn fail_session(&self, message: String) -> UsbError {
        let mut state = self.state.lock();
        if state.failure.is_none() {
            state.failure = Some(message.clone());
        }
        UsbError::DeviceUnavailable(message)
    }

    fn read_chunk(&self, read: &mut ReadState, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        self.check_open()?;
        match self
            .data
            .bulk_in(self.in_endpoint, READ_CHUNK_BYTES, timeout_millis.max(1))
        {
            Ok(Some(chunk)) if !chunk.is_empty() => Ok(Some(chunk)),
            Ok(_) => Ok(None),
            Err(UsbError::Protocol(message)) => {
                self.check_open()?;
                self.recover_from_read_error(read, &message)?;
                Ok(None)
            }
            Err(error) => {
                self.check_open()?;
                Err(self.fail_session(format!("NCM read failed: {error}")))
            }
        }
    }

    /// A damaged bulk-in transfer (CRC, babble, a stall) can surface as an error that carries none
    /// of its bytes, so whatever is buffered may be the head of a block whose tail is lost. Drop it
    /// and let resynchronization realign on the next valid header. Every error is charged against
    /// the same window as other stream damage, so a persistent fault still fails the session.
    fn recover_from_read_error(&self, read: &mut ReadState, message: &str) -> Result<(), UsbError> {
        let reason = format!("NCM read error: {message}");
        self.charge_resync(read, &reason)?;
        if read.resync_reason.is_none() {
            read.resync_count += 1;
            read.resync_reason = Some(reason);
            read.resync_skipped = 0;
        }
        read.resync_skipped += read.buffered.len();
        read.buffered.clear();
        read.optional_short_packet_pad = false;
        Ok(())
    }

    fn charge_resync(&self, read: &mut ReadState, reason: &str) -> Result<(), UsbError> {
        let now = nano_time();
        while read
            .resync_times
            .front()
            .is_some_and(|first| now.saturating_sub(*first) > RESYNC_WINDOW_NANOS)
        {
            read.resync_times.pop_front();
        }
        if read.resync_times.len() >= MAX_RESYNCS_PER_WINDOW {
            return Err(self.fail_session(format!("{reason} (repeated)")));
        }
        read.resync_times.push_back(now);
        Ok(())
    }

    fn drain_frames(&self, read: &mut ReadState) -> Result<(), UsbError> {
        loop {
            // wBlockLength describes the complete NTB. A packet-aligned USB transfer may end
            // with a ZLP (no byte in the buffer), or carry one zero byte to force a short packet.
            // Do not wait for that optional byte or consume the next NTB's header as padding.
            // Keep this state when the pad/header arrives in a later USB completion.
            if read.optional_short_packet_pad && !read.buffered.is_empty() {
                read.optional_short_packet_pad = false;
                match read.buffered.first().copied() {
                    Some(0) => discard(read, 1),
                    Some(first) if u32::from(first) == NTH16_SIG & 0xff => {}
                    _ => {
                        if !self.resynchronize(read, "Invalid NTB16 short-packet pad")? {
                            return Ok(());
                        }
                    }
                }
            }
            if read.buffered.len() < NTH16_LENGTH {
                return Ok(());
            }
            let block_length = read_u16(&read.buffered, 8).unwrap_or(0);
            if read_u32(&read.buffered, 0) != Some(NTH16_SIG) {
                if !self.resynchronize(read, "NCM read buffer does not begin with an NTB16 header")? {
                    return Ok(());
                }
                continue;
            }
            if block_length < 28 {
                if !self.resynchronize(read, &format!("Invalid NTB16 block length {block_length}"))? {
                    return Ok(());
                }
                continue;
            }
            if read.buffered.len() < block_length {
                return Ok(());
            }
            for frame in Ntb16Codec::parse_range(&read.buffered, 0, block_length)? {
                self.enqueue_frame(read, frame)?;
            }
            discard(read, block_length);
            read.optional_short_packet_pad = block_length.is_multiple_of(self.usb_packet_size);
            self.finish_resync(read);
        }
    }

    /// A bulk transfer that failed part way (babble, CRC, a dropped packet) can be reaped as a
    /// normal completion with whatever bytes arrived, or as an error that carries none (see
    /// `recover_from_read_error`), so a damaged NTB can leave the stream misaligned. Like Linux
    /// cdc_ncm, drop the damaged bytes and continue at the next valid NTB16 header; TCP resends
    /// what was lost. Returns false while no header is buffered yet. Damage that keeps recurring
    /// within `RESYNC_WINDOW_NANOS` still fails the session.
    fn resynchronize(&self, read: &mut ReadState, reason: &str) -> Result<bool, UsbError> {
        if read.resync_reason.is_none() {
            self.charge_resync(read, reason)?;
            read.resync_count += 1;
            read.resync_reason = Some(reason.to_string());
            read.resync_skipped = 0;
        }
        let last_start = read.buffered.len().saturating_sub(NTH16_LENGTH);
        let next = (1..=last_start).find(|offset| plausible_header_at(&read.buffered, *offset));
        // Without a header, keep the bytes that could still be the start of one.
        let skipped = next.unwrap_or_else(|| read.buffered.len().saturating_sub(NTH16_LENGTH - 1));
        discard(read, skipped);
        read.resync_skipped += skipped;
        Ok(next.is_some())
    }

    fn finish_resync(&self, read: &mut ReadState) {
        let Some(reason) = read.resync_reason.take() else {
            return;
        };
        if read.resync_count <= LOGGED_RESYNCS || read.resync_count.is_multiple_of(50) {
            (self.diag)(&format!(
                "NCM resynchronized after {reason}; skipped={} resyncs={}",
                read.resync_skipped, read.resync_count
            ));
        }
    }

    fn enqueue_frame(&self, read: &mut ReadState, frame: Vec<u8>) -> Result<(), UsbError> {
        if read.frames.len() >= MAX_QUEUED_FRAMES || read.queued_bytes + frame.len() > MAX_QUEUED_BYTES {
            return Err(self.fail_session("NCM frame queue exceeded its bounds".to_string()));
        }
        read.queued_bytes += frame.len();
        read.frames.push_back(frame);
        Ok(())
    }

    fn poll_frame(&self, read: &mut ReadState) -> Option<Vec<u8>> {
        let frame = read.frames.pop_front()?;
        read.queued_bytes -= frame.len();
        self.traffic.received(&frame);
        Some(frame)
    }
}

impl EthernetLink for NcmUsbBridge {
    fn host_mac(&self) -> Option<[u8; 6]> {
        self.descriptor_mac
    }

    /// Wraps one Ethernet frame in one NTB16 block and writes it to bulk OUT.
    fn send(&self, frame: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
        let mut write = self.write.lock();
        self.check_open()?;
        if timeout_millis == 0 {
            return Err(UsbError::InvalidArgument("timeoutMillis must be positive".to_string()));
        }
        let sequence = {
            self.check_open()?;
            let sequence = write.sequence;
            write.sequence = write.sequence.wrapping_add(1);
            sequence
        };
        let block = Ntb16Codec::build(frame, sequence)?;
        // Until the phone takes its first frame, every frame waiting out the full timeout makes
        // each USBMUX write of the iAP2 handshake finish only when one expires (~2 s per step).
        // A frame that cannot go out at once is dropped, as it was after the full timeout.
        let timeout = if write.bulk_out_accepted {
            timeout_millis
        } else {
            timeout_millis.min(NOT_READY_WRITE_TIMEOUT_MILLIS)
        };
        let short_write = match self.data.bulk_out(self.out_endpoint, &block, timeout) {
            Ok(()) => None,
            // Before StartCarPlaySession the phone keeps the NCM data path NAKed. The resulting
            // timeout or stall is not a detach and later packets must be allowed to retry.
            Err(UsbError::TimedOut(_) | UsbError::Protocol(_) | UsbError::ShortWrite { transferred: 0, .. }) => {
                if !write.bulk_out_accepted {
                    write.not_ready_frames += 1;
                }
                if !write.logged_write_timeout {
                    write.logged_write_timeout = true;
                    info!(target: TAG, "ncm bulk-out not ready; retaining bridge for retry");
                }
                return Ok(());
            }
            Err(UsbError::ShortWrite { transferred, total }) => Some((transferred, total)),
            Err(error) => return Err(error),
        };
        if !write.bulk_out_accepted {
            write.bulk_out_accepted = true;
            self.link_opened_at_nanos.store(nano_time(), Ordering::SeqCst);
            (self.diag)(&format!(
                "NCM bulk-out ready after {} dropped frames",
                write.not_ready_frames
            ));
        }
        if let Some((transferred, total)) = short_write {
            return Err(UsbError::DeviceUnavailable(format!(
                "NCM write transferred {transferred} of {total} bytes"
            )));
        }
        self.traffic.sent();
        if write.logged_write_timeout {
            write.logged_write_timeout = false;
            info!(target: TAG, "ncm bulk-out became ready");
        }
        Ok(())
    }

    /// Returns the next complete Ethernet frame, or None when `timeout_millis` elapses without one.
    /// USB reads may split or coalesce NTB blocks; this method reassembles whole blocks internally.
    fn recv(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        if timeout_millis == 0 {
            return Err(UsbError::InvalidArgument("timeoutMillis must be positive".to_string()));
        }
        let mut read = self.read.lock();
        self.check_open()?;
        if let Some(frame) = self.poll_frame(&mut read) {
            return Ok(Some(frame));
        }

        let deadline = deadline_after_millis(timeout_millis);
        loop {
            self.drain_frames(&mut read)?;
            if let Some(frame) = self.poll_frame(&mut read) {
                return Ok(Some(frame));
            }
            let remaining = remaining_millis(deadline);
            if remaining == 0 {
                return Ok(None);
            }
            let Some(chunk) = self.read_chunk(&mut read, remaining.min(READ_POLL_MILLIS))? else {
                continue;
            };
            read.buffered.extend_from_slice(&chunk);
        }
    }

    fn link_opened_at_nanos(&self) -> Option<u64> {
        match self.link_opened_at_nanos.load(Ordering::SeqCst) {
            0 => None,
            nanos => Some(nanos),
        }
    }

    /// Frames to and from the iPhone so far, for a report line; see `NcmTrafficCounter`.
    fn traffic_summary(&self, air_play_port: Option<u16>) -> String {
        self.traffic.summary(air_play_port)
    }

    /// Whether the iPhone tried to connect to `port` at or after `since_nanos`; see `NcmTrafficCounter`.
    fn connection_attempt_since(&self, port: u16, since_nanos: u64) -> bool {
        self.traffic.connection_attempt_since(port, since_nanos)
    }

    fn close(&self) {
        self.status_running.store(false, Ordering::SeqCst);
        {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
        }
        if let Some(thread) = self.status_thread.lock().take() {
            let _ = thread.join();
        }
        for interface in self.claimed.iter().rev() {
            interface.release();
        }
    }
}

impl Drop for NcmUsbBridge {
    fn drop(&mut self) {
        self.close();
    }
}

fn discard(read: &mut ReadState, count: usize) {
    read.buffered.drain(..count.min(read.buffered.len()));
}

/// Stricter than the normal path, so payload bytes are unlikely to pass as a header.
fn plausible_header_at(buffered: &[u8], offset: usize) -> bool {
    if read_u32(buffered, offset) != Some(NTH16_SIG) {
        return false;
    }
    let (Some(header_length), Some(block_length), Some(ndp_index)) = (
        read_u16(buffered, offset + 4),
        read_u16(buffered, offset + 8),
        read_u16(buffered, offset + 10),
    ) else {
        return false;
    };
    header_length == NTH16_LENGTH
        && block_length >= 28
        && ndp_index >= NTH16_LENGTH
        && ndp_index % 4 == 0
        && ndp_index + 8 <= block_length
}

fn drain_status(interface: Arc<dyn UsbInterfaceHandle>, endpoint: UsbEndpointDesc, running: Arc<AtomicBool>) {
    let buffer_length = usize::from(endpoint.max_packet_size).max(64);
    let mut logged_first = false;
    while running.load(Ordering::SeqCst) {
        // Notifications are rare, small interrupt packets that are only logged.
        let received = match interface.interrupt_in(endpoint.address, buffer_length, STATUS_POLL_TIMEOUT_MILLIS) {
            Ok(received) => received.unwrap_or_default(),
            Err(_) => return,
        };
        if received.is_empty() {
            sleep_while_running(&running, STATUS_POLL_INTERVAL_MILLIS);
            continue;
        }
        if !logged_first {
            logged_first = true;
            info!(
                target: TAG,
                "ncm status notification bytes={} data={}",
                received.len(),
                hex(&received, 32)
            );
        }
    }
}

fn sleep_while_running(running: &AtomicBool, millis: u64) {
    let mut slept = 0;
    while slept < millis && running.load(Ordering::SeqCst) {
        let slice = STATUS_SLEEP_SLICE_MILLIS.min(millis - slept);
        std::thread::sleep(Duration::from_millis(slice));
        slept += slice;
    }
}

fn pause_millis(millis: u64) {
    std::thread::sleep(Duration::from_millis(millis));
}

fn hex(bytes: &[u8], limit: usize) -> String {
    bytes.iter().take(limit).map(|byte| format!("{byte:02x}")).collect()
}

fn mac_string(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Retries a USB setup call that a vendor kernel can lose to its own cdc_ncm driver, which may
/// rebind between the forced detach and the claim. Returns the successful attempt and its result.
pub(crate) fn retry_usb_setup<T>(
    attempts: u32,
    mut pause: impl FnMut(u64),
    mut action: impl FnMut() -> Option<T>,
) -> Option<(u32, T)> {
    for attempt in 1..=attempts {
        if let Some(result) = action() {
            return Some((attempt, result));
        }
        if attempt < attempts {
            pause(USB_SETUP_RETRY_MILLIS);
        }
    }
    None
}

fn read_ncm_host_mac(device: &dyn UsbDeviceHandle, raw: &[u8], control_interface: u8) -> Option<[u8; 6]> {
    let index = ethernet_mac_string_index(raw, control_interface)?;
    let buffer = device
        .control_in(
            USB_DIR_IN_STANDARD,
            USB_REQUEST_GET_DESCRIPTOR,
            (u16::from(USB_STRING_DESCRIPTOR_TYPE) << 8) | u16::from(index),
            USB_ENGLISH_US,
            256,
            USB_CONTROL_TIMEOUT_MILLIS,
        )
        .ok()?;
    if buffer.len() < 4 || *buffer.get(1)? != USB_STRING_DESCRIPTOR_TYPE {
        return None;
    }
    let descriptor_length = usize::from(*buffer.first()?).min(buffer.len());
    if descriptor_length < 4 {
        return None;
    }
    let units: Vec<u16> = buffer
        .get(2..descriptor_length)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let hex: Vec<u8> = String::from_utf16_lossy(&units)
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|digit| digit as u8)
        .collect();
    if hex.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (slot, pair) in mac.iter_mut().zip(hex.as_chunks::<2>().0.iter()) {
        let text = std::str::from_utf8(pair).ok()?;
        *slot = u8::from_str_radix(text, 16).ok()?;
    }
    Some(mac)
}

fn ethernet_mac_string_index(raw: &[u8], control_interface: u8) -> Option<u8> {
    let mut offset = 0usize;
    let mut current_interface: Option<u8> = None;
    while offset + 2 <= raw.len() {
        let length = usize::from(*raw.get(offset)?);
        let descriptor_type = *raw.get(offset + 1)?;
        if length < 2 || offset + length > raw.len() {
            return None;
        }
        if descriptor_type == USB_INTERFACE_DESCRIPTOR_TYPE && length >= 9 {
            current_interface = raw.get(offset + 2).copied();
        } else if descriptor_type == CDC_FUNCTIONAL_DESCRIPTOR_TYPE
            && length >= 4
            && current_interface == Some(control_interface)
            && raw.get(offset + 2).copied() == Some(CDC_ETHERNET_SUBTYPE)
        {
            return raw.get(offset + 3).copied().filter(|index| *index != 0);
        }
        offset += length;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use super::*;
    use crate::UsbDeviceInfo;
    use crate::UsbInterfaceDesc;

    #[derive(Default)]
    struct FakeInterface {
        chunks: Mutex<VecDeque<Vec<u8>>>,
        completions: AtomicUsize,
        write_results: Mutex<VecDeque<bool>>,
        write_errors: Mutex<VecDeque<UsbError>>,
        read_errors: Mutex<VecDeque<String>>,
        failing_reads: AtomicBool,
        write_timeouts: Mutex<Vec<u64>>,
        writes: Mutex<Vec<Vec<u8>>>,
        status_polls: AtomicUsize,
        releases: AtomicUsize,
        alt_settings: Mutex<Vec<u8>>,
    }

    impl UsbInterfaceHandle for FakeInterface {
        fn set_alt_setting(&self, alternate_setting: u8) -> Result<(), UsbError> {
            self.alt_settings.lock().push(alternate_setting);
            Ok(())
        }

        fn bulk_out(&self, _endpoint: u8, data: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
            self.write_timeouts.lock().push(timeout_millis);
            self.writes.lock().push(data.to_vec());
            if let Some(error) = self.write_errors.lock().pop_front() {
                return Err(error);
            }
            if self.write_results.lock().pop_front().unwrap_or(true) {
                Ok(())
            } else {
                Err(UsbError::TimedOut("bulk out timed out".to_string()))
            }
        }

        fn bulk_in(&self, _endpoint: u8, _max_len: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            if self.failing_reads.load(Ordering::SeqCst) {
                return Err(UsbError::Protocol("persistent bulk-in fault".to_string()));
            }
            if let Some(message) = self.read_errors.lock().pop_front() {
                return Err(UsbError::Protocol(message));
            }
            let chunk = self.chunks.lock().pop_front();
            if chunk.is_some() {
                self.completions.fetch_add(1, Ordering::SeqCst);
            } else {
                std::thread::sleep(Duration::from_millis(timeout_millis.min(2)));
            }
            Ok(chunk)
        }

        fn interrupt_in(
            &self,
            _endpoint: u8,
            _max_len: usize,
            _timeout_millis: u64,
        ) -> Result<Option<Vec<u8>>, UsbError> {
            self.status_polls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }

        fn release(&self) {
            self.releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn endpoint(address: u8, max_packet_size: u16) -> UsbEndpointDesc {
        UsbEndpointDesc {
            address,
            attributes: 0x02,
            max_packet_size,
        }
    }

    fn diagnostics_sink() -> (Diag, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let diag: Diag = Arc::new(move |line: &str| sink.lock().push(line.to_string()));
        (diag, lines)
    }

    fn bridge(interface: &Arc<FakeInterface>, packet_size: u16) -> (Arc<NcmUsbBridge>, Arc<Mutex<Vec<String>>>) {
        let (diag, lines) = diagnostics_sink();
        let bridge = NcmUsbBridge::new(
            interface.clone(),
            endpoint(0x06, packet_size),
            endpoint(0x85, packet_size),
            None,
            Vec::new(),
            None,
            diag,
        );
        (bridge, lines)
    }

    fn aligned_frame() -> Vec<u8> {
        (0..484).map(|index| (index * 31) as u8).collect()
    }

    fn small_frame() -> Vec<u8> {
        vec![0x33, 0x33, 0, 0, 0, 1, 0x86, 0xdd]
    }

    fn build(frame: &[u8], sequence: u16) -> Vec<u8> {
        Ntb16Codec::build(frame, sequence).unwrap()
    }

    fn unpadded(frame: &[u8], sequence: u16) -> Vec<u8> {
        let block = build(frame, sequence);
        assert_eq!(1, block.len() % 512);
        block[..block.len() - 1].to_vec()
    }

    fn concat(parts: &[&[u8]]) -> Vec<u8> {
        parts.iter().flat_map(|part| part.iter().copied()).collect()
    }

    fn with_chunks(
        chunks: Vec<Vec<u8>>,
        packet_size: u16,
        check: impl FnOnce(&NcmUsbBridge, &FakeInterface),
    ) -> Vec<String> {
        let interface = Arc::new(FakeInterface::default());
        interface.chunks.lock().extend(chunks);
        let (bridge, lines) = bridge(&interface, packet_size);
        check(&bridge, &interface);
        bridge.close();
        lines.lock().clone()
    }

    fn recv(bridge: &NcmUsbBridge) -> Option<Vec<u8>> {
        bridge.recv(50).unwrap()
    }

    #[test]
    fn complete_aligned_block_does_not_wait_for_an_extra_byte() {
        let aligned = aligned_frame();
        with_chunks(vec![unpadded(&aligned, 1)], 512, |ncm, interface| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(1, interface.completions.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn adjacent_aligned_blocks_keep_both_headers_and_all_frames() {
        let aligned = aligned_frame();
        let second: Vec<u8> = (0..996).map(|index| (index * 17) as u8).collect();
        let chunk = concat(&[&unpadded(&aligned, 1), &unpadded(&second, 2), &build(&small_frame(), 3)]);
        with_chunks(vec![chunk], 512, |ncm, interface| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(Some(second.clone()), recv(ncm));
            assert_eq!(Some(small_frame()), recv(ncm));
            assert_eq!(1, interface.completions.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn optional_zero_pad_and_following_block_can_share_a_completion() {
        let aligned = aligned_frame();
        let chunk = concat(&[&build(&aligned, 1), &build(&small_frame(), 2)]);
        with_chunks(vec![chunk], 512, |ncm, _| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(Some(small_frame()), recv(ncm));
        });
    }

    fn check_split_following_block(padded: bool) {
        let aligned = aligned_frame();
        let following = build(&small_frame(), 2);
        let mut chunks = vec![unpadded(&aligned, 1)];
        if padded {
            chunks.push(vec![0]);
        }
        chunks.extend([
            following[0..1].to_vec(),
            following[1..3].to_vec(),
            following[3..12].to_vec(),
            following[12..].to_vec(),
        ]);
        with_chunks(chunks, 512, |ncm, interface| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(1, interface.completions.load(Ordering::SeqCst));
            assert_eq!(Some(small_frame()), recv(ncm));
            assert!(interface.chunks.lock().is_empty());
        });
    }

    #[test]
    fn optional_pad_and_next_header_can_arrive_in_separate_partial_reads() {
        check_split_following_block(true);
    }

    #[test]
    fn unpadded_next_header_can_arrive_in_separate_partial_reads() {
        check_split_following_block(false);
    }

    #[test]
    fn nonzero_garbage_after_aligned_block_is_skipped_and_the_next_block_recovered() {
        let aligned = aligned_frame();
        let first = concat(&[&unpadded(&aligned, 1), &[0x55]]);
        let diagnostics = with_chunks(vec![first, build(&small_frame(), 2)], 512, |ncm, _| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(Some(small_frame()), recv(ncm));
        });
        assert_eq!(
            vec!["NCM resynchronized after Invalid NTB16 short-packet pad; skipped=1 resyncs=1".to_string()],
            diagnostics
        );
    }

    #[test]
    fn next_header_with_only_its_first_signature_byte_correct_is_dropped() {
        let aligned = aligned_frame();
        let mut malformed = build(&small_frame(), 2);
        malformed[1] = 0x55;
        let first = concat(&[&unpadded(&aligned, 1), &malformed]);
        with_chunks(vec![first, build(&aligned, 3)], 512, |ncm, _| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(Some(aligned.clone()), recv(ncm));
        });
    }

    #[test]
    fn more_than_one_pad_byte_is_skipped() {
        let aligned = aligned_frame();
        let chunk = concat(&[&build(&aligned, 1), &[0], &build(&small_frame(), 2)]);
        with_chunks(vec![chunk], 512, |ncm, _| {
            assert_eq!(Some(aligned.clone()), recv(ncm));
            assert_eq!(Some(small_frame()), recv(ncm));
        });
    }

    #[test]
    fn unexpected_padding_after_an_unaligned_block_is_skipped() {
        let chunk = concat(&[&build(&small_frame(), 1), &[0], &build(&small_frame(), 2)]);
        with_chunks(vec![chunk], 512, |ncm, _| {
            assert_eq!(Some(small_frame()), recv(ncm));
            assert_eq!(Some(small_frame()), recv(ncm));
        });
    }

    #[test]
    fn full_speed_link_accepts_the_pad_after_a_64_byte_aligned_block() {
        let frame64: Vec<u8> = (0..(484 - 448)).map(|index| (index * 7) as u8).collect();
        let block = build(&frame64, 1);
        assert_eq!(64, block.len());
        let chunk = concat(&[&block, &[0], &build(&small_frame(), 2)]);
        let diagnostics = with_chunks(vec![chunk], 64, |ncm, _| {
            assert_eq!(Some(frame64.clone()), recv(ncm));
            assert_eq!(Some(small_frame()), recv(ncm));
        });
        assert!(
            diagnostics.is_empty(),
            "A 64-byte link pad is expected, not a resync: {diagnostics:?}"
        );
    }

    #[test]
    fn a_block_cut_short_in_the_middle_of_a_stream_loses_only_that_block() {
        let second: Vec<u8> = (0..996).map(|index| (index * 17) as u8).collect();
        let damaged = build(&second, 2);
        let first = concat(&[&build(&small_frame(), 1), &damaged[..300]]);
        let following: Vec<u8> = (3..43).flat_map(|sequence| build(&small_frame(), sequence)).collect();
        let next = concat(&[&damaged[700..], &following]);
        with_chunks(vec![first, next], 512, |ncm, _| {
            assert_eq!(Some(small_frame()), recv(ncm));
            let mut received = Vec::new();
            while let Some(frame) = recv(ncm) {
                received.push(frame);
            }
            assert!(received.len() >= 20);
            assert!(
                received[received.len() - 20..]
                    .iter()
                    .all(|frame| *frame == small_frame())
            );
        });
    }

    #[test]
    fn damage_that_keeps_recurring_still_fails_the_transport() {
        let chunks: Vec<Vec<u8>> = (0..20)
            .map(|sequence| concat(&[&build(&small_frame(), sequence), &[0x55]]))
            .collect();
        with_chunks(chunks, 512, |ncm, _| {
            let mut failure = None;
            for _ in 0..40 {
                if let Err(error) = ncm.recv(50) {
                    failure = Some(error);
                    break;
                }
            }
            let message = match failure.expect("expected invalid NTB framing to fail") {
                UsbError::DeviceUnavailable(message) => message,
                other => panic!("{other:?}"),
            };
            assert!(message.contains("(repeated)"), "{message}");
            match ncm.recv(50).unwrap_err() {
                UsbError::DeviceUnavailable(again) => assert_eq!(message, again),
                other => panic!("{other:?}"),
            }
        });
    }

    #[test]
    fn a_frame_queue_past_its_bounds_fails_the_session() {
        let frames: Vec<u8> = (0..300).flat_map(|sequence| build(&small_frame(), sequence)).collect();
        with_chunks(vec![frames], 512, |ncm, _| {
            let error = ncm.recv(50).unwrap_err();
            assert!(
                matches!(&error, UsbError::DeviceUnavailable(message) if message == "NCM frame queue exceeded its bounds"),
                "{error:?}"
            );
        });
    }

    #[test]
    fn recv_and_send_after_close_fail() {
        with_chunks(Vec::new(), 512, |ncm, _| {
            ncm.close();
            ncm.close();
            assert!(matches!(ncm.recv(50), Err(UsbError::DeviceUnavailable(_))));
            assert!(matches!(
                ncm.send(&small_frame(), 50),
                Err(UsbError::DeviceUnavailable(_))
            ));
        });
    }

    #[test]
    fn recv_rejects_a_zero_timeout() {
        with_chunks(Vec::new(), 512, |ncm, _| {
            assert!(matches!(ncm.recv(0), Err(UsbError::InvalidArgument(_))));
            assert!(matches!(ncm.send(&small_frame(), 0), Err(UsbError::InvalidArgument(_))));
        });
    }

    #[test]
    fn recv_counts_received_frames_in_the_traffic_summary() {
        let mut ipv6_frame = vec![0u8; 12];
        ipv6_frame.extend_from_slice(&[0x86, 0xdd]);
        ipv6_frame.extend_from_slice(&[0u8; 40]);
        with_chunks(vec![build(&ipv6_frame, 1)], 512, |ncm, _| {
            assert_eq!(Some(ipv6_frame.clone()), recv(ncm));
            assert_eq!(
                "fromIphone=1 ipv6=1 ipv4=0 tcpConnectToAirPlay=0 tcpConnectOther=none toIphone=0",
                ncm.traffic_summary(Some(7000))
            );
        });
    }

    fn with_writes(
        results: Vec<bool>,
        check: impl FnOnce(&NcmUsbBridge),
    ) -> (Vec<u64>, Vec<String>, Arc<FakeInterface>) {
        let interface = Arc::new(FakeInterface::default());
        interface.write_results.lock().extend(results);
        let (bridge, lines) = bridge(&interface, 512);
        check(&bridge);
        bridge.close();
        let timeouts = interface.write_timeouts.lock().clone();
        let lines = lines.lock().clone();
        (timeouts, lines, interface)
    }

    #[test]
    fn frames_before_the_phone_takes_one_use_the_short_timeout_then_the_callers() {
        let (timeouts, diagnostics, _) = with_writes(vec![false, false, true, true], |ncm| {
            for _ in 0..4 {
                ncm.send(&small_frame(), 2_000).unwrap();
            }
        });
        let short = NOT_READY_WRITE_TIMEOUT_MILLIS;
        assert_eq!(vec![short, short, short, 2_000], timeouts);
        assert_eq!(
            vec!["NCM bulk-out ready after 2 dropped frames".to_string()],
            diagnostics
        );
    }

    #[test]
    fn a_short_bulk_out_write_surfaces_the_transferred_byte_count() {
        let interface = Arc::new(FakeInterface::default());
        interface.write_errors.lock().push_back(UsbError::ShortWrite {
            transferred: 12,
            total: 64,
        });
        let (ncm, lines) = bridge(&interface, 512);
        let error = ncm.send(&small_frame(), 2_000).unwrap_err();
        match error {
            UsbError::DeviceUnavailable(message) => assert_eq!("NCM write transferred 12 of 64 bytes", message),
            other => panic!("{other:?}"),
        }
        assert!(ncm.link_opened_at_nanos().is_some());
        assert_eq!(
            vec!["NCM bulk-out ready after 0 dropped frames".to_string()],
            lines.lock().clone()
        );
        ncm.close();
    }

    #[test]
    fn a_stalled_bulk_out_write_stays_a_silent_retry() {
        let interface = Arc::new(FakeInterface::default());
        interface.write_errors.lock().push_back(UsbError::Protocol(
            "USB write to endpoint 0x06 failed: stall".to_string(),
        ));
        interface.write_errors.lock().push_back(UsbError::ShortWrite {
            transferred: 0,
            total: 64,
        });
        let (ncm, _) = bridge(&interface, 512);
        ncm.send(&small_frame(), 2_000).unwrap();
        ncm.send(&small_frame(), 2_000).unwrap();
        assert_eq!(None, ncm.link_opened_at_nanos());
        ncm.send(&small_frame(), 2_000).unwrap();
        assert!(ncm.link_opened_at_nanos().is_some());
        ncm.close();
    }

    #[test]
    fn a_transient_bulk_in_error_mid_stream_recovers_through_resync() {
        let first = build(&small_frame(), 1);
        let second = build(&small_frame(), 2);
        let interface = Arc::new(FakeInterface::default());
        interface.chunks.lock().push_back(first[..10].to_vec());
        let (ncm, lines) = bridge(&interface, 512);
        assert_eq!(None, ncm.recv(5).unwrap());
        interface
            .read_errors
            .lock()
            .push_back("USB read failed: fault".to_string());
        interface.chunks.lock().push_back(second);
        assert_eq!(Some(small_frame()), recv(&ncm));
        assert_eq!(None, ncm.recv(5).unwrap());
        assert_eq!(
            vec!["NCM resynchronized after NCM read error: USB read failed: fault; skipped=10 resyncs=1".to_string()],
            lines.lock().clone()
        );
        ncm.close();
    }

    #[test]
    fn bulk_in_errors_that_keep_recurring_still_fail_the_transport() {
        let interface = Arc::new(FakeInterface::default());
        interface.failing_reads.store(true, Ordering::SeqCst);
        let (ncm, _) = bridge(&interface, 512);
        let message = match ncm.recv(500).unwrap_err() {
            UsbError::DeviceUnavailable(message) => message,
            other => panic!("{other:?}"),
        };
        assert!(message.contains("persistent bulk-in fault"), "{message}");
        assert!(message.contains("(repeated)"), "{message}");
        assert!(matches!(ncm.recv(5), Err(UsbError::DeviceUnavailable(_))));
        ncm.close();
    }

    #[test]
    fn the_link_opens_with_the_first_frame_the_phone_takes() {
        let mut opened = Vec::new();
        with_writes(vec![false, false, true], |ncm| {
            for _ in 0..3 {
                ncm.send(&small_frame(), 2_000).unwrap();
                opened.push(ncm.link_opened_at_nanos());
            }
        });
        assert_eq!(None, opened[0]);
        assert_eq!(None, opened[1]);
        assert!(opened[2].is_some());
    }

    #[test]
    fn a_timeout_after_the_pipe_was_ready_keeps_the_callers_timeout() {
        let (timeouts, _, _) = with_writes(vec![true, false, true], |ncm| {
            for _ in 0..3 {
                ncm.send(&small_frame(), 2_000).unwrap();
            }
        });
        assert_eq!(vec![NOT_READY_WRITE_TIMEOUT_MILLIS, 2_000, 2_000], timeouts);
    }

    #[test]
    fn a_shorter_caller_timeout_is_kept() {
        let (timeouts, _, _) = with_writes(vec![false], |ncm| ncm.send(&small_frame(), 5).unwrap());
        assert_eq!(vec![5], timeouts);
    }

    #[test]
    fn send_numbers_blocks_and_counts_sent_frames() {
        let (_, _, interface) = with_writes(Vec::new(), |ncm| {
            ncm.send(&small_frame(), 100).unwrap();
            ncm.send(&small_frame(), 100).unwrap();
            assert!(ncm.traffic_summary(None).ends_with("tcpConnectOther=none toIphone=2"));
        });
        let writes = interface.writes.lock();
        assert_eq!(build(&small_frame(), 0), writes[0]);
        assert_eq!(build(&small_frame(), 1), writes[1]);
    }

    #[test]
    fn send_pads_a_block_that_ends_on_a_packet_boundary() {
        let (_, _, interface) = with_writes(Vec::new(), |ncm| ncm.send(&aligned_frame(), 100).unwrap());
        let writes = interface.writes.lock();
        assert_eq!(513, writes[0].len());
        assert_eq!(0, writes[0][512]);
    }

    #[test]
    fn retry_usb_setup_returns_the_successful_attempt_and_pauses_between_attempts() {
        let mut pauses = Vec::new();
        let mut calls = 0;
        let result = retry_usb_setup(
            5,
            |millis| pauses.push(millis),
            || {
                calls += 1;
                (calls == 3).then_some("claimed")
            },
        );
        assert_eq!(Some((3, "claimed")), result);
        assert_eq!(vec![100, 100], pauses);

        let mut pauses = Vec::new();
        let result: Option<(u32, ())> = retry_usb_setup(5, |millis| pauses.push(millis), || None);
        assert_eq!(None, result);
        assert_eq!(4, pauses.len());
    }

    struct FakeDevice {
        interface: Arc<FakeInterface>,
        claim_failures: Mutex<HashMap<u8, u32>>,
        claims: Mutex<Vec<u8>>,
        control_requests: Mutex<Vec<(u8, u8, u16, u16)>>,
        string_descriptor: Vec<u8>,
    }

    impl UsbDeviceHandle for FakeDevice {
        fn info(&self) -> UsbDeviceInfo {
            UsbDeviceInfo {
                key: "fake".to_string(),
                vendor_id: 0x05ac,
                product_id: 0x12a8,
                serial: None,
                device_class: 0,
            }
        }

        fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError> {
            Ok(Vec::new())
        }

        fn active_configuration(&self) -> Result<u8, UsbError> {
            Ok(5)
        }

        fn set_configuration(&self, _value: u8) -> Result<(), UsbError> {
            Ok(())
        }

        fn control_in(
            &self,
            request_type: u8,
            request: u8,
            value: u16,
            index: u16,
            _length: usize,
            _timeout_millis: u64,
        ) -> Result<Vec<u8>, UsbError> {
            self.control_requests.lock().push((request_type, request, value, index));
            Ok(self.string_descriptor.clone())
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
            self.claims.lock().push(number);
            let mut failures = self.claim_failures.lock();
            if let Some(remaining) = failures.get_mut(&number)
                && *remaining > 0
            {
                *remaining -= 1;
                return Err(UsbError::DeviceUnavailable("claim failed".to_string()));
            }
            Ok(self.interface.clone())
        }

        fn close(&self) {}
    }

    fn string_descriptor(text: &str) -> Vec<u8> {
        let units: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut descriptor = vec![(units.len() + 2) as u8, 3];
        descriptor.extend(units);
        descriptor
    }

    fn iphone_raw_configuration() -> Vec<u8> {
        let mut raw = vec![9, 2, 0, 0, 5, 5, 0, 0x80, 250];
        raw.extend([9, 4, 0, 0, 2, 0xff, 0xfe, 0x02, 0]);
        raw.extend([9, 4, 1, 0, 1, 0x02, 0x0d, 0x00, 0]);
        raw.extend([5, 0x24, 0x00, 0x10, 0x01]);
        raw.extend([13, 0x24, 0x0f, 4, 0, 0, 0, 0, 0xdc, 0x05, 0, 0, 0]);
        raw.extend([9, 4, 2, 1, 2, 0x0a, 0x00, 0x01, 0]);
        raw
    }

    fn iphone_function() -> NcmFunction {
        NcmFunction {
            control: UsbInterfaceDesc {
                number: 1,
                alternate_setting: 0,
                class: 0x02,
                subclass: 0x0d,
                protocol: 0,
                endpoints: vec![UsbEndpointDesc {
                    address: 0x87,
                    attributes: 0x03,
                    max_packet_size: 16,
                }],
            },
            data: UsbInterfaceDesc {
                number: 2,
                alternate_setting: 1,
                class: 0x0a,
                subclass: 0,
                protocol: 1,
                endpoints: vec![endpoint(0x86, 512), endpoint(0x06, 512)],
            },
            status_in: Some(UsbEndpointDesc {
                address: 0x87,
                attributes: 0x03,
                max_packet_size: 16,
            }),
            bulk_in: endpoint(0x86, 512),
            bulk_out: endpoint(0x06, 512),
        }
    }

    fn fake_device(interface: &Arc<FakeInterface>, failures: &[(u8, u32)]) -> Arc<FakeDevice> {
        Arc::new(FakeDevice {
            interface: interface.clone(),
            claim_failures: Mutex::new(failures.iter().copied().collect()),
            claims: Mutex::new(Vec::new()),
            control_requests: Mutex::new(Vec::new()),
            string_descriptor: string_descriptor("02AABBCCDDEE"),
        })
    }

    fn iphone_configuration() -> UsbConfigurationDesc {
        UsbConfigurationDesc {
            value: 5,
            interfaces: Vec::new(),
            raw: iphone_raw_configuration(),
        }
    }

    #[test]
    fn open_claims_both_interfaces_selects_the_alternate_setting_and_reads_the_host_mac() {
        let interface = Arc::new(FakeInterface::default());
        let device = fake_device(&interface, &[(1, 2)]);
        let (diag, _) = diagnostics_sink();

        let bridge = NcmUsbBridge::open(device.clone(), &iphone_configuration(), &iphone_function(), diag).unwrap();

        assert_eq!(Some([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]), bridge.host_mac());
        assert_eq!(vec![1, 1, 1, 2], *device.claims.lock());
        assert_eq!(vec![1], *interface.alt_settings.lock());
        assert_eq!(vec![(0x80, 0x06, 0x0304, 0x0409)], *device.control_requests.lock());
        let deadline = Instant::now() + Duration::from_secs(2);
        while interface.status_polls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(interface.status_polls.load(Ordering::SeqCst) > 0);
        let started = Instant::now();
        bridge.close();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(2, interface.releases.load(Ordering::SeqCst));
    }

    #[test]
    fn open_claims_the_shared_interface_once_for_apples_alternate_setting_layout() {
        let interface = Arc::new(FakeInterface::default());
        let device = fake_device(&interface, &[]);
        let mut function = iphone_function();
        function.control.number = 2;
        function.status_in = None;
        let mut raw = vec![9, 2, 0, 0, 5, 5, 0, 0x80, 250];
        raw.extend([9, 4, 2, 0, 1, 0x02, 0x0d, 0x00, 0]);
        raw.extend([13, 0x24, 0x0f, 0, 0, 0, 0, 0, 0xdc, 0x05, 0, 0, 0]);
        let configuration = UsbConfigurationDesc {
            value: 5,
            interfaces: Vec::new(),
            raw,
        };
        let (diag, _) = diagnostics_sink();

        let bridge = NcmUsbBridge::open(device.clone(), &configuration, &function, diag).unwrap();

        assert_eq!(None, bridge.host_mac());
        assert_eq!(vec![2], *device.claims.lock());
        assert_eq!(vec![1], *interface.alt_settings.lock());
        bridge.close();
        assert_eq!(1, interface.releases.load(Ordering::SeqCst));
    }

    #[test]
    fn open_fails_and_releases_what_it_claimed_when_the_data_interface_cannot_be_claimed() {
        let interface = Arc::new(FakeInterface::default());
        let device = fake_device(&interface, &[(2, 100)]);
        let (diag, _) = diagnostics_sink();

        let error = NcmUsbBridge::open(device.clone(), &iphone_configuration(), &iphone_function(), diag)
            .err()
            .unwrap();

        assert!(
            matches!(&error, UsbError::DeviceUnavailable(message) if message == "could not claim the NCM data interface 2"),
            "{error:?}"
        );
        assert_eq!(1, interface.releases.load(Ordering::SeqCst));
        assert_eq!(
            1 + usize::try_from(USB_SETUP_ATTEMPTS).unwrap(),
            device.claims.lock().len()
        );
    }

    #[test]
    fn the_host_mac_is_parsed_from_the_cdc_ethernet_descriptor_string() {
        let interface = Arc::new(FakeInterface::default());
        let device = fake_device(&interface, &[]);
        assert_eq!(
            Some([0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee]),
            read_ncm_host_mac(&*device, &iphone_raw_configuration(), 1)
        );
        assert_eq!(None, read_ncm_host_mac(&*device, &iphone_raw_configuration(), 2));
        assert_eq!(None, ethernet_mac_string_index(&[9, 4, 1], 1));
    }

    #[test]
    fn a_malformed_host_mac_string_is_ignored() {
        let interface = Arc::new(FakeInterface::default());
        let mut device = fake_device(&interface, &[]);
        Arc::get_mut(&mut device).unwrap().string_descriptor = string_descriptor("02AABBCCDD");
        assert_eq!(None, read_ncm_host_mac(&*device, &iphone_raw_configuration(), 1));
    }
}
