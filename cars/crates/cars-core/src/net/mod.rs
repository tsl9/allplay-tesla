// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

mod accept;
mod os;
mod scoped_address;

use std::net::{IpAddr, SocketAddr};

pub use accept::{accept_from, is_internal_air_play_peer};
pub use os::OsNetStack;
pub use scoped_address::ScopedAddress;

pub trait NetStack: Send + Sync {
    fn tcp_listen(&self, addr: SocketAddr) -> std::io::Result<Box<dyn TcpListen>>;
    /// `local` keeps its zone so a link-local source can be bound; a link-local `remote` without a scope id takes
    /// the scope of `local`.
    fn tcp_connect(
        &self,
        local: Option<ScopedAddress>,
        remote: SocketAddr,
        timeout_millis: u64,
    ) -> std::io::Result<Box<dyn TcpConn>>;
    fn udp_bind(&self, addr: SocketAddr) -> std::io::Result<Box<dyn UdpSock>>;
}

pub trait TcpListen: Send + Sync {
    fn local_addr(&self) -> std::io::Result<SocketAddr>;
    /// Ok(None) on timeout. Fails once closed.
    fn accept(&self, timeout_millis: u64) -> std::io::Result<Option<Box<dyn TcpConn>>>;
    fn close(&self);
}

pub trait TcpConn: Send + Sync {
    /// Canonical: an IPv4-mapped IPv6 peer is reported as its IPv4 address.
    fn peer_addr(&self) -> std::io::Result<SocketAddr>;
    fn local_addr(&self) -> std::io::Result<SocketAddr>;
    /// Ok(0) is end of stream. A read timeout surfaces as ErrorKind::TimedOut.
    fn read(&self, buf: &mut [u8]) -> std::io::Result<usize>;
    fn write_all(&self, data: &[u8]) -> std::io::Result<()>;
    /// None or Some(0) blocks without a limit, as a Java soTimeout of 0 does.
    fn set_read_timeout_millis(&self, timeout_millis: Option<u64>) -> std::io::Result<()>;
    fn set_nodelay(&self, on: bool) -> std::io::Result<()>;
    fn set_keepalive(&self, on: bool) -> std::io::Result<()>;
    fn set_linger_zero(&self) -> std::io::Result<()>;
    /// Idempotent; unblocks pending reads and writes on other threads.
    fn shutdown(&self);
}

pub trait UdpSock: Send + Sync {
    fn local_addr(&self) -> std::io::Result<SocketAddr>;
    /// Ok(None) on timeout. Fails once closed.
    fn recv_from(&self, buf: &mut [u8], timeout_millis: u64) -> std::io::Result<Option<(usize, SocketAddr)>>;
    fn send_to(&self, data: &[u8], to: SocketAddr) -> std::io::Result<usize>;
    /// Returns the size the system actually applied.
    fn set_recv_buffer_bytes(&self, bytes: usize) -> std::io::Result<usize>;
    fn close(&self);
}

/// `remote` with the zone of `local` when `remote` is link-local IPv6 and names none.
pub fn scoped_remote(local: Option<ScopedAddress>, remote: SocketAddr) -> SocketAddr {
    match (remote, local) {
        (SocketAddr::V6(mut v6), Some(local)) if v6.scope_id() == 0 && v6.ip().is_unicast_link_local() => {
            v6.set_scope_id(local.scope_id());
            SocketAddr::V6(v6)
        }
        _ => remote,
    }
}

/// The address with any IPv4-mapped IPv6 form reduced to IPv4; an IPv6 scope id is kept.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddrV6;

    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn an_unscoped_link_local_remote_takes_the_zone_of_the_local_address() {
        let local = Some(ScopedAddress::new(ip("fe80::1"), 7));
        let remote: SocketAddr = "[fe80::2]:7000".parse().unwrap();

        assert_eq!(
            scoped_remote(local, remote),
            SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 7000, 0, 7))
        );
    }

    #[test]
    fn a_scoped_global_or_ipv4_remote_is_left_as_it_is() {
        let local = Some(ScopedAddress::new(ip("fe80::1"), 7));
        let scoped = SocketAddr::V6(SocketAddrV6::new("fe80::2".parse().unwrap(), 7000, 0, 3));
        let global: SocketAddr = "[2001:db8::2]:7000".parse().unwrap();
        let v4: SocketAddr = "192.0.2.2:7000".parse().unwrap();

        assert_eq!(scoped_remote(local, scoped), scoped);
        assert_eq!(scoped_remote(local, global), global);
        assert_eq!(scoped_remote(local, v4), v4);
        assert_eq!(
            scoped_remote(None, "[fe80::2]:7000".parse().unwrap()),
            "[fe80::2]:7000".parse().unwrap()
        );
    }
}
