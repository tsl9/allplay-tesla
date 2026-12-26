// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/WirelessBootstrap.kt).

use std::cell::RefCell;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cars_airplay::{
    AirPlayConfig, AirPlayListenerIdentity, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener,
    IapTunnelHandler, MediaSink, SessionHandle,
};
use cars_core::net::{NetStack, OsNetStack};
use cars_core::{Closeable, Diag, DuplexStream, at_trace};
use cars_crypto::OsRandom;
use cars_iap2::{
    ArtworkSink, CsmSession, Iap2ArtworkTransfer, Iap2Error, Iap2Frame, Iap2IdentificationConfig, Iap2LocationProvider,
    Iap2Session, Iap2StartSessionSent, Iap2WirelessCarPlayEndpoint, Iap2WirelessControlClient,
    Iap2WirelessIdentification, Iap2WirelessLinkRole, WirelessControlArgs,
};
use cars_platform::PairingObserver;
use crossbeam_channel::RecvTimeoutError;
use parking_lot::{Condvar, Mutex, ReentrantMutex, RwLock};

use super::endpoint::build_endpoint;
use super::stack::{BringUpSessions, BringUpStack, NewParts, StackClosed};
use crate::carplay::config::CarPlayConfig;
use crate::carplay::link::{CarPlayLinks, Keyframes, reporting_feedback};
use crate::commands::AudioDuckCommands;
use crate::data::feed::{DataLink, PhoneDataTap};
use crate::listener::{AirPlayListener, SessionFactory};
use crate::network::address_policy::HotspotAddressPolicy;
use crate::trace_redaction::redacting;
use crate::wired::start_watchdog::{FirstTcpWatchdog, Schedule, TimerAction};
use crate::{LinkStatus, PhoneConnection, PhoneLink, SessionConfig, SessionError, WirelessHotspotManager};

const NETWORK_TIMEOUT_MILLIS: u64 = 10_000;
/// Upstream CONTROL_LOOP_TIMEOUT_MILLIS: identification, the user's first-time consent on the iPhone and its Wi-Fi
/// join must all fit in the Bluetooth bootstrap. A known iPhone gets the configured join timeout instead.
const CONTROL_LOOP_TIMEOUT_MILLIS: u64 = 5 * 60_000;
pub const RETRY_DELAY_MILLIS: u64 = 5_000;

pub type StatusCallback = Arc<dyn Fn(LinkStatus) + Send + Sync>;
pub type LinkCallback = Arc<dyn Fn(Option<Arc<dyn PhoneLink>>) + Send + Sync>;
pub type NewLocation = Arc<dyn Fn() -> Option<Arc<dyn Iap2LocationProvider>> + Send + Sync>;
pub type ReadConfig = Arc<dyn Fn() -> Result<SessionConfig, SessionError> + Send + Sync>;

/// What the bring-up takes from the app's CarPlay mapping: CarPlayConfig, the screens' keyframe request for each
/// live link (CarPlayLinks) and the saved pairings.
#[derive(Clone)]
pub struct WirelessCarPlay {
    /// What the phone is told, from this bring-up's reading of the settings.
    pub air_play: Arc<dyn Fn(&SessionConfig) -> Result<AirPlayConfig, SessionError> + Send + Sync>,
    pub keyframes: Keyframes,
    /// Whether the phone paired with this receiver before: a saved AirPlay pairing.
    pub iphone_known: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl WirelessCarPlay {
    /// [CarPlayConfig] for each connection, keyed to the name `config` started with, and `config`'s pairings.
    pub fn new(config: &SessionConfig, keyframes: Keyframes) -> Self {
        let started = config.clone();
        let pairings = config.pairings.clone();
        Self {
            air_play: Arc::new(move |now| CarPlayConfig::air_play_now(&started, now)),
            keyframes,
            iphone_known: Arc::new(move || !pairings.is_empty()),
        }
    }
}

#[derive(Default)]
struct State {
    current: Option<Arc<BringUpStack>>,
    closed: bool,
    /// Counts stops: a failed bring-up's retry runs only if none came while it waited.
    stops: u64,
}

enum BringUpError {
    Closed,
    Failed(SessionError),
}

impl From<StackClosed> for BringUpError {
    fn from(_: StackClosed) -> Self {
        Self::Closed
    }
}

impl From<SessionError> for BringUpError {
    fn from(error: SessionError) -> Self {
        Self::Failed(error)
    }
}

impl From<Iap2Error> for BringUpError {
    fn from(error: Iap2Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Wireless CarPlay bring-up in the order of upstream CarPlayController.runWireless: network, AirPlay listener,
/// Bonjour, then iAP2 over Bluetooth hands the iPhone the Wi-Fi endpoint. Every bring-up owns one [`BringUpStack`].
/// The end of an AirPlay session that went active, or a failure before the iPhone joined over Wi-Fi, closes it and
/// starts the next one exactly once; callbacks from a stack already replaced are ignored. The data the iPhone sends
/// over either iAP2 link goes to `data` until its stack is retired.
pub struct WirelessBootstrap {
    this: Weak<WirelessBootstrap>,
    config: SessionConfig,
    sink: Arc<dyn MediaSink>,
    listener: Arc<dyn AirPlaySessionListener>,
    data: Arc<dyn PhoneDataTap>,
    carplay: WirelessCarPlay,
    retry_millis: u64,
    new_parts: NewParts,
    on_status: RwLock<StatusCallback>,
    on_link: RwLock<LinkCallback>,
    new_location: RwLock<NewLocation>,
    read_config: RwLock<ReadConfig>,
    state: ReentrantMutex<RefCell<State>>,
    wakes: Mutex<u64>,
    woken: Condvar,
    ducks: Arc<AudioDuckCommands>,
    links: Arc<CarPlayLinks>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    failures: AtomicU32,
    bring_ups: AtomicU32,
    first_tcp_millis: AtomicU64,
    #[cfg(test)]
    listeners: Mutex<Vec<Arc<AirPlayListener>>>,
}

impl WirelessBootstrap {
    /// `retry_millis` is how long a failed bring-up waits before the next one ([`RETRY_DELAY_MILLIS`]; tests shorten
    /// it). The parts are made on the bring-up's thread: parts that fail (no MFi files) fail the bring-up.
    pub fn new(
        config: SessionConfig,
        sink: Arc<dyn MediaSink>,
        listener: Arc<dyn AirPlaySessionListener>,
        data: Arc<dyn PhoneDataTap>,
        carplay: WirelessCarPlay,
        retry_millis: u64,
        new_parts: NewParts,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this: &Weak<Self>| {
            let reporter = this.clone();
            let report: LinkCallback = Arc::new(move |link| {
                if let Some(bootstrap) = reporter.upgrade() {
                    if link.is_some() { bootstrap.failures.store(0, Ordering::Relaxed); }
                let on_link = bootstrap.on_link.read().clone();
                    on_link(link);
                }
            });
            let links = Arc::new(CarPlayLinks::new(carplay.keyframes.clone(), report));
            let logger = listener.clone();
            let log: Diag = Arc::new(move |message: &str| logger.on_debug_log(message));
            Self {
                this: this.clone(),
                read_config: RwLock::new({
                    let started = config.clone();
                    Arc::new(move || Ok(started.clone()))
                }),
                config,
                sink,
                listener,
                data,
                carplay,
                retry_millis,
                new_parts,
                on_status: RwLock::new(Arc::new(|_| {})),
                on_link: RwLock::new(Arc::new(|_| {})),
                new_location: RwLock::new(Arc::new(|| None)),
                state: ReentrantMutex::new(RefCell::new(State::default())),
                wakes: Mutex::new(0),
                woken: Condvar::new(),
                // CarPlayMediaEngine already ducks the sink on duckAudio and on the ducking session's close; a sink
                // here would duck it twice.
                ducks: Arc::new(AudioDuckCommands::new(None, log)),
                links,
                threads: Mutex::new(Vec::new()),
                failures: AtomicU32::new(0),
                bring_ups: AtomicU32::new(0),
                first_tcp_millis: AtomicU64::new(FirstTcpWatchdog::TIMEOUT_MILLIS),
                #[cfg(test)]
                listeners: Mutex::new(Vec::new()),
            }
        })
    }

    /// Makes the iPhone's location for each runtime tunnel; None offers none. The Bluetooth bootstrap never offers it.
    pub fn set_new_location(&self, f: NewLocation) {
        *self.new_location.write() = f;
    }

    /// Reads the settings as each bring-up starts, so a network or screen changed meanwhile applies with the next
    /// connection; by default, the settings the bootstrap was made with.
    pub fn set_read_config(&self, f: ReadConfig) {
        *self.read_config.write() = f;
    }

    fn log(&self, message: &str) {
        self.listener.on_debug_log(message);
    }

    fn diag(&self) -> Diag {
        let listener = self.listener.clone();
        Arc::new(move |message: &str| listener.on_debug_log(message))
    }

    fn trace(&self) -> Diag {
        redacting(at_trace(self.diag()))
    }

    fn status(&self, status: LinkStatus) {
        let on_status = self.on_status.read().clone();
        on_status(status);
    }

    fn spawn(&self, name: &str, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let handle = std::thread::Builder::new().name(name.to_owned()).spawn(run)?;
        let mut threads = self.threads.lock();
        threads.retain(|thread| !thread.is_finished());
        threads.push(handle);
        Ok(())
    }

    fn timer_schedule(&self) -> Schedule {
        let bootstrap = self.this.clone();
        Arc::new(move |delay_millis: u64, action: TimerAction| {
            let (cancel, cancelled) = crossbeam_channel::bounded::<()>(1);
            if let Some(bootstrap) = bootstrap.upgrade() {
                let spawned = bootstrap.spawn("wireless-first-tcp", move || {
                    if let Err(RecvTimeoutError::Timeout) = cancelled.recv_timeout(Duration::from_millis(delay_millis))
                    {
                        action();
                    }
                });
                if let Err(error) = spawned {
                    bootstrap.log(&format!("wireless first TCP timer did not start: {error}"));
                }
            }
            Box::new(move || {
                let _ = cancel.try_send(());
            })
        })
    }

    /// CarPlayController.runWireless's FirstTcpWatchdog: a bring-up whose iPhone accepted StartSession but never
    /// opened an AirPlay connection fails, so the retry asks again.
    fn first_tcp_watchdog(&self, stack: &Arc<BringUpStack>) -> Arc<FirstTcpWatchdog> {
        let generation = self.bring_ups.fetch_add(1, Ordering::Relaxed) + 1;
        let listener = AirPlayListenerIdentity::new(generation);
        let bootstrap = self.this.clone();
        let timed_out = Arc::downgrade(stack);
        let diag = self.diag();
        FirstTcpWatchdog::with_options(
            listener,
            self.timer_schedule(),
            Arc::new(move || {
                if let (Some(bootstrap), Some(stack)) = (bootstrap.upgrade(), timed_out.upgrade()) {
                    bootstrap.failed(
                        &stack,
                        &SessionError::TimedOut("No AirPlay TCP after CarPlay StartSession".to_owned()),
                    );
                }
            }),
            Arc::new(cars_core::time::nano_time),
            self.first_tcp_millis.load(Ordering::Relaxed),
            Arc::new(move |message: &str| {
                diag(&format!(
                    "wireless startup generation={generation} listener={} {message}",
                    listener.id
                ));
            }),
        )
    }

    #[cfg(test)]
    pub(crate) fn set_first_tcp_millis(&self, millis: u64) {
        self.first_tcp_millis.store(millis, Ordering::Relaxed);
    }

    fn wake(&self) {
        *self.wakes.lock() += 1;
        self.woken.notify_all();
    }

    fn is_current(&self, stack: &Arc<BringUpStack>) -> bool {
        let guard = self.state.lock();
        let state = guard.borrow();
        state
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, stack))
    }

    fn retire(&self, stack: &Arc<BringUpStack>) {
        let guard = self.state.lock();
        guard.borrow_mut().current = None;
        stack.close();
        self.links.retired(|session| stack.is_active(session.id()));
        self.data.on_session_ended();
    }

    fn retire_current(&self) {
        let guard = self.state.lock();
        let current = guard.borrow().current.clone();
        if let Some(current) = current {
            self.retire(&current);
        }
    }

    fn restart_stack(&self, stack: &Arc<BringUpStack>) {
        let _guard = self.state.lock();
        if !self.is_current(stack) {
            return;
        }
        self.retire(stack);
        self.start();
    }

    /// Unlike a session end, a failure waits before retrying: most recur at once (Wi-Fi, pairing, MFi).
    fn failed(&self, stack: &Arc<BringUpStack>, error: &SessionError) {
        let (stops_before, wakes_before, delay) = {
            let guard = self.state.lock();
            if !self.is_current(stack) {
                return;
            }
            self.retire(stack);
            let message = error.to_string();
            let message = if message.is_empty() {
                error_kind(error).to_owned()
            } else {
                message
            };
            let attempt = self.failures.fetch_add(1, Ordering::Relaxed);
            let delay = self.retry_millis.saturating_mul(1 << attempt.min(3)).min(30_000);
            self.status(LinkStatus::Failed {
                message,
                retry_millis: delay,
            });
            let stops = guard.borrow().stops;
            (stops, *self.wakes.lock(), delay)
        };
        self.wait_for_retry(wakes_before, delay);
        let guard = self.state.lock();
        let retry = {
            let state = guard.borrow();
            state.current.is_none() && state.stops == stops_before
        };
        if retry {
            self.start();
        }
    }

    /// Sleeps for the retry delay; a stop or close meanwhile ends the wait early, as it ends the retry.
    fn wait_for_retry(&self, wakes_before: u64, delay: u64) {
        let deadline = Instant::now() + Duration::from_millis(delay);
        let mut wakes = self.wakes.lock();
        while *wakes == wakes_before {
            if self.woken.wait_until(&mut wakes, deadline).timed_out() {
                return;
            }
        }
    }

    /// A retired stack's links may still deliver a frame or two; they must not refill the next session's data.
    fn data_from(&self, stack: &Arc<BringUpStack>, link: DataLink) -> Arc<dyn Fn(&Iap2Frame) + Send + Sync> {
        let stack = Arc::downgrade(stack);
        let data = self.data.clone();
        Arc::new(move |frame| {
            if stack.upgrade().is_some_and(|stack| !stack.closed()) {
                data.on_frame(link, frame);
            }
        })
    }

    fn artwork_from(&self, stack: &Arc<BringUpStack>, link: DataLink) -> ArtworkSink {
        let stack = Arc::downgrade(stack);
        let data = self.data.clone();
        Arc::new(move |transfer: Iap2ArtworkTransfer| {
            if stack.upgrade().is_some_and(|stack| !stack.closed()) {
                data.on_artwork(link, &transfer);
            }
        })
    }

    fn bring_up(&self, stack: &Arc<BringUpStack>) {
        match self.try_bring_up(stack) {
            Ok(()) | Err(BringUpError::Closed) => {}
            Err(BringUpError::Failed(error)) => {
                // The Wi-Fi session outlives its Bluetooth bootstrap (upstream's wirelessActiveReported).
                if stack.joined() || stack.handed_off() {
                    if !stack.closed() {
                        self.log(&format!(
                            "iAP2 Bluetooth control ended after the iPhone joined over Wi-Fi: {error}"
                        ));
                    }
                } else {
                    self.failed(stack, &error);
                }
            }
        }
    }

    fn try_bring_up(&self, stack: &Arc<BringUpStack>) -> Result<(), BringUpError> {
        let now = (self.read_config.read().clone())()?;
        let parts = stack.make_parts()?;
        let network: Arc<dyn WirelessHotspotManager> = Arc::from(parts.network(&now)?);
        let closer = network.clone();
        stack.own(move || closer.close())?;
        let info = network.start(NETWORK_TIMEOUT_MILLIS)?;
        let addresses: Vec<IpAddr> = info.host_addresses.iter().map(|address| address.address()).collect();
        let host = HotspotAddressPolicy::select(&addresses)
            .and_then(|selected| {
                info.host_addresses
                    .iter()
                    .find(|address| address.address() == selected)
                    .copied()
            })
            .or(info.host_address)
            .ok_or_else(|| SessionError::Network("Wi-Fi adapter has no usable address".to_owned()))?;
        let air_play = (self.carplay.air_play)(&now)?;
        let links = self.links.clone();
        let media = reporting_feedback(
            parts.media(self.sink.clone(), air_play.microphone),
            Arc::new(move |session| links.heard(session)),
        );
        let radio = parts.radio_address()?;
        let mut session_config = air_play;
        session_config.bt_mac = radio.clone();
        let sessions: Arc<dyn AirPlaySessionListener> = Arc::new(self.sessions(stack));
        let first_tcp = self.first_tcp_watchdog(stack);
        stack.set_first_tcp(first_tcp.clone());
        network.validate_ready()?;

        let mut bind = vec![host];
        bind.extend(info.host_addresses.iter().copied().filter(|address| *address != host));
        let air_play_listener = AirPlayListener::new(
            OsNetStack::shared(),
            bind,
            session_config.port,
            self.session_factory(&session_config, parts.mfi(), sessions.clone(), media.clone()),
            self.accept_failure(stack),
        );
        let accepted = sessions.clone();
        air_play_listener.watch_accepts(
            first_tcp.listener,
            Arc::new(move |event| accepted.on_tcp_accepted(event)),
        );
        #[cfg(test)]
        self.listeners.lock().push(air_play_listener.clone());
        let closer = air_play_listener.clone();
        stack.own(move || closer.close())?;
        let mut advertised = session_config.clone();
        advertised.port = air_play_listener.start()?;
        self.log(&format!("AirPlay listening on {host} port {}", advertised.port));
        network.validate_ready()?;
        let advertisement: Arc<dyn Closeable> =
            Arc::from(parts.advertise(&advertised, &self.config.identity, &info.host_addresses)?);
        stack.own(move || advertisement.close())?;

        // A stack stopped meanwhile says nothing more: the app shows it idle.
        if !stack.closed() {
            self.status(LinkStatus::CallingPhone);
        }
        let rfcomm = parts.connect_iphone(&now, self.pairing_prompts(stack))?;
        let closer = rfcomm.clone();
        let rfcomm_resource = stack.own(move || closer.close())?;
        let known = (self.carplay.iphone_known)();
        if !stack.closed() {
            self.status(LinkStatus::Joining { known_phone: known });
        }
        let bootstrap = Iap2Session::open_wireless(
            rfcomm,
            "wireless-rfcomm",
            self.trace(),
            self.artwork_from(stack, DataLink::Bluetooth),
        );
        let closer = bootstrap.clone();
        let bootstrap_resource = stack.hand_over(rfcomm_resource, move || CsmSession::close(closer.as_ref()))?;
        stack.set_bootstrap(bootstrap_resource);
        let wireless = Iap2WirelessIdentification::new(&radio, &info.ssid)?;
        let identification = CarPlayConfig::wireless_identification(&self.config.device_name, &radio)?;
        let runtime_identification = identification.for_wireless_link(Iap2WirelessLinkRole::RuntimeTunnel, &wireless);
        let endpoint = build_endpoint(
            &info,
            host.address(),
            advertised.port,
            &advertised,
            &self.config.identity,
        );
        media.set_iap_tunnel_handler(Some(self.tunnel_handler(
            stack,
            runtime_identification,
            endpoint.clone(),
        )));
        let unset = media.clone();
        stack.own(move || unset.set_iap_tunnel_handler(None))?;

        network.validate_ready()?;
        let join_timeout = if known {
            self.config.join_timeout_millis
        } else {
            CONTROL_LOOP_TIMEOUT_MILLIS
        };
        self.log(&format!(
            "waiting up to {} s for the {} iPhone to join the Wi-Fi",
            join_timeout / 1_000,
            if known { "known" } else { "new" }
        ));
        let alive = stack.clone();
        let ready = network.clone();
        let result = parts.control(
            bootstrap,
            WirelessControlArgs {
                identification: identification.for_wireless_link(Iap2WirelessLinkRole::BluetoothBootstrap, &wireless),
                endpoint,
                timeout_millis: join_timeout,
                location_provider: None,
                vehicle_status_provider: None,
                on_ready: Arc::new(|| {}),
                before_start_session: Arc::new(move || {
                    ready
                        .validate_ready()
                        .map_err(|error| Iap2Error::IllegalState(error.to_string()))
                }),
                on_start_session_sent: Arc::new(move |sent: Iap2StartSessionSent| {
                    first_tcp.start_session_sent(sent.sent_at_nanos)
                }),
                // keepBluetoothControlAlive: until a handoff, Bluetooth is the only iAP2 channel.
                keep_alive_after_deadline: Arc::new(move || alive.rendered() && alive.has_active()),
                on_incoming: self.data_from(stack, DataLink::Bluetooth),
                on_progress: self.diag(),
            },
        )?;
        if stack.closed() || stack.handed_off() {
            return Ok(());
        }
        self.log(&format!(
            "iAP2 Bluetooth control ended {} at {}",
            screaming(&format!("{:?}", result.terminal)),
            screaming(&format!("{:?}", result.stage))
        ));
        if !stack.joined() {
            return Err(SessionError::Network(format!(
                "Bluetooth control ended {} before the iPhone joined over Wi-Fi",
                screaming(&format!("{:?}", result.terminal))
            ))
            .into());
        }
        Ok(())
    }

    fn sessions(&self, stack: &Arc<BringUpStack>) -> BringUpSessions {
        let current = (self.this.clone(), Arc::downgrade(stack));
        let ended = current.clone();
        BringUpSessions::new(
            stack.clone(),
            self.listener.clone(),
            self.ducks.clone(),
            self.links.clone(),
            Arc::new(move || match (current.0.upgrade(), current.1.upgrade()) {
                (Some(bootstrap), Some(stack)) => bootstrap.is_current(&stack),
                _ => false,
            }),
            Arc::new(move || {
                if let (Some(bootstrap), Some(stack)) = (ended.0.upgrade(), ended.1.upgrade()) {
                    bootstrap.restart_stack(&stack);
                }
            }),
            self.diag(),
        )
    }

    fn session_factory(
        &self,
        config: &AirPlayConfig,
        mfi: Option<Arc<dyn cars_mfi::MfiAuthenticator>>,
        sessions: Arc<dyn AirPlaySessionListener>,
        media: Arc<dyn AirPlayMediaHandler>,
    ) -> SessionFactory {
        let net: Arc<dyn NetStack> = OsNetStack::shared();
        let config = config.clone();
        let identity = self.config.identity.clone();
        let pairings = self.config.pairings.clone();
        Arc::new(move |conn| {
            let mut screens = config.clone();
            if let Ok(local) = conn.local_addr() {
                screens.port = local.port();
            }
            AirPlaySession::new(
                conn,
                net.clone(),
                screens,
                identity.clone(),
                pairings.clone(),
                mfi.clone(),
                sessions.clone(),
                media.clone(),
                Arc::new(OsRandom),
            )
        })
    }

    /// A stack stopped meanwhile says nothing more, as with its other statuses.
    fn pairing_prompts(&self, stack: &Arc<BringUpStack>) -> PairingObserver {
        let bootstrap = self.this.clone();
        let stack = Arc::downgrade(stack);
        Arc::new(move |prompt| {
            if let (Some(bootstrap), Some(stack)) = (bootstrap.upgrade(), stack.upgrade())
                && !stack.closed()
            {
                bootstrap.status(LinkStatus::BluetoothPairing(prompt));
            }
        })
    }

    fn accept_failure(&self, stack: &Arc<BringUpStack>) -> Arc<dyn Fn(std::io::Error) + Send + Sync> {
        let bootstrap = self.this.clone();
        let stack = Arc::downgrade(stack);
        Arc::new(move |error| {
            if let (Some(bootstrap), Some(stack)) = (bootstrap.upgrade(), stack.upgrade()) {
                bootstrap.failed(&stack, &SessionError::Io(error));
            }
        })
    }

    fn tunnel_handler(
        &self,
        stack: &Arc<BringUpStack>,
        identification: Iap2IdentificationConfig,
        endpoint: Iap2WirelessCarPlayEndpoint,
    ) -> IapTunnelHandler {
        let bootstrap = self.this.clone();
        let stack = Arc::downgrade(stack);
        Arc::new(move |tunnel| match (bootstrap.upgrade(), stack.upgrade()) {
            (Some(bootstrap), Some(stack)) => {
                bootstrap.start_tunnel_control(&stack, tunnel, identification.clone(), endpoint.clone())
            }
            _ => {
                tunnel.close();
                false
            }
        })
    }

    /// CarPlayController.startWirelessTunnelControl: runtime iAP2 over the AirPlay type-130 tunnel.
    fn start_tunnel_control(
        &self,
        stack: &Arc<BringUpStack>,
        stream: Arc<dyn DuplexStream>,
        mut identification: Iap2IdentificationConfig,
        endpoint: Iap2WirelessCarPlayEndpoint,
    ) -> bool {
        let Some(parts) = stack.parts() else {
            return false;
        };
        let location = (self.new_location.read().clone())();
        identification.location_information_enabled = location.is_some();
        let channel = Iap2Session::open_tunnel(
            stream,
            "wireless-tunnel",
            self.trace(),
            self.artwork_from(stack, DataLink::Wifi),
        );
        let closer = channel.clone();
        if stack.own(move || CsmSession::close(closer.as_ref())).is_err() {
            return false;
        }
        let log = self.diag();
        let ready_stack = stack.clone();
        let ready_log = log.clone();
        let args = WirelessControlArgs {
            identification,
            endpoint,
            timeout_millis: Iap2WirelessControlClient::NO_TIMEOUT_MILLIS,
            location_provider: location,
            vehicle_status_provider: None,
            on_ready: Arc::new(move || ready_stack.on_tunnel_ready(&ready_log)),
            before_start_session: Arc::new(|| Ok(())),
            on_start_session_sent: Arc::new(|_| {}),
            keep_alive_after_deadline: Arc::new(|| false),
            on_incoming: self.data_from(stack, DataLink::Wifi),
            on_progress: log.clone(),
        };
        let running = stack.clone();
        let spawned = self.spawn("chairplay-iap2-tunnel", move || match parts.control(channel, args) {
            Ok(result) => {
                if !running.closed() {
                    log(&format!(
                        "iAP2 tunnel ended {} at {}",
                        screaming(&format!("{:?}", result.terminal)),
                        screaming(&format!("{:?}", result.stage))
                    ));
                }
            }
            Err(error) => {
                if !running.closed() {
                    log(&format!(
                        "tunneled iAP2 control failed: {}: {error}",
                        error_kind(&error)
                    ));
                }
            }
        });
        if let Err(error) = spawned {
            self.log(&format!("Could not open the tunneled iAP2 link: {error}"));
            return false;
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn threads_finished(&self) -> bool {
        self.threads.lock().iter().all(JoinHandle::is_finished)
            && self.listeners.lock().iter().all(|listener| listener.threads_finished())
    }
}

impl Closeable for WirelessBootstrap {
    fn close(&self) {
        let guard = self.state.lock();
        guard.borrow_mut().closed = true;
        self.retire_current();
        self.wake();
    }
}

impl PhoneConnection for WirelessBootstrap {
    fn start(&self) {
        let guard = self.state.lock();
        {
            let state = guard.borrow();
            if state.closed || state.current.is_some() {
                return;
            }
        }
        let stack = BringUpStack::new(self.new_parts.clone());
        guard.borrow_mut().current = Some(stack.clone());
        self.status(LinkStatus::Starting);
        let Some(this) = self.this.upgrade() else {
            return;
        };
        let running = stack.clone();
        if let Err(error) = self.spawn("chairplay-wireless", move || this.bring_up(&running)) {
            self.log(&format!("wireless bring-up could not start: {error}"));
            self.retire(&stack);
        }
    }

    fn restart(&self) {
        let _guard = self.state.lock();
        self.retire_current();
        self.start();
    }

    /// Disconnect: ends the session or bring-up, and a failed one's retry with it, until the next start.
    fn stop(&self) {
        let guard = self.state.lock();
        guard.borrow_mut().stops += 1;
        self.retire_current();
        self.wake();
    }

    fn set_on_status(&self, f: StatusCallback) {
        *self.on_status.write() = f;
    }

    /// Each session that goes active as its link, and None once that one ends or its stack is retired.
    fn set_on_link(&self, f: LinkCallback) {
        *self.on_link.write() = f;
    }
}

fn error_kind(error: &SessionError) -> &'static str {
    match error {
        SessionError::Iap2(_) => "Iap2Error",
        SessionError::AirPlay(_) => "AirPlayError",
        SessionError::Usb(_) => "UsbError",
        SessionError::Mfi(_) => "MfiError",
        SessionError::Media(_) => "MediaError",
        SessionError::Network(_) => "NetworkError",
        SessionError::TimedOut(_) => "TimedOut",
        SessionError::Closed(_) => "Closed",
        SessionError::InvalidArgument(_) => "InvalidArgument",
        SessionError::IllegalState(_) => "IllegalState",
        SessionError::Io(_) => "IOException",
    }
}

/// A Rust enum variant's name as the Kotlin enum constant prints: `ChannelClosed` as `CHANNEL_CLOSED`.
fn screaming(name: &str) -> String {
    let mut text = String::with_capacity(name.len() + 4);
    for (index, c) in name.chars().enumerate() {
        if c.is_uppercase() && index > 0 {
            text.push('_');
        }
        text.extend(c.to_uppercase());
    }
    text
}

#[cfg(test)]
#[path = "fixture.rs"]
mod fixture;
#[cfg(test)]
#[path = "bootstrap_tests.rs"]
mod tests;
