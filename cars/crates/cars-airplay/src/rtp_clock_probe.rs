// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/RtpClockProbe.kt).

use parking_lot::Mutex;

pub struct RtpClockProbe {
    window_ns: u64,
    state: Mutex<State>,
}

struct State {
    first_sample: u32,
    first_ns: u64,
    started: bool,
    done: bool,
}

impl RtpClockProbe {
    pub fn new() -> Self {
        Self::with_window_ns(2_000_000_000)
    }

    pub fn with_window_ns(window_ns: u64) -> Self {
        Self {
            window_ns,
            state: Mutex::new(State {
                first_sample: 0,
                first_ns: 0,
                started: false,
                done: false,
            }),
        }
    }

    pub fn observe(&self, sample: u32, now_ns: u64) -> Option<i32> {
        let mut state = self.state.lock();
        if state.done {
            return None;
        }
        if !state.started {
            state.started = true;
            state.first_sample = sample;
            state.first_ns = now_ns;
            return None;
        }
        let elapsed_ns = signed_elapsed(now_ns, state.first_ns);
        if elapsed_ns < self.window_ns as i64 {
            return None;
        }
        state.done = true;
        let ticks = sample.wrapping_sub(state.first_sample);
        Some((f64::from(ticks) * 1_000_000_000.0 / elapsed_ns as f64).round() as i64 as i32)
    }
}

impl Default for RtpClockProbe {
    fn default() -> Self {
        Self::new()
    }
}

fn signed_elapsed(end: u64, start: u64) -> i64 {
    end.wrapping_sub(start) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_the_clock_once_after_the_window() {
        let probe = RtpClockProbe::with_window_ns(1_000_000_000);
        assert_eq!(probe.observe(1_000, 0), None);
        assert_eq!(probe.observe(1_000 + 8_000, 500_000_000), None);
        assert_eq!(probe.observe(1_000 + 16_000, 1_000_000_000), Some(16_000));
        assert_eq!(probe.observe(1_000 + 32_000, 2_000_000_000), None);
    }

    #[test]
    fn counts_across_the_unsigned_timestamp_wrap() {
        let probe = RtpClockProbe::with_window_ns(1_000_000_000);
        probe.observe((-24_000i32) as u32, 0);
        assert_eq!(probe.observe(24_000, 1_000_000_000), Some(48_000));
    }
}
