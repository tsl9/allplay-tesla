// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/config/DesktopConfig.kt, io/github/numberonebot/chairplay/config/ConfigFiles.kt, io/github/numberonebot/chairplay/config/SettingsFile.kt, io/github/numberonebot/chairplay/config/AppDefaults.kt, io/github/numberonebot/chairplay/config/DisplaySettings.kt).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use cars_iap2::Iap2WirelessSecurity;
use toml::{Table, Value};

use crate::stores;

pub(crate) const APP_DIR: &str = "cars";
pub(crate) const CONFIG_FILE: &str = "config.toml";
pub(crate) const MFI_DIR: &str = "mfi";
pub(crate) const DEFAULT_DEVICE_NAME: &str = "cars";
const DEFAULT_WIDTH_PX: u32 = 1280;
pub(crate) const FPS_RANGE: std::ops::RangeInclusive<u32> = 30..=60;
const DEFAULT_WIDTH_MM: u32 = 200;
const MAX_DEVICE_NAME_BYTES: usize = 63;
const MAX_SSID_BYTES: usize = 32;
const DEFAULT_CLUSTER_WIDTH_MM: u32 = 292;
const SECTIONS: [&str; 8] = ["screen", "cluster", "wifi", "bluetooth", "mfi", "audio", "video", "hud"];
const KEYS: [&str; 28] = [
    "device_name",
    "transport",
    "screen.width",
    "screen.height",
    "screen.fps",
    "screen.physical_width_mm",
    "screen.physical_height_mm",
    "screen.right_hand_drive",
    "screen.night_mode",
    "cluster.enabled",
    "cluster.width",
    "cluster.height",
    "cluster.physical_width_mm",
    "cluster.physical_height_mm",
    "wifi.ssid",
    "wifi.passphrase",
    "wifi.security",
    "wifi.interface",
    "bluetooth.iphone_address",
    "mfi.directory",
    "mfi.ch341",
    "audio.output",
    "audio.input",
    "audio.microphone",
    "audio.buffered_music",
    "audio.clear_navigation_voice",
    "video.hevc",
    "hud.enabled",
];

pub(crate) fn default_config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join(APP_DIR))
}

pub(crate) trait Choice: Copy + PartialEq + 'static {
    const ALL: &'static [Self];
    fn key(self) -> &'static str;

    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        Self::ALL.iter().copied().find(|choice| choice.key() == text)
    }

    fn keys() -> String {
        let keys: Vec<&str> = Self::ALL.iter().map(|choice| choice.key()).collect();
        match keys.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            _ => keys.join(""),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Transport {
    #[default]
    Auto,
    Wired,
    Wireless,
}

impl Choice for Transport {
    const ALL: &'static [Self] = &[Self::Auto, Self::Wired, Self::Wireless];

    fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Wired => "wired",
            Self::Wireless => "wireless",
        }
    }
}

/// `system` follows the system's dark mode; `phone` sends nothing and leaves it to the iPhone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NightMode {
    #[default]
    System,
    Light,
    Dark,
    Phone,
}

impl Choice for NightMode {
    const ALL: &'static [Self] = &[Self::System, Self::Light, Self::Dark, Self::Phone];

    fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
            Self::Phone => "phone",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WifiSecurity {
    #[default]
    Wpa2,
    Wpa3Transition,
    Open,
}

impl WifiSecurity {
    pub(crate) fn to_iap2(self) -> Iap2WirelessSecurity {
        match self {
            Self::Wpa2 => Iap2WirelessSecurity::WpaWpa2,
            Self::Wpa3Transition => Iap2WirelessSecurity::Wpa3Transition,
            Self::Open => Iap2WirelessSecurity::None,
        }
    }
}

impl Choice for WifiSecurity {
    const ALL: &'static [Self] = &[Self::Wpa2, Self::Wpa3Transition, Self::Open];

    fn key(self) -> &'static str {
        match self {
            Self::Wpa2 => "wpa2",
            Self::Wpa3Transition => "wpa3-transition",
            Self::Open => "open",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenConfig {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: u32,
    pub(crate) physical_width_mm: Option<u32>,
    pub(crate) physical_height_mm: Option<u32>,
    pub(crate) right_hand_drive: bool,
    pub(crate) night_mode: NightMode,
}

impl Default for ScreenConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 60,
            physical_width_mm: None,
            physical_height_mm: None,
            right_hand_drive: false,
            night_mode: NightMode::System,
        }
    }
}

impl ScreenConfig {
    /// A side left out follows the other through the picture's aspect ratio; with neither given, both follow the
    /// default screen's pixel density, so the default 1280x720 picture is 200 mm wide.
    pub(crate) fn physical_mm(&self) -> (u32, u32) {
        let (width, height) = (f64::from(self.width.max(1)), f64::from(self.height.max(1)));
        let scaled = |mm: u32, to: f64, from: f64| ((f64::from(mm) * to / from).round() as u32).max(1);
        match (self.physical_width_mm, self.physical_height_mm) {
            (Some(width_mm), Some(height_mm)) => (width_mm, height_mm),
            (Some(width_mm), None) => (width_mm, scaled(width_mm, height, width)),
            (None, Some(height_mm)) => (scaled(height_mm, width, height), height_mm),
            (None, None) => (
                scaled(DEFAULT_WIDTH_MM, width, f64::from(DEFAULT_WIDTH_PX)),
                scaled(DEFAULT_WIDTH_MM, height, f64::from(DEFAULT_WIDTH_PX)),
            ),
        }
    }
}

/// The instrument cluster screen (Apple's AltScreen) the iPhone draws for behind the steering wheel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClusterConfig {
    pub(crate) enabled: bool,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) physical_width_mm: Option<u32>,
    pub(crate) physical_height_mm: Option<u32>,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            width: 1440,
            height: 540,
            physical_width_mm: None,
            physical_height_mm: None,
        }
    }
}

impl ClusterConfig {
    /// A side left out follows the other through the picture's aspect ratio; with neither given, the cluster is
    /// 292 mm wide, as Audi's 12.3-inch panel.
    pub(crate) fn physical_mm(&self) -> (u32, u32) {
        let (width, height) = (f64::from(self.width.max(1)), f64::from(self.height.max(1)));
        let scaled = |mm: u32, to: f64, from: f64| ((f64::from(mm) * to / from).round() as u32).max(1);
        match (self.physical_width_mm, self.physical_height_mm) {
            (Some(width_mm), Some(height_mm)) => (width_mm, height_mm),
            (None, Some(height_mm)) => (scaled(height_mm, width, height), height_mm),
            (width_mm, None) => {
                let width_mm = width_mm.unwrap_or(DEFAULT_CLUSTER_WIDTH_MM);
                (width_mm, scaled(width_mm, height, width))
            }
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct WifiConfig {
    /// None while wifi.ssid is blank: no wireless CarPlay.
    pub(crate) ssid: Option<String>,
    pub(crate) passphrase: String,
    pub(crate) security: WifiSecurity,
    pub(crate) interface: Option<String>,
}

impl fmt::Debug for WifiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WifiConfig")
            .field("ssid", &self.ssid)
            .field(
                "passphrase",
                &if self.passphrase.is_empty() { "" } else { "<redacted>" },
            )
            .field("security", &self.security)
            .field("interface", &self.interface)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BluetoothConfig {
    pub(crate) iphone_address: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MfiConfig {
    /// None is `<config dir>/mfi`.
    pub(crate) directory: Option<PathBuf>,
    pub(crate) ch341: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioConfig {
    /// None is the system default device.
    pub(crate) output: Option<String>,
    pub(crate) input: Option<String>,
    pub(crate) microphone: bool,
    pub(crate) buffered_music: bool,
    pub(crate) clear_navigation_voice: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            output: None,
            input: None,
            microphone: true,
            buffered_music: true,
            clear_navigation_voice: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct VideoConfig {
    pub(crate) hevc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HudConfig {
    pub(crate) enabled: bool,
}

impl Default for HudConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) device_name: String,
    pub(crate) transport: Transport,
    pub(crate) screen: ScreenConfig,
    pub(crate) cluster: ClusterConfig,
    pub(crate) wifi: WifiConfig,
    pub(crate) bluetooth: BluetoothConfig,
    pub(crate) mfi: MfiConfig,
    pub(crate) audio: AudioConfig,
    pub(crate) video: VideoConfig,
    pub(crate) hud: HudConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_name: DEFAULT_DEVICE_NAME.to_owned(),
            transport: Transport::Auto,
            screen: ScreenConfig::default(),
            cluster: ClusterConfig::default(),
            wifi: WifiConfig::default(),
            bluetooth: BluetoothConfig::default(),
            mfi: MfiConfig::default(),
            audio: AudioConfig::default(),
            video: VideoConfig::default(),
            hud: HudConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfigError {
    pub(crate) problems: Vec<String>,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.problems.join("\n"))
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// HEVC is offered to the iPhone only when the build can decode it (the ffmpeg feature).
    pub(crate) fn hevc_honored(&self, ffmpeg_available: bool) -> bool {
        self.video.hevc && ffmpeg_available
    }

    pub(crate) fn mfi_directory(&self, config_dir: &Path) -> PathBuf {
        self.mfi.directory.clone().unwrap_or_else(|| config_dir.join(MFI_DIR))
    }

    pub(crate) fn parse(text: &str) -> Result<Self, ConfigError> {
        let table: Table = text.parse().map_err(|error: toml::de::Error| ConfigError {
            problems: vec![syntax_problem(text, &error)],
        })?;
        let mut reader = Reader::new(&table);
        let config = reader.read();
        if reader.problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError {
                problems: reader.problems,
            })
        }
    }

    /// Every setting written out, the passphrase included: for the config file only, never for a log.
    pub(crate) fn to_toml(&self) -> String {
        let mut root = Table::new();
        root.insert("device_name".into(), Value::String(self.device_name.clone()));
        root.insert("transport".into(), choice(self.transport));

        let mut screen = Table::new();
        screen.insert("width".into(), int(self.screen.width));
        screen.insert("height".into(), int(self.screen.height));
        screen.insert("fps".into(), int(self.screen.fps));
        if let Some(width_mm) = self.screen.physical_width_mm {
            screen.insert("physical_width_mm".into(), int(width_mm));
        }
        if let Some(height_mm) = self.screen.physical_height_mm {
            screen.insert("physical_height_mm".into(), int(height_mm));
        }
        screen.insert("right_hand_drive".into(), Value::Boolean(self.screen.right_hand_drive));
        screen.insert("night_mode".into(), choice(self.screen.night_mode));
        root.insert("screen".into(), Value::Table(screen));

        let mut cluster = Table::new();
        cluster.insert("enabled".into(), Value::Boolean(self.cluster.enabled));
        cluster.insert("width".into(), int(self.cluster.width));
        cluster.insert("height".into(), int(self.cluster.height));
        if let Some(width_mm) = self.cluster.physical_width_mm {
            cluster.insert("physical_width_mm".into(), int(width_mm));
        }
        if let Some(height_mm) = self.cluster.physical_height_mm {
            cluster.insert("physical_height_mm".into(), int(height_mm));
        }
        root.insert("cluster".into(), Value::Table(cluster));

        let mut wifi = Table::new();
        wifi.insert("ssid".into(), optional(&self.wifi.ssid));
        wifi.insert("passphrase".into(), Value::String(self.wifi.passphrase.clone()));
        wifi.insert("security".into(), choice(self.wifi.security));
        wifi.insert("interface".into(), optional(&self.wifi.interface));
        root.insert("wifi".into(), Value::Table(wifi));

        let mut bluetooth = Table::new();
        bluetooth.insert("iphone_address".into(), optional(&self.bluetooth.iphone_address));
        root.insert("bluetooth".into(), Value::Table(bluetooth));

        let mut mfi = Table::new();
        let directory = self
            .mfi
            .directory
            .as_ref()
            .map(|dir| dir.to_string_lossy().into_owned());
        mfi.insert("directory".into(), optional(&directory));
        mfi.insert("ch341".into(), Value::Boolean(self.mfi.ch341));
        root.insert("mfi".into(), Value::Table(mfi));

        let mut audio = Table::new();
        audio.insert("output".into(), optional(&self.audio.output));
        audio.insert("input".into(), optional(&self.audio.input));
        audio.insert("microphone".into(), Value::Boolean(self.audio.microphone));
        audio.insert("buffered_music".into(), Value::Boolean(self.audio.buffered_music));
        audio.insert(
            "clear_navigation_voice".into(),
            Value::Boolean(self.audio.clear_navigation_voice),
        );
        root.insert("audio".into(), Value::Table(audio));

        let mut video = Table::new();
        video.insert("hevc".into(), Value::Boolean(self.video.hevc));
        root.insert("video".into(), Value::Table(video));

        let mut hud = Table::new();
        hud.insert("enabled".into(), Value::Boolean(self.hud.enabled));
        root.insert("hud".into(), Value::Table(hud));

        root.to_string()
    }

    /// The config at `path`, written first with every setting commented at its default when it is not there yet.
    pub(crate) fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        let text = match std::fs::read(path) {
            Ok(bytes) => {
                String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{} is not UTF-8 text", path.display()))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                stores::write_private_file(path, DEFAULT_CONFIG_TEXT.as_bytes())
                    .map_err(|error| anyhow::anyhow!("{} could not be written: {error}", path.display()))?;
                tracing::info!("wrote the default settings to {}", path.display());
                DEFAULT_CONFIG_TEXT.to_owned()
            }
            Err(error) => anyhow::bail!("{} could not be read: {error}", path.display()),
        };
        Self::parse(&text).map_err(|error| {
            let lines: Vec<String> = error
                .problems
                .iter()
                .map(|problem| format!("{}: {problem}", path.display()))
                .collect();
            anyhow::anyhow!(lines.join("\n"))
        })
    }

    pub(crate) fn summary(&self) -> String {
        let (width_mm, height_mm) = self.screen.physical_mm();
        let cluster = if self.cluster.enabled {
            let (width_mm, height_mm) = self.cluster.physical_mm();
            format!(
                "{}x{} px, {width_mm}x{height_mm} mm",
                self.cluster.width, self.cluster.height
            )
        } else {
            "off".to_owned()
        };
        format!(
            "device \"{}\", transport {}, display {}x{} px, {}x{} mm, {} fps, cluster {cluster}",
            self.device_name,
            self.transport.key(),
            self.screen.width,
            self.screen.height,
            width_mm,
            height_mm,
            self.screen.fps,
        )
    }
}

pub(crate) fn valid_dimension(pixels: u32) -> bool {
    pixels > 0 && pixels.is_multiple_of(2)
}

fn int(value: u32) -> Value {
    Value::Integer(i64::from(value))
}

fn choice<T: Choice>(value: T) -> Value {
    Value::String(value.key().to_owned())
}

fn optional(value: &Option<String>) -> Value {
    Value::String(value.clone().unwrap_or_default())
}

/// The line of a TOML syntax error and the parser's message, without the parser's quote of the line, which can hold
/// the Wi-Fi passphrase.
fn syntax_problem(text: &str, error: &toml::de::Error) -> String {
    let line = error
        .span()
        .map(|span| text.get(..span.start).unwrap_or(text).matches('\n').count() + 1);
    let message = error.message().trim_end();
    let hint = if message.contains("escape") || message.contains("unicode") {
        " (write Windows paths in single quotes or with forward slashes)"
    } else {
        ""
    };
    match line {
        Some(line) => format!("line {line}: {message}{hint}"),
        None => format!("{message}{hint}"),
    }
}

struct Reader<'a> {
    values: BTreeMap<String, &'a Value>,
    problems: Vec<String>,
}

impl<'a> Reader<'a> {
    fn new(root: &'a Table) -> Self {
        let mut values = BTreeMap::new();
        let mut problems = Vec::new();
        for (key, value) in root {
            if SECTIONS.contains(&key.as_str()) {
                match value {
                    Value::Table(section) => {
                        for (inner, value) in section {
                            values.insert(format!("{key}.{inner}"), value);
                        }
                    }
                    _ => problems.push(format!("{key} must be a section, written [{key}]")),
                }
            } else {
                values.insert(key.clone(), value);
            }
        }
        for key in values.keys() {
            if !KEYS.contains(&key.as_str()) {
                problems.push(format!("{key} is not a setting cars knows"));
            }
        }
        Self { values, problems }
    }

    fn read(&mut self) -> Config {
        let defaults = Config::default();

        let device_name = self
            .text("device_name", false)
            .and_then(blank_to_none)
            .unwrap_or_else(|| defaults.device_name.clone());
        if device_name.len() > MAX_DEVICE_NAME_BYTES || device_name.chars().any(char::is_control) {
            self.problems.push(format!(
                "device_name must be at most {MAX_DEVICE_NAME_BYTES} bytes of UTF-8 without control characters, not \"{}\"",
                device_name.escape_debug()
            ));
        }
        let transport = self.choice("transport").unwrap_or(defaults.transport);

        let width = self.even("screen.width").unwrap_or(defaults.screen.width);
        let height = self.even("screen.height").unwrap_or(defaults.screen.height);
        let fps = self.number("screen.fps").unwrap_or(defaults.screen.fps);
        if !FPS_RANGE.contains(&fps) {
            self.problems
                .push(format!("screen.fps must be between 30 and 60, not {fps}"));
        }
        let physical_width_mm = self.positive("screen.physical_width_mm");
        let physical_height_mm = self.positive("screen.physical_height_mm");
        let right_hand_drive = self
            .boolean("screen.right_hand_drive")
            .unwrap_or(defaults.screen.right_hand_drive);
        let night_mode = self.choice("screen.night_mode").unwrap_or(defaults.screen.night_mode);

        let cluster = ClusterConfig {
            enabled: self.boolean("cluster.enabled").unwrap_or(defaults.cluster.enabled),
            width: self.even("cluster.width").unwrap_or(defaults.cluster.width),
            height: self.even("cluster.height").unwrap_or(defaults.cluster.height),
            physical_width_mm: self.positive("cluster.physical_width_mm"),
            physical_height_mm: self.positive("cluster.physical_height_mm"),
        };

        let ssid = self.text("wifi.ssid", false).filter(|ssid| !ssid.trim().is_empty());
        let passphrase = self.text("wifi.passphrase", true).unwrap_or_default();
        let security = self.choice("wifi.security").unwrap_or(defaults.wifi.security);
        let interface = self.text("wifi.interface", false).and_then(blank_to_none);
        if let Some(ssid) = &ssid {
            if ssid.len() > MAX_SSID_BYTES {
                self.problems
                    .push(format!("wifi.ssid must be at most {MAX_SSID_BYTES} bytes of UTF-8"));
            }
            if security != WifiSecurity::Open && !valid_passphrase(&passphrase) {
                self.problems.push(format!(
                    "wifi.passphrase must be 8 to 63 characters (or 64 hexadecimal digits) for {}",
                    security.key()
                ));
            }
        }

        let iphone_address = self.text("bluetooth.iphone_address", false).and_then(blank_to_none);
        if let Some(address) = &iphone_address
            && !valid_bluetooth_address(address)
        {
            self.problems.push(format!(
                "bluetooth.iphone_address must be written like AA:BB:CC:DD:EE:FF, not \"{}\"",
                address.escape_debug()
            ));
        }

        let directory = self
            .text("mfi.directory", false)
            .and_then(blank_to_none)
            .map(PathBuf::from);
        let ch341 = self.boolean("mfi.ch341").unwrap_or(defaults.mfi.ch341);

        let output = self.text("audio.output", false).and_then(device_name_or_default);
        let input = self.text("audio.input", false).and_then(device_name_or_default);
        let microphone = self.boolean("audio.microphone").unwrap_or(defaults.audio.microphone);
        let buffered_music = self
            .boolean("audio.buffered_music")
            .unwrap_or(defaults.audio.buffered_music);
        let clear_navigation_voice = self
            .boolean("audio.clear_navigation_voice")
            .unwrap_or(defaults.audio.clear_navigation_voice);

        let hevc = self.boolean("video.hevc").unwrap_or(defaults.video.hevc);
        let hud = self.boolean("hud.enabled").unwrap_or(defaults.hud.enabled);

        Config {
            device_name,
            transport,
            screen: ScreenConfig {
                width,
                height,
                fps,
                physical_width_mm,
                physical_height_mm,
                right_hand_drive,
                night_mode,
            },
            cluster,
            wifi: WifiConfig {
                ssid,
                passphrase,
                security,
                interface,
            },
            bluetooth: BluetoothConfig { iphone_address },
            mfi: MfiConfig { directory, ch341 },
            audio: AudioConfig {
                output,
                input,
                microphone,
                buffered_music,
                clear_navigation_voice,
            },
            video: VideoConfig { hevc },
            hud: HudConfig { enabled: hud },
        }
    }

    fn text(&mut self, key: &str, secret: bool) -> Option<String> {
        match self.values.get(key)? {
            Value::String(text) => Some(text.clone()),
            _ if secret => {
                self.problems.push(format!("{key} must be text in quotes"));
                None
            }
            other => {
                self.problems.push(format!("{key} must be text in quotes, not {other}"));
                None
            }
        }
    }

    fn boolean(&mut self, key: &str) -> Option<bool> {
        match self.values.get(key)? {
            Value::Boolean(value) => Some(*value),
            other => {
                self.problems.push(format!("{key} must be true or false, not {other}"));
                None
            }
        }
    }

    fn number(&mut self, key: &str) -> Option<u32> {
        match self.values.get(key)? {
            Value::Integer(value) => match u32::try_from(*value) {
                Ok(value) => Some(value),
                Err(_) => {
                    self.problems.push(format!(
                        "{key} must be a whole number from 0 to {}, not {value}",
                        u32::MAX
                    ));
                    None
                }
            },
            other => {
                self.problems.push(format!("{key} must be a whole number, not {other}"));
                None
            }
        }
    }

    fn positive(&mut self, key: &str) -> Option<u32> {
        let value = self.number(key)?;
        if value == 0 {
            self.problems
                .push(format!("{key} must be a positive whole number, not 0"));
            return None;
        }
        Some(value)
    }

    fn even(&mut self, key: &str) -> Option<u32> {
        let value = self.number(key)?;
        if !valid_dimension(value) {
            self.problems
                .push(format!("{key} must be a positive even number, not {value}"));
            return None;
        }
        Some(value)
    }

    fn choice<T: Choice>(&mut self, key: &str) -> Option<T> {
        let text = self.text(key, false)?;
        let parsed = T::parse(&text);
        if parsed.is_none() {
            self.problems.push(format!(
                "{key} must be one of {}, not \"{}\"",
                T::keys(),
                text.escape_debug()
            ));
        }
        parsed
    }
}

fn blank_to_none(text: String) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn device_name_or_default(text: String) -> Option<String> {
    blank_to_none(text).filter(|name| !name.eq_ignore_ascii_case("default"))
}

pub(crate) fn valid_passphrase(passphrase: &str) -> bool {
    let length = passphrase.chars().count();
    (8..=63).contains(&length) || (passphrase.len() == 64 && passphrase.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn valid_bluetooth_address(address: &str) -> bool {
    let parts: Vec<&str> = address.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(crate) const DEFAULT_CONFIG_TEXT: &str = r#"# cars settings. Every setting is shown commented out at its default:
# remove the leading # and change the value to set it. Restart cars after editing.
# Write Windows paths in single quotes ('C:\Users\me\mfi') or with forward slashes.

# The car's name on the iPhone, at most 63 bytes.
#device_name = "cars"

# How the iPhone connects: auto, wired or wireless.
#transport = "auto"

[screen]
# cars --size 720x1920 --fps 30 --physical-size 112x300 overrides these for one run.
# The CarPlay picture in pixels, even numbers.
#width = 1280
#height = 720
# Frames per second, from 30 to 60.
#fps = 60
# The screen's physical size in millimetres, from which iOS picks its scale.
# Without either, both follow the picture at 200 mm per 1280 pixels; with one,
# the other follows the picture's aspect ratio. For example:
# physical_width_mm = 200
# physical_height_mm = 113
# Right-hand drive puts CarPlay's dock and controls on the right.
#right_hand_drive = false
# Night mode: system follows the system's dark mode, light and dark stay so,
# phone leaves it to the iPhone.
#night_mode = "system"

[cluster]
# The instrument cluster screen behind the steering wheel (Apple's AltScreen):
# the iPhone draws a map with turn-by-turn guidance for it, shown in a second
# window. cars --cluster=off or --cluster-size 1280x480 overrides these for one run.
#enabled = true
# Its picture in pixels, even numbers.
#width = 1440
#height = 540
# Its physical size in millimetres; without either it is 292 mm wide, and with
# one the other follows the picture's aspect ratio. For example:
# physical_width_mm = 292
# physical_height_mm = 110

[wifi]
# The network the iPhone joins for wireless CarPlay. Blank uses the Wi-Fi
# network this computer is on, with its saved password (from the keychain on
# macOS, which asks first); `cars wifi` shows which. Set ssid and passphrase
# to choose the network yourself.
#ssid = ""
#passphrase = ""
# wpa2, wpa3-transition or open; found by itself while ssid is blank.
#security = "wpa2"
# The network interface the iPhone reaches cars on; blank picks one.
#interface = ""

[bluetooth]
# The iPhone's Bluetooth address, like AA:BB:CC:DD:EE:FF; blank calls the phones
# paired with this computer until one answers. `cars devices` lists them.
#iphone_address = ""

[mfi]
# The folder holding identity.pk8 and certificate.p7b; blank is the mfi folder
# next to this file.
#directory = ""
# Use an MFi coprocessor on a CH341 USB adapter instead of key files.
#ch341 = false

[audio]
# Device names as `cars devices` lists them; blank is the system default.
#output = ""
#input = ""
# Offer the iPhone this computer's microphone for calls and Siri.
#microphone = true
# Let apps send music ahead, so short Wi-Fi gaps do not interrupt it.
#buffered_music = true
# Over USB the iPhone can send navigation prompts and Siri's replies as 8 kHz
# phone-quality audio. Stop offering 8 and 16 kHz for them so it picks a higher
# rate. Experimental: if prompts go silent, turn it off. Applies at the next
# connection.
#clear_navigation_voice = false

[video]
# Let the iPhone send H.265; honored only in builds with the ffmpeg feature.
#hevc = false

[hud]
# A small always-on-top window with the next turn while the iPhone navigates.
# cars --hud or --no-hud overrides this for one run.
#enabled = true
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stores::tests::TempDir;

    fn uncommented_defaults() -> String {
        DEFAULT_CONFIG_TEXT
            .lines()
            .map(|line| match line.strip_prefix('#') {
                Some(rest) if !rest.starts_with(' ') && !rest.is_empty() => rest,
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn problems(text: &str) -> Vec<String> {
        Config::parse(text).unwrap_err().problems
    }

    #[test]
    fn the_default_file_reads_as_the_defaults() {
        assert_eq!(Config::parse(DEFAULT_CONFIG_TEXT).unwrap(), Config::default());
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn every_commented_value_is_the_default() {
        let text = uncommented_defaults();
        assert!(text.contains("\nfps = 60\n"));
        assert_eq!(Config::parse(&text).unwrap(), Config::default());
    }

    #[test]
    fn every_setting_is_in_the_default_file() {
        let text = uncommented_defaults();
        let table: Table = text.parse().unwrap();
        let reader = Reader::new(&table);
        for key in KEYS {
            if let Some((_, name)) = key.split_once('.')
                && name.starts_with("physical_")
            {
                assert!(DEFAULT_CONFIG_TEXT.contains(&format!("# {name}")), "{key}");
                continue;
            }
            assert!(reader.values.contains_key(key), "{key}");
        }
    }

    #[test]
    fn round_trip_keeps_every_setting() {
        let config = Config {
            device_name: "Living Room".into(),
            transport: Transport::Wireless,
            screen: ScreenConfig {
                width: 1920,
                height: 720,
                fps: 30,
                physical_width_mm: Some(310),
                physical_height_mm: Some(116),
                right_hand_drive: true,
                night_mode: NightMode::Phone,
            },
            cluster: ClusterConfig {
                enabled: false,
                width: 1280,
                height: 480,
                physical_width_mm: Some(250),
                physical_height_mm: Some(94),
            },
            wifi: WifiConfig {
                ssid: Some("Car \"Hotspot\"".into()),
                passphrase: "correct horse".into(),
                security: WifiSecurity::Wpa3Transition,
                interface: Some("en0".into()),
            },
            bluetooth: BluetoothConfig {
                iphone_address: Some("AA:BB:CC:DD:EE:FF".into()),
            },
            mfi: MfiConfig {
                directory: Some(PathBuf::from(r"C:\Users\me\mfi")),
                ch341: true,
            },
            audio: AudioConfig {
                output: Some("Speakers".into()),
                input: Some("USB Mic".into()),
                microphone: false,
                buffered_music: false,
                clear_navigation_voice: true,
            },
            video: VideoConfig { hevc: true },
            hud: HudConfig { enabled: false },
        };
        let text = config.to_toml();
        assert_eq!(Config::parse(&text).unwrap(), config);
        assert_eq!(Config::parse(&Config::default().to_toml()).unwrap(), Config::default());
    }

    #[test]
    fn first_run_writes_the_commented_defaults() {
        let dir = TempDir::new();
        let path = dir.path().join("nested").join(CONFIG_FILE);
        let config = Config::load_or_create(&path).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_CONFIG_TEXT);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn an_existing_file_is_read_and_left_alone() {
        let dir = TempDir::new();
        let path = dir.path().join(CONFIG_FILE);
        std::fs::write(&path, "device_name = \"Truck\"\n[screen]\nfps = 30\n").unwrap();
        let config = Config::load_or_create(&path).unwrap();
        assert_eq!(config.device_name, "Truck");
        assert_eq!(config.screen.fps, 30);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "device_name = \"Truck\"\n[screen]\nfps = 30\n"
        );
    }

    #[test]
    fn load_errors_name_the_file_and_the_key() {
        let dir = TempDir::new();
        let path = dir.path().join(CONFIG_FILE);
        std::fs::write(&path, "[screen]\nfps = 90\n").unwrap();
        let message = Config::load_or_create(&path).unwrap_err().to_string();
        assert_eq!(
            message,
            format!("{}: screen.fps must be between 30 and 60, not 90", path.display())
        );
    }

    #[test]
    fn validation_names_the_key() {
        assert_eq!(
            problems("[screen]\nfps = 90"),
            ["screen.fps must be between 30 and 60, not 90"]
        );
        assert_eq!(
            problems("[screen]\nwidth = 1281"),
            ["screen.width must be a positive even number, not 1281"]
        );
        assert_eq!(
            problems("[screen]\nheight = 0"),
            ["screen.height must be a positive even number, not 0"]
        );
        assert_eq!(
            problems("[screen]\nwidth = -2"),
            [format!(
                "screen.width must be a whole number from 0 to {}, not -2",
                u32::MAX
            )]
        );
        assert_eq!(
            problems("[screen]\nwidth = \"wide\""),
            ["screen.width must be a whole number, not \"wide\""]
        );
        assert_eq!(
            problems("[screen]\nphysical_width_mm = 0"),
            ["screen.physical_width_mm must be a positive whole number, not 0"]
        );
        assert_eq!(
            problems("[screen]\nright_hand_drive = 1"),
            ["screen.right_hand_drive must be true or false, not 1"]
        );
        assert_eq!(
            problems("[screen]\nnight_mode = \"auto\""),
            ["screen.night_mode must be one of system, light, dark or phone, not \"auto\""]
        );
        assert_eq!(
            problems("transport = \"usb\""),
            ["transport must be one of auto, wired or wireless, not \"usb\""]
        );
        assert_eq!(
            problems("[wifi]\nssid = \"Car\"\nsecurity = \"wep\"\npassphrase = \"longenough\""),
            ["wifi.security must be one of wpa2, wpa3-transition or open, not \"wep\""]
        );
        assert_eq!(
            problems("[bluetooth]\niphone_address = \"AA:BB:CC\""),
            ["bluetooth.iphone_address must be written like AA:BB:CC:DD:EE:FF, not \"AA:BB:CC\""]
        );
        assert_eq!(
            problems(&format!("device_name = \"{}\"", "x".repeat(64))),
            [format!(
                "device_name must be at most 63 bytes of UTF-8 without control characters, not \"{}\"",
                "x".repeat(64)
            )]
        );
        assert_eq!(
            problems("[screen]\nwidht = 1280"),
            ["screen.widht is not a setting cars knows"]
        );
        assert_eq!(problems("screen = 1"), ["screen must be a section, written [screen]"]);
        assert_eq!(
            problems("[video]\nhevc = \"yes\""),
            ["video.hevc must be true or false, not \"yes\""]
        );
    }

    #[test]
    fn every_problem_is_reported() {
        assert_eq!(
            problems("transport = \"usb\"\n[screen]\nfps = 10\n[audio]\nmicrophone = \"no\""),
            [
                "transport must be one of auto, wired or wireless, not \"usb\"",
                "screen.fps must be between 30 and 60, not 10",
                "audio.microphone must be true or false, not \"no\"",
            ]
        );
    }

    #[test]
    fn passphrase_problems_never_quote_it() {
        let secret = "short";
        let text = format!("[wifi]\nssid = \"Car\"\npassphrase = \"{secret}\"");
        let found = problems(&text);
        assert_eq!(
            found,
            ["wifi.passphrase must be 8 to 63 characters (or 64 hexadecimal digits) for wpa2"]
        );
        let found = problems("[wifi]\npassphrase = 12345678");
        assert_eq!(found, ["wifi.passphrase must be text in quotes"]);
        let unterminated = "[wifi]\npassphrase = \"s3cret-Pass\n";
        let found = problems(unterminated);
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("line 2: "), "{}", found[0]);
        assert!(!found[0].contains("s3cret"), "{}", found[0]);
    }

    #[test]
    fn open_networks_and_blank_ssids_need_no_passphrase() {
        let open = Config::parse("[wifi]\nssid = \"Car\"\nsecurity = \"open\"").unwrap();
        assert_eq!(open.wifi.ssid.as_deref(), Some("Car"));
        assert_eq!(open.wifi.security.to_iap2(), Iap2WirelessSecurity::None);
        let blank = Config::parse("[wifi]\nssid = \"  \"\npassphrase = \"x\"").unwrap();
        assert_eq!(blank.wifi.ssid, None);
        let hex = format!("[wifi]\nssid = \"Car\"\npassphrase = \"{}\"", "ab".repeat(32));
        assert!(Config::parse(&hex).is_ok());
    }

    #[test]
    fn windows_paths_in_double_quotes_get_a_hint() {
        let found = problems("[mfi]\ndirectory = \"C:\\Users\\me\"");
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("line 2: "), "{}", found[0]);
        assert!(found[0].contains("single quotes"), "{}", found[0]);
        let single = Config::parse("[mfi]\ndirectory = 'C:\\Users\\me'").unwrap();
        assert_eq!(single.mfi.directory, Some(PathBuf::from("C:\\Users\\me")));
    }

    #[test]
    fn derived_values() {
        let config = Config::default();
        assert_eq!(config.screen.physical_mm(), (200, 113));
        let dir = Path::new("/config/cars");
        assert_eq!(config.mfi_directory(dir), dir.join("mfi"));
        assert!(!config.hevc_honored(true));
        let hevc = Config::parse("[video]\nhevc = true").unwrap();
        assert!(hevc.hevc_honored(true));
        assert!(!hevc.hevc_honored(false));
        let audio = Config::parse("[audio]\noutput = \"Default\"\ninput = \" USB Mic \"").unwrap();
        assert_eq!(audio.audio.output, None);
        assert_eq!(audio.audio.input.as_deref(), Some("USB Mic"));
    }

    #[test]
    fn the_physical_size_follows_the_default_density_or_the_aspect_ratio() {
        let mm = |text: &str| Config::parse(text).unwrap().screen.physical_mm();
        assert_eq!(mm("[screen]\nwidth = 1280\nheight = 720"), (200, 113));
        assert_eq!(mm("[screen]\nwidth = 720\nheight = 1920"), (113, 300));
        assert_eq!(mm("[screen]\nwidth = 800\nheight = 480"), (125, 75));
        assert_eq!(mm("[screen]\nphysical_width_mm = 150"), (150, 84));
        assert_eq!(mm("[screen]\nphysical_height_mm = 90"), (160, 90));
        assert_eq!(
            mm("[screen]\nphysical_width_mm = 150\nphysical_height_mm = 90"),
            (150, 90)
        );
    }

    #[test]
    fn the_cluster_is_on_at_1440_by_540_and_292_mm_wide_unless_set() {
        let cluster = |text: &str| Config::parse(text).unwrap().cluster;
        assert_eq!(cluster(""), ClusterConfig::default());
        assert!(cluster("").enabled);
        assert_eq!(cluster("").physical_mm(), (292, 110));
        assert!(!cluster("[cluster]\nenabled = false").enabled);
        let small = cluster("[cluster]\nwidth = 1280\nheight = 480");
        assert_eq!(
            (small.width, small.height, small.physical_mm()),
            (1280, 480, (292, 110))
        );
        assert_eq!(cluster("[cluster]\nphysical_height_mm = 100").physical_mm(), (267, 100));
        assert_eq!(
            problems("[cluster]\nwidth = 1441"),
            ["cluster.width must be a positive even number, not 1441"]
        );
        assert_eq!(
            problems("[cluster]\nphysical_width_mm = 0"),
            ["cluster.physical_width_mm must be a positive whole number, not 0"]
        );
        assert!(Config::default().summary().ends_with("cluster 1440x540 px, 292x110 mm"));
    }

    #[test]
    fn debug_hides_the_passphrase() {
        let config = Config::parse("[wifi]\nssid = \"Car\"\npassphrase = \"s3cret-Pass\"").unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains("s3cret-Pass"));
        assert!(shown.contains("<redacted>"));
        assert!(!config.summary().contains("s3cret-Pass"));
    }
}
