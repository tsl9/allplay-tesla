//! PlaidBox Native CarPlay Daemon (`carplay-d` v1.0.0)
//!
//! Pure-Rust, zero-dongle, offline-MFi wired USB (`nusb` + `smoltcp` NCM) & wireless
//! (`zbus` BlueZ + `wlan0` mDNS AirPlay + LAN upstream relay) CarPlay engine for Tesla INFOZ.
//! Exposes a zero-hop multi-netns HTTP/WebSocket API on `127.0.0.1:49530` across host + all 4
//! Tesla Chromium network namespaces.

mod bt_tesla;
mod vehicle_sap;
mod paired_phones;
mod media_ws;
mod cabin;
mod position;
use cars_media::{codec_support, pcm_decoders, PcmDecoder};
mod mfi_store;
mod netns;
mod selftest;
mod upstream_relay;

use std::collections::VecDeque;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use base64::Engine as _;
use cars_airplay::{
    AirPlayIdentity, AirPlaySession, AirPlaySessionListener, CarPlayMediaEngine, MediaSink, PairingStore,
};
use cars_core::Closeable;
use cars_core::net::{OsNetStack, ScopedAddress};
use cars_crypto::OsRandom;
use cars_iap2::Iap2WirelessSecurity;
use cars_session::carplay::config::CarPlayConfig;
use cars_session::data::feed::NoPhoneDataTap;
use cars_session::discovery::bonjour::DesktopBonjour;
use cars_session::listener::AirPlayListener;
use cars_session::phone::{
    Dock, Insets, KnobInput, LinkStatus, MediaKey, PhoneConnection, PhoneLink, ScreenSpec, TouchMode, TouchPoint,
};
use cars_session::wired::bootstrap::{HostIds, RETRY_DELAY_MILLIS as WIRED_RETRY_MS, WiredBootstrap};
use cars_session::wired::parts::DirectUsbParts;
use cars_session::wireless::bootstrap::{RETRY_DELAY_MILLIS as WIRELESS_RETRY_MS, WirelessBootstrap, WirelessCarPlay};
use cars_session::wireless::parts::{DesktopParts, LastIphone};
use cars_session::{SessionConfig, WifiConfig};
use cars_usb::direct::DirectPairRecords;
use cars_usb::PairRecordSource;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::bt_tesla::{TeslaBluezBluetooth, TeslaWirelessProbe, ensure_isolated_bluez, probe_tesla_wireless};
use crate::media_ws::{VideoStatsSnapshot, WebCodecsMediaSink};
use crate::mfi_store::{MfiStatus, MfiStore, QrPortalStatus, UploadMfiPayload};
use crate::netns::{NetnsStatus, spawn_multi_netns_acceptor};
use crate::selftest::{LiveSelfTest, run_cli_selftest};
use crate::upstream_relay::{UpstreamRelay, UpstreamRelayStatus};

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"),"+qca.8.2");
const CARPLAY_PORT: u16 = 49530;
const DATA_DIR: &str = "/opt/games/var/Plugin.carplay.native";
const SVC_RUN_DIR: &str = "/run/appstore/services/carplay.native";
const STATUSBAR_DIR: &str = "/run/appstore/statusbar";
const STATUSBAR_FILE: &str = "/run/appstore/statusbar/carplay.native.json";
const HEARTBEAT_FILE: &str = "/run/appstore/services/carplay.native/heartbeat.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CarPlayPrefs {
    /// "auto" | "wired" | "wireless" | "lan_relay"
    #[serde(default = "def_mode")]
    pub mode: String,
    #[serde(default = "def_width")]
    pub width: u32,
    #[serde(default = "def_height")]
    pub height: u32,
    #[serde(default = "def_fps")]
    pub fps: u32,
    /// 175 (4x3 big icons) | 240 (5x4 standard) | 320 (6x4 high density)
    #[serde(default = "def_width_mm")]
    pub width_mm: u32,
    #[serde(default)]
    pub hevc: bool,
    /// true = omit CarPlay audio streams so 100% audio/Siri/wheel stay on Tesla OEM Bluetooth
    #[serde(default = "def_true")]
    pub tesla_bt_audio_bypass: bool,
    #[serde(default = "def_true")]
    pub statusbar_visible: bool,
    #[serde(default)]
    pub wifi_ssid: String,
    #[serde(default)]
    pub wifi_passphrase: String,
    #[serde(default)]
    pub iphone_bt_mac: String,
    #[serde(default = "def_uart_bt_tty")]
    pub uart_bt_tty: String,
    #[serde(default)]
    pub upstream_ws_url: String,
}

fn def_mode() -> String { "auto".to_owned() }
fn def_width() -> u32 { 1920 }
fn def_height() -> u32 { 1080 }
fn def_fps() -> u32 { 60 }
fn def_width_mm() -> u32 { 240 }
fn def_true() -> bool { true }
// Tesla INFOZ front QCA Bluetooth UART, shared with the stock Synergy btd.
fn def_uart_bt_tty() -> String { "/dev/ttyBT".to_owned() }

impl Default for CarPlayPrefs {
    fn default() -> Self {
        Self {
            mode: def_mode(),
            width: def_width(),
            height: def_height(),
            fps: def_fps(),
            width_mm: def_width_mm(),
            hevc: false,
            tesla_bt_audio_bypass: true,
            statusbar_visible: true,
            wifi_ssid: String::new(),
            wifi_passphrase: String::new(),
            iphone_bt_mac: String::new(),
            uart_bt_tty: def_uart_bt_tty(),
            upstream_ws_url: String::new(),
        }
    }
}

impl CarPlayPrefs {
    fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) {
        if let Some(p) = path.parent() {
            let _ = fs::create_dir_all(p);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, s);
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct StatusResponse {
    ok: bool,
    version: String,
    phase: String,
    phase_zh: String,
    connected_transport: String,
    selftest_running: bool,
    mfi: MfiStatus,
    qr_portal: QrPortalStatus,
    video: VideoStatsSnapshot,
    prefs: CarPlayPrefs,
    wireless_probe: TeslaWirelessProbe,
    lan_relay: UpstreamRelayStatus,
    netns: NetnsStatus,
    usb_iphones: Vec<String>,
    logs: Vec<String>,
}

struct RunningSupervisors {
    wired: Option<Arc<WiredBootstrap>>,
    wireless: Option<Arc<WirelessBootstrap>>,
    lan_mdns_listener: Option<Arc<AirPlayListener>>,
    lan_bonjour: Option<Box<dyn Closeable>>,
}

impl RunningSupervisors {
    fn empty() -> Self {
        Self {
            wired: None,
            wireless: None,
            lan_mdns_listener: None,
            lan_bonjour: None,
        }
    }

    fn stop_all(&mut self) {
        if let Some(w) = self.wired.take() {
            w.stop();
            w.close();
        }
        if let Some(wl) = self.wireless.take() {
            wl.stop();
            wl.close();
        }
        if let Some(b) = self.lan_bonjour.take() {
            b.close();
        }
        if let Some(l) = self.lan_mdns_listener.take() {
            l.close();
        }
    }
}

#[derive(Default, serde::Serialize)]
struct DisplayLimits {
    configured: i32,
    info: Option<u64>,
    setup: Option<u64>,
}

struct AppState {
    limits: Mutex<DisplayLimits>,
    display_session: Mutex<std::sync::Weak<AirPlaySession>>,
    retry_ms: std::sync::atomic::AtomicU64,
    data_dir: PathBuf,
    prefs_path: PathBuf,
    prefs: RwLock<CarPlayPrefs>,
    vehicle: bool,
    vehicle_alias: RwLock<Option<String>>,
    vehicle_wifi: RwLock<Option<(String,WifiConfig,u8)>>,
    mfi: Arc<MfiStore>,
    sink: Arc<WebCodecsMediaSink>,
    active_link: Arc<RwLock<Option<Arc<dyn PhoneLink>>>>,
    connected_transport: RwLock<String>,
    phase: RwLock<(String, String)>,
    logs: Mutex<VecDeque<String>>,
    events: Mutex<VecDeque<(u64, &'static str)>>,
    netns_status: Arc<RwLock<NetnsStatus>>,
    bt: Arc<TeslaBluezBluetooth>,
    lan_relay: Arc<UpstreamRelay>,
    selftest: Arc<LiveSelfTest>,
    supervisors: Mutex<RunningSupervisors>,
    identity: AirPlayIdentity,
    pairings: Arc<PairingStore>,
    host_ids: HostIds,
    last_iphone: LastIphone,
    night_mode: AtomicBool,
}

fn set_view_areas(display: &mut cars_airplay::AirPlayDisplayConfig) {
    let (window, height) = (display.width_pixels, display.height_pixels);
    let narrow_start = window * 10 < height * 14;
    // INFOZ gives the WebApp 1180x1040 in the drawer and 1920x1200 fullscreen.
    // Share a 1040-line video surface: 1664x1040 scales exactly to 1920x1200.
    // Keep both areas stable even if the previous launch finished fullscreen.
    let (wide, narrow, h) = match (window, height) {
        (1180, 1040) | (1920, 1200) => (1920 * 1040 / 1200, 1180, 1040),
        _ if narrow_start => (((window * 3 / 2) & !1).min(2560), window, height),
        _ => (window, ((window * 2 / 3) & !1).max(800), height),
    };
    if wide < 1000 || narrow >= wide { return; }
    if wide != window {
        let base = if height != h { narrow } else { window };
        let mm = display.width_physical_mm;
        display.width_physical_mm = mm.map(|v| (v * wide / base).min(420));
        display.height_physical_mm = mm.map(|v| ((v * h + base / 2) / base).max(70));
        display.width_pixels = wide;
        display.height_pixels = h;
    }
    display.initial_view_area = usize::from(narrow_start);
    display.view_areas = Some(vec![
        cars_airplay::AirPlayViewArea::new(wide, h),
        cars_airplay::AirPlayViewArea::new(narrow, h),
    ]);
}

#[test]
fn infoz_drawer_and_fullscreen_share_the_same_touch_surface() {
    for (w, h, initial) in [(1180,1040,1),(1920,1200,0)] {
        let mut display = cars_airplay::AirPlayDisplayConfig::new(w,h);
        display.width_physical_mm = Some(240);
        set_view_areas(&mut display);
        assert_eq!((display.width_pixels,display.height_pixels), (1664,1040));
        assert_eq!(display.initial_view_area,initial);
        let areas = display.view_areas.unwrap();
        assert_eq!((areas[0].width,areas[0].height),(1664,1040));
        assert_eq!((areas[1].width,areas[1].height),(1180,1040));
        assert_eq!(areas[0].width*1200,areas[0].height*1920);
    }
}

impl AppState {
    fn log(&self, msg: impl Into<String>) {
        let s = msg.into();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() % 86400)
            .unwrap_or(0);
        let hh = ts / 3600;
        let mm = (ts % 3600) / 60;
        let ss = ts % 60;
        let line = format!("[{hh:02}:{mm:02}:{ss:02}] {s}");
        tracing::info!("{line}");
        let mut q = self.logs.lock();
        if q.len() >= 80 {
            q.pop_front();
        }
        q.push_back(line);
    }

    // Only static event codes go to the page. Never expose pairing details or error payloads.
    fn event(&self, code: &'static str) {
        let mut q = self.events.lock();
        if q.back().is_some_and(|e| e.1 == code) { return; }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let t = now.max(q.back().map_or(0, |e| e.0 + 1));
        if q.len() >= 32 { q.pop_front(); }
        q.push_back((t, code));
    }

    fn set_phase(&self, code: &'static str, zh: &str) {
        if self.phase.read().0 != code { self.event(code); }
        *self.phase.write() = (code.to_owned(), zh.to_owned());
    }

    fn build_session_config(&self) -> SessionConfig {
        let p = self.prefs.read().clone();
        let w = (p.width.clamp(800, 2560) & !1) as i32;
        let h = (p.height.clamp(480, 1600) & !1) as i32;
        let mm_w = p.width_mm.clamp(120, 420) as i32;
        let mm_h = ((mm_w as f64) * (h as f64) / (w as f64)).round() as i32;
        let probe = probe_tesla_wireless();
        let ssid = if !p.wifi_ssid.trim().is_empty() {
            p.wifi_ssid.trim().to_owned()
        } else {
            probe.wlan_ssid.unwrap_or_default()
        };
        let wifi = if !ssid.is_empty() {
            Some(WifiConfig {
                ssid,
                passphrase: p.wifi_passphrase.clone(),
                security: if p.wifi_passphrase.is_empty() {
                    Iap2WirelessSecurity::None
                } else {
                    Iap2WirelessSecurity::WpaWpa2
                },
                interface: probe.wlan_iface,
            })
        } else {
            None
        };
        SessionConfig {
            device_name: "PlaidBox CarPlay".to_owned(),
            car_label: "Tesla".to_owned(),
            car_icons: Vec::new(),
            screen: ScreenSpec {
                width: w,
                height: h,
                fps: if p.fps >= 50 { 60 } else { 30 },
                physical_mm: (mm_w, mm_h.max(70)),
                safe: Insets::default(),
                rounded_corners: false,
                dock: Dock::Auto,
                touch: TouchMode::Swipe,
                draw_outside_safe: true,
            },
            cluster: None,
            identity: self.identity.clone(),
            pairings: self.pairings.clone(),
            wifi,
            iphone_bluetooth_address: if p.iphone_bt_mac.trim().is_empty() {
                None
            } else {
                Some(p.iphone_bt_mac.trim().to_owned())
            },
            hevc: p.hevc,
            microphone: !p.tesla_bt_audio_bypass,
            buffered_music: !self.vehicle && !p.tesla_bt_audio_bypass,
            speech_without_8_and_16_khz: false,
            right_hand_drive: false,
            join_timeout_millis: 45_000,
        }
    }

    fn restart_supervisors(self: &Arc<Self>) {
        self.selftest.stop();
        self.lan_relay.stop();
        {
            let mut sup = self.supervisors.lock();
            sup.stop_all();
        }
        *self.active_link.write() = None;
        *self.connected_transport.write() = "none".to_owned();
        *self.display_session.lock() = std::sync::Weak::new();
        self.sink.cabin.disconnect();
        self.sink.clear_stream();

        let prefs = self.prefs.read().clone();
        if prefs.mode == "lan_relay" {
            if prefs.upstream_ws_url.trim().is_empty() {
                self.set_phase("LAN_RELAY_WAIT_URL", "局域网桥接模式：请在设置中填入上游接收端 ws:// 地址");
                self.log("局域网桥接模式未配置上游 URL");
            } else {
                self.set_phase("LAN_RELAY_CONNECTING", "正在连接局域网无线 CarPlay 上游接收端...");
                self.log(format!("启动局域网桥接 -> {}", prefs.upstream_ws_url));
                self.lan_relay.start(prefs.upstream_ws_url.clone(), self.sink.clone());
            }
            return;
        }

        let Some(mfi_auth) = self.mfi.authenticator() else {
            self.set_phase("WAIT_MFI", "尚未导入离线 MFi 证书（identity.pk8 + certificate.p7b）");
            self.log("MFi 离线证书未就绪，引擎待机中（支持一键扫描 U 盘或手机扫码导入）");
            return;
        };

        let mut cfg = self.build_session_config();
        *self.limits.lock() = DisplayLimits {configured: cfg.screen.fps, ..Default::default()};
        let mut channel = 0;
        if self.vehicle {
            let Some((addr, wifi, ch))=self.vehicle_wifi.read().clone() else {
                self.set_phase("VEHICLE_BT","等待 iPhone 蓝牙连接…");
                return;
            };
            channel = ch;
            cfg.wifi=Some(wifi);
            cfg.iphone_bluetooth_address=Some(addr);
        }
        let mut sup = self.supervisors.lock();

        // Step 1: Pure-software DirectUsb Wired CarPlay (`auto` or `wired`)
        if prefs.mode == "auto" || prefs.mode == "wired" {
            match cars_platform::usb_host() {
                Ok(usb_host) => {
                    let lockdown_dir = self.data_dir.join("lockdown");
                    let _ = fs::create_dir_all(&lockdown_dir);
                    let pair_records: Arc<cars_usb::PairRecordsFor> = Arc::new(move |udid: Option<&str>| {
                        Ok(Arc::new(DirectPairRecords::new(&lockdown_dir, udid)?) as Arc<dyn PairRecordSource>)
                    });
                    let parts = Arc::new(DirectUsbParts::new(usb_host, pair_records, Some(mfi_auth.clone())));
                    let listener = Arc::new(DaemonAirPlayListener {
                        state: Arc::downgrade(self),
                        transport: "wired_usb",
                    });
                    let sink_kf = self.sink.clone();
                    let wb = WiredBootstrap::new(
                        cfg.clone(),
                        self.sink.clone(),
                        listener,
                        Arc::new(NoPhoneDataTap),
                        WIRED_RETRY_MS,
                        parts,
                        self.host_ids.clone(),
                        Arc::new(move |_| sink_kf.request_keyframe()),
                    );
                    let st_weak = Arc::downgrade(self);
                    wb.set_on_status(Arc::new(move |status| {
                        if let Some(st) = st_weak.upgrade() {
                            let (code, zh) = translate_link_status("有线", &status);
                            st.set_phase(code, &zh);
                            st.log(format!("[有线 USB] {zh}"));
                        }
                    }));
                    let st_weak2 = Arc::downgrade(self);
                    wb.set_on_link(Arc::new(move |lnk| {
                        if let Some(st) = st_weak2.upgrade() {
                            let active = lnk.is_some();
                            if let Some(l) = &lnk {
                                let _ = l.night_mode(st.night_mode.load(Ordering::Acquire));
                            }
                            *st.active_link.write() = lnk;
                            if active {
                                *st.connected_transport.write() = "wired_usb".to_owned();
                                st.set_phase("STREAMING", "有线 USB CarPlay 60fps 投屏中（原车蓝牙音频直通）");
                                st.log("[有线 USB] CarPlay 会话已上线");
                            } else if *st.connected_transport.read() == "wired_usb" {
                                *st.connected_transport.write() = "none".to_owned();
                                st.set_phase("WAIT_CABLE", "等待插入 iPhone 数据线至手套箱 USB 口...");
                            }
                        }
                    }));
                    wb.start();
                    sup.wired = Some(wb);
                    self.set_phase("WAIT_CABLE", "已就绪：请用数据线将 iPhone 插入手套箱 USB 口（零盒子直连）");
                    self.log("Step 1 有线 DirectUsb CarPlay 引擎已启动 (nusb + userspace USBMUX/NCM)");
                }
                Err(e) => {
                    self.log(format!("[有线 USB] 初始化 usbfs 失败: {e}"));
                }
            }
        }

        // Step 2: Pure-software Wireless CarPlay (`auto` or `wireless`)
        if prefs.mode == "auto" || prefs.mode == "wireless" {
            let probe = probe_tesla_wireless();
            // 2A: If BlueZ D-Bus is ready AND Wi-Fi SSID is known, start full WirelessBootstrap (BT iAP2 + AirPlay :7000)
            if (self.bt.has_handoff() || probe.bluez_dbus_ready) && cfg.wifi.is_some() {
                let st_weak_log = Arc::downgrade(self);
                let bt = self.bt.clone();
                let mfi_clone = mfi_auth.clone();
                let last_ip = self.last_iphone.clone();
                let sink_kf = self.sink.clone();
                let mut carplay = WirelessCarPlay::new(&cfg, Arc::new(move |_| sink_kf.request_keyframe()));
                let build = carplay.air_play.clone();
                carplay.air_play = Arc::new(move |config| {
                    let mut air = build(config)?;
                    set_view_areas(&mut air.main);
                    Ok(air)
                });
                let listener = Arc::new(DaemonAirPlayListener {
                    state: Arc::downgrade(self),
                    transport: "wireless",
                });
                let wb = WirelessBootstrap::new(
                    cfg.clone(),
                    self.sink.clone(),
                    listener,
                    Arc::new(NoPhoneDataTap),
                    carplay,
                    WIRELESS_RETRY_MS.min(4_000),
                    Arc::new(move || {
                        let mdns = cars_platform::mdns()?;
                        let pc_net = cars_platform::pc_network();
                        let lg_weak = st_weak_log.clone();
                        let diag: cars_core::Diag = Arc::new(move |m| {
                            if let Some(s) = lg_weak.upgrade() {
                                s.log(format!("[无线] {m}"));
                            }
                        });
                        Ok(Arc::new(DesktopParts::with_platform(
                            Some(mfi_clone.clone()),
                            bt.clone(),
                            mdns,
                            pc_net,
                            OsNetStack::shared(),
                            last_ip.clone(),
                            diag,
                        ).with_wifi_channel(channel)))
                    }),
                );
                let st_weak = Arc::downgrade(self);
                wb.set_on_status(Arc::new(move |status| {
                    if let Some(st) = st_weak.upgrade() {
                        if matches!(status, LinkStatus::Starting) {
                            st.retry_ms.store(0, Ordering::Relaxed);
                            let mut limits = st.limits.lock();
                            limits.info = None;
                            limits.setup = None;
                        }
                        if let LinkStatus::Failed { message, retry_millis } = &status {
                            st.retry_ms.store(*retry_millis, Ordering::Relaxed);
                            if message.contains("No AirPlay TCP") { st.event("TCP_TIMEOUT"); }
                        }
                        let (code, zh) = translate_link_status("无线", &status);
                        if *st.connected_transport.read() == "none" {
                            st.set_phase(code, &zh);
                        }
                        st.log(format!("[无线 CarPlay] {code}"));
                    }
                }));
                let st_weak2 = Arc::downgrade(self);
                wb.set_on_link(Arc::new(move |lnk| {
                    if let Some(st) = st_weak2.upgrade() {
                        let active = lnk.is_some();
                        if let Some(l) = &lnk {
                            let _ = l.night_mode(st.night_mode.load(Ordering::Acquire));
                        }
                        *st.active_link.write() = lnk;
                        if active {
                            *st.connected_transport.write() = "wireless".to_owned();
                            st.set_phase("STREAMING", "无线 CarPlay 会话已建立");
                            st.log("[无线 CarPlay] 无线会话已上线");
                        } else if *st.connected_transport.read() == "wireless" {
                            *st.connected_transport.write() = "none".to_owned();
                            st.sink.clear_stream();
                            st.event("DISCONNECTED");
                            st.set_phase("VEHICLE_BT","等待重新连接");
                        }
                    }
                }));
                let cabin = self.sink.cabin.clone();
                wb.set_new_location(Arc::new(move || Some(position::Provider::new(cabin.clone()))));
                wb.start();
                sup.wireless = Some(wb);
                self.log("Step 2 无线 CarPlay 引擎已启动 (iAP2 + mDNS + AirPlay :7000)");
            } else if let Some(wlan_ip) = probe.wlan_ip.as_deref().and_then(|s| s.parse::<IpAddr>().ok()) {
                if self.vehicle {
                    self.event("PASSIVE");
                    self.log("Vehicle Wi-Fi: passive listener only, iAP2 not started; check BlueZ system bus");
                }
                // 2B: Same-LAN / iPhone Personal Hotspot passive AirPlay :7000 + mDNS responder
                if let Ok(mut air_play) = CarPlayConfig::air_play(&cfg) {
                    air_play.disable_audio_output = prefs.tesla_bt_audio_bypass;
                    air_play.microphone = !self.vehicle && !prefs.tesla_bt_audio_bypass;
                    air_play.microphone_opus = air_play.microphone;
                    let os = OsNetStack::shared();
                    let bind = ScopedAddress::unscoped(wlan_ip);
                    let listener_cb = Arc::new(DaemonAirPlayListener {
                        state: Arc::downgrade(self),
                        transport: "wireless_lan",
                    });
                    let media = CarPlayMediaEngine::new(self.sink.clone() as Arc<dyn MediaSink>, !self.vehicle && !prefs.tesla_bt_audio_bypass);
                    let id = self.identity.clone();
                    let pr = self.pairings.clone();
                    let mf = mfi_auth.clone();
                    let ap_clone = air_play.clone();
                    let os_clone = os.clone();
                    let l = AirPlayListener::new(
                        os.clone(),
                        vec![bind],
                        CarPlayConfig::PORT,
                        Arc::new(move |conn| {
                            AirPlaySession::new(
                                conn,
                                os_clone.clone(),
                                ap_clone.clone(),
                                id.clone(),
                                pr.clone(),
                                Some(mf.clone()),
                                listener_cb.clone(),
                                media.clone(),
                                Arc::new(OsRandom),
                            )
                        }),
                        Arc::new(|_| {}),
                    );
                    if let Ok(bound_port) = l.start() {
                        if let Ok(mdns) = cars_platform::mdns() {
                            let bonjour = DesktopBonjour::new(
                                air_play,
                                self.identity.clone(),
                                vec![bind],
                                cars_core::no_diag(),
                                mdns,
                                os,
                            );
                            if bonjour.start().is_ok() {
                                sup.lan_bonjour = Some(Box::new(bonjour));
                            }
                        }
                        sup.lan_mdns_listener = Some(l);
                        self.log(format!(
                            "Step 2 无线同网 AirPlay 监听已就绪 ({wlan_ip}:{bound_port} + mDNS _airplay._tcp)"
                        ));
                    }
                }
            }
        }
    }
}

struct DaemonAirPlayListener {
    state: std::sync::Weak<AppState>,
    transport: &'static str,
}

impl AirPlaySessionListener for DaemonAirPlayListener {
    fn on_main_display_limit(&self, from_setup: bool, max_fps: Option<u64>) {
        if let Some(st) = self.state.upgrade() {
            let mut limits = st.limits.lock();
            if from_setup { limits.setup = max_fps; } else { limits.info = max_fps; }
            tracing::info!("Display limits: info={:?} setup={:?}", limits.info, limits.setup);
        }
    }

    fn on_video_frame_rendered(&self, _session: &Arc<AirPlaySession>) {
        if let Some(st) = self.state.upgrade() {
            st.event("FRAME_DRAWN");
        }
    }

    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        if let Some(st) = self.state.upgrade() {
            let mut active=st.display_session.lock();
            if active.upgrade().is_some_and(|prev| !Arc::ptr_eq(&prev,session)) { st.sink.cabin.disconnect(); }
            *active=Arc::downgrade(session);
            drop(active);
            st.retry_ms.store(0,Ordering::Relaxed);
            *st.connected_transport.write() = self.transport.to_owned();
            st.set_phase("STREAMING", "CarPlay 会话已建立");
        }
    }

    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        if let Some(st) = self.state.upgrade() {
            let mut active=st.display_session.lock();
            if active.upgrade().is_some_and(|prev| !Arc::ptr_eq(&prev,session)) { return; }
            *active=std::sync::Weak::new();
            drop(active);
            st.sink.cabin.disconnect();
            st.sink.clear_stream();
            if *st.connected_transport.read() == self.transport {
                *st.connected_transport.write() = "none".to_owned();
                st.set_phase("WAIT_CABLE", "CarPlay 会话已断开，等待重新连接...");
            }
        }
    }

    fn on_debug_log(&self, message: &str) {
        if let Some(st) = self.state.upgrade() {
            if message.starts_with("iAP2 Bluetooth control ended TIMED_OUT") {
                st.event("BT_CONTROL_TIMEOUT");
            } else if message.starts_with("airplay control closing reason=peer EOF") {
                st.event("PEER_EOF");
            } else if message.starts_with("airplay control closing reason=control I/O failed") {
                st.event("CONTROL_IO");
            } else if message.starts_with("airplay TEARDOWN types=") {
                st.event("TEARDOWN");
            } else if message.starts_with("wireless handoff ready") {
                st.event("BT_HANDOFF");
            } else if message.starts_with("tunneled iAP2 control failed") {
                st.event("TUNNEL_FAILED");
            }
            st.log(format!("[{}] {message}", self.transport));
        }
    }

    fn on_transport_error(&self, message: &str) {
        if let Some(st) = self.state.upgrade() {
            st.log(format!("[{} 错误] {message}", self.transport));
        }
    }
}

fn translate_link_status(prefix: &str, status: &LinkStatus) -> (&'static str, String) {
    match status {
        LinkStatus::Starting => ("WAIT_CABLE", format!("{prefix}通道监听中，等待 iPhone 连接...")),
        LinkStatus::CallingPhone => ("BT_CALLING", "正在通过蓝牙 iAP2 呼叫已配对的 iPhone...".to_owned()),
        LinkStatus::BluetoothPairing(p) => ("BT_PAIRING", format!("蓝牙配对请求: {p:?}")),
        LinkStatus::Joining { known_phone } => (
            "WIFI_JOINING",
            if *known_phone {
                "iPhone 正在通过 Wi-Fi 接入 AirPlay 通道...".to_owned()
            } else {
                "请在 iPhone 弹窗点击「使用 CarPlay 车载」...".to_owned()
            },
        ),
        LinkStatus::Pairing => ("LOCKDOWN_TRUST", "请解锁 iPhone 并点击弹窗中的「信任此电脑」".to_owned()),
        LinkStatus::ConnectingControl => ("IAP2_MFI_AUTH", "正在执行 iAP2 与离线 MFi 加密签名握手...".to_owned()),
        LinkStatus::Locked { .. } => ("IPHONE_LOCKED", "iPhone 已锁屏，请解锁手机以启动 CarPlay".to_owned()),
        LinkStatus::Failed { message, .. } => ("WAITING", format!("{prefix}等待中: {message}")),
    }
}

fn list_usb_iphones() -> Vec<String> {
    let Ok(host) = cars_platform::usb_host() else {
        return Vec::new();
    };
    let Ok(devs) = host.devices() else {
        return Vec::new();
    };
    devs.into_iter()
        .filter(|d| d.vendor_id == 0x05ac)
        .map(|d| format!("Apple 05ac:{:04x} ({})", d.product_id, d.key))
        .collect()
}

fn load_or_create_airplay_identity(path: &Path) -> AirPlayIdentity {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let (Some(sk_h), Some(pk_h), Some(pid)) = (
                v.get("private_key").and_then(|x| x.as_str()),
                v.get("public_key").and_then(|x| x.as_str()),
                v.get("pairing_id").and_then(|x| x.as_str()),
            ) {
                if let (Ok(sk), Ok(pk)) = (hex::decode(sk_h), hex::decode(pk_h)) {
                    if sk.len() == 32 && pk.len() == 32 {
                        let mut priv_k = [0u8; 32];
                        let mut pub_k = [0u8; 32];
                        priv_k.copy_from_slice(&sk);
                        pub_k.copy_from_slice(&pk);
                        return AirPlayIdentity {
                            private_key: priv_k,
                            public_key: pub_k,
                            pairing_id: pid.to_owned(),
                        };
                    }
                }
            }
        }
    }
    let id = AirPlayIdentity::generate(&OsRandom);
    let obj = serde_json::json!({
        "private_key": hex::encode(id.private_key),
        "public_key": hex::encode(id.public_key),
        "pairing_id": id.pairing_id,
    });
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::write(path, serde_json::to_string_pretty(&obj).unwrap_or_default());
    id
}

fn load_or_create_host_ids(path: &Path) -> HostIds {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let (Some(hid), Some(buid)) = (
                v.get("host_id").and_then(|x| x.as_str()),
                v.get("system_buid").and_then(|x| x.as_str()),
            ) {
                return HostIds {
                    host_id: hid.to_owned(),
                    system_buid: buid.to_owned(),
                };
            }
        }
    }
    let ids = HostIds {
        host_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
        system_buid: uuid::Uuid::new_v4().to_string().to_uppercase(),
    };
    let obj = serde_json::json!({
        "host_id": ids.host_id,
        "system_buid": ids.system_buid,
    });
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let _ = fs::write(path, serde_json::to_string_pretty(&obj).unwrap_or_default());
    ids
}

fn write_heartbeat_and_statusbar(st: &AppState) {
    let _ = fs::create_dir_all(SVC_RUN_DIR);
    let _ = fs::create_dir_all(STATUSBAR_DIR);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let hb = serde_json::json!({
        "app_id": "carplay.native",
        "version": VERSION,
        "pid": std::process::id(),
        "port": CARPLAY_PORT,
        "ts": now,
    });
    let _ = fs::write(HEARTBEAT_FILE, hb.to_string());

    let prefs = st.prefs.read();
    if !prefs.statusbar_visible {
    
        return;
    }
    let vstats = st.sink.stats();
    let mfi = st.mfi.status();
    let (detail, dot, online) = if vstats.stream_active {
        (format!("{}fps", prefs.fps), "green", true)
    } else if st.selftest.is_running() {
        ("自检中".to_owned(), "blue", true)
    } else if mfi.ready {
        ("就绪".to_owned(), "green", true)
    } else {
        ("待证书".to_owned(), "amber", false)
    };
    let subtitle = if vstats.stream_active {
        format!("{} · {} 帧", prefs.mode, vstats.frames_total)
    } else if mfi.ready {
        format!("{} · {}", prefs.mode, mfi.key_type)
    } else {
        "打开 CarPlay 导入离线 MFi 证书".to_owned()
    };
    let sb = serde_json::json!({
        "app_id": "carplay.native",
        "label": "CarPlay",
        "detail": detail,
        "title": "PlaidBox 原生 CarPlay",
        "subtitle": subtitle,
        "nwid": format!("127.0.0.1:{CARPLAY_PORT}"),
        "dot": dot,
        "online": online,
        "theme": "auto",
        "display_mode": "full",
        "anchor": "auto_left",
        "bg_color": "",
        "text_color": "",
        "border_color": "",
        "radius": 16,
        "show_dot": true,
        "updated_at": now.to_string(),
    });
    let tmp = format!("{STATUSBAR_FILE}.tmp.{}", std::process::id());
    if fs::write(&tmp, sb.to_string()).is_ok() {
        let _ = fs::rename(&tmp, STATUSBAR_FILE);
    }
}

// ---------------- HTTP / WebSocket Handlers ----------------

async fn api_status(State(st): State<Arc<AppState>>) -> Json<StatusResponse> {
    let (phase, phase_zh) = st.phase.read().clone();
    Json(StatusResponse {
        ok: true,
        version: VERSION.to_owned(),
        phase,
        phase_zh,
        connected_transport: st.connected_transport.read().clone(),
        selftest_running: st.selftest.is_running(),
        mfi: st.mfi.status(),
        qr_portal: st.mfi.qr_portal_status(),
        video: st.sink.stats(),
        prefs: st.prefs.read().clone(),
        wireless_probe: probe_tesla_wireless(),
        lan_relay: st.lan_relay.status(),
        netns: st.netns_status.read().clone(),
        usb_iphones: list_usb_iphones(),
        logs: st.logs.lock().iter().cloned().collect(),
    })
}

async fn api_mfi_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "mfi": st.mfi.status(),
        "qr_portal": st.mfi.qr_portal_status(),
    }))
}

async fn api_mfi_scan_usb(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    match st.mfi.scan_usb_and_import() {
        Ok((src, mfi)) => {
            st.log(format!("已从 U 盘 ({src}) 自动导入并验签 MFi 证书 ({})", mfi.key_type));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "source": src, "mfi": mfi})))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn api_mfi_upload(State(st): State<Arc<AppState>>, Json(p): Json<UploadMfiPayload>) -> impl IntoResponse {
    let kb = match base64::engine::general_purpose::STANDARD.decode(p.identity_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("私钥解码失败: {e}")}))),
    };
    let cb = match base64::engine::general_purpose::STANDARD.decode(p.certificate_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("证书解码失败: {e}")}))),
    };
    match st.mfi.import_bytes(&kb, &cb) {
        Ok(mfi) => {
            st.log(format!("已通过界面上传并验签离线 MFi 证书 ({})", mfi.key_type));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi})))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

#[derive(Deserialize)]
struct FsListQuery {
    path: Option<String>,
}

async fn api_mfi_fs_list(Query(q): Query<FsListQuery>) -> impl IntoResponse {
    match MfiStore::list_local_fs(q.path.as_deref()) {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

#[derive(Deserialize)]
struct ImportPathsReq {
    key_path: String,
    cert_path: String,
}

async fn api_mfi_import_paths(State(st): State<Arc<AppState>>, Json(req): Json<ImportPathsReq>) -> impl IntoResponse {
    match st.mfi.import_from_paths(&req.key_path, &req.cert_path) {
        Ok(mfi) => {
            st.log(format!("已从车机本地路径导入并验签 MFi 证书 ({})", mfi.key_type));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi})))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

#[derive(Deserialize)]
struct QrToggleReq {
    enable: bool,
}

async fn api_mfi_qr_portal(State(st): State<Arc<AppState>>, Json(req): Json<QrToggleReq>) -> impl IntoResponse {
    if req.enable {
        match st.mfi.start_qr_portal().await {
            Ok(qr) => (StatusCode::OK, Json(serde_json::json!({"ok": true, "qr_portal": qr}))),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e}))),
        }
    } else {
        let qr = st.mfi.stop_qr_portal();
        (StatusCode::OK, Json(serde_json::json!({"ok": true, "qr_portal": qr})))
    }
}

async fn api_prefs_update(State(st): State<Arc<AppState>>, Json(new_prefs): Json<CarPlayPrefs>) -> Json<serde_json::Value> {
    {
        let mut p = st.prefs.write();
        *p = new_prefs.clone();
        p.save(&st.prefs_path);
    }
    st.log(format!(
        "已更新配置: mode={} {}x{}@{}fps dpi={}mm hevc={} bt_bypass={}",
        new_prefs.mode, new_prefs.width, new_prefs.height, new_prefs.fps, new_prefs.width_mm, new_prefs.hevc, new_prefs.tesla_bt_audio_bypass
    ));
    st.restart_supervisors();
    write_heartbeat_and_statusbar(&st);
    Json(serde_json::json!({"ok": true, "prefs": new_prefs}))
}

#[derive(Deserialize)]
struct ActionReq {
    action: String,
    #[serde(default)]
    dark: Option<bool>,
}

async fn api_control(State(st): State<Arc<AppState>>, Json(req): Json<ActionReq>) -> Json<serde_json::Value> {
    if req.action != "restart" { return Json(serde_json::json!({"ok":false})); }
    match req.action.as_str() {
        "restart" => {
            if *st.connected_transport.read() != "none" {
                return Json(serde_json::json!({"ok":false}));
            }
            *st.vehicle_wifi.write()=None;
            st.restart_supervisors();
        }
        "keyframe" => {
            st.sink.request_keyframe();
        }
        "night_mode" => {
            if let Some(d) = req.dark {
                st.night_mode.store(d, Ordering::Release);
                if let Some(lnk) = st.active_link.read().as_ref() {
                    let _ = lnk.night_mode(d);
                }
            }
        }
        other => dispatch_key_action(&st, other),
    }
    Json(serde_json::json!({"ok": true}))
}

async fn api_selftest_start(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    st.lan_relay.stop();
    {
        let mut sup = st.supervisors.lock();
        sup.stop_all();
    }
    let st_log = Arc::downgrade(&st);
    let res = st.selftest.start(
        st.sink.clone(),
        st.active_link.clone(),
        Arc::new(move |m| {
            if let Some(s) = st_log.upgrade() {
                s.log(m);
            }
        }),
    );
    match res {
        Ok(()) => {
            *st.connected_transport.write() = "selftest".to_owned();
            st.set_phase("SELFTEST", "[自检模式] 正在运行真实 AirPlay ChaCha20 H.264 加密回路自检");
            (StatusCode::OK, Json(serde_json::json!({"ok": true})))
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn api_selftest_stop(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    st.selftest.stop();
    st.restart_supervisors();
    Json(serde_json::json!({"ok": true}))
}

async fn api_bt_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let probe = probe_tesla_wireless();
    let (adapter_alias, devices) = if probe.bluez_dbus_ready {
        st.bt.list_devices().await.unwrap_or_default()
    } else {
        (None, Vec::new())
    };
    Json(serde_json::json!({
        "ok": true,
        "probe": probe,
        "adapter_alias": adapter_alias,
        "devices": devices,
    }))
}

#[derive(Deserialize)]
struct BtEnableReq {
    #[serde(default)]
    uart_tty: Option<String>,
}

async fn api_bt_enable(State(st): State<Arc<AppState>>, Json(req): Json<BtEnableReq>) -> impl IntoResponse {
    let tty = req.uart_tty.or_else(|| {
        let u = st.prefs.read().uart_bt_tty.clone();
        if u.is_empty() { None } else { Some(u) }
    });
    match tokio::task::spawn_blocking(move || ensure_isolated_bluez(tty.as_deref())).await {
        Ok(Ok(msg)) => {
            st.log(format!("[无线蓝牙] {msg}"));
            st.restart_supervisors();
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "message": msg})))
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

async fn api_bt_scan(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    match st.bt.trigger_scan(12).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

#[derive(Deserialize)]
struct BtMacReq {
    address: String,
}

async fn api_bt_pair(State(st): State<Arc<AppState>>, Json(req): Json<BtMacReq>) -> impl IntoResponse {
    match st.bt.pair_device(&req.address).await {
        Ok(()) => {
            {
                let mut p = st.prefs.write();
                p.iphone_bt_mac = req.address.clone();
                p.save(&st.prefs_path);
            }
            st.log(format!("[无线蓝牙] 已配对并绑定 iPhone {}", req.address));
            st.restart_supervisors();
            (StatusCode::OK, Json(serde_json::json!({"ok": true})))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(st): State<Arc<AppState>>) -> impl IntoResponse {
    ws.max_message_size(65536).on_upgrade(move |socket| {
        eprintln!("CarPlay: WebApp socket connected");
        handle_ws(socket, st)
    })
}

#[derive(Deserialize)]
struct WsTouchContact {
    slot: i32,
    state: String,
    x: f64,
    y: f64,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsClientMsg {
    Touch { contacts: Vec<WsTouchContact> },
    NightMode { dark: bool },
    Key { action: String },
    RequestKeyframe,
    FrameDrawn { id: u32 },
    ViewArea { id: u32, index: usize },
    Cabin { id: u32, mic: bool, gps: bool, native: bool },
    Viewport { width: u32, height: u32, fps: Option<u32>, width_mm: Option<u32> },
}

fn dispatch_key_action(st: &AppState, action: &str) {
    let Some(lnk) = st.active_link.read().clone() else { return };
    let ctrl = lnk.control();
    match action {
        "home" => ctrl.knob(KnobInput { home: true, ..Default::default() }, true),
        "back" => ctrl.knob(KnobInput { back: true, ..Default::default() }, true),
        "select" | "knob_select" => ctrl.knob(KnobInput { select: true, ..Default::default() }, true),
        "knob_left" => ctrl.knob(KnobInput { wheel: -1, ..Default::default() }, true),
        "knob_right" => ctrl.knob(KnobInput { wheel: 1, ..Default::default() }, true),
        "siri" => ctrl.voice_assistant(),
        "play_pause" => ctrl.media(MediaKey::PlayPause),
        "next" => ctrl.media(MediaKey::Next),
        "prev" => ctrl.media(MediaKey::Previous),
        _ => {}
    }
}

async fn handle_ws(socket: WebSocket, st: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = st.sink.subscribe();

    // Immediately send current codec config + cached IDR frame and ask iPhone for fresh IDR
    let _ = sender.send(Message::Binary(st.sink.screen_marker())).await;
    let _ = sender.send(Message::Binary(st.sink.area_packet())).await;
    let _ = sender.send(Message::Binary(st.sink.codec_packet())).await;
    if let Some(idr) = st.sink.cached_idr_packet() {
        let _ = sender.send(Message::Binary(idr)).await;
    }
    st.sink.request_keyframe();

    let send_state = Arc::downgrade(&st);
    let send_task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(pkt) => {
                    if sender.send(Message::Binary(pkt)).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(st) = send_state.upgrade() {
                        st.event("WS_LAG");
                        if sender.send(Message::Binary(st.sink.screen_marker())).await.is_err() { break; }
                        if sender.send(Message::Binary(st.sink.area_packet())).await.is_err() { break; }
                        st.sink.request_keyframe();
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Chromium may go away before the final pointerup. Never release on a replacement link.
    let page = st.sink.cabin.new_page();
    let mut last_area = None;
    let mut held: Option<(std::sync::Weak<dyn PhoneLink>, Vec<TouchPoint>)> = None;
    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(txt) = msg {
            if st.lan_relay.status().active {
                st.lan_relay.send_control_json(txt.to_string());
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<WsClientMsg>(&txt) {
                match parsed {
                    WsClientMsg::Touch { contacts } => {
                        if let Some(lnk) = st.active_link.read().clone() {
                            let pts: Vec<TouchPoint> = contacts
                                .into_iter()
                                .map(|c| TouchPoint {
                                    id: c.slot,
                                    x: c.x.clamp(0.0, 1.0),
                                    y: c.y.clamp(0.0, 1.0),
                                    down: c.state != "up",
                                })
                                .collect();
                            if !pts.is_empty() {
                                lnk.control().touch(&pts);
                                held = pts.iter().any(|p| p.down).then(|| (Arc::downgrade(&lnk), pts));
                            }
                        }
                    }
                    WsClientMsg::NightMode { dark } => {
                        st.night_mode.store(dark, Ordering::Release);
                        if let Some(lnk) = st.active_link.read().clone() {
                            let _ = lnk.night_mode(dark);
                        }
                    }
                    WsClientMsg::Key { action } => dispatch_key_action(&st, &action),
                    WsClientMsg::RequestKeyframe => st.sink.request_keyframe(),
                    WsClientMsg::FrameDrawn { id } => st.sink.frame_drawn(id),
                    WsClientMsg::Cabin { id,mic,gps,native } => {
                        let session=st.display_session.lock();
                        if !mic && !gps && !native {
                            st.sink.cabin.release(page);
                        } else if session.upgrade().is_some() && st.sink.has_drawn(id) {
                            st.sink.cabin.grant(page,mic,gps,native);
                        }
                    }
                    WsClientMsg::ViewArea {id,index} => {
                        if !st.sink.has_drawn(id) || held.is_some() { continue; }
                        if last_area.is_some_and(|t:std::time::Instant| t.elapsed()<Duration::from_millis(250)) { continue; }
                        let Some(session)=st.display_session.lock().upgrade() else {continue};
                        if !session.area_updates() || index>=session.display_regions().len() {continue;}
                        last_area=Some(std::time::Instant::now());
                        tokio::task::spawn_blocking(move ||session.show_view_area(index));
                    }
                    WsClientMsg::Viewport { width, height, fps, width_mm } => {
                        let mut p = st.prefs.write();
                        let w = (width.clamp(800, 2560)) & !1;
                        let h = (height.clamp(480, 1600)) & !1;
                        if w != p.width || h != p.height || fps.is_some_and(|f| f != p.fps) || width_mm.is_some_and(|m| m != p.width_mm) {
                            p.width = w;
                            p.height = h;
                            if let Some(f) = fps { p.fps = f; }
                            if let Some(m) = width_mm { p.width_mm = m; }
                            p.save(&st.prefs_path);
                        }
                    }
                }
            }
        }
    }

    st.sink.cabin.release(page);
    if let Some((owner, mut pts)) = held {
        if let Some(link) = owner.upgrade() {
            let same = st.active_link.read().as_ref().is_some_and(|active| Arc::ptr_eq(&link, active));
            if same {
                pts.retain(|p| p.down);
                for point in &mut pts { point.down = false; }
                link.control().touch(&pts);
            }
        }
    }
    send_task.abort();
}

// Custom tower/hyper connector adapter feeding multi-netns accepted streams into axum Router
async fn serve_multi_netns(app: Router, mut rx: mpsc::Receiver<(tokio::net::TcpStream, SocketAddr)>) {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use tower::Service as _;

    while let Some((stream, _peer)) = rx.recv().await {
        let tower_service = app.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let hyper_svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                let mut svc = tower_service.clone();
                async move { svc.call(req).await }
            });
            let _ = Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(io, hyper_svc)
                .await;
        });
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let role=args.get(1).map(String::as_str).unwrap_or("");
    if role=="--position-reader" {
        let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            tokio::spawn(cabin::focus::serve());
            let _=position::reader().await;
        });
        return;
    }
    if role=="--vehicle-lease" {
        if let Err(e)=vehicle_sap::lease_worker(){eprintln!("Vehicle Wi-Fi: DHCP worker: {e}");std::process::exit(1);}
        return;
    }
    if matches!(role,"--vehicle"|"--vehicle-bt"|"--vehicle-sap") {
        // Real-car build: no QEMU command-line gate. Vehicle roles are only
        // selected by explicit argv, and the two privileged D-Bus users are
        // split by the original chpst launcher (vehicle_sap::launcher).
        if role=="--vehicle" { eprintln!("Vehicle launcher: {}",vehicle_sap::launcher()); std::process::exit(2); }
        if role=="--vehicle-sap" {
            let rt=tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let _=rt.block_on(vehicle_sap::serve());
            return;
        }
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{VERSION}");
        return;
    }
    if role!="--vehicle-bt" || std::env::var_os("CARPLAY_BROWSER_FD").is_none() {
        eprintln!("Start with the installed vehicle service");
        std::process::exit(2);
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async_main());
}

async fn async_main() {
    let data_dir = PathBuf::from(std::env::var("CARPLAY_DATA_DIR").unwrap_or_else(|_| DATA_DIR.to_owned()));
    let _ = fs::create_dir_all(&data_dir);
    let prefs_path = data_dir.join("prefs.json");
    let mut prefs = CarPlayPrefs::load(&prefs_path);
    prefs.mode="wireless".to_owned();
    prefs.tesla_bt_audio_bypass=false;
    prefs.hevc=false;
    let mfi = MfiStore::new(data_dir.join("offline-mfi"));

    let identity = load_or_create_airplay_identity(&data_dir.join("airplay_identity.json"));
    let host_ids = load_or_create_host_ids(&data_dir.join("lockdown_host_ids.json"));
    let pairings = paired_phones::load(&data_dir).expect("unable to load paired phones");
    let netns_status = Arc::new(RwLock::new(NetnsStatus::default()));
    let bt = TeslaBluezBluetooth::new(tokio::runtime::Handle::current());

    let state = Arc::new(AppState {
        data_dir,
        prefs_path,
        prefs: RwLock::new(prefs),
        vehicle: true,
        vehicle_alias: RwLock::new(None),
        vehicle_wifi: RwLock::new(None),
        mfi: mfi.clone(),
        sink: WebCodecsMediaSink::new(),
        active_link: Arc::new(RwLock::new(None)),
        connected_transport: RwLock::new("none".to_owned()),
        phase: RwLock::new(("BOOTING".to_owned(), "PlaidBox CarPlay 引擎初始化中...".to_owned())),
        logs: Mutex::new(VecDeque::with_capacity(80)),
        limits: Mutex::new(DisplayLimits::default()),
        display_session: Mutex::new(std::sync::Weak::new()),
        retry_ms: std::sync::atomic::AtomicU64::new(0),
        events: Mutex::new(VecDeque::with_capacity(32)),
        netns_status: netns_status.clone(),
        bt,
        lan_relay: UpstreamRelay::new(),
        selftest: LiveSelfTest::new(),
        supervisors: Mutex::new(RunningSupervisors::empty()),
        identity,
        pairings,
        host_ids,
        last_iphone: Arc::new(Mutex::new(None)),
        night_mode: AtomicBool::new(true),
    });

    // Hot-reload supervisors whenever MFi certificates are imported/updated
    let st_weak = Arc::downgrade(&state);
    mfi.set_on_reload(Arc::new(move || {
        if let Some(st) = st_weak.upgrade() {
            st.restart_supervisors();
        }
    }));

    state.log(format!(
        "PlaidBox carplay-d v{VERSION} 启动 (pid={} port=:{CARPLAY_PORT})",
        std::process::id()
    ));
    state.restart_supervisors();
    if state.vehicle {
        let st = state.clone();
        tokio::spawn(async move {
            if vehicle_sap::follow(st.clone()).await.is_err() {
                st.sink.cabin.shutdown();
                eprintln!("Vehicle Wi-Fi control channel closed");
                std::process::exit(1);
            }
        });
    }
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/api/status", get(browser_status))
        .route("/api/control", post(api_control))
        .layer(axum::middleware::from_fn(cors_middleware))
        .with_state(state.clone());

    let (tx, rx) = mpsc::channel(256);
    if let Err(e) = spawn_multi_netns_acceptor(CARPLAY_PORT, tx, netns_status) {
        eprintln!("[carplay-d] FATAL bind 127.0.0.1:{CARPLAY_PORT}: {e}");
        std::process::exit(1);
    }

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("listen for SIGTERM");
    tokio::select! {
        _ = term.recv() => {}
        _ = serve_multi_netns(app, rx) => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    state.sink.cabin.shutdown();
    state.mfi.stop_qr_portal();
    state.selftest.stop();
    state.lan_relay.stop();
    state.supervisors.lock().stop_all();

}

async fn browser_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let stats=st.sink.stats();
    let session=st.display_session.lock().upgrade();
    let regions=session.as_ref().map(|s|s.display_regions()).unwrap_or_default();
    let initial=session.as_ref().map_or(0,|s|s.initial_region());
    let cabin=st.sink.cabin.status();
    Json(serde_json::json!({
        "ok": true,
        "phase": st.phase.read().0.clone(),
        "events": st.events.lock().clone(),
        "connected_transport": st.connected_transport.read().clone(),
        "adapter_alias": st.vehicle_alias.read().clone(),
        "mfi": {"ready": st.mfi.status().ready},
        "audio": st.sink.audio_stats(),
        "cabin": cabin, "regions": regions,"initial_region":initial,"area_updates":session.as_ref().is_some_and(|s|s.area_updates()), "retry_ms":st.retry_ms.load(Ordering::Relaxed),
        "version":VERSION,
        "wifi_channel": st.vehicle_wifi.read().as_ref().map(|v|v.2),
        "limits": &*st.limits.lock(),
        "area_request": session.as_ref().and_then(|s|s.area_request()).map(|(seq,index,status)|
            serde_json::json!({"seq":seq,"index":index,"status":status})),
        "screen": st.sink.screen_stats(),
        "video": {"stream_active":stats.stream_active,"frames_total":stats.frames_total,
                  "keyframes_total":stats.keyframes_total},
        "selftest_running":false,
        "netns": st.netns_status.read().clone()
    }))
}
const APP_ORIGIN:&str="http://127.0.0.1:29941";
async fn cors_middleware(req: Request, next: Next) -> axum::response::Response {
    use axum::http::{HeaderValue, header::*};
    let origin=req.headers().get(ORIGIN);
    if req.headers().get(HOST).and_then(|x| x.to_str().ok())!=Some("127.0.0.1:49530") ||
       (origin.is_some() && origin.and_then(|x| x.to_str().ok())!=Some(APP_ORIGIN)) ||
       (origin.is_none() && (req.method()!=Method::GET || req.uri().path()!="/api/status")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut resp=if req.method()==Method::OPTIONS { StatusCode::NO_CONTENT.into_response() }
                 else { next.run(req).await };
    let headers=resp.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN,HeaderValue::from_static(APP_ORIGIN));
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS,HeaderValue::from_static("GET, POST, OPTIONS"));
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS,HeaderValue::from_static("Content-Type"));
    headers.insert(CACHE_CONTROL,HeaderValue::from_static("no-store"));
    resp
}
