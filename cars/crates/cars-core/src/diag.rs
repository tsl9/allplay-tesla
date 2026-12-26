// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::Arc;

pub type Diag = Arc<dyn Fn(&str) + Send + Sync>;

/// Marks a line for the trace level, as DiPlay's trace() does.
pub const TRACE_MARK: &str = "TRACE ";
/// Marks a line for the debug level: per-packet and per-frame detail that would flood the default log.
pub const DEBUG_MARK: &str = "DEBUG ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagLevel {
    Info,
    Debug,
    Trace,
}

pub fn no_diag() -> Diag {
    Arc::new(|_| {})
}

/// A line's level and its text without the mark; an unmarked line is info.
pub fn diag_level(line: &str) -> (DiagLevel, &str) {
    if let Some(text) = line.strip_prefix(TRACE_MARK) {
        (DiagLevel::Trace, text)
    } else if let Some(text) = line.strip_prefix(DEBUG_MARK) {
        (DiagLevel::Debug, text)
    } else {
        (DiagLevel::Info, line)
    }
}

pub fn at_debug(diag: Diag) -> Diag {
    Arc::new(move |line: &str| diag(&format!("{DEBUG_MARK}{line}")))
}

pub fn at_trace(diag: Diag) -> Diag {
    Arc::new(move |line: &str| diag(&format!("{TRACE_MARK}{line}")))
}

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;

    #[test]
    fn marked_lines_come_back_at_their_level() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let diag: Diag = Arc::new(move |line: &str| sink.lock().push(line.to_owned()));
        at_debug(diag.clone())("wired link RX bytes=9");
        at_trace(diag.clone())("IAP2 RX [wired] 0x5001");
        diag("bring-up done");
        let lines = lines.lock();
        assert_eq!(diag_level(&lines[0]), (DiagLevel::Debug, "wired link RX bytes=9"));
        assert_eq!(diag_level(&lines[1]), (DiagLevel::Trace, "IAP2 RX [wired] 0x5001"));
        assert_eq!(diag_level(&lines[2]), (DiagLevel::Info, "bring-up done"));
    }
}
