// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/MfiSelfCheck.kt).

use crate::scanner::{MfiDeviceScanner, MfiDiscoveryResult};
use crate::{I2cError, I2cTransport, MfiAuthenticationClient, MfiAuthenticator, MfiError};

pub struct MfiSelfCheck<T: I2cTransport> {
    transport: T,
}

impl<T: I2cTransport> MfiSelfCheck<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn run(&self) -> MfiSelfCheckResult {
        let discovery = MfiDeviceScanner::new(&self.transport).scan();
        let chip = discovery.chip.as_ref().map(|chip| {
            let address_7bit = chip.address_7bit;
            let protocol_major = match MfiAuthenticationClient::new(&self.transport, address_7bit)
                .and_then(|client| client.protocol_major())
            {
                Ok(major) => MfiProtocolMajorResult::Value { address_7bit, major },
                Err(MfiError::I2c(error)) => MfiProtocolMajorResult::TransportFailure { address_7bit, error },
                Err(error) => MfiProtocolMajorResult::MfiFailure { address_7bit, error },
            };
            MfiSelfCheckChip {
                address_7bit,
                device_version: chip.device_version,
                protocol_major,
            }
        });
        MfiSelfCheckResult { discovery, chip }
    }
}

#[derive(Debug)]
pub struct MfiSelfCheckResult {
    pub discovery: MfiDiscoveryResult,
    pub chip: Option<MfiSelfCheckChip>,
}

#[derive(Debug)]
pub struct MfiSelfCheckChip {
    pub address_7bit: u8,
    pub device_version: u8,
    pub protocol_major: MfiProtocolMajorResult,
}

#[derive(Debug)]
pub enum MfiProtocolMajorResult {
    Value { address_7bit: u8, major: u8 },
    MfiFailure { address_7bit: u8, error: MfiError },
    TransportFailure { address_7bit: u8, error: I2cError },
}

impl MfiProtocolMajorResult {
    pub fn address_7bit(&self) -> u8 {
        match *self {
            Self::Value { address_7bit, .. }
            | Self::MfiFailure { address_7bit, .. }
            | Self::TransportFailure { address_7bit, .. } => address_7bit,
        }
    }
}

#[cfg(test)]
mod tests {
    use parking_lot::Mutex;

    use super::*;
    use crate::scanner::MfiDiscoveryError;

    #[test]
    fn ignores_floating_bus_value_and_selects_real_second_candidate() {
        let transport = FloatingBusTransport {
            selected_register: Mutex::new(None),
        };
        let result = MfiDeviceScanner::new(transport).scan();

        let chip = result.chip.unwrap();
        assert_eq!(chip.address_7bit, 0x11);
        assert_eq!(chip.device_version, 0x07);
        assert_eq!(result.failures.len(), 1);
        assert!(matches!(
            result.failures[0].error,
            MfiDiscoveryError::InvalidDeviceVersion { .. }
        ));
    }

    #[test]
    fn falls_back_to_second_candidate_then_reports_raw_protocol_major() {
        let transport = SecondCandidateTransport::default();
        let result = MfiSelfCheck::new(&transport).run();

        assert_eq!(
            transport.calls.lock().as_slice(),
            &[
                (0x10, Some(0x00)),
                (0x11, Some(0x00)),
                (0x11, None),
                (0x11, Some(0x02)),
                (0x11, None)
            ]
        );
        let discovered_chip = result.discovery.chip.unwrap();
        assert_eq!(discovered_chip.address_7bit, 0x11);
        assert_eq!(discovered_chip.device_version, 3);
        assert_eq!(result.discovery.failures.len(), 1);
        assert_eq!(result.discovery.failures[0].address_7bit, 0x10);
        assert!(matches!(
            result.chip.unwrap().protocol_major,
            MfiProtocolMajorResult::Value { major: 7, .. }
        ));
    }

    struct FloatingBusTransport {
        selected_register: Mutex<Option<u8>>,
    }

    impl I2cTransport for FloatingBusTransport {
        fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
            if !write_data.is_empty() {
                assert_eq!(write_data.len(), 1);
                *self.selected_register.lock() = Some(write_data[0]);
                return Ok(Vec::new());
            }
            if *self.selected_register.lock() != Some(0x00) || read_length != 1 {
                return Err(I2cError::Nack("unexpected request".into()));
            }
            match address_7bit {
                0x10 => Ok(vec![0xff]),
                0x11 => Ok(vec![0x07]),
                _ => Err(I2cError::Nack("unexpected address".into())),
            }
        }
    }

    #[derive(Default)]
    struct SecondCandidateTransport {
        calls: Mutex<Vec<(u8, Option<u8>)>>,
    }

    impl I2cTransport for SecondCandidateTransport {
        fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
            let call = (address_7bit, write_data.first().copied());
            let mut calls = self.calls.lock();
            calls.push(call);
            match call {
                (0x10, Some(0x00)) => Err(I2cError::Nack("first candidate did not respond".into())),
                (0x11, Some(0x00 | 0x02)) => Ok(Vec::new()),
                (0x11, None) if read_length == 1 => {
                    let reads = calls.iter().filter(|&&call| call == (0x11, None)).count();
                    Ok(vec![if reads == 1 { 3 } else { 7 }])
                }
                (0x11, None) => Err(I2cError::Nack("unexpected read length".into())),
                _ => Err(I2cError::Nack("unexpected request".into())),
            }
        }
    }
}
