// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/log/AppLog.kt, io/github/numberonebot/chairplay/session/TraceRedaction.kt).
#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cars_core::{DiagLevel, diag_level};
use parking_lot::Mutex;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub(crate) const LOG_DIR: &str = "logs";
pub(crate) const LOG_PREFIX: &str = "cars";
const KEPT: usize = 10;
const EARLY_MAX: usize = 1000;
const REDACTED: &str = " [body redacted]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub(crate) enum LogLevel {
    Error,
    #[value(alias = "warn")]
    Warning,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub(crate) const ALL: [Self; 5] = [Self::Error, Self::Warning, Self::Info, Self::Debug, Self::Trace];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    pub(crate) fn of(key: &str) -> Option<Self> {
        let key = key.trim().to_lowercase();
        if key == "warn" {
            return Some(Self::Warning);
        }
        Self::ALL.into_iter().find(|level| level.key() == key)
    }

    pub(crate) fn filter(self) -> LevelFilter {
        match self {
            Self::Error => LevelFilter::ERROR,
            Self::Warning => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
            Self::Trace => LevelFilter::TRACE,
        }
    }
}

enum FileState {
    Early(Vec<Vec<u8>>),
    Open(File),
    Closed,
}

/// This run's log file. Lines before [`LogFile::open`] wait in memory, up to a limit, and are written as it opens.
pub(crate) struct LogFile {
    state: Mutex<FileState>,
    path: Mutex<Option<PathBuf>>,
}

impl LogFile {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FileState::Early(Vec::new())),
            path: Mutex::new(None),
        })
    }

    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.path.lock().clone()
    }

    /// Starts `<prefix>-<date-time>.log` in `dir` and removes the oldest of that prefix beyond the ten newest. A file
    /// that cannot open is left out, and the log goes on to stderr alone.
    pub(crate) fn open(&self, dir: &Path, prefix: &str) -> Option<PathBuf> {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        self.open_at(dir, prefix, seconds)
    }

    fn open_at(&self, dir: &Path, prefix: &str, unix_seconds: u64) -> Option<PathBuf> {
        let mut state = self.state.lock();
        let FileState::Early(lines) = std::mem::replace(&mut *state, FileState::Closed) else {
            return None;
        };
        let opened = (|| {
            crate::stores::create_private_dir(dir)?;
            let path = dir.join(format!("{prefix}-{}.log", file_time(unix_seconds)));
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let file = options.open(&path)?;
            rotate(dir, prefix)?;
            Ok::<_, io::Error>((path, file))
        })();
        match opened {
            Ok((path, mut file)) => {
                for line in &lines {
                    if let Err(error) = file.write_all(line) {
                        eprintln!("log file stopped: {error}");
                        return None;
                    }
                }
                *state = FileState::Open(file);
                *self.path.lock() = Some(path.clone());
                Some(path)
            }
            Err(error) => {
                eprintln!("log file not opened in {}: {error}", dir.display());
                None
            }
        }
    }

    fn write_line(&self, line: &[u8]) {
        let mut state = self.state.lock();
        match &mut *state {
            FileState::Early(lines) => {
                if lines.len() < EARLY_MAX {
                    lines.push(line.to_vec());
                }
            }
            FileState::Open(file) => {
                if let Err(error) = file.write_all(line) {
                    *state = FileState::Closed;
                    eprintln!("log file stopped: {error}");
                }
            }
            FileState::Closed => {}
        }
    }

    pub(crate) fn close(&self) {
        *self.state.lock() = FileState::Closed;
    }
}

fn rotate(dir: &Path, prefix: &str) -> io::Result<()> {
    let start = format!("{prefix}-");
    let mut names: Vec<String> = std::fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&start) && name.ends_with(".log"))
        .collect();
    names.sort_by(|a, b| b.cmp(a));
    for name in names.iter().skip(KEPT) {
        let _ = std::fs::remove_file(dir.join(name));
    }
    Ok(())
}

/// `yyyy-MM-dd-HHmmss` in UTC.
pub(crate) fn file_time(unix_seconds: u64) -> String {
    let days = i64::try_from(unix_seconds / 86_400).unwrap_or_default();
    let of_day = unix_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}-{:02}{:02}{:02}",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[derive(Clone)]
struct FileWriter(Arc<LogFile>);

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_line(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for FileWriter {
    type Writer = FileWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// wgpu and naga log every generated shader and pipeline probe at debug; RUST_LOG still reaches them.
const GRAPHICS_TARGETS: [&str; 4] = ["wgpu", "wgpu_core", "wgpu_hal", "naga"];

/// `level` when given (graphics crates at most info), else RUST_LOG, else info.
fn env_filter(level: Option<LogLevel>) -> EnvFilter {
    match level {
        Some(level) => {
            let graphics = level.filter().min(LevelFilter::INFO);
            GRAPHICS_TARGETS
                .iter()
                .filter_map(|target| format!("{target}={graphics}").parse().ok())
                .fold(
                    EnvFilter::default().add_directive(level.filter().into()),
                    EnvFilter::add_directive,
                )
        }
        None => EnvFilter::builder()
            .with_default_directive(LevelFilter::INFO.into())
            .from_env_lossy(),
    }
}

/// Colour only for a terminal that has not asked for none (no-color.org).
fn colours(terminal: bool, no_color: Option<&OsStr>) -> bool {
    terminal && no_color.is_none_or(OsStr::is_empty)
}

fn subscriber(
    level: Option<LogLevel>,
    file: &Arc<LogFile>,
    stderr: bool,
) -> impl tracing::Subscriber + Send + Sync + 'static {
    let ansi = colours(io::stderr().is_terminal(), std::env::var_os("NO_COLOR").as_deref());
    let stderr_layer = stderr.then(|| tracing_subscriber::fmt::layer().with_ansi(ansi).with_writer(io::stderr));
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(FileWriter(Arc::clone(file)));
    tracing_subscriber::registry()
        .with(env_filter(level))
        .with(stderr_layer)
        .with(file_layer)
}

/// Installs the process's log: stderr, and the file that [`LogFile::open`] starts once the config directory is known.
pub(crate) fn init(level: Option<LogLevel>) -> anyhow::Result<Arc<LogFile>> {
    let file = LogFile::new();
    subscriber(level, &file, true)
        .try_init()
        .map_err(|error| anyhow::anyhow!("the log could not be installed: {error}"))?;
    Ok(file)
}

pub(crate) fn log_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(LOG_DIR)
}

/// The catalog endpoints whose fields include a passphrase: 0x4301 CarPlayAvailability's wireless group, 0x5701
/// WiFiInformation and 0x5703 AccessoryWiFiConfigurationInformation.
const PASSPHRASE_ENDPOINTS: [u16; 3] = [0x4301, 0x5701, 0x5703];

fn frame_id(trace: &str) -> Option<u16> {
    let rest = trace.strip_prefix("IAP2 ")?;
    let rest = rest.strip_prefix("TX ").or_else(|| rest.strip_prefix("RX "))?;
    let rest = rest.strip_prefix('[')?;
    let close = rest.find([']', '\n'])?;
    let rest = rest.get(close..)?.strip_prefix(']')?.strip_prefix(" 0x")?;
    let digits = rest.get(..4)?;
    if !digits.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

/// The iAP2 frame formatter quotes every string field and appends a hex preview of the body, so a frame whose catalog
/// entry has a passphrase field keeps only its header line. Matching the endpoint rather than the printed field also
/// covers a body the formatter could not parse, shown as hex alone. The session redacts its iAP2 trace already, so a
/// header that is already redacted is left as it is.
pub(crate) fn redact_trace(trace: &str) -> String {
    match frame_id(trace) {
        Some(id) if PASSPHRASE_ENDPOINTS.contains(&id) => {
            let header = trace.split('\n').next().unwrap_or_default();
            if header.ends_with(REDACTED) {
                header.to_owned()
            } else {
                format!("{header}{REDACTED}")
            }
        }
        _ => trace.to_owned(),
    }
}

/// A protocol core diagnostic line, at the level its mark gives (cars_core::diag_level).
pub(crate) fn from_core(message: &str) {
    match diag_level(message) {
        (DiagLevel::Info, text) => tracing::info!("{}", redact_trace(text)),
        (DiagLevel::Debug, text) => tracing::debug!("{}", redact_trace(text)),
        (DiagLevel::Trace, text) => tracing::trace!("{}", redact_trace(text)),
    }
}

pub(crate) fn diag() -> cars_core::Diag {
    Arc::new(from_core)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stores::tests::TempDir;

    const PASSPHRASE: &str = "s3cret-Pass";

    fn passphrase_hex() -> String {
        PASSPHRASE
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn wifi_configuration_trace() -> String {
        format!(
            "IAP2 TX [wireless-rfcomm] 0x5703 AccessoryWiFiConfigurationInformation frame=40B body=34 params\n  \
             SSID=\"Home\"\n  passphrase=\"{PASSPHRASE}\"\n  securityType=3\n  channel=36\n  raw-body={}",
            passphrase_hex()
        )
    }

    #[test]
    fn accessory_wifi_configuration_keeps_only_its_header() {
        let trace = wifi_configuration_trace();
        assert!(trace.contains(PASSPHRASE));
        assert!(trace.contains(&passphrase_hex()[..11]));

        let redacted = redact_trace(&trace);

        assert!(!redacted.contains(PASSPHRASE));
        assert!(!redacted.contains(&passphrase_hex()[..11]));
        assert!(!redacted.contains('\n'));
        assert!(redacted.starts_with("IAP2 TX [wireless-rfcomm] 0x5703"));
        assert!(redacted.ends_with("[body redacted]"));
    }

    #[test]
    fn every_passphrase_endpoint_is_redacted_both_ways() {
        for header in [
            "IAP2 RX [wireless-rfcomm] 0x5701 WiFiInformation",
            "IAP2 TX [tunnel] 0x4301 CarPlayAvailability",
            "IAP2 TX [] 0x5703 raw",
        ] {
            let trace = format!("{header}\n  raw-body={}", passphrase_hex());
            assert_eq!(redact_trace(&trace), format!("{header} [body redacted]"));
        }
    }

    #[test]
    fn a_redacted_header_is_not_redacted_again() {
        let header = "IAP2 TX [wired] 0x4301 CarPlayStartSession frame=151B body=5 params";
        let once = redact_trace(&format!("{header}\n  raw-body={}", passphrase_hex()));
        assert_eq!(once, format!("{header} [body redacted]"));
        assert_eq!(redact_trace(&once), once);
        assert_eq!(redact_trace(&format!("{once}\n  raw-body=00")), once);
    }

    #[test]
    fn colour_only_reaches_a_terminal_without_no_color() {
        assert!(colours(true, None));
        assert!(colours(true, Some(OsStr::new(""))));
        assert!(!colours(true, Some(OsStr::new("1"))));
        assert!(!colours(false, None));
    }

    #[test]
    fn frames_without_a_passphrase_and_other_lines_pass_unchanged() {
        let other = "IAP2 RX [wireless-rfcomm] 0x5702 RequestAccessoryWiFiConfigurationInformation frame=16B body=0 params\n  \
                     raw-body=<empty>";
        assert_eq!(redact_trace(other), other);
        assert_eq!(redact_trace("IAP2 CLOSE [probe]"), "IAP2 CLOSE [probe]");
        assert_eq!(
            redact_trace("iap2 tx=0x5703 accessory-wifi-configuration"),
            "iap2 tx=0x5703 accessory-wifi-configuration"
        );
        let upper = "IAP2 TX [x] 0x570A\n  body";
        assert_eq!(redact_trace(upper), upper);
        let broken_context = "IAP2 TX [x\n] 0x5703\n  body";
        assert_eq!(redact_trace(broken_context), broken_context);
    }

    #[test]
    fn log_levels_are_read_from_their_words() {
        assert_eq!(LogLevel::of("trace"), Some(LogLevel::Trace));
        assert_eq!(LogLevel::of(" WARNING "), Some(LogLevel::Warning));
        assert_eq!(LogLevel::of("warn"), Some(LogLevel::Warning));
        assert_eq!(LogLevel::of("loud"), None);
        for level in LogLevel::ALL {
            assert_eq!(LogLevel::of(level.key()), Some(level));
        }
        assert!(LogLevel::Error < LogLevel::Trace);
    }

    #[test]
    fn a_debug_log_keeps_graphics_crates_at_info() {
        let subscriber = tracing_subscriber::registry().with(env_filter(Some(LogLevel::Debug)));
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(target: "cars::window", tracing::Level::DEBUG));
            assert!(tracing::enabled!(target: "wgpu_hal::metal::device", tracing::Level::INFO));
            assert!(!tracing::enabled!(target: "wgpu_hal::metal::device", tracing::Level::DEBUG));
            assert!(!tracing::enabled!(target: "naga::back::msl", tracing::Level::DEBUG));
        });
        let subscriber = tracing_subscriber::registry().with(env_filter(Some(LogLevel::Error)));
        tracing::subscriber::with_default(subscriber, || {
            assert!(!tracing::enabled!(target: "wgpu_core::device", tracing::Level::WARN));
        });
    }

    #[test]
    fn file_names_carry_the_utc_time() {
        assert_eq!(file_time(0), "1970-01-01-000000");
        assert_eq!(file_time(1_765_627_200 + 3_723), "2025-12-13-130203");
        assert_eq!(file_time(951_782_400), "2000-02-29-000000");
    }

    #[test]
    fn lines_before_the_file_opens_are_written_as_it_opens() {
        let dir = TempDir::new();
        let file = LogFile::new();
        file.write_line(b"early\n");
        let path = file.open_at(dir.path(), "cars", 0).unwrap();
        file.write_line(b"later\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "early\nlater\n");
        assert_eq!(file.path(), Some(path.clone()));
        assert_eq!(path.file_name().unwrap(), "cars-1970-01-01-000000.log");
        assert_eq!(file.open_at(dir.path(), "cars", 1), None);
        file.close();
        file.write_line(b"closed\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "early\nlater\n");
    }

    #[test]
    fn only_the_ten_newest_logs_are_kept() {
        let dir = TempDir::new();
        for day in 1..=12 {
            std::fs::write(dir.path().join(format!("cars-2026-10-{day:02}-120000.log")), "old\n").unwrap();
        }
        std::fs::write(dir.path().join("other-2026-10-01-120000.log"), "other\n").unwrap();
        let file = LogFile::new();
        let path = file.open_at(dir.path(), "cars", 1_793_000_000).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), 11);
        assert!(names.contains(&"other-2026-10-01-120000.log".to_owned()));
        assert!(names.contains(&path.file_name().unwrap().to_string_lossy().into_owned()));
        assert!(!names.contains(&"cars-2026-10-03-120000.log".to_owned()));
        assert!(names.contains(&"cars-2026-10-04-120000.log".to_owned()));
    }

    #[test]
    fn lines_at_the_level_and_above_reach_the_file() {
        let dir = TempDir::new();
        let file = LogFile::new();
        let subscriber = subscriber(Some(LogLevel::Info), &file, false);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("before open");
            let path = file.open(dir.path(), "cars").unwrap();
            tracing::debug!("hidden detail");
            tracing::warn!("shown warning");
            from_core("debugLog line");
            from_core("DEBUG wired link RX bytes=9");
            from_core(&format!("TRACE {}", wifi_configuration_trace()));
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("before open"), "{text}");
            assert!(text.contains("shown warning"), "{text}");
            assert!(text.contains("debugLog line"), "{text}");
            assert!(!text.contains("hidden detail"), "{text}");
            assert!(!text.contains("wired link RX"), "{text}");
            assert!(!text.contains("AccessoryWiFi"), "{text}");
        });
    }

    #[test]
    fn debug_lines_reach_a_debug_file_without_their_mark() {
        let dir = TempDir::new();
        let file = LogFile::new();
        let subscriber = subscriber(Some(LogLevel::Debug), &file, false);
        tracing::subscriber::with_default(subscriber, || {
            let path = file.open(dir.path(), "cars").unwrap();
            from_core("DEBUG wired link RX bytes=9");
            from_core("TRACE IAP2 RX [wired] 0x5001 NowPlayingUpdate");
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("DEBUG cars::logging: wired link RX bytes=9"), "{text}");
            assert!(!text.contains("NowPlayingUpdate"), "{text}");
        });
    }

    #[test]
    fn trace_lines_reach_the_file_redacted() {
        let dir = TempDir::new();
        let file = LogFile::new();
        let subscriber = subscriber(Some(LogLevel::Trace), &file, false);
        tracing::subscriber::with_default(subscriber, || {
            let path = file.open(dir.path(), "cars").unwrap();
            let diag = diag();
            diag(&format!("TRACE {}", wifi_configuration_trace()));
            diag(&format!("TRACE {}", redact_trace(&wifi_configuration_trace())));
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("TRACE"), "{text}");
            assert!(text.contains("0x5703 AccessoryWiFiConfigurationInformation"), "{text}");
            assert_eq!(text.matches("[body redacted]").count(), 2, "{text}");
            assert!(!text.contains("[body redacted] [body redacted]"), "{text}");
            assert!(!text.contains(PASSPHRASE), "{text}");
        });
    }
}
