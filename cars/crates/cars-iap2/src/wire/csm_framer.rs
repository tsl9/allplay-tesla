// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/iap2/wire/Iap2CsmFramer.kt).

use super::parameter::{Iap2Frame, Iap2Parameter};
use crate::Iap2Error;

/// CSM is `0x4040 | u16 length | u16 messageId | body`, big-endian and without a checksum.
pub struct Iap2CsmFramer {
    receive: ReceiveBuffer,
}

impl Default for Iap2CsmFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl Iap2CsmFramer {
    pub const START: u16 = 0x4040;
    pub const HEADER_BYTES: usize = 6;
    pub const MIN_FRAME_BYTES: usize = Self::HEADER_BYTES;
    pub const MAX_FRAME_BYTES: usize = 0xffff;
    pub const MAX_BODY_BYTES: usize = Self::MAX_FRAME_BYTES - Self::HEADER_BYTES;
    pub const MAX_PARAM_BYTES: usize = 0xffff;
    pub const MAX_LINK_CHUNK_BYTES: usize = 65_525;

    pub fn new() -> Self {
        Self {
            receive: ReceiveBuffer::new(Self::MAX_FRAME_BYTES),
        }
    }

    pub fn offer(&mut self, chunk: &[u8]) -> Result<Vec<Iap2Frame>, Iap2Error> {
        if chunk.is_empty() {
            return Ok(Vec::new());
        }

        let mut frames = Vec::new();
        let mut offset = 0;
        while offset < chunk.len() {
            self.drain(&mut frames)?;
            let count = (chunk.len() - offset).min(self.receive.remaining_capacity());
            if count == 0 {
                return Err(Iap2Error::IllegalState(
                    "CSM receive buffer could not make progress".to_string(),
                ));
            }
            self.receive.append(&chunk[offset..offset + count])?;
            offset += count;
        }
        self.drain(&mut frames)?;
        Ok(frames)
    }

    fn drain(&mut self, frames: &mut Vec<Iap2Frame>) -> Result<(), Iap2Error> {
        loop {
            while self.receive.size() >= 2 && !self.receive.has_start() {
                self.receive.discard(1)?;
            }
            if self.receive.size() < Self::HEADER_BYTES {
                return Ok(());
            }

            let length = usize::from(self.receive.u16(2));
            if length < Self::HEADER_BYTES {
                self.receive.discard(1)?;
                continue;
            }
            if self.receive.size() < length {
                return Ok(());
            }

            let message_id = self.receive.u16(4);
            let payload = self.receive.copy_of_range(Self::HEADER_BYTES, length);
            self.receive.discard(length)?;
            frames.push(Iap2Frame::new(message_id, payload)?);
        }
    }

    pub fn encode_frame(message_id: u16, payload: &[u8]) -> Result<Vec<u8>, Iap2Error> {
        if payload.len() > Self::MAX_BODY_BYTES {
            return Err(Iap2Error::InvalidArgument(format!(
                "CSM payload exceeds {} bytes",
                Self::MAX_BODY_BYTES
            )));
        }
        let size = Self::HEADER_BYTES + payload.len();
        let mut frame = Vec::with_capacity(size);
        frame.extend_from_slice(&Self::START.to_be_bytes());
        frame.extend_from_slice(&(size as u16).to_be_bytes());
        frame.extend_from_slice(&message_id.to_be_bytes());
        frame.extend_from_slice(payload);
        Ok(frame)
    }

    pub fn encode_param(parameter_id: u16, payload: &[u8]) -> Result<Vec<u8>, Iap2Error> {
        let limit = Self::MAX_PARAM_BYTES - Iap2Parameter::HEADER_BYTES;
        if payload.len() > limit {
            return Err(Iap2Error::InvalidArgument(format!(
                "CSM parameter payload exceeds {limit} bytes"
            )));
        }
        let size = Iap2Parameter::HEADER_BYTES + payload.len();
        let mut parameter = Vec::with_capacity(size);
        parameter.extend_from_slice(&(size as u16).to_be_bytes());
        parameter.extend_from_slice(&parameter_id.to_be_bytes());
        parameter.extend_from_slice(payload);
        Ok(parameter)
    }

    pub fn split_for_link(frame: &Iap2Frame, link_chunk_size: usize) -> Result<Vec<Vec<u8>>, Iap2Error> {
        Self::split_encoded_for_link(&frame.encoded_frame()?, link_chunk_size)
    }

    pub fn split_encoded_for_link(complete_frame: &[u8], link_chunk_size: usize) -> Result<Vec<Vec<u8>>, Iap2Error> {
        if !(1..=Self::MAX_LINK_CHUNK_BYTES).contains(&link_chunk_size) {
            return Err(Iap2Error::InvalidArgument(format!(
                "iAP2 link chunk size must be in 1..{}",
                Self::MAX_LINK_CHUNK_BYTES
            )));
        }
        Self::require_complete_frame(complete_frame)?;
        Ok(complete_frame.chunks(link_chunk_size).map(<[u8]>::to_vec).collect())
    }

    fn require_complete_frame(frame: &[u8]) -> Result<(), Iap2Error> {
        if !(Self::MIN_FRAME_BYTES..=Self::MAX_FRAME_BYTES).contains(&frame.len()) {
            return Err(Iap2Error::InvalidArgument(
                "CSM frame size must be 6..65535".to_string(),
            ));
        }
        let start = u16::from_be_bytes([frame[0], frame[1]]);
        if start != Self::START {
            return Err(Iap2Error::InvalidArgument(
                "CSM frame must start with 0x4040".to_string(),
            ));
        }
        let length = usize::from(u16::from_be_bytes([frame[2], frame[3]]));
        if length != frame.len() {
            return Err(Iap2Error::InvalidArgument(
                "CSM frame length must equal its complete size".to_string(),
            ));
        }
        Ok(())
    }
}

struct ReceiveBuffer {
    maximum_size: usize,
    bytes: Vec<u8>,
    head: usize,
    tail: usize,
}

impl ReceiveBuffer {
    fn new(maximum_size: usize) -> Self {
        Self {
            maximum_size,
            bytes: vec![0; maximum_size],
            head: 0,
            tail: 0,
        }
    }

    fn size(&self) -> usize {
        self.tail - self.head
    }

    fn remaining_capacity(&mut self) -> usize {
        self.compact();
        self.maximum_size - self.tail
    }

    fn append(&mut self, source: &[u8]) -> Result<(), Iap2Error> {
        if source.len() > self.remaining_capacity() {
            return Err(Iap2Error::InvalidArgument(
                "CSM receive append exceeds the remaining capacity".to_string(),
            ));
        }
        self.bytes[self.tail..self.tail + source.len()].copy_from_slice(source);
        self.tail += source.len();
        Ok(())
    }

    fn discard(&mut self, count: usize) -> Result<(), Iap2Error> {
        if count > self.size() {
            return Err(Iap2Error::InvalidArgument(
                "CSM receive discard exceeds the buffered size".to_string(),
            ));
        }
        self.head += count;
        if self.head == self.tail {
            self.head = 0;
            self.tail = 0;
        }
        Ok(())
    }

    fn byte(&self, offset: usize) -> u8 {
        self.bytes.get(self.head + offset).copied().unwrap_or(0)
    }

    fn has_start(&self) -> bool {
        self.u16(0) == Iap2CsmFramer::START
    }

    fn u16(&self, offset: usize) -> u16 {
        u16::from_be_bytes([self.byte(offset), self.byte(offset + 1)])
    }

    fn copy_of_range(&self, from: usize, to: usize) -> Vec<u8> {
        self.bytes
            .get(self.head + from..self.head + to)
            .map(<[u8]>::to_vec)
            .unwrap_or_default()
    }

    fn compact(&mut self) {
        if self.head == 0 {
            return;
        }
        if self.head < self.tail {
            self.bytes.copy_within(self.head..self.tail, 0);
        }
        self.tail -= self.head;
        self.head = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u16, payload: &[u8]) -> Iap2Frame {
        Iap2Frame::new(id, payload.to_vec()).unwrap()
    }

    #[test]
    fn framer_accepts_fragmented_and_concatenated_frames() {
        let first = frame(0x4300, &[0, 4, 0, 0]);
        let second = frame(0x4301, &[0, 5, 0, 0, 1]);
        let mut bytes = first.encoded_frame().unwrap();
        bytes.extend(second.encoded_frame().unwrap());
        let mut framer = Iap2CsmFramer::new();

        assert!(framer.offer(&bytes[0..3]).unwrap().is_empty());
        assert_eq!(framer.offer(&bytes[3..]).unwrap(), vec![first, second]);
    }

    #[test]
    fn framer_skips_garbage_and_invalid_lengths() {
        let good = frame(0x1d00, &[]);
        let mut bytes = vec![0x00, 0x11, 0x40, 0x40, 0x00, 0x05, 0x99];
        bytes.extend(good.encoded_frame().unwrap());
        let mut framer = Iap2CsmFramer::new();

        assert_eq!(framer.offer(&bytes).unwrap(), vec![good]);
        assert!(framer.offer(&[]).unwrap().is_empty());
    }

    #[test]
    fn framer_handles_a_maximum_size_frame_in_small_chunks() {
        let big = frame(0x4301, &vec![7; Iap2CsmFramer::MAX_BODY_BYTES]);
        let bytes = big.encoded_frame().unwrap();
        let mut framer = Iap2CsmFramer::new();
        let mut frames = Vec::new();
        for chunk in bytes.chunks(4093) {
            frames.extend(framer.offer(chunk).unwrap());
        }
        assert_eq!(frames, vec![big]);
    }

    #[test]
    fn split_for_link_chunks_a_complete_frame() {
        let semantic = frame(0x4301, &[1, 2, 3, 4, 5]);
        let chunks = Iap2CsmFramer::split_for_link(&semantic, 4).unwrap();
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), vec![4, 4, 3]);
        assert_eq!(chunks.concat(), semantic.encoded_frame().unwrap());

        assert!(Iap2CsmFramer::split_encoded_for_link(&[0x40, 0x40, 0, 6, 0, 0], 0).is_err());
        assert!(
            Iap2CsmFramer::split_encoded_for_link(&[0x40, 0x40, 0, 6, 0, 0], Iap2CsmFramer::MAX_LINK_CHUNK_BYTES + 1)
                .is_err()
        );
        assert!(Iap2CsmFramer::split_encoded_for_link(&[0x40, 0x40, 0, 7, 0, 0], 8).is_err());
        assert!(Iap2CsmFramer::split_encoded_for_link(&[0x40, 0x41, 0, 6, 0, 0], 8).is_err());
        assert!(Iap2CsmFramer::split_encoded_for_link(&[0x40, 0x40, 0, 6], 8).is_err());
    }

    #[test]
    fn encode_frame_and_param_enforce_limits() {
        assert_eq!(
            Iap2CsmFramer::encode_frame(0x1d00, &[9]).unwrap(),
            vec![0x40, 0x40, 0, 7, 0x1d, 0x00, 9]
        );
        assert_eq!(Iap2CsmFramer::encode_param(3, &[9, 8]).unwrap(), vec![0, 6, 0, 3, 9, 8]);
        assert!(Iap2CsmFramer::encode_frame(1, &vec![0; Iap2CsmFramer::MAX_BODY_BYTES + 1]).is_err());
        assert!(Iap2CsmFramer::encode_param(1, &vec![0; Iap2CsmFramer::MAX_PARAM_BYTES - 3]).is_err());
    }
}
