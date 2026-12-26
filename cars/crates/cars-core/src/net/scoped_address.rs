// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/WirelessHostAddress.kt).

use std::net::{IpAddr, SocketAddr, SocketAddrV6};

/// An address with the interface scope Java carries inside `Inet6Address`; the scope id is 0 when unscoped
/// and always 0 for IPv4, so equal IPv4 addresses never differ by scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScopedAddress {
    address: IpAddr,
    scope_id: u32,
}

impl ScopedAddress {
    pub fn new(address: IpAddr, scope_id: u32) -> Self {
        let scope_id = if address.is_ipv4() { 0 } else { scope_id };
        Self { address, scope_id }
    }

    pub fn unscoped(address: IpAddr) -> Self {
        Self::new(address, 0)
    }

    pub fn address(&self) -> IpAddr {
        self.address
    }

    pub fn scope_id(&self) -> u32 {
        self.scope_id
    }

    pub fn socket_addr(&self, port: u16) -> SocketAddr {
        match self.address {
            IpAddr::V4(v4) => SocketAddr::new(IpAddr::V4(v4), port),
            IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, self.scope_id)),
        }
    }
}

impl From<IpAddr> for ScopedAddress {
    fn from(address: IpAddr) -> Self {
        Self::unscoped(address)
    }
}

impl std::fmt::Display for ScopedAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.address {
            IpAddr::V6(v6) if self.scope_id > 0 => write!(f, "{v6}%{}", self.scope_id),
            address => write!(f, "{address}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn a_scoped_address_builds_a_scoped_socket_address_and_prints_its_zone() {
        let address = ScopedAddress::new(ip("fe80::1"), 7);
        match address.socket_addr(7000) {
            SocketAddr::V6(v6) => {
                assert_eq!(v6.scope_id(), 7);
                assert_eq!(v6.port(), 7000);
            }
            SocketAddr::V4(_) => panic!("expected IPv6"),
        }
        assert_eq!(address.to_string(), "fe80::1%7");
        assert_eq!(ScopedAddress::new(ip("192.0.2.1"), 0).to_string(), "192.0.2.1");
    }

    #[test]
    fn ipv4_ignores_the_scope_so_equal_addresses_compare_equal() {
        let first = ScopedAddress::new(ip("192.0.2.1"), 3);
        let second = ScopedAddress::new(ip("192.0.2.1"), 9);
        assert_eq!(first, second);
        assert_eq!(first, ScopedAddress::unscoped(ip("192.0.2.1")));
        assert_eq!(first.scope_id(), 0);
        assert_eq!(first.to_string(), "192.0.2.1");
        assert_eq!(first.socket_addr(80), "192.0.2.1:80".parse().unwrap());
    }

    #[test]
    fn ipv6_keeps_its_scope_and_scopes_distinguish_addresses() {
        assert_ne!(
            ScopedAddress::new(ip("fe80::1"), 3),
            ScopedAddress::new(ip("fe80::1"), 9)
        );
        assert_eq!(ScopedAddress::new(ip("2001:db8::1"), 0).scope_id(), 0);
    }
}
