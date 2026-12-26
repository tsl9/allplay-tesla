// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/platform/macos/MacPlatform.kt).

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::io;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, Sel};
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send, sel};
use objc2_foundation::{NSNumber, NSString};
use objc2_io_bluetooth::{
    BluetoothDeviceAddress, BluetoothNumericValue, BluetoothPasskey, BluetoothRFCOMMChannelID, IOBluetoothDevice,
    IOBluetoothDevicePair, IOBluetoothDevicePairDelegate, IOBluetoothHostController, IOBluetoothRFCOMMChannel,
    IOBluetoothRFCOMMChannelDelegate, IOBluetoothSDPUUID,
};
use parking_lot::{Condvar, Mutex};
use uuid::Uuid;

use super::{Bluetooth, PairedDevice, PairingObserver, PairingPrompt, RfcommLink};

type IOReturn = std::ffi::c_int;

const WORKER_START_TIMEOUT: Duration = Duration::from_secs(5);
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(180);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const SDP_TIMEOUT: Duration = Duration::from_secs(30);
const PAIRING_TIMEOUT: Duration = Duration::from_secs(60);
const READ_POLL: Duration = Duration::from_millis(100);
const DEFAULT_MTU: usize = 127;

const K_IO_RETURN_SUCCESS: IOReturn = 0;

pub(crate) fn open() -> io::Result<Arc<dyn Bluetooth>> {
    Ok(Arc::new(MacBluetooth {
        worker: Worker::start()?,
    }))
}

struct MacBluetooth {
    worker: Arc<Worker>,
}

impl Bluetooth for MacBluetooth {
    fn radio_address(&self) -> io::Result<String> {
        check_access(authorization())?;
        self.worker.call(QUERY_TIMEOUT, Command::RadioAddress)
    }

    fn paired_devices(&self) -> io::Result<Vec<PairedDevice>> {
        check_access(authorization())?;
        self.worker.call(QUERY_TIMEOUT, Command::PairedDevices)
    }

    fn connect_rfcomm(
        &self,
        address: &str,
        service: Uuid,
        on_pairing: PairingObserver,
    ) -> io::Result<Box<dyn RfcommLink>> {
        let parsed = parse_address(address)?;
        check_access(authorization())?;
        let shared = Arc::new(LinkShared::new());
        let link_shared = shared.clone();
        let id = self.worker.call(CONNECT_TIMEOUT, move |reply| Command::Connect {
            address: parsed,
            service,
            shared: link_shared,
            on_pairing,
            reply,
        })?;
        Ok(Box::new(MacRfcommLink {
            worker: self.worker.clone(),
            id,
            shared,
            closed: AtomicBool::new(false),
        }))
    }
}

struct MacRfcommLink {
    worker: Arc<Worker>,
    id: u64,
    shared: Arc<LinkShared>,
    closed: AtomicBool,
}

impl RfcommLink for MacRfcommLink {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(self.shared.read(buf))
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        if self.closed.load(Ordering::Acquire) || self.shared.is_closed() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "RFCOMM channel is closed"));
        }
        if data.is_empty() {
            return Ok(());
        }
        let id = self.id;
        let data = data.to_vec();
        self.worker
            .call(WRITE_TIMEOUT, move |reply| Command::Write { id, data, reply })
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.shared.mark_closed();
        let _ = self.worker.send(Command::Close { id: self.id });
    }
}

impl Drop for MacRfcommLink {
    fn drop(&mut self) {
        self.close();
    }
}

struct LinkShared {
    state: Mutex<LinkState>,
    readable: Condvar,
}

struct LinkState {
    buffer: VecDeque<u8>,
    closed: bool,
}

impl LinkShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(LinkState {
                buffer: VecDeque::new(),
                closed: false,
            }),
            readable: Condvar::new(),
        }
    }

    fn push(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        state.buffer.extend(data);
        self.readable.notify_all();
    }

    fn mark_closed(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        self.readable.notify_all();
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn read(&self, buf: &mut [u8]) -> usize {
        if buf.is_empty() {
            return 0;
        }
        let mut state = self.state.lock();
        loop {
            if !state.buffer.is_empty() {
                let count = buf.len().min(state.buffer.len());
                for (slot, byte) in buf.iter_mut().zip(state.buffer.drain(..count)) {
                    *slot = byte;
                }
                return count;
            }
            if state.closed {
                return 0;
            }
            self.readable.wait_for(&mut state, READ_POLL);
        }
    }
}

enum Command {
    RadioAddress(Sender<io::Result<String>>),
    PairedDevices(Sender<io::Result<Vec<PairedDevice>>>),
    Connect {
        address: [u8; 6],
        service: Uuid,
        shared: Arc<LinkShared>,
        on_pairing: PairingObserver,
        reply: Sender<io::Result<u64>>,
    },
    Write {
        id: u64,
        data: Vec<u8>,
        reply: Sender<io::Result<()>>,
    },
    Close {
        id: u64,
    },
    Shutdown,
}

struct Worker {
    commands: Sender<Command>,
    waker: Arc<RunLoopWaker>,
}

impl Worker {
    fn start() -> io::Result<Arc<Self>> {
        let (commands, inbox) = crossbeam_channel::unbounded();
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        std::thread::Builder::new()
            .name("IOBluetooth".into())
            .spawn(move || worker_main(inbox, ready_tx))?;
        let waker = match ready_rx.recv_timeout(WORKER_START_TIMEOUT) {
            Ok(waker) => waker,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "IOBluetooth worker thread did not start",
                ));
            }
        };
        Ok(Arc::new(Self { commands, waker }))
    }

    fn send(&self, command: Command) -> io::Result<()> {
        self.commands.send(command).map_err(|_| worker_gone())?;
        self.waker.wake();
        Ok(())
    }

    fn call<T>(&self, timeout: Duration, make: impl FnOnce(Sender<io::Result<T>>) -> Command) -> io::Result<T> {
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.send(make(reply))?;
        match answer.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(timeout_error(authorization(), timeout)),
            Err(RecvTimeoutError::Disconnected) => Err(worker_gone()),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        self.waker.wake();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Authorization {
    NotDetermined,
    Restricted,
    Denied,
    Allowed,
    Unknown,
}

impl Authorization {
    fn from_raw(raw: isize) -> Self {
        match raw {
            0 => Self::NotDetermined,
            1 => Self::Restricted,
            2 => Self::Denied,
            3 => Self::Allowed,
            _ => Self::Unknown,
        }
    }
}

const TCC_HINT: &str = "allow the app that runs this process in System Settings > Privacy & Security > Bluetooth";

#[link(name = "CoreBluetooth", kind = "framework")]
unsafe extern "C" {}

/// IOBluetooth enforces the same TCC grant as CoreBluetooth and, while the grant is undecided,
/// blocks its first call until the user answers the prompt, so the grant is read up front.
fn authorization() -> Authorization {
    let Some(class) = AnyClass::get(c"CBManager") else {
        return Authorization::Unknown;
    };
    // SAFETY: `+[CBManager authorization]` is a class property returning NSInteger (macOS 10.15+).
    let raw: isize = unsafe { msg_send![class, authorization] };
    Authorization::from_raw(raw)
}

fn check_access(authorization: Authorization) -> io::Result<()> {
    let state = match authorization {
        Authorization::Denied => "denied",
        Authorization::Restricted => "restricted",
        _ => return Ok(()),
    };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("macOS denies Bluetooth to this process (TCC: {state}); {TCC_HINT}"),
    ))
}

fn timeout_error(authorization: Authorization, timeout: Duration) -> io::Error {
    if authorization == Authorization::NotDetermined {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "IOBluetooth is waiting for Bluetooth permission (TCC: not determined) and did not answer within {} s; answer the macOS prompt or {TCC_HINT}",
                timeout.as_secs()
            ),
        );
    }
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("IOBluetooth did not answer within {} s", timeout.as_secs()),
    )
}

fn worker_gone() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "IOBluetooth worker thread has exited")
}

mod cf {
    use std::ffi::c_void;

    pub(super) type CFRunLoopRef = *mut c_void;
    pub(super) type CFRunLoopSourceRef = *mut c_void;
    pub(super) type CFStringRef = *const c_void;

    #[repr(C)]
    pub(super) struct CFRunLoopSourceContext {
        pub version: isize,
        pub info: *mut c_void,
        pub retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        pub release: Option<unsafe extern "C" fn(*const c_void)>,
        pub copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        pub equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
        pub hash: Option<unsafe extern "C" fn(*const c_void) -> usize>,
        pub schedule: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
        pub cancel: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
        pub perform: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub(super) static kCFRunLoopDefaultMode: CFStringRef;
        pub(super) fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        pub(super) fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: u8) -> i32;
        pub(super) fn CFRunLoopSourceCreate(
            allocator: *const c_void,
            order: isize,
            context: *mut CFRunLoopSourceContext,
        ) -> CFRunLoopSourceRef;
        pub(super) fn CFRunLoopAddSource(run_loop: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        pub(super) fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
        pub(super) fn CFRunLoopSourceInvalidate(source: CFRunLoopSourceRef);
        pub(super) fn CFRunLoopWakeUp(run_loop: CFRunLoopRef);
        pub(super) fn CFRetain(object: *const c_void) -> *const c_void;
        pub(super) fn CFRelease(object: *const c_void);
    }

    pub(super) unsafe extern "C" fn perform_nothing(_info: *mut c_void) {}
}

/// Wakes the worker's run loop from other threads; the worker clears `alive` before it releases
/// its own references, so a late wake never touches a run loop that no longer runs.
struct RunLoopWaker {
    alive: Mutex<bool>,
    run_loop: cf::CFRunLoopRef,
    source: cf::CFRunLoopSourceRef,
}

// SAFETY: CFRunLoopSourceSignal and CFRunLoopWakeUp are documented as thread safe, and both
// objects are retained by this struct for its whole life.
unsafe impl Send for RunLoopWaker {}
// SAFETY: as above.
unsafe impl Sync for RunLoopWaker {}

impl RunLoopWaker {
    fn wake(&self) {
        let alive = self.alive.lock();
        if *alive {
            // SAFETY: both pointers are retained by `self` and the run loop is still running.
            unsafe {
                cf::CFRunLoopSourceSignal(self.source);
                cf::CFRunLoopWakeUp(self.run_loop);
            }
        }
    }

    fn retire(&self) {
        *self.alive.lock() = false;
    }
}

impl Drop for RunLoopWaker {
    fn drop(&mut self) {
        // SAFETY: both were retained in `install_command_source`.
        unsafe {
            cf::CFRelease(self.source);
            cf::CFRelease(self.run_loop);
        }
    }
}

fn install_command_source() -> Option<RunLoopWaker> {
    let mut context = cf::CFRunLoopSourceContext {
        version: 0,
        info: ptr::null_mut(),
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(cf::perform_nothing),
    };
    // SAFETY: plain CoreFoundation calls on this thread's run loop; the source is created with a
    // +1 count, which the waker takes over, and the run loop is retained for the waker.
    unsafe {
        let run_loop = cf::CFRunLoopGetCurrent();
        let source = cf::CFRunLoopSourceCreate(ptr::null(), 0, &mut context);
        if run_loop.is_null() || source.is_null() {
            return None;
        }
        cf::CFRunLoopAddSource(run_loop, source, cf::kCFRunLoopDefaultMode);
        cf::CFRetain(run_loop);
        Some(RunLoopWaker {
            alive: Mutex::new(true),
            run_loop,
            source,
        })
    }
}

fn run_loop_once(seconds: f64) {
    // SAFETY: runs the current thread's run loop in the default mode.
    unsafe {
        cf::CFRunLoopRunInMode(cf::kCFRunLoopDefaultMode, seconds, 1);
    }
}

struct OpenLink {
    device: Retained<IOBluetoothDevice>,
    channel: Retained<IOBluetoothRFCOMMChannel>,
    delegate: Retained<RfcommDelegate>,
    mtu: usize,
    opened_connection: bool,
}

fn worker_main(inbox: Receiver<Command>, ready: Sender<Arc<RunLoopWaker>>) {
    let Some(waker) = install_command_source() else {
        tracing::error!("IOBluetooth worker could not create its run loop source");
        return;
    };
    let waker = Arc::new(waker);
    if ready.send(waker.clone()).is_err() {
        waker.retire();
        return;
    }
    drop(ready);
    let mut links: HashMap<u64, OpenLink> = HashMap::new();
    let mut next_id: u64 = 1;
    'run: loop {
        loop {
            let command = match inbox.try_recv() {
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => break 'run,
                Ok(command) => command,
                Err(TryRecvError::Empty) => break,
            };
            autoreleasepool(|_| handle(command, &mut links, &mut next_id));
        }
        autoreleasepool(|_| run_loop_once(1.0));
    }
    waker.retire();
    for (_, link) in links.drain() {
        autoreleasepool(|_| close_link(link));
    }
    // SAFETY: the source belongs to this thread's run loop; the waker keeps its own reference.
    unsafe { cf::CFRunLoopSourceInvalidate(waker.source) };
}

fn handle(command: Command, links: &mut HashMap<u64, OpenLink>, next_id: &mut u64) {
    match command {
        Command::RadioAddress(reply) => {
            let _ = reply.send(radio_address());
        }
        Command::PairedDevices(reply) => {
            let _ = reply.send(paired_devices());
        }
        Command::Connect {
            address,
            service,
            shared,
            on_pairing,
            reply,
        } => {
            let result = connect(address, service, shared, on_pairing).map(|link| {
                let id = *next_id;
                *next_id = next_id.wrapping_add(1);
                links.insert(id, link);
                id
            });
            if let Err(crossbeam_channel::SendError(Ok(id))) = reply.send(result)
                && let Some(link) = links.remove(&id)
            {
                close_link(link);
            }
        }
        Command::Write { id, data, reply } => {
            let result = match links.get(&id) {
                Some(link) => write_chunks(link, &data),
                None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "RFCOMM channel is closed")),
            };
            let _ = reply.send(result);
        }
        Command::Close { id } => {
            if let Some(link) = links.remove(&id) {
                close_link(link);
            }
        }
        Command::Shutdown => {}
    }
}

fn radio_address() -> io::Result<String> {
    // SAFETY: IOBluetooth class method, called on the worker thread.
    let controller = unsafe { IOBluetoothHostController::defaultController() }
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no Bluetooth controller"))?;
    // SAFETY: plain getter on a live controller.
    let address = unsafe { controller.addressAsString() }.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the Bluetooth controller hid its address (Bluetooth access denied in System Settings > Privacy & Security > Bluetooth?)",
        )
    })?;
    let parsed = parse_address(&address.to_string())?;
    Ok(format_address(&parsed))
}

fn paired_devices() -> io::Result<Vec<PairedDevice>> {
    // SAFETY: IOBluetooth class method, called on the worker thread.
    let Some(devices) = (unsafe { IOBluetoothDevice::pairedDevices() }) else {
        return Ok(Vec::new());
    };
    Ok(devices
        .iter()
        .filter_map(|object| object.downcast::<IOBluetoothDevice>().ok())
        .filter_map(|device| describe(&device))
        .collect())
}

fn describe(device: &IOBluetoothDevice) -> Option<PairedDevice> {
    let address = device_address(device)?;
    // SAFETY: `name` may return nil, which the Option return type covers.
    let name: Option<Retained<NSString>> = unsafe { msg_send![device, name] };
    Some(PairedDevice {
        name: name.map(|name| name.to_string()).unwrap_or_default(),
        address: format_address(&address),
        // SAFETY: plain getters on a live device.
        class_of_device: unsafe { device.classOfDevice() },
        connected: unsafe { device.isConnected() },
    })
}

fn device_address(device: &IOBluetoothDevice) -> Option<[u8; 6]> {
    // SAFETY: the pointer refers to the device's own storage and is read before the device can go.
    let raw = unsafe { device.getAddress() };
    if let Some(raw) = NonNull::new(raw.cast_mut()) {
        // SAFETY: non-null pointer to a BluetoothDeviceAddress owned by the device.
        return Some(unsafe { raw.as_ref() }.data);
    }
    // SAFETY: `addressString` may return nil, which the Option return type covers.
    let text: Option<Retained<NSString>> = unsafe { msg_send![device, addressString] };
    parse_address(&text?.to_string()).ok()
}

fn connect(
    address: [u8; 6],
    service: Uuid,
    shared: Arc<LinkShared>,
    on_pairing: PairingObserver,
) -> io::Result<OpenLink> {
    let label = format_address(&address);
    let raw = BluetoothDeviceAddress { data: address };
    // SAFETY: `raw` lives across the call.
    let device = unsafe { IOBluetoothDevice::deviceWithAddress(&raw) }
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no Bluetooth device {label}")))?;
    let delegate = RfcommDelegate::new(shared.clone());
    let opened_connection = Cell::new(false);

    // SAFETY: plain getter on a live device.
    let listed_through_icloud = unsafe { device.classOfDevice() } == 0;
    let result = open_paired(
        listed_through_icloud,
        || {
            ensure_baseband(&device, &label, &opened_connection)
                .and_then(|()| open_channel(&device, &label, service, &delegate, &opened_connection))
        },
        || pair(&device, &label, &on_pairing),
    );
    let opened_connection = opened_connection.get();
    match result {
        Ok((channel, mtu)) => Ok(OpenLink {
            device,
            channel,
            delegate,
            mtu,
            opened_connection,
        }),
        Err(error) => {
            shared.mark_closed();
            if opened_connection {
                // SAFETY: synchronous IOBluetooth call on the worker thread.
                unsafe { device.closeConnection() };
            }
            Err(error)
        }
    }
}

fn ensure_baseband(device: &IOBluetoothDevice, label: &str, opened: &Cell<bool>) -> io::Result<()> {
    // SAFETY: plain getter on a live device.
    if unsafe { device.isConnected() } {
        return Ok(());
    }
    tracing::info!("opening the baseband connection to {label}");
    // SAFETY: synchronous IOBluetooth call on the worker thread.
    let status = unsafe { device.openConnection() };
    if status != K_IO_RETURN_SUCCESS {
        return Err(status_error(
            status,
            &format!("baseband connection to {label}"),
            io::ErrorKind::ConnectionRefused,
        ));
    }
    opened.set(true);
    Ok(())
}

fn open_channel(
    device: &IOBluetoothDevice,
    label: &str,
    service: Uuid,
    delegate: &RfcommDelegate,
    opened_connection: &Cell<bool>,
) -> io::Result<(Retained<IOBluetoothRFCOMMChannel>, usize)> {
    let bytes = service.as_bytes();
    // SAFETY: `bytes` points at 16 readable bytes.
    let uuid = unsafe { IOBluetoothSDPUUID::uuidWithBytes_length(bytes.as_ptr().cast(), 16) }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("invalid service UUID {service}")))?;
    let cached = service_channel(device, label, service, &uuid).ok();
    if let Some(channel_id) = cached {
        tracing::info!("the cached SDP records of {label} put {service} on RFCOMM channel {channel_id}");
    }
    open_service_channel(
        cached,
        |channel_id| open_rfcomm(device, label, channel_id, delegate),
        || {
            query_sdp_on_link(
                label,
                || ensure_baseband(device, label, opened_connection),
                || query_sdp(device, label, delegate),
            )?;
            service_channel(device, label, service, &uuid)
        },
    )
}

fn open_service_channel<T>(
    cached: Option<BluetoothRFCOMMChannelID>,
    mut open: impl FnMut(BluetoothRFCOMMChannelID) -> io::Result<T>,
    query: impl FnOnce() -> io::Result<BluetoothRFCOMMChannelID>,
) -> io::Result<T> {
    let Some(cached) = cached else {
        return open(query()?);
    };
    let stale = match open(cached) {
        Ok(opened) => return Ok(opened),
        Err(error) => error,
    };
    tracing::warn!("the cached RFCOMM channel {cached} did not open: {stale}; querying SDP again");
    match query() {
        Ok(fresh) if fresh != cached => open(fresh),
        Ok(_) => Err(stale),
        Err(error) => {
            tracing::warn!("{error}");
            Err(stale)
        }
    }
}

/// The iPhone serves iAP2 only over an encrypted link, so a channel opened without a Bluetooth Classic link key
/// makes bluetoothd start Secure Simple Pairing that nothing in this process answers, and IOBluetooth gives up on the
/// channel with a general error. A device macOS only knows through iCloud (class of device 0) has no link key yet.
fn open_paired<T>(
    listed_through_icloud: bool,
    mut open: impl FnMut() -> io::Result<T>,
    pair: impl FnOnce() -> io::Result<()>,
) -> io::Result<T> {
    if listed_through_icloud {
        tracing::warn!("macOS knows this iPhone only through iCloud, which gives no Bluetooth link key; pairing it");
        pair().map_err(unpaired_error)?;
        return open();
    }
    match open() {
        Err(refused) if status_of(&refused) == Some(K_IO_RETURN_ERROR) => {
            tracing::warn!("{refused}; pairing in case the Mac has no link key for the iPhone");
            pair().map_err(unpaired_error)?;
            open()
        }
        result => result,
    }
}

fn unpaired_error(pair_error: io::Error) -> io::Error {
    io::Error::new(
        pair_error.kind(),
        format!(
            "the Mac has no Bluetooth pairing with the iPhone, and pairing failed: {pair_error}; \
             tap Pair on the iPhone if it asks (keep it unlocked with Settings > Bluetooth open) and start again"
        ),
    )
}

fn pair(device: &IOBluetoothDevice, label: &str, on_pairing: &PairingObserver) -> io::Result<()> {
    on_pairing(PairingPrompt::Unlock);
    let delegate = PairingDelegate::new(label.to_string());
    // Started on the main thread like the SDP query, whose answer IOBluetooth delivers on the main run loop.
    // SAFETY: the delegate implements startPairing:, and performSelectorOnMainThread retains it and the device until
    // it has run.
    unsafe {
        let _: () = msg_send![
            &*delegate,
            performSelectorOnMainThread: sel!(startPairing:),
            withObject: device,
            waitUntilDone: false
        ];
    }
    let Some(status) = wait_for_pairing(&delegate, on_pairing, PAIRING_TIMEOUT) else {
        // SAFETY: stopPairing: detaches the delegate before the pairing can report again, and
        // performSelectorOnMainThread keeps the delegate alive until then.
        unsafe {
            let _: () = msg_send![
                &*delegate,
                performSelectorOnMainThread: sel!(stopPairing:),
                withObject: Option::<&AnyObject>::None,
                waitUntilDone: false
            ];
        }
        return Err(pairing_timeout(
            label,
            delegate.ivars().asked_iphone.load(Ordering::Acquire),
            PAIRING_TIMEOUT,
        ));
    };
    if status != K_IO_RETURN_SUCCESS {
        return Err(status_error(
            status,
            &format!("pairing with {label}"),
            io::ErrorKind::ConnectionRefused,
        ));
    }
    tracing::info!("paired with {label}");
    Ok(())
}

fn pairing_timeout(label: &str, asked_iphone: bool, timeout: Duration) -> io::Error {
    let seconds = timeout.as_secs();
    let text = if asked_iphone {
        format!("pairing with {label} was not confirmed on the iPhone within {seconds} s")
    } else {
        format!("pairing with {label} never started: macOS sent the iPhone no confirmation request within {seconds} s")
    };
    io::Error::new(io::ErrorKind::TimedOut, text)
}

/// IOBluetoothDevicePair pairs over LE whenever the device carries a CBPeripheral, which
/// IOBluetoothDevice.pairedDevices attaches to every iPhone it lists through iCloud. That LE connect never
/// completes and has no timeout, and iAP2 needs the Bluetooth Classic link key anyway.
fn pair_over_classic(device: &AnyObject) -> bool {
    // SAFETY: respondsToSelector: is NSObject's, and the private getter returns a CBPeripheral or nil.
    let had_peripheral = unsafe {
        let settable: bool = msg_send![device, respondsToSelector: sel!(setPeripheral:)];
        let readable: bool = msg_send![device, respondsToSelector: sel!(peripheral)];
        if !settable || !readable {
            return false;
        }
        let peripheral: Option<Retained<AnyObject>> = msg_send![device, peripheral];
        peripheral.is_some()
    };
    if had_peripheral {
        // SAFETY: the private setter takes a nullable CBPeripheral.
        let _: () = unsafe { msg_send![device, setPeripheral: Option::<&AnyObject>::None] };
    }
    had_peripheral
}

/// The delegate hears the pairing on the main thread, which runs the window, so its prompts reach `on_pairing` from
/// here instead.
fn wait_for_pairing(delegate: &PairingDelegate, on_pairing: &PairingObserver, timeout: Duration) -> Option<IOReturn> {
    let deadline = Instant::now() + timeout;
    loop {
        let prompts = std::mem::take(&mut *delegate.ivars().prompts.lock());
        for prompt in prompts {
            on_pairing(prompt);
        }
        if let Some(status) = *delegate.ivars().outcome.lock() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        run_loop_once(0.1);
    }
}

fn service_channel(
    device: &IOBluetoothDevice,
    label: &str,
    service: Uuid,
    uuid: &IOBluetoothSDPUUID,
) -> io::Result<BluetoothRFCOMMChannelID> {
    // SAFETY: lookup in the SDP records stored on the device.
    let Some(record) = (unsafe { device.getServiceRecordForUUID(Some(uuid)) }) else {
        // SAFETY: plain getter on a live device.
        let count = unsafe { device.services() }.map_or(0, |services| services.count());
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("service {service} not found on {label} ({count} SDP records)"),
        ));
    };
    let mut channel_id: BluetoothRFCOMMChannelID = 0;
    // SAFETY: `channel_id` is a valid out pointer for the call.
    let status = unsafe { record.getRFCOMMChannelID(&mut channel_id) };
    if status != K_IO_RETURN_SUCCESS {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "service {service} on {label} has no RFCOMM channel ({})",
                describe_status(status)
            ),
        ));
    }
    Ok(channel_id)
}

enum SdpOutcome {
    Finished(io::Result<()>),
    LinkDropped,
}

const SDP_ATTEMPTS: usize = 2;

/// IOBluetooth never answers performSDPQuery: on a device without a baseband link, and a refused RFCOMM
/// channel often takes the link down with it, so the link is brought back before each query.
fn query_sdp_on_link(
    label: &str,
    mut ensure_link: impl FnMut() -> io::Result<()>,
    mut query: impl FnMut() -> SdpOutcome,
) -> io::Result<()> {
    for _ in 0..SDP_ATTEMPTS {
        ensure_link()?;
        match query() {
            SdpOutcome::Finished(result) => return result,
            SdpOutcome::LinkDropped => {
                tracing::warn!("the baseband connection to {label} dropped during the SDP query");
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::ConnectionAborted,
        format!("the baseband connection to {label} kept dropping during the SDP query"),
    ))
}

fn query_sdp(device: &IOBluetoothDevice, label: &str, delegate: &RfcommDelegate) -> SdpOutcome {
    tracing::info!("querying the SDP records of {label}");
    delegate.ivars().sdp_status.lock().take();
    // IOBluetooth answers sdpQueryComplete:status: on the main run loop whichever thread asked, so the query
    // starts there too; the window's event loop is what turns that run loop.
    // SAFETY: the delegate implements startSdpQuery:, and performSelectorOnMainThread retains it and the
    // device until it has run.
    unsafe {
        let _: () = msg_send![
            delegate,
            performSelectorOnMainThread: sel!(startSdpQuery:),
            withObject: device,
            waitUntilDone: false
        ];
    }
    let deadline = Instant::now() + SDP_TIMEOUT;
    let status = loop {
        if let Some(status) = *delegate.ivars().sdp_status.lock() {
            break status;
        }
        // SAFETY: plain getter on a live device.
        let dropped = !unsafe { device.isConnected() };
        if dropped || Instant::now() >= deadline {
            // IOBluetooth may still call sdpQueryComplete:status: after this, so the delegate must outlive it.
            std::mem::forget(delegate.retain());
            if dropped {
                return SdpOutcome::LinkDropped;
            }
            return SdpOutcome::Finished(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "SDP query on {label} did not finish in {} s (its answer arrives on the main run loop)",
                    SDP_TIMEOUT.as_secs()
                ),
            )));
        }
        run_loop_once(0.1);
    };
    if status != K_IO_RETURN_SUCCESS {
        return SdpOutcome::Finished(Err(status_error(
            status,
            &format!("SDP query on {label}"),
            io::ErrorKind::ConnectionRefused,
        )));
    }
    SdpOutcome::Finished(Ok(()))
}

fn open_rfcomm(
    device: &IOBluetoothDevice,
    label: &str,
    channel_id: BluetoothRFCOMMChannelID,
    delegate: &RfcommDelegate,
) -> io::Result<(Retained<IOBluetoothRFCOMMChannel>, usize)> {
    tracing::info!("opening RFCOMM channel {channel_id} on {label}");
    let mut channel: Option<Retained<IOBluetoothRFCOMMChannel>> = None;
    // SAFETY: `channel` is a valid out slot and the delegate stays alive while the channel is
    // open; it is detached before it is released in `close_link`.
    let status = unsafe {
        device.openRFCOMMChannelSync_withChannelID_delegate(Some(&mut channel), channel_id, Some(delegate.as_any()))
    };
    if status != K_IO_RETURN_SUCCESS {
        if let Some(channel) = &channel {
            detach_and_close(channel);
        }
        return Err(status_error(
            status,
            &format!("RFCOMM channel {channel_id} on {label}"),
            io::ErrorKind::ConnectionRefused,
        ));
    }
    let channel = channel.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("RFCOMM channel {channel_id} on {label}: IOBluetooth returned no channel"),
        )
    })?;
    // SAFETY: plain getter on a live channel.
    let mtu = usize::from(unsafe { channel.getMTU() });
    let mtu = if mtu == 0 { DEFAULT_MTU } else { mtu };
    tracing::info!("RFCOMM channel {channel_id} on {label} is open, MTU {mtu}");
    Ok((channel, mtu))
}

fn write_chunks(link: &OpenLink, data: &[u8]) -> io::Result<()> {
    let mut chunk = Vec::with_capacity(link.mtu.min(data.len()));
    for range in chunk_ranges(data.len(), link.mtu) {
        if link.delegate.ivars().shared.is_closed() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "RFCOMM channel is closed"));
        }
        chunk.clear();
        chunk.extend_from_slice(data.get(range).unwrap_or_default());
        let length = u16::try_from(chunk.len()).unwrap_or(u16::MAX);
        // SAFETY: `chunk` holds `length` bytes and writeSync does not keep the pointer.
        let status = unsafe { link.channel.writeSync_length(chunk.as_mut_ptr().cast(), length) };
        if status != K_IO_RETURN_SUCCESS {
            return Err(status_error(status, "RFCOMM write", io::ErrorKind::BrokenPipe));
        }
    }
    Ok(())
}

fn chunk_ranges(length: usize, mtu: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    let step = mtu.clamp(1, usize::from(u16::MAX));
    (0..length)
        .step_by(step)
        .map(move |start| start..length.min(start.saturating_add(step)))
}

fn detach_and_close(channel: &IOBluetoothRFCOMMChannel) {
    // SAFETY: IOBluetooth calls on the worker thread; detaching first keeps a late callback from
    // reaching a released delegate.
    unsafe {
        channel.setDelegate(None);
        channel.closeChannel();
    }
}

fn close_link(link: OpenLink) {
    detach_and_close(&link.channel);
    link.delegate.ivars().shared.mark_closed();
    if link.opened_connection {
        // SAFETY: synchronous IOBluetooth call on the worker thread.
        unsafe { link.device.closeConnection() };
    }
}

struct DelegateIvars {
    shared: Arc<LinkShared>,
    sdp_status: Mutex<Option<IOReturn>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and RfcommDelegate does not implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "CarsRfcommDelegate"]
    #[ivars = DelegateIvars]
    struct RfcommDelegate;

    unsafe impl NSObjectProtocol for RfcommDelegate {}

    unsafe impl IOBluetoothRFCOMMChannelDelegate for RfcommDelegate {
        #[unsafe(method(rfcommChannelData:data:length:))]
        fn rfcomm_channel_data(
            &self,
            _channel: Option<&IOBluetoothRFCOMMChannel>,
            data: *mut c_void,
            length: usize,
        ) {
            if data.is_null() || length == 0 {
                return;
            }
            // SAFETY: IOBluetooth passes `length` readable bytes valid for this callback.
            let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) };
            self.ivars().shared.push(bytes);
        }

        #[unsafe(method(rfcommChannelClosed:))]
        fn rfcomm_channel_closed(&self, _channel: Option<&IOBluetoothRFCOMMChannel>) {
            tracing::info!("RFCOMM channel closed by the peer or the system");
            self.ivars().shared.mark_closed();
        }
    }

    impl RfcommDelegate {
        #[unsafe(method(startSdpQuery:))]
        fn start_sdp_query(&self, device: &IOBluetoothDevice) {
            // SAFETY: the delegate implements sdpQueryComplete:status:, and the worker keeps it alive until
            // that has run or leaks it on a timeout.
            let status = unsafe { device.performSDPQuery(Some(self.as_any())) };
            if status != K_IO_RETURN_SUCCESS {
                *self.ivars().sdp_status.lock() = Some(status);
            }
        }

        #[unsafe(method(sdpQueryComplete:status:))]
        fn sdp_query_complete(&self, _device: Option<&IOBluetoothDevice>, status: IOReturn) {
            *self.ivars().sdp_status.lock() = Some(status);
        }
    }
);

impl RfcommDelegate {
    fn new(shared: Arc<LinkShared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            shared,
            sdp_status: Mutex::new(None),
        });
        // SAFETY: NSObject's init on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }

    fn as_any(&self) -> &AnyObject {
        let object: &NSObject = self;
        object
    }
}

struct PairingIvars {
    label: String,
    pairing: Mutex<Option<Retained<IOBluetoothDevicePair>>>,
    outcome: Mutex<Option<IOReturn>>,
    asked_iphone: AtomicBool,
    prompts: Mutex<Vec<PairingPrompt>>,
    coordinator: Option<Retained<AnyObject>>,
}

/// CBPairingAgent's numeric comparison type, which IOBluetoothDevicePair answers with userConfirmationRequest.
const CB_PAIRING_TYPE_NUMERIC_COMPARISON: isize = 4;

/// IOBluetooth's own CoreBluetooth bridge, through which IOBluetoothDevicePair's pairings run since macOS 12.
fn core_bluetooth_coordinator() -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"IOBluetoothCoreBluetoothCoordinator")?;
    // SAFETY: respondsToSelector: is NSObject's, and sharedInstance returns the process-wide coordinator or nil.
    unsafe {
        let shared: bool = msg_send![class, respondsToSelector: sel!(sharedInstance)];
        if !shared {
            return None;
        }
        msg_send![class, sharedInstance]
    }
}

fn responds(object: &AnyObject, selector: Sel) -> bool {
    // SAFETY: respondsToSelector: is NSObject's.
    unsafe { msg_send![object, respondsToSelector: selector] }
}

/// Since macOS 12 IOBluetoothDevicePair's replyUserConfirmation: is a no-op ("Should be done at CB Layer"), so
/// without this the Mac never answers the iPhone's numeric comparison and its controller drops the pairing with an
/// LMP response timeout. The CoreBluetooth answer has to carry the code: bluetoothd refuses to accept a numeric
/// comparison without kCBMsgArgPairingPasskey.
fn confirm_numeric_comparison(
    coordinator: Option<&AnyObject>,
    pairing: &AnyObject,
    numeric_value: BluetoothNumericValue,
) -> Result<(), &'static str> {
    if responds(pairing, sel!(replyUserConfirmation:)) {
        // SAFETY: IOBluetoothDevicePair's reply, which takes a BOOL.
        let _: () = unsafe { msg_send![pairing, replyUserConfirmation: true] };
    }
    let coordinator = coordinator.ok_or("this macOS has no IOBluetoothCoreBluetoothCoordinator")?;
    if !responds(coordinator, sel!(pairPeer:forType:withKey:)) || !responds(pairing, sel!(device)) {
        return Err("this macOS's IOBluetooth has no CoreBluetooth pairing reply");
    }
    // SAFETY: IOBluetoothDevicePair's device getter returns the IOBluetoothDevice it pairs, or nil.
    let device: Option<Retained<AnyObject>> = unsafe { msg_send![pairing, device] };
    let device = device.ok_or("the pairing has no device")?;
    if !responds(&device, sel!(classicPeer)) {
        return Err("the device has no CoreBluetooth peer");
    }
    // SAFETY: IOBluetoothDevice's private getter returns its CBClassicPeer, or nil.
    let peer: Option<Retained<AnyObject>> = unsafe { msg_send![&*device, classicPeer] };
    let peer = peer.ok_or("the device has no CoreBluetooth peer")?;
    let pairing_type: isize = if responds(pairing, sel!(currentPairingType)) {
        // SAFETY: IOBluetoothDevicePair's private getter for the CBPairingAgent type it is answering.
        unsafe { msg_send![pairing, currentPairingType] }
    } else {
        CB_PAIRING_TYPE_NUMERIC_COMPARISON
    };
    let key = NSNumber::new_u32(numeric_value);
    // SAFETY: pairPeer:forType:withKey: takes a CBPeer, an NSInteger CBPairingType and a non-nil key object, and
    // answers through the coordinator's CBClassicManager pairing agent with accept set.
    let _: () = unsafe { msg_send![coordinator, pairPeer: &*peer, forType: pairing_type, withKey: &*key] };
    Ok(())
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and PairingDelegate does not implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "CarsPairingDelegate"]
    #[ivars = PairingIvars]
    struct PairingDelegate;

    unsafe impl NSObjectProtocol for PairingDelegate {}

    unsafe impl IOBluetoothDevicePairDelegate for PairingDelegate {
        #[unsafe(method(devicePairingUserConfirmationRequest:numericValue:))]
        fn device_pairing_user_confirmation_request(
            &self,
            sender: Option<&AnyObject>,
            numeric_value: BluetoothNumericValue,
        ) {
            self.ivars().asked_iphone.store(true, Ordering::Release);
            let label = &self.ivars().label;
            let coordinator = self.coordinator();
            match sender.map(|sender| confirm_numeric_comparison(coordinator.as_deref(), sender, numeric_value)) {
                Some(Ok(())) => tracing::info!("confirmed the Bluetooth pairing code {numeric_value:06} for {label}"),
                Some(Err(reason)) => {
                    tracing::warn!("could not confirm the Bluetooth pairing code {numeric_value:06} for {label}: {reason}");
                }
                None => tracing::warn!("the Bluetooth pairing code {numeric_value:06} for {label} came without a pairing"),
            }
            tracing::warn!("Bluetooth pairing with {label}: tap Pair on the iPhone if it shows the code {numeric_value:06}");
            self.ivars().prompts.lock().push(PairingPrompt::ConfirmCode(numeric_value));
        }

        #[unsafe(method(devicePairingUserPasskeyNotification:passkey:))]
        fn device_pairing_user_passkey_notification(&self, _sender: Option<&AnyObject>, passkey: BluetoothPasskey) {
            self.ivars().asked_iphone.store(true, Ordering::Release);
            tracing::warn!(
                "Bluetooth pairing with {}: type {passkey:06} on the iPhone",
                self.ivars().label
            );
            self.ivars().prompts.lock().push(PairingPrompt::EnterPasskey(passkey));
        }

        #[unsafe(method(devicePairingFinished:error:))]
        fn device_pairing_finished(&self, _sender: Option<&AnyObject>, error: IOReturn) {
            if let Some(pairing) = self.detach() {
                // The pairing is still on the stack that called this method, so its release waits for the pool.
                let _ = Retained::autorelease_ptr(pairing);
            }
            *self.ivars().outcome.lock() = Some(error);
        }
    }

    impl PairingDelegate {
        #[unsafe(method(startPairing:))]
        fn start_pairing(&self, device: &IOBluetoothDevice) {
            tracing::info!("pairing with {}", self.ivars().label);
            let device_object: &NSObject = device;
            if pair_over_classic(device_object) {
                tracing::info!(
                    "pairing {} over Bluetooth Classic instead of through its iCloud LE identity",
                    self.ivars().label
                );
            }
            // SAFETY: IOBluetooth class method on the main thread.
            let Some(pairing) = (unsafe { IOBluetoothDevicePair::pairWithDevice(Some(device)) }) else {
                *self.ivars().outcome.lock() = Some(K_IO_RETURN_NO_MEMORY);
                return;
            };
            // SAFETY: the delegate outlives the pairing: it keeps the pairing and detaches itself before releasing it.
            let status = unsafe {
                pairing.setDelegate(Some(self.as_any()));
                pairing.start()
            };
            if status == K_IO_RETURN_SUCCESS {
                *self.ivars().pairing.lock() = Some(pairing);
            } else {
                // SAFETY: as above.
                unsafe { pairing.setDelegate(None) };
                *self.ivars().outcome.lock() = Some(status);
            }
        }

        #[unsafe(method(stopPairing:))]
        fn stop_pairing(&self, _unused: Option<&AnyObject>) {
            if let Some(pairing) = self.detach() {
                // SAFETY: IOBluetooth call on the main thread, where the pairing was started.
                unsafe { pairing.stop() };
            }
        }
    }
);

impl PairingDelegate {
    fn new(label: String) -> Retained<Self> {
        Self::with_coordinator(label, None)
    }

    /// `coordinator` stands in for IOBluetooth's own, which None uses.
    fn with_coordinator(label: String, coordinator: Option<Retained<AnyObject>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(PairingIvars {
            label,
            pairing: Mutex::new(None),
            outcome: Mutex::new(None),
            asked_iphone: AtomicBool::new(false),
            prompts: Mutex::new(Vec::new()),
            coordinator,
        });
        // SAFETY: NSObject's init on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }

    fn coordinator(&self) -> Option<Retained<AnyObject>> {
        self.ivars().coordinator.clone().or_else(core_bluetooth_coordinator)
    }

    fn as_any(&self) -> &AnyObject {
        let object: &NSObject = self;
        object
    }

    fn detach(&self) -> Option<Retained<IOBluetoothDevicePair>> {
        let pairing = self.ivars().pairing.lock().take()?;
        // SAFETY: called on the main thread, where the pairing reports.
        unsafe { pairing.setDelegate(None) };
        Some(pairing)
    }
}

fn parse_address(text: &str) -> io::Result<[u8; 6]> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid Bluetooth address {text:?}, expected AA:BB:CC:DD:EE:FF"),
        )
    };
    let mut address = [0u8; 6];
    let mut parts = text.trim().split([':', '-']);
    for slot in &mut address {
        let part = parts.next().ok_or_else(invalid)?;
        if part.len() != 2 || !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        *slot = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    Ok(address)
}

fn format_address(address: &[u8; 6]) -> String {
    address
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

const K_IO_RETURN_ERROR: IOReturn = 0xE000_02BC_u32 as IOReturn;
const K_IO_RETURN_NO_MEMORY: IOReturn = 0xE000_02BD_u32 as IOReturn;
const K_IO_RETURN_NO_RESOURCES: IOReturn = 0xE000_02BE_u32 as IOReturn;
const K_IO_RETURN_BAD_ARGUMENT: IOReturn = 0xE000_02C2_u32 as IOReturn;
const K_IO_RETURN_NO_DEVICE: IOReturn = 0xE000_02C0_u32 as IOReturn;
const K_IO_RETURN_NOT_PRIVILEGED: IOReturn = 0xE000_02C1_u32 as IOReturn;
const K_IO_RETURN_BUSY: IOReturn = 0xE000_02D5_u32 as IOReturn;
const K_IO_RETURN_TIMEOUT: IOReturn = 0xE000_02D6_u32 as IOReturn;
const K_IO_RETURN_NOT_OPEN: IOReturn = 0xE000_02CD_u32 as IOReturn;
const K_IO_RETURN_UNSUPPORTED: IOReturn = 0xE000_02C7_u32 as IOReturn;
const K_IO_RETURN_ABORTED: IOReturn = 0xE000_02EB_u32 as IOReturn;
const K_IO_RETURN_NOT_PERMITTED: IOReturn = 0xE000_02E2_u32 as IOReturn;
const K_IO_RETURN_NOT_FOUND: IOReturn = 0xE000_02F0_u32 as IOReturn;
const K_IO_RETURN_NOT_READY: IOReturn = 0xE000_02D8_u32 as IOReturn;

const HCI_PAGE_TIMEOUT: IOReturn = 0x04;
const HCI_AUTHENTICATION_FAILURE: IOReturn = 0x05;
const HCI_PIN_OR_KEY_MISSING: IOReturn = 0x06;
const HCI_CONNECTION_TIMEOUT: IOReturn = 0x08;
const HCI_REJECTED_LIMITED_RESOURCES: IOReturn = 0x0D;
const HCI_REJECTED_SECURITY: IOReturn = 0x0E;
const HCI_REJECTED_BAD_ADDRESS: IOReturn = 0x0F;
const HCI_REMOTE_USER_TERMINATED: IOReturn = 0x13;
const HCI_PAIRING_NOT_ALLOWED: IOReturn = 0x18;
const HCI_LMP_RESPONSE_TIMEOUT: IOReturn = 0x22;

fn status_name(status: IOReturn) -> Option<&'static str> {
    Some(match status {
        K_IO_RETURN_ERROR => "general error",
        K_IO_RETURN_NO_MEMORY => "out of memory",
        K_IO_RETURN_NO_RESOURCES => "no resources",
        K_IO_RETURN_BAD_ARGUMENT => "bad argument",
        K_IO_RETURN_NO_DEVICE => "no such device",
        K_IO_RETURN_NOT_PRIVILEGED => "not privileged",
        K_IO_RETURN_BUSY => "device busy",
        K_IO_RETURN_TIMEOUT => "timed out",
        K_IO_RETURN_NOT_OPEN => "not open",
        K_IO_RETURN_UNSUPPORTED => "unsupported",
        K_IO_RETURN_ABORTED => "aborted",
        K_IO_RETURN_NOT_PERMITTED => "not permitted",
        K_IO_RETURN_NOT_FOUND => "not found",
        K_IO_RETURN_NOT_READY => "not ready",
        HCI_PAGE_TIMEOUT => "page timeout (device out of range or Bluetooth off on it)",
        HCI_AUTHENTICATION_FAILURE => "authentication failure (pair the device again)",
        HCI_PIN_OR_KEY_MISSING => "link key missing (pair the device again)",
        HCI_CONNECTION_TIMEOUT => "connection timeout",
        HCI_REJECTED_LIMITED_RESOURCES => "rejected by the device: limited resources",
        HCI_REJECTED_SECURITY => "rejected by the device: security",
        HCI_REJECTED_BAD_ADDRESS => "rejected by the device: unacceptable address",
        HCI_REMOTE_USER_TERMINATED => "the device ended the connection",
        HCI_PAIRING_NOT_ALLOWED => "the device does not allow pairing now",
        HCI_LMP_RESPONSE_TIMEOUT => "LMP response timeout",
        _ => return None,
    })
}

fn describe_status(status: IOReturn) -> String {
    let code = status as u32;
    match status_name(status) {
        Some(name) => format!("{name}, 0x{code:08x}"),
        None => format!("IOReturn 0x{code:08x}"),
    }
}

fn status_kind(status: IOReturn, fallback: io::ErrorKind) -> io::ErrorKind {
    match status {
        K_IO_RETURN_NOT_PERMITTED | K_IO_RETURN_NOT_PRIVILEGED => io::ErrorKind::PermissionDenied,
        K_IO_RETURN_TIMEOUT | HCI_PAGE_TIMEOUT | HCI_CONNECTION_TIMEOUT | HCI_LMP_RESPONSE_TIMEOUT => {
            io::ErrorKind::TimedOut
        }
        K_IO_RETURN_NO_DEVICE | K_IO_RETURN_NOT_FOUND => io::ErrorKind::NotFound,
        K_IO_RETURN_NOT_OPEN | HCI_REMOTE_USER_TERMINATED => io::ErrorKind::BrokenPipe,
        HCI_REJECTED_LIMITED_RESOURCES | HCI_REJECTED_SECURITY | HCI_REJECTED_BAD_ADDRESS => {
            io::ErrorKind::ConnectionRefused
        }
        _ => fallback,
    }
}

fn status_error(status: IOReturn, what: &str, fallback: io::ErrorKind) -> io::Error {
    let kind = status_kind(status, fallback);
    let hint = if kind == io::ErrorKind::PermissionDenied {
        "; macOS denied Bluetooth access to this process (TCC): allow the app that runs it in System Settings > Privacy & Security > Bluetooth"
    } else {
        ""
    };
    io::Error::new(
        kind,
        StatusError {
            status,
            message: format!("{what} failed: {}{hint}", describe_status(status)),
        },
    )
}

#[derive(Debug)]
struct StatusError {
    status: IOReturn,
    message: String,
}

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StatusError {}

fn status_of(error: &io::Error) -> Option<IOReturn> {
    error.get_ref()?.downcast_ref::<StatusError>().map(|error| error.status)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IAP2_UUID: Uuid = Uuid::from_u128(0x00000000_deca_fade_deca_deafdecacafe);

    #[test]
    fn parses_colon_and_dash_addresses() {
        let expected = [0xAA, 0xBB, 0xCC, 0x01, 0x23, 0xEF];
        assert_eq!(parse_address("AA:BB:CC:01:23:EF").unwrap(), expected);
        assert_eq!(parse_address("aa-bb-cc-01-23-ef").unwrap(), expected);
        assert_eq!(parse_address(" aa:bb:cc:01:23:ef ").unwrap(), expected);
    }

    #[test]
    fn rejects_malformed_addresses() {
        for text in [
            "",
            "AA:BB:CC:DD:EE",
            "AA:BB:CC:DD:EE:FF:00",
            "AA:BB:CC:DD:EE:GG",
            "AAA:BB:CC:DD:EE:F",
            "A:BB:CC:DD:EE:FF",
            "+A:BB:CC:DD:EE:FF",
        ] {
            let error = parse_address(text).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{text:?}");
        }
    }

    #[test]
    fn formats_addresses_upper_case_with_colons() {
        assert_eq!(
            format_address(&[0x0a, 0xbb, 0xcc, 0xdd, 0xee, 0xff]),
            "0A:BB:CC:DD:EE:FF"
        );
        let text = "01:23:45:67:89:AB";
        assert_eq!(format_address(&parse_address(text).unwrap()), text);
    }

    #[test]
    fn chunks_follow_the_mtu() {
        let ranges: Vec<_> = chunk_ranges(10, 4).collect();
        assert_eq!(ranges, vec![0..4, 4..8, 8..10]);
        assert_eq!(chunk_ranges(8, 4).collect::<Vec<_>>(), vec![0..4, 4..8]);
        assert_eq!(chunk_ranges(0, 4).count(), 0);
        assert_eq!(chunk_ranges(3, 0).collect::<Vec<_>>(), vec![0..1, 1..2, 2..3]);
        let big: Vec<_> = chunk_ranges(70_000, usize::MAX).collect();
        assert_eq!(big, vec![0..65_535, 65_535..70_000]);
    }

    #[test]
    fn link_reads_queued_bytes_in_order() {
        let shared = LinkShared::new();
        shared.push(b"hello ");
        shared.push(b"world");
        let mut buf = [0u8; 4];
        assert_eq!(shared.read(&mut buf), 4);
        assert_eq!(&buf, b"hell");
        let mut rest = [0u8; 32];
        let count = shared.read(&mut rest);
        assert_eq!(&rest[..count], b"o world");
        assert_eq!(shared.read(&mut []), 0);
    }

    #[test]
    fn link_drains_then_reports_end_after_close() {
        let shared = LinkShared::new();
        shared.push(b"tail");
        shared.mark_closed();
        shared.push(b"ignored");
        let mut buf = [0u8; 16];
        assert_eq!(shared.read(&mut buf), 4);
        assert_eq!(&buf[..4], b"tail");
        assert_eq!(shared.read(&mut buf), 0);
        assert!(shared.is_closed());
    }

    #[test]
    fn close_unblocks_a_waiting_reader() {
        let shared = Arc::new(LinkShared::new());
        let reader = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8];
                shared.read(&mut buf)
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        shared.mark_closed();
        assert_eq!(reader.join().unwrap(), 0);
    }

    #[test]
    fn data_wakes_a_waiting_reader() {
        let shared = Arc::new(LinkShared::new());
        let reader = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8];
                let count = shared.read(&mut buf);
                buf[..count].to_vec()
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        shared.push(&[1, 2, 3]);
        assert_eq!(reader.join().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn permission_statuses_map_to_permission_denied_with_a_tcc_hint() {
        for status in [K_IO_RETURN_NOT_PERMITTED, K_IO_RETURN_NOT_PRIVILEGED] {
            let error = status_error(status, "RFCOMM channel 1", io::ErrorKind::ConnectionRefused);
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("TCC"), "{error}");
        }
    }

    #[test]
    fn statuses_map_to_precise_kinds() {
        let refused = io::ErrorKind::ConnectionRefused;
        assert_eq!(status_kind(HCI_PAGE_TIMEOUT, refused), io::ErrorKind::TimedOut);
        assert_eq!(status_kind(K_IO_RETURN_TIMEOUT, refused), io::ErrorKind::TimedOut);
        assert_eq!(status_kind(K_IO_RETURN_NOT_FOUND, refused), io::ErrorKind::NotFound);
        assert_eq!(status_kind(HCI_REJECTED_SECURITY, refused), refused);
        assert_eq!(status_kind(K_IO_RETURN_ERROR, refused), refused);
        assert_eq!(
            status_kind(K_IO_RETURN_ERROR, io::ErrorKind::BrokenPipe),
            io::ErrorKind::BrokenPipe
        );
        let error = status_error(K_IO_RETURN_ERROR, "RFCOMM channel 3 on AA:BB:CC:DD:EE:FF", refused);
        assert_eq!(
            error.to_string(),
            "RFCOMM channel 3 on AA:BB:CC:DD:EE:FF failed: general error, 0xe00002bc"
        );
        assert_eq!(describe_status(0x1234), "IOReturn 0x00001234");
    }

    #[test]
    fn denied_or_restricted_bluetooth_fails_before_iobluetooth_is_called() {
        for (authorization, state) in [
            (Authorization::Denied, "TCC: denied"),
            (Authorization::Restricted, "TCC: restricted"),
        ] {
            let error = check_access(authorization).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains(state), "{error}");
        }
        for authorization in [
            Authorization::Allowed,
            Authorization::NotDetermined,
            Authorization::Unknown,
        ] {
            check_access(authorization).unwrap();
        }
    }

    #[test]
    fn a_timeout_while_permission_is_undecided_names_tcc() {
        let error = timeout_error(Authorization::NotDetermined, Duration::from_secs(30));
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("TCC: not determined"), "{error}");
        let error = timeout_error(Authorization::Allowed, Duration::from_secs(30));
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn authorization_values_follow_cbmanagerauthorization() {
        assert_eq!(Authorization::from_raw(0), Authorization::NotDetermined);
        assert_eq!(Authorization::from_raw(1), Authorization::Restricted);
        assert_eq!(Authorization::from_raw(2), Authorization::Denied);
        assert_eq!(Authorization::from_raw(3), Authorization::Allowed);
        assert_eq!(Authorization::from_raw(9), Authorization::Unknown);
        let current = authorization();
        assert_ne!(current, Authorization::Unknown, "CBManager is missing");
        println!("CBManager.authorization: {current:?}");
    }

    fn refused(channel: u8) -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionRefused, format!("channel {channel} refused"))
    }

    #[test]
    fn a_cached_channel_opens_without_an_sdp_query() {
        let mut opened = Vec::new();
        let result = open_service_channel(
            Some(1),
            |channel| {
                opened.push(channel);
                Ok(channel)
            },
            || panic!("queried SDP although the channel was cached"),
        );
        assert_eq!(result.unwrap(), 1);
        assert_eq!(opened, [1]);
    }

    #[test]
    fn without_a_cached_record_the_query_finds_the_channel() {
        let mut opened = Vec::new();
        let result = open_service_channel(
            None,
            |channel| {
                opened.push(channel);
                Ok(channel)
            },
            || Ok(3),
        );
        assert_eq!(result.unwrap(), 3);
        assert_eq!(opened, [3]);
    }

    #[test]
    fn a_stale_cached_channel_is_replaced_by_a_fresh_query() {
        let mut opened = Vec::new();
        let result = open_service_channel(
            Some(1),
            |channel| {
                opened.push(channel);
                if channel == 1 {
                    Err(refused(channel))
                } else {
                    Ok(channel)
                }
            },
            || Ok(4),
        );
        assert_eq!(result.unwrap(), 4);
        assert_eq!(opened, [1, 4]);
    }

    #[test]
    fn a_query_that_confirms_the_cached_channel_keeps_its_error() {
        let mut opened = Vec::new();
        let error = open_service_channel(
            Some(1),
            |channel| -> io::Result<u8> {
                opened.push(channel);
                Err(refused(channel))
            },
            || Ok(1),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "channel 1 refused");
        assert_eq!(opened, [1]);
    }

    #[test]
    fn a_failed_query_after_a_stale_channel_reports_the_channel_error() {
        let error = open_service_channel(
            Some(1),
            |channel| -> io::Result<u8> { Err(refused(channel)) },
            || Err(io::Error::new(io::ErrorKind::TimedOut, "SDP timed out")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn a_failed_query_without_a_cache_reports_the_query_error() {
        let error = open_service_channel(
            None,
            |_| -> io::Result<u8> { panic!("opened a channel without knowing it") },
            || Err(io::Error::new(io::ErrorKind::TimedOut, "SDP timed out")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_dropped_link_is_reopened_before_the_sdp_query() {
        let steps = std::cell::RefCell::new(Vec::new());
        let connected = Cell::new(false);
        let result = query_sdp_on_link(
            "phone",
            || {
                if !connected.get() {
                    steps.borrow_mut().push("open");
                    connected.set(true);
                }
                Ok(())
            },
            || {
                steps
                    .borrow_mut()
                    .push(if connected.get() { "query" } else { "query unlinked" });
                SdpOutcome::Finished(Ok(()))
            },
        );
        result.unwrap();
        assert_eq!(*steps.borrow(), ["open", "query"]);
    }

    #[test]
    fn a_link_that_will_not_open_is_not_queried() {
        let error =
            query_sdp_on_link("phone", || Err(refused(0)), || panic!("queried SDP without a link")).unwrap_err();
        assert_eq!(error.to_string(), "channel 0 refused");
    }

    #[test]
    fn a_link_that_drops_during_the_query_is_reopened_once() {
        let mut opens = 0;
        let mut outcomes = vec![SdpOutcome::Finished(Ok(())), SdpOutcome::LinkDropped];
        query_sdp_on_link(
            "phone",
            || {
                opens += 1;
                Ok(())
            },
            || outcomes.pop().unwrap(),
        )
        .unwrap();
        assert_eq!(opens, 2);
    }

    #[test]
    fn a_link_that_keeps_dropping_gives_up() {
        let mut queries = 0;
        let error = query_sdp_on_link(
            "phone",
            || Ok(()),
            || {
                queries += 1;
                SdpOutcome::LinkDropped
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(queries, SDP_ATTEMPTS);
    }

    #[test]
    fn the_sdp_query_error_is_returned_as_is() {
        let error = query_sdp_on_link(
            "phone",
            || Ok(()),
            || SdpOutcome::Finished(Err(io::Error::new(io::ErrorKind::TimedOut, "SDP timed out"))),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn the_delegate_answers_the_sdp_selectors() {
        let delegate = RfcommDelegate::new(Arc::new(LinkShared::new()));
        for selector in [sel!(startSdpQuery:), sel!(sdpQueryComplete:status:)] {
            // SAFETY: respondsToSelector: on a live NSObject.
            let responds: bool = unsafe { msg_send![&*delegate, respondsToSelector: selector] };
            assert!(responds, "{selector:?}");
        }
    }

    fn general_error(channel: u8) -> io::Error {
        status_error(
            K_IO_RETURN_ERROR,
            &format!("RFCOMM channel {channel} on AA:BB:CC:DD:EE:FF"),
            io::ErrorKind::ConnectionRefused,
        )
    }

    #[test]
    fn status_errors_keep_their_status() {
        assert_eq!(status_of(&general_error(1)), Some(K_IO_RETURN_ERROR));
        assert_eq!(
            status_of(&status_error(HCI_PAGE_TIMEOUT, "x", io::ErrorKind::ConnectionRefused)),
            Some(HCI_PAGE_TIMEOUT)
        );
        assert_eq!(status_of(&refused(1)), None);
        assert_eq!(status_of(&io::Error::from(io::ErrorKind::Other)), None);
    }

    #[test]
    fn a_channel_refused_for_a_missing_link_key_is_opened_again_after_pairing() {
        let steps = std::cell::RefCell::new(Vec::new());
        let result = open_paired(
            false,
            || {
                steps.borrow_mut().push("open");
                if steps.borrow().contains(&"pair") {
                    Ok(1)
                } else {
                    Err(general_error(1))
                }
            },
            || {
                steps.borrow_mut().push("pair");
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), 1);
        assert_eq!(*steps.borrow(), ["open", "pair", "open"]);
    }

    #[test]
    fn an_iphone_known_only_through_icloud_is_paired_before_its_channel_opens() {
        let steps = std::cell::RefCell::new(Vec::new());
        let result = open_paired(
            true,
            || {
                steps.borrow_mut().push("open");
                Ok(1)
            },
            || {
                steps.borrow_mut().push("pair");
                Ok(())
            },
        );
        assert_eq!(result.unwrap(), 1);
        assert_eq!(*steps.borrow(), ["pair", "open"]);
    }

    #[test]
    fn a_paired_iphone_opens_its_channel_without_pairing() {
        let result = open_paired(false, || Ok(1), || panic!("paired a device whose channel opened"));
        assert_eq!(result.unwrap(), 1);
    }

    #[test]
    fn errors_other_than_the_general_one_do_not_pair() {
        let error = open_paired(
            false,
            || -> io::Result<u8> {
                Err(status_error(
                    HCI_PAGE_TIMEOUT,
                    "RFCOMM channel 1",
                    io::ErrorKind::ConnectionRefused,
                ))
            },
            || panic!("paired after a page timeout"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_failed_pairing_says_to_confirm_it_on_the_iphone() {
        let error = open_paired(
            false,
            || -> io::Result<u8> { Err(general_error(1)) },
            || Err(io::Error::new(io::ErrorKind::TimedOut, "not confirmed")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let text = error.to_string();
        assert!(text.contains("no Bluetooth pairing with the iPhone"), "{text}");
        assert!(text.contains("not confirmed"), "{text}");
        assert!(text.contains("tap Pair on the iPhone"), "{text}");
    }

    #[test]
    fn a_failed_pairing_of_an_iphone_known_only_through_icloud_fails_without_opening_the_channel() {
        let error = open_paired(
            true,
            || -> io::Result<u8> { panic!("opened a channel the failed pairing left without a link key") },
            || Err(io::Error::new(io::ErrorKind::ConnectionRefused, "rejected")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
        assert!(error.to_string().contains("rejected"), "{error}");
    }

    #[test]
    fn a_failed_pairing_after_a_refused_channel_does_not_open_it_again() {
        let mut opens = 0;
        let error = open_paired(
            false,
            || -> io::Result<u8> {
                opens += 1;
                Err(general_error(1))
            },
            || Err(io::Error::new(io::ErrorKind::ConnectionRefused, "rejected")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("rejected"), "{error}");
        assert_eq!(opens, 1);
    }

    #[test]
    fn a_channel_refused_after_pairing_is_not_paired_again() {
        let mut pairings = 0;
        let error = open_paired(
            true,
            || -> io::Result<u8> { Err(general_error(1)) },
            || {
                pairings += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(status_of(&error), Some(K_IO_RETURN_ERROR));
        assert_eq!(pairings, 1);
    }

    fn ignore_prompts() -> PairingObserver {
        Arc::new(|_| {})
    }

    fn recorded_prompts() -> (PairingObserver, Arc<Mutex<Vec<PairingPrompt>>>) {
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let recorder = prompts.clone();
        (Arc::new(move |prompt| recorder.lock().push(prompt)), prompts)
    }

    fn heard_prompts(delegate: &PairingDelegate) -> Vec<PairingPrompt> {
        delegate.ivars().prompts.lock().clone()
    }

    struct FakePairingState {
        reply: Mutex<Option<bool>>,
        device: Option<Retained<NSObject>>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and FakeDevicePair does not implement Drop.
        #[unsafe(super(NSObject))]
        #[name = "CarsFakeDevicePair"]
        #[ivars = FakePairingState]
        struct FakeDevicePair;

        impl FakeDevicePair {
            #[unsafe(method(replyUserConfirmation:))]
            fn reply_user_confirmation(&self, reply: bool) {
                *self.ivars().reply.lock() = Some(reply);
            }

            #[unsafe(method_id(device))]
            fn device(&self) -> Option<Retained<NSObject>> {
                self.ivars().device.clone()
            }

            #[unsafe(method(currentPairingType))]
            fn current_pairing_type(&self) -> isize {
                CB_PAIRING_TYPE_NUMERIC_COMPARISON
            }
        }
    );

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and FakeClassicDevice does not implement Drop.
        #[unsafe(super(NSObject))]
        #[name = "CarsFakeClassicDevice"]
        #[ivars = Option<Retained<NSObject>>]
        struct FakeClassicDevice;

        impl FakeClassicDevice {
            #[unsafe(method_id(classicPeer))]
            fn classic_peer(&self) -> Option<Retained<NSObject>> {
                self.ivars().clone()
            }
        }
    );

    #[derive(Debug, PartialEq, Eq)]
    struct CoreBluetoothReply {
        peer: *const NSObject,
        pairing_type: isize,
        key: u32,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and FakeCoordinator does not implement Drop.
        #[unsafe(super(NSObject))]
        #[name = "CarsFakeCoreBluetoothCoordinator"]
        #[ivars = Mutex<Vec<CoreBluetoothReply>>]
        struct FakeCoordinator;

        impl FakeCoordinator {
            #[unsafe(method(pairPeer:forType:withKey:))]
            fn pair_peer(&self, peer: &NSObject, pairing_type: isize, key: &NSNumber) {
                self.ivars().lock().push(CoreBluetoothReply {
                    peer,
                    pairing_type,
                    key: key.as_u32(),
                });
            }
        }
    );

    fn fake_device_pair(peer: Option<Retained<NSObject>>) -> Retained<FakeDevicePair> {
        let device = FakeClassicDevice::alloc().set_ivars(peer);
        // SAFETY: NSObject's init on a freshly allocated instance.
        let device: Retained<FakeClassicDevice> = unsafe { msg_send![super(device), init] };
        let pairing = FakeDevicePair::alloc().set_ivars(FakePairingState {
            reply: Mutex::new(None),
            device: Some(Retained::into_super(device)),
        });
        // SAFETY: NSObject's init on a freshly allocated instance.
        unsafe { msg_send![super(pairing), init] }
    }

    fn fake_coordinator() -> Retained<FakeCoordinator> {
        let coordinator = FakeCoordinator::alloc().set_ivars(Mutex::new(Vec::new()));
        // SAFETY: NSObject's init on a freshly allocated instance.
        unsafe { msg_send![super(coordinator), init] }
    }

    fn ask_to_confirm(delegate: &PairingDelegate, pairing: &FakeDevicePair, numeric_value: u32) {
        let pairing: &NSObject = pairing;
        // SAFETY: the selector takes an object and a UInt32, as sent.
        let _: () = unsafe {
            msg_send![
                delegate,
                devicePairingUserConfirmationRequest: pairing,
                numericValue: numeric_value
            ]
        };
    }

    #[test]
    fn the_pairing_delegate_confirms_the_numeric_comparison_through_core_bluetooth() {
        let coordinator = fake_coordinator();
        let delegate = PairingDelegate::with_coordinator(
            "AA:BB:CC:DD:EE:FF".into(),
            Some(Retained::into_super(Retained::into_super(coordinator.clone()))),
        );
        let peer = NSObject::new();
        let pairing = fake_device_pair(Some(peer.clone()));
        assert!(!delegate.ivars().asked_iphone.load(Ordering::Acquire));

        ask_to_confirm(&delegate, &pairing, 123_456);

        assert_eq!(
            *coordinator.ivars().lock(),
            [CoreBluetoothReply {
                peer: Retained::as_ptr(&peer),
                pairing_type: CB_PAIRING_TYPE_NUMERIC_COMPARISON,
                key: 123_456,
            }]
        );
        assert_eq!(*pairing.ivars().reply.lock(), Some(true));
        assert!(delegate.ivars().asked_iphone.load(Ordering::Acquire));
        assert_eq!(heard_prompts(&delegate), [PairingPrompt::ConfirmCode(123_456)]);
    }

    #[test]
    fn a_numeric_comparison_without_a_core_bluetooth_peer_still_shows_the_code() {
        let coordinator = fake_coordinator();
        let delegate = PairingDelegate::with_coordinator(
            "AA:BB:CC:DD:EE:FF".into(),
            Some(Retained::into_super(Retained::into_super(coordinator.clone()))),
        );
        let pairing = fake_device_pair(None);

        ask_to_confirm(&delegate, &pairing, 42);

        assert!(coordinator.ivars().lock().is_empty());
        assert_eq!(*pairing.ivars().reply.lock(), Some(true));
        assert_eq!(heard_prompts(&delegate), [PairingPrompt::ConfirmCode(42)]);
        assert_eq!(
            confirm_numeric_comparison(None, &pairing, 42),
            Err("this macOS has no IOBluetoothCoreBluetoothCoordinator")
        );
    }

    #[test]
    fn the_pairing_delegate_shows_a_passkey_to_type_on_the_iphone() {
        let delegate = PairingDelegate::new("AA:BB:CC:DD:EE:FF".into());
        // SAFETY: the selector takes an object and a UInt32, as sent.
        let _: () = unsafe {
            msg_send![
                &*delegate,
                devicePairingUserPasskeyNotification: Option::<&AnyObject>::None,
                passkey: 7_u32
            ]
        };
        assert_eq!(heard_prompts(&delegate), [PairingPrompt::EnterPasskey(7)]);
        assert!(delegate.ivars().asked_iphone.load(Ordering::Acquire));
    }

    #[test]
    fn the_pairing_wait_passes_the_prompts_on_before_it_ends() {
        let delegate = PairingDelegate::new("AA:BB:CC:DD:EE:FF".into());
        let (on_pairing, prompts) = recorded_prompts();
        delegate
            .ivars()
            .prompts
            .lock()
            .push(PairingPrompt::ConfirmCode(892_734));
        assert_eq!(wait_for_pairing(&delegate, &on_pairing, Duration::ZERO), None);
        assert_eq!(*prompts.lock(), [PairingPrompt::ConfirmCode(892_734)]);

        delegate.ivars().prompts.lock().push(PairingPrompt::ConfirmCode(1));
        *delegate.ivars().outcome.lock() = Some(K_IO_RETURN_SUCCESS);
        assert_eq!(
            wait_for_pairing(&delegate, &on_pairing, Duration::ZERO),
            Some(K_IO_RETURN_SUCCESS)
        );
        assert_eq!(
            *prompts.lock(),
            [PairingPrompt::ConfirmCode(892_734), PairingPrompt::ConfirmCode(1)]
        );
        assert!(heard_prompts(&delegate).is_empty());
    }

    #[test]
    fn iobluetooth_answers_pairing_through_its_core_bluetooth_coordinator() {
        let coordinator =
            AnyClass::get(c"IOBluetoothCoreBluetoothCoordinator").expect("IOBluetoothCoreBluetoothCoordinator");
        assert!(coordinator.class_method(sel!(sharedInstance)).is_some());
        assert!(coordinator.instance_method(sel!(pairPeer:forType:withKey:)).is_some());
        let pairing = AnyClass::get(c"IOBluetoothDevicePair").expect("IOBluetoothDevicePair is loaded");
        assert!(pairing.instance_method(sel!(device)).is_some());
        assert!(pairing.instance_method(sel!(currentPairingType)).is_some());
        let device = AnyClass::get(c"IOBluetoothDevice").expect("IOBluetoothDevice is loaded");
        assert!(device.instance_method(sel!(classicPeer)).is_some());
    }

    #[test]
    fn a_pairing_that_never_asked_the_iphone_says_it_never_started() {
        let text = pairing_timeout("AA:BB:CC:DD:EE:FF", false, PAIRING_TIMEOUT).to_string();
        assert!(text.contains("never started"), "{text}");
        assert!(!text.contains("not confirmed"), "{text}");
        let text = pairing_timeout("AA:BB:CC:DD:EE:FF", true, PAIRING_TIMEOUT).to_string();
        assert_eq!(
            text,
            "pairing with AA:BB:CC:DD:EE:FF was not confirmed on the iPhone within 60 s"
        );
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and FakeCloudDevice does not implement Drop.
        #[unsafe(super(NSObject))]
        #[name = "CarsFakeCloudDevice"]
        #[ivars = Mutex<Option<Retained<NSObject>>>]
        struct FakeCloudDevice;

        impl FakeCloudDevice {
            #[unsafe(method_id(peripheral))]
            fn peripheral(&self) -> Option<Retained<NSObject>> {
                self.ivars().lock().clone()
            }

            #[unsafe(method(setPeripheral:))]
            fn set_peripheral(&self, peripheral: Option<&NSObject>) {
                *self.ivars().lock() = peripheral.map(|peripheral| peripheral.retain());
            }
        }
    );

    #[test]
    fn an_iphone_listed_through_icloud_is_paired_without_its_le_identity() {
        let device = FakeCloudDevice::alloc().set_ivars(Mutex::new(Some(NSObject::new())));
        // SAFETY: NSObject's init on a freshly allocated instance.
        let device: Retained<FakeCloudDevice> = unsafe { msg_send![super(device), init] };
        let object: &NSObject = &device;
        assert!(pair_over_classic(object));
        assert!(device.ivars().lock().is_none());
        assert!(!pair_over_classic(object));
        assert!(!pair_over_classic(&NSObject::new()));
    }

    #[test]
    fn iobluetooth_devices_still_carry_the_le_identity_that_pairing_drops() {
        let class = AnyClass::get(c"IOBluetoothDevice").expect("IOBluetoothDevice is loaded");
        assert!(class.instance_method(sel!(peripheral)).is_some());
        assert!(class.instance_method(sel!(setPeripheral:)).is_some());
    }

    #[test]
    fn the_pairing_delegate_reports_how_pairing_finished() {
        let delegate = PairingDelegate::new("AA:BB:CC:DD:EE:FF".into());
        let no_prompts = ignore_prompts();
        assert_eq!(wait_for_pairing(&delegate, &no_prompts, Duration::ZERO), None);
        // SAFETY: the selector takes an object and an IOReturn, as sent.
        let _: () = unsafe {
            msg_send![
                &*delegate,
                devicePairingFinished: Option::<&AnyObject>::None,
                error: HCI_AUTHENTICATION_FAILURE
            ]
        };
        assert_eq!(
            wait_for_pairing(&delegate, &no_prompts, Duration::ZERO),
            Some(HCI_AUTHENTICATION_FAILURE)
        );
        for selector in [
            sel!(startPairing:),
            sel!(stopPairing:),
            sel!(devicePairingUserConfirmationRequest:numericValue:),
            sel!(devicePairingUserPasskeyNotification:passkey:),
            sel!(devicePairingFinished:error:),
        ] {
            // SAFETY: respondsToSelector: on a live NSObject.
            let responds: bool = unsafe { msg_send![&*delegate, respondsToSelector: selector] };
            assert!(responds, "{selector:?}");
        }
    }

    #[test]
    fn iap2_uuid_bytes_are_big_endian() {
        assert_eq!(
            IAP2_UUID.as_bytes(),
            &[
                0x00, 0x00, 0x00, 0x00, 0xde, 0xca, 0xfa, 0xde, 0xde, 0xca, 0xde, 0xaf, 0xde, 0xca, 0xca, 0xfe
            ]
        );
    }

    #[test]
    fn connect_rejects_a_malformed_address_before_touching_bluetooth() {
        let bluetooth = MacBluetooth {
            worker: Worker::start().unwrap(),
        };
        let Err(error) = bluetooth.connect_rfcomm("not-an-address", IAP2_UUID, ignore_prompts()) else {
            panic!("a malformed address was accepted");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn worker_answers_and_shuts_down() {
        let worker = Worker::start().unwrap();
        let error = worker
            .call(QUERY_TIMEOUT, |reply| Command::Write {
                id: 42,
                data: vec![1],
                reply,
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        let commands = worker.commands.clone();
        drop(worker);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let (reply, answer) = crossbeam_channel::bounded(1);
            if commands.send(Command::RadioAddress(reply)).is_err() {
                return;
            }
            if answer.recv_timeout(Duration::from_millis(100)).is_err() {
                return;
            }
        }
        panic!("worker thread kept running after the last handle was dropped");
    }

    #[test]
    #[ignore = "needs the Mac's Bluetooth radio; run with --ignored --nocapture"]
    fn prints_radio_address_and_paired_devices() {
        println!("Bluetooth permission: {:?}", authorization());
        let bluetooth = open().unwrap();
        println!("radio address: {}", bluetooth.radio_address().unwrap());
        let devices = bluetooth.paired_devices().unwrap();
        println!("{} paired devices", devices.len());
        for device in devices {
            println!(
                "  {} {:?} class 0x{:06x} connected={}",
                device.address, device.name, device.class_of_device, device.connected
            );
        }
    }

    #[test]
    #[ignore = "needs a paired iPhone; set CARS_BT_IPHONE=AA:BB:CC:DD:EE:FF or name it iPhone"]
    fn connects_to_the_iphone_iap2_service() {
        let bluetooth = open().unwrap();
        let address = match std::env::var("CARS_BT_IPHONE") {
            Ok(address) => address,
            Err(_) => bluetooth
                .paired_devices()
                .unwrap()
                .into_iter()
                .find(|device| device.name.contains("iPhone"))
                .map(|device| device.address)
                .expect("no paired device named iPhone"),
        };
        println!("connecting to {address} service {IAP2_UUID}");
        let link = match bluetooth.connect_rfcomm(&address, IAP2_UUID, Arc::new(|prompt| println!("{prompt:?}"))) {
            Ok(link) => link,
            Err(error) => panic!("connect_rfcomm failed ({:?}): {error}", error.kind()),
        };
        let link: Arc<dyn RfcommLink> = Arc::from(link);
        let detect = [0xFF, 0x55, 0x02, 0x00, 0xEE, 0x10];
        link.write_all(&detect).unwrap();
        println!("sent the iAP2 detect sequence {detect:02x?}; waiting up to 10 s for a reply");
        let watchdog = {
            let link = link.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(10));
                link.close();
            })
        };
        let mut buf = [0u8; 256];
        let count = link.read(&mut buf).unwrap();
        println!("read {count} bytes: {:02x?}", &buf[..count]);
        link.close();
        link.close();
        watchdog.join().unwrap();
    }
}
