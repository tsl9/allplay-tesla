// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayTcpAccepted.kt).

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{TcpConn, TcpListen};

const ACCEPT_POLL_MILLIS: u64 = 100;

pub fn is_internal_air_play_peer(peer: IpAddr, local: IpAddr) -> bool {
    let peer = peer.to_canonical();
    if peer.is_loopback() || peer == local.to_canonical() {
        return true;
    }
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => interfaces.iter().any(|interface| interface.ip().to_canonical() == peer),
        Err(_) => true,
    }
}

/// Port of ServerSocket.acceptFrom: accepts until a connection from `expected`, the control-session peer,
/// arrives or `closed` is set; other connections are closed unread. Addresses compare without scope.
pub fn accept_from(
    listener: &dyn TcpListen,
    expected: IpAddr,
    closed: &AtomicBool,
    on_rejected: &dyn Fn(Option<IpAddr>),
) -> std::io::Result<Box<dyn TcpConn>> {
    let expected = expected.to_canonical();
    loop {
        if closed.load(Ordering::Acquire) {
            return Err(std::io::Error::new(std::io::ErrorKind::NotConnected, "listener closed"));
        }
        let Some(conn) = listener.accept(ACCEPT_POLL_MILLIS)? else {
            continue;
        };
        let peer = conn.peer_addr().ok().map(|addr| addr.ip().to_canonical());
        if peer == Some(expected) {
            return Ok(conn);
        }
        on_rejected(peer);
        conn.shutdown();
    }
}
