// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/platform/PcNetwork.kt, io/github/numberonebot/chairplay/platform/windows/PhysicalAdapters.kt).

use std::sync::Arc;

use if_addrs::Interface;

use crate::{NicSnapshot, PcNetwork};

struct IfAddrsNetwork;

pub(crate) fn open() -> Arc<dyn PcNetwork> {
    Arc::new(IfAddrsNetwork)
}

impl PcNetwork for IfAddrsNetwork {
    fn interfaces(&self) -> std::io::Result<Vec<NicSnapshot>> {
        Ok(snapshots(if_addrs::get_if_addrs()?))
    }
}

fn snapshots(interfaces: Vec<Interface>) -> Vec<NicSnapshot> {
    let mut nics: Vec<NicSnapshot> = Vec::new();
    for interface in interfaces {
        let address = interface.ip();
        let up = interface.is_oper_up();
        let mac = interface.mac_addr().map(|mac| mac.0);
        let index = interface.index.unwrap_or(0);
        let is_p2p = interface.is_p2p;
        match nics.iter_mut().find(|nic| nic.name == interface.name) {
            Some(nic) => {
                if !nic.addresses.contains(&address) {
                    nic.addresses.push(address);
                }
                nic.up |= up;
                nic.is_p2p |= is_p2p;
                if nic.mac.is_none() {
                    nic.mac = mac;
                }
                if nic.index == 0 {
                    nic.index = index;
                }
            }
            None => nics.push(NicSnapshot {
                display_name: interface.name.clone(),
                name: interface.name,
                addresses: vec![address],
                mac,
                index,
                up,
                is_p2p,
            }),
        }
    }
    nics
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use if_addrs::{IfAddr, IfOperStatus, Ifv4Addr, Ifv6Addr, MacAddr};

    use super::*;

    fn v4(name: &str, ip: Ipv4Addr, status: IfOperStatus, index: Option<u32>, mac: Option<[u8; 6]>) -> Interface {
        Interface {
            name: name.to_owned(),
            addr: IfAddr::V4(Ifv4Addr {
                ip,
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                prefixlen: 24,
                broadcast: None,
            }),
            index,
            oper_status: status,
            is_p2p: false,
            mac_addr: mac.map(MacAddr),
            #[cfg(windows)]
            adapter_name: String::new(),
        }
    }

    fn v6(name: &str, ip: Ipv6Addr, status: IfOperStatus, index: Option<u32>, mac: Option<[u8; 6]>) -> Interface {
        Interface {
            name: name.to_owned(),
            addr: IfAddr::V6(Ifv6Addr {
                ip,
                netmask: Ipv6Addr::UNSPECIFIED,
                prefixlen: 64,
                broadcast: None,
            }),
            index,
            oper_status: status,
            is_p2p: false,
            mac_addr: mac.map(MacAddr),
            #[cfg(windows)]
            adapter_name: String::new(),
        }
    }

    #[test]
    fn addresses_of_one_interface_are_grouped() {
        let mac = [1, 2, 3, 4, 5, 6];
        let link_local: Ipv6Addr = "fe80::1".parse().unwrap();
        let nics = snapshots(vec![
            v4(
                "en0",
                Ipv4Addr::new(192, 168, 1, 2),
                IfOperStatus::Up,
                Some(4),
                Some(mac),
            ),
            v4("lo0", Ipv4Addr::LOCALHOST, IfOperStatus::Up, Some(1), None),
            v6("en0", link_local, IfOperStatus::Up, Some(4), None),
        ]);
        assert_eq!(nics.len(), 2);
        assert_eq!(nics[0].name, "en0");
        assert_eq!(nics[0].display_name, "en0");
        assert_eq!(
            nics[0].addresses,
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2)), IpAddr::V6(link_local)]
        );
        assert_eq!(nics[0].mac, Some(mac));
        assert_eq!(nics[0].index, 4);
        assert!(nics[0].up);
        assert_eq!(nics[1].name, "lo0");
        assert_eq!(nics[1].mac, None);
    }

    #[test]
    fn a_down_interface_is_reported_down_and_a_missing_index_is_zero() {
        let nics = snapshots(vec![v4(
            "eth1",
            Ipv4Addr::new(10, 0, 0, 2),
            IfOperStatus::Down,
            None,
            None,
        )]);
        assert_eq!(nics.len(), 1);
        assert!(!nics[0].up);
        assert_eq!(nics[0].index, 0);
    }

    #[test]
    fn the_system_lists_a_loopback_interface() {
        let nics = open().interfaces().unwrap();
        assert!(
            nics.iter()
                .any(|nic| nic.addresses.iter().any(|address| address.is_loopback()))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_lists_ipv6_link_local_addresses() {
        let link_local: IpAddr = "fe80::1".parse().unwrap();
        let nics = open().interfaces().unwrap();
        let lo0 = nics.iter().find(|nic| nic.name == "lo0").unwrap();
        assert!(lo0.addresses.contains(&link_local), "{lo0:?}");
    }
}
