//! Step 2: Pure-Rust Tesla INFOZ Bluetooth & Wireless CarPlay topology manager.
//!
//! Safety guarantee: NEVER stops, kills, or modifies Tesla's OEM `/usr/bin/btd`.
//! On TCU vehicles (`qca-tcu`), Tesla OEM Bluetooth runs over userspace `TCP:modem:2390`
//! and leaves Linux kernel `AF_BLUETOOTH` / `hci*` unused. When an external UART/CDC-ACM
//! H4 Bluetooth adapter (or native `hci0` on BlueZ cars) is present, this module safely
//! manages an isolated `bluetoothd` instance and implements `cars_platform::Bluetooth` in
//! 100% pure Rust (`zbus` D-Bus + raw kernel `AF_BLUETOOTH` `BTPROTO_RFCOMM`) with ZERO
//! `libdbus-1.so` C linkage.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cars_platform::{Bluetooth, PairedDevice, PairingObserver, PairingPrompt, RfcommLink};
use parking_lot::Mutex;
use serde::Serialize;
use uuid::Uuid;
use zbus::zvariant::OwnedValue;

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_RFCOMM: libc::c_int = 3;
const BTPROTO_L2CAP: libc::c_int = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct BdAddr {
    b: [u8; 6],
}

#[repr(C)]
struct SockAddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: BdAddr,
    rc_channel: u8,
}

#[repr(C)]
struct SockAddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: BdAddr,
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

#[derive(Clone, Debug, Serialize)]
pub struct TeslaWirelessProbe {
    pub tesla_bt_type: String,
    pub oem_btd_running: bool,
    pub bluez_dbus_ready: bool,
    pub hci_adapters: Vec<String>,
    pub serial_bt_ttys: Vec<String>,
    pub wlan_iface: Option<String>,
    pub wlan_ip: Option<String>,
    pub wlan_ssid: Option<String>,
    pub summary_zh: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BtDeviceInfo {
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub rssi: Option<i16>,
    #[serde(skip)]
    pub iap2: bool,
}

pub fn probe_tesla_wireless() -> TeslaWirelessProbe {
    let tesla_bt_type = Command::new("/usr/bin/bt-type")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());

    let oem_btd_running = fs::read_dir("/proc")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            fs::read_to_string(e.path().join("comm"))
                .map(|c| c.trim() == "btd")
                .unwrap_or(false)
        });

    let mut hci_adapters = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/class/bluetooth") {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.starts_with("hci") {
                    hci_adapters.push(name.to_owned());
                }
            }
        }
    }
    hci_adapters.sort();

    let mut serial_bt_ttys = Vec::new();
    if let Ok(rd) = fs::read_dir("/dev") {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.starts_with("ttyACM") || name.starts_with("ttyUSB") {
                    serial_bt_ttys.push(format!("/dev/{name}"));
                }
            }
        }
    }
    serial_bt_ttys.sort();

    let (wlan_iface, wlan_ip) = detect_wlan_interface();
    let wlan_ssid = wlan_iface.as_deref().and_then(detect_wlan_ssid);
    let bluez_dbus_ready = check_bluez_dbus_sync();

    let summary_zh = if bluez_dbus_ready && !hci_adapters.is_empty() {
        format!(
            "已就绪：检测到独立内核蓝牙 ({}) 且 BlueZ 在线（不干扰原车 {} 音响蓝牙）",
            hci_adapters.join(","),
            tesla_bt_type
        )
    } else if !hci_adapters.is_empty() {
        format!(
            "检测到内核蓝牙 ({})，点击「启用无线蓝牙引导」即可隔离启动 BlueZ（不干扰原车 {} 蓝牙）",
            hci_adapters.join(","),
            tesla_bt_type
        )
    } else if !serial_bt_ttys.is_empty() {
        format!(
            "检测到串口外设 ({})，可尝试挂载 H4 蓝牙引导；也可使用同网热点/局域网桥接模式",
            serial_bt_ttys.join(",")
        )
    } else {
        format!(
            "原车蓝牙为 {} 独立通道（保留原车音响/方向盘切歌）；无线支持：1) 车机连 iPhone 热点同网直连 / 2) 插免驱串口蓝牙棒做 1 秒引导 / 3) 局域网 TesAir·AutoPlay 无框全屏桥接",
            tesla_bt_type
        )
    };

    TeslaWirelessProbe {
        tesla_bt_type,
        oem_btd_running,
        bluez_dbus_ready,
        hci_adapters,
        serial_bt_ttys,
        wlan_iface,
        wlan_ip,
        wlan_ssid,
        summary_zh,
    }
}

pub fn detect_wlan_interface() -> (Option<String>, Option<String>) {
    let Ok(mut ifaces) = if_addrs::get_if_addrs() else {
        return (None, None);
    };
    // The factory TCU helper publishes the AP on VLAN 22. wlan0 is its station.
    ifaces.sort_by_key(|i| !(i.name == "wlan1" && i.ip() == IpAddr::from([192,168,22,2])));
    let mut fallback: Option<(String, String)> = None;
    for iface in ifaces {
        if iface.is_loopback() {
            continue;
        }
        let IpAddr::V4(v4) = iface.ip() else { continue };
        if v4.is_link_local() {
            continue;
        }
        if iface.name.starts_with("wlan") || iface.name.starts_with("wl") {
            return (Some(iface.name), Some(v4.to_string()));
        }
        if fallback.is_none() && !iface.name.starts_with("zt") && !iface.name.starts_with("tailscale") {
            fallback = Some((iface.name, v4.to_string()));
        }
    }
    match fallback {
        Some((n, ip)) => (Some(n), Some(ip)),
        None => (None, None),
    }
}

fn detect_wlan_ssid(iface: &str) -> Option<String> {
    let out = Command::new("/usr/sbin/iw")
        .args(["dev", iface, "link"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    for line in txt.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("SSID:") {
            let ssid = rest.trim();
            if !ssid.is_empty() {
                return Some(ssid.to_owned());
            }
        }
    }
    None
}

fn check_bluez_dbus_sync() -> bool {
    // Use the system bus selected by libdbus. INFOZ can have separate /run and /var/run.
    Command::new("/usr/bin/dbus-send")
        .args([
            "--system",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            "--reply-timeout=3000",
            "/",
            "org.freedesktop.DBus.Peer.Ping",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Safely attaches an optional UART H4 Bluetooth dongle (if specified) and launches
/// an isolated `bluetoothd` ONLY when a kernel `hci*` adapter exists and `org.bluez`
/// is not already running. NEVER stops `/usr/bin/btd`.
pub fn ensure_isolated_bluez(uart_tty: Option<&str>) -> Result<String, String> {
    if let Some(tty) = uart_tty {
        if !tty.is_empty() && Path::new(tty).exists() {
            let has_hci = fs::read_dir("/sys/class/bluetooth")
                .ok()
                .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("hci")))
                .unwrap_or(false);
            if !has_hci && Path::new("/usr/bin/btattach").exists() {
                let _ = Command::new("/usr/bin/btattach")
                    .args(["-B", tty, "-P", "h4"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                std::thread::sleep(Duration::from_millis(800));
            }
        }
    }

    let probe = probe_tesla_wireless();
    if probe.hci_adapters.is_empty() {
        return Err("未检测到可用内核蓝牙适配器 (hci*)；当前车辆原车蓝牙由 TCU Synergy 独立接管，无法在不插串口蓝牙棒的情况下启动 BlueZ".to_owned());
    }

    if !probe.bluez_dbus_ready {
        let bt_bin = if Path::new("/usr/libexec/bluetooth/bluetoothd").exists() {
            "/usr/libexec/bluetooth/bluetoothd"
        } else {
            "/usr/sbin/bluetoothd"
        };
        if !Path::new(bt_bin).exists() {
            return Err("系统未找到 bluetoothd 可执行文件".to_owned());
        }
        let _ = fs::create_dir_all("/var/run/bluetoothd");
        let _ = fs::create_dir_all("/var/lib/bluetooth");
        Command::new(bt_bin)
            .args(["-n", "-E"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动隔离 BlueZ 失败: {e}"))?;

        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(150));
            if check_bluez_dbus_sync() {
                break;
            }
        }
    }

    if check_bluez_dbus_sync() {
        Ok(format!("隔离 BlueZ 已就绪 ({})", probe.hci_adapters.join(",")))
    } else {
        Err("BlueZ 启动超时，请检查 D-Bus 策略或串口蓝牙状态".to_owned())
    }
}

// A trusted Bluetooth provider may start this process with an already connected
// iAP2 stream on fd 0. It owns pairing and SDP. Each session consumes one stream.
struct Handoff {
    local: String,
    phone: String,
    stream: Mutex<Option<OwnedFd>>,
}

impl Handoff {
    fn from_env() -> io::Result<Option<Self>> {
        let Some(pair) = std::env::var_os("CARPLAY_IAP2_LINK") else { return Ok(None) };
        let invalid = || io::Error::other("invalid iAP2 link or addresses");
        let (local, phone) = pair.to_str().and_then(|v| v.split_once(',')).ok_or_else(invalid)?;
        for addr in [local, phone] {
            if addr.len() != 17 || parse_bdaddr(addr)?.b == [0; 6] { return Err(invalid()); }
        }
        if local.eq_ignore_ascii_case(phone) { return Err(invalid()); }
        use std::os::fd::AsFd;
        let fd = io::stdin().as_fd().try_clone_to_owned()?;
        let mut peer: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
        if unsafe { libc::getpeername(fd.as_raw_fd(), std::ptr::addr_of_mut!(peer).cast(), &mut size) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Native user-space stacks can supply a connected Unix socket pair.
        match peer.ss_family as i32 {
            AF_BLUETOOTH if size as usize >= std::mem::size_of::<SockAddrRc>() => {
                let remote = unsafe { &*std::ptr::addr_of!(peer).cast::<SockAddrRc>() };
                if remote.rc_bdaddr.b != parse_bdaddr(phone)?.b { return Err(invalid()); }
            }
            libc::AF_UNIX => (),
            _ => return Err(invalid()),
        }
        Ok(Some(Self { local: local.into(), phone: phone.into(), stream: Mutex::new(Some(fd)) }))
    }
}

/// Pure-Rust `zbus` + raw Linux `AF_BLUETOOTH` implementation of `cars_platform::Bluetooth`.
pub struct TeslaBluezBluetooth {
    rt: tokio::runtime::Handle,
    link: Option<Handoff>,
}

impl TeslaBluezBluetooth {
    pub fn new(rt: tokio::runtime::Handle) -> Arc<Self> {
        Arc::new(Self { rt, link: Handoff::from_env().expect("invalid CARPLAY_IAP2_LINK") })
    }

    pub fn has_handoff(&self) -> bool {
        self.link.is_some()
    }

    pub async fn list_devices(&self) -> Result<(Option<String>, Vec<BtDeviceInfo>), String> {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| format!("D-Bus 连接失败: {e}"))?;
        let proxy = zbus::Proxy::new(
            &conn,
            "org.bluez",
            "/",
            "org.freedesktop.DBus.ObjectManager",
        )
        .await
        .map_err(|e| format!("BlueZ ObjectManager 不可用: {e}"))?;

        let objs: HashMap<zbus::zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = proxy
            .call("GetManagedObjects", &())
            .await
            .map_err(|e| format!("查询 BlueZ 设备失败: {e}"))?;

        let mut out = Vec::new();
        let front = front_adapter();
        let mut alias = None;
        for (path, ifaces) in objs {
            if let Some(props) = ifaces.get("org.bluez.Adapter1") {
                if front.as_deref().is_none_or(|a| a == path.as_str()) {
                    alias = prop_str(props, "Alias").or_else(|| prop_str(props, "Name"));
                }
            }
            if front.as_ref().is_some_and(|a| !path.as_str().starts_with(&format!("{a}/"))) { continue; }
            if let Some(props) = ifaces.get("org.bluez.Device1") {
                let address = prop_str(props, "Address").unwrap_or_default();
                if address.is_empty() {
                    continue;
                }
                let name = prop_str(props, "Alias")
                    .or_else(|| prop_str(props, "Name"))
                    .unwrap_or_else(|| address.clone());
                let paired = prop_bool(props, "Paired").unwrap_or(false);
                let connected = prop_bool(props, "Connected").unwrap_or(false);
                let rssi = props.get("RSSI").and_then(|v| i16::try_from(v).ok());
                let iap2 = front.is_some() && !prop_bool(props, "Blocked").unwrap_or(true)
                    && props.get("UUIDs").and_then(|v| v.try_clone().ok())
                    .and_then(|v| Vec::<String>::try_from(v).ok()).unwrap_or_default()
                    .iter().any(|u|u.eq_ignore_ascii_case("00000000-deca-fade-deca-deafdecacafe"));
                out.push(BtDeviceInfo {
                    iap2,
                    address,
                    name,
                    paired,
                    connected,
                    rssi,
                });
            }
        }
        out.sort_by(|a, b| b.paired.cmp(&a.paired).then(b.connected.cmp(&a.connected)).then(a.name.cmp(&b.name)));
        Ok((alias, out))
    }

    pub async fn trigger_scan(&self, duration_secs: u64) -> Result<(), String> {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| format!("D-Bus 连接失败: {e}"))?;
        let adapter_path = first_adapter_path(&conn).await?;
        let adapter = zbus::Proxy::new(&conn, "org.bluez", adapter_path.as_str(), "org.bluez.Adapter1")
            .await
            .map_err(|e| format!("打开 BlueZ Adapter1 失败: {e}"))?;
        let _ = adapter.set_property("Powered", true).await;
        let _ = adapter.set_property("Discoverable", true).await;
        let _ = adapter.set_property("Pairable", true).await;
        let _: () = adapter
            .call("StartDiscovery", &())
            .await
            .map_err(|e| format!("开始蓝牙扫描失败: {e}"))?;

        let conn2 = conn.clone();
        let ap2 = adapter_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(duration_secs.clamp(4, 25))).await;
            if let Ok(ad) = zbus::Proxy::new(&conn2, "org.bluez", ap2.as_str(), "org.bluez.Adapter1").await {
                let _: Result<(), _> = ad.call("StopDiscovery", &()).await;
            }
        });
        Ok(())
    }

    pub async fn pair_device(&self, address: &str) -> Result<(), String> {
        let conn = zbus::Connection::system()
            .await
            .map_err(|e| format!("D-Bus 连接失败: {e}"))?;
        let adapter_path = first_adapter_path(&conn).await?;
        let dev_path = format!("{}/dev_{}", adapter_path, address.replace(':', "_"));
        let dev = zbus::Proxy::new(&conn, "org.bluez", dev_path.as_str(), "org.bluez.Device1")
            .await
            .map_err(|e| format!("找不到设备 {address}: {e}"))?;
        let _ = dev.set_property("Trusted", true).await;
        let _: () = dev
            .call("Pair", &())
            .await
            .map_err(|e| format!("蓝牙配对失败: {e}"))?;
        Ok(())
    }
}

fn front_adapter() -> Option<String> {
    let name = fs::read_to_string("/var/run/btd/bt-front").ok()?;
    let number: u32 = name.trim().strip_prefix("hci")?.parse().ok()?;
    Some(format!("/org/bluez/hci{number}"))
}

async fn first_adapter_path(conn: &zbus::Connection) -> Result<String, String> {
    if let Some(front) = front_adapter() { return Ok(front); }
    let proxy = zbus::Proxy::new(conn, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
        .await
        .map_err(|e| format!("BlueZ ObjectManager 不可用: {e}"))?;
    let objs: HashMap<zbus::zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = proxy
        .call("GetManagedObjects", &())
        .await
        .map_err(|e| format!("读取 BlueZ 适配器失败: {e}"))?;
    for (path, ifaces) in objs {
        if ifaces.contains_key("org.bluez.Adapter1") {
            return Ok(path.to_string());
        }
    }
    Err("BlueZ 中未发现可用蓝牙适配器".to_owned())
}

fn prop_str(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key).and_then(|v| String::try_from(v.clone()).ok())
}

fn prop_bool(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    map.get(key).and_then(|v| bool::try_from(v).ok())
}

fn prop_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    map.get(key).and_then(|v| u32::try_from(v).ok())
}

impl Bluetooth for TeslaBluezBluetooth {
    fn radio_address(&self) -> io::Result<String> {
        if let Some(link) = &self.link { return Ok(link.local.clone()); }
        let res = self.rt.block_on(async {
            let conn = zbus::Connection::system().await.map_err(io_err)?;
            let ap = first_adapter_path(&conn).await.map_err(io_err)?;
            let adapter = zbus::Proxy::new(&conn, "org.bluez", ap.as_str(), "org.bluez.Adapter1")
                .await
                .map_err(io_err)?;
            adapter.get_property::<String>("Address").await.map_err(io_err)
        });
        res
    }

    fn paired_devices(&self) -> io::Result<Vec<PairedDevice>> {
        if let Some(link) = &self.link {
            return Ok(vec![PairedDevice {
                address: link.phone.clone(), name: "iPhone".into(), class_of_device: 0, connected: true,
            }]);
        }
        self.rt.block_on(async {
            let conn = zbus::Connection::system().await.map_err(io_err)?;
            let proxy = zbus::Proxy::new(&conn, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
                .await
                .map_err(io_err)?;
            let objs: HashMap<zbus::zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = proxy
                .call("GetManagedObjects", &())
                .await
                .map_err(io_err)?;
            let mut devices = Vec::new();
            let front = front_adapter().map(|a| format!("{a}/"));
            for (path, ifaces) in objs {
                if front.as_ref().is_some_and(|a| !path.as_str().starts_with(a)) { continue; }
                if let Some(props) = ifaces.get("org.bluez.Device1") {
                    if !prop_bool(props, "Paired").unwrap_or(false) {
                        continue;
                    }
                    let Some(address) = prop_str(props, "Address") else { continue };
                    let name = prop_str(props, "Alias")
                        .or_else(|| prop_str(props, "Name"))
                        .unwrap_or_else(|| address.clone());
                    let class_of_device = prop_u32(props, "Class").unwrap_or(0);
                    let connected = prop_bool(props, "Connected").unwrap_or(false);
                    devices.push(PairedDevice {
                        name,
                        address,
                        class_of_device,
                        connected,
                    });
                }
            }
            Ok(devices)
        })
    }

    fn connect_rfcomm(
        &self,
        address: &str,
        service: Uuid,
        on_pairing: PairingObserver,
    ) -> io::Result<Box<dyn RfcommLink>> {
        if let Some(link) = &self.link {
            if !address.eq_ignore_ascii_case(&link.phone)
                || service != cars_session::wireless::parts::IAP2_IPHONE_UUID {
                return Err(io::Error::other("unexpected iAP2 endpoint"));
            }
            let fd = link.stream.lock().take().ok_or_else(|| io::Error::other("iAP2 handoff consumed"))?;
            tracing::info!("iAP2 stream received from Bluetooth provider");
            return Ok(Box::new(FdRfcommLink { fd: Mutex::new(Some(fd)), closed: AtomicBool::new(false) }));
        }
        on_pairing(PairingPrompt::Unlock);
        let bdaddr = parse_bdaddr(address)?;
        let channel = sdp_lookup_rfcomm_channel(bdaddr, service).unwrap_or(1);
        let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, BTPROTO_RFCOMM) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let addr = SockAddrRc {
            rc_family: AF_BLUETOOTH as libc::sa_family_t,
            rc_bdaddr: bdaddr,
            rc_channel: channel,
        };
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const SockAddrRc).cast(),
                std::mem::size_of::<SockAddrRc>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(Box::new(FdRfcommLink {
            fd: Mutex::new(Some(unsafe { OwnedFd::from_raw_fd(fd) })),
            closed: AtomicBool::new(false),
        }))
    }
}

struct FdRfcommLink {
    fd: Mutex<Option<OwnedFd>>,
    closed: AtomicBool,
}

impl RfcommLink for FdRfcommLink {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(0);
        }
        let raw = {
            let g = self.fd.lock();
            match g.as_ref() {
                Some(f) => f.as_raw_fd(),
                None => return Ok(0),
            }
        };
        let n = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "rfcomm closed"));
        }
        let raw = {
            let g = self.fd.lock();
            match g.as_ref() {
                Some(f) => f.as_raw_fd(),
                None => return Err(io::Error::new(io::ErrorKind::BrokenPipe, "rfcomm closed")),
            }
        };
        while !data.is_empty() {
            let n = unsafe { libc::write(raw, data.as_ptr().cast(), data.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(fd) = self.fd.lock().take() {
            unsafe { libc::shutdown(fd.as_raw_fd(), libc::SHUT_RDWR) };
            drop(fd);
        }
    }
}

fn io_err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::other(e.to_string())
}

fn parse_bdaddr(s: &str) -> io::Result<BdAddr> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth MAC"));
    }
    let mut b = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        b[5 - i] = u8::from_str_radix(p, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth MAC hex"))?;
    }
    Ok(BdAddr { b })
}

/// Minimal pure-Rust L2CAP PSM=1 SDP ServiceSearchAttribute query to find the RFCOMM channel
/// for the 128-bit iAP2 UUID (`00000000-deca-fade-deca-deafdecacafe`).
fn sdp_lookup_rfcomm_channel(bdaddr: BdAddr, service: Uuid) -> io::Result<u8> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, BTPROTO_L2CAP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let _guard = unsafe { OwnedFd::from_raw_fd(fd) };
    let tv = libc::timeval { tv_sec: 5, tv_usec: 0 };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    let addr = SockAddrL2 {
        l2_family: AF_BLUETOOTH as libc::sa_family_t,
        l2_psm: 1u16.to_le(),
        l2_bdaddr: bdaddr,
        l2_cid: 0,
        l2_bdaddr_type: 0,
    };
    if unsafe {
        libc::connect(
            fd,
            (&addr as *const SockAddrL2).cast(),
            std::mem::size_of::<SockAddrL2>() as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }

    // Build SDP_ServiceSearchAttributeRequest (0x06) for 128-bit UUID + attr 0x0004 (ProtocolDescriptorList)
    let mut params = Vec::new();
    // ServiceSearchPattern: Sequence(18) -> UUID128(16 bytes)
    params.push(0x35);
    params.push(17);
    params.push(0x1c);
    params.extend_from_slice(service.as_bytes());
    // MaxAttributeByteCount = 1024
    params.extend_from_slice(&1024u16.to_be_bytes());
    // AttributeIDList: Sequence(3) -> uint16(0x0004)
    params.extend_from_slice(&[0x35, 0x03, 0x09, 0x00, 0x04]);
    // ContinuationState = 0
    params.push(0x00);

    let mut req = Vec::with_capacity(5 + params.len());
    req.push(0x06);
    req.extend_from_slice(&1u16.to_be_bytes());
    req.extend_from_slice(&(params.len() as u16).to_be_bytes());
    req.extend_from_slice(&params);

    if unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) } <= 0 {
        return Err(io::Error::last_os_error());
    }
    // Wait for a readable SDP packet before recv. With btvirt an immediate
    // blocking recv can time out even after the controller receives a reply.
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    match unsafe { libc::poll(&mut ready, 1, 5000) } {
        -1 => return Err(io::Error::last_os_error()),
        0 => return Err(io::Error::new(io::ErrorKind::TimedOut, "SDP response timeout")),
        _ => {}
    }
    let mut resp = [0u8; 2048];
    let n = unsafe { libc::recv(fd, resp.as_mut_ptr().cast(), resp.len(), 0) };
    if n <= 7 || resp[0] != 0x07 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "SDP lookup returned no record"));
    }
    // Scan response payload for RFCOMM UUID16 (0x19, 0x00, 0x03) followed by uint8 (0x08, channel)
    let body = &resp[7..(n as usize)];
    for w in body.windows(5) {
        if w[0] == 0x19 && w[1] == 0x00 && w[2] == 0x03 && w[3] == 0x08 && w[4] >= 1 && w[4] <= 30 {
            return Ok(w[4]);
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "RFCOMM channel not found in SDP"))
}
