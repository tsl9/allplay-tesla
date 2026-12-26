// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2ControlDeadline.kt, com/shilapi/xcertplay/transport/Iap2WirelessControlClient.kt).

use std::sync::atomic::{AtomicBool, Ordering};

use cars_core::time::{NanoClock, nano_time};

use crate::Iap2Error;
use crate::control::wireless::Iap2WirelessControlClient;

const NANOS_PER_MILLISECOND: u64 = 1_000_000;

/// An unlimited drive still has a bounded authentication handshake and bounded I/O polls.
pub struct Iap2ControlDeadline {
    timeout_millis: u64,
    clock_nanos: NanoClock,
    unlimited: bool,
    started_nanos: u64,
    authenticated: AtomicBool,
}

impl Iap2ControlDeadline {
    pub const HANDSHAKE_MILLIS: u64 = 60_000;
    pub const MAX_POLL_MILLIS: u64 = 30_000;

    pub fn new(timeout_millis: u64) -> Self {
        Self::with_clock(timeout_millis, std::sync::Arc::new(nano_time))
    }

    pub fn with_clock(timeout_millis: u64, clock_nanos: NanoClock) -> Self {
        let started_nanos = clock_nanos();
        Self {
            timeout_millis,
            clock_nanos,
            unlimited: timeout_millis == u64::MAX,
            started_nanos,
            authenticated: AtomicBool::new(false),
        }
    }

    pub fn authenticated(&self) {
        self.authenticated.store(true, Ordering::Release);
    }

    pub fn remaining_millis(&self) -> u64 {
        if self.unlimited && self.authenticated.load(Ordering::Acquire) {
            return Self::MAX_POLL_MILLIS;
        }
        let budget = if self.unlimited {
            Self::HANDSHAKE_MILLIS
        } else {
            self.timeout_millis
        };
        let elapsed_nanos = (self.clock_nanos)().saturating_sub(self.started_nanos);
        let budget_nanos = budget.saturating_mul(NANOS_PER_MILLISECOND);
        let Some(remaining_nanos) = budget_nanos
            .checked_sub(elapsed_nanos)
            .filter(|remaining| *remaining > 0)
        else {
            return 0;
        };
        remaining_nanos
            .div_ceil(NANOS_PER_MILLISECOND)
            .min(Self::MAX_POLL_MILLIS)
    }
}

/// A bounded bring-up deadline that a proven live session can extend for ongoing control updates.
pub struct WirelessControlDeadline {
    now_nanos: NanoClock,
    extended_for_live_session: AtomicBool,
    deadline_nanos: u64,
}

impl WirelessControlDeadline {
    const MAX_POLL_MILLIS: u64 = 5 * 60 * 1_000;

    pub fn new(timeout_millis: u64) -> Self {
        Self::with_clock(timeout_millis, std::sync::Arc::new(nano_time))
    }

    pub fn with_clock(timeout_millis: u64, now_nanos: NanoClock) -> Self {
        let deadline_nanos = if timeout_millis == Iap2WirelessControlClient::NO_TIMEOUT_MILLIS {
            u64::MAX
        } else {
            let now = now_nanos();
            let delta = timeout_millis.saturating_mul(NANOS_PER_MILLISECOND);
            now.saturating_add(delta)
        };
        Self {
            now_nanos,
            extended_for_live_session: AtomicBool::new(false),
            deadline_nanos,
        }
    }

    /// `keep_alive` is consulted only once the original deadline has passed; pass `&|| false` for the
    /// bring-up phases that must stay bounded.
    pub fn remaining_millis(&self, keep_alive: &dyn Fn() -> bool) -> u64 {
        if self.extended_for_live_session.load(Ordering::Acquire) {
            return if keep_alive() { Self::MAX_POLL_MILLIS } else { 0 };
        }
        if self.deadline_nanos == u64::MAX {
            return Self::MAX_POLL_MILLIS;
        }
        let Some(remaining) = self
            .deadline_nanos
            .checked_sub((self.now_nanos)())
            .filter(|remaining| *remaining > 0)
        else {
            if !keep_alive() {
                return 0;
            }
            self.extended_for_live_session.store(true, Ordering::Release);
            return Self::MAX_POLL_MILLIS;
        };
        remaining.div_ceil(NANOS_PER_MILLISECOND).min(Self::MAX_POLL_MILLIS)
    }

    pub fn require_remaining(&self, keep_alive: &dyn Fn() -> bool) -> Result<u64, Iap2Error> {
        match self.remaining_millis(keep_alive) {
            0 => Err(Iap2Error::TimedOut(
                "Timed out during wireless iAP2 control bring-up".to_string(),
            )),
            remaining => Ok(remaining),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use super::*;

    const START: u64 = 1_000_000_000;

    fn clock(now: &Arc<AtomicU64>) -> NanoClock {
        let now = Arc::clone(now);
        Arc::new(move || now.load(Ordering::SeqCst))
    }

    fn set(now: &Arc<AtomicU64>, value: u64) {
        now.store(value, Ordering::SeqCst);
    }

    #[test]
    fn an_authenticated_drive_survives_five_minutes_and_a_full_day() {
        let now = Arc::new(AtomicU64::new(0));
        let deadline = Iap2ControlDeadline::with_clock(u64::MAX, clock(&now));
        deadline.authenticated();
        for minutes in [6u64, 90, 25 * 60] {
            set(&now, minutes * 60_000_000_000);
            assert_eq!(deadline.remaining_millis(), 30_000);
        }
    }

    #[test]
    fn unlimited_drive_does_not_leave_an_unauthenticated_handshake_hanging() {
        let now = Arc::new(AtomicU64::new(0));
        let deadline = Iap2ControlDeadline::with_clock(u64::MAX, clock(&now));
        set(&now, 59_999_000_000);
        assert_eq!(deadline.remaining_millis(), 1);
        set(&now, 60_000_000_000);
        assert_eq!(deadline.remaining_millis(), 0);
    }

    #[test]
    fn explicit_finite_windows_still_expire_after_authentication() {
        let now = Arc::new(AtomicU64::new(START));
        let deadline = Iap2ControlDeadline::with_clock(100, clock(&now));
        deadline.authenticated();
        set(&now, START + 100_000_000);
        assert_eq!(deadline.remaining_millis(), 0);
    }

    #[test]
    fn bring_up_remains_bounded_even_if_the_caller_has_a_valid_session_proof() {
        let now = Arc::new(AtomicU64::new(0));
        let deadline = WirelessControlDeadline::with_clock(1_000, clock(&now));
        assert_eq!(deadline.require_remaining(&|| false).unwrap(), 1_000);
        set(&now, 1_000_000_000);
        assert!(matches!(
            deadline.require_remaining(&|| false),
            Err(Iap2Error::TimedOut(message)) if message == "Timed out during wireless iAP2 control bring-up"
        ));
        assert_eq!(deadline.require_remaining(&|| true).unwrap(), 300_000);
    }

    #[test]
    fn a_live_session_keeps_control_updates_after_the_original_deadline_but_ends_when_proof_is_withdrawn() {
        let now = Arc::new(AtomicU64::new(0));
        let live = Arc::new(AtomicBool::new(true));
        let deadline = WirelessControlDeadline::with_clock(300_000, clock(&now));
        let keep_alive = {
            let live = Arc::clone(&live);
            move || live.load(Ordering::SeqCst)
        };
        set(&now, 300_000_000_000);
        assert_eq!(deadline.remaining_millis(&keep_alive), 300_000);
        set(&now, 300_000_000_000 + 24 * 60 * 60 * 1_000_000_000);
        assert_eq!(deadline.require_remaining(&keep_alive).unwrap(), 300_000);
        live.store(false, Ordering::SeqCst);
        assert_eq!(deadline.remaining_millis(&keep_alive), 0);
    }

    #[test]
    fn an_unproven_session_times_out_without_extending_the_deadline() {
        let now = Arc::new(AtomicU64::new(0));
        let checks = AtomicUsize::new(0);
        let deadline = WirelessControlDeadline::with_clock(1_000, clock(&now));
        let absent = || {
            checks.fetch_add(1, Ordering::SeqCst);
            false
        };
        assert_eq!(deadline.remaining_millis(&absent), 1_000);
        assert_eq!(checks.load(Ordering::SeqCst), 0);
        set(&now, 1_000_000_000);
        assert_eq!(deadline.remaining_millis(&absent), 0);
        assert_eq!(checks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn explicit_tunnel_no_timeout_still_uses_bounded_receive_polls() {
        let deadline =
            WirelessControlDeadline::with_clock(Iap2WirelessControlClient::NO_TIMEOUT_MILLIS, Arc::new(|| 0));
        assert_eq!(deadline.require_remaining(&|| false).unwrap(), 300_000);
        assert_eq!(deadline.remaining_millis(&|| false), 300_000);
    }
}
