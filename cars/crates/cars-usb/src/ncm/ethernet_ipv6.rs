// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/EthernetIpv6Codec.kt).

use crate::UsbError;

pub const ETHERTYPE_IPV6: u16 = 0x86dd;
pub const MAC_BYTES: usize = 6;

const HEADER_BYTES: usize = 14;
const IPV6_HEADER_BYTES: usize = 40;
const IPV6_PAYLOAD_LENGTH_OFFSET: usize = 4;
const IPV6_NEXT_HEADER_OFFSET: usize = 6;
const IPV6_SOURCE_OFFSET: usize = 8;
const IPV6_DESTINATION_OFFSET: usize = 24;
const ICMPV6_NEXT_HEADER: u8 = 58;
const ICMPV6_NEIGHBOR_ADVERTISEMENT: u8 = 136;
const ICMPV6_NA_BYTES: usize = 24;
const ICMPV6_NA_MIN_BYTES: usize = IPV6_HEADER_BYTES + ICMPV6_NA_BYTES;
const ICMPV6_TARGET_LINK_LAYER_OPTION: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ipv6Frame {
    pub source_mac: [u8; 6],
    pub destination_mac: [u8; 6],
    pub ipv6: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ipv6FrameView {
    pub source_mac: [u8; 6],
    pub payload_offset: usize,
    pub payload_length: usize,
}

/// Untagged Ethernet II framing around IPv6 payloads, the shape NCM datagrams carry.
pub struct EthernetIpv6Codec;

impl EthernetIpv6Codec {
    /// Returns None for tagged frames, non-IPv6 frames, or truncated input.
    pub fn parse_ipv6(frame: &[u8]) -> Option<Ipv6Frame> {
        if frame.len() < HEADER_BYTES || read_u16(frame, 12) != usize::from(ETHERTYPE_IPV6) {
            return None;
        }
        Some(Ipv6Frame {
            source_mac: mac_at(frame, 6)?,
            destination_mac: mac_at(frame, 0)?,
            ipv6: frame.get(HEADER_BYTES..)?.to_vec(),
        })
    }

    /// Returns an allocation-light view for callers that can consume the payload in place.
    pub fn parse_ipv6_view(frame: &[u8]) -> Option<Ipv6FrameView> {
        if frame.len() <= HEADER_BYTES || read_u16(frame, 12) != usize::from(ETHERTYPE_IPV6) {
            return None;
        }
        Some(Ipv6FrameView {
            source_mac: mac_at(frame, 6)?,
            payload_offset: HEADER_BYTES,
            payload_length: frame.len() - HEADER_BYTES,
        })
    }

    pub fn build(source_mac: &[u8; 6], destination_mac: &[u8; 6], ipv6: &[u8]) -> Result<Vec<u8>, UsbError> {
        if ipv6.is_empty() {
            return Err(UsbError::InvalidArgument("ipv6 payload must not be empty".to_string()));
        }
        let mut frame = Vec::with_capacity(HEADER_BYTES + ipv6.len());
        frame.extend_from_slice(destination_mac);
        frame.extend_from_slice(source_mac);
        frame.extend_from_slice(&ETHERTYPE_IPV6.to_be_bytes());
        frame.extend_from_slice(ipv6);
        Ok(frame)
    }

    /// Maps an IPv6 multicast destination to its Ethernet 33:33:xx:xx:xx:xx address.
    pub fn multicast_destination_mac(ipv6: &[u8]) -> Option<[u8; 6]> {
        if ipv6.len() < IPV6_HEADER_BYTES || (ipv6.first()? >> 4) & 0x0f != 6 {
            return None;
        }
        if *ipv6.get(IPV6_DESTINATION_OFFSET)? != 0xff {
            return None;
        }
        Some([
            0x33,
            0x33,
            *ipv6.get(IPV6_DESTINATION_OFFSET + 12)?,
            *ipv6.get(IPV6_DESTINATION_OFFSET + 13)?,
            *ipv6.get(IPV6_DESTINATION_OFFSET + 14)?,
            *ipv6.get(IPV6_DESTINATION_OFFSET + 15)?,
        ])
    }

    /// A TUN interface has no layer-2 address, so Android emits Neighbor Advertisements without a
    /// Target Link-Layer Address option. Add the option required by the Ethernet peer and repair
    /// the IPv6 payload length and ICMPv6 checksum.
    pub fn add_neighbor_advertisement_target_mac(ipv6: &[u8], host_mac: &[u8; 6]) -> Vec<u8> {
        if ipv6.len() < ICMPV6_NA_MIN_BYTES || (byte_at(ipv6, 0) >> 4) & 0x0f != 6 {
            return ipv6.to_vec();
        }
        if byte_at(ipv6, IPV6_NEXT_HEADER_OFFSET) != ICMPV6_NEXT_HEADER
            || byte_at(ipv6, IPV6_HEADER_BYTES) != ICMPV6_NEIGHBOR_ADVERTISEMENT
        {
            return ipv6.to_vec();
        }

        let payload_bytes = read_u16(ipv6, IPV6_PAYLOAD_LENGTH_OFFSET);
        if payload_bytes < ICMPV6_NA_BYTES || IPV6_HEADER_BYTES + payload_bytes > ipv6.len() {
            return ipv6.to_vec();
        }
        let mut option_offset = IPV6_HEADER_BYTES + ICMPV6_NA_BYTES;
        let payload_end = IPV6_HEADER_BYTES + payload_bytes;
        while option_offset + 2 <= payload_end {
            let option_bytes = usize::from(byte_at(ipv6, option_offset + 1)) * 8;
            if option_bytes == 0 || option_offset + option_bytes > payload_end {
                break;
            }
            if byte_at(ipv6, option_offset) == ICMPV6_TARGET_LINK_LAYER_OPTION && option_bytes >= 8 {
                let mut result = ipv6.to_vec();
                put_bytes(&mut result, option_offset + 2, host_mac);
                write_icmpv6_checksum(&mut result);
                return result;
            }
            option_offset += option_bytes;
        }

        let mut result = ipv6.to_vec();
        result.resize(payload_end + 8, 0);
        let new_payload_bytes = payload_bytes + 8;
        put_bytes(
            &mut result,
            IPV6_PAYLOAD_LENGTH_OFFSET,
            &[(new_payload_bytes >> 8) as u8, new_payload_bytes as u8],
        );
        put_bytes(&mut result, payload_end, &[ICMPV6_TARGET_LINK_LAYER_OPTION, 1]);
        put_bytes(&mut result, payload_end + 2, host_mac);
        write_icmpv6_checksum(&mut result);
        result
    }
}

fn write_icmpv6_checksum(ipv6: &mut [u8]) {
    let payload_bytes = read_u16(ipv6, IPV6_PAYLOAD_LENGTH_OFFSET);
    put_bytes(ipv6, IPV6_HEADER_BYTES + 2, &[0, 0]);
    let mut sum = 0u64;
    sum += word_sum(ipv6, IPV6_SOURCE_OFFSET, 32);
    sum += (payload_bytes >> 16) as u64;
    sum += (payload_bytes & 0xffff) as u64;
    sum += u64::from(ICMPV6_NEXT_HEADER);
    sum += word_sum(ipv6, IPV6_HEADER_BYTES, payload_bytes);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    let checksum = !(sum as u16);
    put_bytes(ipv6, IPV6_HEADER_BYTES + 2, &checksum.to_be_bytes());
}

fn word_sum(ipv6: &[u8], start: usize, bytes: usize) -> u64 {
    let mut sum = 0u64;
    let mut offset = start;
    let end = start + bytes;
    while offset + 1 < end {
        sum += read_u16(ipv6, offset) as u64;
        offset += 2;
    }
    if offset < end {
        sum += u64::from(byte_at(ipv6, offset)) << 8;
    }
    sum
}

fn byte_at(source: &[u8], offset: usize) -> u8 {
    source.get(offset).copied().unwrap_or(0)
}

fn read_u16(source: &[u8], offset: usize) -> usize {
    (usize::from(byte_at(source, offset)) << 8) | usize::from(byte_at(source, offset + 1))
}

fn mac_at(source: &[u8], offset: usize) -> Option<[u8; 6]> {
    source.get(offset..offset + MAC_BYTES)?.try_into().ok()
}

fn put_bytes(target: &mut [u8], offset: usize, bytes: &[u8]) {
    if let Some(slot) = target.get_mut(offset..offset + bytes.len()) {
        slot.copy_from_slice(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ipv6_multicast_destination_to_ethernet_multicast() {
        let mut packet = [0u8; 40];
        packet[0] = 0x60;
        let destination = [0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0, 2];
        packet[24..40].copy_from_slice(&destination);

        assert_eq!(
            Some([0x33, 0x33, 0xff, 0, 0, 2]),
            EthernetIpv6Codec::multicast_destination_mac(&packet)
        );
    }

    #[test]
    fn does_not_map_ipv6_unicast_destination() {
        let mut packet = [0u8; 40];
        packet[0] = 0x60;
        packet[24] = 0xfe;
        packet[25] = 0x80;

        assert_eq!(None, EthernetIpv6Codec::multicast_destination_mac(&packet));
    }

    #[test]
    fn rejects_truncated_or_non_ipv6_packets() {
        assert_eq!(None, EthernetIpv6Codec::multicast_destination_mac(&[0u8; 39]));
        assert_eq!(None, EthernetIpv6Codec::multicast_destination_mac(&[0u8; 40]));
    }

    #[test]
    fn adds_target_link_layer_option_to_tun_neighbor_advertisement() {
        let mut packet = [0u8; 64];
        packet[0] = 0x60;
        packet[5] = 24;
        packet[6] = 58;
        packet[8..24].copy_from_slice(&[0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        packet[24..40].copy_from_slice(&[0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        packet[40] = 136;
        packet[44] = 0x60;
        let mac = [0x02, 0, 0, 0, 0, 2];

        let result = EthernetIpv6Codec::add_neighbor_advertisement_target_mac(&packet, &mac);

        assert_eq!(72, result.len());
        assert_eq!(32, (usize::from(result[4]) << 8) | usize::from(result[5]));
        assert_eq!(2, result[64]);
        assert_eq!(1, result[65]);
        assert_eq!(mac.to_vec(), result[66..72].to_vec());
        assert_eq!(0xffff, ipv6_icmp_checksum_sum(&result));
    }

    #[test]
    fn replaces_an_existing_target_link_layer_option() {
        let mut packet = vec![0u8; 72];
        packet[0] = 0x60;
        packet[5] = 32;
        packet[6] = 58;
        packet[40] = 136;
        packet[64] = 2;
        packet[65] = 1;
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];

        let result = EthernetIpv6Codec::add_neighbor_advertisement_target_mac(&packet, &mac);

        assert_eq!(72, result.len());
        assert_eq!(mac.to_vec(), result[66..72].to_vec());
        assert_eq!(0xffff, ipv6_icmp_checksum_sum(&result));
    }

    #[test]
    fn leaves_other_packets_unchanged() {
        let mut packet = vec![0u8; 64];
        packet[0] = 0x60;
        packet[5] = 24;
        packet[6] = 17;

        assert_eq!(
            packet,
            EthernetIpv6Codec::add_neighbor_advertisement_target_mac(&packet, &[0; 6])
        );
    }

    #[test]
    fn build_and_parse_round_trip() {
        let source = [2, 0, 0, 0, 0, 1];
        let destination = [0x33, 0x33, 0, 0, 0, 2];
        let packet = [0x60, 0, 0, 0, 0, 0, 59, 64];

        let frame = EthernetIpv6Codec::build(&source, &destination, &packet).unwrap();

        let parsed = EthernetIpv6Codec::parse_ipv6(&frame).unwrap();
        assert_eq!(source, parsed.source_mac);
        assert_eq!(destination, parsed.destination_mac);
        assert_eq!(packet.to_vec(), parsed.ipv6);
        let view = EthernetIpv6Codec::parse_ipv6_view(&frame).unwrap();
        assert_eq!(source, view.source_mac);
        assert_eq!(14, view.payload_offset);
        assert_eq!(packet.len(), view.payload_length);
        assert!(EthernetIpv6Codec::build(&source, &destination, &[]).is_err());
        assert_eq!(None, EthernetIpv6Codec::parse_ipv6(&frame[..13]));
        assert_eq!(None, EthernetIpv6Codec::parse_ipv6_view(&frame[..14]));
    }

    fn ipv6_icmp_checksum_sum(packet: &[u8]) -> u64 {
        let payload_bytes = (usize::from(packet[4]) << 8) | usize::from(packet[5]);
        let mut sum = 0u64;
        let mut words = |start: usize, bytes: usize| {
            let mut offset = start;
            let end = start + bytes;
            while offset + 1 < end {
                sum += (u64::from(packet[offset]) << 8) | u64::from(packet[offset + 1]);
                offset += 2;
            }
        };
        words(8, 32);
        words(40, payload_bytes);
        sum += payload_bytes as u64;
        sum += 58;
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        sum
    }
}
