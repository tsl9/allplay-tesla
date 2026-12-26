// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/orchestration/CarPlayController.kt, com/shilapi/xcertplay/network/CarPlayVpnService.kt) and ChairPlay (io/github/numberonebot/chairplay/session/WirelessBootstrap.kt, io/github/numberonebot/chairplay/session/BringUpStack.kt, io/github/numberonebot/chairplay/session/AirPlayListener.kt).

use std::cell::RefCell;
use std::collections::HashSet;
use std::net::IpAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cars_airplay::{
    AirPlayConfig, AirPlayDeviceInfo, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener, AirPlayTcpAccepted,
    MediaSink, SessionHandle, SessionId,
};
use cars_core::net::{NetStack, ScopedAddress, TcpConn};
use cars_core::time::nano_time;
use cars_core::{Closeable, Diag, DuplexStream, at_debug, at_trace};
use cars_crypto::OsRandom;
use cars_iap2::{
    ArtworkSink, Iap2ArtworkTransfer, Iap2Frame, Iap2WiredCarPlayEndpoint, Iap2WiredControlClient,
    Iap2WiredControlTerminal, StartAgain, WiredControlArgs,
};
use cars_mfi::MfiAuthenticator;
use cars_plist::Dict;
use cars_usb::{
    DeviceConnector, EthernetLink, LockdownCarKitClient, LockdownPairRecord, PairRecordSource, UsbError,
    WiredAttachment,
};
use crossbeam_channel::RecvTimeoutError;
use parking_lot::{Condvar, Mutex, ReentrantMutex, RwLock};

use super::start_again::WiredStartAgain;
use super::start_watchdog::{
    ConnectionIoDiagnostics, ConnectionIoOperation, ConnectionIoResult, Schedule, TimerAction, WiredStartWatchdog,
};
use crate::carplay::config::CarPlayConfig;
use crate::carplay::link::{CarPlayLinks, Keyframes, reporting_feedback};
use crate::data::feed::{DataLink, PhoneDataTap};
use crate::listener::{AcceptErrorHandler, AirPlayListener, SessionFactory};
use crate::trace_redaction::redacting;
use crate::{LinkStatus, PhoneConnection, PhoneLink, SessionConfig, SessionError, WiredParts};

type StatusListener = Arc<dyn Fn(LinkStatus) + Send + Sync>;
type LinkListener = Arc<dyn Fn(Option<Arc<dyn PhoneLink>>) + Send + Sync>;

/// How long a failed bring-up waits before the next one.
pub const RETRY_DELAY_MILLIS: u64 = 5_000;
/// Covers the user's Trust tap on the iPhone.
pub const PAIR_TIMEOUT_MILLIS: u64 = 5 * 60_000;
pub const DEFAULT_AVAILABLE_CURRENT_MILLI_AMPS: u16 = 1_500;
pub const LOCKDOWN_LABEL: &str = "cars";
/// Iap2WiredControlClient::START_SESSION_AGAIN_PROGRESS; it also starts with [`START_SESSION_PROGRESS`].
pub const START_SESSION_AGAIN_PROGRESS: &str =
    "iap2 tx=0x4301 carplay-start-session again: no AirPlay connection since the USB network opened";
const START_SESSION_PROGRESS: &str = "iap2 tx=0x4301";
const CONNECTION_DIAGNOSTIC_PREFIX: &str = "CONNECTION_DIAGNOSTIC";
const CARKIT_SEND_CHUNK_BYTES: usize = 256;
const NANOS_PER_SECOND: u64 = 1_000_000_000;

const NO_SYSTEM_PAIR_RECORD: &str = "The system usbmuxd has no pair record for this iPhone, and cars cannot pair \
     through it: unlock the iPhone, trust this computer, then reconnect it";

/// The host's Lockdown identity: the host id and system BUID it pairs every iPhone under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostIds {
    pub host_id: String,
    pub system_buid: String,
}

/// Which Lockdown rejection of a saved pair record calls for a new pairing, if `error` is one.
pub fn rejected_pair_record_error(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    let mut cause = Some(error);
    while let Some(current) = cause {
        let message = current.to_string().to_ascii_lowercase();
        if message.contains("invalidpairrecord") {
            return Some("InvalidPairRecord");
        }
        if message.contains("invalidhostid") {
            return Some("InvalidHostID");
        }
        cause = current.source();
    }
    None
}

/// Whether `error` is Lockdown turning a locked iPhone away: `PasswordProtected` from StartSession, StartService
/// or Pair.
pub fn iphone_locked(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(current) = cause {
        let message = current.to_string().to_ascii_lowercase();
        if message.contains("passwordprotected") || message.contains("password protected") {
            return true;
        }
        cause = current.source();
    }
    false
}

fn mac_string(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn elapsed_millis(started_nanos: u64) -> i64 {
    i64::try_from(nano_time().saturating_sub(started_nanos) / 1_000_000).unwrap_or(i64::MAX)
}

struct CloseWith<F: Fn() + Send + Sync>(F);

impl<F: Fn() + Send + Sync> Closeable for CloseWith<F> {
    fn close(&self) {
        (self.0)();
    }
}

/// The threads a bootstrap starts, so tests can see that each one ended.
#[derive(Default)]
struct Threads(Mutex<Vec<JoinHandle<()>>>);

impl Threads {
    fn spawn(&self, name: &str, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let handle = std::thread::Builder::new().name(name.to_owned()).spawn(run)?;
        let mut threads = self.0.lock();
        threads.retain(|thread| !thread.is_finished());
        threads.push(handle);
        Ok(())
    }

    #[cfg(test)]
    fn all_finished(&self) -> bool {
        self.0.lock().iter().all(JoinHandle::is_finished)
    }
}

/// One bring-up's resources, closed in reverse order of acquisition, and what its session did.
struct WiredStack {
    closed: AtomicBool,
    owned: Mutex<Vec<Arc<dyn Closeable>>>,
    active: Mutex<HashSet<SessionId>>,
    session_active: AtomicBool,
    phone_connected: AtomicBool,
    start_sent_at_nanos: Mutex<Option<u64>>,
    watchdog: Mutex<Option<Arc<WiredStartWatchdog>>>,
}

impl WiredStack {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            owned: Mutex::new(Vec::new()),
            active: Mutex::new(HashSet::new()),
            session_active: AtomicBool::new(false),
            phone_connected: AtomicBool::new(false),
            start_sent_at_nanos: Mutex::new(None),
            watchdog: Mutex::new(None),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Takes `resource`; a stack closed meanwhile closes it and ends the bring-up.
    fn own(&self, resource: Arc<dyn Closeable>) -> Result<(), SessionError> {
        {
            let mut owned = self.owned.lock();
            if !self.is_closed() {
                owned.push(resource);
                return Ok(());
            }
        }
        resource.close();
        Err(SessionError::Closed("The wired bring-up was stopped".into()))
    }

    fn start_sent_at(&self) -> Option<u64> {
        *self.start_sent_at_nanos.lock()
    }

    fn close(&self) {
        let resources = {
            let mut owned = self.owned.lock();
            self.closed.store(true, Ordering::Release);
            std::mem::take(&mut *owned)
        };
        // The watchdog's callbacks hold this stack.
        drop(self.watchdog.lock().take());
        for resource in resources.into_iter().rev() {
            let _ = catch_unwind(AssertUnwindSafe(|| resource.close()));
        }
    }
}

#[derive(Default)]
struct State {
    current: Option<Arc<WiredStack>>,
    closed: bool,
    // Counts stops: a failed bring-up's retry runs only if none came while it waited.
    stops: u64,
    locked: bool,
}

/// The wired bring-up: attach, Lockdown pairing, carkit iAP2 and the AirPlay session, retried until stopped.
///
/// Every bring-up owns one stack. The end of an AirPlay session that went active, or a failure, closes it
/// and starts the next one exactly once; callbacks from a stack already replaced are ignored. The data the iPhone
/// sends over iAP2 goes to `data` until its stack is retired.
pub struct WiredBootstrap {
    this: Weak<Self>,
    config: SessionConfig,
    sink: Arc<dyn MediaSink>,
    listener: Arc<dyn AirPlaySessionListener>,
    data: Arc<dyn PhoneDataTap>,
    retry_millis: u64,
    parts: Arc<dyn WiredParts>,
    host_ids: HostIds,
    on_status: RwLock<StatusListener>,
    on_link: RwLock<LinkListener>,
    links: Arc<CarPlayLinks>,
    state: ReentrantMutex<RefCell<State>>,
    wake: Mutex<u64>,
    woken: Condvar,
    threads: Arc<Threads>,
    attempts: AtomicU64,
    #[cfg(test)]
    listeners: Mutex<Vec<Weak<AirPlayListener>>>,
    #[cfg(test)]
    start_timeout_millis: AtomicU64,
}

impl WiredBootstrap {
    /// `keyframes` is the screens' keyframe request each live link makes (CarPlayMediaSink::keyframe).
    pub fn new(
        config: SessionConfig,
        sink: Arc<dyn MediaSink>,
        listener: Arc<dyn AirPlaySessionListener>,
        data: Arc<dyn PhoneDataTap>,
        retry_millis: u64,
        parts: Arc<dyn WiredParts>,
        host_ids: HostIds,
        keyframes: Keyframes,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this: &Weak<Self>| Self {
            this: this.clone(),
            config,
            sink,
            listener,
            data,
            retry_millis,
            parts,
            host_ids,
            links: Arc::new(CarPlayLinks::new(keyframes, {
                let reporter = this.clone();
                Arc::new(move |link| {
                    if let Some(bootstrap) = reporter.upgrade() {
                        let on_link = bootstrap.on_link.read().clone();
                        on_link(link);
                    }
                })
            })),
            on_status: RwLock::new(Arc::new(|_| {})),
            on_link: RwLock::new(Arc::new(|_| {})),
            state: ReentrantMutex::new(RefCell::new(State::default())),
            wake: Mutex::new(0),
            woken: Condvar::new(),
            threads: Arc::new(Threads::default()),
            attempts: AtomicU64::new(0),
            #[cfg(test)]
            listeners: Mutex::new(Vec::new()),
            #[cfg(test)]
            start_timeout_millis: AtomicU64::new(WiredStartWatchdog::TIMEOUT_MILLIS),
        })
    }

    /// While the iPhone is locked, the retries' progress goes unsaid and the window keeps asking for the unlock.
    fn status(&self, status: LinkStatus) {
        {
            let guard = self.state.lock();
            let mut state = guard.borrow_mut();
            match status {
                LinkStatus::Starting | LinkStatus::ConnectingControl if state.locked => return,
                LinkStatus::Starting | LinkStatus::ConnectingControl => {}
                LinkStatus::Locked { .. } if state.locked => return,
                LinkStatus::Locked { .. } => state.locked = true,
                _ => state.locked = false,
            }
        }
        let listener = self.on_status.read().clone();
        listener(status);
    }

    fn unlocked(&self) {
        let guard = self.state.lock();
        guard.borrow_mut().locked = false;
    }

    /// A stack stopped meanwhile says nothing more: the app shows it idle.
    fn status_if_open(&self, stack: &WiredStack, status: LinkStatus) {
        if !stack.is_closed() {
            self.status(status);
        }
    }

    fn log(&self, message: &str) {
        self.listener.on_debug_log(message);
    }

    fn diag(&self) -> Diag {
        let listener = self.listener.clone();
        Arc::new(move |message: &str| listener.on_debug_log(message))
    }

    fn wake_waiters(&self) {
        *self.wake.lock() += 1;
        self.woken.notify_all();
    }

    fn is_current(&self, stack: &Arc<WiredStack>) -> bool {
        let guard = self.state.lock();
        let state = guard.borrow();
        state
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, stack))
    }

    fn retire_current(&self) {
        let guard = self.state.lock();
        let retired = guard.borrow_mut().current.take();
        if let Some(stack) = retired {
            stack.close();
            self.links
                .retired(|session| stack.active.lock().contains(&session.id()));
            self.data.on_session_ended();
        }
    }

    /// A retired stack's carkit session may still deliver a frame or two; they must not refill the next session's data.
    fn data_from(&self, stack: &Arc<WiredStack>) -> Arc<dyn Fn(&Iap2Frame) + Send + Sync> {
        let stack = Arc::downgrade(stack);
        let data = self.data.clone();
        Arc::new(move |frame| {
            if stack.upgrade().is_some_and(|stack| !stack.is_closed()) {
                data.on_frame(DataLink::Usb, frame);
            }
        })
    }

    fn artwork_from(&self, stack: &Arc<WiredStack>) -> ArtworkSink {
        let stack = Arc::downgrade(stack);
        let data = self.data.clone();
        Arc::new(move |transfer: Iap2ArtworkTransfer| {
            if stack.upgrade().is_some_and(|stack| !stack.is_closed()) {
                data.on_artwork(DataLink::Usb, &transfer);
            }
        })
    }

    fn restart_stack(&self, stack: &Arc<WiredStack>) {
        let _guard = self.state.lock();
        if !self.is_current(stack) {
            return;
        }
        self.retire_current();
        self.start();
    }

    fn failed(&self, stack: &Arc<WiredStack>, error: SessionError) {
        if iphone_locked(&error) {
            self.wait_for_unlock(stack, &format!("wired bring-up failed: {error}"));
        } else {
            self.settle(
                stack,
                None,
                LinkStatus::Failed {
                    message: error.to_string(),
                    retry_millis: self.retry_millis,
                },
            );
        }
    }

    /// The status says only that the iPhone is locked, so `why` is logged here: at info for the first of a run of
    /// locked bring-ups, then at debug. A failure's status carries its message, which the app logs.
    fn wait_for_unlock(&self, stack: &Arc<WiredStack>, why: &str) {
        self.settle(
            stack,
            Some(why),
            LinkStatus::Locked {
                retry_millis: self.retry_millis,
            },
        );
    }

    /// Unlike a session end, a failure waits before retrying: most recur at once (pairing, MFi, no iPhone).
    fn settle(&self, stack: &Arc<WiredStack>, locked_because: Option<&str>, status: LinkStatus) {
        let stops_before = {
            let guard = self.state.lock();
            if !self.is_current(stack) {
                return;
            }
            if let Some(why) = locked_because {
                if guard.borrow().locked {
                    at_debug(self.diag())(why);
                } else {
                    self.log(why);
                }
            }
            self.retire_current();
            self.status(status);
            guard.borrow().stops
        };
        self.wait_for_retry();
        let guard = self.state.lock();
        let retry = {
            let state = guard.borrow();
            state.current.is_none() && state.stops == stops_before
        };
        if retry {
            self.start();
        }
    }

    /// Waits out the retry delay; a start, stop or close ends the wait early, as each also settles the retry.
    fn wait_for_retry(&self) {
        let deadline = Instant::now() + Duration::from_millis(self.retry_millis);
        let mut wake = self.wake.lock();
        let seen = *wake;
        while *wake == seen {
            if self.woken.wait_until(&mut wake, deadline).timed_out() {
                break;
            }
        }
    }

    fn timer_schedule(&self) -> Schedule {
        let threads = self.threads.clone();
        Arc::new(move |delay_millis: u64, action: TimerAction| {
            let (cancel, cancelled) = crossbeam_channel::bounded::<()>(1);
            let spawned = threads.spawn("wired-start-watchdog", move || {
                if let Err(RecvTimeoutError::Timeout) = cancelled.recv_timeout(Duration::from_millis(delay_millis)) {
                    action();
                }
            });
            if let Err(error) = spawned {
                tracing::warn!("wired start watchdog timer did not start: {error}");
            }
            Box::new(move || {
                let _ = cancel.try_send(());
            })
        })
    }

    fn bring_up(&self, stack: Arc<WiredStack>) {
        if let Err(error) = self.run_stack(&stack) {
            self.failed(&stack, error);
        }
    }

    fn pair_new_record(
        &self,
        stack: &Arc<WiredStack>,
        connector: &Arc<dyn DeviceConnector>,
        records: &dyn PairRecordSource,
    ) -> Result<LockdownPairRecord, SessionError> {
        if !records.can_pair() {
            return Err(SessionError::IllegalState(NO_SYSTEM_PAIR_RECORD.into()));
        }
        self.status_if_open(stack, LinkStatus::Pairing);
        let pairing = stack.clone();
        let record = self.parts.pair(
            connector.clone(),
            LOCKDOWN_LABEL,
            &self.host_ids.host_id,
            &self.host_ids.system_buid,
            PAIR_TIMEOUT_MILLIS,
            &move || pairing.is_closed(),
        )?;
        records.save(&record)?;
        Ok(record)
    }

    fn open_carkit(
        &self,
        stack: &Arc<WiredStack>,
        connector: &Arc<dyn DeviceConnector>,
        records: &dyn PairRecordSource,
    ) -> Result<Arc<dyn DuplexStream>, SessionError> {
        let saved = records.load()?;
        let mut record = match &saved {
            Some(record) => record.clone(),
            None => self.pair_new_record(stack, connector, records)?,
        };
        self.log(if saved.is_some() {
            "wired using saved Lockdown pair record"
        } else {
            "wired created a new Lockdown pair record"
        });
        self.status_if_open(stack, LinkStatus::ConnectingControl);
        let carkit = LockdownCarKitClient::with_tls(connector.clone(), self.parts.tls());
        match carkit.open(&record, LOCKDOWN_LABEL) {
            Ok(stream) => Ok(stream),
            Err(error) => {
                let rejection = rejected_pair_record_error(&error);
                let Some(rejection) = rejection.filter(|_| saved.is_some()) else {
                    return Err(error.into());
                };
                if !records.can_pair() {
                    return Err(SessionError::IllegalState(format!(
                        "Lockdown rejected the system usbmuxd's pair record ({rejection}), and cars cannot pair \
                         through it: trust this computer on the iPhone again, then reconnect it"
                    )));
                }
                self.log(&format!(
                    "saved Lockdown pair record rejected by Lockdown error={rejection}; clearing and pairing again"
                ));
                records.clear()?;
                record = self.pair_new_record(stack, connector, records)?;
                Ok(carkit.open(&record, LOCKDOWN_LABEL)?)
            }
        }
    }

    fn run_stack(&self, stack: &Arc<WiredStack>) -> Result<(), SessionError> {
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
        let diag = self.diag();
        let attaching = stack.clone();
        let attachment = self.parts.attach_until(&diag, &move || attaching.is_closed())?;
        let WiredAttachment {
            connector,
            pair_records,
            link,
            sessions: recorder,
            ..
        } = attachment;
        stack.own(link.closer.clone())?;

        let carkit = self.open_carkit(stack, &connector, pair_records.as_ref())?;
        let carkit_closer = carkit.clone();
        stack.own(Arc::new(CloseWith(move || carkit_closer.close())))?;
        self.log("wired com.apple.carkit.service stream opened");
        let traced: Arc<dyn DuplexStream> = Arc::new(TracedCarkit::new(
            carkit,
            at_debug(diag.clone()),
            connection_diagnostic(at_debug(diag.clone()), attempt),
        ));
        let csm = self
            .parts
            .iap2(traced, redacting(at_trace(diag.clone())), self.artwork_from(stack));
        let csm_closer = csm.clone();
        stack.own(Arc::new(CloseWith(move || csm_closer.close())))?;
        self.log("wired iAP2 CSM channel opened");

        let mfi = self
            .parts
            .mfi()
            .ok_or_else(|| UsbError::DeviceUnavailable("MFi coprocessor client is unavailable".into()))?;
        let air_play = CarPlayConfig::air_play(&self.config)?;
        let links = self.links.clone();
        let media = reporting_feedback(
            self.parts.media(self.sink.clone(), air_play.microphone),
            Arc::new(move |session| links.heard(session)),
        );
        let address = ScopedAddress::new(IpAddr::V6(link.host_address), link.scope_id);
        let sessions: Arc<dyn AirPlaySessionListener> = Arc::new(WiredSessions {
            bootstrap: self.this.clone(),
            stack: stack.clone(),
            listener: self.listener.clone(),
        });
        let factory = {
            let open = self.session_factory(link.net.clone(), air_play.clone(), mfi.clone(), sessions, media);
            let stack = stack.clone();
            Arc::new(move |conn: Box<dyn TcpConn>| {
                stack.phone_connected.store(true, Ordering::Release);
                open(conn)
            }) as SessionFactory
        };
        let on_error: AcceptErrorHandler = {
            let bootstrap = self.this.clone();
            let stack = stack.clone();
            Arc::new(move |error: std::io::Error| {
                if let Some(bootstrap) = bootstrap.upgrade() {
                    bootstrap.failed(&stack, SessionError::Io(error));
                }
            })
        };
        let airplay = AirPlayListener::new(link.net.clone(), vec![address], air_play.port, factory, on_error);
        #[cfg(test)]
        self.listeners.lock().push(Arc::downgrade(&airplay));
        stack.own(airplay.clone())?;
        let port = airplay.start()?;
        self.log(&format!("AirPlay listening on {address} port {port}"));

        let endpoint = Iap2WiredCarPlayEndpoint {
            ipv6_addresses: vec![link.host_address.to_string()],
            air_play_port: port,
            public_key: self.config.identity.public_key_hex(),
            source_version: air_play.source_version.clone(),
            device_identifier: Some(mac_string(&link.host_mac)),
        };
        let ethernet = link.ethernet.clone();
        let start_again: Arc<dyn Fn() -> StartAgain + Send + Sync> = {
            let stack = stack.clone();
            let ethernet = ethernet.clone();
            Arc::new(move || start_again(&stack, ethernet.as_deref(), port))
        };
        let watchdog = self.start_watchdog(stack, ethernet, port, start_again.clone());
        {
            let mut installed = stack.watchdog.lock();
            if stack.is_closed() {
                watchdog.terminate();
                return Err(SessionError::Closed("The wired bring-up was stopped".into()));
            }
            *installed = Some(watchdog.clone());
            if stack.session_active.load(Ordering::Acquire) {
                watchdog.session_active();
            }
        }
        let terminating = watchdog.clone();
        stack.own(Arc::new(CloseWith(move || terminating.terminate())))?;

        let identification =
            CarPlayConfig::identification(&self.config.device_name, &mac_string(&link.host_mac).to_uppercase());
        self.log(&format!(
            "wired iAP2 runtime control starting location={} vehicleStatus={}",
            identification.location_information_enabled, identification.vehicle_status_enabled
        ));
        let on_progress: Diag = {
            let stack = stack.clone();
            let watchdog = watchdog.clone();
            let diag = diag.clone();
            Arc::new(move |message: &str| {
                if message == START_SESSION_AGAIN_PROGRESS {
                    watchdog.start_session_sent_again();
                } else if message.starts_with(START_SESSION_PROGRESS) {
                    stack.start_sent_at_nanos.lock().get_or_insert_with(nano_time);
                    recorder.session_started();
                    watchdog.start_session_sent();
                }
                diag(&format!("wired {message}"));
            })
        };
        let args = WiredControlArgs {
            identification,
            endpoint,
            available_current_milli_amps: DEFAULT_AVAILABLE_CURRENT_MILLI_AMPS,
            timeout_millis: Iap2WiredControlClient::NO_TIMEOUT_MILLIS,
            location_provider: None,
            vehicle_status_provider: None,
            on_incoming: self.data_from(stack),
            on_progress,
            start_session_again: start_again,
        };
        let result = self.parts.control(csm, mfi, args);
        watchdog.terminate();
        let result = result?;
        if stack.is_closed() {
            return Ok(());
        }
        Err(match result.terminal {
            Iap2WiredControlTerminal::ChannelClosed => SessionError::Closed("CarPlay control channel closed".into()),
            Iap2WiredControlTerminal::TimedOut => SessionError::TimedOut("CarPlay control ended".into()),
        })
    }

    fn start_watchdog(
        &self,
        stack: &Arc<WiredStack>,
        ethernet: Option<Arc<dyn EthernetLink>>,
        port: u16,
        start_again: Arc<dyn Fn() -> StartAgain + Send + Sync>,
    ) -> Arc<WiredStartWatchdog> {
        let summary = {
            let ethernet = ethernet.clone();
            Arc::new(move || {
                ethernet
                    .as_ref()
                    .map_or_else(|| "unavailable".to_owned(), |link| link.traffic_summary(Some(port)))
            })
        };
        let on_timeout = {
            let bootstrap = self.this.clone();
            let stack = stack.clone();
            let summary = summary.clone();
            Arc::new(move || {
                let Some(bootstrap) = bootstrap.upgrade() else {
                    return;
                };
                if stack.is_closed() {
                    return;
                }
                let waited = stack.start_sent_at().map_or_else(
                    || "null".to_owned(),
                    |at| (nano_time().saturating_sub(at) / NANOS_PER_SECOND).to_string(),
                );
                if !stack.phone_connected.load(Ordering::Acquire) {
                    // A locked iPhone accepts the request, then its airplayd finds the USB network ineligible
                    // ("No Network Interface") and never connects; Lockdown and iAP2 report nothing amiss.
                    bootstrap.wait_for_unlock(
                        &stack,
                        &format!(
                            "wired start: no AirPlay connection {waited} s after carplay-start-session, as from a \
                             locked iPhone; NCM {}",
                            summary()
                        ),
                    );
                    return;
                }
                bootstrap.log(&format!(
                    "wired start: no AirPlay session {waited} s after carplay-start-session; NCM {}",
                    summary()
                ));
                bootstrap.failed(
                    &stack,
                    UsbError::TimedOut("The iPhone did not open CarPlay over USB in time".into()).into(),
                );
            })
        };
        let on_hold = {
            let diag = self.diag();
            Arc::new(move || {
                diag(&format!(
                    "wired start: no AirPlay session {} s after carplay-start-session; holding the limit until {} s \
                     for the second request; NCM {}",
                    WiredStartWatchdog::TIMEOUT_MILLIS / 1000,
                    WiredStartWatchdog::HELD_TIMEOUT_MILLIS / 1000,
                    summary()
                ));
            })
        };
        WiredStartWatchdog::with_options(
            self.timer_schedule(),
            on_timeout,
            Arc::new(move || start_again() != StartAgain::Done),
            on_hold,
            self.start_timeout_millis(),
        )
    }

    #[cfg(not(test))]
    fn start_timeout_millis(&self) -> u64 {
        WiredStartWatchdog::TIMEOUT_MILLIS
    }

    #[cfg(test)]
    fn start_timeout_millis(&self) -> u64 {
        self.start_timeout_millis.load(Ordering::Relaxed)
    }

    fn session_factory(
        &self,
        net: Arc<dyn NetStack>,
        air_play: AirPlayConfig,
        mfi: Arc<dyn MfiAuthenticator>,
        sessions: Arc<dyn AirPlaySessionListener>,
        media: Arc<dyn AirPlayMediaHandler>,
    ) -> SessionFactory {
        let identity = self.config.identity.clone();
        let pairings = self.config.pairings.clone();
        let diag = self.diag();
        Arc::new(move |conn: Box<dyn TcpConn>| {
            let family = match conn.peer_addr().map(|address| address.ip()) {
                Ok(IpAddr::V4(_)) => "IPv4",
                _ => "IPv6",
            };
            diag(&format!("airplay TCP accepted family={family}"));
            let mut config = air_play.clone();
            if let Ok(local) = conn.local_addr() {
                config.port = local.port();
            }
            AirPlaySession::new(
                conn,
                net.clone(),
                config,
                identity.clone(),
                pairings.clone(),
                Some(mfi.clone()),
                sessions.clone(),
                media.clone(),
                Arc::new(OsRandom),
            )
        })
    }

    #[cfg(test)]
    fn threads_finished(&self) -> bool {
        self.threads.all_finished()
            && self
                .listeners
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .all(|listener| listener.threads_finished())
    }
}

fn start_again(stack: &WiredStack, ethernet: Option<&dyn EthernetLink>, port: u16) -> StartAgain {
    start_again_at(nano_time(), stack, ethernet, port)
}

fn start_again_at(now: u64, stack: &WiredStack, ethernet: Option<&dyn EthernetLink>, port: u16) -> StartAgain {
    let Some(ethernet) = ethernet else {
        return StartAgain::Done;
    };
    let opened = ethernet.link_opened_at_nanos();
    WiredStartAgain::decide(
        now,
        stack.start_sent_at().unwrap_or(now),
        opened,
        stack.session_active.load(Ordering::Acquire),
        opened.is_some_and(|opened| ethernet.connection_attempt_since(port, opened)),
    )
}

fn connection_diagnostic(diag: Diag, attempt: u64) -> Diag {
    Arc::new(move |message: &str| {
        diag(&format!(
            "{CONNECTION_DIAGNOSTIC_PREFIX} attempt={attempt} phase=CONTROL {message}"
        ));
    })
}

impl Closeable for WiredBootstrap {
    fn close(&self) {
        let guard = self.state.lock();
        guard.borrow_mut().closed = true;
        self.retire_current();
        self.wake_waiters();
    }
}

impl PhoneConnection for WiredBootstrap {
    fn start(&self) {
        let guard = self.state.lock();
        let stack = {
            let mut state = guard.borrow_mut();
            if state.closed || state.current.is_some() {
                return;
            }
            let stack = WiredStack::new();
            state.current = Some(stack.clone());
            stack
        };
        self.wake_waiters();
        self.status(LinkStatus::Starting);
        let bootstrap = self.this.clone();
        let running = stack.clone();
        let spawned = self.threads.spawn("cars-wired", move || {
            if let Some(bootstrap) = bootstrap.upgrade() {
                bootstrap.bring_up(running);
            }
        });
        if let Err(error) = spawned {
            self.log(&format!("wired bring-up thread did not start: {error}"));
            if self.is_current(&stack) {
                self.retire_current();
            }
        }
    }

    fn restart(&self) {
        let _guard = self.state.lock();
        self.unlocked();
        self.retire_current();
        self.start();
    }

    fn stop(&self) {
        let guard = self.state.lock();
        guard.borrow_mut().stops += 1;
        self.unlocked();
        self.retire_current();
        self.wake_waiters();
    }

    fn set_on_status(&self, f: Arc<dyn Fn(LinkStatus) + Send + Sync>) {
        *self.on_status.write() = f;
    }

    fn set_on_link(&self, f: Arc<dyn Fn(Option<Arc<dyn PhoneLink>>) + Send + Sync>) {
        *self.on_link.write() = f;
    }
}

/// What one bring-up's AirPlay sessions report, passed on to the app's listener while its stack is current.
struct WiredSessions {
    bootstrap: Weak<WiredBootstrap>,
    stack: Arc<WiredStack>,
    listener: Arc<dyn AirPlaySessionListener>,
}

impl AirPlaySessionListener for WiredSessions {
    fn on_tcp_accepted(&self, event: &AirPlayTcpAccepted) {
        self.listener.on_tcp_accepted(event);
    }

    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        if self.stack.is_closed() {
            return;
        }
        self.stack.active.lock().insert(session.id());
        let watchdog = {
            let installed = self.stack.watchdog.lock();
            self.stack.session_active.store(true, Ordering::Release);
            installed.clone()
        };
        if let Some(watchdog) = watchdog {
            watchdog.session_active();
        }
        self.listener.on_session_active(session);
        if let Some(bootstrap) = self.bootstrap.upgrade() {
            bootstrap.unlocked();
            bootstrap.links.active(session);
        }
    }

    /// Only a session that went active ends CarPlay: /info probes and pairing retries also connect.
    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        if self.stack.is_closed() {
            return;
        }
        self.listener.on_session_ended(session);
        let Some(bootstrap) = self.bootstrap.upgrade() else {
            return;
        };
        bootstrap.links.ended(session);
        if self.stack.active.lock().remove(&session.id()) {
            bootstrap.restart_stack(&self.stack);
        }
    }

    fn on_video_frame_rendered(&self, session: &Arc<AirPlaySession>) {
        self.listener.on_video_frame_rendered(session);
    }

    fn on_corner_mask(&self, session: &Arc<AirPlaySession>, png: &[u8], display_width: u32) {
        self.listener.on_corner_mask(session, png, display_width);
    }

    fn on_transport_error(&self, message: &str) {
        self.listener.on_transport_error(message);
    }

    fn on_device_info(&self, session: &Arc<AirPlaySession>, info: &AirPlayDeviceInfo) {
        self.listener.on_device_info(session, info);
    }

    fn on_host_ui_requested(&self, session: &Arc<AirPlaySession>) {
        self.listener.on_host_ui_requested(session);
    }

    fn on_command(&self, session: &Arc<AirPlaySession>, command_type: &str, params: &Dict) {
        self.listener.on_command(session, command_type, params);
    }

    fn on_command_response(&self, session: &Arc<AirPlaySession>, command_type: &str, params: &Dict) -> Option<Dict> {
        self.listener.on_command_response(session, command_type, params)
    }

    fn on_remote_control_message(&self, session: &Arc<AirPlaySession>, stream_id: i64, message: &Dict) {
        self.listener.on_remote_control_message(session, stream_id, message);
    }

    fn on_video_playback_ui_requested(&self, session: &Arc<AirPlaySession>) {
        self.listener.on_video_playback_ui_requested(session);
    }

    fn wants_trace(&self) -> bool {
        self.listener.wants_trace()
    }

    fn on_debug_log(&self, message: &str) {
        self.listener.on_debug_log(message);
    }
}

/// The carkit stream with transport diagnostics: packet headers only, never certificate or challenge data.
struct TracedCarkit {
    carkit: Arc<dyn DuplexStream>,
    io: ConnectionIoDiagnostics,
    log: Diag,
}

impl TracedCarkit {
    fn new(carkit: Arc<dyn DuplexStream>, log: Diag, report: Diag) -> Self {
        Self {
            carkit,
            io: ConnectionIoDiagnostics::new(report),
            log,
        }
    }
}

fn wire_summary(bytes: &[u8]) -> String {
    match bytes {
        [0xff, 0x5a, length_high, length_low, flags, seq, ack, session, _, ..] => format!(
            "bytes={} length={} flags={flags} seq={seq} ack={ack} session={session}",
            bytes.len(),
            (u16::from(*length_high) << 8) | u16::from(*length_low)
        ),
        _ => format!("bytes={}", bytes.len()),
    }
}

impl DuplexStream for TracedCarkit {
    fn send(&self, data: &[u8]) -> std::io::Result<()> {
        let started = nano_time();
        (self.log)(&format!("wired link TX begin {}", wire_summary(data)));
        // Bounds each TLS write.
        for chunk in data.chunks(CARKIT_SEND_CHUNK_BYTES) {
            if let Err(error) = self.carkit.send(chunk) {
                self.io.record(
                    ConnectionIoOperation::Write,
                    ConnectionIoResult::Failed,
                    elapsed_millis(started),
                );
                return Err(error);
            }
        }
        (self.log)(&format!("wired link TX completed bytes={}", data.len()));
        self.io.record(
            ConnectionIoOperation::Write,
            ConnectionIoResult::Completed,
            elapsed_millis(started),
        );
        Ok(())
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>> {
        let started = nano_time();
        match self.carkit.recv(max_bytes, timeout_millis) {
            Ok(bytes) => {
                let result = match &bytes {
                    None => ConnectionIoResult::TimedOut,
                    Some(bytes) if bytes.is_empty() => ConnectionIoResult::Ended,
                    Some(_) => ConnectionIoResult::Completed,
                };
                if let Some(bytes) = &bytes {
                    (self.log)(&format!("wired link RX {}", wire_summary(bytes)));
                }
                self.io
                    .record(ConnectionIoOperation::Read, result, elapsed_millis(started));
                Ok(bytes)
            }
            Err(error) => {
                self.io.record(
                    ConnectionIoOperation::Read,
                    ConnectionIoResult::Failed,
                    elapsed_millis(started),
                );
                Err(error)
            }
        }
    }

    fn close(&self) {
        self.carkit.close();
        self.io.finish();
    }
}

#[cfg(test)]
#[path = "bootstrap_tests.rs"]
mod tests;
