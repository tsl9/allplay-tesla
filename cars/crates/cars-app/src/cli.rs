// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/Commands.kt).
#![allow(dead_code)]

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use cars_platform::PairedDevice;
use cars_platform::bluetooth::select::is_phone;
use cars_usb::UsbDeviceInfo;
use clap::{Parser, Subcommand};

use crate::config::{self, ClusterConfig, ScreenConfig, Transport};
use crate::logging::LogLevel;

pub(crate) const APPLE_VENDOR_ID: u16 = 0x05ac;

#[derive(Debug, Parser)]
#[command(name = "cars", about = "A desktop CarPlay receiver", disable_version_flag = true)]
pub(crate) struct Cli {
    /// Show a test picture in the window without an iPhone.
    #[arg(long, global = true)]
    pub(crate) demo: bool,

    /// How the iPhone connects, over the config file's transport.
    #[arg(long, value_enum, global = true)]
    pub(crate) transport: Option<Transport>,

    /// The CarPlay picture in pixels for this run, over the config file's [screen] size, like 720x1920.
    #[arg(long, value_name = "WxH", value_parser = parse_pixels, global = true)]
    pub(crate) size: Option<(u32, u32)>,

    /// Frames per second for this run, from 30 to 60.
    #[arg(long, value_name = "N", value_parser = parse_fps, global = true)]
    pub(crate) fps: Option<u32>,

    /// The screen's physical size in millimetres for this run, like 112x300; without it, --size follows 200 mm per
    /// 1280 pixels.
    #[arg(long, value_name = "WxH", value_parser = parse_millimetres, global = true)]
    pub(crate) physical_size: Option<(u32, u32)>,

    /// Offer the iPhone the instrument cluster screen and show it in a second window, over the config file's
    /// [cluster] enabled; --cluster=off leaves it out.
    #[arg(long, value_name = "on|off", num_args = 0..=1, require_equals = true, default_missing_value = "on",
        value_parser = parse_switch, global = true)]
    pub(crate) cluster: Option<bool>,

    /// The instrument cluster's picture in pixels for this run, like 1280x480; turns the cluster on.
    #[arg(long, value_name = "WxH", value_parser = parse_pixels, global = true)]
    pub(crate) cluster_size: Option<(u32, u32)>,

    /// Show the HUD, a small always-on-top window with the next turn while the iPhone navigates, over the config
    /// file's [hud] enabled.
    #[arg(long, overrides_with = "no_hud", global = true)]
    pub(crate) hud: bool,

    /// Do not show the HUD for this run.
    #[arg(long, overrides_with = "hud", global = true)]
    pub(crate) no_hud: bool,

    /// Write the phone's data as JSON lines to FILE, or to stdout with -.
    ///
    /// One object per line and per change: {"event": ..., "time_ms": ..., ...} where event is route (with the
    /// next maneuver, distances, roads and arrival), lanes, now_playing, artwork (data_base64 holds the image),
    /// call, communications, power or cleared (the session ended). Field names are snake_case, enumerations are
    /// lowercase snake_case strings and missing values are null. The log goes to stderr, so stdout carries only
    /// these lines.
    #[arg(long, value_name = "FILE", global = true)]
    pub(crate) data_json: Option<PathBuf>,

    /// The config file; its folder also holds the keys, pairings and logs.
    #[arg(long, value_name = "FILE", global = true)]
    pub(crate) config: Option<PathBuf>,

    /// How much the log tells; without it, RUST_LOG or info.
    #[arg(long, value_enum, value_name = "LEVEL", global = true)]
    pub(crate) log_level: Option<LogLevel>,

    /// Print the version and the attributions.
    #[arg(short = 'V', long)]
    pub(crate) version: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Subcommand)]
pub(crate) enum Command {
    /// Run the receiver (the default).
    Run,
    /// List the iPhones on USB, the phones paired over Bluetooth, and the audio devices.
    Devices,
    /// Show the Wi-Fi network wireless CarPlay hands the iPhone while [wifi] ssid is blank, without its password.
    Wifi,
}

impl Cli {
    pub(crate) fn command_or_run(&self) -> Command {
        self.command.unwrap_or(Command::Run)
    }

    pub(crate) fn config_path(&self) -> anyhow::Result<PathBuf> {
        match &self.config {
            Some(path) => Ok(path.clone()),
            None => config::default_config_dir()
                .map(|dir| dir.join(config::CONFIG_FILE))
                .ok_or_else(|| anyhow::anyhow!("this system has no config folder; pass --config <FILE>")),
        }
    }

    pub(crate) fn config_dir(&self) -> anyhow::Result<PathBuf> {
        let path = self.config_path()?;
        Ok(match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
            _ => Path::new(".").to_owned(),
        })
    }

    pub(crate) fn transport_or(&self, configured: Transport) -> Transport {
        self.transport.unwrap_or(configured)
    }

    pub(crate) fn hud_or(&self, configured: bool) -> bool {
        match (self.hud, self.no_hud) {
            (_, true) => false,
            (true, _) => true,
            _ => configured,
        }
    }

    pub(crate) fn screen_overrides(&self) -> ScreenOverrides {
        ScreenOverrides {
            size: self.size,
            fps: self.fps,
            physical_mm: self.physical_size,
        }
    }

    pub(crate) fn cluster_overrides(&self) -> ClusterOverrides {
        ClusterOverrides {
            enabled: self.cluster,
            size: self.cluster_size,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClusterOverrides {
    pub(crate) enabled: Option<bool>,
    pub(crate) size: Option<(u32, u32)>,
}

impl ClusterOverrides {
    pub(crate) fn apply(&self, cluster: &mut ClusterConfig) {
        if let Some((width, height)) = self.size {
            cluster.enabled = true;
            cluster.width = width;
            cluster.height = height;
        }
        if let Some(enabled) = self.enabled {
            cluster.enabled = enabled;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScreenOverrides {
    pub(crate) size: Option<(u32, u32)>,
    pub(crate) fps: Option<u32>,
    pub(crate) physical_mm: Option<(u32, u32)>,
}

impl ScreenOverrides {
    pub(crate) fn apply(&self, screen: &mut ScreenConfig) {
        if let Some((width, height)) = self.size {
            screen.width = width;
            screen.height = height;
            screen.physical_width_mm = None;
            screen.physical_height_mm = None;
        }
        if let Some((width_mm, height_mm)) = self.physical_mm {
            screen.physical_width_mm = Some(width_mm);
            screen.physical_height_mm = Some(height_mm);
        }
        if let Some(fps) = self.fps {
            screen.fps = fps;
        }
    }
}

fn parse_pair(text: &str) -> Option<(u32, u32)> {
    let (width, height) = text.trim().split_once(['x', 'X', '×'])?;
    Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
}

fn parse_pixels(text: &str) -> Result<(u32, u32), String> {
    let (width, height) = parse_pair(text)
        .ok_or_else(|| format!("write the size as width x height in pixels, like 1280x720, not \"{text}\""))?;
    for (side, value) in [("width", width), ("height", height)] {
        if !config::valid_dimension(value) {
            return Err(format!("the {side} must be a positive even number, not {value}"));
        }
    }
    Ok((width, height))
}

fn parse_switch(text: &str) -> Result<bool, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => Ok(true),
        "off" | "false" | "no" => Ok(false),
        _ => Err(format!("write on or off, not \"{text}\"")),
    }
}

fn parse_millimetres(text: &str) -> Result<(u32, u32), String> {
    let (width, height) = parse_pair(text).ok_or_else(|| {
        format!("write the size as width x height in whole millimetres, like 200x113, not \"{text}\"")
    })?;
    for (side, value) in [("width", width), ("height", height)] {
        if value == 0 {
            return Err(format!(
                "the {side} must be a positive whole number of millimetres, not 0"
            ));
        }
    }
    Ok((width, height))
}

fn parse_fps(text: &str) -> Result<u32, String> {
    let range = config::FPS_RANGE;
    text.trim()
        .parse()
        .ok()
        .filter(|fps| range.contains(fps))
        .ok_or_else(|| {
            format!(
                "must be a whole number from {} to {}, not \"{text}\"",
                range.start(),
                range.end()
            )
        })
}

pub(crate) fn version_text() -> String {
    let mut text = format!("cars {}\n", env!("CARGO_PKG_VERSION"));
    for line in crate::ATTRIBUTION {
        text.push_str(line);
        text.push('\n');
    }
    text
}

pub(crate) trait DeviceSources {
    fn usb_devices(&self) -> Result<Vec<UsbDeviceInfo>, String>;
    fn paired_devices(&self) -> Result<Vec<PairedDevice>, String>;
    fn audio_outputs(&self) -> Result<Vec<String>, String>;
    fn audio_inputs(&self) -> Result<Vec<String>, String>;
}

pub(crate) struct SystemDevices;

impl DeviceSources for SystemDevices {
    fn usb_devices(&self) -> Result<Vec<UsbDeviceInfo>, String> {
        let host = cars_platform::usb_host().map_err(|error| error.to_string())?;
        host.devices().map_err(|error| error.to_string())
    }

    fn paired_devices(&self) -> Result<Vec<PairedDevice>, String> {
        let bluetooth = cars_platform::bluetooth().map_err(|error| error.to_string())?;
        bluetooth.paired_devices().map_err(|error| error.to_string())
    }

    fn audio_outputs(&self) -> Result<Vec<String>, String> {
        Err("audio device listing is not available in this build".into())
    }

    fn audio_inputs(&self) -> Result<Vec<String>, String> {
        Err("audio device listing is not available in this build".into())
    }
}

pub(crate) fn is_iphone(device: &UsbDeviceInfo) -> bool {
    device.vendor_id == APPLE_VENDOR_ID && device.product_id & 0xff00 == 0x1200
}

pub(crate) fn list_devices(out: &mut dyn Write, sources: &dyn DeviceSources) -> io::Result<()> {
    writeln!(out, "iPhones on USB:")?;
    match sources.usb_devices() {
        Ok(devices) => {
            let iphones: Vec<&UsbDeviceInfo> = devices.iter().filter(|device| is_iphone(device)).collect();
            if iphones.is_empty() {
                writeln!(out, "  none")?;
            }
            for device in iphones {
                write!(out, "  {:04x}:{:04x}", device.vendor_id, device.product_id)?;
                if let Some(serial) = &device.serial {
                    write!(out, "  {serial}")?;
                }
                writeln!(out, "  ({})", device.key)?;
            }
        }
        Err(error) => writeln!(out, "  unavailable: {error}")?,
    }

    writeln!(out, "phones paired over Bluetooth:")?;
    match sources.paired_devices() {
        Ok(devices) => {
            let phones: Vec<&PairedDevice> = devices.iter().filter(|device| is_phone(device)).collect();
            if phones.is_empty() {
                writeln!(out, "  none")?;
            }
            for phone in phones {
                let connected = if phone.connected { "  connected" } else { "" };
                writeln!(
                    out,
                    "  {}  class=0x{:06X}  {}{connected}",
                    phone.address, phone.class_of_device, phone.name
                )?;
            }
        }
        Err(error) => writeln!(out, "  unavailable: {error}")?,
    }

    for (title, names) in [
        ("audio outputs:", sources.audio_outputs()),
        ("audio inputs:", sources.audio_inputs()),
    ] {
        writeln!(out, "{title}")?;
        match names {
            Ok(names) if names.is_empty() => writeln!(out, "  none")?,
            Ok(names) => {
                for name in names {
                    writeln!(out, "  {name}")?;
                }
            }
            Err(error) => writeln!(out, "  unavailable: {error}")?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn run_is_the_default() {
        let cli = parse(&["cars"]);
        assert_eq!(cli.command_or_run(), Command::Run);
        assert!(!cli.demo && !cli.version);
        assert_eq!(cli.transport, None);
        assert_eq!(cli.log_level, None);
        assert_eq!(parse(&["cars", "run"]).command_or_run(), Command::Run);
        assert_eq!(parse(&["cars", "devices"]).command_or_run(), Command::Devices);
        assert_eq!(parse(&["cars", "wifi"]).command_or_run(), Command::Wifi);
    }

    #[test]
    fn flags_parse_before_or_after_the_command() {
        let cli = parse(&[
            "cars",
            "--demo",
            "--transport",
            "wired",
            "--config",
            "/tmp/cars/config.toml",
            "--log-level",
            "debug",
        ]);
        assert!(cli.demo);
        assert_eq!(cli.transport, Some(Transport::Wired));
        assert_eq!(cli.transport_or(Transport::Wireless), Transport::Wired);
        assert_eq!(cli.log_level, Some(LogLevel::Debug));
        assert_eq!(cli.config_path().unwrap(), PathBuf::from("/tmp/cars/config.toml"));
        assert_eq!(cli.config_dir().unwrap(), PathBuf::from("/tmp/cars"));

        let after = parse(&["cars", "run", "--transport", "wireless", "--log-level", "warn"]);
        assert_eq!(after.transport, Some(Transport::Wireless));
        assert_eq!(after.log_level, Some(LogLevel::Warning));
        assert_eq!(parse(&["cars"]).transport_or(Transport::Auto), Transport::Auto);
    }

    #[test]
    fn bad_values_are_refused() {
        assert!(Cli::try_parse_from(["cars", "--transport", "usb"]).is_err());
        assert!(Cli::try_parse_from(["cars", "--log-level", "loud"]).is_err());
        assert!(Cli::try_parse_from(["cars", "fly"]).is_err());
    }

    #[test]
    fn screen_flags_parse_with_any_times_sign() {
        let cli = parse(&[
            "cars",
            "--size",
            "720x1920",
            "--fps",
            "30",
            "run",
            "--physical-size",
            "112X300",
        ]);
        assert_eq!(cli.size, Some((720, 1920)));
        assert_eq!(cli.fps, Some(30));
        assert_eq!(cli.physical_size, Some((112, 300)));
        assert_eq!(parse(&["cars", "--size", "1920×720"]).size, Some((1920, 720)));
        assert_eq!(parse(&["cars", "--size", " 800 x 480 "]).size, Some((800, 480)));
        let bare = parse(&["cars"]);
        assert_eq!(bare.screen_overrides(), ScreenOverrides::default());
    }

    fn refusal(args: &[&str]) -> String {
        Cli::try_parse_from(args).unwrap_err().to_string()
    }

    #[test]
    fn screen_flags_follow_the_config_rules() {
        assert!(
            refusal(&["cars", "--size", "1281x720"]).contains("the width must be a positive even number, not 1281")
        );
        assert!(refusal(&["cars", "--size", "1280x0"]).contains("the height must be a positive even number, not 0"));
        assert!(refusal(&["cars", "--size", "1280"]).contains("like 1280x720"));
        assert!(refusal(&["cars", "--size=-2x720"]).contains("like 1280x720"));
        assert!(refusal(&["cars", "--size", "wide"]).contains("--size"));
        assert!(refusal(&["cars", "--fps", "90"]).contains("from 30 to 60, not \"90\""));
        assert!(refusal(&["cars", "--fps", "29"]).contains("from 30 to 60"));
        assert!(Cli::try_parse_from(["cars", "--fps", "60"]).is_ok());
        assert!(refusal(&["cars", "--physical-size", "0x100"]).contains("the width must be a positive whole number"));
        assert!(refusal(&["cars", "--physical-size", "112.5x300"]).contains("whole millimetres"));
    }

    #[test]
    fn screen_flags_win_over_the_config() {
        let configured = config::Config::parse(
            "[screen]\nwidth = 1920\nheight = 720\nfps = 50\nphysical_width_mm = 310\nphysical_height_mm = 116",
        )
        .unwrap()
        .screen;

        let mut screen = configured.clone();
        ScreenOverrides::default().apply(&mut screen);
        assert_eq!(screen, configured);

        let mut screen = configured.clone();
        parse(&["cars", "--size", "720x1920"])
            .screen_overrides()
            .apply(&mut screen);
        assert_eq!((screen.width, screen.height, screen.fps), (720, 1920, 50));
        assert_eq!(screen.physical_mm(), (113, 300));

        let mut screen = configured.clone();
        parse(&[
            "cars",
            "--size",
            "720x1920",
            "--physical-size",
            "100x260",
            "--fps",
            "30",
        ])
        .screen_overrides()
        .apply(&mut screen);
        assert_eq!((screen.width, screen.height, screen.fps), (720, 1920, 30));
        assert_eq!(screen.physical_mm(), (100, 260));

        let mut screen = configured.clone();
        parse(&["cars", "--physical-size", "250x90"])
            .screen_overrides()
            .apply(&mut screen);
        assert_eq!((screen.width, screen.height), (1920, 720));
        assert_eq!(screen.physical_mm(), (250, 90));
        assert_eq!(screen.right_hand_drive, configured.right_hand_drive);
    }

    #[test]
    fn cluster_flags_turn_it_on_or_off_and_size_it() {
        let configured = config::Config::parse("[cluster]\nenabled = false\nwidth = 1920\nheight = 720")
            .unwrap()
            .cluster;
        let applied = |args: &[&str]| {
            let mut cluster = configured.clone();
            parse(args).cluster_overrides().apply(&mut cluster);
            cluster
        };

        assert_eq!(applied(&["cars"]), configured);
        assert_eq!(parse(&["cars"]).cluster_overrides(), ClusterOverrides::default());
        let on = applied(&["cars", "--cluster"]);
        assert!(on.enabled);
        assert_eq!((on.width, on.height), (1920, 720));
        assert!(!applied(&["cars", "--cluster=off", "run"]).enabled);
        assert!(applied(&["cars", "run", "--cluster=on"]).enabled);
        let sized = applied(&["cars", "--cluster-size", "1280x480"]);
        assert!(sized.enabled);
        assert_eq!((sized.width, sized.height), (1280, 480));
        assert!(!applied(&["cars", "--cluster-size", "1280x480", "--cluster=off"]).enabled);
        assert_eq!(parse(&["cars", "--cluster", "run"]).command, Some(Command::Run));
        assert!(refusal(&["cars", "--cluster=maybe"]).contains("write on or off"));
        assert!(
            refusal(&["cars", "--cluster-size", "1281x480"])
                .contains("the width must be a positive even number, not 1281")
        );
    }

    #[test]
    fn help_shows_the_screen_flags() {
        let help = refusal(&["cars", "--help"]);
        for flag in [
            "--size <WxH>",
            "--fps <N>",
            "--physical-size <WxH>",
            "--cluster[=<on|off>]",
            "--cluster-size <WxH>",
        ] {
            assert!(help.contains(flag), "{flag}\n{help}");
        }
    }

    #[test]
    fn the_hud_flags_override_the_config_and_the_last_one_wins() {
        assert!(parse(&["cars"]).hud_or(true));
        assert!(!parse(&["cars"]).hud_or(false));
        assert!(parse(&["cars", "--hud"]).hud_or(false));
        assert!(!parse(&["cars", "--no-hud"]).hud_or(true));
        assert!(parse(&["cars", "--no-hud", "--hud"]).hud_or(false));
        assert!(!parse(&["cars", "--hud", "run", "--no-hud"]).hud_or(true));
    }

    #[test]
    fn data_json_takes_a_file_or_stdout() {
        assert_eq!(parse(&["cars"]).data_json, None);
        assert_eq!(parse(&["cars", "--data-json", "-"]).data_json, Some(PathBuf::from("-")));
        assert_eq!(
            parse(&["cars", "run", "--data-json", "/tmp/cars.jsonl"]).data_json,
            Some(PathBuf::from("/tmp/cars.jsonl"))
        );
        let help = refusal(&["cars", "--help"]);
        for text in ["--hud", "--no-hud", "--data-json <FILE>", "now_playing", "stdout"] {
            assert!(help.contains(text), "{text}\n{help}");
        }
    }

    #[test]
    fn a_bare_config_file_lives_in_the_working_directory() {
        let cli = parse(&["cars", "--config", "cars.toml"]);
        assert_eq!(cli.config_dir().unwrap(), PathBuf::from("."));
    }

    #[test]
    fn the_default_config_is_in_the_platform_folder() {
        if let Some(dir) = config::default_config_dir() {
            let cli = parse(&["cars"]);
            assert_eq!(cli.config_path().unwrap(), dir.join("config.toml"));
            assert_eq!(cli.config_dir().unwrap(), dir);
            assert!(dir.ends_with("cars"));
        }
    }

    #[test]
    fn version_prints_every_attribution() {
        assert!(parse(&["cars", "--version"]).version);
        assert!(parse(&["cars", "-V"]).version);
        let text = version_text();
        assert!(text.starts_with(&format!("cars {}\n", env!("CARGO_PKG_VERSION"))));
        for name in [
            "ChairPlay",
            "DiPlay",
            "xcertplay",
            "LIVI",
            "GNU General Public License, version 3",
        ] {
            assert!(text.contains(name), "{name}");
        }
    }

    struct Fixed {
        usb: Result<Vec<UsbDeviceInfo>, String>,
        paired: Result<Vec<PairedDevice>, String>,
    }

    impl DeviceSources for Fixed {
        fn usb_devices(&self) -> Result<Vec<UsbDeviceInfo>, String> {
            self.usb.clone()
        }

        fn paired_devices(&self) -> Result<Vec<PairedDevice>, String> {
            self.paired.clone()
        }

        fn audio_outputs(&self) -> Result<Vec<String>, String> {
            Ok(vec!["Speakers".into(), "Headphones".into()])
        }

        fn audio_inputs(&self) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
    }

    fn listing(sources: &Fixed) -> String {
        let mut out = Vec::new();
        list_devices(&mut out, sources).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn devices_lists_iphones_phones_and_audio() {
        let sources = Fixed {
            usb: Ok(vec![
                UsbDeviceInfo {
                    key: "1-2".into(),
                    vendor_id: APPLE_VENDOR_ID,
                    product_id: 0x12a8,
                    serial: Some("00008030-001A2C3E0E12802E".into()),
                    device_class: 0,
                },
                UsbDeviceInfo {
                    key: "1-4".into(),
                    vendor_id: APPLE_VENDOR_ID,
                    product_id: 0x029c,
                    serial: None,
                    device_class: 0,
                },
                UsbDeviceInfo {
                    key: "1-3".into(),
                    vendor_id: 0x1a86,
                    product_id: 0x5512,
                    serial: None,
                    device_class: 0xff,
                },
            ]),
            paired: Ok(vec![
                PairedDevice {
                    name: "iPhone".into(),
                    address: "AA:BB:CC:DD:EE:FF".into(),
                    class_of_device: 0x7a020c,
                    connected: true,
                },
                PairedDevice {
                    name: "Headset".into(),
                    address: "11:22:33:44:55:66".into(),
                    class_of_device: 0x240404,
                    connected: false,
                },
            ]),
        };
        assert_eq!(
            listing(&sources),
            "iPhones on USB:\n  05ac:12a8  00008030-001A2C3E0E12802E  (1-2)\n\
             phones paired over Bluetooth:\n  AA:BB:CC:DD:EE:FF  class=0x7A020C  iPhone  connected\n\
             audio outputs:\n  Speakers\n  Headphones\n\
             audio inputs:\n  none\n"
        );
    }

    #[test]
    fn devices_lists_an_iphone_paired_through_continuity_without_a_class() {
        let sources = Fixed {
            usb: Ok(Vec::new()),
            paired: Ok(vec![
                PairedDevice {
                    name: "My iPhone".into(),
                    address: "aa-bb-cc-dd-ee-01".into(),
                    class_of_device: 0,
                    connected: false,
                },
                PairedDevice {
                    name: "Magic Keyboard".into(),
                    address: "aa-bb-cc-dd-ee-03".into(),
                    class_of_device: 0,
                    connected: true,
                },
            ]),
        };
        assert!(
            listing(&sources).contains(
                "phones paired over Bluetooth:\n  aa-bb-cc-dd-ee-01  class=0x000000  My iPhone\naudio outputs:"
            ),
            "{}",
            listing(&sources)
        );
    }

    #[test]
    fn devices_reports_what_it_cannot_list() {
        let sources = Fixed {
            usb: Err("no USB backend for this system".into()),
            paired: Ok(Vec::new()),
        };
        assert_eq!(
            listing(&sources),
            "iPhones on USB:\n  unavailable: no USB backend for this system\n\
             phones paired over Bluetooth:\n  none\n\
             audio outputs:\n  Speakers\n  Headphones\n\
             audio inputs:\n  none\n"
        );
    }
}
