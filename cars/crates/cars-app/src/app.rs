// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/Main.kt, io/github/numberonebot/chairplay/SessionListener.kt, io/github/numberonebot/chairplay/ConnectionApplies.kt, io/github/numberonebot/chairplay/AppClose.kt, io/github/numberonebot/chairplay/AppControls.kt, io/github/numberonebot/chairplay/MainTitle.kt, io/github/numberonebot/chairplay/CarPlayTheme.kt).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use cars_airplay::{AirPlayIdentity, AirPlaySession, AirPlaySessionListener, MediaSink, PairingStore};
use cars_core::Closeable;
use cars_media::microphone::{CpalMicrophone, MicrophoneOpener, microphone_opener};
use cars_media::mixer::{AudioDevices, CpalMixer};
use cars_media::renderer::AudioRenderer;
use cars_media::video::screens::{ScreenDecoders, supports_hevc};
use cars_media::volume::Volume;
use cars_media::{CarPlayMediaSink, MediaError, PcmLine, PcmLineFactory, ScreenKind, VideoFrame, VideoOutput};
use cars_mfi::ch341::encoder::Ch341I2cSpeed;
use cars_mfi::ch341::transport::Ch341I2cTransport;
use cars_mfi::scanner::{DEFAULT_CANDIDATE_ADDRESSES, MfiDeviceScanner};
use cars_mfi::{LocalMfiAuthenticationClient, MfiAuthenticationClient, MfiAuthenticator};
use cars_session::carplay::config::CarPlayConfig;
use cars_session::data::feed::PhoneDataTap;
use cars_session::phone::{AltscreenCards, AltscreenContent, Dock, Insets, ScreenArea, TouchMode};
use cars_session::wired::bootstrap::HostIds;
use cars_session::wired::parts::{DirectUsbParts, SystemUsbmuxdParts};
use cars_session::wireless::bootstrap::{ReadConfig, WirelessCarPlay};
use cars_session::wireless::parts::{DesktopParts, LastIphone};
use cars_session::{
    ClusterSpec, KnobInput, LinkStatus, PairingPrompt, PhoneConnection, PhoneLink, ScreenSpec, SessionConfig,
    SessionError, WiredBootstrap, WiredParts, WirelessBootstrap, WirelessParts,
};
use cars_usb::UsbHost;
use parking_lot::{Condvar, Mutex, RwLock};
use winit::keyboard::{Key as WinitKey, NamedKey};

use crate::cli::{self, Cli, ClusterOverrides, Command, DeviceSources, ScreenOverrides};
use crate::config::{AudioConfig, ClusterConfig, Config, NightMode, Transport};
use crate::input::key_controls::{Control, ControlsConfig, Key, KeyAction, KeyControls, Knob, KnobOwners, Modifiers};
use crate::input::touch_contacts::TouchContacts;
use crate::input::touch_queue::TouchQueue;
use crate::instance::{Acquired, InstanceLock};
use crate::logging::{self, LogFile};
use crate::phone_data::PhoneData;
use crate::screenshot;
use crate::stores;
use crate::wifi::{self, DetectedWifi};
use crate::window::input::{InputEvent, PointerContact};
use crate::window::{self, SystemFonts, WindowConfig, WindowOutput};

const APP_NAME: &str = "cars";
const CONNECTING: &str = "Connecting…";
const RECONNECTING: &str = "Reconnecting…";
const NOT_CONNECTED: &str = "Not connected";
const IPHONE_JOIN_MILLIS: u64 = 30_000;
const CLOSE_BUDGET: Duration = Duration::from_secs(3);
const INTERRUPTED_EXIT: i32 = 130;
const PREVIOUS_RUN_WAIT: Duration = Duration::from_secs(10);
const SENDER_FLUSH: Duration = Duration::from_secs(1);
const THEME_POLL: Duration = Duration::from_secs(5);
const CABLE_POLL: Duration = Duration::from_secs(2);
const MFI_STARTUP_PROBE_TIMEOUT_MILLIS: u64 = 15_000;
const MFI_FALLBACK_DIR: &str = LocalMfiAuthenticationClient::DIRECTORY;
const MFI_FILES: [&str; 2] = ["identity.pk8", "certificate.p7b"];

pub(crate) fn main(cli: &Cli, log_file: Arc<LogFile>) -> anyhow::Result<()> {
    match cli.command_or_run() {
        Command::Devices => {
            let mut out = std::io::stdout().lock();
            cli::list_devices(&mut out, &AppDevices)?;
            Ok(())
        }
        Command::Wifi => {
            let mut out = std::io::stdout().lock();
            wifi::print_current(&mut out, cars_platform::wifi::current_network)?;
            Ok(())
        }
        Command::Run => {
            let fonts = SystemFonts::preload();
            if cli.demo {
                run_demo(cli, &fonts)
            } else {
                run(cli, &log_file, &fonts)
            }
        }
    }
}

fn run_demo(cli: &Cli, fonts: &SystemFonts) -> anyhow::Result<()> {
    let factory = cars_media::video::screens::default_decoder_factory(Arc::new(|| true));
    let mut decoder = factory(cars_airplay::VideoCodec::H264, logging::diag())?;
    let data = PhoneData::new();
    let stop = Arc::new(AtomicBool::new(false));
    let route = crate::hud::demo::play(data.bus(), stop.clone())?;
    let json = cli.data_json.as_deref().map(|path| data.write_json(path)).transpose()?;
    let result = window::demo::run_demo(
        WindowConfig {
            title: format!("{APP_NAME} demo"),
            ..WindowConfig::default()
        },
        fonts,
        decoder.as_mut(),
        &window::demo::default_fixture_dir(),
        cli.hud_or(true).then(|| data.bus()),
    );
    stop.store(true, Ordering::Release);
    let _ = route.join();
    drop(json);
    result
}

/// The receiver: the settings, keys and pairings from the config folder, the MFi identity, the window on this (the
/// main) thread and the connection on its own threads, until the window closes or Ctrl-C.
fn run(cli: &Cli, log_file: &LogFile, fonts: &SystemFonts) -> anyhow::Result<()> {
    let config_path = cli.config_path()?;
    let config_dir = cli.config_dir()?;
    stores::create_private_dir(&config_dir)
        .with_context(|| format!("{} could not be created", config_dir.display()))?;
    if let Some(path) = log_file.open(&logging::log_dir(&config_dir), logging::LOG_PREFIX) {
        tracing::info!("log file: {}", path.display());
    }
    tracing::info!("cars {}", env!("CARGO_PKG_VERSION"));
    tracing::info!("settings and keys: {}", config_dir.display());
    let _instance = claim_instance(&instance_lock_dir(&config_dir)?, PREVIOUS_RUN_WAIT)?;
    let mut config = Config::load_or_create(&config_path)?;
    config.transport = cli.transport_or(config.transport);
    let screen_overrides = cli.screen_overrides();
    screen_overrides.apply(&mut config.screen);
    let cluster_overrides = cli.cluster_overrides();
    cluster_overrides.apply(&mut config.cluster);
    tracing::info!("{}", config.summary());
    tracing::info!("{}", CarPlayConfig::summary()?);
    let finding_wifi = find_wifi(&config, &config_path)?;
    let audio = OpeningAudio::start(config.audio.clone())?;

    let mfi = load_mfi(&config, &config_dir)?;
    let identity = stores::load_identity(&config_dir)?;
    let pairings = stores::load_pairings(&config_dir)
        .with_context(|| format!("the pairings in {} could not be read", config_dir.display()))?;
    let detected_wifi = finding_wifi
        .join()
        .map_err(|_| anyhow::anyhow!("finding the Wi-Fi network stopped unexpectedly"))??;
    let mut session = session_config(&config, identity, pairings);
    if let Some(found) = &detected_wifi {
        found.fill(&mut session, &config);
    }
    let usb = UsbProbe::open();
    let plan = TransportPlan::choose(&config, &session, usb.host.is_some())?;

    let picture = (config.screen.width, config.screen.height);
    let controls = ControlsConfig::default();
    let (events_tx, events_rx) = crossbeam_channel::unbounded();
    let phone_data = PhoneData::new();
    if let Some(path) = &cli.data_json {
        phone_data.write_json(path)?;
    }
    let (window, run_window) = window::run_window(
        WindowConfig {
            title: MainTitle::opening(picture),
            width: config.screen.width,
            height: config.screen.height,
            fullscreen: false,
            wheel: controls.wheel,
            wheel_invert: controls.wheel_invert,
        },
        config.cluster.enabled.then(|| WindowConfig {
            title: cluster_window_title(&config.cluster),
            width: config.cluster.width,
            height: config.cluster.height,
            ..WindowConfig::default()
        }),
        fonts,
        events_tx,
    )?;
    if cli.hud_or(config.hud.enabled) {
        window.show_hud(phone_data.bus());
    }
    let microphone = config.audio.microphone.then(|| audio.microphone());
    let volume = Arc::new(Volume::new(Volume::MAX, false));
    let sink = media_sink(Arc::new(window.clone()), audio, microphone, volume.clone())?;
    let listener: Arc<dyn AirPlaySessionListener> = Arc::new(AppSessions);
    let read_config = settings_reader(
        &config_path,
        &session,
        screen_overrides,
        cluster_overrides,
        detected_wifi,
    );
    let connection = plan.connection(
        &session,
        read_config,
        &sink,
        &listener,
        &phone_data.tap(),
        &mfi,
        &usb,
        &config_dir,
    )?;
    let core = AppCore::start(CoreParts {
        window: Arc::new(window.clone()),
        sink,
        volume,
        connection,
        night_mode: config.screen.night_mode,
        system_dark: Arc::new(system_dark),
        controls,
        picture,
        config_path,
        config_dir: config_dir.clone(),
        edit_file: Arc::new(open_in_editor),
    });

    let closer = window.clone();
    let interrupts = Interrupts::new(
        core.clone(),
        Box::new(move || closer.close()),
        Arc::new(|code| std::process::exit(code)),
    );
    let handler = interrupts.clone();
    if let Err(error) = ctrlc::set_handler(move || handler.interrupted()) {
        tracing::warn!("Ctrl-C is not handled: {error}");
    }
    let input = core.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("window-input".to_owned())
        .spawn(move || {
            for event in events_rx {
                input.input(event);
            }
        })
    {
        core.close_within(CLOSE_BUDGET);
        return Err(error.into());
    }

    let result = run_window();
    tracing::info!("closing: the main window closed");
    if !interrupts.window_closed() {
        loop {
            std::thread::park();
        }
    }
    if !core.close_within(CLOSE_BUDGET) {
        tracing::warn!("closing took longer than {} s; leaving now", CLOSE_BUDGET.as_secs());
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaving {
    No,
    Interrupted,
    WindowClosed,
}

/// Ctrl-C closes the core at once and leaves with 130, as the JVM's shutdown hook does, without waiting for the
/// window loop: that can be stuck for seconds opening the window. Exactly one of the two ways out ends the process.
struct Interrupts {
    core: Arc<AppCore>,
    close_window: Box<dyn Fn() + Send + Sync>,
    exit: Arc<dyn Fn(i32) + Send + Sync>,
    leaving: Mutex<Leaving>,
}

impl Interrupts {
    fn new(
        core: Arc<AppCore>,
        close_window: Box<dyn Fn() + Send + Sync>,
        exit: Arc<dyn Fn(i32) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            core,
            close_window,
            exit,
            leaving: Mutex::new(Leaving::No),
        })
    }

    /// The first closes on a thread of its own, so a second one still leaves at once.
    fn interrupted(self: &Arc<Self>) {
        {
            let mut leaving = self.leaving.lock();
            match *leaving {
                Leaving::No => *leaving = Leaving::Interrupted,
                Leaving::Interrupted => return (self.exit)(INTERRUPTED_EXIT),
                Leaving::WindowClosed => return,
            }
        }
        tracing::info!("closing: interrupted");
        (self.close_window)();
        let this = self.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("interrupted".to_owned())
            .spawn(move || this.close_and_exit())
        {
            tracing::error!("closing did not start: {error}");
            (self.exit)(INTERRUPTED_EXIT);
        }
    }

    fn close_and_exit(&self) {
        if !self.core.close_within(CLOSE_BUDGET) {
            tracing::warn!("closing took longer than {} s; leaving now", CLOSE_BUDGET.as_secs());
        }
        (self.exit)(INTERRUPTED_EXIT);
    }

    /// False when an interrupt is already closing and will end the process itself.
    fn window_closed(&self) -> bool {
        let mut leaving = self.leaving.lock();
        if *leaving == Leaving::Interrupted {
            return false;
        }
        *leaving = Leaving::WindowClosed;
        true
    }
}

/// The default config folder even under `--config`: the iPhone a run takes is the machine's, not the folder's.
fn instance_lock_dir(config_dir: &Path) -> anyhow::Result<PathBuf> {
    let dir = crate::config::default_config_dir().unwrap_or_else(|| config_dir.to_owned());
    stores::create_private_dir(&dir).with_context(|| format!("{} could not be created", dir.display()))?;
    Ok(dir)
}

fn claim_instance(dir: &Path, wait: Duration) -> anyhow::Result<InstanceLock> {
    let acquired = InstanceLock::acquire(dir, wait, || {
        tracing::info!(
            "another cars is running or still closing; waiting up to {} s for it",
            wait.as_secs()
        );
    })
    .with_context(|| format!("{} could not be locked", dir.join(crate::instance::LOCK_FILE).display()))?;
    match acquired {
        Acquired::Held(lock) => Ok(lock),
        Acquired::Busy(path) => anyhow::bail!(
            "cars is already running (it holds {}); close it before starting another",
            path.display()
        ),
    }
}

/// system_profiler takes seconds and the keychain waits on the user, so the network is found beside the rest of
/// the start-up, once per run.
fn find_wifi(config: &Config, config_path: &Path) -> anyhow::Result<JoinHandle<anyhow::Result<Option<DetectedWifi>>>> {
    let (config, config_path) = (config.clone(), config_path.to_owned());
    std::thread::Builder::new()
        .name("wifi-detect".to_owned())
        .spawn(move || DetectedWifi::find(&config, &config_path))
        .context("the Wi-Fi lookup could not start")
}

/// One bring-up's reading of the settings, the identity and the pairings.
pub(crate) fn session_config(config: &Config, identity: AirPlayIdentity, pairings: Arc<PairingStore>) -> SessionConfig {
    let (width_mm, height_mm) = config.screen.physical_mm();
    SessionConfig {
        device_name: config.device_name.clone(),
        car_label: config.device_name.clone(),
        car_icons: Vec::new(),
        screen: ScreenSpec {
            width: dimension(config.screen.width),
            height: dimension(config.screen.height),
            fps: dimension(config.screen.fps),
            physical_mm: (dimension(width_mm), dimension(height_mm)),
            safe: Insets::default(),
            rounded_corners: false,
            dock: Dock::Auto,
            touch: TouchMode::Swipe,
            draw_outside_safe: false,
        },
        cluster: config.cluster.enabled.then(|| cluster_spec(&config.cluster)),
        identity,
        pairings,
        wifi: config.wifi.ssid.as_ref().map(|ssid| cars_session::WifiConfig {
            ssid: ssid.clone(),
            passphrase: config.wifi.passphrase.clone(),
            security: config.wifi.security.to_iap2(),
            interface: config.wifi.interface.clone(),
        }),
        iphone_bluetooth_address: config.bluetooth.iphone_address.clone(),
        hevc: config.hevc_honored(supports_hevc()),
        microphone: config.audio.microphone,
        buffered_music: config.audio.buffered_music,
        speech_without_8_and_16_khz: config.audio.clear_navigation_voice,
        right_hand_drive: config.screen.right_hand_drive,
        join_timeout_millis: IPHONE_JOIN_MILLIS,
    }
}

/// The cluster as ChairPlay's AltScreen starts it: the map with the turn card and the ETA at the top, over the
/// whole frame, which nothing in a window covers.
fn cluster_spec(cluster: &ClusterConfig) -> ClusterSpec {
    let (width, height) = (dimension(cluster.width), dimension(cluster.height));
    let (width_mm, height_mm) = cluster.physical_mm();
    ClusterSpec {
        width,
        height,
        physical_mm: Some((dimension(width_mm), dimension(height_mm))),
        safe: Insets::default(),
        areas: vec![ScreenArea {
            width,
            height,
            x: 0,
            y: 0,
            safe: None,
        }],
        content: AltscreenContent::MapCard,
        cards: AltscreenCards::Top,
    }
}

fn cluster_window_title(cluster: &ClusterConfig) -> String {
    format!("{APP_NAME} · cluster · {}×{}", cluster.width, cluster.height)
}

fn dimension(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn mfi_files_present(directory: &Path) -> bool {
    (directory.exists() && !directory.is_dir()) || MFI_FILES.iter().any(|file| directory.join(file).exists())
}

/// The CH341 coprocessor when mfi.ch341 is set; else the key files of the configured folder, or of ./offline-mfi
/// when that folder has none.
fn load_mfi(config: &Config, config_dir: &Path) -> anyhow::Result<Arc<dyn MfiAuthenticator>> {
    if config.mfi.ch341 {
        return load_ch341_mfi();
    }
    let configured = config.mfi_directory(config_dir);
    let fallback = std::env::current_dir()
        .map(|dir| dir.join(MFI_FALLBACK_DIR))
        .unwrap_or_else(|_| PathBuf::from(MFI_FALLBACK_DIR));
    let directory = mfi_directory(&configured, &fallback)?;
    let client = LocalMfiAuthenticationClient::load_dir(directory, Arc::new(|_| {}))?;
    tracing::info!("MFi identity from {}", directory.display());
    Ok(Arc::new(client))
}

fn mfi_directory<'a>(configured: &'a Path, fallback: &'a Path) -> anyhow::Result<&'a Path> {
    if mfi_files_present(configured) {
        Ok(configured)
    } else if mfi_files_present(fallback) {
        Ok(fallback)
    } else {
        anyhow::bail!(
            "MFi files not found. Put identity.pk8 and certificate.p7b in this folder: {} (or in {})",
            configured.display(),
            fallback.display()
        )
    }
}

fn load_ch341_mfi() -> anyhow::Result<Arc<dyn MfiAuthenticator>> {
    let host = cars_platform::usb_host().context("the CH341 MFi coprocessor needs USB")?;
    let session = cars_usb::direct::open_ch341(host.as_ref())?;
    let transport = Ch341I2cTransport::new(
        session,
        Ch341I2cSpeed::default(),
        Ch341I2cTransport::<cars_usb::direct::Ch341UsbSession>::DEFAULT_TIMEOUT_MILLIS,
    )?;
    let discovery = MfiDeviceScanner::with_candidates(
        &transport,
        DEFAULT_CANDIDATE_ADDRESSES,
        MFI_STARTUP_PROBE_TIMEOUT_MILLIS,
    )?
    .scan();
    let Some(chip) = discovery.chip else {
        let failures: Vec<String> = discovery
            .failures
            .iter()
            .map(|failure| format!("0x{:x}={:?}", failure.address_7bit, failure.error))
            .collect();
        anyhow::bail!("No MFi authentication coprocessor responded: {}", failures.join(", "));
    };
    tracing::info!("mfi CH341 coprocessor address=0x{:x}", chip.address_7bit);
    Ok(Arc::new(MfiAuthenticationClient::new(transport, chip.address_7bit)?))
}

struct OpenedAudio {
    lines: Arc<dyn PcmLineFactory>,
    microphone: Option<MicrophoneOpener>,
}

impl OpenedAudio {
    fn silent() -> Self {
        Self {
            lines: Arc::new(NullLines),
            microphone: None,
        }
    }
}

/// The default or configured output device, or silence when there is none: a PC without sound still shows CarPlay.
fn open_audio(audio: &AudioConfig) -> OpenedAudio {
    let mut warn = |message: &str| tracing::warn!("{message}");
    let output = AudioDevices::output(audio.output.as_deref(), &mut warn);
    let lines: Arc<dyn PcmLineFactory> = match CpalMixer::open_device(output.as_deref()) {
        Ok(mixer) => Arc::new(mixer),
        Err(error) => {
            tracing::warn!("no sound: {error}");
            Arc::new(NullLines)
        }
    };
    let microphone = audio.microphone.then(|| {
        let input = AudioDevices::input(audio.input.as_deref(), &mut warn);
        microphone_opener(Arc::new(CpalMicrophone::new(input)))
    });
    OpenedAudio { lines, microphone }
}

/// The audio devices, opened on their own thread so the window need not wait for them: CoreAudio can take seconds,
/// and nothing plays before an iPhone connects. The first line or microphone asked for waits for the opening.
struct OpeningAudio {
    opening: Mutex<Option<JoinHandle<OpenedAudio>>>,
    opened: OnceLock<OpenedAudio>,
}

impl OpeningAudio {
    fn start(audio: AudioConfig) -> std::io::Result<Arc<Self>> {
        Self::spawn(move || open_audio(&audio))
    }

    fn spawn(open: impl FnOnce() -> OpenedAudio + Send + 'static) -> std::io::Result<Arc<Self>> {
        let opening = std::thread::Builder::new().name("audio-open".to_owned()).spawn(open)?;
        Ok(Arc::new(Self {
            opening: Mutex::new(Some(opening)),
            opened: OnceLock::new(),
        }))
    }

    fn opened(&self) -> &OpenedAudio {
        self.opened.get_or_init(|| {
            let opened = self.opening.lock().take().and_then(|opening| opening.join().ok());
            opened.unwrap_or_else(|| {
                tracing::warn!("no sound: opening the audio devices failed");
                OpenedAudio::silent()
            })
        })
    }

    fn microphone(self: &Arc<Self>) -> MicrophoneOpener {
        let audio = self.clone();
        Arc::new(move |config, uplink, log| {
            audio
                .opened()
                .microphone
                .as_ref()
                .and_then(|open| open(config, uplink, log))
        })
    }
}

impl PcmLineFactory for OpeningAudio {
    fn open(&self, sample_rate: u32, channels: u16, buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        self.opened().lines.open(sample_rate, channels, buffer_millis)
    }
}

pub(crate) fn media_sink(
    video: Arc<dyn VideoOutput>,
    lines: Arc<dyn PcmLineFactory>,
    microphone: Option<MicrophoneOpener>,
    volume: Arc<Volume>,
) -> anyhow::Result<Arc<CarPlayMediaSink>> {
    let log = logging::diag();
    let screens = ScreenDecoders::new(
        video,
        &[ScreenKind::Main, ScreenKind::Cluster],
        log.clone(),
        Arc::new(|| true),
    )?;
    let audio = AudioRenderer::new(log.clone(), lines).with_volume(Arc::new(move || volume.gain()));
    Ok(Arc::new(
        CarPlayMediaSink::with_parts(screens, Arc::new(audio), log).with_microphone(microphone),
    ))
}

/// Lines that play nothing, as fast as they are written.
pub(crate) struct NullLines;

struct NullLine {
    channels: u64,
    played: AtomicU64,
}

impl PcmLineFactory for NullLines {
    fn open(&self, _sample_rate: u32, channels: u16, _buffer_millis: u32) -> Result<Arc<dyn PcmLine>, MediaError> {
        Ok(Arc::new(NullLine {
            channels: u64::from(channels.max(1)),
            played: AtomicU64::new(0),
        }))
    }
}

impl PcmLine for NullLine {
    fn write(&self, pcm: &[i16]) {
        self.played
            .fetch_add(pcm.len() as u64 / self.channels, Ordering::Relaxed);
    }

    fn pending_frames(&self) -> u64 {
        0
    }

    fn played_frames(&self) -> u64 {
        self.played.load(Ordering::Relaxed)
    }

    fn flush(&self) {}

    fn close(&self) {}
}

/// What the app hears of CarPlay's sessions besides the link: their coming and going, and the protocol core's log,
/// whose trace lines go out redacted.
pub(crate) struct AppSessions;

impl AirPlaySessionListener for AppSessions {
    fn on_session_active(&self, _session: &Arc<AirPlaySession>) {
        tracing::info!("AirPlay session active");
    }

    fn on_session_ended(&self, _session: &Arc<AirPlaySession>) {
        tracing::info!("AirPlay session ended");
    }

    fn on_host_ui_requested(&self, _session: &Arc<AirPlaySession>) {
        tracing::info!("CarPlay asked for the car's own screen; cars has none, so CarPlay stays");
    }

    fn on_transport_error(&self, message: &str) {
        tracing::error!("AirPlay transport error: {}", logging::redact_trace(message));
    }

    fn wants_trace(&self) -> bool {
        tracing::enabled!(tracing::Level::TRACE)
    }

    fn on_debug_log(&self, message: &str) {
        logging::from_core(message);
    }
}

/// The iPhones on USB as `auto` looks for them: usbmuxd's on macOS, where the system keeps the iPhone, else the
/// Apple devices the USB host lists.
struct UsbProbe {
    host: Option<Arc<dyn UsbHost>>,
}

impl UsbProbe {
    fn open() -> Self {
        match cars_platform::usb_host() {
            Ok(host) => Self { host: Some(host) },
            Err(error) => {
                tracing::info!("no USB: {error}");
                Self { host: None }
            }
        }
    }

    fn sees_iphone(&self) -> bool {
        if cfg!(target_os = "macos") {
            return cars_usb::usbmuxd::list_devices(&cars_usb::UsbmuxdAddr::default())
                .is_ok_and(|devices| !devices.is_empty());
        }
        self.host
            .as_ref()
            .is_some_and(|host| host.devices().is_ok_and(|devices| devices.iter().any(cli::is_iphone)))
    }

    fn checker(self: &Arc<Self>) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let probe = self.clone();
        Arc::new(move || probe.sees_iphone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransportPlan {
    Wired,
    Wireless,
    Auto,
}

impl TransportPlan {
    fn choose(config: &Config, session: &SessionConfig, usb: bool) -> anyhow::Result<Self> {
        let wireless = session.wifi.is_some();
        Ok(match config.transport {
            Transport::Wired => {
                anyhow::ensure!(usb, "transport is wired, but this system has no USB backend");
                Self::Wired
            }
            Transport::Wireless => {
                anyhow::ensure!(
                    wireless,
                    "transport is wireless, but no Wi-Fi network is set (wifi.ssid in the settings)"
                );
                Self::Wireless
            }
            Transport::Auto => match (usb, wireless) {
                (true, true) => Self::Auto,
                (true, false) => {
                    tracing::info!("no Wi-Fi network is set (wifi.ssid), so only wired CarPlay");
                    Self::Wired
                }
                (false, true) => Self::Wireless,
                (false, false) => {
                    anyhow::bail!("no USB backend and no Wi-Fi network (wifi.ssid): no way to reach an iPhone")
                }
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn connection(
        self,
        session: &SessionConfig,
        read_config: ReadConfig,
        sink: &Arc<CarPlayMediaSink>,
        listener: &Arc<dyn AirPlaySessionListener>,
        data: &Arc<dyn PhoneDataTap>,
        mfi: &Arc<dyn MfiAuthenticator>,
        usb: &UsbProbe,
        config_dir: &Path,
    ) -> anyhow::Result<Arc<dyn PhoneConnection>> {
        let wired = || -> anyhow::Result<Arc<dyn PhoneConnection>> {
            let parts = wired_parts(mfi, usb, config_dir)?;
            let host_ids = stores::load_host_ids(config_dir)?;
            Ok(wired_connection(session, sink, listener, data, parts, host_ids))
        };
        let wireless = || wireless_connection(session, read_config.clone(), sink, listener, data, mfi);
        Ok(match self {
            Self::Wired => wired()?,
            Self::Wireless => wireless(),
            Self::Auto => {
                let probe = Arc::new(UsbProbe { host: usb.host.clone() });
                AutoConnection::new(wired()?, wireless(), probe.checker(), CABLE_POLL)
            }
        })
    }
}

fn wired_parts(
    mfi: &Arc<dyn MfiAuthenticator>,
    usb: &UsbProbe,
    config_dir: &Path,
) -> anyhow::Result<Arc<dyn WiredParts>> {
    if cfg!(target_os = "macos")
        && let Some(ncm) = cars_platform::system_ncm_lookup()
    {
        return Ok(Arc::new(SystemUsbmuxdParts::new(
            cars_usb::UsbmuxdAddr::default(),
            None,
            ncm,
            Some(mfi.clone()),
        )));
    }
    let host = usb
        .host
        .clone()
        .ok_or_else(|| anyhow::anyhow!("wired CarPlay needs USB"))?;
    Ok(Arc::new(DirectUsbParts::new(
        host,
        stores::pair_records(config_dir),
        Some(mfi.clone()),
    )))
}

fn keyframes(sink: &Arc<CarPlayMediaSink>) -> cars_session::carplay::link::Keyframes {
    let sink = Arc::downgrade(sink);
    Arc::new(move |screen| {
        if let Some(sink) = sink.upgrade() {
            sink.keyframe(screen);
        }
    })
}

fn wired_connection(
    session: &SessionConfig,
    sink: &Arc<CarPlayMediaSink>,
    listener: &Arc<dyn AirPlaySessionListener>,
    data: &Arc<dyn PhoneDataTap>,
    parts: Arc<dyn WiredParts>,
    host_ids: HostIds,
) -> Arc<dyn PhoneConnection> {
    WiredBootstrap::new(
        session.clone(),
        sink.clone() as Arc<dyn MediaSink>,
        listener.clone(),
        data.clone(),
        cars_session::wired::bootstrap::RETRY_DELAY_MILLIS,
        parts,
        host_ids,
        keyframes(sink),
    )
}

fn wireless_connection(
    session: &SessionConfig,
    read_config: ReadConfig,
    sink: &Arc<CarPlayMediaSink>,
    listener: &Arc<dyn AirPlaySessionListener>,
    data: &Arc<dyn PhoneDataTap>,
    mfi: &Arc<dyn MfiAuthenticator>,
) -> Arc<dyn PhoneConnection> {
    let mfi = mfi.clone();
    let last_iphone = LastIphone::default();
    let connection = WirelessBootstrap::new(
        session.clone(),
        sink.clone() as Arc<dyn MediaSink>,
        listener.clone(),
        data.clone(),
        WirelessCarPlay::new(session, keyframes(sink)),
        cars_session::wireless::bootstrap::RETRY_DELAY_MILLIS,
        Arc::new(move || {
            let parts = DesktopParts::new(mfi.clone(), last_iphone.clone(), logging::diag())?;
            Ok(Arc::new(parts) as Arc<dyn WirelessParts>)
        }),
    );
    connection.set_read_config(read_config);
    connection
}

/// The settings file as it is now, with this start's identity and pairings.
fn settings_reader(
    config_path: &Path,
    started: &SessionConfig,
    screen_overrides: ScreenOverrides,
    cluster_overrides: ClusterOverrides,
    detected_wifi: Option<DetectedWifi>,
) -> ReadConfig {
    let path = config_path.to_owned();
    let identity = started.identity.clone();
    let pairings = started.pairings.clone();
    Arc::new(move || {
        let mut config =
            Config::load_or_create(&path).map_err(|error| SessionError::InvalidArgument(error.to_string()))?;
        screen_overrides.apply(&mut config.screen);
        cluster_overrides.apply(&mut config.cluster);
        let mut session = session_config(&config, identity.clone(), pairings.clone());
        if let Some(found) = &detected_wifi {
            found.fill(&mut session, &config);
        }
        Ok(session)
    })
}

type StatusCallback = Arc<dyn Fn(LinkStatus) + Send + Sync>;
type LinkCallback = Arc<dyn Fn(Option<Arc<dyn PhoneLink>>) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Wired,
    Wireless,
}

impl Way {
    fn other(self) -> Self {
        match self {
            Self::Wired => Self::Wireless,
            Self::Wireless => Self::Wired,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::Wireless => "wireless",
        }
    }
}

#[derive(Default)]
struct AutoState {
    current: Option<Way>,
    started: bool,
    live: bool,
    closed: bool,
    failed: Option<Way>,
    cable: bool,
    watching: bool,
}

/// transport = auto: wired when an iPhone is on USB as it starts, else wireless; after a failure the other way, and
/// an iPhone plugged in while wireless has no session switches to wired. A live session is never cut for a switch.
pub(crate) struct AutoConnection {
    this: Weak<Self>,
    wired: Arc<dyn PhoneConnection>,
    wireless: Arc<dyn PhoneConnection>,
    iphone_on_usb: Arc<dyn Fn() -> bool + Send + Sync>,
    poll: Duration,
    state: Mutex<AutoState>,
    changed: Condvar,
    on_status: RwLock<StatusCallback>,
    on_link: RwLock<LinkCallback>,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl AutoConnection {
    pub(crate) fn new(
        wired: Arc<dyn PhoneConnection>,
        wireless: Arc<dyn PhoneConnection>,
        iphone_on_usb: Arc<dyn Fn() -> bool + Send + Sync>,
        poll: Duration,
    ) -> Arc<Self> {
        let auto = Arc::new_cyclic(|this: &Weak<Self>| Self {
            this: this.clone(),
            wired,
            wireless,
            iphone_on_usb,
            poll,
            state: Mutex::new(AutoState::default()),
            changed: Condvar::new(),
            on_status: RwLock::new(Arc::new(|_| {})),
            on_link: RwLock::new(Arc::new(|_| {})),
            watcher: Mutex::new(None),
        });
        for way in [Way::Wired, Way::Wireless] {
            let this = auto.this.clone();
            auto.way(way).set_on_status(Arc::new(move |status| {
                if let Some(auto) = this.upgrade() {
                    auto.heard_status(way, status);
                }
            }));
            let this = auto.this.clone();
            auto.way(way).set_on_link(Arc::new(move |link| {
                if let Some(auto) = this.upgrade() {
                    auto.heard_link(way, link);
                }
            }));
        }
        auto
    }

    fn way(&self, way: Way) -> &Arc<dyn PhoneConnection> {
        match way {
            Way::Wired => &self.wired,
            Way::Wireless => &self.wireless,
        }
    }

    fn heard_status(&self, way: Way, status: LinkStatus) {
        {
            let mut state = self.state.lock();
            if state.current != Some(way) {
                return;
            }
            if matches!(status, LinkStatus::Failed { .. } | LinkStatus::Locked { .. }) && !state.live {
                state.failed = Some(way);
                self.changed.notify_all();
            }
        }
        let on_status = self.on_status.read().clone();
        on_status(status);
    }

    fn heard_link(&self, way: Way, link: Option<Arc<dyn PhoneLink>>) {
        {
            let mut state = self.state.lock();
            if state.current != Some(way) {
                return;
            }
            state.live = link.is_some();
        }
        let on_link = self.on_link.read().clone();
        on_link(link);
    }

    fn switch_to(&self, to: Way, why: &str) {
        let from = {
            let mut state = self.state.lock();
            if state.closed || !state.started || state.live || state.current == Some(to) {
                return;
            }
            state.failed = None;
            state.current.replace(to)
        };
        tracing::info!("{why}: switching to {} CarPlay", to.name());
        if let Some(from) = from {
            self.way(from).stop();
        }
        self.way(to).start();
    }

    fn watch(this: &Weak<Self>) {
        loop {
            let Some(auto) = this.upgrade() else {
                return;
            };
            let failed = {
                let mut state = auto.state.lock();
                if state.closed {
                    return;
                }
                if state.failed.is_none() {
                    let poll = auto.poll;
                    auto.changed.wait_for(&mut state, poll);
                }
                if state.closed {
                    return;
                }
                state.failed.take()
            };
            if let Some(way) = failed {
                auto.switch_to(way.other(), &format!("{} CarPlay failed", way.name()));
                continue;
            }
            let cable = (auto.iphone_on_usb)();
            let plugged_in = {
                let mut state = auto.state.lock();
                let plugged_in = cable && !state.cable && state.current == Some(Way::Wireless);
                state.cable = cable;
                plugged_in
            };
            if plugged_in {
                auto.switch_to(Way::Wired, "an iPhone is on USB");
            }
        }
    }
}

impl Closeable for AutoConnection {
    fn close(&self) {
        {
            let mut state = self.state.lock();
            state.closed = true;
            self.changed.notify_all();
        }
        self.wired.close();
        self.wireless.close();
    }
}

impl PhoneConnection for AutoConnection {
    fn start(&self) {
        let (way, watch) = {
            let mut state = self.state.lock();
            if state.closed || state.started {
                return;
            }
            state.started = true;
            state.cable = (self.iphone_on_usb)();
            let way = if state.cable { Way::Wired } else { Way::Wireless };
            state.current = Some(way);
            let watch = !state.watching;
            state.watching = true;
            (way, watch)
        };
        tracing::info!("transport auto: {} CarPlay first", way.name());
        if watch {
            let this = self.this.clone();
            match std::thread::Builder::new()
                .name("transport-watch".to_owned())
                .spawn(move || Self::watch(&this))
            {
                Ok(handle) => *self.watcher.lock() = Some(handle),
                Err(error) => tracing::warn!("the USB watch did not start: {error}"),
            }
        }
        self.way(way).start();
    }

    fn restart(&self) {
        let current = self.state.lock().current;
        if let Some(way) = current {
            self.way(way).restart();
        }
    }

    fn stop(&self) {
        let current = {
            let mut state = self.state.lock();
            state.started = false;
            state.live = false;
            state.failed = None;
            state.current.take()
        };
        if let Some(way) = current {
            self.way(way).stop();
        }
    }

    fn set_on_status(&self, f: StatusCallback) {
        *self.on_status.write() = f;
    }

    fn set_on_link(&self, f: LinkCallback) {
        *self.on_link.write() = f;
    }
}

/// The window as the app's core drives it, from any thread.
pub(crate) trait AppWindow: Send + Sync {
    fn set_title(&self, title: &str);
    fn set_notice(&self, notice: Option<&str>);
    fn clear_picture(&self);
    fn toggle_fullscreen(&self);
    fn picture(&self) -> Option<VideoFrame>;
}

impl AppWindow for WindowOutput {
    fn set_title(&self, title: &str) {
        WindowOutput::set_title(self, title);
    }

    fn set_notice(&self, notice: Option<&str>) {
        WindowOutput::set_notice(self, notice);
    }

    fn clear_picture(&self) {
        WindowOutput::clear_picture(self);
    }

    fn toggle_fullscreen(&self) {
        WindowOutput::toggle_fullscreen(self);
    }

    fn picture(&self) -> Option<VideoFrame> {
        WindowOutput::picture(self)
    }
}

/// Opens `file` in the system's text editor without waiting for the editor to close.
fn open_in_editor(file: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(target_os = "macos") {
        let mut open = std::process::Command::new("open");
        open.arg("-t");
        open
    } else if cfg!(windows) {
        std::process::Command::new("notepad")
    } else {
        std::process::Command::new("xdg-open")
    };
    let mut child = command.arg(file).spawn()?;
    std::thread::Builder::new()
        .name("editor".to_owned())
        .spawn(move || child.wait())?;
    Ok(())
}

fn main_window_title(size: (u32, u32), status: Option<&str>) -> String {
    let mut title = format!("{APP_NAME} · {}×{}", size.0, size.1);
    if let Some(status) = status {
        title.push_str(" · ");
        title.push_str(status);
    }
    title
}

/// The main window's title: the size of the picture it shows, and, while there is no session to show, where the
/// connection stands, which the window itself shows too.
pub(crate) struct MainTitle {
    window: Arc<dyn AppWindow>,
    size: (u32, u32),
    base: Mutex<String>,
    reconnecting: AtomicBool,
    reached: Mutex<LinkStatus>,
}

impl MainTitle {
    fn new(window: Arc<dyn AppWindow>, size: (u32, u32)) -> Self {
        Self {
            window,
            size,
            base: Mutex::new(Self::opening(size)),
            reconnecting: AtomicBool::new(false),
            reached: Mutex::new(LinkStatus::Starting),
        }
    }

    pub(crate) fn opening(size: (u32, u32)) -> String {
        main_window_title(size, Some(CONNECTING))
    }

    fn set_base(&self, title: String) {
        let mut base = self.base.lock();
        if *base != title {
            self.window.set_title(&title);
            *base = title;
        }
    }

    fn session(&self) {
        self.set_base(main_window_title(self.size, None));
        self.window.set_notice(None);
    }

    fn connecting(&self) {
        let notice = if self.reconnecting.load(Ordering::Acquire) {
            RECONNECTING
        } else {
            CONNECTING
        };
        self.set_base(main_window_title(self.size, Some(notice)));
        self.window.set_notice(Some(notice));
    }

    fn reconnect(&self) {
        self.reconnecting.store(true, Ordering::Release);
        self.connecting();
    }

    fn not_connected(&self) {
        self.set_base(main_window_title(self.size, Some(NOT_CONNECTED)));
        self.window.set_notice(Some(NOT_CONNECTED));
    }

    fn status(&self, status: &LinkStatus) {
        let line = {
            let mut reached = self.reached.lock();
            let line = status_line(status, &reached);
            if !matches!(status, LinkStatus::Failed { .. } | LinkStatus::Locked { .. }) {
                *reached = status.clone();
            }
            line
        };
        match line {
            Some(line) => {
                self.set_base(main_window_title(self.size, Some(&line)));
                self.window.set_notice(Some(&line));
            }
            None => self.connecting(),
        }
    }
}

const UNLOCK_THE_IPHONE: &str = "Unlock your iPhone to start CarPlay";

/// One plain line for the driver: what to do on the iPhone, or, for a failure, which step of the bring-up
/// (`reached`) failed. The failure's own message is for the log. None for plain connecting.
fn status_line(status: &LinkStatus, reached: &LinkStatus) -> Option<String> {
    let line = match status {
        LinkStatus::Starting => return None,
        LinkStatus::CallingPhone | LinkStatus::ConnectingControl => "Connecting to your iPhone…".to_owned(),
        LinkStatus::BluetoothPairing(PairingPrompt::Unlock) => "Unlock your iPhone to pair it".to_owned(),
        LinkStatus::BluetoothPairing(PairingPrompt::ConfirmCode(code)) => {
            format!("Confirm code {code:06} on your iPhone")
        }
        LinkStatus::BluetoothPairing(PairingPrompt::EnterPasskey(code)) => {
            format!("Enter code {code:06} on your iPhone")
        }
        LinkStatus::Joining { known_phone: true } => "Waiting for your iPhone to join the Wi-Fi…".to_owned(),
        LinkStatus::Joining { known_phone: false } => "Accept CarPlay on your iPhone".to_owned(),
        LinkStatus::Pairing => "Unlock your iPhone and tap Trust".to_owned(),
        LinkStatus::Locked { .. } => UNLOCK_THE_IPHONE.to_owned(),
        LinkStatus::Failed { retry_millis, .. } => format!(
            "{}. Retrying in {} s",
            failure_line(reached),
            retry_millis.div_ceil(1_000)
        ),
    };
    Some(line)
}

fn failure_line(reached: &LinkStatus) -> &'static str {
    match reached {
        LinkStatus::Starting | LinkStatus::Failed { .. } | LinkStatus::Locked { .. } => "CarPlay couldn't start",
        LinkStatus::CallingPhone => "Couldn't reach your iPhone",
        LinkStatus::BluetoothPairing(_) => "Couldn't pair with your iPhone",
        LinkStatus::Joining { .. } => "Your iPhone didn't join the Wi-Fi",
        LinkStatus::Pairing => "Your iPhone didn't trust this computer",
        LinkStatus::ConnectingControl => "Couldn't connect to your iPhone",
    }
}

fn describe(status: &LinkStatus) -> String {
    match status {
        LinkStatus::Starting => "starting".to_owned(),
        LinkStatus::CallingPhone => "calling the iPhone over Bluetooth".to_owned(),
        LinkStatus::BluetoothPairing(PairingPrompt::Unlock) => {
            "pairing over Bluetooth; the iPhone shows the request only while unlocked".to_owned()
        }
        LinkStatus::Joining { known_phone } => format!(
            "the {} iPhone is to join the Wi-Fi",
            if *known_phone { "known" } else { "new" }
        ),
        LinkStatus::Pairing => "waiting for Trust on the iPhone".to_owned(),
        LinkStatus::BluetoothPairing(PairingPrompt::ConfirmCode(code)) => {
            format!("Bluetooth pairing: the Mac confirmed {code:06}; waiting for Pair on the iPhone")
        }
        LinkStatus::BluetoothPairing(PairingPrompt::EnterPasskey(code)) => {
            format!("Bluetooth pairing: waiting for {code:06} to be typed on the iPhone")
        }
        LinkStatus::ConnectingControl => "opening the iAP2 control channel".to_owned(),
        LinkStatus::Failed { message, retry_millis } => {
            format!("failed: {message}; the next try in {} s", retry_millis.div_ceil(1_000))
        }
        LinkStatus::Locked { .. } => {
            "the iPhone is locked: unlock it to start CarPlay; trying again until then".to_owned()
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// One thread that keeps the iPhone's input in order: a press, its moves and its release, a key and a tap. Writes to
/// the iPhone's socket can block; the window's threads only enqueue.
struct InputSender {
    jobs: Mutex<Option<crossbeam_channel::Sender<Job>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl InputSender {
    fn start() -> Self {
        let (jobs, queue) = crossbeam_channel::unbounded::<Job>();
        let thread = std::thread::Builder::new()
            .name("touch-sender".to_owned())
            .spawn(move || {
                for job in queue {
                    job();
                }
            })
            .inspect_err(|error| tracing::error!("the input sender did not start: {error}"))
            .ok();
        Self {
            jobs: Mutex::new(Some(jobs)),
            thread: Mutex::new(thread),
        }
    }

    fn execute(&self, job: impl FnOnce() + Send + 'static) {
        if let Some(jobs) = self.jobs.lock().as_ref() {
            let _ = jobs.send(Box::new(job));
        }
    }

    /// Waits up to `wait` for what was queued before.
    fn flush(&self, wait: Duration) -> bool {
        let (done_tx, done) = crossbeam_channel::bounded(1);
        self.execute(move || {
            let _ = done_tx.send(());
        });
        done.recv_timeout(wait).is_ok()
    }

    fn close(&self, wait: Duration) {
        self.jobs.lock().take();
        let Some(thread) = self.thread.lock().take() else {
            return;
        };
        let deadline = Instant::now() + wait;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

fn same_link(a: &Arc<dyn PhoneLink>, b: &Arc<dyn PhoneLink>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

#[derive(Default)]
struct KnobState {
    owners: KnobOwners,
    session: Option<Arc<dyn PhoneLink>>,
}

struct InputState {
    keys: KeyControls,
    mods: Modifiers,
}

/// What the app hands its core: the window, the media sink and the connection, with the settings it applies.
pub(crate) struct CoreParts {
    pub(crate) window: Arc<dyn AppWindow>,
    pub(crate) sink: Arc<CarPlayMediaSink>,
    pub(crate) volume: Arc<Volume>,
    pub(crate) connection: Arc<dyn PhoneConnection>,
    pub(crate) night_mode: NightMode,
    pub(crate) system_dark: Arc<dyn Fn() -> Option<bool> + Send + Sync>,
    pub(crate) controls: ControlsConfig,
    pub(crate) picture: (u32, u32),
    pub(crate) config_path: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) edit_file: Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>,
}

/// The running app without its window loop: the connection's status in the title and the log, the live link that
/// the window's input drives, CarPlay's look, and the close.
pub(crate) struct AppCore {
    this: Weak<Self>,
    window: Arc<dyn AppWindow>,
    title: MainTitle,
    sink: Arc<CarPlayMediaSink>,
    volume: Arc<Volume>,
    connection: Arc<dyn PhoneConnection>,
    night_mode: NightMode,
    system_dark: Arc<dyn Fn() -> Option<bool> + Send + Sync>,
    last_night: Mutex<Option<bool>>,
    config_path: PathBuf,
    config_dir: PathBuf,
    edit_file: Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>,
    active: RwLock<Option<Arc<dyn PhoneLink>>>,
    contacts: Mutex<TouchContacts>,
    fingers_down: AtomicUsize,
    pending: TouchQueue,
    input: Mutex<InputState>,
    knobs: Mutex<KnobState>,
    sender: InputSender,
    cluster_closed: AtomicBool,
    closed: Mutex<bool>,
    closing: Condvar,
    theme_watch: Mutex<Option<JoinHandle<()>>>,
    last_failure: Mutex<Option<String>>,
    shutdown: Mutex<Shutdown>,
    shut: Condvar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shutdown {
    Open,
    Closing,
    Closed,
}

impl AppCore {
    pub(crate) fn start(parts: CoreParts) -> Arc<Self> {
        let core = Arc::new_cyclic(|this: &Weak<Self>| Self {
            this: this.clone(),
            title: MainTitle::new(parts.window.clone(), parts.picture),
            window: parts.window,
            sink: parts.sink,
            volume: parts.volume,
            connection: parts.connection,
            night_mode: parts.night_mode,
            system_dark: parts.system_dark,
            last_night: Mutex::new(None),
            config_path: parts.config_path,
            config_dir: parts.config_dir,
            edit_file: parts.edit_file,
            active: RwLock::new(None),
            contacts: Mutex::new(TouchContacts::default()),
            fingers_down: AtomicUsize::new(0),
            pending: TouchQueue::new(),
            input: Mutex::new(InputState {
                keys: KeyControls::new(true, parts.controls),
                mods: Modifiers::NONE,
            }),
            knobs: Mutex::new(KnobState::default()),
            sender: InputSender::start(),
            cluster_closed: AtomicBool::new(false),
            closed: Mutex::new(false),
            closing: Condvar::new(),
            theme_watch: Mutex::new(None),
            last_failure: Mutex::new(None),
            shutdown: Mutex::new(Shutdown::Open),
            shut: Condvar::new(),
        });
        let this = core.this.clone();
        core.connection.set_on_status(Arc::new(move |status| {
            if let Some(core) = this.upgrade() {
                core.status(&status);
            }
        }));
        let this = core.this.clone();
        core.sink.screens().set_on_cluster_stream(Some(Arc::new(move || {
            if let Some(core) = this.upgrade()
                && core.cluster_closed.load(Ordering::Acquire)
            {
                core.stop_cluster_ui();
            }
        })));
        let this = core.this.clone();
        core.connection.set_on_link(Arc::new(move |link| {
            if let Some(core) = this.upgrade() {
                core.linked(link);
            }
        }));
        if core.night_mode == NightMode::System {
            let this = core.this.clone();
            match std::thread::Builder::new()
                .name("theme-watch".to_owned())
                .spawn(move || Self::watch_theme(&this))
            {
                Ok(handle) => *core.theme_watch.lock() = Some(handle),
                Err(error) => tracing::warn!("the system theme is not watched: {error}"),
            }
        }
        core.title.connecting();
        core.connection.start();
        core
    }

    pub(crate) fn active(&self) -> Option<Arc<dyn PhoneLink>> {
        self.active.read().clone()
    }

    /// A failure that recurs on every retry is warned of once; the window keeps showing it.
    fn status(&self, status: &LinkStatus) {
        let failure = match status {
            LinkStatus::Failed { message, .. } => Some(message.as_str()),
            LinkStatus::Locked { .. } => Some(UNLOCK_THE_IPHONE),
            _ => None,
        };
        match failure {
            Some(failure) => {
                let repeated = self.last_failure.lock().replace(failure.to_owned()).as_deref() == Some(failure);
                if repeated {
                    tracing::debug!("bring-up {}", describe(status));
                } else {
                    tracing::warn!("bring-up {}", describe(status));
                }
            }
            None => tracing::info!("bring-up: {}", describe(status)),
        }
        if self.active().is_none() {
            self.title.status(status);
        }
    }

    /// The connection's link went live, or ended (None). One retired by Reconnect or the close ends unheard.
    fn linked(&self, link: Option<Arc<dyn PhoneLink>>) {
        match link {
            Some(link) => {
                *self.active.write() = Some(link.clone());
                self.last_failure.lock().take();
                tracing::info!("CarPlay session active");
                self.session_changed();
                self.title.reconnecting.store(false, Ordering::Release);
                self.title.session();
                self.send_theme(link);
            }
            None => {
                if self.active.write().take().is_some() {
                    tracing::info!("CarPlay session ended");
                    self.session_changed();
                    self.window.clear_picture();
                    self.title.reconnecting.store(true, Ordering::Release);
                    self.title.connecting();
                }
            }
        }
    }

    fn session_changed(&self) {
        let mut contacts = self.contacts.lock();
        contacts.clear();
        self.pending.clear();
    }

    fn night(&self) -> Option<bool> {
        match self.night_mode {
            NightMode::Light => Some(false),
            NightMode::Dark => Some(true),
            NightMode::System => Some((self.system_dark)().unwrap_or(false)),
            NightMode::Phone => None,
        }
    }

    fn send_theme(&self, link: Arc<dyn PhoneLink>) {
        let Some(night) = self.night() else {
            return;
        };
        *self.last_night.lock() = Some(night);
        self.sender.execute(move || {
            let theme = if night { "dark" } else { "light" };
            if link.night_mode(night) {
                tracing::info!("CarPlay theme {theme} sent");
            } else {
                tracing::info!("CarPlay theme {theme} queued until the event channel opens");
            }
        });
    }

    fn watch_theme(this: &Weak<Self>) {
        loop {
            let Some(core) = this.upgrade() else {
                return;
            };
            {
                let mut closed = core.closed.lock();
                if !*closed {
                    core.closing.wait_for(&mut closed, THEME_POLL);
                }
                if *closed {
                    return;
                }
            }
            if let Some(link) = core.active()
                && core.night() != *core.last_night.lock()
            {
                core.send_theme(link);
            }
        }
    }

    pub(crate) fn input(&self, event: InputEvent) {
        match event {
            InputEvent::Pointer(contact) => self.pointer(contact),
            InputEvent::Key { key, pressed, repeat } => {
                let control = {
                    let mut input = self.input.lock();
                    if let Some(held) = modifier(&key) {
                        held.apply(&mut input.mods, pressed);
                        return;
                    }
                    let Some(key) = map_key(&key) else {
                        return;
                    };
                    let action = match (pressed, repeat) {
                        (true, false) => KeyAction::Press,
                        (true, true) => KeyAction::Repeat,
                        (false, _) => KeyAction::Release,
                    };
                    let mods = input.mods;
                    input.keys.key(key, action, mods)
                };
                self.send(control);
            }
            InputEvent::Wheel { steps } => {
                let control = self.input.lock().keys.scroll(f64::from(steps));
                self.send(control);
            }
            InputEvent::Focus(false) => {
                self.input.lock().mods = Modifiers::NONE;
                self.send(Some(Control::Knob(Knob::new(KnobInput::default(), false))));
            }
            InputEvent::ClusterClosed => {
                self.cluster_closed.store(true, Ordering::Release);
                self.stop_cluster_ui();
            }
            InputEvent::Focus(true) | InputEvent::CloseRequested => {}
        }
    }

    /// With its window closed, the iPhone is told nobody sees its cluster view, so it stops drawing it; the stream
    /// and the session go on.
    fn stop_cluster_ui(&self) {
        let this = self.this.clone();
        self.sender.execute(move || {
            if let Some(link) = this.upgrade().and_then(|core| core.active()) {
                let stopped = link.cluster_ui(false);
                tracing::info!("cluster window closed; the iPhone's cluster view stopped={stopped}");
            }
        });
    }

    /// Only the send needs a session: the contacts are tracked without one. Offering under the contacts lock keeps
    /// the frames in the order they were made.
    fn pointer(&self, contact: PointerContact) {
        {
            let mut contacts = self.contacts.lock();
            let Some(frame) = contacts.apply(contact) else {
                return;
            };
            let down = frame.points.iter().filter(|point| point.down).count();
            let before = self.fingers_down.swap(down, Ordering::Relaxed);
            if self.active().is_none() {
                return;
            }
            if down > 1 && down != before {
                let slots: Vec<i32> = frame
                    .points
                    .iter()
                    .filter(|point| point.down)
                    .map(|point| point.id)
                    .collect();
                tracing::info!("touchscreen: {down} fingers sent to the iPhone together, in slots {slots:?}");
            }
            self.pending.offer(frame);
        }
        let this = self.this.clone();
        self.sender.execute(move || {
            let Some(core) = this.upgrade() else {
                return;
            };
            if let Some(points) = core.pending.poll()
                && let Some(link) = core.active()
            {
                link.control().touch(&points);
            }
        });
    }

    fn edit_settings(&self) {
        let path = self.config_path.display();
        match (self.edit_file)(&self.config_path) {
            Ok(()) => tracing::info!("settings: {path} opened in the text editor; restart cars to apply changes"),
            Err(error) => tracing::warn!("settings: {path} did not open ({error}); edit it and restart cars"),
        }
    }

    fn screenshot(&self) {
        let Some(frame) = self.window.picture() else {
            tracing::info!("screenshot not saved: there is no CarPlay picture yet");
            return;
        };
        let unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        let file = screenshot::screenshot_file(&self.config_dir, unix_seconds);
        let saving = std::thread::Builder::new()
            .name("screenshot".to_owned())
            .spawn(move || match screenshot::save(&frame, &file) {
                Ok(()) => tracing::info!("screenshot {}x{}: {}", frame.width, frame.height, file.display()),
                Err(error) => tracing::warn!("screenshot not saved: {error:#}"),
            });
        if let Err(error) = saving {
            tracing::warn!("screenshot not saved: {error}");
        }
    }

    /// The app's own controls act at once; the rest go to the live session through the input sender.
    fn send(&self, control: Option<Control>) {
        let Some(control) = control else {
            return;
        };
        match control {
            Control::Reconnect => return self.reconnect(),
            Control::Settings => return self.edit_settings(),
            Control::Screenshot => return self.screenshot(),
            Control::Fullscreen => return self.window.toggle_fullscreen(),
            Control::VolumeStep(steps) => {
                self.volume.change(steps);
                tracing::info!("volume {}", self.volume.level());
                return;
            }
            Control::MuteToggle => {
                self.volume.toggle_mute();
                tracing::info!("sound {}", if self.volume.muted() { "muted" } else { "on" });
                return;
            }
            Control::Knob(_) | Control::Media(_) | Control::Telephony(_) | Control::Siri => {}
        }
        let Some(session) = self.active() else {
            return;
        };
        let this = self.this.clone();
        self.sender.execute(move || {
            let Some(core) = this.upgrade() else {
                return;
            };
            if !core.active().is_some_and(|active| same_link(&active, &session)) {
                return;
            }
            let mut knobs = core.knobs.lock();
            if !knobs.session.as_ref().is_some_and(|known| same_link(known, &session)) {
                knobs.owners.clear();
                knobs.session = Some(session.clone());
            }
            let target = session.control();
            match control {
                Control::Knob(knob) => {
                    for step in knobs.owners.apply("local", knob) {
                        target.knob(step.input, step.momentary);
                    }
                }
                Control::Media(key) => target.media(key),
                Control::Telephony(key) => target.call(key),
                Control::Siri => target.voice_assistant(),
                _ => {}
            }
        });
    }

    /// Retires the session unheard and starts the next bring-up, off the window's threads.
    fn reconnect(&self) {
        tracing::info!("reconnecting at the user's request");
        self.title.reconnect();
        self.sink.fade_out();
        if self.active.write().take().is_some() {
            self.session_changed();
        }
        self.window.clear_picture();
        let connection = self.connection.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("reconnect".to_owned())
            .spawn(move || connection.restart())
        {
            tracing::error!("reconnect did not start: {error}");
        }
    }

    /// Each step logged as it starts and with how long it took; one that panics is logged and the next one runs.
    fn close_in_steps(&self) {
        tracing::info!("closing: the shutdown runs");
        let steps: [(&str, &dyn Fn()); 6] = [
            ("sound", &|| self.sink.fade_out()),
            ("controls", &|| {
                self.sender.flush(SENDER_FLUSH);
            }),
            ("theme watch", &|| {
                *self.closed.lock() = true;
                self.closing.notify_all();
            }),
            ("CarPlay session", &|| {
                self.connection.stop();
                self.connection.close();
            }),
            ("media", &|| self.sink.close()),
            ("touch sender", &|| self.sender.close(SENDER_FLUSH)),
        ];
        for (name, step) in steps {
            let start = Instant::now();
            tracing::info!("closing: {name}");
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)).is_err() {
                tracing::error!("closing: {name} failed");
            }
            tracing::info!("closing: {name} done in {} ms", start.elapsed().as_millis());
        }
        if self.active.write().take().is_some() {
            self.window.clear_picture();
        }
        self.title.not_connected();
        if let Some(handle) = self.theme_watch.lock().take() {
            let _ = handle.join();
        }
    }

    /// Closes once, on its own thread; every caller waits for that close, and gets false when it outlasted `budget`.
    pub(crate) fn close_within(&self, budget: Duration) -> bool {
        let mut shutdown = self.shutdown.lock();
        if *shutdown == Shutdown::Open {
            let Some(core) = self.this.upgrade() else {
                return true;
            };
            let spawned = std::thread::Builder::new().name("closing".to_owned()).spawn(move || {
                core.close_in_steps();
                *core.shutdown.lock() = Shutdown::Closed;
                core.shut.notify_all();
            });
            if let Err(error) = spawned {
                tracing::error!("closing did not start: {error}");
                return false;
            }
            *shutdown = Shutdown::Closing;
        }
        self.shut
            .wait_while_for(&mut shutdown, |shutdown| *shutdown != Shutdown::Closed, budget);
        *shutdown == Shutdown::Closed
    }
}

#[derive(Clone, Copy)]
enum ModifierKey {
    Shift,
    Ctrl,
    Alt,
}

impl ModifierKey {
    fn apply(self, mods: &mut Modifiers, held: bool) {
        match self {
            Self::Shift => mods.shift = held,
            Self::Ctrl => mods.ctrl = held,
            Self::Alt => mods.alt = held,
        }
    }
}

fn modifier(key: &WinitKey) -> Option<ModifierKey> {
    match key {
        WinitKey::Named(NamedKey::Shift) => Some(ModifierKey::Shift),
        WinitKey::Named(NamedKey::Control) => Some(ModifierKey::Ctrl),
        WinitKey::Named(NamedKey::Alt) => Some(ModifierKey::Alt),
        _ => None,
    }
}

/// The window's key as the bindings name it; None for keys no binding can name.
fn map_key(key: &WinitKey) -> Option<Key> {
    match key {
        WinitKey::Named(named) => Some(match named {
            NamedKey::ArrowLeft => Key::Left,
            NamedKey::ArrowRight => Key::Right,
            NamedKey::ArrowUp => Key::Up,
            NamedKey::ArrowDown => Key::Down,
            NamedKey::Enter => Key::Enter,
            NamedKey::Escape => Key::Escape,
            NamedKey::Tab => Key::Tab,
            NamedKey::Backspace => Key::Backspace,
            NamedKey::Space => Key::Space,
            NamedKey::Home => Key::Home,
            NamedKey::End => Key::End,
            NamedKey::Insert => Key::Insert,
            NamedKey::Delete => Key::Delete,
            NamedKey::PageUp => Key::PageUp,
            NamedKey::PageDown => Key::PageDown,
            NamedKey::MediaTrackPrevious => Key::MediaPrevious,
            NamedKey::MediaPlayPause => Key::MediaPlayPause,
            NamedKey::MediaTrackNext => Key::MediaNext,
            other => return function_key(*other).map(Key::Function),
        }),
        WinitKey::Character(text) => {
            let mut chars = text.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            match c {
                'a'..='z' | 'A'..='Z' => Some(Key::Letter(c.to_ascii_uppercase())),
                '0'..='9' => c
                    .to_digit(10)
                    .and_then(|digit| u8::try_from(digit).ok())
                    .map(Key::Digit),
                '-' => Some(Key::Minus),
                '=' => Some(Key::Equal),
                ' ' => Some(Key::Space),
                _ => None,
            }
        }
        _ => None,
    }
}

fn function_key(key: NamedKey) -> Option<u8> {
    const KEYS: [NamedKey; 25] = [
        NamedKey::F1,
        NamedKey::F2,
        NamedKey::F3,
        NamedKey::F4,
        NamedKey::F5,
        NamedKey::F6,
        NamedKey::F7,
        NamedKey::F8,
        NamedKey::F9,
        NamedKey::F10,
        NamedKey::F11,
        NamedKey::F12,
        NamedKey::F13,
        NamedKey::F14,
        NamedKey::F15,
        NamedKey::F16,
        NamedKey::F17,
        NamedKey::F18,
        NamedKey::F19,
        NamedKey::F20,
        NamedKey::F21,
        NamedKey::F22,
        NamedKey::F23,
        NamedKey::F24,
        NamedKey::F25,
    ];
    KEYS.iter()
        .position(|candidate| *candidate == key)
        .and_then(|index| u8::try_from(index + 1).ok())
}

/// The system's dark mode, as display.theme=system follows it; None when it cannot be told.
fn system_dark() -> Option<bool> {
    let output = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
    };
    if cfg!(target_os = "macos") {
        let result = output("defaults", &["read", "-g", "AppleInterfaceStyle"])?;
        Some(
            String::from_utf8_lossy(&result.stdout)
                .trim()
                .eq_ignore_ascii_case("dark"),
        )
    } else if cfg!(windows) {
        let result = output(
            "reg",
            &[
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
                "/v",
                "AppsUseLightTheme",
            ],
        )?;
        let text = String::from_utf8_lossy(&result.stdout).to_lowercase();
        result.status.success().then(|| text.contains("0x0"))
    } else {
        let result = output("gsettings", &["get", "org.gnome.desktop.interface", "color-scheme"])?;
        result
            .status
            .success()
            .then(|| String::from_utf8_lossy(&result.stdout).contains("dark"))
    }
}

/// What `cars devices` lists: each platform backend's own view.
struct AppDevices;

impl DeviceSources for AppDevices {
    fn usb_devices(&self) -> Result<Vec<cars_usb::UsbDeviceInfo>, String> {
        cli::SystemDevices.usb_devices()
    }

    fn paired_devices(&self) -> Result<Vec<cars_platform::PairedDevice>, String> {
        cli::SystemDevices.paired_devices()
    }

    fn audio_outputs(&self) -> Result<Vec<String>, String> {
        Ok(AudioDevices::outputs())
    }

    fn audio_inputs(&self) -> Result<Vec<String>, String> {
        Ok(AudioDevices::inputs())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
    use std::sync::LazyLock;

    use cars_airplay::{AirPlayConfig, AirPlayMediaHandler, CarPlayMediaEngine};
    use cars_core::DuplexStream;
    use cars_core::net::{OsNetStack, ScopedAddress};
    use cars_crypto::OsRandom;
    use cars_iap2::{CsmSession, Iap2WirelessControlResult, WirelessControlArgs};
    use cars_mfi::MfiError;
    use cars_session::data::feed::NoPhoneDataTap;
    use cars_session::{
        MediaKey, PhoneControl, SessionError, TouchPoint, WirelessHotspotBackend, WirelessHotspotInfo,
        WirelessHotspotManager,
    };
    use cars_testkit::fake_phone::FakePhone;
    use crossbeam_channel::{Receiver, Sender};

    use super::*;
    use crate::input::key_controls::WheelAction;
    use crate::stores::tests::TempDir;
    use crate::window::input::{PointerPhase, PointerSource};

    const TIMEOUT: Duration = Duration::from_secs(10);
    const PASSPHRASE: &str = "Zq7-core-passphrase";
    const RADIO: &str = "02:00:00:00:00:01";

    static CAPTURED: LazyLock<Arc<Mutex<Vec<u8>>>> = LazyLock::new(|| Arc::new(Mutex::new(Vec::new())));

    struct CaptureWriter;

    impl Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            CAPTURED.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Every thread's log at trace level, as the app's file would get it with --log-level trace.
    fn captured_log() -> Arc<Mutex<Vec<u8>>> {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(|| CaptureWriter)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
        });
        CAPTURED.clone()
    }

    fn await_true(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !condition() {
            assert!(Instant::now() < deadline, "{what} not within 10 s");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn hex(bytes: &[u8], upper: bool, separator: &str) -> String {
        bytes
            .iter()
            .map(|byte| {
                if upper {
                    format!("{byte:02X}")
                } else {
                    format!("{byte:02x}")
                }
            })
            .collect::<Vec<_>>()
            .join(separator)
    }

    #[derive(Default)]
    struct RecordingWindow {
        titles: Mutex<Vec<String>>,
        notice: Mutex<Option<String>>,
        clears: AtomicU64,
        fullscreen_toggles: AtomicU64,
        picture: Mutex<Option<VideoFrame>>,
    }

    impl RecordingWindow {
        fn title(&self) -> String {
            self.titles.lock().last().cloned().unwrap_or_default()
        }
    }

    impl AppWindow for RecordingWindow {
        fn set_title(&self, title: &str) {
            self.titles.lock().push(title.to_owned());
        }

        fn set_notice(&self, notice: Option<&str>) {
            *self.notice.lock() = notice.map(str::to_owned);
        }

        fn clear_picture(&self) {
            self.clears.fetch_add(1, Ordering::SeqCst);
        }

        fn toggle_fullscreen(&self) {
            self.fullscreen_toggles.fetch_add(1, Ordering::SeqCst);
        }

        fn picture(&self) -> Option<VideoFrame> {
            self.picture.lock().clone()
        }
    }

    impl VideoOutput for RecordingWindow {
        fn present(&self, _screen: ScreenKind, _frame: VideoFrame) {}

        fn active(&self, _screen: ScreenKind, _active: bool) {}
    }

    fn signature() -> Vec<u8> {
        (0u8..64).map(|i| 0xa5 ^ i.wrapping_mul(29)).collect()
    }

    struct FakeMfi;

    impl MfiAuthenticator for FakeMfi {
        fn protocol_major(&self) -> Result<u8, MfiError> {
            Ok(3)
        }

        fn read_certificate(&self, _maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
            Ok(vec![0x30, 0x82, 0x01, 0x00, 0x42])
        }

        fn sign_challenge(&self, _challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
            Ok(signature())
        }
    }

    #[derive(Default)]
    struct SilentLink {
        closed: Mutex<bool>,
        changed: Condvar,
    }

    impl DuplexStream for SilentLink {
        fn send(&self, _data: &[u8]) -> std::io::Result<()> {
            Ok(())
        }

        fn recv(&self, _max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>> {
            let mut closed = self.closed.lock();
            if !*closed {
                self.changed
                    .wait_for(&mut closed, Duration::from_millis(timeout_millis.min(100)));
            }
            Ok(closed.then(Vec::new))
        }

        fn close(&self) {
            *self.closed.lock() = true;
            self.changed.notify_all();
        }
    }

    fn loopback() -> ScopedAddress {
        ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    struct FakeNetwork(WirelessHotspotInfo);

    impl WirelessHotspotManager for FakeNetwork {
        fn start(&self, _timeout_millis: u64) -> Result<WirelessHotspotInfo, SessionError> {
            Ok(self.0.clone())
        }

        fn close(&self) {}
    }

    struct NoAdvertisement;

    impl Closeable for NoAdvertisement {
        fn close(&self) {}
    }

    /// This PC without Wi-Fi, Bluetooth or Bonjour: the network is loopback, the iPhone's Bluetooth link never
    /// speaks, and the AirPlay port goes to the test instead of the air.
    struct FakeParts {
        advertised: Sender<u16>,
    }

    impl WirelessParts for FakeParts {
        fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
            Some(Arc::new(FakeMfi))
        }

        fn network(&self, now: &SessionConfig) -> Result<Box<dyn WirelessHotspotManager>, SessionError> {
            let wifi = now
                .wifi
                .clone()
                .ok_or_else(|| SessionError::Network("no Wi-Fi".to_owned()))?;
            Ok(Box::new(FakeNetwork(WirelessHotspotInfo {
                ssid: wifi.ssid,
                passphrase: wifi.passphrase,
                security: wifi.security,
                channel: 36,
                frequency_mhz: Some(5180),
                bssid: None,
                interface_name: Some("lo".to_owned()),
                host_address: Some(loopback()),
                band_label: "5GHz".to_owned(),
                backend: WirelessHotspotBackend::ExistingWifi,
                host_addresses: vec![loopback()],
                access_point_bssid: None,
            })))
        }

        fn radio_address(&self) -> Result<String, SessionError> {
            Ok(RADIO.to_owned())
        }

        fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
            CarPlayMediaEngine::new(sink, microphone_enabled)
        }

        fn advertise(
            &self,
            config: &AirPlayConfig,
            _identity: &AirPlayIdentity,
            _addresses: &[ScopedAddress],
        ) -> Result<Box<dyn Closeable>, SessionError> {
            let _ = self.advertised.send(config.port);
            Ok(Box::new(NoAdvertisement))
        }

        fn connect_iphone(
            &self,
            _now: &SessionConfig,
            _on_pairing: cars_platform::PairingObserver,
        ) -> Result<Arc<dyn DuplexStream>, SessionError> {
            Ok(Arc::new(SilentLink::default()))
        }

        fn control(
            &self,
            session: Arc<dyn CsmSession>,
            _args: WirelessControlArgs,
        ) -> Result<Iap2WirelessControlResult, SessionError> {
            while !session.is_closed() {
                if session.recv(50).is_err() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Err(SessionError::Io(std::io::Error::other("iAP2 link ended")))
        }
    }

    fn write_config(dir: &Path, extra: &str) -> PathBuf {
        let path = dir.join(crate::config::CONFIG_FILE);
        std::fs::write(
            &path,
            format!("[wifi]\nssid = \"Home\"\npassphrase = \"{PASSPHRASE}\"\n{extra}"),
        )
        .unwrap();
        path
    }

    fn wireless_core(dir: &TempDir, window: &Arc<RecordingWindow>) -> (Arc<AppCore>, Receiver<u16>, AirPlayIdentity) {
        let config_path = write_config(dir.path(), "[screen]\nnight_mode = \"dark\"\n");
        let config = Config::load_or_create(&config_path).unwrap();
        let identity = stores::load_identity(dir.path()).unwrap();
        let pairings = stores::load_pairings(dir.path()).unwrap();
        let session = session_config(&config, identity.clone(), pairings);
        let volume = Arc::new(Volume::new(Volume::MAX, false));
        let sink = media_sink(window.clone(), Arc::new(NullLines), None, volume.clone()).unwrap();
        let (advertised_tx, advertised) = crossbeam_channel::unbounded();
        let carplay = WirelessCarPlay {
            air_play: Arc::new(|now: &SessionConfig| {
                Ok(AirPlayConfig {
                    port: 0,
                    ..CarPlayConfig::air_play(now)?
                })
            }),
            keyframes: keyframes(&sink),
            iphone_known: Arc::new(|| false),
        };
        let connection = WirelessBootstrap::new(
            session,
            sink.clone() as Arc<dyn MediaSink>,
            Arc::new(AppSessions),
            Arc::new(NoPhoneDataTap),
            carplay,
            300,
            Arc::new(move || {
                Ok(Arc::new(FakeParts {
                    advertised: advertised_tx.clone(),
                }) as Arc<dyn WirelessParts>)
            }),
        );
        let core = AppCore::start(CoreParts {
            window: window.clone(),
            sink,
            volume,
            connection,
            night_mode: config.screen.night_mode,
            system_dark: Arc::new(|| None),
            controls: ControlsConfig::default(),
            picture: (config.screen.width, config.screen.height),
            config_dir: dir.path().to_owned(),
            config_path,
            edit_file: Arc::new(|_| Ok(())),
        });
        (core, advertised, identity)
    }

    #[test]
    fn each_reading_takes_the_settings_file_as_it_is_now_with_the_started_identity() {
        let dir = TempDir::new();
        let config_path = write_config(dir.path(), "");
        let identity = stores::load_identity(dir.path()).unwrap();
        let pairings = stores::load_pairings(dir.path()).unwrap();
        let started = session_config(&Config::load_or_create(&config_path).unwrap(), identity, pairings);
        let read = settings_reader(
            &config_path,
            &started,
            ScreenOverrides::default(),
            ClusterOverrides::default(),
            None,
        );
        assert_eq!(read().unwrap().wifi.unwrap().ssid, "Home");
        assert!(read().unwrap().cluster.is_some());
        let overridden = ScreenOverrides {
            size: Some((720, 1920)),
            fps: Some(30),
            physical_mm: None,
        };
        let cluster_off = ClusterOverrides {
            enabled: Some(false),
            size: None,
        };
        let now = settings_reader(&config_path, &started, overridden, cluster_off, None)().unwrap();
        let screen = now.screen;
        assert_eq!((screen.width, screen.height, screen.fps), (720, 1920, 30));
        assert_eq!(screen.physical_mm, (113, 300));
        assert!(now.cluster.is_none());

        std::fs::write(
            &config_path,
            format!("[wifi]\nssid = \"Office\"\npassphrase = \"{PASSPHRASE}\"\n"),
        )
        .unwrap();
        let now = read().unwrap();
        assert_eq!(now.wifi.unwrap().ssid, "Office");
        assert_eq!(now.identity, started.identity);
        assert!(Arc::ptr_eq(&now.pairings, &started.pairings));

        std::fs::write(&config_path, "[screen]\nwidth = \"wide\"\n").unwrap();
        assert!(matches!(read(), Err(SessionError::InvalidArgument(_))));
    }

    fn next_command(phone: &FakePhone, command_type: &str) -> cars_testkit::fake_phone::EventCommand {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no {command_type} within 10 s");
            if let Some(command) = phone.recv_event(Duration::from_millis(200)).unwrap()
                && command.command_type == command_type
            {
                return command;
            }
        }
    }

    #[test]
    fn the_core_reaches_an_active_link_with_a_fake_phone_and_shuts_down_cleanly() {
        let log = captured_log();
        let dir = TempDir::new();
        let window = Arc::new(RecordingWindow::default());
        let (core, advertised, identity) = wireless_core(&dir, &window);
        let port = advertised.recv_timeout(TIMEOUT).unwrap();
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);

        let mut phone = FakePhone::connect(OsNetStack::shared(), address, Arc::new(OsRandom)).unwrap();
        phone.info().unwrap();
        let accessory = phone.pair_setup().unwrap();
        phone.pair_verify(&accessory).unwrap();
        let auth = phone.auth_setup().unwrap();
        assert_eq!(auth.signature, signature());
        let setup = phone.setup_session(false, &[]).unwrap();
        phone.connect_events(setup.event_port).unwrap();
        phone.record().unwrap();

        await_true("the active link", || core.active().is_some());
        assert_eq!(window.title(), "cars · 1280×720");
        let night = next_command(&phone, "setNightMode");
        assert!(format!("{:?}", night.body).contains("true"), "{:?}", night.body);

        core.input(InputEvent::Key {
            key: WinitKey::Named(NamedKey::Enter),
            pressed: true,
            repeat: false,
        });
        next_command(&phone, "hidSendReport");
        core.input(InputEvent::Key {
            key: WinitKey::Named(NamedKey::Enter),
            pressed: false,
            repeat: false,
        });
        next_command(&phone, "hidSendReport");

        let started = Instant::now();
        assert!(core.close_within(CLOSE_BUDGET));
        assert!(started.elapsed() < CLOSE_BUDGET);
        assert!(core.active().is_none());
        assert!(window.title().ends_with("Not connected"), "{}", window.title());
        await_true("the AirPlay port to close", || TcpStream::connect(address).is_err());
        phone.close();

        let text = String::from_utf8_lossy(&log.lock()).into_owned();
        assert!(
            text.contains("CarPlay session active"),
            "the capture missed the session"
        );
        assert!(text.contains("TRACE"), "the capture has no trace lines");
        let passphrase = PASSPHRASE.as_bytes();
        let mut secrets = vec![PASSPHRASE.to_owned()];
        for bytes in [passphrase, &identity.private_key[..], &signature()] {
            for upper in [false, true] {
                secrets.push(hex(&bytes[..8], upper, ""));
                secrets.push(hex(&bytes[..8], upper, " "));
            }
        }
        for secret in secrets {
            assert!(!text.contains(&secret), "the log shows the secret {secret}");
        }
    }

    #[derive(Default)]
    struct FakeConnection {
        calls: Mutex<Vec<&'static str>>,
        on_status: RwLock<Option<StatusCallback>>,
        on_link: RwLock<Option<LinkCallback>>,
    }

    impl FakeConnection {
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().clone()
        }

        fn status(&self, status: LinkStatus) {
            let on_status = self.on_status.read().clone().unwrap();
            on_status(status);
        }

        fn link(&self, link: Option<Arc<dyn PhoneLink>>) {
            let on_link = self.on_link.read().clone().unwrap();
            on_link(link);
        }

        fn failed(&self) {
            self.status(LinkStatus::Failed {
                message: "no iPhone".to_owned(),
                retry_millis: 5_000,
            });
        }
    }

    impl Closeable for FakeConnection {
        fn close(&self) {
            self.calls.lock().push("close");
        }
    }

    impl PhoneConnection for FakeConnection {
        fn start(&self) {
            self.calls.lock().push("start");
        }

        fn restart(&self) {
            self.calls.lock().push("restart");
        }

        fn stop(&self) {
            self.calls.lock().push("stop");
        }

        fn set_on_status(&self, f: StatusCallback) {
            *self.on_status.write() = Some(f);
        }

        fn set_on_link(&self, f: LinkCallback) {
            *self.on_link.write() = Some(f);
        }
    }

    #[derive(Default)]
    struct FakeControl {
        sent: Mutex<Vec<String>>,
    }

    impl PhoneControl for FakeControl {
        fn knob(&self, input: KnobInput, momentary: bool) {
            self.sent.lock().push(format!("knob {input:?} {momentary}"));
        }

        fn media(&self, key: MediaKey) {
            self.sent.lock().push(format!("media {key:?}"));
        }

        fn call(&self, key: cars_session::CallKey) {
            self.sent.lock().push(format!("call {key:?}"));
        }

        fn voice_assistant(&self) {
            self.sent.lock().push("siri".to_owned());
        }

        fn touch(&self, points: &[TouchPoint]) {
            let frame: Vec<String> = points
                .iter()
                .map(|point| format!("{}:{},{},{}", point.id, point.x, point.y, point.down))
                .collect();
            self.sent.lock().push(format!("touch {}", frame.join(" ")));
        }
    }

    #[derive(Default)]
    struct FakeLink {
        control: Arc<FakeControl>,
        night: Mutex<Vec<bool>>,
        cluster_ui: Mutex<Vec<bool>>,
    }

    impl PhoneLink for FakeLink {
        fn control(&self) -> Arc<dyn PhoneControl> {
            self.control.clone()
        }

        fn night_mode(&self, on: bool) -> bool {
            self.night.lock().push(on);
            true
        }

        fn keyframe(&self, _screen: ScreenKind) {}

        fn heard_nanos(&self) -> u64 {
            0
        }

        fn cluster_ui(&self, shown: bool) -> bool {
            self.cluster_ui.lock().push(shown);
            true
        }
    }

    struct Watched {
        auto: Arc<AutoConnection>,
        wired: Arc<FakeConnection>,
        wireless: Arc<FakeConnection>,
        cable: Arc<AtomicBool>,
        statuses: Receiver<LinkStatus>,
        links: Receiver<bool>,
    }

    fn auto_connection(cable: bool) -> Watched {
        let wired = Arc::new(FakeConnection::default());
        let wireless = Arc::new(FakeConnection::default());
        let cable = Arc::new(AtomicBool::new(cable));
        let probe = cable.clone();
        let auto = AutoConnection::new(
            wired.clone(),
            wireless.clone(),
            Arc::new(move || probe.load(Ordering::SeqCst)),
            Duration::from_millis(20),
        );
        let (status_tx, statuses) = crossbeam_channel::unbounded();
        let (link_tx, links) = crossbeam_channel::unbounded();
        auto.set_on_status(Arc::new(move |status| {
            let _ = status_tx.send(status);
        }));
        auto.set_on_link(Arc::new(move |link| {
            let _ = link_tx.send(link.is_some());
        }));
        Watched {
            auto,
            wired,
            wireless,
            cable,
            statuses,
            links,
        }
    }

    #[test]
    fn auto_starts_wired_with_an_iphone_on_usb_and_wireless_without() {
        let with_cable = auto_connection(true);
        with_cable.auto.start();
        assert_eq!(with_cable.wired.calls(), ["start"]);
        assert!(with_cable.wireless.calls().is_empty());

        let without = auto_connection(false);
        without.auto.start();
        without.auto.start();
        assert!(without.wired.calls().is_empty());
        assert_eq!(without.wireless.calls(), ["start"]);
        without.auto.close();
        with_cable.auto.close();
    }

    #[test]
    fn auto_falls_back_to_the_other_way_after_a_failure_and_passes_it_on() {
        let watched = auto_connection(true);
        watched.auto.start();
        watched.wired.failed();
        assert!(matches!(
            watched.statuses.recv_timeout(TIMEOUT),
            Ok(LinkStatus::Failed { .. })
        ));
        await_true("the switch to wireless", || watched.wireless.calls() == ["start"]);
        assert_eq!(watched.wired.calls(), ["start", "stop"]);

        watched.wired.status(LinkStatus::Pairing);
        watched.wireless.status(LinkStatus::CallingPhone);
        assert_eq!(watched.statuses.recv_timeout(TIMEOUT), Ok(LinkStatus::CallingPhone));
        assert!(watched.statuses.try_recv().is_err());

        watched.wireless.failed();
        await_true("the switch back to wired", || {
            watched.wired.calls() == ["start", "stop", "start"]
        });
        watched.auto.close();
        assert_eq!(watched.wired.calls().last(), Some(&"close"));
        assert_eq!(watched.wireless.calls().last(), Some(&"close"));
    }

    #[test]
    fn auto_tries_wireless_while_the_iphone_on_usb_is_locked() {
        let watched = auto_connection(true);
        watched.auto.start();
        watched.wired.status(LinkStatus::Locked { retry_millis: 5_000 });
        assert_eq!(
            watched.statuses.recv_timeout(TIMEOUT),
            Ok(LinkStatus::Locked { retry_millis: 5_000 })
        );
        await_true("the switch to wireless", || watched.wireless.calls() == ["start"]);
        watched.auto.close();
    }

    #[test]
    fn auto_switches_to_a_cable_plugged_in_but_never_cuts_a_live_session() {
        let watched = auto_connection(false);
        watched.auto.start();
        watched.wireless.link(Some(Arc::new(FakeLink::default())));
        assert_eq!(watched.links.recv_timeout(TIMEOUT), Ok(true));
        watched.cable.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert!(watched.wired.calls().is_empty());

        watched.wireless.link(None);
        assert_eq!(watched.links.recv_timeout(TIMEOUT), Ok(false));
        watched.cable.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        watched.cable.store(true, Ordering::SeqCst);
        await_true("the switch to wired", || watched.wired.calls() == ["start"]);
        assert_eq!(watched.wireless.calls(), ["start", "stop"]);

        watched.auto.stop();
        assert_eq!(watched.wired.calls(), ["start", "stop"]);
        watched.auto.close();
    }

    fn fake_core(night_mode: NightMode, dark: bool) -> (Arc<AppCore>, Arc<FakeConnection>, Arc<RecordingWindow>) {
        core_with(night_mode, dark, |parts| parts)
    }

    fn core_with(
        night_mode: NightMode,
        dark: bool,
        adjust: impl FnOnce(CoreParts) -> CoreParts,
    ) -> (Arc<AppCore>, Arc<FakeConnection>, Arc<RecordingWindow>) {
        let window = Arc::new(RecordingWindow::default());
        let volume = Arc::new(Volume::new(Volume::MAX, false));
        let sink = media_sink(window.clone(), Arc::new(NullLines), None, volume.clone()).unwrap();
        let connection = Arc::new(FakeConnection::default());
        let core = AppCore::start(adjust(CoreParts {
            window: window.clone(),
            sink,
            volume,
            connection: connection.clone(),
            night_mode,
            system_dark: Arc::new(move || Some(dark)),
            controls: ControlsConfig::default(),
            picture: (800, 480),
            config_path: PathBuf::from("config.toml"),
            config_dir: PathBuf::from("."),
            edit_file: Arc::new(|_| Ok(())),
        }));
        (core, connection, window)
    }

    #[test]
    fn the_default_fullscreen_screenshot_and_settings_keys_act_without_a_session() {
        let dir = TempDir::new();
        let edited = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
        let opened = edited.clone();
        let config_path = dir.path().join("config.toml");
        let (core, _connection, window) = core_with(NightMode::Phone, false, |parts| CoreParts {
            config_path: config_path.clone(),
            config_dir: dir.path().to_owned(),
            edit_file: Arc::new(move |file| {
                opened.lock().push(file.to_owned());
                Ok(())
            }),
            ..parts
        });
        let press = |key: WinitKey| {
            for pressed in [true, false] {
                core.input(InputEvent::Key {
                    key: key.clone(),
                    pressed,
                    repeat: false,
                });
            }
        };

        press(WinitKey::Character("f".into()));
        assert_eq!(window.fullscreen_toggles.load(Ordering::SeqCst), 1);

        press(WinitKey::Named(NamedKey::F1));
        assert_eq!(*edited.lock(), [config_path]);

        let shots = dir.path().join(screenshot::SCREENSHOT_DIR);
        press(WinitKey::Named(NamedKey::F12));
        assert!(!shots.exists(), "no picture, no screenshot");
        *window.picture.lock() = Some(screenshot::tests::i420(4, 2, 235, 128, 128));
        press(WinitKey::Named(NamedKey::F12));
        let saved = || {
            std::fs::read_dir(&shots)
                .map(|entries| entries.flatten().map(|entry| entry.path()).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        await_true("the screenshot", || {
            saved().first().is_some_and(|file| png_complete(file))
        });
        let files = saved();
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("carplay-") && name.ends_with(".png"), "{name}");
        assert_eq!(screenshot::tests::decode(&files[0]), (4, 2, vec![255; 24]));
        assert!(core.close_within(CLOSE_BUDGET));
    }

    fn png_complete(file: &Path) -> bool {
        std::fs::read(file).is_ok_and(|bytes| bytes.ends_with(&[0xae, 0x42, 0x60, 0x82]))
    }

    #[test]
    fn the_title_follows_the_bring_up_and_the_session() {
        let (core, connection, window) = fake_core(NightMode::Phone, false);
        assert_eq!(connection.calls(), ["start"]);
        assert!(window.titles.lock().is_empty(), "the window opens with the title");
        connection.status(LinkStatus::Starting);
        assert!(window.titles.lock().is_empty());
        connection.status(LinkStatus::Joining { known_phone: false });
        assert_eq!(window.title(), "cars · 800×480 · Accept CarPlay on your iPhone");
        connection.status(LinkStatus::Failed {
            message: "no Wi-Fi network is set\nsecond line".to_owned(),
            retry_millis: 5_000,
        });
        assert_eq!(
            window.title(),
            "cars · 800×480 · Your iPhone didn't join the Wi-Fi. Retrying in 5 s"
        );
        let link = Arc::new(FakeLink::default());
        connection.link(Some(link.clone()));
        assert_eq!(window.title(), "cars · 800×480");
        connection.status(LinkStatus::Starting);
        assert_eq!(window.title(), "cars · 800×480");
        connection.link(None);
        assert_eq!(window.title(), "cars · 800×480 · Reconnecting…");
        assert_eq!(window.clears.load(Ordering::SeqCst), 1);
        assert!(link.night.lock().is_empty());
        assert!(core.close_within(CLOSE_BUDGET));
        assert_eq!(connection.calls(), ["start", "stop", "close"]);
    }

    #[test]
    fn the_window_says_what_to_do_on_the_iphone_in_one_plain_line() {
        let (core, connection, window) = fake_core(NightMode::Phone, false);
        let notice = || window.notice.lock().clone().unwrap_or_default();
        assert_eq!(notice(), "Connecting…");
        connection.status(LinkStatus::Starting);
        connection.status(LinkStatus::CallingPhone);
        assert_eq!(notice(), "Connecting to your iPhone…");
        connection.status(LinkStatus::BluetoothPairing(PairingPrompt::Unlock));
        assert_eq!(notice(), "Unlock your iPhone to pair it");
        connection.status(LinkStatus::BluetoothPairing(PairingPrompt::ConfirmCode(92_734)));
        assert_eq!(notice(), "Confirm code 092734 on your iPhone");
        assert_eq!(window.title(), "cars · 800×480 · Confirm code 092734 on your iPhone");
        connection.status(LinkStatus::Failed {
            message: "RFCOMM channel 1 on AA:BB:CC:DD:EE:01 failed: general error, 0xe00002bc: the Mac has no \
                      Bluetooth pairing with the iPhone, and pairing failed: pairing with AA:BB:CC:DD:EE:01 failed: \
                      IOReturn 0x0000001f; tap Pair on the iPhone if it asks (keep it unlocked with Settings > \
                      Bluetooth open) and start again"
                .to_owned(),
            retry_millis: 5_000,
        });
        assert_eq!(notice(), "Couldn't pair with your iPhone. Retrying in 5 s");
        assert_eq!(
            window.title(),
            "cars · 800×480 · Couldn't pair with your iPhone. Retrying in 5 s"
        );

        connection.status(LinkStatus::Starting);
        assert_eq!(notice(), "Connecting…");
        connection.status(LinkStatus::CallingPhone);
        connection.status(LinkStatus::Failed {
            message: "None of the paired phones answered over Bluetooth\nsecond line".to_owned(),
            retry_millis: 4_200,
        });
        assert_eq!(notice(), "Couldn't reach your iPhone. Retrying in 5 s");
        connection.status(LinkStatus::Starting);
        connection.status(LinkStatus::Failed {
            message: "no Wi-Fi network is set: enter it on the start screen (wifi.ssid)".to_owned(),
            retry_millis: 5_000,
        });
        assert_eq!(notice(), "CarPlay couldn't start. Retrying in 5 s");
        connection.status(LinkStatus::Pairing);
        assert_eq!(notice(), "Unlock your iPhone and tap Trust");

        connection.link(Some(Arc::new(FakeLink::default())));
        assert_eq!(*window.notice.lock(), None);
        connection.link(None);
        assert_eq!(notice(), "Reconnecting…");
        assert!(core.close_within(CLOSE_BUDGET));
        assert_eq!(notice(), "Not connected");
    }

    #[test]
    fn a_locked_iphone_is_asked_to_unlock_in_the_title_and_the_window() {
        let (core, connection, window) = fake_core(NightMode::Phone, false);
        connection.status(LinkStatus::ConnectingControl);
        connection.status(LinkStatus::Locked { retry_millis: 5_000 });
        assert_eq!(window.title(), "cars · 800×480 · Unlock your iPhone to start CarPlay");
        assert_eq!(
            window.notice.lock().as_deref(),
            Some("Unlock your iPhone to start CarPlay")
        );
        connection.link(Some(Arc::new(FakeLink::default())));
        assert_eq!(*window.notice.lock(), None);
        assert!(core.close_within(CLOSE_BUDGET));
    }

    #[test]
    fn input_reaches_the_live_link_in_order() {
        let (core, connection, _window) = core_with(NightMode::System, true, |parts| CoreParts {
            controls: ControlsConfig {
                wheel: WheelAction::Knob,
                ..ControlsConfig::default()
            },
            ..parts
        });
        let key = |key: WinitKey, pressed: bool| InputEvent::Key {
            key,
            pressed,
            repeat: false,
        };
        core.input(key(WinitKey::Named(NamedKey::Enter), true));
        let link = Arc::new(FakeLink::default());
        connection.link(Some(link.clone()));
        core.input(InputEvent::Pointer(PointerContact {
            source: PointerSource::Mouse,
            phase: PointerPhase::Down,
            x: 0.25,
            y: 0.5,
        }));
        core.input(InputEvent::Pointer(PointerContact {
            source: PointerSource::Mouse,
            phase: PointerPhase::Up,
            x: 0.25,
            y: 0.5,
        }));
        core.input(key(WinitKey::Named(NamedKey::Enter), true));
        core.input(key(WinitKey::Named(NamedKey::Enter), false));
        core.input(key(WinitKey::Named(NamedKey::MediaPlayPause), true));
        core.input(InputEvent::Wheel { steps: -1 });
        assert!(core.sender.flush(TIMEOUT));
        let sent = link.control.sent.lock().clone();
        let idle = KnobInput::default();
        let select = KnobInput { select: true, ..idle };
        let step = KnobInput { wheel: 1, ..idle };
        assert_eq!(
            sent,
            [
                "touch 0:0.25,0.5,true".to_owned(),
                "touch 0:0.25,0.5,false".to_owned(),
                format!("knob {select:?} false"),
                format!("knob {idle:?} false"),
                "media PlayPause".to_owned(),
                format!("knob {step:?} false"),
                format!("knob {idle:?} false"),
            ]
        );
        assert_eq!(*link.night.lock(), [true]);
        assert!(core.close_within(CLOSE_BUDGET));
    }

    #[test]
    fn each_finger_reaches_the_link_in_its_own_slot_with_every_other_finger() {
        let (core, connection, _window) = fake_core(NightMode::Phone, false);
        let link = Arc::new(FakeLink::default());
        connection.link(Some(link.clone()));
        let finger = |id: u64, phase: PointerPhase, x: f64| {
            InputEvent::Pointer(PointerContact {
                source: PointerSource::Touch(id),
                phase,
                x,
                y: 0.5,
            })
        };
        core.input(finger(40, PointerPhase::Down, 0.25));
        core.input(finger(41, PointerPhase::Down, 0.75));
        core.input(finger(42, PointerPhase::Down, 0.5));
        core.input(finger(40, PointerPhase::Up, 0.25));
        core.input(finger(41, PointerPhase::Up, 0.75));
        assert!(core.sender.flush(TIMEOUT));
        assert_eq!(
            *link.control.sent.lock(),
            [
                "touch 0:0.25,0.5,true",
                "touch 0:0.25,0.5,true 1:0.75,0.5,true",
                "touch 0:0.25,0.5,false 1:0.75,0.5,true",
                "touch 1:0.75,0.5,false",
            ]
        );
        assert!(core.close_within(CLOSE_BUDGET));
    }

    #[test]
    fn the_systems_media_commands_reach_the_phone_once_each() {
        use crate::window::media_keys::MediaCommand;

        let (core, connection, _window) = fake_core(NightMode::Phone, false);
        let link = Arc::new(FakeLink::default());
        connection.link(Some(link.clone()));
        for command in [MediaCommand::PlayPause, MediaCommand::Next, MediaCommand::Previous] {
            for event in command.key_events() {
                core.input(event);
            }
        }
        assert!(core.sender.flush(TIMEOUT));
        assert_eq!(
            *link.control.sent.lock(),
            ["media PlayPause", "media Next", "media Previous"]
        );
        assert!(core.close_within(CLOSE_BUDGET));
    }

    #[test]
    fn a_closed_cluster_window_stops_the_iphones_cluster_view_now_and_on_each_new_stream() {
        let (core, connection, _window) = fake_core(NightMode::Phone, false);
        let link = Arc::new(FakeLink::default());
        connection.link(Some(link.clone()));
        core.input(InputEvent::ClusterClosed);
        assert!(core.sender.flush(TIMEOUT));
        assert_eq!(*link.cluster_ui.lock(), [false]);

        let fixture = window::demo::default_fixture_dir();
        let avcc = std::fs::read(fixture.join("avcC.bin")).unwrap();
        let frame = std::fs::read(fixture.join("frame0.h264")).unwrap();
        core.sink.on_screen_stream_active(111, true);
        core.sink.on_video_codec(111, cars_airplay::VideoCodec::H264);
        core.sink.on_video_config(111, &avcc);
        core.sink.on_video_frame(111, frame, 0, 0);
        await_true("the new cluster stream to be told", || {
            core.sender.flush(TIMEOUT) && link.cluster_ui.lock().len() == 2
        });
        assert_eq!(*link.cluster_ui.lock(), [false, false]);
        assert!(link.control.sent.lock().is_empty());
        assert!(core.close_within(CLOSE_BUDGET));
    }

    #[test]
    fn the_cluster_is_offered_as_set_and_its_window_names_its_size() {
        let dir = TempDir::new();
        let identity = stores::load_identity(dir.path()).unwrap();
        let pairings = stores::load_pairings(dir.path()).unwrap();
        let mut config = Config::default();
        let cluster = session_config(&config, identity.clone(), pairings.clone())
            .cluster
            .unwrap();
        assert_eq!((cluster.width, cluster.height), (1440, 540));
        assert_eq!(cluster.physical_mm, Some((292, 110)));
        assert_eq!(cluster.content, AltscreenContent::MapCard);
        assert_eq!(cluster.cards, AltscreenCards::Top);
        assert_eq!(
            cluster.areas,
            [ScreenArea {
                width: 1440,
                height: 540,
                x: 0,
                y: 0,
                safe: None
            }]
        );
        assert_eq!(cluster_window_title(&config.cluster), "cars · cluster · 1440×540");
        config.cluster.enabled = false;
        assert!(session_config(&config, identity, pairings).cluster.is_none());
    }

    #[test]
    fn reconnect_retires_the_session_and_restarts_off_the_input_thread() {
        let (core, connection, window) = fake_core(NightMode::Light, false);
        let link = Arc::new(FakeLink::default());
        connection.link(Some(link.clone()));
        assert!(core.sender.flush(TIMEOUT));
        assert_eq!(*link.night.lock(), [false]);
        core.input(InputEvent::Key {
            key: WinitKey::Character("r".into()),
            pressed: true,
            repeat: false,
        });
        core.send(Some(Control::Reconnect));
        assert!(core.active().is_none());
        assert_eq!(window.title(), "cars · 800×480 · Reconnecting…");
        await_true("the restart", || connection.calls().contains(&"restart"));
        connection.link(None);
        assert_eq!(window.clears.load(Ordering::SeqCst), 1);
        assert!(core.close_within(CLOSE_BUDGET));
    }

    #[test]
    fn closing_twice_runs_the_shutdown_once() {
        let (core, connection, _window) = fake_core(NightMode::Phone, false);
        let other = core.clone();
        let racing = std::thread::spawn(move || other.close_within(CLOSE_BUDGET));
        assert!(core.close_within(CLOSE_BUDGET));
        assert!(racing.join().unwrap());
        assert!(core.close_within(CLOSE_BUDGET));
        assert_eq!(connection.calls(), ["start", "stop", "close"]);
    }

    fn fake_interrupts(core: &Arc<AppCore>) -> (Arc<Interrupts>, Arc<AtomicU64>, Receiver<i32>) {
        let window_closes = Arc::new(AtomicU64::new(0));
        let (exit_tx, exits) = crossbeam_channel::unbounded();
        let closes = window_closes.clone();
        let interrupts = Interrupts::new(
            core.clone(),
            Box::new(move || {
                closes.fetch_add(1, Ordering::SeqCst);
            }),
            Arc::new(move |code| exit_tx.send(code).unwrap()),
        );
        (interrupts, window_closes, exits)
    }

    #[test]
    fn an_interrupt_ends_the_bring_up_and_leaves_without_the_window_loop() {
        let (core, connection, window) = fake_core(NightMode::Phone, false);
        let (interrupts, window_closes, exits) = fake_interrupts(&core);
        connection.status(LinkStatus::Joining { known_phone: true });
        let start = Instant::now();
        interrupts.interrupted();
        assert_eq!(exits.recv_timeout(CLOSE_BUDGET), Ok(INTERRUPTED_EXIT));
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        assert_eq!(connection.calls(), ["start", "stop", "close"]);
        assert_eq!(window_closes.load(Ordering::SeqCst), 1);
        assert_eq!(window.title(), "cars · 800×480 · Not connected");
        assert!(
            !interrupts.window_closed(),
            "the interrupt ends the process, not the window loop"
        );
    }

    #[test]
    fn a_second_interrupt_leaves_at_once_and_one_after_the_window_closed_is_left_to_it() {
        let (core, _connection, _window) = fake_core(NightMode::Phone, false);
        let (interrupts, _window_closes, exits) = fake_interrupts(&core);
        interrupts.interrupted();
        interrupts.interrupted();
        assert_eq!(exits.recv_timeout(CLOSE_BUDGET), Ok(INTERRUPTED_EXIT));
        assert_eq!(exits.recv_timeout(CLOSE_BUDGET), Ok(INTERRUPTED_EXIT));

        let (core, connection, _window) = fake_core(NightMode::Phone, false);
        let (interrupts, window_closes, exits) = fake_interrupts(&core);
        assert!(interrupts.window_closed());
        interrupts.interrupted();
        assert_eq!(window_closes.load(Ordering::SeqCst), 0);
        assert!(exits.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(core.close_within(CLOSE_BUDGET));
        assert_eq!(connection.calls(), ["start", "stop", "close"]);
    }

    #[test]
    fn keys_map_to_the_bindings_names() {
        assert_eq!(map_key(&WinitKey::Named(NamedKey::ArrowLeft)), Some(Key::Left));
        assert_eq!(map_key(&WinitKey::Named(NamedKey::F12)), Some(Key::Function(12)));
        assert_eq!(map_key(&WinitKey::Named(NamedKey::F25)), Some(Key::Function(25)));
        assert_eq!(
            map_key(&WinitKey::Named(NamedKey::MediaTrackNext)),
            Some(Key::MediaNext)
        );
        assert_eq!(map_key(&WinitKey::Character("r".into())), Some(Key::Letter('R')));
        assert_eq!(map_key(&WinitKey::Character("7".into())), Some(Key::Digit(7)));
        assert_eq!(map_key(&WinitKey::Character("=".into())), Some(Key::Equal));
        assert_eq!(map_key(&WinitKey::Character("é".into())), None);
        assert_eq!(map_key(&WinitKey::Character("ab".into())), None);
        assert_eq!(map_key(&WinitKey::Named(NamedKey::CapsLock)), None);
        assert!(modifier(&WinitKey::Named(NamedKey::Shift)).is_some());
    }

    #[test]
    fn mfi_files_come_from_the_configured_folder_then_the_fallback() {
        let dir = TempDir::new();
        let configured = dir.path().join("mfi");
        let fallback = dir.path().join("offline-mfi");
        let error = mfi_directory(&configured, &fallback).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!(
                "MFi files not found. Put identity.pk8 and certificate.p7b in this folder: {}",
                configured.display()
            )),
            "{error}"
        );

        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(fallback.join("identity.pk8"), b"key").unwrap();
        assert_eq!(mfi_directory(&configured, &fallback).unwrap(), fallback);

        std::fs::create_dir_all(&configured).unwrap();
        assert_eq!(mfi_directory(&configured, &fallback).unwrap(), fallback);
        std::fs::write(configured.join("certificate.p7b"), b"certificate").unwrap();
        assert_eq!(mfi_directory(&configured, &fallback).unwrap(), configured);

        let config = Config::default();
        let error = match load_mfi(&config, dir.path()) {
            Ok(_) => panic!("damaged MFi files loaded"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("incomplete, unreadable, or invalid"), "{error}");
    }

    #[test]
    fn audio_opens_without_holding_up_the_caller_and_the_first_line_waits_for_it() {
        let (release, released) = crossbeam_channel::bounded::<()>(1);
        let opened = Arc::new(AtomicBool::new(false));
        let audio = OpeningAudio::spawn({
            let opened = opened.clone();
            move || {
                let _ = released.recv();
                opened.store(true, Ordering::SeqCst);
                OpenedAudio::silent()
            }
        })
        .unwrap();
        assert!(!opened.load(Ordering::SeqCst));
        let microphone = audio.microphone();
        release.send(()).unwrap();
        let line = audio.open(48_000, 2, 100).unwrap();
        assert!(opened.load(Ordering::SeqCst));
        line.write(&[0; 8]);
        assert_eq!(line.played_frames(), 4);
        let config = cars_airplay::MicrophoneConfig::new("telephony", 16_000, 1, 96, 20, vec![0; 32]);
        let uplink = cars_airplay::MicrophoneUplink::new(OsNetStack::shared(), loopback(), 7000);
        assert!(microphone(&config, &uplink, &logging::diag()).is_none());
    }

    #[test]
    fn audio_that_fails_to_open_stays_silent() {
        let audio = OpeningAudio::spawn(|| panic!("no audio devices")).unwrap();
        let line = audio.open(44_100, 1, 100).unwrap();
        line.write(&[0; 3]);
        assert_eq!(line.played_frames(), 3);
    }

    #[test]
    fn the_session_takes_the_settings() {
        let dir = TempDir::new();
        let path = write_config(
            dir.path(),
            "[screen]\nwidth = 800\nheight = 480\nright_hand_drive = true\n[bluetooth]\niphone_address = \"AA:BB:CC:DD:EE:FF\"\n",
        );
        let config = Config::load_or_create(&path).unwrap();
        let identity = stores::load_identity(dir.path()).unwrap();
        let session = session_config(&config, identity, stores::load_pairings(dir.path()).unwrap());
        assert_eq!((session.screen.width, session.screen.height), (800, 480));
        assert_eq!(session.screen.physical_mm, (125, 75));
        assert!(session.right_hand_drive);
        assert_eq!(session.iphone_bluetooth_address.as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        let wifi = session.wifi.unwrap();
        assert_eq!((wifi.ssid.as_str(), wifi.passphrase.as_str()), ("Home", PASSPHRASE));
        assert_eq!(session.join_timeout_millis, 30_000);
        assert!(session.microphone && session.buffered_music && !session.hevc);
        assert!(!session.speech_without_8_and_16_khz);
    }

    #[test]
    fn clear_navigation_voice_reaches_the_session() {
        let dir = TempDir::new();
        let path = write_config(dir.path(), "[audio]\nclear_navigation_voice = true\n");
        let config = Config::load_or_create(&path).unwrap();
        let identity = stores::load_identity(dir.path()).unwrap();
        let session = session_config(&config, identity, stores::load_pairings(dir.path()).unwrap());
        assert!(session.speech_without_8_and_16_khz);
    }

    #[test]
    fn the_transport_follows_the_setting_and_what_this_system_has() {
        let dir = TempDir::new();
        let mut config = Config::default();
        let identity = stores::load_identity(dir.path()).unwrap();
        let pairings = stores::load_pairings(dir.path()).unwrap();
        let without_wifi = session_config(&config, identity.clone(), pairings.clone());
        config.wifi.ssid = Some("Home".to_owned());
        let with_wifi = session_config(&config, identity, pairings);
        let plan = |transport: Transport, session: &SessionConfig, usb: bool| {
            let config = Config {
                transport,
                ..Config::default()
            };
            TransportPlan::choose(&config, session, usb).ok()
        };
        assert_eq!(plan(Transport::Auto, &with_wifi, true), Some(TransportPlan::Auto));
        assert_eq!(plan(Transport::Auto, &without_wifi, true), Some(TransportPlan::Wired));
        assert_eq!(plan(Transport::Auto, &with_wifi, false), Some(TransportPlan::Wireless));
        assert_eq!(plan(Transport::Auto, &without_wifi, false), None);
        assert_eq!(plan(Transport::Wired, &without_wifi, true), Some(TransportPlan::Wired));
        assert_eq!(plan(Transport::Wired, &with_wifi, false), None);
        assert_eq!(
            plan(Transport::Wireless, &with_wifi, false),
            Some(TransportPlan::Wireless)
        );
        assert_eq!(plan(Transport::Wireless, &without_wifi, true), None);
    }

    #[test]
    fn a_second_run_is_refused_while_another_holds_the_instance_lock() {
        let dir = TempDir::new();
        let _running = claim_instance(dir.path(), Duration::ZERO).unwrap();
        let error = claim_instance(dir.path(), Duration::from_millis(250))
            .unwrap_err()
            .to_string();
        assert!(error.contains("already running"), "{error}");
        assert!(error.contains(crate::instance::LOCK_FILE), "{error}");
    }

    #[test]
    fn a_run_takes_the_instance_lock_once_the_previous_one_has_ended() {
        let dir = TempDir::new();
        drop(claim_instance(dir.path(), Duration::ZERO).unwrap());
        claim_instance(dir.path(), Duration::ZERO).unwrap();
    }
}
