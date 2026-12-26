// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::Arc;
use std::time::{Duration, Instant};

use cars_core::net::OsNetStack;
use cars_core::{Closeable, Diag};

use crate::usbmuxd::{SystemPairRecords, UsbmuxdConnector, UsbmuxdDevice, list_devices};
use crate::{
    DeviceConnector, NoSessionRecord, SystemNcmInterface, SystemNcmLookup, UsbError, UsbmuxdAddr, WiredAttachment,
    WiredLink,
};

pub const NCM_APPEAR_TIMEOUT_MILLIS: u64 = 15_000;
pub const NCM_ATTEMPT_TIMEOUT_MILLIS: u64 = 1_000;
pub const NCM_CANCEL_POLL_MILLIS: u64 = 100;
const NCM_RETRY_DELAY_MILLIS: u64 = 250;

/// The SystemUsbmuxd strategy: the OS keeps the device; we use its usbmuxd, pair record and NCM interface.
pub fn attach_system(usbmuxd: UsbmuxdAddr, ncm: &dyn SystemNcmLookup, diag: Diag) -> Result<WiredAttachment, UsbError> {
    attach_system_device(usbmuxd, None, ncm, diag)
}

/// `attach_system` for the phone with `udid`, or the first iPhone usbmuxd lists when it is None.
pub fn attach_system_device(
    usbmuxd: UsbmuxdAddr,
    udid: Option<&str>,
    ncm: &dyn SystemNcmLookup,
    diag: Diag,
) -> Result<WiredAttachment, UsbError> {
    attach_system_within(usbmuxd, udid, ncm, NCM_APPEAR_TIMEOUT_MILLIS, diag, &|| false)
}

/// [`attach_system_device`] with its own limit on the wait for the NCM interface, giving up with
/// [`UsbError::Cancelled`] once `is_cancelled` returns true. It is polled between NCM lookups, at
/// least every [`NCM_CANCEL_POLL_MILLIS`] while idle; a lookup already under way first runs to its
/// own limit of at most [`NCM_ATTEMPT_TIMEOUT_MILLIS`], and a usbmuxd request to its socket timeout.
pub fn attach_system_within(
    usbmuxd: UsbmuxdAddr,
    udid: Option<&str>,
    ncm: &dyn SystemNcmLookup,
    ncm_timeout_millis: u64,
    diag: Diag,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<WiredAttachment, UsbError> {
    check_cancelled(is_cancelled)?;
    let device = select_device(list_devices(&usbmuxd)?, udid, &usbmuxd)?;
    diag(&format!(
        "usbmuxd {usbmuxd}: using iPhone device {} over USB",
        device.device_id
    ));
    let interface = find_ncm(ncm, &device.udid, ncm_timeout_millis, is_cancelled)?;
    diag(&format!(
        "NCM interface {} (scope {}) for usbmuxd device {}",
        interface.name, interface.scope_id, device.device_id
    ));

    check_cancelled(is_cancelled)?;
    let connector = Arc::new(UsbmuxdConnector::new(usbmuxd.clone(), device.device_id));
    let pair_records = Arc::new(SystemPairRecords::new(usbmuxd, device.udid.clone()));
    Ok(WiredAttachment {
        udid: Some(device.udid),
        connector: connector.clone(),
        pair_records,
        link: WiredLink {
            net: OsNetStack::shared(),
            host_address: interface.host_address,
            scope_id: interface.scope_id,
            host_mac: interface.host_mac,
            interface_name: Some(interface.name),
            ethernet: None,
            closer: Arc::new(SystemLinkCloser { connector }),
        },
        sessions: Arc::new(NoSessionRecord),
    })
}

fn select_device(
    devices: Vec<UsbmuxdDevice>,
    udid: Option<&str>,
    usbmuxd: &UsbmuxdAddr,
) -> Result<UsbmuxdDevice, UsbError> {
    match udid {
        Some(udid) => devices
            .into_iter()
            .find(|device| device.udid.eq_ignore_ascii_case(udid))
            .ok_or_else(|| {
                UsbError::DeviceUnavailable(format!(
                    "usbmuxd {usbmuxd} lists no USB iPhone with the configured UDID"
                ))
            }),
        None => devices
            .into_iter()
            .next()
            .ok_or_else(|| UsbError::DeviceUnavailable(format!("usbmuxd {usbmuxd} lists no USB iPhone"))),
    }
}

fn find_ncm(
    ncm: &dyn SystemNcmLookup,
    udid: &str,
    timeout_millis: u64,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<SystemNcmInterface, UsbError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_millis);
    loop {
        check_cancelled(is_cancelled)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_millis = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .clamp(1, NCM_ATTEMPT_TIMEOUT_MILLIS);
        let last = match ncm.find(udid, attempt_millis) {
            Ok(interface) => return Ok(interface),
            Err(error @ (UsbError::DeviceUnavailable(_) | UsbError::TimedOut(_))) => error,
            Err(error) => return Err(error),
        };
        if Instant::now() >= deadline {
            return Err(UsbError::TimedOut(format!(
                "the iPhone's NCM interface did not appear within {timeout_millis} ms: {last}"
            )));
        }
        let retry_at = deadline.min(Instant::now() + Duration::from_millis(NCM_RETRY_DELAY_MILLIS));
        loop {
            check_cancelled(is_cancelled)?;
            let left = retry_at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(NCM_CANCEL_POLL_MILLIS)));
        }
    }
}

fn check_cancelled(is_cancelled: &dyn Fn() -> bool) -> Result<(), UsbError> {
    if is_cancelled() {
        return Err(UsbError::Cancelled(
            "The system USB attachment was cancelled".to_string(),
        ));
    }
    Ok(())
}

struct SystemLinkCloser {
    connector: Arc<UsbmuxdConnector>,
}

impl Closeable for SystemLinkCloser {
    fn close(&self) {
        self.connector.close();
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::Ipv6Addr;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    use cars_core::no_diag;
    use cars_plist::{Dict, Value};
    use parking_lot::Mutex;

    static NEXT_SOCKET: AtomicU64 = AtomicU64::new(0);

    struct FakeUsbmuxd {
        addr: UsbmuxdAddr,
        path: PathBuf,
        thread: Option<JoinHandle<Vec<String>>>,
    }

    impl FakeUsbmuxd {
        fn listing(devices: Vec<Value>) -> Self {
            let path = std::env::temp_dir().join(format!(
                "cars-system-usbmuxd-{}-{}.sock",
                std::process::id(),
                NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).unwrap();
            let thread = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut header = [0u8; 16];
                socket.read_exact(&mut header).unwrap();
                let word = |index: usize| u32::from_le_bytes(header[index * 4..index * 4 + 4].try_into().unwrap());
                let mut body = vec![0u8; word(0) as usize - 16];
                socket.read_exact(&mut body).unwrap();
                let request = String::from_utf8(body).unwrap();

                let mut answer = Dict::new();
                answer.insert("DeviceList".into(), Value::Array(devices));
                let plist = cars_plist::bplist::encode(&Value::Dict(answer)).unwrap();
                let mut frame = Vec::new();
                frame.extend_from_slice(&(16 + plist.len() as u32).to_le_bytes());
                frame.extend_from_slice(&1u32.to_le_bytes());
                frame.extend_from_slice(&8u32.to_le_bytes());
                frame.extend_from_slice(&word(3).to_le_bytes());
                frame.extend_from_slice(&plist);
                socket.write_all(&frame).unwrap();
                vec![request]
            });
            Self {
                addr: UsbmuxdAddr::UnixSocket(path.clone()),
                path,
                thread: Some(thread),
            }
        }

        fn requests(mut self) -> Vec<String> {
            self.thread.take().unwrap().join().unwrap()
        }
    }

    impl Drop for FakeUsbmuxd {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn device_entry(device_id: i64, udid: &str, connection_type: &str) -> Value {
        let properties: Dict = [
            ("ConnectionType", Value::String(connection_type.into())),
            ("DeviceID", Value::Int(device_id)),
            ("ProductID", Value::Int(0x12a8)),
            ("SerialNumber", Value::String(udid.into())),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        let entry: Dict = [
            ("DeviceID", Value::Int(device_id)),
            ("MessageType", Value::String("Attached".into())),
            ("Properties", Value::Dict(properties)),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        Value::Dict(entry)
    }

    fn interface() -> SystemNcmInterface {
        SystemNcmInterface {
            name: "en9".into(),
            scope_id: 23,
            host_address: "fe80::1c2d:3e4f:5a6b:7c8d".parse::<Ipv6Addr>().unwrap(),
            host_mac: [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
        }
    }

    struct FakeNcm {
        appears_after: usize,
        calls: AtomicUsize,
        udids: Mutex<Vec<String>>,
        failure: fn() -> UsbError,
    }

    impl FakeNcm {
        fn after(appears_after: usize) -> Self {
            Self {
                appears_after,
                calls: AtomicUsize::new(0),
                udids: Mutex::new(Vec::new()),
                failure: || UsbError::DeviceUnavailable("no NCM interface yet".into()),
            }
        }

        fn never(failure: fn() -> UsbError) -> Self {
            Self {
                appears_after: usize::MAX,
                failure,
                ..Self::after(0)
            }
        }
    }

    impl SystemNcmLookup for FakeNcm {
        fn find(&self, udid: &str, timeout_millis: u64) -> Result<SystemNcmInterface, UsbError> {
            assert!((1..=NCM_ATTEMPT_TIMEOUT_MILLIS).contains(&timeout_millis));
            self.udids.lock().push(udid.to_owned());
            if self.calls.fetch_add(1, Ordering::SeqCst) >= self.appears_after {
                Ok(interface())
            } else {
                Err((self.failure)())
            }
        }
    }

    #[test]
    fn attaches_to_the_first_usb_iphone_and_its_ncm_interface() {
        let usbmuxd = FakeUsbmuxd::listing(vec![
            device_entry(3, "00008110-NETWORK", "Network"),
            device_entry(7, "00008110-FIRST", "USB"),
            device_entry(9, "00008110-SECOND", "USB"),
        ]);
        let ncm = FakeNcm::after(2);
        let messages = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = messages.clone();
        let diag: Diag = Arc::new(move |message: &str| sink.lock().push(message.to_owned()));

        let attachment =
            attach_system_within(usbmuxd.addr.clone(), None, &ncm, 5_000, diag.clone(), &|| false).unwrap();

        assert_eq!(attachment.udid.as_deref(), Some("00008110-FIRST"));
        let link = &attachment.link;
        let expected = interface();
        assert_eq!(link.interface_name.as_deref(), Some("en9"));
        assert_eq!(link.scope_id, expected.scope_id);
        assert_eq!(link.host_address, expected.host_address);
        assert_eq!(link.host_mac, expected.host_mac);
        assert!(link.ethernet.is_none());
        assert!(!attachment.pair_records.can_pair());
        assert!(matches!(attachment.pair_records.clear(), Err(UsbError::Unsupported(_))));
        assert_eq!(ncm.calls.load(Ordering::SeqCst), 3);
        assert!(ncm.udids.lock().iter().all(|udid| udid == "00008110-FIRST"));
        assert!(messages.lock().iter().any(|message| message.contains("device 7")));

        let requests = usbmuxd.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("<string>ListDevices</string>"));

        link.closer.close();
        assert!(matches!(
            attachment.connector.connect(62078, 100),
            Err(UsbError::DeviceUnavailable(_))
        ));
    }

    #[test]
    fn attaches_to_the_configured_udid() {
        let usbmuxd = FakeUsbmuxd::listing(vec![
            device_entry(7, "00008110-FIRST", "USB"),
            device_entry(9, "00008110-second", "USB"),
        ]);
        let ncm = FakeNcm::after(0);

        let attachment = attach_system_within(
            usbmuxd.addr.clone(),
            Some("00008110-SECOND"),
            &ncm,
            1_000,
            no_diag(),
            &|| false,
        )
        .unwrap();

        assert_eq!(attachment.udid.as_deref(), Some("00008110-second"));
        assert_eq!(ncm.udids.lock().as_slice(), ["00008110-second"]);
        usbmuxd.requests();
    }

    #[test]
    fn no_usb_iphone_is_device_unavailable() {
        let usbmuxd = FakeUsbmuxd::listing(vec![device_entry(3, "00008110-NETWORK", "Network")]);
        let ncm = FakeNcm::after(0);

        let error = attach_system_within(usbmuxd.addr.clone(), None, &ncm, 1_000, no_diag(), &|| false)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::DeviceUnavailable(_)), "{error:?}");
        assert_eq!(ncm.calls.load(Ordering::SeqCst), 0);
        usbmuxd.requests();
    }

    #[test]
    fn missing_configured_udid_is_device_unavailable() {
        let usbmuxd = FakeUsbmuxd::listing(vec![device_entry(7, "00008110-FIRST", "USB")]);
        let ncm = FakeNcm::after(0);

        let error = attach_system_within(
            usbmuxd.addr.clone(),
            Some("00008110-OTHER"),
            &ncm,
            1_000,
            no_diag(),
            &|| false,
        )
        .err()
        .unwrap();

        assert!(matches!(error, UsbError::DeviceUnavailable(_)), "{error:?}");
        assert!(!error.to_string().contains("00008110-OTHER"));
        usbmuxd.requests();
    }

    #[test]
    fn unreachable_usbmuxd_is_device_unavailable() {
        let path = std::env::temp_dir().join(format!("cars-system-usbmuxd-missing-{}.sock", std::process::id()));
        let ncm = FakeNcm::after(0);

        let error = attach_system_within(UsbmuxdAddr::UnixSocket(path), None, &ncm, 1_000, no_diag(), &|| false)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::DeviceUnavailable(_)), "{error:?}");
    }

    #[test]
    fn ncm_interface_that_never_appears_times_out() {
        let usbmuxd = FakeUsbmuxd::listing(vec![device_entry(7, "00008110-FIRST", "USB")]);
        let ncm = FakeNcm::never(|| UsbError::TimedOut("no NCM interface yet".into()));
        let started = Instant::now();

        let error = attach_system_within(usbmuxd.addr.clone(), None, &ncm, 600, no_diag(), &|| false)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::TimedOut(_)), "{error:?}");
        assert!(error.to_string().contains("NCM interface did not appear within 600 ms"));
        assert!(started.elapsed() >= Duration::from_millis(600));
        assert!(ncm.calls.load(Ordering::SeqCst) >= 2);
        usbmuxd.requests();
    }

    #[test]
    fn ncm_lookup_failures_other_than_absence_are_not_retried() {
        let usbmuxd = FakeUsbmuxd::listing(vec![device_entry(7, "00008110-FIRST", "USB")]);
        let ncm = FakeNcm::never(|| UsbError::PermissionDenied("ioreg is not allowed".into()));

        let error = attach_system_within(usbmuxd.addr.clone(), None, &ncm, 5_000, no_diag(), &|| false)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::PermissionDenied(_)), "{error:?}");
        assert_eq!(ncm.calls.load(Ordering::SeqCst), 1);
        usbmuxd.requests();
    }

    #[test]
    fn cancelling_the_ncm_wait_returns_promptly_and_stops_looking() {
        let usbmuxd = FakeUsbmuxd::listing(vec![device_entry(7, "00008110-FIRST", "USB")]);
        let ncm = FakeNcm::never(|| UsbError::DeviceUnavailable("no NCM interface yet".into()));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let setter = cancelled.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            setter.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();

        let error = attach_system_within(usbmuxd.addr.clone(), None, &ncm, 10_000, no_diag(), &|| {
            cancelled.load(Ordering::SeqCst)
        })
        .err()
        .unwrap();

        assert!(matches!(error, UsbError::Cancelled(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_millis(400 + NCM_CANCEL_POLL_MILLIS + 300));
        let calls = ncm.calls.load(Ordering::SeqCst);
        assert!(calls >= 1);
        std::thread::sleep(Duration::from_millis(NCM_RETRY_DELAY_MILLIS * 2));
        assert_eq!(ncm.calls.load(Ordering::SeqCst), calls);
        usbmuxd.requests();
    }

    #[test]
    fn cancelling_after_the_ncm_lookup_rejects_the_attachment() {
        let usbmuxd = FakeUsbmuxd::listing(vec![device_entry(7, "00008110-FIRST", "USB")]);
        let ncm = FakeNcm::after(0);
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = cancelled.clone();
        let diag: Diag = Arc::new(move |message| {
            if message.starts_with("NCM interface ") {
                flag.store(true, Ordering::SeqCst);
            }
        });

        let result = attach_system_within(usbmuxd.addr.clone(), None, &ncm, 1_000, diag, &|| {
            cancelled.load(Ordering::SeqCst)
        });

        assert!(matches!(result, Err(UsbError::Cancelled(_))));
        assert_eq!(ncm.calls.load(Ordering::SeqCst), 1);
        usbmuxd.requests();
    }

    #[test]
    fn an_attachment_cancelled_before_it_starts_asks_usbmuxd_nothing() {
        let path = std::env::temp_dir().join(format!("cars-system-usbmuxd-cancelled-{}.sock", std::process::id()));
        let ncm = FakeNcm::after(0);

        let error = attach_system_within(UsbmuxdAddr::UnixSocket(path), None, &ncm, 1_000, no_diag(), &|| true)
            .err()
            .unwrap();

        assert!(matches!(error, UsbError::Cancelled(_)), "{error:?}");
        assert_eq!(ncm.calls.load(Ordering::SeqCst), 0);
    }

    /// The NCM interface named by CARS_NCM_INTERFACE (for example en7), read from ifconfig.
    struct IfconfigNcm;

    impl SystemNcmLookup for IfconfigNcm {
        fn find(&self, _udid: &str, _timeout_millis: u64) -> Result<SystemNcmInterface, UsbError> {
            let name = std::env::var("CARS_NCM_INTERFACE")
                .map_err(|_| UsbError::Unsupported("set CARS_NCM_INTERFACE to the iPhone's NCM interface".into()))?;
            let output = std::process::Command::new("ifconfig").arg(&name).output()?;
            let text = String::from_utf8_lossy(&output.stdout);
            let mut host_mac = None;
            let mut link_local = None;
            for line in text.lines().map(str::trim) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                match fields.as_slice() {
                    ["ether", mac, ..] => {
                        let bytes: Vec<u8> = mac.split(':').filter_map(|b| u8::from_str_radix(b, 16).ok()).collect();
                        host_mac = <[u8; 6]>::try_from(bytes).ok();
                    }
                    ["inet6", address, .., "scopeid", scope] if address.starts_with("fe80:") => {
                        let address = address.split('%').next().unwrap_or_default();
                        let scope = u32::from_str_radix(scope.trim_start_matches("0x"), 16).ok();
                        link_local = address.parse::<Ipv6Addr>().ok().zip(scope);
                    }
                    _ => {}
                }
            }
            match (host_mac, link_local) {
                (Some(host_mac), Some((host_address, scope_id))) => Ok(SystemNcmInterface {
                    name,
                    scope_id,
                    host_address,
                    host_mac,
                }),
                _ => Err(UsbError::DeviceUnavailable(format!(
                    "{name} has no ether and fe80 address yet"
                ))),
            }
        }
    }

    #[test]
    #[ignore = "needs an already trusted iPhone on USB and CARS_NCM_INTERFACE=<its enN>"]
    fn hardware_opens_carkit_through_the_system_usbmuxd() {
        let diag: Diag = Arc::new(|message: &str| eprintln!("diag: {message}"));
        let attachment = attach_system(UsbmuxdAddr::default(), &IfconfigNcm, diag).unwrap();
        eprintln!(
            "attached: interface {:?}, scope {}",
            attachment.link.interface_name, attachment.link.scope_id
        );
        let pair_record = attachment
            .pair_records
            .load()
            .unwrap()
            .expect("usbmuxd has no pair record: trust this Mac on the phone first");
        let carkit = crate::LockdownCarKitClient::new(attachment.connector.clone());
        let stream = carkit.open(&pair_record, "cars").unwrap();
        let mut first = stream.recv(64, 5_000).unwrap();
        if first.is_none() {
            eprintln!("carkit sent nothing in 5 s; sending the iAP2 detect marker");
            stream.send(&[0xff, 0x55, 0x02, 0x00, 0xee, 0x10]).unwrap();
            first = stream.recv(64, 5_000).unwrap();
        }
        let bytes = first.expect("carkit sent no bytes");
        let hex: Vec<String> = bytes.iter().take(16).map(|b| format!("{b:02X}")).collect();
        eprintln!("carkit first bytes: {}", hex.join(" "));
        stream.close();
        attachment.link.closer.close();
        assert!(bytes.starts_with(&[0xff, 0x55]) || bytes.starts_with(&[0xff, 0x5a]));
    }
}
