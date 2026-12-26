// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/MfiAuthenticationClient.kt).

use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::{I2cError, I2cTransport, MfiAuthenticator, MfiError};

static COPROCESSOR_LOCK: Mutex<()> = Mutex::new(());

const MAX_REGISTER_READ_BYTES: usize = 65_525;
const PROTOCOL_MAJOR_REGISTER: u16 = 0x02;
const ERROR_REGISTER: u16 = 0x05;
const AUTH_CONTROL_STATUS_REGISTER: u16 = 0x10;
const RESPONSE_LENGTH_REGISTER: u16 = 0x11;
const RESPONSE_DATA_REGISTER: u16 = 0x12;
const CHALLENGE_LENGTH_REGISTER: u16 = 0x20;
const CHALLENGE_DATA_REGISTER: u16 = 0x21;
const CERTIFICATE_LENGTH_REGISTER: u16 = 0x30;
const CERTIFICATE_DATA_REGISTER: u16 = 0x31;
const CERTIFICATE_REGISTER_WINDOW_BYTES: usize = 128;
const AUTH_START_COMMAND: u8 = 0x01;
const AUTH_SUCCESS_STATUS: u8 = 0x10;
const MINIMUM_CHALLENGE_BYTES: usize = 1;
const MAXIMUM_CHALLENGE_BYTES: usize = 128;
const IO_RETRY_TIMEOUT_MILLIS: u64 = 2_000;
const IO_RETRY_DELAY_MICROS: u64 = 20_000;
const INITIAL_AUTH_DELAY_MILLIS: u64 = 10;
const AUTH_POLL_MILLIS: u64 = 10;
const AUTH_TIMEOUT_MILLIS: u64 = 3_000;

impl<T: I2cTransport + ?Sized> I2cTransport for &T {
    fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
        (*self).transaction(address_7bit, write_data, read_length)
    }
}

/// Blocking register client for one MFi authentication coprocessor.
pub struct MfiAuthenticationClient<T: I2cTransport> {
    transport: T,
    address_7bit: u8,
}

impl<T: I2cTransport> MfiAuthenticationClient<T> {
    pub fn new(transport: T, address_7bit: u8) -> Result<Self, MfiError> {
        if address_7bit > 0x7f {
            return Err(MfiError::InvalidData("address7Bit must be in 0x00..0x7f".into()));
        }
        Ok(Self {
            transport,
            address_7bit,
        })
    }

    pub fn address_7bit(&self) -> u8 {
        self.address_7bit
    }

    fn best_effort_error_code(&self) -> Result<Option<u8>, MfiError> {
        match Self::retry_io(|| self.select_register_once(ERROR_REGISTER)) {
            Ok(()) => {}
            Err(MfiError::I2c(_)) => return Ok(None),
            Err(error) => return Err(error),
        }

        let Ok(response) = self.transport.transaction(self.address_7bit, &[], 1) else {
            return Ok(None);
        };
        match response.as_slice() {
            [code] => Ok(Some(*code)),
            _ => Ok(None),
        }
    }

    fn read_unsigned_big_endian_short(&self, register: u16) -> Result<u16, MfiError> {
        let bytes = self.read_register(register, 2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn write_unsigned_big_endian_short(&self, register: u16, value: usize) -> Result<(), MfiError> {
        let value = u16::try_from(value).map_err(|_| MfiError::InvalidData("value must be in 0..65535".into()))?;
        self.write_register(register, &value.to_be_bytes())
    }

    fn read_byte(&self, register: u16) -> Result<u8, MfiError> {
        Ok(self.read_register(register, 1)?[0])
    }

    fn read_register(&self, register: u16, length: usize) -> Result<Vec<u8>, MfiError> {
        if !(1..=MAX_REGISTER_READ_BYTES).contains(&length) {
            return Err(MfiError::InvalidData(format!(
                "read length must be in 1..{MAX_REGISTER_READ_BYTES}"
            )));
        }
        Self::retry_io(|| {
            // A sleeping chip can NACK selection. Retry both transactions to avoid reading the old register.
            self.select_register_once(register)?;
            let result = self.transport.transaction(self.address_7bit, &[], length)?;
            if result.len() != length {
                return Err(MfiError::InvalidData(format!(
                    "Register 0x{register:x} returned {} bytes; expected {length}",
                    result.len()
                )));
            }
            Ok(result)
        })
    }

    fn select_register_once(&self, register: u16) -> Result<(), MfiError> {
        let result = self.transport.transaction(self.address_7bit, &[register as u8], 0)?;
        if !result.is_empty() {
            return Err(MfiError::InvalidData(format!(
                "Register select 0x{register:x} returned data"
            )));
        }
        Ok(())
    }

    fn write_register(&self, register: u16, data: &[u8]) -> Result<(), MfiError> {
        let mut request = Vec::with_capacity(data.len() + 1);
        request.push(register as u8);
        request.extend_from_slice(data);
        Self::retry_io(|| {
            let result = self.transport.transaction(self.address_7bit, &request, 0)?;
            if !result.is_empty() {
                return Err(MfiError::InvalidData(format!(
                    "Write to register 0x{register:x} returned data"
                )));
            }
            Ok(())
        })
    }

    fn retry_io<R>(mut action: impl FnMut() -> Result<R, MfiError>) -> Result<R, MfiError> {
        let started = Instant::now();
        loop {
            match action() {
                Err(MfiError::I2c(_)) if started.elapsed() < Duration::from_millis(IO_RETRY_TIMEOUT_MILLIS) => {
                    thread::sleep(Duration::from_micros(IO_RETRY_DELAY_MICROS));
                }
                result => return result,
            }
        }
    }
}

impl<T: I2cTransport> MfiAuthenticator for MfiAuthenticationClient<T> {
    fn protocol_major(&self) -> Result<u8, MfiError> {
        let _guard = COPROCESSOR_LOCK.lock();
        self.read_byte(PROTOCOL_MAJOR_REGISTER)
    }

    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        let _guard = COPROCESSOR_LOCK.lock();
        if !(1..=MAX_REGISTER_READ_BYTES).contains(&maximum_output_length) {
            return Err(MfiError::InvalidData(format!(
                "maximumOutputLength must be in 1..{MAX_REGISTER_READ_BYTES}"
            )));
        }
        let length = usize::from(self.read_unsigned_big_endian_short(CERTIFICATE_LENGTH_REGISTER)?);
        if !(1..=maximum_output_length).contains(&length) {
            return Err(MfiError::InvalidData(format!(
                "Certificate length {length} is outside 1..{maximum_output_length}"
            )));
        }

        let mut certificate = Vec::with_capacity(length);
        let mut register = CERTIFICATE_DATA_REGISTER;
        while certificate.len() < length {
            let count = CERTIFICATE_REGISTER_WINDOW_BYTES.min(length - certificate.len());
            certificate.extend(self.read_register(register, count)?);
            register += 1;
        }
        Ok(certificate)
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        let _guard = COPROCESSOR_LOCK.lock();
        if !(MINIMUM_CHALLENGE_BYTES..=MAXIMUM_CHALLENGE_BYTES).contains(&challenge.len()) {
            return Err(MfiError::InvalidData(format!(
                "challenge must be {MINIMUM_CHALLENGE_BYTES}..{MAXIMUM_CHALLENGE_BYTES} bytes"
            )));
        }
        self.write_unsigned_big_endian_short(CHALLENGE_LENGTH_REGISTER, challenge.len())?;
        self.write_register(CHALLENGE_DATA_REGISTER, challenge)?;
        self.write_register(AUTH_CONTROL_STATUS_REGISTER, &[AUTH_START_COMMAND])?;

        thread::sleep(Duration::from_millis(INITIAL_AUTH_DELAY_MILLIS));
        let started = Instant::now();
        loop {
            match self.read_byte(AUTH_CONTROL_STATUS_REGISTER) {
                Ok(AUTH_SUCCESS_STATUS) => break,
                Ok(_) | Err(MfiError::I2c(_)) => {}
                Err(error) => return Err(error),
            }
            if started.elapsed() >= Duration::from_millis(AUTH_TIMEOUT_MILLIS) {
                return Err(MfiError::AuthenticationFailed {
                    error_code: self.best_effort_error_code()?,
                });
            }
            thread::sleep(Duration::from_millis(AUTH_POLL_MILLIS));
        }

        let length = usize::from(self.read_unsigned_big_endian_short(RESPONSE_LENGTH_REGISTER)?);
        if !(1..=MAX_REGISTER_READ_BYTES).contains(&length) {
            return Err(MfiError::InvalidData(format!("Invalid signature length {length}")));
        }
        self.read_register(RESPONSE_DATA_REGISTER, length)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH;

    #[test]
    fn reads_certificate_in_incrementing_128_byte_windows() {
        let certificate: Vec<u8> = (0..300).map(|i| i as u8).collect();
        let transport = ScriptedTransport::new([
            select(0x30),
            pure_read(2, [1, 44]),
            select(0x31),
            pure_read(128, &certificate[0..128]),
            select(0x32),
            pure_read(128, &certificate[128..256]),
            select(0x33),
            pure_read(44, &certificate[256..300]),
        ]);

        let result = MfiAuthenticationClient::new(&transport, 0x11)
            .unwrap()
            .read_certificate(DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH)
            .unwrap();

        assert_eq!(result, certificate);
        assert_eq!(transport.unconsumed_steps(), 0);
    }

    #[test]
    fn signs_challenge_with_separated_register_select_and_read() {
        let challenge: Vec<u8> = (1..=20).collect();
        let signature: Vec<u8> = (0xa0..0xa0 + 128).map(|i| i as u8).collect();
        let transport = ScriptedTransport::new([
            write(0x20, &[0, 20]),
            write(0x21, &challenge),
            write(0x10, &[1]),
            select(0x10),
            pure_read(1, [0x10]),
            select(0x11),
            pure_read(2, [0, 128]),
            select(0x12),
            pure_read(128, signature.as_slice()),
        ]);

        let result = MfiAuthenticationClient::new(&transport, 0x10)
            .unwrap()
            .sign_challenge(&challenge)
            .unwrap();

        assert_eq!(result, signature);
        assert_eq!(transport.unconsumed_steps(), 0);
    }

    #[test]
    fn reselects_register_after_pure_read_fails() {
        let transport = ScriptedTransport::new([
            select(0x02),
            Step {
                write_data: Vec::new(),
                read_length: 1,
                response: Err(I2cError::Nack("chip waking up".into())),
            },
            select(0x02),
            pure_read(1, [7]),
        ]);

        let result = MfiAuthenticationClient::new(&transport, 0x10)
            .unwrap()
            .protocol_major()
            .unwrap();

        assert_eq!(result, 7);
        assert_eq!(transport.unconsumed_steps(), 0);
    }

    struct ScriptedTransport {
        steps: Mutex<VecDeque<Step>>,
    }

    impl ScriptedTransport {
        fn new(steps: impl IntoIterator<Item = Step>) -> Self {
            Self {
                steps: Mutex::new(steps.into_iter().collect()),
            }
        }

        fn unconsumed_steps(&self) -> usize {
            self.steps.lock().len()
        }
    }

    impl I2cTransport for ScriptedTransport {
        fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
            let step = self.steps.lock().pop_front().expect("Expected a scripted transaction");
            assert!(
                (0x10..=0x11).contains(&address_7bit),
                "Unexpected I2C address 0x{address_7bit:x}"
            );
            assert_eq!(step.write_data, write_data);
            assert_eq!(step.read_length, read_length);
            step.response
        }
    }

    struct Step {
        write_data: Vec<u8>,
        read_length: usize,
        response: Result<Vec<u8>, I2cError>,
    }

    fn select(register: u8) -> Step {
        write(register, &[])
    }

    fn pure_read(read_length: usize, response: impl Into<Vec<u8>>) -> Step {
        Step {
            write_data: Vec::new(),
            read_length,
            response: Ok(response.into()),
        }
    }

    fn write(register: u8, payload: &[u8]) -> Step {
        let mut write_data = vec![register];
        write_data.extend_from_slice(payload);
        Step {
            write_data,
            read_length: 0,
            response: Ok(Vec::new()),
        }
    }
}
