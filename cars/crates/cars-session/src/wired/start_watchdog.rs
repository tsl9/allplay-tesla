// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/orchestration/WiredStartWatchdog.kt, com/shilapi/xcertplay/orchestration/FirstTcpWatchdog.kt, com/shilapi/xcertplay/orchestration/ConnectionIoDiagnostics.kt).

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use cars_airplay::{AirPlayListenerIdentity, AirPlayTcpAccepted};
use cars_core::Diag;
use cars_core::time::NanoClock;
use parking_lot::Mutex;

/// What a timer runs when its delay passes; it may run even after its cancel was called.
pub type TimerAction = Arc<dyn Fn() + Send + Sync>;
/// Cancels a scheduled timer.
pub type CancelTimer = Box<dyn FnOnce() + Send>;
/// Runs the action after the delay in milliseconds, unless cancelled first.
pub type Schedule = Arc<dyn Fn(u64, TimerAction) -> CancelTimer + Send + Sync>;

type Callback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct WatchState {
    armed: bool,
    finished: bool,
    rearmed: bool,
    held: bool,
    // The limit in force; a replaced timer that runs anyway finds a newer one and does nothing.
    generation: u64,
    cancel_timer: Option<CancelTimer>,
}

/// A time limit for the iPhone's AirPlay session after a wired `carplay-start-session`.
///
/// The wired control loop has no limit of its own, so an iPhone that accepts the start request but never
/// opens the session would keep the bring-up connecting until the cable was replugged. On a working head
/// unit the session is active 2 to 13 s after the request. When the limit passes, `on_timeout` ends the
/// attempt so the usual retry starts a new one, which asks the iPhone to switch modes again, as a replug
/// does.
///
/// After a reconnect the iPhone opened the USB network 15.8 to 30.2 s after the request, too late for the
/// second request ([`super::start_again::WiredStartAgain`]) to go out within the limit, so the limit is
/// held once while that request still can.
pub struct WiredStartWatchdog {
    this: Weak<Self>,
    schedule: Schedule,
    on_timeout: Callback,
    second_request_can_still_go_out: Arc<dyn Fn() -> bool + Send + Sync>,
    on_hold: Callback,
    timeout_millis: u64,
    state: Mutex<WatchState>,
}

impl WiredStartWatchdog {
    /// The same limit as the wireless first connection (FirstTcpWatchdog::TIMEOUT_MILLIS).
    pub const TIMEOUT_MILLIS: u64 = 30_000;
    /// Well past the latest USB network seen (30.2 s) plus WiredStartAgain::QUIET_MILLIS.
    pub const HELD_TIMEOUT_MILLIS: u64 = 45_000;

    pub fn new(schedule: Schedule, on_timeout: Callback) -> Arc<Self> {
        Self::with_options(
            schedule,
            on_timeout,
            Arc::new(|| false),
            Arc::new(|| {}),
            Self::TIMEOUT_MILLIS,
        )
    }

    pub fn with_options(
        schedule: Schedule,
        on_timeout: Callback,
        second_request_can_still_go_out: Arc<dyn Fn() -> bool + Send + Sync>,
        on_hold: Callback,
        timeout_millis: u64,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            schedule,
            on_timeout,
            second_request_can_still_go_out,
            on_hold,
            timeout_millis,
            state: Mutex::new(WatchState::default()),
        })
    }

    /// The first `carplay-start-session` starts the limit; a repeated one keeps it.
    pub fn start_session_sent(&self) {
        let mut state = self.state.lock();
        if state.armed || state.finished {
            return;
        }
        state.armed = true;
        self.arm(&mut state, self.timeout_millis);
    }

    /// The bring-up's own second request after a late USB network gets a full limit, once.
    pub fn start_session_sent_again(&self) {
        let mut state = self.state.lock();
        if !state.armed || state.finished || state.rearmed {
            return;
        }
        state.rearmed = true;
        Self::cancel(&mut state);
        self.arm(&mut state, self.timeout_millis);
    }

    pub fn session_active(&self) {
        let mut state = self.state.lock();
        state.finished = true;
        Self::cancel(&mut state);
    }

    pub fn terminate(&self) {
        let mut state = self.state.lock();
        state.finished = true;
        Self::cancel(&mut state);
    }

    fn arm(&self, state: &mut WatchState, delay_millis: u64) {
        state.generation += 1;
        let armed_generation = state.generation;
        let this = self.this.clone();
        let action: TimerAction = Arc::new(move || {
            if let Some(watchdog) = this.upgrade() {
                watchdog.expire(armed_generation);
            }
        });
        state.cancel_timer = Some((self.schedule)(delay_millis, action));
    }

    fn expire(&self, armed_generation: u64) {
        let holding = {
            let mut state = self.state.lock();
            if state.finished || armed_generation != state.generation {
                return;
            }
            if !state.held && !state.rearmed && (self.second_request_can_still_go_out)() {
                state.held = true;
                self.arm(
                    &mut state,
                    Self::HELD_TIMEOUT_MILLIS.saturating_sub(self.timeout_millis),
                );
                true
            } else {
                state.finished = true;
                state.cancel_timer = None;
                false
            }
        };
        if holding {
            (self.on_hold)();
        } else {
            (self.on_timeout)();
        }
    }

    fn cancel(state: &mut WatchState) {
        if let Some(cancel) = state.cancel_timer.take() {
            cancel();
        }
    }
}

#[derive(Default)]
struct FirstTcpState {
    first_start_nanos: Option<u64>,
    first_accept_nanos: Option<u64>,
    success: bool,
    cancel_timer: Option<CancelTimer>,
}

/// Fails a wireless attempt whose iPhone never opened a TCP connection to `listener` in time after the
/// first successful StartSession.
pub struct FirstTcpWatchdog {
    this: Weak<Self>,
    pub listener: AirPlayListenerIdentity,
    schedule: Schedule,
    on_timeout: Callback,
    now_nanos: NanoClock,
    timeout_millis: u64,
    log: Diag,
    terminated: AtomicBool,
    state: Mutex<FirstTcpState>,
}

impl FirstTcpWatchdog {
    /// WirelessStartupPolicy.FIRST_TCP_MILLIS.
    pub const TIMEOUT_MILLIS: u64 = 30_000;

    pub fn new(listener: AirPlayListenerIdentity, schedule: Schedule, on_timeout: Callback) -> Arc<Self> {
        Self::with_options(
            listener,
            schedule,
            on_timeout,
            Arc::new(cars_core::time::nano_time),
            Self::TIMEOUT_MILLIS,
            cars_core::no_diag(),
        )
    }

    pub fn with_options(
        listener: AirPlayListenerIdentity,
        schedule: Schedule,
        on_timeout: Callback,
        now_nanos: NanoClock,
        timeout_millis: u64,
        log: Diag,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            listener,
            schedule,
            on_timeout,
            now_nanos,
            timeout_millis,
            log,
            terminated: AtomicBool::new(false),
            state: Mutex::new(FirstTcpState::default()),
        })
    }

    pub fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    pub fn start_session_sent(&self, sent_at_nanos: u64) {
        let mut state = self.state.lock();
        if self.is_terminated() || state.first_start_nanos.is_some() {
            return;
        }
        state.first_start_nanos = Some(sent_at_nanos);
        (self.log)(&format!("StartSession atNs={sent_at_nanos}"));
        if state.success || state.first_accept_nanos.is_some() {
            return;
        }
        let elapsed_millis = (self.now_nanos)().saturating_sub(sent_at_nanos) / 1_000_000;
        let remaining = self.timeout_millis.saturating_sub(elapsed_millis);
        let this = self.this.clone();
        let action: TimerAction = Arc::new(move || {
            if let Some(watchdog) = this.upgrade() {
                watchdog.expire();
            }
        });
        state.cancel_timer = Some((self.schedule)(remaining, action));
    }

    pub fn accepted(&self, event: &AirPlayTcpAccepted) -> bool {
        let mut state = self.state.lock();
        if self.is_terminated() || event.listener != self.listener || event.internal {
            return false;
        }
        if state.first_accept_nanos.is_none() {
            state.first_accept_nanos = Some(event.accepted_at_nanos);
            (self.log)(&format!("first TCP atNs={}", event.accepted_at_nanos));
        }
        Self::cancel(&mut state);
        true
    }

    pub fn session_established(&self) -> bool {
        let mut state = self.state.lock();
        if self.is_terminated() {
            return false;
        }
        if !state.success {
            (self.log)(&format!("session established atNs={}", (self.now_nanos)()));
        }
        state.success = true;
        Self::cancel(&mut state);
        true
    }

    pub fn terminate(&self) -> bool {
        let mut state = self.state.lock();
        if self.is_terminated() {
            return false;
        }
        self.terminated.store(true, Ordering::Release);
        Self::cancel(&mut state);
        true
    }

    fn expire(&self) {
        {
            let mut state = self.state.lock();
            if self.is_terminated()
                || state.success
                || state.first_accept_nanos.is_some()
                || state.first_start_nanos.is_none()
            {
                return;
            }
            self.terminated.store(true, Ordering::Release);
            state.cancel_timer = None;
            (self.log)(&format!(
                "first TCP timeout atNs={} startNs={}",
                (self.now_nanos)(),
                state.first_start_nanos.unwrap_or_default()
            ));
        }
        (self.on_timeout)();
    }

    fn cancel(state: &mut FirstTcpState) {
        if let Some(cancel) = state.cancel_timer.take() {
            cancel();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConnectionIoOperation {
    Read,
    Write,
}

impl fmt::Display for ConnectionIoOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "READ",
            Self::Write => "WRITE",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConnectionIoResult {
    Completed,
    TimedOut,
    Ended,
    Failed,
}

impl fmt::Display for ConnectionIoResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Completed => "COMPLETED",
            Self::TimedOut => "TIMED_OUT",
            Self::Ended => "ENDED",
            Self::Failed => "FAILED",
        })
    }
}

struct IoCounters {
    reads: u64,
    writes: u64,
    timeouts: u64,
    ends: u64,
    failures: u64,
    max_read_millis: i64,
    max_write_millis: i64,
    first_read: bool,
    first_write: bool,
    first_failure: bool,
    finished: bool,
    last_report_nanos: u64,
}

impl IoCounters {
    fn summary(&self) -> String {
        format!(
            "readCalls={} writeCalls={} readTimeouts={} ends={} failures={} maxReadMs={} maxWriteMs={}",
            self.reads,
            self.writes,
            self.timeouts,
            self.ends,
            self.failures,
            self.max_read_millis,
            self.max_write_millis
        )
    }
}

/// Scalar transport timings only. No payloads, addresses, names, UUIDs or failure messages.
pub struct ConnectionIoDiagnostics {
    report: Diag,
    clock_nanos: NanoClock,
    counters: Mutex<IoCounters>,
}

impl ConnectionIoDiagnostics {
    const REPORT_INTERVAL_NANOS: u64 = 10_000_000_000;

    pub fn new(report: Diag) -> Self {
        Self::with_clock(report, Arc::new(cars_core::time::nano_time))
    }

    pub fn with_clock(report: Diag, clock_nanos: NanoClock) -> Self {
        let last_report_nanos = clock_nanos();
        Self {
            report,
            clock_nanos,
            counters: Mutex::new(IoCounters {
                reads: 0,
                writes: 0,
                timeouts: 0,
                ends: 0,
                failures: 0,
                max_read_millis: 0,
                max_write_millis: 0,
                first_read: true,
                first_write: true,
                first_failure: true,
                finished: false,
                last_report_nanos,
            }),
        }
    }

    pub fn record(&self, operation: ConnectionIoOperation, result: ConnectionIoResult, elapsed_millis: i64) {
        let mut counters = self.counters.lock();
        if counters.finished {
            return;
        }
        let duration = elapsed_millis.max(0);
        let first = match operation {
            ConnectionIoOperation::Read => {
                counters.reads += 1;
                counters.max_read_millis = counters.max_read_millis.max(duration);
                std::mem::replace(&mut counters.first_read, false)
            }
            ConnectionIoOperation::Write => {
                counters.writes += 1;
                counters.max_write_millis = counters.max_write_millis.max(duration);
                std::mem::replace(&mut counters.first_write, false)
            }
        };
        match result {
            ConnectionIoResult::TimedOut => counters.timeouts += 1,
            ConnectionIoResult::Ended => counters.ends += 1,
            ConnectionIoResult::Failed => counters.failures += 1,
            ConnectionIoResult::Completed => {}
        }
        let failed_first = result == ConnectionIoResult::Failed && counters.first_failure;
        if failed_first {
            counters.first_failure = false;
        }
        let now = (self.clock_nanos)();
        if first || failed_first || now.wrapping_sub(counters.last_report_nanos) >= Self::REPORT_INTERVAL_NANOS {
            counters.last_report_nanos = now;
            self.emit(&format!(
                "wired io operation={operation} result={result} elapsedMs={duration} {}",
                counters.summary()
            ));
        }
    }

    pub fn finish(&self) {
        let mut counters = self.counters.lock();
        if counters.finished {
            return;
        }
        counters.finished = true;
        self.emit(&format!("wired io final {}", counters.summary()));
    }

    fn emit(&self, message: &str) {
        // Diagnostics must not change connection or cleanup behavior.
        let _ = catch_unwind(AssertUnwindSafe(|| (self.report)(message)));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::thread;

    use super::*;

    #[derive(Default)]
    struct Timers {
        delay: Mutex<Option<u64>>,
        timer: Mutex<Option<TimerAction>>,
        cancelled: AtomicUsize,
        timeouts: AtomicUsize,
    }

    impl Timers {
        fn timer(&self) -> Option<TimerAction> {
            self.timer.lock().clone()
        }

        fn fire(&self) {
            let timer = self.timer().unwrap();
            timer();
        }

        fn cancelled(&self) -> usize {
            self.cancelled.load(Ordering::SeqCst)
        }

        fn timeouts(&self) -> usize {
            self.timeouts.load(Ordering::SeqCst)
        }
    }

    fn watchdog(timers: &Arc<Timers>) -> Arc<WiredStartWatchdog> {
        let scheduled = timers.clone();
        let timed_out = timers.clone();
        WiredStartWatchdog::new(
            Arc::new(move |delay, action| {
                *scheduled.delay.lock() = Some(delay);
                *scheduled.timer.lock() = Some(action);
                let cancelled = scheduled.clone();
                Box::new(move || {
                    cancelled.cancelled.fetch_add(1, Ordering::SeqCst);
                })
            }),
            Arc::new(move || {
                timed_out.timeouts.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[derive(Default)]
    struct Clock {
        now_millis: AtomicU64,
        pending: Mutex<Vec<(u64, TimerAction)>>,
        holds_at: Mutex<Vec<u64>>,
        timeouts_at: Mutex<Vec<u64>>,
    }

    impl Clock {
        fn now(&self) -> u64 {
            self.now_millis.load(Ordering::SeqCst)
        }

        fn advance_to(&self, millis: u64) {
            loop {
                let next = {
                    let mut pending = self.pending.lock();
                    let Some(index) = pending
                        .iter()
                        .enumerate()
                        .filter(|(_, (at, _))| *at <= millis)
                        .min_by_key(|(_, (at, _))| *at)
                        .map(|(index, _)| index)
                    else {
                        break;
                    };
                    pending.remove(index)
                };
                self.now_millis.store(next.0, Ordering::SeqCst);
                (next.1)();
            }
            self.now_millis.store(millis, Ordering::SeqCst);
        }
    }

    fn timed_watchdog(
        clock: &Arc<Clock>,
        second_request_can_still_go_out: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<WiredStartWatchdog> {
        let scheduled = clock.clone();
        let timed_out = clock.clone();
        let held = clock.clone();
        WiredStartWatchdog::with_options(
            Arc::new(move |delay, action| {
                let at = scheduled.now() + delay;
                scheduled.pending.lock().push((at, action));
                Box::new(|| {})
            }),
            Arc::new(move || timed_out.timeouts_at.lock().push(timed_out.now())),
            second_request_can_still_go_out,
            Arc::new(move || held.holds_at.lock().push(held.now())),
            WiredStartWatchdog::TIMEOUT_MILLIS,
        )
    }

    #[test]
    fn nothing_is_timed_before_the_start_request() {
        let timers = Arc::new(Timers::default());
        let _watch = watchdog(&timers);
        assert!(timers.timer().is_none());
        assert_eq!(timers.timeouts(), 0);
    }

    #[test]
    fn an_iphone_that_never_opens_the_session_ends_the_attempt_once() {
        let timers = Arc::new(Timers::default());
        let watch = watchdog(&timers);
        watch.start_session_sent();
        assert_eq!(*timers.delay.lock(), Some(WiredStartWatchdog::TIMEOUT_MILLIS));
        timers.fire();
        timers.fire();
        assert_eq!(timers.timeouts(), 1);
    }

    #[test]
    fn a_repeated_start_request_keeps_the_first_deadline() {
        let timers = Arc::new(Timers::default());
        let watch = watchdog(&timers);
        watch.start_session_sent();
        let first = timers.timer().unwrap();
        watch.start_session_sent();
        assert!(Arc::ptr_eq(&first, &timers.timer().unwrap()));
        assert_eq!(timers.cancelled(), 0);
    }

    #[test]
    fn the_own_second_request_gets_a_full_limit_once() {
        let timers = Arc::new(Timers::default());
        let watch = watchdog(&timers);
        watch.start_session_sent();
        let first = timers.timer().unwrap();
        watch.start_session_sent_again();
        assert_eq!(timers.cancelled(), 1);
        assert_eq!(*timers.delay.lock(), Some(WiredStartWatchdog::TIMEOUT_MILLIS));
        first();
        assert_eq!(timers.timeouts(), 0);
        let second = timers.timer().unwrap();
        watch.start_session_sent_again();
        assert!(Arc::ptr_eq(&second, &timers.timer().unwrap()));
        assert_eq!(timers.cancelled(), 1);
        timers.fire();
        assert_eq!(timers.timeouts(), 1);
    }

    #[test]
    fn no_second_limit_without_a_first_request_or_after_the_session() {
        let timers = Arc::new(Timers::default());
        let watch = watchdog(&timers);
        watch.start_session_sent_again();
        assert!(timers.timer().is_none());
        watch.start_session_sent();
        watch.session_active();
        watch.start_session_sent_again();
        assert_eq!(timers.cancelled(), 1);
        timers.fire();
        assert_eq!(timers.timeouts(), 0);
    }

    #[test]
    fn an_active_session_cancels_the_limit() {
        let timers = Arc::new(Timers::default());
        let watch = watchdog(&timers);
        watch.start_session_sent();
        watch.session_active();
        assert_eq!(timers.cancelled(), 1);
        timers.fire();
        assert_eq!(timers.timeouts(), 0);
        watch.start_session_sent();
        assert_eq!(timers.cancelled(), 1);
    }

    #[test]
    fn teardown_cancels_the_limit() {
        let timers = Arc::new(Timers::default());
        let watch = watchdog(&timers);
        watch.start_session_sent();
        watch.terminate();
        timers.fire();
        assert_eq!(timers.timeouts(), 0);
    }

    #[test]
    fn the_first_limit_is_held_until_45s_while_the_second_request_can_still_go_out() {
        let clock = Arc::new(Clock::default());
        let watch = timed_watchdog(&clock, Arc::new(|| true));
        watch.start_session_sent();
        clock.advance_to(120_000);
        assert_eq!(*clock.holds_at.lock(), vec![30_000]);
        assert_eq!(*clock.timeouts_at.lock(), vec![45_000]);
    }

    #[test]
    fn a_second_request_during_the_hold_gets_a_full_limit() {
        let clock = Arc::new(Clock::default());
        let watch = timed_watchdog(&clock, Arc::new(|| true));
        watch.start_session_sent();
        clock.advance_to(33_000);
        watch.start_session_sent_again();
        clock.advance_to(120_000);
        assert_eq!(*clock.timeouts_at.lock(), vec![63_000]);
    }

    #[test]
    fn the_hold_is_decided_when_the_first_limit_passes() {
        let clock = Arc::new(Clock::default());
        let can_go_out = Arc::new(AtomicBool::new(true));
        let reader = can_go_out.clone();
        let watch = timed_watchdog(&clock, Arc::new(move || reader.load(Ordering::SeqCst)));
        watch.start_session_sent();
        clock.advance_to(20_000);
        can_go_out.store(false, Ordering::SeqCst);
        clock.advance_to(120_000);
        assert!(clock.holds_at.lock().is_empty());
        assert_eq!(*clock.timeouts_at.lock(), vec![30_000]);
    }

    #[test]
    fn the_limit_after_the_second_request_is_never_held() {
        let clock = Arc::new(Clock::default());
        let watch = timed_watchdog(&clock, Arc::new(|| true));
        watch.start_session_sent();
        clock.advance_to(10_000);
        watch.start_session_sent_again();
        clock.advance_to(120_000);
        assert!(clock.holds_at.lock().is_empty());
        assert_eq!(*clock.timeouts_at.lock(), vec![40_000]);
    }

    #[test]
    fn an_active_session_during_the_hold_cancels_it() {
        let clock = Arc::new(Clock::default());
        let watch = timed_watchdog(&clock, Arc::new(|| true));
        watch.start_session_sent();
        clock.advance_to(35_000);
        watch.session_active();
        clock.advance_to(120_000);
        assert!(clock.timeouts_at.lock().is_empty());
    }

    #[derive(Default)]
    struct TcpTimers {
        now: AtomicU64,
        deadline: Mutex<Option<u64>>,
        timer: Mutex<Option<TimerAction>>,
        failures: AtomicUsize,
    }

    impl TcpTimers {
        fn set_now(&self, millis: u64) {
            self.now.store(millis, Ordering::SeqCst);
        }

        fn now(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }

        fn fire(&self) {
            let timer = self.timer.lock().clone().unwrap();
            timer();
        }

        fn failures(&self) -> usize {
            self.failures.load(Ordering::SeqCst)
        }
    }

    fn tcp_watchdog(timers: &Arc<TcpTimers>, identity: AirPlayListenerIdentity) -> Arc<FirstTcpWatchdog> {
        let scheduled = timers.clone();
        let failed = timers.clone();
        let clock = timers.clone();
        FirstTcpWatchdog::with_options(
            identity,
            Arc::new(move |delay, action| {
                *scheduled.deadline.lock() = Some(scheduled.now() + delay);
                *scheduled.timer.lock() = Some(action);
                let cancelled = scheduled.clone();
                Box::new(move || *cancelled.deadline.lock() = None)
            }),
            Arc::new(move || {
                failed.failures.fetch_add(1, Ordering::SeqCst);
            }),
            Arc::new(move || clock.now() * 1_000_000),
            FirstTcpWatchdog::TIMEOUT_MILLIS,
            cars_core::no_diag(),
        )
    }

    fn event(timers: &TcpTimers, owner: AirPlayListenerIdentity, internal: bool) -> AirPlayTcpAccepted {
        AirPlayTcpAccepted {
            listener: owner,
            internal,
            accepted_at_nanos: timers.now() * 1_000_000,
        }
    }

    #[test]
    fn no_successful_start_session_does_not_arm_timer() {
        let timers = Arc::new(TcpTimers::default());
        let _watch = tcp_watchdog(&timers, AirPlayListenerIdentity::new(7));
        timers.set_now(60_000);
        assert!(timers.timer.lock().is_none());
        assert_eq!(timers.failures(), 0);
    }

    #[test]
    fn repeated_start_does_not_extend_deadline() {
        let timers = Arc::new(TcpTimers::default());
        let watch = tcp_watchdog(&timers, AirPlayListenerIdentity::new(7));
        watch.start_session_sent(0);
        timers.set_now(20_000);
        watch.start_session_sent(timers.now() * 1_000_000);
        assert_eq!(*timers.deadline.lock(), Some(30_000));
        timers.set_now(30_000);
        timers.fire();
        assert_eq!(timers.failures(), 1);
        assert!(watch.is_terminated());
        timers.fire();
        assert_eq!(timers.failures(), 1);
    }

    #[test]
    fn early_accept_avoids_timer_and_does_not_declare_session_active() {
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = logs.clone();
        let identity = AirPlayListenerIdentity::new(7);
        let watch = FirstTcpWatchdog::with_options(
            identity,
            Arc::new(|_, _| panic!("Unexpected timer")),
            Arc::new(|| {}),
            Arc::new(cars_core::time::nano_time),
            FirstTcpWatchdog::TIMEOUT_MILLIS,
            Arc::new(move |line: &str| sink.lock().push(line.to_owned())),
        );
        let timers = TcpTimers::default();
        assert!(watch.accepted(&event(&timers, identity, false)));
        watch.start_session_sent(1);
        assert!(!logs.lock().iter().any(|line| line.contains("session established")));
        assert!(!watch.is_terminated());
    }

    #[test]
    fn local_probe_and_other_listener_cannot_cancel_timer() {
        let timers = Arc::new(TcpTimers::default());
        let identity = AirPlayListenerIdentity::new(7);
        let watch = tcp_watchdog(&timers, identity);
        watch.start_session_sent(0);
        assert!(!watch.accepted(&event(&timers, identity, true)));
        assert!(!watch.accepted(&event(&timers, AirPlayListenerIdentity::new(6), false)));
        assert!(!watch.accepted(&event(&timers, AirPlayListenerIdentity::new(7), false)));
        timers.set_now(30_000);
        timers.fire();
        assert_eq!(timers.failures(), 1);
    }

    #[test]
    fn accept_wins_against_already_queued_timeout() {
        let timers = Arc::new(TcpTimers::default());
        let identity = AirPlayListenerIdentity::new(7);
        let watch = tcp_watchdog(&timers, identity);
        watch.start_session_sent(0);
        timers.set_now(30_000);
        assert!(watch.accepted(&event(&timers, identity, false)));
        timers.fire();
        assert_eq!(timers.failures(), 0);
        assert!(!watch.is_terminated());
    }

    #[test]
    fn timeout_wins_and_late_accept_cannot_revive() {
        let timers = Arc::new(TcpTimers::default());
        let identity = AirPlayListenerIdentity::new(7);
        let watch = tcp_watchdog(&timers, identity);
        watch.start_session_sent(0);
        timers.set_now(30_000);
        timers.fire();
        assert!(!watch.accepted(&event(&timers, identity, false)));
        assert!(!watch.session_established());
        assert!(!watch.terminate());
        assert_eq!(timers.failures(), 1);
    }

    #[test]
    fn session_success_and_user_cancellation_invalidate_queued_timer() {
        for success in [true, false] {
            let timers = Arc::new(TcpTimers::default());
            let watch = tcp_watchdog(&timers, AirPlayListenerIdentity::new(7));
            watch.start_session_sent(0);
            if success {
                watch.session_established();
            } else {
                watch.terminate();
            }
            timers.set_now(60_000);
            timers.fire();
            assert_eq!(timers.failures(), 0);
        }
    }

    #[test]
    fn old_timer_cannot_end_new_attempt() {
        let timers = Arc::new(TcpTimers::default());
        let identity = AirPlayListenerIdentity::new(7);
        let old = tcp_watchdog(&timers, identity);
        old.start_session_sent(0);
        let queued = timers.timer.lock().clone().unwrap();
        old.terminate();
        let current = tcp_watchdog(&timers, identity);
        current.start_session_sent(0);
        queued();
        assert!(!current.is_terminated());
        assert_eq!(timers.failures(), 0);
    }

    #[test]
    fn concurrent_accept_and_timeout_have_exactly_one_outcome() {
        for _ in 0..50 {
            let identity = AirPlayListenerIdentity::new(7);
            let outcomes = Arc::new(AtomicUsize::new(0));
            let expire: Arc<Mutex<Option<TimerAction>>> = Arc::new(Mutex::new(None));
            let stored = expire.clone();
            let counted = outcomes.clone();
            let watch = FirstTcpWatchdog::with_options(
                identity,
                Arc::new(move |_, action| {
                    *stored.lock() = Some(action);
                    Box::new(|| {})
                }),
                Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                }),
                Arc::new(|| 0),
                FirstTcpWatchdog::TIMEOUT_MILLIS,
                cars_core::no_diag(),
            );
            watch.start_session_sent(0);
            let expire = expire.lock().clone().unwrap();
            let start = Arc::new(std::sync::Barrier::new(2));
            let tcp = {
                let start = start.clone();
                let watch = watch.clone();
                let outcomes = outcomes.clone();
                thread::spawn(move || {
                    start.wait();
                    let accepted = AirPlayTcpAccepted {
                        listener: identity,
                        internal: false,
                        accepted_at_nanos: 0,
                    };
                    if watch.accepted(&accepted) {
                        outcomes.fetch_add(1, Ordering::SeqCst);
                    }
                })
            };
            let timeout = thread::spawn(move || {
                start.wait();
                expire();
            });
            tcp.join().unwrap();
            timeout.join().unwrap();
            assert_eq!(outcomes.load(Ordering::SeqCst), 1);
        }
    }

    fn collecting() -> (Diag, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        (Arc::new(move |line: &str| sink.lock().push(line.to_owned())), lines)
    }

    #[test]
    fn a_packet_storm_keeps_counts_and_timings_without_logging_every_operation() {
        let now = Arc::new(AtomicU64::new(0));
        let clock = now.clone();
        let (report, lines) = collecting();
        let diagnostics = ConnectionIoDiagnostics::with_clock(report, Arc::new(move || clock.load(Ordering::SeqCst)));
        for index in 0..10_000 {
            diagnostics.record(
                ConnectionIoOperation::Write,
                ConnectionIoResult::Completed,
                if index == 5_000 { 1_937 } else { 2 },
            );
            diagnostics.record(
                ConnectionIoOperation::Read,
                if index % 2 == 0 {
                    ConnectionIoResult::TimedOut
                } else {
                    ConnectionIoResult::Completed
                },
                909,
            );
        }
        assert_eq!(lines.lock().len(), 2);
        now.store(10_000_000_000, Ordering::SeqCst);
        diagnostics.record(ConnectionIoOperation::Read, ConnectionIoResult::Completed, 1);
        assert_eq!(lines.lock().len(), 3);
        diagnostics.finish();
        diagnostics.finish();
        let lines = lines.lock();
        assert_eq!(lines.len(), 4);
        let last = lines.last().unwrap();
        assert!(last.contains("readCalls=10001 writeCalls=10000 readTimeouts=5000"));
        assert!(last.contains("maxReadMs=909 maxWriteMs=1937"));
        assert!(lines.iter().all(|line| line.len() < 250));
    }

    #[test]
    fn failures_and_end_of_stream_stay_distinct_from_timeouts_and_are_bounded() {
        let (report, lines) = collecting();
        let diagnostics = ConnectionIoDiagnostics::with_clock(report, Arc::new(|| 0));
        diagnostics.record(ConnectionIoOperation::Read, ConnectionIoResult::TimedOut, 900);
        for _ in 0..100 {
            diagnostics.record(ConnectionIoOperation::Read, ConnectionIoResult::Failed, 7);
        }
        diagnostics.record(ConnectionIoOperation::Read, ConnectionIoResult::Ended, 0);
        diagnostics.finish();
        let lines = lines.lock();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("result=FAILED"));
        assert!(lines.last().unwrap().contains("readTimeouts=1 ends=1 failures=100"));
        assert!(!lines.join(", ").contains("bytes"));
    }

    #[test]
    fn a_broken_diagnostic_sink_cannot_fail_the_transport() {
        let diagnostics =
            ConnectionIoDiagnostics::with_clock(Arc::new(|_: &str| panic!("private failure detail")), Arc::new(|| 0));
        diagnostics.record(ConnectionIoOperation::Write, ConnectionIoResult::Completed, -5);
        diagnostics.record(ConnectionIoOperation::Read, ConnectionIoResult::Failed, 1);
        diagnostics.finish();
    }
}
