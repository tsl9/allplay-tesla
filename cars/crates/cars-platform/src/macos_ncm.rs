// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::net::{IpAddr, Ipv6Addr};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cars_usb::{SystemNcmInterface, SystemNcmLookup, UsbError};

use crate::NicSnapshot;

const IOREG: &str = "/usr/sbin/ioreg";
const IOREG_ARGS: [&str; 6] = ["-r", "-n", "iPhone", "-l", "-w", "0"];
const DEVICE_MARKER: &str = "+-o iPhone@";
const POLL_INTERVAL: Duration = Duration::from_millis(500);

const NCM_DATA_CLASSES: [&str; 2] = ["AppleUSBNCMData", "AppleUSBNCM11Data"];
const AQM_CLASS: &str = "AppleUSBEthernetHostAQM";
const RESTRICTED_MARKER: &str = "Restricted";
const OBJECT_MARKER: &str = "+-o ";
/// What getifaddrs reports as every AF_LINK address on recent macOS to callers without a private
/// entitlement (ifconfig has one), so the real MAC comes from the I/O Registry instead.
const MASKED_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0];

type IoregSource = Box<dyn Fn() -> Result<String, UsbError> + Send + Sync>;
type InterfaceSource = Box<dyn Fn() -> Vec<NicSnapshot> + Send + Sync>;

pub(crate) fn open() -> Arc<dyn SystemNcmLookup> {
    Arc::new(MacosNcmLookup {
        ioreg: Box::new(run_ioreg),
        interfaces: Box::new(system_interfaces),
        poll_interval: POLL_INTERVAL,
    })
}

struct MacosNcmLookup {
    ioreg: IoregSource,
    interfaces: InterfaceSource,
    poll_interval: Duration,
}

impl SystemNcmLookup for MacosNcmLookup {
    fn find(&self, udid: &str, timeout_millis: u64) -> Result<SystemNcmInterface, UsbError> {
        let started = Instant::now();
        let timeout = Duration::from_millis(timeout_millis);
        loop {
            let output = (self.ioreg)()?;
            let missing = match ncm_interface(&output, udid) {
                None => format!("no NCM interface for iPhone {udid} in the I/O Registry"),
                Some(entry) => match resolve_interface(&entry, &(self.interfaces)()) {
                    Ok(found) => {
                        tracing::debug!(
                            "iPhone {udid} NCM interface {} index {} address {}",
                            found.name,
                            found.scope_id,
                            found.host_address
                        );
                        return Ok(found);
                    }
                    Err(what) => format!("NCM interface {} of iPhone {udid} has {what} yet", entry.name),
                },
            };
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(UsbError::TimedOut(missing));
            }
            std::thread::sleep(self.poll_interval.min(timeout - elapsed));
        }
    }
}

fn run_ioreg() -> Result<String, UsbError> {
    let output = Command::new(IOREG)
        .args(IOREG_ARGS)
        .output()
        .map_err(|error| UsbError::DeviceUnavailable(format!("cannot run {IOREG}: {error}")))?;
    if !output.status.success() {
        return Err(UsbError::DeviceUnavailable(format!(
            "{IOREG} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn system_interfaces() -> Vec<NicSnapshot> {
    crate::pc_network().interfaces().unwrap_or_default()
}

struct NcmEntry {
    name: String,
    mac: Option<[u8; 6]>,
}

fn ncm_interface(ioreg: &str, udid: &str) -> Option<NcmEntry> {
    let wanted = normalize_serial(udid);
    if wanted.is_empty() {
        return None;
    }
    ioreg
        .split(DEVICE_MARKER)
        .skip(1)
        .find(|block| {
            block
                .lines()
                .find_map(|line| property(line, "USB Serial Number"))
                .is_some_and(|serial| normalize_serial(serial) == wanted)
        })
        .and_then(ncm_entry)
}

fn ncm_entry(device_block: &str) -> Option<NcmEntry> {
    let mut in_ncm_data = false;
    let mut ncm_mac = None;
    let mut object_is_ncm_data = false;
    let mut object_mac = None;
    for line in device_block.lines() {
        if line.contains(OBJECT_MARKER) {
            object_is_ncm_data = false;
            object_mac = None;
        } else if let Some(class) = property(line, "IOClass") {
            if class.contains(RESTRICTED_MARKER) || class == AQM_CLASS {
                in_ncm_data = false;
                ncm_mac = None;
            } else if NCM_DATA_CLASSES.contains(&class) {
                in_ncm_data = true;
                object_is_ncm_data = true;
                ncm_mac = object_mac;
            }
        } else if let Some(value) = property(line, "IOMACAddress") {
            object_mac = parse_io_data_mac(value);
            if object_is_ncm_data {
                ncm_mac = object_mac;
            }
        } else if in_ncm_data && let Some(name) = property(line, "BSD Name") {
            return Some(NcmEntry {
                name: name.to_string(),
                mac: ncm_mac,
            });
        }
    }
    None
}

fn parse_io_data_mac(value: &str) -> Option<[u8; 6]> {
    let hex = value.strip_prefix('<')?.strip_suffix('>')?;
    if hex.len() != 12 || !hex.is_ascii() {
        return None;
    }
    let mut mac = [0; 6];
    for (byte, pair) in mac.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(mac)
}

fn property<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let (_, value) = line.split_once(&format!("\"{key}\" = "))?;
    let value = value.trim();
    Some(
        value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value),
    )
}

fn normalize_serial(serial: &str) -> String {
    serial
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn resolve_interface(entry: &NcmEntry, interfaces: &[NicSnapshot]) -> Result<SystemNcmInterface, &'static str> {
    let nic = interfaces
        .iter()
        .find(|nic| nic.name == entry.name)
        .ok_or("no getifaddrs entry")?;
    let host_mac = entry
        .mac
        .or(nic.mac.filter(|mac| *mac != MASKED_MAC))
        .ok_or("no MAC address")?;
    let host_address = nic
        .addresses
        .iter()
        .find_map(link_local)
        .ok_or("no IPv6 link-local address")?;
    Ok(SystemNcmInterface {
        name: nic.name.clone(),
        scope_id: nic.index,
        host_address,
        host_mac,
    })
}

fn link_local(address: &IpAddr) -> Option<Ipv6Addr> {
    match address {
        IpAddr::V6(v6) if v6.is_unicast_link_local() => Some(*v6),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const SERIAL_A: &str = "00008110001A2B3C4D5E801E";
    const UDID_A: &str = "00008110-001A2B3C4D5E801E";
    const SERIAL_B: &str = "00008030000C11223344556E";
    const UDID_B: &str = "00008030-000C11223344556E";

    fn iphone(location: &str, serial: &str, interfaces: &str) -> String {
        format!(
            r#"+-o iPhone@{location}  <class IOUSBHostDevice, id 0x100001a2b, registered, matched, active, busy 0 (41 ms), retain 44>
    {{
      "sessionID" = 1180412318745
      "USB Product Name" = "iPhone"
      "idProduct" = 4776
      "iSerialNumber" = 3
      "IOCFPlugInTypes" = {{"9dc7b780-9ec0-11d4-a54f-000a27052861"="IOUSBHostFamily.kext/Contents/PlugIns/IOUSBLib.bundle"}}
      "USB Serial Number" = "{serial}"
      "kUSBSerialNumberString" = "{serial}"
      "idVendor" = 1452
      "USB Vendor Name" = "Apple Inc."
      "IOClass" = "IOUSBHostDevice"
    }}

  +-o AppleUSBHostLegacyClient  <class AppleUSBHostLegacyClient, id 0x100001a31, !registered, !matched, active, busy 0, retain 9>
  |   {{
  |     "IOClass" = "AppleUSBHostLegacyClient"
  |   }}
  |
  +-o AppleUSBHostCompositeDevice  <class AppleUSBHostCompositeDevice, id 0x100001a37, !registered, !matched, active, busy 0, retain 5>
  |   {{
  |     "IOClass" = "AppleUSBHostCompositeDevice"
  |   }}
  |
  +-o PTP@{location}  <class IOUSBHostInterface, id 0x100001a3c, registered, matched, active, busy 0 (2 ms), retain 7>
  |   {{
  |     "bInterfaceClass" = 6
  |     "IOClass" = "IOUSBHostInterface"
  |   }}
  |
{interfaces}"#
        )
    }

    fn ncm(number: u8, data_class: &str, bsd_name: &str) -> String {
        format!(
            r#"  +-o NCM Control@{number}  <class IOUSBHostInterface, id 0x100001b{number:02}, registered, matched, active, busy 0 (3 ms), retain 8>
  | | {{
  | |   "bInterfaceClass" = 2
  | |   "IOClass" = "IOUSBHostInterface"
  | | }}
  | |
  | +-o AppleUSBNCMControl  <class AppleUSBNCMControl, id 0x100001c{number:02}, !registered, !matched, active, busy 0, retain 6>
  |     {{
  |       "IOClass" = "AppleUSBNCMControl"
  |       "IOMatchedPersonality" = {{"IOClass"="AppleUSBNCMControl","bInterfaceSubClass"=13}}
  |     }}
  |
  +-o NCM Data@{number}  <class IOUSBHostInterface, id 0x100001d{number:02}, registered, matched, active, busy 0 (5 ms), retain 8>
  | | {{
  | |   "bInterfaceClass" = 10
  | |   "IOClass" = "IOUSBHostInterface"
  | | }}
  | |
  | +-o {data_class}  <class {data_class}, id 0x100001e{number:02}, registered, matched, active, busy 0 (4 ms), retain 10>
  |   | {{
  |   |   "IOClass" = "{data_class}"
  |   |   "IOMACAddress" = <6a1b2c3d4e5f>
  |   |   "IOMatchedPersonality" = {{"IOClass"="{data_class}","BSD Name"="ignored"}}
  |   | }}
  |   |
  |   +-o {bsd_name}  <class IOEthernetInterface, id 0x100001f{number:02}, registered, matched, active, busy 0 (2 ms), retain 9>
  |       {{
  |         "IOInterfaceType" = 6
  |         "IOInterfaceUnit" = 7
  |         "BSD Name" = "{bsd_name}"
  |         "IOPrimaryInterface" = No
  |       }}
  |
"#
        )
    }

    fn snapshot(name: &str, index: u32, addresses: &[&str], mac: Option<[u8; 6]>) -> NicSnapshot {
        NicSnapshot {
            name: name.into(),
            display_name: name.into(),
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
            mac,
            index,
            up: true,
            is_p2p: false,
        }
    }

    const MAC: [u8; 6] = [0x6a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f];
    const OTHER_MAC: [u8; 6] = [0x46, 0x63, 0xb6, 0x4d, 0xf2, 0x16];

    fn ncm_name(ioreg: &str, udid: &str) -> Option<String> {
        ncm_interface(ioreg, udid).map(|entry| entry.name)
    }

    fn entry(name: &str, mac: Option<[u8; 6]>) -> NcmEntry {
        NcmEntry { name: name.into(), mac }
    }

    const NCM11_MAC_BEFORE_CLASS: &str = r#"  +-o AppleUSBEthernetHostAQM  <class AppleUSBEthernetHostAQM, id 0x1004a0400, registered, matched, active, busy 0 (2 ms), retain 7>
  | | {
  | |   "IOMACAddress" = <4663b64df2e9>
  | |   "IOClass" = "AppleUSBEthernetHostAQM"
  | | }
  | |
  | +-o en8  <class IOEthernetInterface, id 0x1004a0410, registered, matched, active, busy 0 (2 ms), retain 9>
  |     {
  |       "BSD Name" = "en8"
  |     }
  |
  +-o AppleUSBNCM11Control  <class AppleUSBNCM11Control, id 0x1004a0469, registered, matched, active, busy 0 (66 ms), retain 8>
  |   | {
  |   |   "IOClass" = "AppleUSBNCM11Control"
  |   | }
  |   |
  |   +-o AppleUSBNCM11Data  <class AppleUSBNCM11Data, id 0x1004a0479, registered, matched, active, busy 0 (61 ms), retain 7>
  |     | {
  |     |   "InputSize" = 32764
  |     |   "IOMACAddress" = <4663b64df216>
  |     |   "idProduct" = 4776
  |     |   "IOClass" = "AppleUSBNCM11Data"
  |     | }
  |     |
  |     +-o en9  <class IOEthernetInterface, id 0x1004a047c, registered, matched, active, busy 0 (66 ms), retain 11>
  |       | {
  |       |   "BSD Name" = "en9"
  |       | }
"#;

    #[test]
    fn one_iphone() {
        let output = iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBNCMData", "en7"));
        assert_eq!(ncm_name(&output, UDID_A).as_deref(), Some("en7"));
        assert_eq!(ncm_name(&output, SERIAL_A).as_deref(), Some("en7"));
        assert_eq!(ncm_name(&output, &UDID_A.to_lowercase()).as_deref(), Some("en7"));
    }

    #[test]
    fn ncm11_data_class() {
        let output = iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBNCM11Data", "en12"));
        assert_eq!(ncm_name(&output, UDID_A).as_deref(), Some("en12"));
    }

    #[test]
    fn two_iphones_picked_by_udid() {
        let output = format!(
            "{}{}",
            iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBNCMData", "en7")),
            iphone("02200000", SERIAL_B, &ncm(5, "AppleUSBNCMData", "en9")),
        );
        assert_eq!(ncm_name(&output, UDID_A).as_deref(), Some("en7"));
        assert_eq!(ncm_name(&output, UDID_B).as_deref(), Some("en9"));
        assert_eq!(ncm_name(&output, "00008101-000000000000001E"), None);
        assert_eq!(ncm_name(&output, "-"), None);
    }

    #[test]
    fn no_ncm_interface() {
        let output = iphone("01100000", SERIAL_A, "");
        assert_eq!(ncm_name(&output, UDID_A), None);
        assert_eq!(ncm_name("", UDID_A), None);
    }

    #[test]
    fn restricted_interface_skipped() {
        let interfaces = format!(
            "{}{}",
            ncm(5, "AppleUSBNCMRestrictedData", "en8"),
            ncm(7, "AppleUSBNCMData", "en10")
        );
        let output = iphone("01100000", SERIAL_A, &interfaces);
        assert_eq!(ncm_name(&output, UDID_A).as_deref(), Some("en10"));

        let only_restricted = iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBNCMRestrictedData", "en8"));
        assert_eq!(ncm_name(&only_restricted, UDID_A), None);
    }

    #[test]
    fn aqm_resets_the_match() {
        let output = iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBEthernetHostAQM", "en11"));
        assert_eq!(ncm_name(&output, UDID_A), None);
    }

    #[test]
    fn resolves_index_link_local_address_and_mac() {
        let interfaces = [
            snapshot("lo0", 1, &["127.0.0.1", "::1", "fe80::1"], None),
            snapshot(
                "en7",
                23,
                &["169.254.10.20", "fd00::5", "fe80::681b:2cff:fe3d:4e5f"],
                Some(MAC),
            ),
        ];
        let found = resolve_interface(&entry("en7", None), &interfaces).unwrap();
        assert_eq!(found.name, "en7");
        assert_eq!(found.scope_id, 23);
        assert_eq!(
            found.host_address,
            "fe80::681b:2cff:fe3d:4e5f".parse::<Ipv6Addr>().unwrap()
        );
        assert_eq!(found.host_mac, MAC);
    }

    #[test]
    fn mac_comes_from_the_registry_not_getifaddrs() {
        let ioreg = iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBNCMData", "en7"));
        let found = ncm_interface(&ioreg, UDID_A).unwrap();
        assert_eq!(found.mac, Some(MAC));
        let nics = [snapshot("en7", 23, &["fe80::2"], Some(MASKED_MAC))];
        assert_eq!(resolve_interface(&found, &nics).unwrap().host_mac, MAC);
    }

    #[test]
    fn registry_mac_listed_before_the_class() {
        let ioreg = iphone("01100000", SERIAL_A, NCM11_MAC_BEFORE_CLASS);
        let found = ncm_interface(&ioreg, UDID_A).unwrap();
        assert_eq!(found.name, "en9");
        assert_eq!(found.mac, Some(OTHER_MAC));
    }

    #[test]
    fn parses_registry_mac_data() {
        assert_eq!(parse_io_data_mac("<6a1b2c3d4e5f>"), Some(MAC));
        assert_eq!(parse_io_data_mac("<6a1b2c3d4e>"), None);
        assert_eq!(parse_io_data_mac("6a1b2c3d4e5f"), None);
        assert_eq!(parse_io_data_mac("<6a1b2c3d4e5g>"), None);
    }

    #[test]
    fn unresolved_without_link_local_address_or_mac() {
        let no_link_local = resolve_interface(&entry("en7", None), &[snapshot("en7", 23, &["fd00::5"], Some(MAC))]);
        assert_eq!(no_link_local.err(), Some("no IPv6 link-local address"));
        let no_mac = resolve_interface(&entry("en7", None), &[snapshot("en7", 23, &["fe80::1"], None)]);
        assert_eq!(no_mac.err(), Some("no MAC address"));
        let masked = resolve_interface(
            &entry("en7", None),
            &[snapshot("en7", 23, &["fe80::1"], Some(MASKED_MAC))],
        );
        assert_eq!(masked.err(), Some("no MAC address"));
        let absent = resolve_interface(
            &entry("en7", Some(MAC)),
            &[snapshot("en8", 24, &["fe80::1"], Some(MAC))],
        );
        assert!(absent.is_err());
    }

    #[test]
    fn find_polls_until_the_interface_appears() {
        let polls = Arc::new(AtomicUsize::new(0));
        let counter = polls.clone();
        let lookup = MacosNcmLookup {
            ioreg: Box::new(|| Ok(iphone("01100000", SERIAL_A, &ncm(5, "AppleUSBNCMData", "en7")))),
            interfaces: Box::new(move || {
                if counter.fetch_add(1, Ordering::SeqCst) < 2 {
                    vec![snapshot("en7", 23, &[], Some(MAC))]
                } else {
                    vec![snapshot("en7", 23, &["fe80::2"], Some(MAC))]
                }
            }),
            poll_interval: Duration::from_millis(1),
        };
        let found = lookup.find(UDID_A, 5_000).unwrap();
        assert_eq!(found.scope_id, 23);
        assert_eq!(polls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn find_times_out() {
        let lookup = MacosNcmLookup {
            ioreg: Box::new(|| Ok(String::new())),
            interfaces: Box::new(Vec::new),
            poll_interval: Duration::from_millis(1),
        };
        let error = lookup.find(UDID_A, 20).err().unwrap();
        assert!(matches!(error, UsbError::TimedOut(_)), "{error:?}");
        assert!(error.to_string().contains("no NCM interface"), "{error}");
    }

    #[test]
    fn find_fails_fast_when_ioreg_fails() {
        let lookup = MacosNcmLookup {
            ioreg: Box::new(|| Err(UsbError::DeviceUnavailable("no ioreg".into()))),
            interfaces: Box::new(Vec::new),
            poll_interval: Duration::from_millis(1),
        };
        assert!(matches!(
            lookup.find(UDID_A, 60_000),
            Err(UsbError::DeviceUnavailable(_))
        ));
    }

    #[test]
    #[ignore = "needs an iPhone attached over USB; set CARS_IPHONE_UDID to pick one"]
    fn attached_iphone() {
        let output = run_ioreg().unwrap();
        let udid = std::env::var("CARS_IPHONE_UDID").unwrap_or_else(|_| {
            output
                .lines()
                .find_map(|line| property(line, "USB Serial Number"))
                .expect("no iPhone in the I/O Registry")
                .to_string()
        });
        println!("udid: {udid}");
        println!("ioreg interface: {:?}", ncm_name(&output, &udid));
        let found = open().find(&udid, 10_000);
        match &found {
            Ok(found) => println!(
                "name: {} scope_id: {} host_address: {} host_mac: {:02x?}",
                found.name, found.scope_id, found.host_address, found.host_mac
            ),
            Err(error) => println!("error: {error}"),
        }
        found.unwrap();
    }
}
