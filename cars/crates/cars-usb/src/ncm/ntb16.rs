// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Ntb16Codec.kt).

use std::collections::HashSet;

use crate::UsbError;

pub const NTH16_SIG: u32 = 0x484d_434e;
pub const NDP16_SIG: u32 = 0x304d_434e;

const NTH_LENGTH: usize = 12;
const NDP_LENGTH: usize = 16;
const DATAGRAM_INDEX: usize = 28;
const USB_PACKET_SIZE: usize = 512;
const MAX_DATAGRAM_BYTES: usize = 0xffff - DATAGRAM_INDEX;

// Same bound as the bridge's frame queue, which fails the session past it.
const MAX_ENTRIES_PER_BLOCK: usize = 256;

pub struct Ntb16Codec;

impl Ntb16Codec {
    /// Wraps one Ethernet frame in one NTB16 block, padding an exact 512-byte boundary.
    pub fn build(frame: &[u8], sequence: u16) -> Result<Vec<u8>, UsbError> {
        if frame.is_empty() {
            return Err(UsbError::InvalidArgument("frame must not be empty".to_string()));
        }
        if frame.len() > MAX_DATAGRAM_BYTES {
            return Err(UsbError::InvalidArgument(
                "frame exceeds the NTB16 length field".to_string(),
            ));
        }

        let block_length = DATAGRAM_INDEX + frame.len();
        let mut block = Vec::with_capacity(block_length + 1);
        block.extend_from_slice(&NTH16_SIG.to_le_bytes());
        block.extend_from_slice(&(NTH_LENGTH as u16).to_le_bytes());
        block.extend_from_slice(&sequence.to_le_bytes());
        block.extend_from_slice(&(block_length as u16).to_le_bytes());
        block.extend_from_slice(&(NTH_LENGTH as u16).to_le_bytes());

        block.extend_from_slice(&NDP16_SIG.to_le_bytes());
        block.extend_from_slice(&(NDP_LENGTH as u16).to_le_bytes());
        block.extend_from_slice(&0u16.to_le_bytes());
        block.extend_from_slice(&(DATAGRAM_INDEX as u16).to_le_bytes());
        block.extend_from_slice(&(frame.len() as u16).to_le_bytes());
        block.extend_from_slice(&0u16.to_le_bytes());
        block.extend_from_slice(&0u16.to_le_bytes());

        block.extend_from_slice(frame);
        // A transfer that ends exactly on a USB packet boundary is read as a short packet.
        if block.len() % USB_PACKET_SIZE == 0 {
            block.push(0);
        }
        Ok(block)
    }

    /// Extracts the Ethernet frames carried by one NTB16 block.
    ///
    /// Wire garbage returns an empty list instead of failing; malformed entries are skipped where
    /// a bounds check fails. A block that repeats an NDP offset, lists more than
    /// `MAX_ENTRIES_PER_BLOCK` entries or yields more datagram bytes than its own length (entries
    /// that overlap) is dropped whole.
    pub fn parse(block: &[u8]) -> Vec<Vec<u8>> {
        Self::parse_range(block, 0, block.len()).unwrap_or_default()
    }

    /// Parses one NTB16 block from `offset` without copying the containing buffer.
    pub fn parse_range(block: &[u8], offset: usize, length: usize) -> Result<Vec<Vec<u8>>, UsbError> {
        if offset > block.len() || length > block.len() - offset {
            return Err(UsbError::InvalidArgument(
                "NTB16 range is outside the source buffer".to_string(),
            ));
        }
        let end = offset + length;
        if length < NTH_LENGTH || read_u32(block, offset) != Some(NTH16_SIG) {
            return Ok(Vec::new());
        }

        let mut datagrams = Vec::with_capacity(1);
        let Some(first_ndp) = read_u16(block, offset + 10) else {
            return Ok(datagrams);
        };
        let mut ndp_offset = offset + first_ndp;
        let mut visited_ndps = HashSet::new();
        let mut entries = 0usize;
        let mut total_bytes = 0usize;
        while ndp_offset != 0 {
            if ndp_offset < offset || ndp_offset + 12 > end {
                break;
            }
            if !visited_ndps.insert(ndp_offset) {
                return Ok(Vec::new());
            }
            let (Some(signature), Some(ndp_length), Some(next_ndp)) = (
                read_u32(block, ndp_offset),
                read_u16(block, ndp_offset + 4),
                read_u16(block, ndp_offset + 6),
            ) else {
                break;
            };
            if signature & 0x00ff_ffff != NDP16_SIG & 0x00ff_ffff {
                break;
            }
            let mut entry = ndp_offset + 8;
            let ndp_end = (ndp_offset + ndp_length).min(end);
            while entry + 4 <= ndp_end {
                let (Some(datagram_index), Some(datagram_length)) =
                    (read_u16(block, entry), read_u16(block, entry + 2))
                else {
                    break;
                };
                if datagram_index == 0 || datagram_length == 0 {
                    break;
                }
                entries += 1;
                if entries > MAX_ENTRIES_PER_BLOCK {
                    return Ok(Vec::new());
                }
                let datagram_start = offset + datagram_index;
                let datagram_end = datagram_start + datagram_length;
                if datagram_start <= end && datagram_end <= end {
                    total_bytes += datagram_length;
                    if total_bytes > length {
                        return Ok(Vec::new());
                    }
                    if let Some(datagram) = block.get(datagram_start..datagram_end) {
                        datagrams.push(datagram.to_vec());
                    }
                }
                entry += 4;
            }
            ndp_offset = if next_ndp == 0 { 0 } else { offset + next_ndp };
        }
        Ok(datagrams)
    }
}

pub(crate) fn read_u16(source: &[u8], offset: usize) -> Option<usize> {
    let bytes = source.get(offset..offset.checked_add(2)?)?;
    Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

pub(crate) fn read_u32(source: &[u8], offset: usize) -> Option<u32> {
    let bytes = source.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NDP_OFFSET: usize = 12;

    fn header(block: &mut [u8], ndp_index: usize) {
        let length = block.len();
        put(block, 0, NTH16_SIG as usize, 4);
        put(block, 4, 12, 2);
        put(block, 8, length, 2);
        put(block, 10, ndp_index, 2);
    }

    fn ndp(block: &mut [u8], at: usize, length: usize, next: usize) {
        put(block, at, NDP16_SIG as usize, 4);
        put(block, at + 4, length, 2);
        put(block, at + 6, next, 2);
    }

    fn put_entry(block: &mut [u8], at: usize, index: usize, length: usize) {
        put(block, at, index, 2);
        put(block, at + 2, length, 2);
    }

    fn put(block: &mut [u8], at: usize, value: usize, bytes: usize) {
        for index in 0..bytes {
            block[at + index] = (value >> (8 * index)) as u8;
        }
    }

    #[test]
    fn parse_can_read_block_from_larger_buffer() {
        let frame = [0x33, 0x33, 0, 0, 0, 1, 0x86, 0xdd];
        let block = Ntb16Codec::build(&frame, 7).unwrap();
        let mut buffer = vec![0u8; 11];
        buffer.extend_from_slice(&block);
        buffer.extend_from_slice(&[0u8; 3]);

        let parsed = Ntb16Codec::parse_range(&buffer, 11, block.len()).unwrap();

        assert_eq!(1, parsed.len());
        assert_eq!(frame.to_vec(), parsed[0]);
    }

    #[test]
    fn largest_datagram_keeps_block_length_within_u16() {
        let block = Ntb16Codec::build(&vec![0u8; 65_507], 0x1234).unwrap();

        assert_eq!(65_535, block.len());
        assert_eq!(0xff, block[8]);
        assert_eq!(0xff, block[9]);
    }

    #[test]
    fn datagram_that_would_overflow_block_length_is_rejected() {
        let error = Ntb16Codec::build(&vec![0u8; 65_508], 0x1234).unwrap_err();

        assert!(matches!(error, UsbError::InvalidArgument(_)), "{error:?}");
    }

    #[test]
    fn build_rejects_an_empty_frame() {
        let error = Ntb16Codec::build(&[], 0).unwrap_err();

        assert!(matches!(error, UsbError::InvalidArgument(_)), "{error:?}");
    }

    #[test]
    fn build_pads_a_block_that_ends_on_a_packet_boundary() {
        let frame = vec![9u8; 484];

        let block = Ntb16Codec::build(&frame, 1).unwrap();

        assert_eq!(513, block.len());
        assert_eq!(0, block[512]);
        assert_eq!(vec![frame], Ntb16Codec::parse(&block));
    }

    #[test]
    fn parse_range_rejects_a_range_outside_the_buffer() {
        let error = Ntb16Codec::parse_range(&[0u8; 20], 10, 11).unwrap_err();

        assert!(matches!(error, UsbError::InvalidArgument(_)), "{error:?}");
    }

    #[test]
    fn overlapping_datagrams_cannot_multiply_the_block_into_gigabytes() {
        let entries = 1_000;
        let table_end = NDP_OFFSET + 8 + entries * 4;
        let mut block = vec![0u8; 65_535];
        header(&mut block, NDP_OFFSET);
        ndp(&mut block, NDP_OFFSET, entries * 4 + 8, 0);
        let remaining = block.len() - table_end;
        for index in 0..entries {
            put_entry(&mut block, NDP_OFFSET + 8 + index * 4, table_end, remaining);
        }

        let parsed = Ntb16Codec::parse(&block);

        let total: usize = parsed.iter().map(Vec::len).sum();
        assert!(
            total <= block.len(),
            "parsed {} datagrams totalling {total} bytes from a {}-byte block",
            parsed.len(),
            block.len()
        );
    }

    #[test]
    fn ndp_that_points_back_at_itself_is_rejected() {
        let mut block = vec![0u8; 4_096];
        header(&mut block, NDP_OFFSET);
        ndp(&mut block, NDP_OFFSET, 16, NDP_OFFSET);
        put_entry(&mut block, NDP_OFFSET + 8, 40, 20);

        let parsed = Ntb16Codec::parse(&block);

        assert!(
            parsed.is_empty(),
            "parsed {} datagrams from an NDP chain that loops",
            parsed.len()
        );
    }

    #[test]
    fn two_ndps_that_point_at_each_other_are_rejected() {
        let second = NDP_OFFSET + 32;
        let mut block = vec![0u8; second + 32];
        header(&mut block, NDP_OFFSET);
        ndp(&mut block, NDP_OFFSET, 16, second);
        put_entry(&mut block, NDP_OFFSET + 8, second + 16, 8);
        ndp(&mut block, second, 16, NDP_OFFSET);
        put_entry(&mut block, second + 8, second + 24, 8);

        let parsed = Ntb16Codec::parse(&block);

        assert!(
            parsed.is_empty(),
            "parsed {} datagrams from an NDP chain that loops",
            parsed.len()
        );
    }

    #[test]
    fn the_bridge_queue_limit_of_datagrams_per_block_is_the_most_a_block_may_hold() {
        for (entries, expected) in [(256usize, 256usize), (257, 0)] {
            let data_start = NDP_OFFSET + 8 + entries * 4 + 4;
            let mut block = vec![0u8; data_start + entries * 4];
            header(&mut block, NDP_OFFSET);
            ndp(&mut block, NDP_OFFSET, 8 + entries * 4 + 4, 0);
            for index in 0..entries {
                put_entry(&mut block, NDP_OFFSET + 8 + index * 4, data_start + index * 4, 4);
            }

            assert_eq!(expected, Ntb16Codec::parse(&block).len(), "{entries} entries");
        }
    }

    #[test]
    fn many_distinct_datagrams_in_one_ndp_are_all_returned() {
        let datagrams = 10;
        let mut block = vec![0u8; NDP_OFFSET + 8 + datagrams * 4 + 4 + datagrams * 20];
        header(&mut block, NDP_OFFSET);
        ndp(&mut block, NDP_OFFSET, 8 + datagrams * 4 + 4, 0);
        let data_start = NDP_OFFSET + 8 + datagrams * 4 + 4;
        for index in 0..datagrams {
            block[data_start + index * 20..data_start + (index + 1) * 20].fill((index + 1) as u8);
            put_entry(&mut block, NDP_OFFSET + 8 + index * 4, data_start + index * 20, 20);
        }

        let parsed = Ntb16Codec::parse(&block);

        assert_eq!(datagrams, parsed.len());
        for (index, datagram) in parsed.iter().enumerate() {
            assert_eq!(&vec![(index + 1) as u8; 20], datagram);
        }
    }

    #[test]
    fn chain_of_distinct_ndps_is_followed() {
        let second = NDP_OFFSET + 32;
        let mut block = vec![0u8; second + 32];
        header(&mut block, NDP_OFFSET);
        ndp(&mut block, NDP_OFFSET, 16, second);
        put_entry(&mut block, NDP_OFFSET + 8, second + 16, 8);
        ndp(&mut block, second, 16, 0);
        put_entry(&mut block, second + 8, second + 24, 8);
        block[second + 16..second + 24].fill(1);
        block[second + 24..second + 32].fill(2);

        let parsed = Ntb16Codec::parse(&block);

        assert_eq!(2, parsed.len());
        assert_eq!(vec![1u8; 8], parsed[0]);
        assert_eq!(vec![2u8; 8], parsed[1]);
    }
}
