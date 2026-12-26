// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/WirelessHostAddress.kt).

use std::net::IpAddr;

pub use cars_core::net::ScopedAddress;

use super::address_policy::{HotspotAddressPolicy, is_link_local};

fn scoped_link_local(addresses: &[IpAddr], interface_index: u32) -> Option<ScopedAddress> {
    if interface_index == 0 {
        return None;
    }
    addresses
        .iter()
        .find(|address| address.is_ipv6() && is_link_local(address))
        .map(|address| ScopedAddress::new(*address, interface_index))
}

pub fn wireless_host_address(addresses: &[IpAddr], interface_index: u32) -> Option<ScopedAddress> {
    let selected = HotspotAddressPolicy::select(addresses)?;
    if selected.is_ipv6() && interface_index > 0 {
        return Some(ScopedAddress::new(selected, interface_index));
    }
    Some(ScopedAddress::unscoped(selected))
}

/// Station LAN discovery must cover IPv4 multicast as well as scoped link-local IPv6.
pub fn existing_wifi_host_addresses(addresses: &[IpAddr], interface_index: u32) -> Vec<ScopedAddress> {
    let ipv4 = addresses.iter().find(|address| {
        address.is_ipv4()
            && !address.is_loopback()
            && !is_link_local(address)
            && !address.is_unspecified()
            && !address.is_multicast()
    });
    let ipv6 = scoped_link_local(addresses, interface_index);
    ipv4.map(|address| ScopedAddress::unscoped(*address))
        .into_iter()
        .chain(ipv6)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    fn scoped(value: &str, scope_id: u32) -> ScopedAddress {
        ScopedAddress::new(ip(value), scope_id)
    }

    #[test]
    fn manual_ap_prefers_ipv4_when_the_access_point_has_one() {
        let ipv4 = ip("192.168.43.1");
        assert_eq!(
            wireless_host_address(&[ipv4, ip("fe80::1234")], 7),
            Some(ScopedAddress::unscoped(ipv4))
        );
        assert_eq!(
            wireless_host_address(&[ip("fe80::1234"), ipv4], 7),
            Some(ScopedAddress::unscoped(ipv4))
        );
    }

    #[test]
    fn scoped_link_local_is_used_when_the_access_point_has_no_ipv4() {
        let result = wireless_host_address(&[ip("fe80::1234")], 7).unwrap();
        assert!(is_link_local(&result.address()));
        assert_eq!(result.scope_id(), 7);
    }

    #[test]
    fn replaces_scope_from_another_interface() {
        let result = wireless_host_address(&[ip("fe80::1234")], 8).unwrap();
        assert_eq!(result.scope_id(), 8);
    }

    #[test]
    fn unusable_addresses_are_ignored() {
        let ipv4 = ip("192.168.43.1");
        assert_eq!(
            wireless_host_address(&[ip("::1"), ip("2001:db8::1"), ipv4], 7),
            Some(ScopedAddress::unscoped(ipv4))
        );
        assert_eq!(
            wireless_host_address(&[ip("0.0.0.0"), ip("127.0.0.1"), ip("224.0.0.251")], 7),
            None
        );
        assert_eq!(wireless_host_address(&[ip("::1"), ip("2001:db8::1")], 7), None);
    }

    #[test]
    fn station_discovery_covers_both_families_while_the_endpoint_is_ipv4() {
        let addresses = [ip("fe80::1234"), ip("192.168.128.10"), ip("2001:db8::1")];
        let hosts = existing_wifi_host_addresses(&addresses, 7);
        assert_eq!(hosts.first().unwrap().address(), ip("192.168.128.10"));
        assert_eq!(hosts.last().unwrap().scope_id(), 7);
        assert_eq!(
            wireless_host_address(&addresses, 7),
            Some(ScopedAddress::unscoped(ip("192.168.128.10")))
        );
    }

    #[test]
    fn station_discovery_rejects_unusable_addresses_and_unscoped_ipv6() {
        assert_eq!(
            existing_wifi_host_addresses(
                &[
                    ip("0.0.0.0"),
                    ip("127.0.0.1"),
                    ip("169.254.1.2"),
                    ip("224.0.0.251"),
                    ip("2001:db8::1")
                ],
                7
            ),
            Vec::new()
        );
        assert_eq!(
            existing_wifi_host_addresses(&[ip("fe80::1"), ip("192.0.2.10")], 0),
            vec![ScopedAddress::unscoped(ip("192.0.2.10"))]
        );
        assert_eq!(
            existing_wifi_host_addresses(&[ip("fe80::1")], 7),
            vec![scoped("fe80::1", 7)]
        );
    }
}
