// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/Ch341I2cTransport.kt).

use std::{thread, time::Duration};

use parking_lot::Mutex;

use super::encoder::{Ch341I2cSpeed, Ch341I2cStreamEncoder, START, STOP, STREAM_END};
use crate::{I2cError, I2cTransport};

const I2C_TRANSACTION_OVERHEAD_BYTES: u64 = 8;
const BITS_PER_I2C_BYTE: u64 = 9;
const MILLIS_PER_SECOND: u64 = 1_000;
const TRANSFER_MARGIN_MILLIS: u64 = 1_000;
const SET_MIN: u8 = 0x60;
const SET_MAX: u8 = 0x63;
const WRITE_MIN: u8 = 0x80;
const WRITE_MAX: u8 = 0xbf;
const READ_MIN: u8 = 0xc0;
const READ_MAX: u8 = 0xff;
const LENGTH_MASK: u8 = 0x3f;
const ACK_BIT: u8 = 0x80;
const MAX_USB_PACKET_BYTES: usize = 32;
const SELECT_TO_READ_GAP_MILLIS: u64 = 5;
const RESPONSE_QUIET_MILLIS: u64 = 25;
const UIO_STREAM: u8 = 0xab;
const UIO_OUT: u8 = 0x80;
const UIO_DIR: u8 = 0x40;
const UIO_END: u8 = 0x20;
const MFI_RESET_STARTUP_MILLIS: u64 = 11;

pub trait Ch341Pipe: Send + Sync {
    /// Sends all bytes or returns an error.
    fn bulk_out(&self, data: &[u8], timeout_millis: u64) -> Result<(), I2cError>;

    /// Receives up to `max` bytes. A timeout can be reported as `Ok(None)`.
    fn bulk_in(&self, max: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, I2cError>;
}

pub struct Ch341I2cTransport<P: Ch341Pipe> {
    pipe: Mutex<P>,
    speed: Ch341I2cSpeed,
    timeout_millis: u64,
}

impl<P: Ch341Pipe> Ch341I2cTransport<P> {
    pub const DEFAULT_TIMEOUT_MILLIS: u64 = 1_000;
    pub const MFI_RESET_LOW_MILLIS: u64 = 10;

    pub fn new(pipe: P, speed: Ch341I2cSpeed, timeout_millis: u64) -> Result<Self, I2cError> {
        if timeout_millis == 0 {
            return Err(I2cError::InvalidRequest("timeoutMillis must be positive".into()));
        }
        Ok(Self {
            pipe: Mutex::new(pipe),
            speed,
            timeout_millis,
        })
    }

    /// Pulses D0 through D5 low. Driving reset high selects coprocessor address 0x11.
    /// Use release mode if the board's pull-up sets the idle level.
    pub fn pulse_active_low_reset(&self, gpio: u8, low_millis: u64, drive_high: bool) -> Result<(), I2cError> {
        if gpio > 5 {
            return Err(I2cError::InvalidRequest("CH341 output GPIO must be D0..D5".into()));
        }
        if low_millis == 0 {
            return Err(I2cError::InvalidRequest("reset pulse must be positive".into()));
        }

        let pin_mask = 1 << gpio;
        let drive_low_stream = [UIO_STREAM, UIO_OUT, UIO_DIR | pin_mask, UIO_END];
        let release_mask = if drive_high { pin_mask } else { 0 };
        let release_stream = [UIO_STREAM, UIO_OUT | release_mask, UIO_DIR | release_mask, UIO_END];

        let pipe = self.pipe.lock();
        pipe.bulk_out(&drive_low_stream, self.timeout_millis)?;
        thread::sleep(Duration::from_millis(low_millis));
        pipe.bulk_out(&release_stream, self.timeout_millis)?;
        thread::sleep(Duration::from_millis(MFI_RESET_STARTUP_MILLIS));
        Ok(())
    }

    fn minimum_transfer_timeout_millis(&self, write_length: usize, read_length: usize) -> u64 {
        let i2c_bytes = write_length as u64 + read_length as u64 + I2C_TRANSACTION_OVERHEAD_BYTES;
        let wire_millis = (i2c_bytes * BITS_PER_I2C_BYTE * MILLIS_PER_SECOND).div_ceil(self.speed.bits_per_second());
        (wire_millis + TRANSFER_MARGIN_MILLIS).min(i32::MAX as u64)
    }
}

impl<P: Ch341Pipe> I2cTransport for Ch341I2cTransport<P> {
    fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
        let stream = Ch341I2cStreamEncoder::transaction(address_7bit, write_data, read_length)?;
        let transaction_timeout_millis = self
            .timeout_millis
            .max(self.minimum_transfer_timeout_millis(write_data.len(), read_length));

        let pipe = self.pipe.lock();
        pipe.bulk_out(&Ch341I2cStreamEncoder::configuration(self.speed), self.timeout_millis)?;
        if write_data.is_empty() && read_length > 0 {
            // The 2.0C chip can NACK the read address if START follows the previous STOP too soon.
            thread::sleep(Duration::from_millis(SELECT_TO_READ_GAP_MILLIS));
        }

        let mut response = Vec::with_capacity(read_length);
        for segment in stream.chunks(Ch341I2cStreamEncoder::MAX_STREAM_PACKET_BYTES) {
            pipe.bulk_out(segment, transaction_timeout_millis)?;
            let (written_bytes, data_bytes) = instruction_lengths(segment)?;
            if written_bytes + data_bytes == 0 {
                continue;
            }

            let allow_empty = data_bytes == 0;
            let first_packet_millis = if allow_empty {
                RESPONSE_QUIET_MILLIS.min(transaction_timeout_millis)
            } else {
                transaction_timeout_millis
            };
            let received = bulk_read_at_most(&*pipe, written_bytes + data_bytes, first_packet_millis, allow_empty)?;
            if received.len() < data_bytes {
                return Err(I2cError::DeviceUnavailable(format!(
                    "CH341 stream packet answered {} bytes; expected {data_bytes} data bytes",
                    received.len()
                )));
            }
            // Firmware may omit status bytes, so the read data is aligned to the end.
            let (status, data) = received.split_at(received.len() - data_bytes);
            for (offset, &byte) in status.iter().enumerate() {
                if byte & ACK_BIT != 0 {
                    return Err(I2cError::Nack(format!(
                        "CH341 reported an I2C NACK on byte {offset} of this stream packet"
                    )));
                }
            }
            response.extend_from_slice(data);
        }
        if response.len() != read_length {
            return Err(I2cError::Protocol(format!(
                "CH341 transaction returned {} bytes; expected {read_length}",
                response.len()
            )));
        }
        Ok(response)
    }
}

fn bulk_read_at_most(
    pipe: &impl Ch341Pipe,
    max_length: usize,
    first_packet_millis: u64,
    allow_empty: bool,
) -> Result<Vec<u8>, I2cError> {
    let mut received = Vec::with_capacity(max_length);
    while received.len() < max_length {
        // A full USB packet does not finish a larger read. Request at most one packet so a
        // timeout waiting for the rest of the answer cannot consume data that already arrived.
        let packet_length = (max_length - received.len()).min(MAX_USB_PACKET_BYTES);
        let timeout_millis = if received.is_empty() {
            first_packet_millis
        } else {
            RESPONSE_QUIET_MILLIS
        };
        let fatal = received.is_empty() && !allow_empty;
        match pipe.bulk_in(packet_length, timeout_millis) {
            Ok(Some(packet)) if !packet.is_empty() => {
                if packet.len() > packet_length {
                    return Err(I2cError::Protocol(format!(
                        "CH341 bulk read returned {} bytes; requested {packet_length}",
                        packet.len()
                    )));
                }
                received.extend(packet);
            }
            Ok(Some(_)) if fatal => {
                return Err(I2cError::DeviceUnavailable("CH341 bulk read returned no data".into()));
            }
            Ok(None) if fatal => {
                return Err(I2cError::DeviceUnavailable(
                    "CH341 bulk read failed or timed out".into(),
                ));
            }
            Ok(_) => break,
            Err(I2cError::DeviceUnavailable(_) | I2cError::TimedOut(_)) if !fatal => break,
            Err(error) => return Err(error),
        }
    }
    Ok(received)
}

fn instruction_lengths(segment: &[u8]) -> Result<(usize, usize), I2cError> {
    let mut index = 1;
    let mut written_bytes = 0;
    let mut data_bytes = 0;
    while let Some(&command) = segment.get(index) {
        index += 1;
        let encoded = command & LENGTH_MASK;
        let length = usize::from(encoded.max(1));
        match command {
            STREAM_END => break,
            START | STOP | SET_MIN..=SET_MAX => {}
            WRITE_MIN..=WRITE_MAX => {
                if encoded == 0 {
                    written_bytes += length;
                }
                index += length;
            }
            READ_MIN..=READ_MAX => data_bytes += length,
            _ => {
                return Err(I2cError::Protocol(format!(
                    "Unexpected CH341 I2C stream command 0x{command:x}"
                )));
            }
        }
        if index > segment.len() {
            return Err(I2cError::Protocol("Truncated CH341 I2C stream command".into()));
        }
    }
    Ok((written_bytes, data_bytes))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    enum Transfer {
        Out(Vec<u8>, u64),
        In(usize, u64, Option<Vec<u8>>),
    }

    struct FakePipe(Mutex<VecDeque<Transfer>>);

    impl Ch341Pipe for FakePipe {
        fn bulk_out(&self, data: &[u8], timeout_millis: u64) -> Result<(), I2cError> {
            let Some(Transfer::Out(expected_data, expected_timeout)) = self.0.lock().pop_front() else {
                panic!("unexpected USB bulk out");
            };
            assert_eq!(data, expected_data);
            assert_eq!(timeout_millis, expected_timeout);
            Ok(())
        }

        fn bulk_in(&self, max: usize, timeout_millis: u64) -> Result<Option<Vec<u8>>, I2cError> {
            let Some(Transfer::In(expected_max, expected_timeout, response)) = self.0.lock().pop_front() else {
                panic!("unexpected USB bulk in");
            };
            assert_eq!(max, expected_max);
            assert_eq!(timeout_millis, expected_timeout);
            Ok(response)
        }
    }

    #[test]
    fn reads_register_over_ch341_pipe() {
        let pipe = FakePipe(Mutex::new(VecDeque::from([
            Transfer::Out(vec![0xaa, 0x61, 0x00], 1_000),
            Transfer::Out(
                vec![
                    0xaa, 0x74, 0x80, 0x22, 0x80, 0x30, 0x74, 0x80, 0x23, 0xc1, 0xc0, 0x75, 0x00,
                ],
                1_001,
            ),
            Transfer::In(5, 1_001, Some(vec![0x00, 0x92])),
            Transfer::In(3, 25, Some(vec![0x34])),
            Transfer::In(2, 25, None),
        ])));
        let transport = Ch341I2cTransport::new(pipe, Ch341I2cSpeed::Khz100, 1_000).unwrap();

        assert_eq!(transport.transaction(0x11, &[0x30], 2).unwrap(), [0x92, 0x34]);
        assert!(transport.pipe.lock().0.lock().is_empty());
    }
}
