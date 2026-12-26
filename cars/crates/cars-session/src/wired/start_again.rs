// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/orchestration/WiredStartAgain.kt).

use cars_iap2::StartAgain;

const NANOS_PER_MILLI: u64 = 1_000_000;

/// Whether `carplay-start-session` goes out again on USB.
///
/// The iPhone tries the AirPlay listener right after the request, for about 7 s, and does not try again
/// on its own. While it still holds the CarPlay session of a bring-up that ended without closing it, it
/// keeps the NCM link NAKed 15 to 26 s after the request: every SYN-ACK is dropped and the attempt fails
/// at [`super::start_watchdog::WiredStartWatchdog::TIMEOUT_MILLIS`]. Once the link opens, a second request
/// makes it connect at once. A link that was open before the request let the iPhone's own attempt
/// through, so the request is not repeated there.
pub struct WiredStartAgain;

impl WiredStartAgain {
    /// How long the iPhone may stay silent on the opened link before the request is repeated.
    pub const QUIET_MILLIS: u64 = 2_000;

    pub fn decide(
        now_nanos: u64,
        start_sent_at_nanos: u64,
        link_opened_at_nanos: Option<u64>,
        session_active: bool,
        connection_attempt_since_link_opened: bool,
    ) -> StartAgain {
        if session_active || connection_attempt_since_link_opened {
            return StartAgain::Done;
        }
        let Some(link_opened_at_nanos) = link_opened_at_nanos else {
            return StartAgain::Wait;
        };
        if link_opened_at_nanos < start_sent_at_nanos {
            return StartAgain::Done;
        }
        if now_nanos.saturating_sub(link_opened_at_nanos) < Self::QUIET_MILLIS * NANOS_PER_MILLI {
            return StartAgain::Wait;
        }
        StartAgain::Send
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    fn decide(now: u64, opened: Option<u64>, active: bool, tried: bool, sent: u64) -> StartAgain {
        WiredStartAgain::decide(now, sent, opened, active, tried)
    }

    #[test]
    fn nothing_happens_while_the_iphone_keeps_the_link_closed() {
        assert_eq!(decide(40 * SECOND, None, false, false, 0), StartAgain::Wait);
    }

    #[test]
    fn an_iphone_that_stays_silent_on_the_opened_link_is_asked_again() {
        assert_eq!(
            decide(21 * SECOND, Some(20 * SECOND), false, false, 0),
            StartAgain::Wait
        );
        assert_eq!(
            decide(22 * SECOND, Some(20 * SECOND), false, false, 0),
            StartAgain::Send
        );
    }

    #[test]
    fn an_iphone_that_connects_after_the_link_opens_is_left_alone() {
        assert_eq!(decide(22 * SECOND, Some(20 * SECOND), false, true, 0), StartAgain::Done);
    }

    #[test]
    fn a_link_open_before_the_request_is_not_asked_again() {
        assert_eq!(
            decide(10 * SECOND, Some(3 * SECOND), false, false, 5 * SECOND),
            StartAgain::Done
        );
    }

    #[test]
    fn an_active_session_ends_the_question() {
        assert_eq!(decide(22 * SECOND, Some(20 * SECOND), true, false, 0), StartAgain::Done);
        assert_eq!(decide(5 * SECOND, None, true, false, 0), StartAgain::Done);
    }
}
