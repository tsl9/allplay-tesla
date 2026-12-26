// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/session/BringUpStack.kt).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use cars_airplay::{
    AirPlayDeviceInfo, AirPlaySession, AirPlaySessionListener, AirPlayTcpAccepted, SessionHandle, SessionId,
};
use cars_core::Diag;
use cars_plist::Dict;
use parking_lot::Mutex;

use crate::carplay::link::CarPlayLinks;
use crate::commands::{AudioDuckCommands, describe_command};
use crate::wired::start_watchdog::FirstTcpWatchdog;
use crate::{SessionError, WirelessParts};

pub type NewParts = Arc<dyn Fn() -> Result<Arc<dyn WirelessParts>, SessionError> + Send + Sync>;

/// Returned by [`BringUpStack::own`] into a bring-up whose stack was closed meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackClosed;

/// One owned resource: its closer, under the id [`BringUpStack::own`] gave it.
pub type ResourceId = u64;

struct Owned {
    id: ResourceId,
    close: Box<dyn FnOnce() + Send>,
}

#[derive(Default)]
struct Resources {
    owned: Vec<Owned>,
    closed: bool,
}

/// One bring-up's resources, closed in reverse order of acquisition, and its handoff state.
pub struct BringUpStack {
    new_parts: NewParts,
    parts: OnceLock<Arc<dyn WirelessParts>>,
    resources: Mutex<Resources>,
    next_id: AtomicU64,
    closed: AtomicBool,
    active: Mutex<HashSet<SessionId>>,
    active_count: AtomicUsize,
    /// The iPhone reached the PC over Wi-Fi: an active AirPlay session or a ready iAP2 tunnel.
    joined: AtomicBool,
    rendered: AtomicBool,
    bootstrap: Mutex<Option<ResourceId>>,
    tunnel_ready: AtomicBool,
    handoff_requested: AtomicBool,
    handed_off: AtomicBool,
    first_tcp: OnceLock<Arc<FirstTcpWatchdog>>,
}

impl BringUpStack {
    pub fn new(new_parts: NewParts) -> Arc<Self> {
        Arc::new(Self {
            new_parts,
            parts: OnceLock::new(),
            resources: Mutex::new(Resources::default()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            active: Mutex::new(HashSet::new()),
            active_count: AtomicUsize::new(0),
            joined: AtomicBool::new(false),
            rendered: AtomicBool::new(false),
            bootstrap: Mutex::new(None),
            tunnel_ready: AtomicBool::new(false),
            handoff_requested: AtomicBool::new(false),
            handed_off: AtomicBool::new(false),
            first_tcp: OnceLock::new(),
        })
    }

    /// Makes this bring-up's parts as it begins.
    pub fn make_parts(&self) -> Result<Arc<dyn WirelessParts>, SessionError> {
        let parts = (self.new_parts)()?;
        Ok(self.parts.get_or_init(|| parts).clone())
    }

    /// Set by [`make_parts`](Self::make_parts).
    pub fn parts(&self) -> Option<Arc<dyn WirelessParts>> {
        self.parts.get().cloned()
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn joined(&self) -> bool {
        self.joined.load(Ordering::Acquire)
    }

    pub fn rendered(&self) -> bool {
        self.rendered.load(Ordering::Acquire)
    }

    pub fn has_active(&self) -> bool {
        self.active_count.load(Ordering::Acquire) > 0
    }

    pub fn is_active(&self, session: SessionId) -> bool {
        self.active.lock().contains(&session)
    }

    pub fn tunnel_ready(&self) -> bool {
        self.tunnel_ready.load(Ordering::Acquire)
    }

    pub fn handoff_requested(&self) -> bool {
        self.handoff_requested.load(Ordering::Acquire)
    }

    pub fn handed_off(&self) -> bool {
        self.handed_off.load(Ordering::Acquire)
    }

    /// Takes the resource `close` closes; a stack closed meanwhile closes it and ends the bring-up.
    pub fn own(&self, close: impl FnOnce() + Send + 'static) -> Result<ResourceId, StackClosed> {
        {
            let mut resources = self.resources.lock();
            if !resources.closed {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                resources.owned.push(Owned {
                    id,
                    close: Box::new(close),
                });
                return Ok(id);
            }
        }
        close();
        Err(StackClosed)
    }

    /// The owner `close` closes now closes `resource`, as an iAP2 session closes its link's stream.
    pub fn hand_over(
        &self,
        resource: ResourceId,
        close: impl FnOnce() + Send + 'static,
    ) -> Result<ResourceId, StackClosed> {
        let handed = {
            let mut resources = self.resources.lock();
            take(&mut resources.owned, resource)
        };
        drop(handed);
        self.own(close)
    }

    /// Closes `resource` ahead of the rest of the stack.
    pub fn release(&self, resource: ResourceId) {
        let released = {
            let mut resources = self.resources.lock();
            take(&mut resources.owned, resource)
        };
        if let Some(owned) = released {
            (owned.close)();
        }
    }

    /// The time limit for this bring-up's first AirPlay connection, ended with the stack.
    pub fn set_first_tcp(&self, watchdog: Arc<FirstTcpWatchdog>) {
        let kept = {
            let resources = self.resources.lock();
            !resources.closed && self.first_tcp.set(watchdog.clone()).is_ok()
        };
        if !kept {
            watchdog.terminate();
        }
    }

    pub fn first_tcp(&self) -> Option<&Arc<FirstTcpWatchdog>> {
        self.first_tcp.get()
    }

    /// The Bluetooth bootstrap's iAP2 session, which a completed handoff closes.
    pub fn set_bootstrap(&self, resource: ResourceId) {
        *self.bootstrap.lock() = Some(resource);
    }

    /// onWirelessTunnelReady: iAP2 control can now run over Wi-Fi.
    pub fn on_tunnel_ready(&self, log: &Diag) {
        if self.closed() {
            return;
        }
        self.tunnel_ready.store(true, Ordering::Release);
        self.joined.store(true, Ordering::Release);
        log(&format!(
            "wireless iAP2 tunnel ready; handoffRequested={}",
            self.handoff_requested()
        ));
        self.complete_handoff(log);
    }

    /// maybeCompleteWirelessHandoff: once the iPhone has asked to stop using Bluetooth and the tunnel carries iAP2,
    /// the Bluetooth bootstrap is closed on purpose; the Wi-Fi session stays.
    pub fn complete_handoff(&self, log: &Diag) {
        if !self.handoff_requested() || !self.tunnel_ready() {
            return;
        }
        let Some(resource) = *self.bootstrap.lock() else {
            return;
        };
        if self
            .handed_off
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        log("wireless handoff ready; closing Bluetooth bootstrap transport");
        self.release(resource);
    }

    pub fn close(&self) {
        let owned = {
            let mut resources = self.resources.lock();
            resources.closed = true;
            self.closed.store(true, Ordering::Release);
            std::mem::take(&mut resources.owned)
        };
        if let Some(watchdog) = self.first_tcp() {
            watchdog.terminate();
        }
        for owned in owned.into_iter().rev() {
            (owned.close)();
        }
    }

    fn add_active(&self, session: SessionId) {
        if self.active.lock().insert(session) {
            self.active_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn remove_active(&self, session: SessionId) -> bool {
        let removed = self.active.lock().remove(&session);
        if removed {
            self.active_count.fetch_sub(1, Ordering::AcqRel);
        }
        removed
    }
}

fn take(owned: &mut Vec<Owned>, resource: ResourceId) -> Option<Owned> {
    let index = owned.iter().position(|owned| owned.id == resource)?;
    Some(owned.remove(index))
}

/// What one bring-up's AirPlay sessions report, passed on to `listener` and `links` while its `stack` `is_current`;
/// `ended` is told when a session that went active ends.
pub struct BringUpSessions {
    stack: Arc<BringUpStack>,
    listener: Arc<dyn AirPlaySessionListener>,
    ducks: Arc<AudioDuckCommands>,
    links: Arc<CarPlayLinks>,
    is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ended: Arc<dyn Fn() + Send + Sync>,
    log: Diag,
}

impl BringUpSessions {
    pub fn new(
        stack: Arc<BringUpStack>,
        listener: Arc<dyn AirPlaySessionListener>,
        ducks: Arc<AudioDuckCommands>,
        links: Arc<CarPlayLinks>,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
        ended: Arc<dyn Fn() + Send + Sync>,
        log: Diag,
    ) -> Self {
        Self {
            stack,
            listener,
            ducks,
            links,
            is_current,
            ended,
            log,
        }
    }
}

fn is_bluetooth_handoff_command(command_type: &str) -> bool {
    command_type.eq_ignore_ascii_case("disableBluetooth") || command_type.eq_ignore_ascii_case("disable-bluetooth")
}

impl AirPlaySessionListener for BringUpSessions {
    fn on_tcp_accepted(&self, event: &AirPlayTcpAccepted) {
        if let Some(watchdog) = self.stack.first_tcp() {
            watchdog.accepted(event);
        }
        self.listener.on_tcp_accepted(event);
    }

    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        if self.stack.closed() {
            return;
        }
        if let Some(watchdog) = self.stack.first_tcp() {
            watchdog.session_established();
        }
        self.stack.add_active(session.id());
        // A frame can already have been drawn between SETUP and RECORD.
        if session.has_rendered_main_frame() {
            self.stack.rendered.store(true, Ordering::Release);
        }
        self.stack.joined.store(true, Ordering::Release);
        self.listener.on_session_active(session);
        self.links.active(session);
    }

    /// Only a session that went active ends CarPlay: /info probes and pairing retries also connect.
    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        // Any session that ducked, a retired stack's too, must not leave the music ducked.
        self.ducks.on_session_ended(session.id());
        if !(self.is_current)() {
            return;
        }
        self.listener.on_session_ended(session);
        self.links.ended(session);
        if self.stack.remove_active(session.id()) {
            (self.ended)();
        }
    }

    fn on_main_display_limit(&self, from_setup: bool, max_fps: Option<u64>) {
        if (self.is_current)() {
            self.listener.on_main_display_limit(from_setup, max_fps);
        }
    }

    fn on_video_frame_rendered(&self, session: &Arc<AirPlaySession>) {
        if self.stack.is_active(session.id()) {
            self.stack.rendered.store(true, Ordering::Release);
        }
        self.listener.on_video_frame_rendered(session);
    }

    fn on_corner_mask(&self, session: &Arc<AirPlaySession>, png: &[u8], display_width: u32) {
        self.listener.on_corner_mask(session, png, display_width);
    }

    fn on_transport_error(&self, message: &str) {
        if let Some(watchdog) = self.stack.first_tcp() {
            watchdog.terminate();
        }
        self.listener.on_transport_error(message);
    }

    fn on_device_info(&self, session: &Arc<AirPlaySession>, info: &AirPlayDeviceInfo) {
        self.listener.on_device_info(session, info);
    }

    fn on_host_ui_requested(&self, session: &Arc<AirPlaySession>) {
        self.listener.on_host_ui_requested(session);
    }

    fn on_command(&self, session: &Arc<AirPlaySession>, command_type: &str, params: &Dict) {
        (self.log)(&describe_command(command_type, params));
        self.ducks.on_command(session.id(), command_type, params);
        if self.stack.is_active(session.id())
            && is_bluetooth_handoff_command(command_type)
            && self
                .stack
                .handoff_requested
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            (self.log)(&format!(
                "wireless CarPlay Bluetooth handoff requested; tunnelReady={}",
                self.stack.tunnel_ready()
            ));
            self.stack.complete_handoff(&self.log);
        }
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use cars_airplay::AirPlayListenerIdentity;

    use super::*;
    use crate::wired::start_watchdog::{CancelTimer, Schedule, TimerAction};

    fn stack() -> Arc<BringUpStack> {
        BringUpStack::new(Arc::new(|| Err(SessionError::IllegalState("no parts".to_owned()))))
    }

    fn recorder(order: &Arc<Mutex<Vec<&'static str>>>, name: &'static str) -> impl FnOnce() + Send + 'static {
        let order = order.clone();
        move || order.lock().push(name)
    }

    #[test]
    fn owned_resources_close_in_reverse_order_once() {
        let stack = stack();
        let order = Arc::new(Mutex::new(Vec::new()));
        stack.own(recorder(&order, "network")).unwrap();
        stack.own(recorder(&order, "listener")).unwrap();
        stack.own(recorder(&order, "advertisement")).unwrap();

        stack.close();
        stack.close();

        assert_eq!(*order.lock(), vec!["advertisement", "listener", "network"]);
        assert!(stack.closed());
    }

    #[test]
    fn a_closed_stack_closes_what_it_is_given_and_ends_the_bring_up() {
        let stack = stack();
        stack.close();
        let order = Arc::new(Mutex::new(Vec::new()));

        assert_eq!(stack.own(recorder(&order, "late")), Err(StackClosed));

        assert_eq!(*order.lock(), vec!["late"]);
    }

    #[test]
    fn a_handed_over_resource_is_closed_by_its_new_owner_only() {
        let stack = stack();
        let order = Arc::new(Mutex::new(Vec::new()));
        let rfcomm = stack.own(recorder(&order, "rfcomm")).unwrap();

        let session = stack.hand_over(rfcomm, recorder(&order, "session")).unwrap();
        stack.release(session);
        stack.release(session);
        stack.close();

        assert_eq!(*order.lock(), vec!["session"]);
    }

    #[test]
    fn the_handoff_completes_once_both_the_command_and_the_tunnel_came() {
        let stack = stack();
        let closes = Arc::new(AtomicUsize::new(0));
        let counted = closes.clone();
        let resource = stack
            .own(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        *stack.bootstrap.lock() = None;
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = logs.clone();
        let log: Diag = Arc::new(move |message: &str| recorded.lock().push(message.to_owned()));

        stack.handoff_requested.store(true, Ordering::Release);
        stack.complete_handoff(&log);
        assert_eq!(closes.load(Ordering::SeqCst), 0);

        stack.set_bootstrap(resource);
        stack.on_tunnel_ready(&log);
        stack.complete_handoff(&log);

        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert!(stack.handed_off());
        assert!(stack.joined());
        assert!(
            logs.lock()
                .iter()
                .any(|line| line == "wireless handoff ready; closing Bluetooth bootstrap transport")
        );
    }

    #[test]
    fn a_closed_stack_ignores_its_tunnel() {
        let stack = stack();
        stack.close();
        stack.on_tunnel_ready(&cars_core::no_diag());
        assert!(!stack.tunnel_ready());
        assert!(!stack.joined());
    }

    struct NoListener;
    impl AirPlaySessionListener for NoListener {}

    fn watchdog(cancels: &Arc<AtomicUsize>) -> Arc<FirstTcpWatchdog> {
        let cancels = cancels.clone();
        let schedule: Schedule = Arc::new(move |_delay, _action: TimerAction| -> CancelTimer {
            let cancels = cancels.clone();
            Box::new(move || {
                cancels.fetch_add(1, Ordering::SeqCst);
            })
        });
        FirstTcpWatchdog::new(AirPlayListenerIdentity::new(1), schedule, Arc::new(|| {}))
    }

    fn sessions(stack: &Arc<BringUpStack>) -> BringUpSessions {
        let log = cars_core::no_diag();
        BringUpSessions::new(
            stack.clone(),
            Arc::new(NoListener),
            Arc::new(AudioDuckCommands::new(None, log.clone())),
            Arc::new(CarPlayLinks::new(Arc::new(|_| {}), Arc::new(|_| {}))),
            Arc::new(|| true),
            Arc::new(|| {}),
            log,
        )
    }

    #[test]
    fn closing_the_stack_ends_its_first_connection_limit() {
        let stack = stack();
        let limit = watchdog(&Arc::new(AtomicUsize::new(0)));
        stack.set_first_tcp(limit.clone());
        assert!(!limit.is_terminated());

        stack.close();

        assert!(limit.is_terminated());
        let late = watchdog(&Arc::new(AtomicUsize::new(0)));
        stack.set_first_tcp(late.clone());
        assert!(late.is_terminated());
    }

    #[test]
    fn an_iphone_connection_lifts_the_limit_and_a_transport_error_ends_it() {
        let stack = stack();
        let cancels = Arc::new(AtomicUsize::new(0));
        let limit = watchdog(&cancels);
        stack.set_first_tcp(limit.clone());
        let sessions = sessions(&stack);
        limit.start_session_sent(cars_core::time::nano_time());

        sessions.on_tcp_accepted(&AirPlayTcpAccepted {
            listener: AirPlayListenerIdentity::new(1),
            internal: false,
            accepted_at_nanos: 1,
        });
        assert_eq!(cancels.load(Ordering::SeqCst), 0);
        sessions.on_tcp_accepted(&AirPlayTcpAccepted {
            listener: limit.listener,
            internal: true,
            accepted_at_nanos: 1,
        });
        assert_eq!(cancels.load(Ordering::SeqCst), 0);
        sessions.on_tcp_accepted(&AirPlayTcpAccepted {
            listener: limit.listener,
            internal: false,
            accepted_at_nanos: 1,
        });
        assert_eq!(cancels.load(Ordering::SeqCst), 1);
        assert!(!limit.is_terminated());

        sessions.on_transport_error("reset");

        assert!(limit.is_terminated());
    }

    #[test]
    fn handoff_commands_match_without_case() {
        assert!(is_bluetooth_handoff_command("disableBluetooth"));
        assert!(is_bluetooth_handoff_command("DISABLE-BLUETOOTH"));
        assert!(!is_bluetooth_handoff_command("enableBluetooth"));
    }
}
