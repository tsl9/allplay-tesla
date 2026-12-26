// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/StreamReceiveStats.kt).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use cars_core::Diag;
use cars_core::time::NanoClock;

const LONG_READ_NS: i64 = 250_000_000;
const WINDOW_NS: i64 = 5_000_000_000;

pub struct StreamReceiveStats {
    label: String,
    report: Diag,
    now_ns: NanoClock,
    window_start: u64,
    read_start: u64,
    processing_start: u64,
    packets: u64,
    bytes: u64,
    max_read_ns: i64,
    reads_over250ms: u64,
    seq_gap_after_read_over250ms: u64,
    seq_missing_after_read_over250ms: u64,
    last_received_ns: u64,
    max_inter_arrival_ns: i64,
    max_process_ns: i64,
    last_timestamp: Option<u32>,
    next_sequence: Option<u16>,
    forward_gap_packets: u64,
    sequence_gap_events: u64,
    max_sequence_gap: u16,
    last_sequence_gap: String,
    last_sequence_gap_at_ms: i64,
    late_or_duplicate: u64,
    decrypt_samples: u64,
    decrypt_bytes: u64,
    decrypt_sum_ns: u64,
    max_decrypt_ns: u64,
}

impl StreamReceiveStats {
    pub fn new(label: impl Into<String>, report: Diag) -> Self {
        Self::with_clock(label, report, cars_core::time::system_nano_clock())
    }

    pub fn with_clock(label: impl Into<String>, report: Diag, now_ns: NanoClock) -> Self {
        let window_start = now_ns();
        Self {
            label: label.into(),
            report,
            now_ns,
            window_start,
            read_start: window_start,
            processing_start: window_start,
            packets: 0,
            bytes: 0,
            max_read_ns: 0,
            reads_over250ms: 0,
            seq_gap_after_read_over250ms: 0,
            seq_missing_after_read_over250ms: 0,
            last_received_ns: 0,
            max_inter_arrival_ns: 0,
            max_process_ns: 0,
            last_timestamp: None,
            next_sequence: None,
            forward_gap_packets: 0,
            sequence_gap_events: 0,
            max_sequence_gap: 0,
            last_sequence_gap: "none".into(),
            last_sequence_gap_at_ms: -1,
            late_or_duplicate: 0,
            decrypt_samples: 0,
            decrypt_bytes: 0,
            decrypt_sum_ns: 0,
            max_decrypt_ns: 0,
        }
    }

    pub fn reading(&mut self) {
        self.read_start = (self.now_ns)();
    }

    pub fn received(&mut self, size: usize, sequence: Option<u16>, timestamp: Option<u32>) {
        self.processing_start = (self.now_ns)();
        let read_ns = signed_elapsed(self.processing_start, self.read_start);
        self.max_read_ns = self.max_read_ns.max(read_ns);
        if read_ns >= LONG_READ_NS {
            self.reads_over250ms += 1;
        }
        if self.last_received_ns != 0 {
            self.max_inter_arrival_ns = self
                .max_inter_arrival_ns
                .max(signed_elapsed(self.processing_start, self.last_received_ns));
        }
        self.last_received_ns = self.processing_start;
        self.packets += 1;
        self.bytes += size as u64;
        if let Some(sequence) = sequence {
            let expected = self.next_sequence;
            let delta = expected.map_or(0, |expected| sequence.wrapping_sub(expected));
            if delta < 0x8000 {
                self.forward_gap_packets += u64::from(delta);
                if delta > 0 {
                    self.sequence_gap_events += 1;
                    if read_ns >= LONG_READ_NS {
                        self.seq_gap_after_read_over250ms += 1;
                        self.seq_missing_after_read_over250ms += u64::from(delta);
                    }
                    self.max_sequence_gap = self.max_sequence_gap.max(delta);
                    let expected_text = expected.map_or_else(|| "null".to_string(), |value| value.to_string());
                    let previous_timestamp = self
                        .last_timestamp
                        .map_or_else(|| "unknown".to_string(), |value| value.to_string());
                    let received_timestamp = timestamp.map_or_else(|| "unknown".to_string(), |value| value.to_string());
                    self.last_sequence_gap = format!(
                        "expected={expected_text} received={sequence} missing={delta} previousRtpTs={previous_timestamp} receivedRtpTs={received_timestamp}"
                    );
                    self.last_sequence_gap_at_ms = signed_elapsed(self.processing_start, self.window_start) / 1_000_000;
                }
                self.next_sequence = Some(sequence.wrapping_add(1));
            } else {
                self.late_or_duplicate += 1;
            }
        }
        if timestamp.is_some() {
            self.last_timestamp = timestamp;
        }
    }

    pub fn decrypted(&mut self, duration_ns: u64, size: usize) {
        self.decrypt_samples += 1;
        self.decrypt_bytes += size as u64;
        self.decrypt_sum_ns = self.decrypt_sum_ns.saturating_add(duration_ns);
        self.max_decrypt_ns = self.max_decrypt_ns.max(duration_ns);
    }

    pub fn processed(&mut self) {
        self.max_process_ns = self
            .max_process_ns
            .max(signed_elapsed((self.now_ns)(), self.processing_start));
        self.flush(false);
    }

    pub fn flush(&mut self, ended: bool) {
        let now = (self.now_ns)();
        if !ended && signed_elapsed(now, self.window_start) < WINDOW_NS {
            return;
        }
        let window_ms = signed_elapsed(now, self.window_start).max(0) / 1_000_000;
        let message = format!(
            "Receive: {} packets={} bytes={} readMaxMs={} processMaxUs={} seqForwardGaps={} lateOrDuplicate={} interArrivalMaxMs={} seqGapEvents={} seqGapMax={} seqGapLast=[{}] seqGapAtMs={} ended={} windowMs={} readsOver250Ms={} seqGapAfterReadOver250Ms={} seqMissingAfterReadOver250Ms={}{}",
            self.label,
            self.packets,
            self.bytes,
            self.max_read_ns / 1_000_000,
            self.max_process_ns / 1_000,
            self.forward_gap_packets,
            self.late_or_duplicate,
            self.max_inter_arrival_ns / 1_000_000,
            self.sequence_gap_events,
            self.max_sequence_gap,
            self.last_sequence_gap,
            self.last_sequence_gap_at_ms,
            ended,
            window_ms,
            self.reads_over250ms,
            self.seq_gap_after_read_over250ms,
            self.seq_missing_after_read_over250ms,
            self.decrypt_summary(),
        );
        let report = Arc::clone(&self.report);
        let _ = catch_unwind(AssertUnwindSafe(|| report(&message)));
        self.window_start = now;
        self.decrypt_samples = 0;
        self.decrypt_bytes = 0;
        self.decrypt_sum_ns = 0;
        self.max_decrypt_ns = 0;
        self.packets = 0;
        self.bytes = 0;
        self.max_read_ns = 0;
        self.reads_over250ms = 0;
        self.seq_gap_after_read_over250ms = 0;
        self.seq_missing_after_read_over250ms = 0;
        self.max_inter_arrival_ns = 0;
        self.max_process_ns = 0;
        self.forward_gap_packets = 0;
        self.sequence_gap_events = 0;
        self.max_sequence_gap = 0;
        self.last_sequence_gap = "none".into();
        self.last_sequence_gap_at_ms = -1;
        self.late_or_duplicate = 0;
    }

    fn decrypt_summary(&self) -> String {
        if self.decrypt_samples == 0 {
            return String::new();
        }
        let mb_per_second = self
            .decrypt_bytes
            .wrapping_mul(1_000)
            .checked_div(self.decrypt_sum_ns)
            .unwrap_or(0);
        format!(
            " decryptAvgUs={} decryptMaxUs={} decryptMBps={mb_per_second}",
            self.decrypt_sum_ns / self.decrypt_samples / 1_000,
            self.max_decrypt_ns / 1_000,
        )
    }
}

fn signed_elapsed(end: u64, start: u64) -> i64 {
    end.wrapping_sub(start) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    #[test]
    fn links_sequence_gaps_to_the_same_long_read_and_resets_only_window_counters() {
        let (clock, output, mut stats) = harness("audio", 1);
        fn packet(stats: &mut StreamReceiveStats, clock: &Arc<Mutex<u64>>, sequence: u16, read_ms: u64) {
            stats.reading();
            advance(clock, read_ms * 1_000_000);
            stats.received(100, Some(sequence), None);
            stats.processed();
        }
        packet(&mut stats, &clock, 1, 10);
        packet(&mut stats, &clock, 4, 300);
        packet(&mut stats, &clock, 7, 10);
        packet(&mut stats, &clock, 8, 400);
        stats.flush(true);
        assert_eq!(output.lock().len(), 1);
        assert!(
            output.lock()[0]
                .contains("windowMs=720 readsOver250Ms=2 seqGapAfterReadOver250Ms=1 seqMissingAfterReadOver250Ms=2")
        );
        packet(&mut stats, &clock, 9, 10);
        stats.flush(true);
        assert!(
            output
                .lock()
                .last()
                .unwrap()
                .contains("windowMs=10 readsOver250Ms=0 seqGapAfterReadOver250Ms=0 seqMissingAfterReadOver250Ms=0")
        );
        assert!(output.lock().last().unwrap().contains("seqForwardGaps=0"));
    }

    #[test]
    fn separates_socket_wait_from_local_processing_and_tracks_sequence_wrap() {
        let (clock, output, mut stats) = harness("audio", 0);
        let mut packet = |sequence: u16| {
            stats.reading();
            advance(&clock, 400_000_000);
            stats.received(100, Some(sequence), None);
            advance(&clock, 200_000);
            stats.processed();
        };
        packet(65535);
        packet(0);
        packet(3);
        packet(2);
        packet(4);
        stats.flush(true);
        assert_eq!(output.lock().len(), 1);
        assert!(output.lock()[0].contains("readMaxMs=400 processMaxUs=200 seqForwardGaps=2 lateOrDuplicate=1"));
        assert!(output.lock()[0].contains("packets=5 bytes=500"));
    }

    #[test]
    fn report_resets_window_but_retains_sequence_continuity() {
        let (clock, output, mut stats) = harness("audio", 0);
        stats.reading();
        set(&clock, 5_000_000_000);
        stats.received(10, Some(1), None);
        stats.processed();
        stats.reading();
        stats.received(20, Some(3), None);
        stats.processed();
        stats.flush(true);
        assert_eq!(output.lock().len(), 2);
        assert!(output.lock().last().unwrap().contains("packets=1 bytes=20 readMaxMs=0"));
        assert!(output.lock().last().unwrap().contains("seqForwardGaps=1"));
    }

    #[test]
    fn decrypt_timing_is_reported_only_when_recorded_and_then_reset() {
        let (clock, output, mut stats) = harness("video", 0);
        stats.received(1_000, None, None);
        stats.decrypted(2_000_000, 500_000);
        stats.decrypted(500_000, 250_000);
        stats.processed();
        set(&clock, 5_000_000_000);
        stats.flush(false);
        assert!(
            output
                .lock()
                .last()
                .unwrap()
                .ends_with(" decryptAvgUs=1250 decryptMaxUs=2000 decryptMBps=300")
        );
        set(&clock, 10_000_000_000);
        stats.flush(false);
        assert!(!output.lock().last().unwrap().contains("decrypt"));
    }

    fn harness(label: &str, initial: u64) -> (Arc<Mutex<u64>>, Arc<Mutex<Vec<String>>>, StreamReceiveStats) {
        let clock_state = Arc::new(Mutex::new(initial));
        let clock_capture = Arc::clone(&clock_state);
        let clock: NanoClock = Arc::new(move || *clock_capture.lock());
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_capture = Arc::clone(&output);
        let report: Diag = Arc::new(move |message| output_capture.lock().push(message.to_owned()));
        let stats = StreamReceiveStats::with_clock(label, report, clock);
        (clock_state, output, stats)
    }

    fn advance(clock: &Arc<Mutex<u64>>, nanos: u64) {
        *clock.lock() += nanos;
    }

    fn set(clock: &Arc<Mutex<u64>>, nanos: u64) {
        *clock.lock() = nanos;
    }
}
