// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Ch341I2cStreamEncoder.kt).

use crate::I2cError;

const STREAM_START: u8 = 0xaa;
pub(super) const START: u8 = 0x74;
const WRITE: u8 = 0x80;
const READ: u8 = 0xc0;
pub(super) const STOP: u8 = 0x75;
pub(super) const STREAM_END: u8 = 0x00;
const STREAM_END_BYTES: usize = 1;
const STOP_AND_END_BYTES: usize = 2;
const START_AND_ADDRESS_BYTES: usize = 3;
const MAX_WRITE_COMMAND_BYTES: usize = 0x3f;
const MAX_READ_BLOCK_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ch341I2cSpeed {
    Khz20,
    #[default]
    Khz100,
    Khz400,
    Khz750,
}

impl Ch341I2cSpeed {
    fn command(self) -> u8 {
        match self {
            Self::Khz20 => 0x60,
            Self::Khz100 => 0x61,
            Self::Khz400 => 0x62,
            Self::Khz750 => 0x63,
        }
    }

    pub(super) fn bits_per_second(self) -> u64 {
        match self {
            Self::Khz20 => 20_000,
            Self::Khz100 => 100_000,
            Self::Khz400 => 400_000,
            Self::Khz750 => 750_000,
        }
    }
}

pub struct Ch341I2cStreamEncoder;

impl Ch341I2cStreamEncoder {
    pub const MAX_STREAM_PACKET_BYTES: usize = 32;
    pub const MAX_TRANSACTION_DATA_BYTES: usize = 0xffff;
    pub const MAX_READ_BYTES: usize = Self::MAX_TRANSACTION_DATA_BYTES;

    pub fn configuration(speed: Ch341I2cSpeed) -> Vec<u8> {
        vec![STREAM_START, speed.command(), STREAM_END]
    }

    pub fn transaction(address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
        Self::validate_request(address_7bit, write_data.len(), read_length)?;
        if let Some(stream) = Self::legacy_transaction(address_7bit, write_data, read_length) {
            return Ok(stream);
        }

        let mut stream = SegmentedStream::new();
        if !write_data.is_empty() {
            stream.start_and_write(address_byte(address_7bit, false), write_data);
        }
        if read_length > 0 {
            stream.start_and_write(address_byte(address_7bit, true), &[]);
            stream.read(read_length);
        }
        Ok(stream.finish())
    }

    fn legacy_transaction(address_7bit: u8, write_data: &[u8], read_length: usize) -> Option<Vec<u8>> {
        if read_length > MAX_READ_BLOCK_BYTES || write_data.len() + 1 > MAX_WRITE_COMMAND_BYTES {
            return None;
        }

        let mut bytes = Vec::with_capacity(Self::MAX_STREAM_PACKET_BYTES);
        bytes.push(STREAM_START);
        if !write_data.is_empty() {
            bytes.extend([START, WRITE, address_byte(address_7bit, false)]);
            for &value in write_data {
                bytes.extend([WRITE, value]);
            }
        }
        if read_length > 0 {
            bytes.extend([START, WRITE, address_byte(address_7bit, true)]);
            if read_length > 1 {
                bytes.push(READ + (read_length - 1) as u8);
            }
            bytes.push(READ);
        }
        bytes.extend([STOP, STREAM_END]);
        (bytes.len() <= Self::MAX_STREAM_PACKET_BYTES).then_some(bytes)
    }

    fn validate_request(address_7bit: u8, write_length: usize, read_length: usize) -> Result<(), I2cError> {
        if address_7bit > 0x7f {
            return Err(I2cError::InvalidRequest("I2C address must be a 7-bit value".into()));
        }
        if write_length == 0 && read_length == 0 {
            return Err(I2cError::InvalidRequest(
                "I2C transaction must read or write data".into(),
            ));
        }
        if write_length > Self::MAX_TRANSACTION_DATA_BYTES || read_length > Self::MAX_TRANSACTION_DATA_BYTES {
            return Err(I2cError::InvalidRequest(format!(
                "CH341 transactions support at most {} bytes per read or write",
                Self::MAX_TRANSACTION_DATA_BYTES
            )));
        }
        Ok(())
    }
}

fn address_byte(address_7bit: u8, read: bool) -> u8 {
    (address_7bit << 1) | u8::from(read)
}

struct SegmentedStream {
    result: Vec<u8>,
    segment: Vec<u8>,
}

impl SegmentedStream {
    fn new() -> Self {
        let mut segment = Vec::with_capacity(Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES);
        segment.push(STREAM_START);
        Self {
            result: Vec::new(),
            segment,
        }
    }

    fn start_and_write(&mut self, address: u8, data: &[u8]) {
        if self.segment.len() + START_AND_ADDRESS_BYTES + STREAM_END_BYTES
            > Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES
        {
            self.finish_intermediate();
        }
        self.segment.push(START);
        self.write(address, data);
    }

    fn write(&mut self, address: u8, data: &[u8]) {
        if data.is_empty() {
            // The batched address command suppresses the status byte for a segmented read.
            self.command(&[WRITE + 1, address]);
            return;
        }
        // Bare write commands return one ACK/NACK status byte each.
        self.command(&[WRITE, address]);
        for &value in data {
            self.command(&[WRITE, value]);
        }
    }

    fn read(&mut self, length: usize) {
        let mut remaining = length;
        while remaining > MAX_READ_BLOCK_BYTES {
            self.command(&[READ + MAX_READ_BLOCK_BYTES as u8]);
            self.finish_intermediate();
            remaining -= MAX_READ_BLOCK_BYTES;
        }
        if remaining > 1 {
            self.command(&[READ + (remaining - 1) as u8]);
        }
        self.command(&[READ]);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.segment.len() + STOP_AND_END_BYTES > Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES {
            self.finish_intermediate();
        }
        self.segment.extend([STOP, STREAM_END]);
        self.result.extend(self.segment);
        self.result
    }

    fn command(&mut self, bytes: &[u8]) {
        if self.segment.len() + bytes.len() + STREAM_END_BYTES > Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES {
            self.finish_intermediate();
        }
        self.segment.extend_from_slice(bytes);
    }

    fn finish_intermediate(&mut self) {
        // End the CH341 packet while leaving the I2C transaction active.
        self.segment.push(STREAM_END);
        self.segment.resize(Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES, 0);
        self.result.append(&mut self.segment);
        self.segment.push(STREAM_START);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::Ch341I2cStreamEncoder;

    #[test]
    fn encodes_write_read_with_repeated_start_and_final_read_nack() {
        assert_eq!(
            Ch341I2cStreamEncoder::transaction(0x11, &[0x30], 2).unwrap(),
            [
                0xaa, 0x74, 0x80, 0x22, 0x80, 0x30, 0x74, 0x80, 0x23, 0xc1, 0xc0, 0x75, 0x00
            ]
        );
    }

    #[test]
    fn encodes_maximum_pure_read_with_only_final_nack_and_stop() {
        let stream = Ch341I2cStreamEncoder::transaction(0x11, &[], Ch341I2cStreamEncoder::MAX_READ_BYTES).unwrap();

        assert_eq!(stream.iter().filter(|&&byte| byte == 0x75).count(), 1);
        assert_eq!(stream[..4], [0xaa, 0x74, 0x81, 0x23]);
        assert_eq!(stream[stream.len() - 4..], [0xde, 0xc0, 0x75, 0x00]);
        assert!(
            !Ch341I2cStreamEncoder::transaction(0x11, &[0; 129], 0)
                .unwrap()
                .is_empty()
        );

        let packet_bytes = Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES;
        for offset in (0..stream.len() - packet_bytes).step_by(packet_bytes) {
            assert_eq!(stream[offset], 0xaa);
            assert_eq!(stream[offset + packet_bytes - 1], 0);
        }
        assert!(stream.len() > packet_bytes);
    }
}
