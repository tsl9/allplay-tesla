// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Iap2RxLog.kt).

use std::collections::HashMap;

const PERIODIC: [u16; 2] = [0x5001, 0x5201];

/// The report line for each received iAP2 message. Now-playing (0x5001) and route-guidance (0x5201)
/// updates repeat every second or so, so they are logged the first `first` times, then once every
/// `every` with a count, to keep reports under size limits.
pub struct Iap2RxLog {
    first: u32,
    every: u32,
    counts: HashMap<u16, u32>,
}

impl Iap2RxLog {
    pub fn new(first: u32, every: u32) -> Self {
        Self {
            first,
            every,
            counts: HashMap::new(),
        }
    }

    pub fn line(&mut self, message_id: u16) -> Option<String> {
        let id = format!("0x{message_id:04x}");
        if !PERIODIC.contains(&message_id) {
            return Some(format!("iap2 rx={id}"));
        }
        let count = self.counts.get(&message_id).copied().unwrap_or(0).saturating_add(1);
        self.counts.insert(message_id, count);
        if count <= self.first {
            Some(format!("iap2 rx={id}"))
        } else if count.is_multiple_of(self.every) {
            Some(format!("iap2 rx={id} count={count}"))
        } else {
            None
        }
    }
}

impl Default for Iap2RxLog {
    fn default() -> Self {
        Self::new(5, 100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periodic_updates_are_thinned_and_other_messages_kept() {
        let mut log = Iap2RxLog::new(2, 5);
        let now_playing: Vec<Option<String>> = (1..=10).map(|_| log.line(0x5001)).collect();
        let expected: Vec<Option<String>> = [
            Some("iap2 rx=0x5001"),
            Some("iap2 rx=0x5001"),
            None,
            None,
            Some("iap2 rx=0x5001 count=5"),
            None,
            None,
            None,
            None,
            Some("iap2 rx=0x5001 count=10"),
        ]
        .into_iter()
        .map(|line| line.map(str::to_string))
        .collect();
        assert_eq!(now_playing, expected);
        let other: Vec<Option<String>> = (1..=10).map(|_| log.line(0x4158)).collect();
        assert_eq!(other, vec![Some("iap2 rx=0x4158".to_string()); 10]);
        assert_eq!(log.line(0x5201), Some("iap2 rx=0x5201".to_string()));
    }

    #[test]
    fn defaults_log_the_first_five_then_every_hundredth() {
        let mut log = Iap2RxLog::default();
        let lines: Vec<Option<String>> = (1..=100).map(|_| log.line(0x5201)).collect();
        assert_eq!(lines.iter().filter(|line| line.is_some()).count(), 6);
        assert_eq!(lines[99].as_deref(), Some("iap2 rx=0x5201 count=100"));
    }
}
