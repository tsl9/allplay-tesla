// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/FeedbackPositionMonitor.kt).

use parking_lot::Mutex;

pub struct FeedbackPositionMonitor {
    sample_rate: i32,
    repeat_ns: u64,
    state: Mutex<State>,
}

struct State {
    received: Option<u64>,
    baseline_logged: bool,
    last_overrun_ns: Option<u64>,
}

impl FeedbackPositionMonitor {
    pub const OVERRUN_SECONDS: f64 = 0.1;

    pub fn new(sample_rate: i32) -> Self {
        Self::with_repeat_ns(sample_rate, 10_000_000_000)
    }

    pub fn with_repeat_ns(sample_rate: i32, repeat_ns: u64) -> Self {
        assert!(sample_rate > 0, "sample rate must be positive");
        Self {
            sample_rate,
            repeat_ns,
            state: Mutex::new(State {
                received: None,
                baseline_logged: false,
                last_overrun_ns: None,
            }),
        }
    }

    pub fn observe_rtp(&self, sample: u32) {
        let mut state = self.state.lock();
        let unsigned = u64::from(sample);
        if state
            .received
            .is_none_or(|current| Self::samples_ahead(unsigned, current) > 0)
        {
            state.received = Some(unsigned);
        }
    }

    pub fn on_feedback(&self, kind: i32, connection_id: Option<u64>, reported: u64, now_ns: u64) -> Option<String> {
        let mut state = self.state.lock();
        let received = state.received?;
        let ahead = Self::samples_ahead(reported, received);
        let overrun = (ahead as f64) > Self::OVERRUN_SECONDS * f64::from(self.sample_rate);
        let first = !state.baseline_logged;
        if !first && !overrun {
            return None;
        }
        if !first
            && state
                .last_overrun_ns
                .is_some_and(|last| signed_elapsed(now_ns, last) < self.repeat_ns as i64)
        {
            return None;
        }
        state.baseline_logged = true;
        if overrun {
            state.last_overrun_ns = Some(now_ns);
        }
        let ahead_ms = ahead * 1_000 / i64::from(self.sample_rate);
        Some(format!(
            "Audio: feedback type={} id={} reported={reported} received={received} aheadMs={ahead_ms}{}",
            kind,
            connection_id.unwrap_or(0),
            if overrun { " overrun=true" } else { "" },
        ))
    }

    pub fn samples_ahead(sample: u64, base: u64) -> i64 {
        i64::from((sample.wrapping_sub(base) & 0xffff_ffff) as u32 as i32)
    }
}

fn signed_elapsed(end: u64, start: u64) -> i64 {
    end.wrapping_sub(start) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_the_first_answer_then_only_overruns() {
        let monitor = FeedbackPositionMonitor::with_repeat_ns(48_000, 10_000);
        assert!(monitor.on_feedback(102, Some(7), 1_000, 0).is_none());
        monitor.observe_rtp(48_000);
        assert_eq!(
            monitor.on_feedback(102, Some(7), 24_000, 0),
            Some("Audio: feedback type=102 id=7 reported=24000 received=48000 aheadMs=-500".into())
        );
        assert!(monitor.on_feedback(102, Some(7), 48_960, 1).is_none());
        assert_eq!(
            monitor.on_feedback(102, Some(7), 72_000, 2),
            Some("Audio: feedback type=102 id=7 reported=72000 received=48000 aheadMs=500 overrun=true".into())
        );
        assert!(monitor.on_feedback(102, Some(7), 96_000, 9_000).is_none());
        assert_eq!(
            monitor.on_feedback(102, Some(7), 120_000, 10_002),
            Some("Audio: feedback type=102 id=7 reported=120000 received=48000 aheadMs=1500 overrun=true".into())
        );
    }

    #[test]
    fn keeps_the_newest_sample_across_reordering_and_the_timestamp_wrap() {
        let monitor = FeedbackPositionMonitor::with_repeat_ns(48_000, 10_000);
        monitor.observe_rtp((-960i32) as u32);
        monitor.observe_rtp((-1_920i32) as u32);
        monitor.observe_rtp(960);
        assert_eq!(
            monitor.on_feedback(100, None, 0, 0),
            Some("Audio: feedback type=100 id=0 reported=0 received=960 aheadMs=-20".into())
        );
        assert_eq!(
            FeedbackPositionMonitor::samples_ahead(24_000, 0xffff_ffffu64 - 23_999),
            48_000
        );
    }
}
