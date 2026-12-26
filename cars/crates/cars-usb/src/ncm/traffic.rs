// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/NcmTrafficCounter.kt).

use std::collections::HashMap;

use cars_core::time::{NanoClock, system_nano_clock};
use parking_lot::Mutex;

const ETHERNET_HEADER: usize = 14;
const ETHER_TYPE_OFFSET: usize = 12;
const ETHER_TYPE_IPV4: u16 = 0x0800;
const ETHER_TYPE_IPV6: u16 = 0x86dd;
const IPV6_HEADER: usize = 40;
const IPV6_NEXT_HEADER_OFFSET: usize = 6;
const IPV4_PROTOCOL_OFFSET: usize = 9;
const PROTOCOL_TCP: u8 = 6;
const TCP_DESTINATION_PORT_OFFSET: usize = 2;
const TCP_FLAGS_OFFSET: usize = 13;
const TCP_SYN: u8 = 0x02;
const TCP_ACK: u8 = 0x10;
const MAX_PORTS: usize = 8;

#[derive(Default)]
struct Counts {
    from_iphone: u64,
    ipv6: u64,
    ipv4: u64,
    to_iphone: u64,
    syns_by_port: Vec<(u16, u32)>,
    last_syn_nanos_by_port: HashMap<u16, u64>,
}

/// Counts the Ethernet frames on the NCM link, so a wired attempt that never gets its AirPlay session can tell an
/// iPhone that never tried (no frames, or no TCP connection attempt) from one whose packets arrive but do not reach
/// the AirPlay listener. Only headers are read, never payloads.
pub struct NcmTrafficCounter {
    nano_time: NanoClock,
    counts: Mutex<Counts>,
}

impl Default for NcmTrafficCounter {
    fn default() -> Self {
        Self::new()
    }
}

impl NcmTrafficCounter {
    pub fn new() -> Self {
        Self::with_clock(system_nano_clock())
    }

    pub fn with_clock(nano_time: NanoClock) -> Self {
        Self {
            nano_time,
            counts: Mutex::new(Counts::default()),
        }
    }

    pub fn received(&self, frame: &[u8]) {
        let mut counts = self.counts.lock();
        counts.from_iphone += 1;
        let Some(ether_type) = u16_at(frame, ETHER_TYPE_OFFSET) else {
            return;
        };
        let tcp = match ether_type {
            ETHER_TYPE_IPV6 => {
                counts.ipv6 += 1;
                (u8_at(frame, ETHERNET_HEADER + IPV6_NEXT_HEADER_OFFSET) == Some(PROTOCOL_TCP))
                    .then_some(ETHERNET_HEADER + IPV6_HEADER)
            }
            ETHER_TYPE_IPV4 => {
                counts.ipv4 += 1;
                let Some(first) = u8_at(frame, ETHERNET_HEADER) else {
                    return;
                };
                let header_length = usize::from(first & 0x0f) * 4;
                (u8_at(frame, ETHERNET_HEADER + IPV4_PROTOCOL_OFFSET) == Some(PROTOCOL_TCP))
                    .then_some(ETHERNET_HEADER + header_length)
            }
            _ => None,
        };
        let Some(tcp) = tcp else {
            return;
        };
        let Some(flags) = u8_at(frame, tcp + TCP_FLAGS_OFFSET) else {
            return;
        };
        if flags & TCP_SYN == 0 || flags & TCP_ACK != 0 {
            return;
        }
        let Some(port) = u16_at(frame, tcp + TCP_DESTINATION_PORT_OFFSET) else {
            return;
        };
        let known = counts.syns_by_port.iter().position(|(known, _)| *known == port);
        if known.is_some() || counts.syns_by_port.len() < MAX_PORTS {
            match known {
                Some(index) => {
                    if let Some(entry) = counts.syns_by_port.get_mut(index) {
                        entry.1 = entry.1.saturating_add(1);
                    }
                }
                None => counts.syns_by_port.push((port, 1)),
            }
            let now = (self.nano_time)();
            counts.last_syn_nanos_by_port.insert(port, now);
        }
    }

    /// Whether the iPhone tried to connect to `port` at or after `since_nanos` (`nano_time` time).
    pub fn connection_attempt_since(&self, port: u16, since_nanos: u64) -> bool {
        self.counts
            .lock()
            .last_syn_nanos_by_port
            .get(&port)
            .is_some_and(|last| last.wrapping_sub(since_nanos) as i64 >= 0)
    }

    pub fn sent(&self) {
        self.counts.lock().to_iphone += 1;
    }

    /// One line for the report; `air_play_port` is the AirPlay listener, whose connection attempts are named apart.
    pub fn summary(&self, air_play_port: Option<u16>) -> String {
        let counts = self.counts.lock();
        let to_air_play = air_play_port
            .and_then(|port| counts.syns_by_port.iter().find(|(known, _)| *known == port))
            .map_or(0, |(_, count)| *count);
        let others = counts
            .syns_by_port
            .iter()
            .filter(|(port, _)| Some(*port) != air_play_port)
            .map(|(port, count)| format!("{port}:{count}"))
            .collect::<Vec<_>>()
            .join(",");
        let others = if others.is_empty() { "none".to_string() } else { others };
        format!(
            "fromIphone={} ipv6={} ipv4={} tcpConnectToAirPlay={} tcpConnectOther={} toIphone={}",
            counts.from_iphone, counts.ipv6, counts.ipv4, to_air_play, others, counts.to_iphone
        )
    }
}

fn u8_at(frame: &[u8], offset: usize) -> Option<u8> {
    frame.get(offset).copied()
}

fn u16_at(frame: &[u8], offset: usize) -> Option<u16> {
    let high = u8_at(frame, offset)?;
    let low = u8_at(frame, offset.checked_add(1)?)?;
    Some((u16::from(high) << 8) | u16::from(low))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn ethernet(ether_type: u16, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8; 12];
        frame.extend_from_slice(&ether_type.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn tcp(destination_port: u16, flags: u8) -> Vec<u8> {
        let mut segment = vec![0u8; 20];
        segment[2..4].copy_from_slice(&destination_port.to_be_bytes());
        segment[13] = flags;
        segment
    }

    fn ipv6(next_header: u8, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0u8; 40];
        packet[6] = next_header;
        packet.extend_from_slice(payload);
        ethernet(0x86dd, &packet)
    }

    fn ipv4(protocol: u8, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0u8; 20];
        packet[0] = 0x45;
        packet[9] = protocol;
        packet.extend_from_slice(payload);
        ethernet(0x0800, &packet)
    }

    #[test]
    fn counts_connection_attempts_to_the_air_play_listener_apart() {
        let counter = NcmTrafficCounter::new();
        counter.received(&ipv6(6, &tcp(7000, 0x02)));
        counter.received(&ipv6(6, &tcp(7000, 0x02)));
        counter.received(&ipv6(6, &tcp(7000, 0x12)));
        counter.received(&ipv6(6, &tcp(7000, 0x10)));
        counter.received(&ipv6(17, &[0u8; 8]));
        counter.received(&ipv4(6, &tcp(5353, 0x02)));
        counter.sent();
        assert_eq!(
            "fromIphone=6 ipv6=5 ipv4=1 tcpConnectToAirPlay=2 tcpConnectOther=5353:1 toIphone=1",
            counter.summary(Some(7000))
        );
    }

    #[test]
    fn remembers_when_the_iphone_last_tried_a_port() {
        let now = Arc::new(AtomicU64::new(100));
        let clock = now.clone();
        let counter = NcmTrafficCounter::with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
        assert!(!counter.connection_attempt_since(7000, 0));
        counter.received(&ipv6(6, &tcp(7000, 0x02)));
        now.store(200, Ordering::SeqCst);
        counter.received(&ipv6(6, &tcp(7000, 0x12)));
        assert!(counter.connection_attempt_since(7000, 100));
        assert!(!counter.connection_attempt_since(7000, 101));
        assert!(!counter.connection_attempt_since(5353, 0));
    }

    #[test]
    fn short_and_foreign_frames_are_counted_but_not_parsed() {
        let counter = NcmTrafficCounter::new();
        counter.received(&[0u8; 5]);
        counter.received(&ethernet(0x0806, &[0u8; 28]));
        counter.received(&ethernet(0x86dd, &[0u8; 10]));
        assert_eq!(
            "fromIphone=3 ipv6=1 ipv4=0 tcpConnectToAirPlay=0 tcpConnectOther=none toIphone=0",
            counter.summary(Some(7000))
        );
    }
}
