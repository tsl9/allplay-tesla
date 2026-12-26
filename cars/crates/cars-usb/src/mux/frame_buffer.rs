// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/UsbMuxFrameBuffer.kt).

use std::panic::{AssertUnwindSafe, catch_unwind};

use cars_core::{Diag, no_diag};

use crate::UsbError;

const HEADER_BYTES: usize = 16;
const TCP_HEADER_BYTES: usize = 20;
const MAX_FRAME_BYTES: usize = 65_536;
const VERSION_BYTES: usize = 20;
const VERSION_REPLY_WORD: u32 = 2;
const PADDING_BYTES: usize = 4;
const MAX_PADDING_REPORTS: u32 = 4;
const PROTOCOL_VERSION: u32 = 0;
const PROTOCOL_DIAGNOSTIC: u32 = 1;
const PROTOCOL_TCP: u32 = 6;
const DIAGNOSTIC_TEXT_SUBTYPE: u8 = 4;
const MAX_DIAGNOSTIC_PAYLOAD_BYTES: usize = 1_024;
const CAPTURED_REPLY_MAGIC: u32 = 0xfaceface;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbMuxFrame {
    pub protocol: u32,
    pub length: usize,
    pub word8: u32,
    pub sequence: u16,
    pub payload: Vec<u8>,
}

#[derive(Clone, Copy)]
struct PreviousFrame {
    protocol: u32,
    length: usize,
}

/// Incremental framing; callers serialize access with their USBMUX state lock.
pub struct UsbMuxFrameBuffer {
    bytes: Vec<u8>,
    optional_reply_padding: Option<PreviousFrame>,
    padding_reports: u32,
    last_usb_read_bytes: usize,
    diagnostic: Diag,
}

impl Default for UsbMuxFrameBuffer {
    fn default() -> Self {
        Self::new(no_diag())
    }
}

impl UsbMuxFrameBuffer {
    pub fn new(diagnostic: Diag) -> Self {
        Self {
            bytes: Vec::new(),
            optional_reply_padding: None,
            padding_reports: 0,
            last_usb_read_bytes: 0,
            diagnostic,
        }
    }

    pub fn buffered_bytes(&self) -> usize {
        self.bytes.len()
    }

    #[cfg(test)]
    pub(crate) fn remainder(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    pub fn append(&mut self, transfer: &[u8]) {
        self.last_usb_read_bytes = transfer.len();
        self.bytes.extend_from_slice(transfer);
    }

    pub fn take_frame(&mut self) -> Result<Option<UsbMuxFrame>, UsbError> {
        if self.bytes.len() < HEADER_BYTES {
            return Ok(None);
        }
        let declared = read_u32(&self.bytes, 4);
        let mut length = declared as usize;
        if !(HEADER_BYTES..=MAX_FRAME_BYTES).contains(&length) {
            let previous = self.optional_reply_padding;
            let first_word = read_u32(&self.bytes, 0);
            // The captured iOS 27 VERSION and valid RX TCP replies, including payload-bearing
            // replies, have four extra bytes. Do not scan or discard a USB completion:
            // only this single four-byte boundary is eligible, before validated TCP or the
            // captured protocol-1 diagnostic shape.
            // A normal or split next header at offset zero is always preserved.
            // Wait for the candidate MUX/TCP headers or complete diagnostic payload. A timeout
            // leaves these bytes in place; a legitimate split frame must never be lost.
            if previous.is_some() && first_word != PROTOCOL_TCP && self.bytes.len() < PADDING_BYTES + HEADER_BYTES {
                return Ok(None);
            }
            let following_protocol = read_u32(&self.bytes, PADDING_BYTES);
            let following_length = read_u32(&self.bytes, PADDING_BYTES + 4) as usize;
            let candidate_header = previous.is_some()
                && first_word != PROTOCOL_TCP
                && read_u32(&self.bytes, PADDING_BYTES + 8) == CAPTURED_REPLY_MAGIC;
            let valid_target = if candidate_header
                && following_protocol == PROTOCOL_TCP
                && (HEADER_BYTES + TCP_HEADER_BYTES..=MAX_FRAME_BYTES).contains(&following_length)
            {
                if self.bytes.len() < PADDING_BYTES + HEADER_BYTES + TCP_HEADER_BYTES {
                    return Ok(None);
                }
                let tcp_header_bytes = tcp_header_bytes(self.bytes[PADDING_BYTES + HEADER_BYTES + 12]);
                (TCP_HEADER_BYTES..=following_length - HEADER_BYTES).contains(&tcp_header_bytes)
                    && read_u16(&self.bytes, PADDING_BYTES + HEADER_BYTES) != 0
                    && read_u16(&self.bytes, PADDING_BYTES + HEADER_BYTES + 2) != 0
            } else if candidate_header
                && following_protocol == PROTOCOL_DIAGNOSTIC
                && (HEADER_BYTES + 2..=HEADER_BYTES + MAX_DIAGNOSTIC_PAYLOAD_BYTES).contains(&following_length)
            {
                // Protocol 1 diagnostics also arrive with four extra bytes before/after.
                // Validate its entire bounded subtype/text payload before recovering.
                // A timeout leaves the trailer and incomplete frame untouched.
                if self.bytes.len() < PADDING_BYTES + following_length {
                    return Ok(None);
                }
                is_captured_diagnostic_payload(
                    &self.bytes,
                    PADDING_BYTES + HEADER_BYTES,
                    following_length - HEADER_BYTES,
                )
            } else {
                // A 24-byte transfer carried a VERSION reply and its own trailer
                // after the previous reply's trailer. Its whole header is fixed, so validate it exactly.
                previous.is_some()
                    && first_word != PROTOCOL_TCP
                    && following_protocol == PROTOCOL_VERSION
                    && following_length == VERSION_BYTES
                    && read_u32(&self.bytes, PADDING_BYTES + 8) == VERSION_REPLY_WORD
            };
            if let (Some(previous), true) = (previous, valid_target) {
                self.bytes.drain(..PADDING_BYTES);
                self.optional_reply_padding = None;
                let report_number = self.padding_reports;
                self.padding_reports = report_number.saturating_add(1);
                if report_number < MAX_PADDING_REPORTS {
                    self.report(format!(
                        "USBMUX optional reply padding skipped bytes={PADDING_BYTES} \
                         previousProtocol={} previousLength={} \
                         nextProtocol={following_protocol} nextLength={following_length} \
                         lastUsbReadBytes={} bufferedBytes={}",
                        previous.protocol,
                        previous.length,
                        self.last_usb_read_bytes,
                        self.bytes.len()
                    ));
                }
                if self.bytes.len() < HEADER_BYTES {
                    return Ok(None);
                }
                length = read_u32(&self.bytes, 4) as usize;
            } else {
                self.report(format!(
                    "USBMUX framing rejected declaredLength={} bufferedBytes={} \
                     lastUsbReadBytes={} optionalReplyPadding={}",
                    declared as i32,
                    self.bytes.len(),
                    self.last_usb_read_bytes,
                    previous.is_some()
                ));
                return Err(UsbError::Protocol(format!(
                    "Invalid USBMUX frame length {}",
                    declared as i32
                )));
            }
        }
        if self.bytes.len() < length {
            return Ok(None);
        }
        let Some(payload) = self.bytes.get(HEADER_BYTES..length) else {
            return Err(UsbError::Protocol(format!("Invalid USBMUX frame length {length}")));
        };
        let frame = UsbMuxFrame {
            protocol: read_u32(&self.bytes, 0),
            length,
            word8: read_u32(&self.bytes, 8),
            sequence: read_u16(&self.bytes, 12) as u16,
            payload: payload.to_vec(),
        };
        self.bytes.drain(..length);
        self.optional_reply_padding = can_have_optional_reply_padding(&frame).then_some(PreviousFrame {
            protocol: frame.protocol,
            length: frame.length,
        });
        Ok(Some(frame))
    }

    fn report(&self, line: String) {
        let _ = catch_unwind(AssertUnwindSafe(|| (self.diagnostic)(&line)));
    }
}

fn can_have_optional_reply_padding(frame: &UsbMuxFrame) -> bool {
    if frame.protocol == PROTOCOL_VERSION && frame.length == VERSION_BYTES && frame.word8 == VERSION_REPLY_WORD {
        return true;
    }
    if frame.protocol == PROTOCOL_DIAGNOSTIC && frame.word8 == CAPTURED_REPLY_MAGIC {
        return is_captured_diagnostic_payload(&frame.payload, 0, frame.payload.len());
    }
    if frame.protocol != PROTOCOL_TCP || frame.word8 != CAPTURED_REPLY_MAGIC || frame.payload.len() < TCP_HEADER_BYTES {
        return false;
    }
    let tcp_header_bytes = tcp_header_bytes(frame.payload[12]);
    (TCP_HEADER_BYTES..=frame.payload.len()).contains(&tcp_header_bytes)
        && read_u16(&frame.payload, 0) != 0
        && read_u16(&frame.payload, 2) != 0
}

/// Only the captured diagnostic subtype followed by bounded printable ASCII qualifies.
fn is_captured_diagnostic_payload(source: &[u8], offset: usize, length: usize) -> bool {
    if !(2..=MAX_DIAGNOSTIC_PAYLOAD_BYTES).contains(&length) {
        return false;
    }
    match source.get(offset..offset + length) {
        Some([subtype, text @ ..]) => {
            *subtype == DIAGNOSTIC_TEXT_SUBTYPE && text.iter().all(|byte| (0x20..=0x7e).contains(byte))
        }
        _ => false,
    }
}

fn tcp_header_bytes(data_offset_byte: u8) -> usize {
    usize::from(data_offset_byte >> 4) * 4
}

fn read_u16(source: &[u8], offset: usize) -> u32 {
    match source.get(offset..offset + 2) {
        Some(&[a, b]) => u32::from(u16::from_be_bytes([a, b])),
        _ => 0,
    }
}

fn read_u32(source: &[u8], offset: usize) -> u32 {
    match source.get(offset..offset + 4) {
        Some(&[a, b, c, d]) => u32::from_be_bytes([a, b, c, d]),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    const ZERO_PADDING: [u8; 4] = [0; 4];
    const CAPTURED_PADDING: [u8; 4] = [0x6d, 0x43, 0x6f, 0x6e];
    const REPORTED_PADDING: [u8; 4] = [0, 0, 1, 0x68];
    const FEEDFACE: u32 = 0xfeedface;

    fn data() -> Vec<u8> {
        b"private-sample payload mCon".to_vec()
    }

    fn version() -> Vec<u8> {
        mux(0, &[0x49, 0x28, 0x73, 0], 2)
    }

    fn syn_ack() -> Vec<u8> {
        tcp(0x12, &[], 20, CAPTURED_REPLY_MAGIC)
    }

    fn captured_tcp_transfer() -> Vec<u8> {
        hex("00000006000000b7faceface01840197e05600020005015d0000051650100200
             00000000170303008ee0f6cf38b2e09782cb37c255c64a1cc0941687c920f807
             acfbe4741aa5a10776fe70c26d5059c78ba2d486c7b3145a1bd4c258f7096a00
             2e00dc19aafc87cbe8b72ff25d962b129b462704d35fcc29a703f6004983fc07
             d315c4c7baec956b97b4dabfbdfee1da166e19cc07c922617e8a67bd70917b51
             9fa0cf713b0d9ee97036efade9e4b83e40a2904a9f1ba438343134")
    }

    fn captured_diagnostic() -> Vec<u8> {
        let mut frame = hex("0000000100000045faceface01850197");
        frame.push(4);
        frame.extend_from_slice(b"detected duplicate packet. Expected 408 received 410");
        frame
    }

    fn captured_diagnostic_transfer() -> Vec<u8> {
        [captured_diagnostic(), hex("a5a10776")].concat()
    }

    fn second_captured_diagnostic() -> Vec<u8> {
        let mut frame = hex("0000000100000045faceface01870197");
        frame.push(4);
        frame.extend_from_slice(b"detected duplicate packet. Expected 408 received 411");
        frame
    }

    fn second_captured_diagnostic_transfer() -> Vec<u8> {
        [second_captured_diagnostic(), hex("e724c574")].concat()
    }

    fn hex(value: &str) -> Vec<u8> {
        let digits: Vec<char> = value.chars().filter(|c| !c.is_whitespace()).collect();
        digits
            .chunks(2)
            .map(|pair| u8::from_str_radix(&pair.iter().collect::<String>(), 16).unwrap())
            .collect()
    }

    fn tcp(flags: u8, data: &[u8], header_bytes: usize, magic: u32) -> Vec<u8> {
        let mut payload = vec![0u8; header_bytes + data.len()];
        payload[0] = 0xf2;
        payload[1] = 0x7e;
        payload[3] = 1;
        payload[12] = ((header_bytes / 4) << 4) as u8;
        payload[13] = flags;
        payload[header_bytes..].copy_from_slice(data);
        mux(6, &payload, magic)
    }

    fn tcp_data(data: &[u8]) -> Vec<u8> {
        tcp(0x10, data, 20, CAPTURED_REPLY_MAGIC)
    }

    fn tcp_flags(flags: u8) -> Vec<u8> {
        tcp(flags, &[], 20, CAPTURED_REPLY_MAGIC)
    }

    fn mux(protocol: u32, payload: &[u8], magic: u32) -> Vec<u8> {
        let mut frame = vec![0u8; 16 + payload.len()];
        put_u32(&mut frame, 0, protocol);
        let size = frame.len() as u32;
        put_u32(&mut frame, 4, size);
        put_u32(&mut frame, 8, magic);
        frame[13] = 1;
        frame[16..].copy_from_slice(payload);
        frame
    }

    fn mux_default(protocol: u32, payload: &[u8]) -> Vec<u8> {
        mux(protocol, payload, CAPTURED_REPLY_MAGIC)
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }

    fn assert_protocol_failure(buffer: &mut UsbMuxFrameBuffer) {
        match buffer.take_frame() {
            Err(UsbError::Protocol(_)) => {}
            other => panic!("Expected malformed framing to remain a protocol error, got {other:?}"),
        }
    }

    fn after(frame: &[u8]) -> UsbMuxFrameBuffer {
        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(frame);
        assert_eq!(frame.len(), buffer.take_frame().unwrap().unwrap().length);
        buffer
    }

    fn reject_after(previous: &[u8], suffix: &[u8]) {
        let mut buffer = after(previous);
        buffer.append(suffix);
        assert_protocol_failure(&mut buffer);
        assert_eq!(suffix.len(), buffer.buffered_bytes());
    }

    fn drain(buffer: &mut UsbMuxFrameBuffer, frames: &mut Vec<UsbMuxFrame>) {
        while let Some(frame) = buffer.take_frame().unwrap() {
            frames.push(frame);
        }
    }

    fn assert_every_split_preserves_frames(first: &[u8], padding: &[u8], next: &[u8]) {
        let wire = [first, padding, next].concat();
        for split in 0..=wire.len() {
            let mut buffer = UsbMuxFrameBuffer::default();
            let mut frames = Vec::new();
            buffer.append(&wire[..split]);
            drain(&mut buffer, &mut frames);
            buffer.append(&wire[split..]);
            drain(&mut buffer, &mut frames);
            assert_eq!(2, frames.len(), "transfer split at {split}");
            assert_eq!(&first[16..], frames[0].payload.as_slice());
            assert_eq!(&next[16..], frames[1].payload.as_slice());
            assert_eq!(0, buffer.buffered_bytes());
        }
    }

    fn assert_every_split_preserves_all(frames_expected: &[Vec<u8>], wire: &[u8]) {
        for split in 0..=wire.len() {
            let mut buffer = UsbMuxFrameBuffer::default();
            let mut parsed = Vec::new();
            buffer.append(&wire[..split]);
            drain(&mut buffer, &mut parsed);
            buffer.append(&wire[split..]);
            drain(&mut buffer, &mut parsed);
            assert_eq!(frames_expected.len(), parsed.len(), "transfer split at {split}");
            for (index, expected) in frames_expected.iter().enumerate() {
                assert_eq!(
                    &expected[16..],
                    parsed[index].payload.as_slice(),
                    "reply {index} at split {split}"
                );
            }
            assert_eq!(0, buffer.buffered_bytes());
        }
    }

    #[test]
    fn version_padding_works_across_every_transfer_split() {
        assert_every_split_preserves_frames(&version(), &ZERO_PADDING, &tcp_data(&data()));
    }

    #[test]
    fn syn_ack_padding_works_across_every_transfer_split() {
        assert_every_split_preserves_frames(&syn_ack(), &CAPTURED_PADDING, &tcp_data(&data()));
    }

    #[test]
    fn unpadded_frames_and_unknown_normal_protocols_are_preserved() {
        let unknown = mux(73, &[1, 2, 3], 9);
        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(&[version(), syn_ack(), unknown, tcp_data(&data())].concat());
        assert_eq!(0, buffer.take_frame().unwrap().unwrap().protocol);
        assert_eq!(6, buffer.take_frame().unwrap().unwrap().protocol);
        let parsed_unknown = buffer.take_frame().unwrap().unwrap();
        assert_eq!(73, parsed_unknown.protocol);
        assert_eq!(vec![1, 2, 3], parsed_unknown.payload);
        assert_eq!(
            tcp_data(&data())[16..16 + 20 + data().len()],
            buffer.take_frame().unwrap().unwrap().payload
        );
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn coalesced_padded_and_unpadded_replies_keep_all_following_payloads() {
        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(
            &[
                version(),
                ZERO_PADDING.to_vec(),
                syn_ack(),
                CAPTURED_PADDING.to_vec(),
                tcp_data(&data()),
                tcp_data(&data()),
            ]
            .concat(),
        );
        assert_eq!(20, buffer.take_frame().unwrap().unwrap().length);
        assert_eq!(36, buffer.take_frame().unwrap().unwrap().length);
        for _ in 0..2 {
            assert_eq!(
                data(),
                buffer.take_frame().unwrap().unwrap().payload[20..20 + data().len()]
            );
        }
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn incomplete_next_mux_and_tcp_headers_remain_buffered() {
        let next = tcp_data(&data());
        let mut buffer = after(&syn_ack());
        buffer.append(&CAPTURED_PADDING[0..2]);
        assert!(buffer.take_frame().unwrap().is_none());
        buffer.append(&[&CAPTURED_PADDING[2..4], &next[0..12]].concat());
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(16, buffer.buffered_bytes());
        buffer.append(&next[12..16]);
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(20, buffer.buffered_bytes());
        buffer.append(&next[16..25]);
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(29, buffer.buffered_bytes());
        buffer.append(&next[25..]);
        assert_eq!(
            data(),
            buffer.take_frame().unwrap().unwrap().payload[20..20 + data().len()]
        );
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn padding_without_further_data_does_not_disappear() {
        let mut buffer = after(&version());
        buffer.append(&ZERO_PADDING);
        for _ in 0..10 {
            assert!(buffer.take_frame().unwrap().is_none());
        }
        assert_eq!(4, buffer.buffered_bytes());
    }

    #[test]
    fn tcp_options_in_the_following_frame_are_preserved() {
        let next = tcp(0x10, &data(), 24, CAPTURED_REPLY_MAGIC);
        let mut buffer = after(&syn_ack());
        buffer.append(&[CAPTURED_PADDING.to_vec(), next.clone()].concat());
        assert_eq!(next[16..], buffer.take_frame().unwrap().unwrap().payload);
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn valid_payload_containing_header_like_bytes_is_never_resynchronized() {
        let payload = [data(), CAPTURED_PADDING.to_vec(), syn_ack(), data()].concat();
        let mut buffer = after(&version());
        buffer.append(&tcp_data(&payload));
        assert_eq!(
            payload,
            buffer.take_frame().unwrap().unwrap().payload[20..20 + payload.len()]
        );
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn incorrect_magic_is_not_accepted_as_a_padding_recovery_target() {
        reject_after(
            &version(),
            &[CAPTURED_PADDING.to_vec(), tcp(0x10, &data(), 20, FEEDFACE)].concat(),
        );
    }

    #[test]
    fn unknown_protocol_is_not_accepted_as_a_padding_recovery_target() {
        reject_after(
            &version(),
            &[CAPTURED_PADDING.to_vec(), mux_default(7, &[0; 20])].concat(),
        );
    }

    #[test]
    fn invalid_tcp_ports_do_not_qualify_as_a_recovery_target() {
        let mut invalid = tcp_data(&data());
        invalid[18] = 0;
        invalid[19] = 0;
        reject_after(&version(), &[CAPTURED_PADDING.to_vec(), invalid].concat());
    }

    #[test]
    fn unrecognized_syn_ack_magic_does_not_enable_recovery() {
        reject_after(
            &tcp(0x12, &[], 20, 7),
            &[CAPTURED_PADDING.to_vec(), tcp_data(&data())].concat(),
        );
    }

    #[test]
    fn too_short_tcp_header_is_not_accepted_as_a_padding_recovery_target() {
        let mut invalid = tcp_data(&data());
        invalid[28] = 0x30;
        reject_after(&syn_ack(), &[CAPTURED_PADDING.to_vec(), invalid].concat());
    }

    #[test]
    fn tcp_header_beyond_declared_length_is_not_accepted_as_a_padding_recovery_target() {
        let mut invalid = syn_ack();
        invalid[28] = 0xf0;
        reject_after(&syn_ack(), &[CAPTURED_PADDING.to_vec(), invalid].concat());
    }

    #[test]
    fn overlarge_next_frame_is_not_accepted_as_a_padding_recovery_target() {
        let mut invalid = syn_ack();
        put_u32(&mut invalid, 4, 65_537);
        reject_after(&version(), &[CAPTURED_PADDING.to_vec(), invalid].concat());
    }

    #[test]
    fn invalid_normal_tcp_length_still_fails_immediately() {
        let mut invalid = syn_ack()[..16].to_vec();
        put_u32(&mut invalid, 4, 6);
        reject_after(&version(), &invalid);
    }

    #[test]
    fn arbitrary_leading_junk_does_not_trigger_resynchronization() {
        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(&[CAPTURED_PADDING.to_vec(), tcp_data(&data())].concat());
        assert_protocol_failure(&mut buffer);
    }

    #[test]
    fn eight_padding_bytes_are_not_scanned_for_a_next_frame() {
        reject_after(
            &syn_ack(),
            &[ZERO_PADDING.to_vec(), CAPTURED_PADDING.to_vec(), tcp_data(&data())].concat(),
        );
    }

    #[test]
    fn payload_reply_padding_works_across_every_transfer_split() {
        assert_every_split_preserves_frames(&tcp_data(&data()), &REPORTED_PADDING, &tcp_data(&data()));
    }

    #[test]
    fn payload_free_ack_padding_works_across_every_transfer_split() {
        assert_every_split_preserves_frames(&tcp_flags(0x10), &REPORTED_PADDING, &tcp_data(&data()));
    }

    #[test]
    fn syn_ack_with_data_allows_bounded_padding_recovery() {
        assert_every_split_preserves_frames(
            &tcp(0x12, &data(), 20, CAPTURED_REPLY_MAGIC),
            &REPORTED_PADDING,
            &tcp_data(&data()),
        );
    }

    #[test]
    fn payload_reply_with_tcp_options_allows_bounded_padding_recovery() {
        assert_every_split_preserves_frames(
            &tcp(0x10, &data(), 24, CAPTURED_REPLY_MAGIC),
            &REPORTED_PADDING,
            &tcp(0x10, &data(), 24, CAPTURED_REPLY_MAGIC),
        );
    }

    #[test]
    fn reported_lockdown_reply_lengths_keep_all_payloads_across_every_transfer_split() {
        let mut last_payload: Vec<u8> = (0..918).map(|i| (i % 239) as u8).collect();
        let embedded = [CAPTURED_PADDING.to_vec(), syn_ack()].concat();
        last_payload[100..100 + embedded.len()].copy_from_slice(&embedded);
        let first_data: Vec<u8> = (0..4).collect();
        let second_data: Vec<u8> = (0..360).map(|i| (i % 251) as u8).collect();
        let replies = vec![
            version(),
            syn_ack(),
            tcp_data(&first_data),
            tcp_data(&second_data),
            tcp_data(&last_payload),
        ];
        let mut wire = replies[0].clone();
        for next in &replies[1..] {
            wire.extend_from_slice(&REPORTED_PADDING);
            wire.extend_from_slice(next);
        }
        assert_every_split_preserves_all(&replies, &wire);
    }

    #[test]
    fn data_reply_trailer_and_incomplete_next_frame_remain_buffered() {
        let mut buffer = after(&tcp_data(&data()));
        buffer.append(&REPORTED_PADDING);
        for _ in 0..10 {
            assert!(buffer.take_frame().unwrap().is_none());
        }
        assert_eq!(4, buffer.buffered_bytes());
        let next = tcp_data(&data());
        for byte in &next {
            buffer.append(&[*byte]);
            if buffer.buffered_bytes() < next.len() {
                assert!(buffer.take_frame().unwrap().is_none());
            }
        }
        assert_eq!(next[16..], buffer.take_frame().unwrap().unwrap().payload);
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn unknown_previous_protocol_does_not_enable_padding_recovery() {
        reject_after(
            &mux_default(73, &data()),
            &[REPORTED_PADDING.to_vec(), tcp_data(&data())].concat(),
        );
    }

    #[test]
    fn truncated_previous_tcp_header_does_not_enable_padding_recovery() {
        reject_after(
            &mux_default(6, &[0; 19]),
            &[REPORTED_PADDING.to_vec(), tcp_data(&data())].concat(),
        );
    }

    #[test]
    fn invalid_previous_tcp_data_offset_does_not_enable_padding_recovery() {
        for offset in [0x30u8, 0xf0] {
            let mut invalid = tcp_data(&data());
            invalid[28] = offset;
            reject_after(&invalid, &[REPORTED_PADDING.to_vec(), tcp_data(&data())].concat());
        }
    }

    #[test]
    fn zero_previous_tcp_ports_do_not_enable_padding_recovery() {
        for port in [16usize, 18] {
            let mut invalid = tcp_data(&data());
            invalid[port] = 0;
            invalid[port + 1] = 0;
            reject_after(&invalid, &[REPORTED_PADDING.to_vec(), tcp_data(&data())].concat());
        }
    }

    #[test]
    fn malformed_following_data_reply_is_not_recovered_after_a_payload_reply() {
        let previous = tcp_data(&data());
        reject_after(
            &previous,
            &[REPORTED_PADDING.to_vec(), tcp(0x10, &data(), 20, FEEDFACE)].concat(),
        );
        let mut short_offset = tcp_data(&data());
        short_offset[28] = 0x30;
        reject_after(&previous, &[REPORTED_PADDING.to_vec(), short_offset].concat());
        let mut zero_port = tcp_data(&data());
        zero_port[16] = 0;
        zero_port[17] = 0;
        reject_after(&previous, &[REPORTED_PADDING.to_vec(), zero_port].concat());
        reject_after(
            &previous,
            &[ZERO_PADDING.to_vec(), CAPTURED_PADDING.to_vec(), tcp_data(&data())].concat(),
        );
    }

    #[test]
    fn plausible_offset_zero_length_is_never_scanned_for_padding() {
        let mut buffer = after(&tcp_data(&data()));
        let suffix = [ZERO_PADDING.to_vec(), REPORTED_PADDING.to_vec(), tcp_data(&data())].concat();
        buffer.append(&suffix);
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(suffix.len(), buffer.buffered_bytes());
    }

    #[test]
    fn non_version_two_reply_does_not_enable_padding_recovery() {
        let mut invalid_version = version();
        put_u32(&mut invalid_version, 8, 1);
        reject_after(
            &invalid_version,
            &[CAPTURED_PADDING.to_vec(), tcp_data(&data())].concat(),
        );
    }

    #[test]
    fn invalid_length_without_an_eligible_reply_still_fails() {
        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(&[0u8; 16]);
        assert_protocol_failure(&mut buffer);
    }

    #[test]
    fn a_maximum_size_data_frame_remains_intact() {
        let payload: Vec<u8> = (0..65_536 - 36).map(|i| (i % 251) as u8).collect();
        let next = tcp_data(&payload);
        let mut buffer = after(&version());
        buffer.append(&[ZERO_PADDING.to_vec(), next[0..25].to_vec()].concat());
        assert!(buffer.take_frame().unwrap().is_none());
        buffer.append(&next[25..]);
        let frame = buffer.take_frame().unwrap().unwrap();
        assert_eq!(65_536, frame.length);
        assert_eq!(payload, frame.payload[20..]);
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn padding_diagnostics_are_capped_and_contain_only_framing_metadata() {
        let reports = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = reports.clone();
        let mut buffer =
            UsbMuxFrameBuffer::new(Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_string())));
        for _ in 0..10 {
            buffer.append(&[syn_ack(), CAPTURED_PADDING.to_vec(), tcp_data(&data())].concat());
            buffer.take_frame().unwrap();
            buffer.take_frame().unwrap();
        }
        let reports = reports.lock().unwrap();
        assert_eq!(4, reports.len());
        assert!(
            reports
                .iter()
                .all(|r| r.starts_with("USBMUX optional reply padding skipped bytes=4 "))
        );
        assert!(
            reports
                .iter()
                .all(|r| !r.contains("mCon") && !r.contains("private-sample") && !r.contains("62078"))
        );
    }

    #[test]
    fn a_diagnostic_callback_failure_does_not_break_framing() {
        let mut buffer = UsbMuxFrameBuffer::new(Arc::new(|_: &str| panic!("logger unavailable")));
        buffer.append(&[version(), ZERO_PADDING.to_vec(), tcp_data(&data())].concat());
        buffer.take_frame().unwrap();
        assert_eq!(
            data(),
            buffer.take_frame().unwrap().unwrap().payload[20..20 + data().len()]
        );
    }

    #[test]
    fn captured_protocol_one_boundary_works_across_every_transfer_split() {
        let tcp_transfer = captured_tcp_transfer();
        let diagnostic_transfer = captured_diagnostic_transfer();
        assert_eq!(187, tcp_transfer.len());
        assert_eq!(73, diagnostic_transfer.len());
        assert_every_split_preserves_frames(&tcp_transfer[0..183], &tcp_transfer[183..187], &captured_diagnostic());

        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(&[tcp_transfer, diagnostic_transfer].concat());
        assert_eq!(6, buffer.take_frame().unwrap().unwrap().protocol);
        let diagnostic = buffer.take_frame().unwrap().unwrap();
        assert_eq!(1, diagnostic.protocol);
        assert_eq!(69, diagnostic.length);
        assert_eq!(0x0185, diagnostic.sequence);
        assert_eq!(captured_diagnostic()[16..69], diagnostic.payload);
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(4, buffer.buffered_bytes());
    }

    #[test]
    fn diagnostic_trailers_keep_repeated_diagnostics_and_following_tcp_across_every_split() {
        let following = tcp_data(&[data(), captured_diagnostic_transfer(), data()].concat());
        let tcp_transfer = captured_tcp_transfer();
        let frames = vec![
            tcp_transfer[0..183].to_vec(),
            captured_diagnostic(),
            second_captured_diagnostic(),
            following.clone(),
        ];
        let wire = [
            tcp_transfer,
            captured_diagnostic_transfer(),
            second_captured_diagnostic_transfer(),
            following,
        ]
        .concat();
        assert_every_split_preserves_all(&frames, &wire);
    }

    #[test]
    fn incomplete_diagnostic_does_not_consume_trailer_or_any_payload_bytes() {
        let reports = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = reports.clone();
        let mut buffer =
            UsbMuxFrameBuffer::new(Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_string())));
        buffer.append(&captured_tcp_transfer());
        buffer.take_frame().unwrap();
        let diagnostic = captured_diagnostic();
        for (index, byte) in diagnostic.iter().enumerate() {
            buffer.append(&[*byte]);
            if index < diagnostic.len() - 1 {
                for _ in 0..3 {
                    assert!(buffer.take_frame().unwrap().is_none());
                }
                assert_eq!(index + 1 + 4, buffer.buffered_bytes());
                assert!(reports.lock().unwrap().is_empty());
            }
        }
        assert_eq!(diagnostic[16..69], buffer.take_frame().unwrap().unwrap().payload);
        assert_eq!(0, buffer.buffered_bytes());
        assert_eq!(1, reports.lock().unwrap().len());
    }

    #[test]
    fn malformed_diagnostics_do_not_qualify_as_recovery_targets() {
        let mut wrong_magic = captured_diagnostic();
        put_u32(&mut wrong_magic, 8, FEEDFACE);
        let mut wrong_subtype = captured_diagnostic();
        wrong_subtype[16] = 3;
        let mut control_byte = captured_diagnostic();
        control_byte[25] = 0;
        let mut non_ascii = captured_diagnostic();
        non_ascii[25] = 0x80;
        let mut overlarge = captured_diagnostic();
        put_u32(&mut overlarge, 4, 16 + 1_025);
        for invalid in [
            wrong_magic,
            wrong_subtype,
            control_byte,
            non_ascii,
            overlarge,
            mux_default(1, &[]),
            mux_default(1, &[4]),
        ] {
            reject_after(&tcp_data(&data()), &[REPORTED_PADDING.to_vec(), invalid].concat());
        }
    }

    #[test]
    fn malformed_previous_diagnostics_do_not_enable_trailer_recovery() {
        let mut wrong_magic = captured_diagnostic();
        put_u32(&mut wrong_magic, 8, 7);
        let mut wrong_subtype = captured_diagnostic();
        wrong_subtype[16] = 3;
        let mut control_byte = captured_diagnostic();
        control_byte[25] = 0;
        let mut oversized_text = vec![4u8];
        oversized_text.extend_from_slice(&[0x41; 1_024]);
        for invalid in [
            wrong_magic,
            wrong_subtype,
            control_byte,
            mux_default(1, &[4]),
            mux_default(1, &oversized_text),
        ] {
            reject_after(&invalid, &[REPORTED_PADDING.to_vec(), tcp_data(&data())].concat());
        }
    }

    #[test]
    fn diagnostic_recovery_still_needs_an_eligible_previous_reply_and_exactly_four_bytes() {
        reject_after(
            &mux_default(73, &data()),
            &[REPORTED_PADDING.to_vec(), captured_diagnostic()].concat(),
        );
        reject_after(
            &tcp_data(&data()),
            &[ZERO_PADDING.to_vec(), CAPTURED_PADDING.to_vec(), captured_diagnostic()].concat(),
        );
        reject_after(
            &captured_diagnostic(),
            &[REPORTED_PADDING.to_vec(), mux_default(7, &[0; 20])].concat(),
        );
        let mut buffer = UsbMuxFrameBuffer::default();
        buffer.append(&[REPORTED_PADDING.to_vec(), captured_diagnostic()].concat());
        assert_protocol_failure(&mut buffer);
    }

    #[test]
    fn normal_protocol_one_payload_is_preserved_without_recovery_validation() {
        let payload = [vec![0, 0x80], captured_diagnostic_transfer(), syn_ack()].concat();
        let normal = mux(1, &payload, 9);
        let mut buffer = after(&tcp_data(&data()));
        buffer.append(&[normal, tcp_data(&data())].concat());
        assert_eq!(payload, buffer.take_frame().unwrap().unwrap().payload);
        assert_eq!(
            tcp_data(&data())[16..16 + 20 + data().len()],
            buffer.take_frame().unwrap().unwrap().payload
        );
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn maximum_bounded_diagnostic_preserves_all_text_and_following_payload() {
        let mut text = vec![4u8];
        text.extend_from_slice(&[0x41; 1_023]);
        let maximum = mux_default(1, &text);
        let mut buffer = after(&tcp_data(&data()));
        buffer.append(
            &[
                REPORTED_PADDING.to_vec(),
                maximum,
                REPORTED_PADDING.to_vec(),
                tcp_data(&data()),
            ]
            .concat(),
        );
        assert_eq!(text, buffer.take_frame().unwrap().unwrap().payload);
        assert_eq!(
            data(),
            buffer.take_frame().unwrap().unwrap().payload[20..20 + data().len()]
        );
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn diagnostic_padding_reports_only_framing_metadata() {
        let reports = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = reports.clone();
        let mut buffer =
            UsbMuxFrameBuffer::new(Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_string())));
        buffer.append(
            &[
                captured_tcp_transfer(),
                captured_diagnostic_transfer(),
                tcp_data(&data()),
            ]
            .concat(),
        );
        for _ in 0..3 {
            buffer.take_frame().unwrap();
        }
        let reports = reports.lock().unwrap();
        assert_eq!(2, reports.len());
        assert!(reports[0].contains("nextProtocol=1 nextLength=69"));
        assert!(
            reports
                .iter()
                .all(|r| !r.contains("detected") && !r.contains("Expected") && !r.contains("received"))
        );
    }

    #[test]
    fn a_version_reply_after_a_trailer_works_across_every_transfer_split() {
        assert_every_split_preserves_frames(&version(), &ZERO_PADDING, &version());
        assert_every_split_preserves_frames(&syn_ack(), &CAPTURED_PADDING, &version());
    }

    #[test]
    fn the_reported_version_transfer_after_a_leftover_trailer_is_read() {
        let mut buffer = after(&version());
        buffer.append(&ZERO_PADDING);
        assert!(buffer.take_frame().unwrap().is_none());
        buffer.append(&[version(), ZERO_PADDING.to_vec()].concat());
        assert_eq!(28, buffer.buffered_bytes());
        let second = buffer.take_frame().unwrap().unwrap();
        assert_eq!(0, second.protocol);
        assert_eq!(20, second.length);
        assert!(buffer.take_frame().unwrap().is_none());
        assert_eq!(4, buffer.buffered_bytes());
        buffer.append(&tcp_data(&data()));
        assert_eq!(
            data(),
            buffer.take_frame().unwrap().unwrap().payload[20..20 + data().len()]
        );
        assert_eq!(0, buffer.buffered_bytes());
    }

    #[test]
    fn only_an_exact_version_header_qualifies_after_a_trailer() {
        let mut wrong_version = version();
        put_u32(&mut wrong_version, 8, 1);
        reject_after(&version(), &[ZERO_PADDING.to_vec(), wrong_version].concat());
        reject_after(&version(), &[ZERO_PADDING.to_vec(), mux(0, &[0; 8], 2)].concat());
        reject_after(
            &syn_ack(),
            &[
                CAPTURED_PADDING.to_vec(),
                mux(0, &[0x49, 0x28, 0x73, 0], CAPTURED_REPLY_MAGIC),
            ]
            .concat(),
        );
    }
}
