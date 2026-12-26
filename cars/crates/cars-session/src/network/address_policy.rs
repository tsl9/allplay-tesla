// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/HotspotAddressPolicy.kt).

use std::net::IpAddr;

pub struct HotspotAddressPolicy;

pub fn is_link_local(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

impl HotspotAddressPolicy {
    pub const FAMILY_IPV4: &'static str = "IPv4";
    pub const FAMILY_IPV6: &'static str = "IPv6";

    pub fn parse_family(raw: Option<&str>) -> Option<&'static str> {
        match raw {
            Some(Self::FAMILY_IPV4) => Some(Self::FAMILY_IPV4),
            Some(Self::FAMILY_IPV6) => Some(Self::FAMILY_IPV6),
            _ => None,
        }
    }

    pub fn flip_family(family: &str) -> &'static str {
        if family == Self::FAMILY_IPV6 {
            Self::FAMILY_IPV4
        } else {
            Self::FAMILY_IPV6
        }
    }

    pub fn select(addresses: &[IpAddr]) -> Option<IpAddr> {
        let mut link_local = None;
        for address in addresses {
            if address.is_ipv4() && usable(address) {
                return Some(*address);
            }
            if address.is_ipv6() && is_link_local(address) && link_local.is_none() {
                link_local = Some(*address);
            }
        }
        link_local
    }

    pub fn select_preferred(addresses: &[IpAddr], preferred_family: Option<&str>) -> Option<IpAddr> {
        if preferred_family != Some(Self::FAMILY_IPV6) {
            return Self::select(addresses);
        }
        addresses
            .iter()
            .find(|address| address.is_ipv6() && is_link_local(address))
            .copied()
            .or_else(|| Self::select(addresses))
    }

    pub fn alternate_family_candidate(addresses: &[IpAddr], published: &IpAddr) -> Option<IpAddr> {
        let published_is_ipv6 = published.is_ipv6();
        let mut link_local = None;
        for address in addresses {
            if address.is_ipv4() && usable(address) && published_is_ipv6 {
                return Some(*address);
            }
            if address.is_ipv6() && is_link_local(address) && !published_is_ipv6 && link_local.is_none() {
                link_local = Some(*address);
            }
        }
        if published_is_ipv6 { None } else { link_local }
    }
}

pub fn usable(address: &IpAddr) -> bool {
    !address.is_loopback() && !address.is_unspecified() && !is_link_local(address) && !address.is_multicast()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn the_reachable_ipv4_address_wins_over_the_link_local_one_the_framework_lists_first() {
        let link_local = address("fe80::e0dc:ffff:fe5b:c6d1");
        let ipv4 = address("192.168.49.1");

        assert_eq!(HotspotAddressPolicy::select(&[link_local, ipv4]), Some(ipv4));
    }

    #[test]
    fn addresses_an_iphone_cannot_reach_are_ignored() {
        let ipv4 = address("192.168.49.1");

        assert_eq!(
            HotspotAddressPolicy::select(&[address("127.0.0.1"), address("0.0.0.0"), address("169.254.11.4"), ipv4]),
            Some(ipv4)
        );
    }

    #[test]
    fn link_local_ipv6_is_still_better_than_nothing_on_a_framework_without_ipv4() {
        let link_local = address("fe80::e0dc:ffff:fe5b:c6d1");

        assert_eq!(HotspotAddressPolicy::select(&[link_local]), Some(link_local));
    }

    #[test]
    fn the_first_ipv4_address_is_kept_when_the_interface_has_several() {
        let first = address("192.168.49.1");
        let second = address("192.168.49.2");

        assert_eq!(HotspotAddressPolicy::select(&[first, second]), Some(first));
    }

    #[test]
    fn an_empty_interface_has_no_address() {
        assert_eq!(HotspotAddressPolicy::select(&[]), None);
    }

    #[test]
    fn preferred_ipv6_promotes_the_link_local_address_over_usable_ipv4() {
        let ipv4 = address("192.168.49.1");
        let link_local = address("fe80::e0dc:ffff:fe5b:c6d1");

        assert_eq!(
            HotspotAddressPolicy::select_preferred(&[ipv4, link_local], Some(HotspotAddressPolicy::FAMILY_IPV6)),
            Some(link_local)
        );
    }

    #[test]
    fn preferred_ipv6_falls_back_to_the_base_order_when_the_interface_has_no_link_local() {
        let ipv4 = address("192.168.49.1");

        assert_eq!(
            HotspotAddressPolicy::select_preferred(&[ipv4], Some(HotspotAddressPolicy::FAMILY_IPV6)),
            Some(ipv4)
        );
    }

    #[test]
    fn preferred_ipv4_and_unknown_preferences_keep_the_base_order() {
        let link_local = address("fe80::e0dc:ffff:fe5b:c6d1");
        let ipv4 = address("192.168.49.1");

        assert_eq!(
            HotspotAddressPolicy::select_preferred(&[link_local, ipv4], Some(HotspotAddressPolicy::FAMILY_IPV4)),
            Some(ipv4)
        );
        assert_eq!(
            HotspotAddressPolicy::select_preferred(&[link_local, ipv4], Some("IPv9")),
            Some(ipv4)
        );
        assert_eq!(
            HotspotAddressPolicy::select_preferred(&[link_local, ipv4], None),
            Some(ipv4)
        );
    }

    #[test]
    fn family_parsing_accepts_only_the_two_published_families() {
        assert_eq!(
            HotspotAddressPolicy::parse_family(Some("IPv6")),
            Some(HotspotAddressPolicy::FAMILY_IPV6)
        );
        assert_eq!(
            HotspotAddressPolicy::parse_family(Some("IPv4")),
            Some(HotspotAddressPolicy::FAMILY_IPV4)
        );
        assert_eq!(HotspotAddressPolicy::parse_family(Some("ipv6")), None);
        assert_eq!(HotspotAddressPolicy::parse_family(None), None);
        assert_eq!(
            HotspotAddressPolicy::flip_family(HotspotAddressPolicy::FAMILY_IPV6),
            HotspotAddressPolicy::FAMILY_IPV4
        );
        assert_eq!(
            HotspotAddressPolicy::flip_family(HotspotAddressPolicy::FAMILY_IPV4),
            HotspotAddressPolicy::FAMILY_IPV6
        );
    }

    #[test]
    fn the_alternate_candidate_is_the_first_usable_address_of_the_other_family() {
        let ipv4 = address("192.168.49.1");
        let second_ipv4 = address("192.168.49.9");
        let link_local = address("fe80::e0dc:ffff:fe5b:c6d1");

        assert_eq!(
            HotspotAddressPolicy::alternate_family_candidate(&[ipv4, second_ipv4, link_local], &ipv4),
            Some(link_local)
        );
        assert_eq!(
            HotspotAddressPolicy::alternate_family_candidate(&[link_local, ipv4], &link_local),
            Some(ipv4)
        );
    }

    #[test]
    fn no_alternate_candidate_when_the_interface_has_one_family_only() {
        let ipv4 = address("192.168.49.1");

        assert_eq!(HotspotAddressPolicy::alternate_family_candidate(&[ipv4], &ipv4), None);
        let link_local = address("fe80::e0dc:ffff:fe5b:c6d1");

        assert_eq!(
            HotspotAddressPolicy::alternate_family_candidate(&[link_local], &link_local),
            None
        );
    }
}
