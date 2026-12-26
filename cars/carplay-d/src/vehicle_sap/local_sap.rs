//! Read-only observation of the local ConnMan AP (no TCU VLAN on this board).
use std::path::Path;

pub(super) fn channel(freq: u32) -> Option<u8> {
    match freq {
        2412..=2472 if (freq - 2407) % 5 == 0 => Some(((freq - 2407) / 5) as u8),
        2484 => Some(14),
        5160..=5885 if (freq - 5000) % 5 == 0 => Some(((freq - 5000) / 5) as u8),
        _ => None,
    }
}

fn ifname(s: &str) -> bool {
    !s.is_empty() && s.len() < 16 && s != "." && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

// iw escapes unprintable bytes (including UTF-8) and backslashes as \xNN.
fn matches_ssid(mut encoded: &str, ssid: &str) -> bool {
    for byte in ssid.bytes() {
        if let Some(rest) = encoded.strip_prefix("\\x") {
            if rest.get(..2).and_then(|p| u8::from_str_radix(p, 16).ok()) != Some(byte) { return false; }
            encoded = &rest[2..];
        } else if let Some(rest) = encoded.strip_prefix(char::from(byte)) {
            encoded = rest;
        } else { return false; }
    }
    encoded.is_empty()
}

#[derive(Debug, PartialEq)]
pub(super) enum State<'a> { Idle, Unknown, Ready(&'a str, u8) }

// Reject managed, P2P, ambiguous, and unrelated interfaces. No SSID or PSK in logs.
pub(super) fn inspect<'a>(dump: &'a str, ssid: &str) -> State<'a> {
    let mut nic = None;
    let mut id = None;
    let mut ch = None;
    let mut ap = false;
    let mut state = State::Idle;
    for line in dump.lines().chain(std::iter::once("phy#end")).map(str::trim_start) {
        if line.starts_with("phy#") || line.starts_with("Interface ") || line == "Unnamed/non-netdev interface" {
            if ap {
                state = match (state, nic, id, ch) {
                    (State::Idle, Some(n), Some(s), Some(c)) if ifname(n) && !ssid.is_empty()
                        && matches_ssid(s, ssid) => State::Ready(n, c),
                    _ => return State::Unknown,
                };
            }
            nic = line.strip_prefix("Interface ");
            id = None;
            ch = None;
            ap = false;
        } else if line == "type AP" {
            ap = true;
        } else if let Some(s) = line.strip_prefix("ssid ") {
            id = Some(s);
        } else if let Some(details) = line.strip_prefix("channel ") {
            let mut parts = details.split_whitespace();
            let number = parts.next().and_then(|s| s.parse::<u8>().ok());
            let freq = parts.next().and_then(|s| s.strip_prefix('(')) .and_then(|s| s.parse::<u32>().ok());
            ch = number.filter(|&n| freq.and_then(channel) == Some(n));
        }
    }
    state
}

// A bridged AP carries its IP on the bridge, not the radio. Do not guess its name.
pub(super) fn endpoint(net: &Path, nic: &str) -> Option<String> {
    let port = net.join(nic);
    if !port.is_dir() { return None; }
    match std::fs::read_link(port.join("master")) {
        Ok(link) => {
            let master = link.file_name()?.to_str()?;
            if !ifname(master) || !net.join(master).join("bridge").is_dir()
                || !net.join(master).join("brif").join(nic).is_dir() { return None; }
            Some(master.to_owned())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(nic.to_owned()),
        _ => None,
    }
}
