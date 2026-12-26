// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

pub type NanoClock = Arc<dyn Fn() -> u64 + Send + Sync>;

const ORIGIN_OFFSET_NANOS: u64 = 1_000_000_000;

/// Monotonic nanoseconds with an arbitrary origin, like System.nanoTime. Never 0.
pub fn nano_time() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let elapsed = ORIGIN.get_or_init(Instant::now).elapsed().as_nanos();
    u64::try_from(elapsed).unwrap_or(u64::MAX - ORIGIN_OFFSET_NANOS) + ORIGIN_OFFSET_NANOS
}

pub fn system_nano_clock() -> NanoClock {
    Arc::new(nano_time)
}

pub fn deadline_after_millis(timeout_millis: u64) -> u64 {
    nano_time().saturating_add(timeout_millis.saturating_mul(1_000_000))
}

pub fn remaining_millis(deadline_nanos: u64) -> u64 {
    deadline_nanos.saturating_sub(nano_time()).div_ceil(1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nano_time_is_monotonic_and_nonzero() {
        let first = nano_time();
        let second = nano_time();
        assert!(first > 0);
        assert!(second >= first);
    }

    #[test]
    fn deadlines_saturate() {
        assert_eq!(deadline_after_millis(u64::MAX), u64::MAX);
        assert_eq!(remaining_millis(0), 0);
        assert!(remaining_millis(deadline_after_millis(10_000)) > 9_000);
    }
}
