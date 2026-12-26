// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/MfiDeviceScanner.kt).

use std::thread;
use std::time::{Duration, Instant};

use crate::{I2cError, I2cTransport, MfiError};

const MAX_ADDRESS_7_BIT: u8 = 0x7f;
const DEVICE_VERSION_REGISTER: u8 = 0x00;
const READ_BIT: u8 = 0x01;
const DEFAULT_PROBE_TIMEOUT_MILLIS: u64 = 2_000;
const RETRY_DELAY_MICROS: u64 = 20_000;

pub const DEFAULT_CANDIDATE_ADDRESSES: [i32; 2] = [0x10, 0x11];

pub struct MfiDeviceScanner<T: I2cTransport> {
    transport: T,
    candidate_addresses: Vec<i32>,
    probe_timeout: Duration,
}

impl<T: I2cTransport> MfiDeviceScanner<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            candidate_addresses: DEFAULT_CANDIDATE_ADDRESSES.to_vec(),
            probe_timeout: Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MILLIS),
        }
    }

    pub fn with_candidates(
        transport: T,
        candidate_addresses: impl Into<Vec<i32>>,
        probe_timeout_millis: u64,
    ) -> Result<Self, MfiError> {
        if probe_timeout_millis == 0 {
            return Err(MfiError::InvalidData("probeTimeoutMillis must be positive".into()));
        }
        Ok(Self {
            transport,
            candidate_addresses: candidate_addresses.into(),
            probe_timeout: Duration::from_millis(probe_timeout_millis),
        })
    }

    pub fn scan(&self) -> MfiDiscoveryResult {
        let mut result = MfiDiscoveryResult::default();
        let mut valid_candidates = Vec::new();
        for &address in &self.candidate_addresses {
            match u8::try_from(address) {
                Ok(address @ 0..=MAX_ADDRESS_7_BIT) => valid_candidates.push(address),
                _ => record_failure(
                    &mut result.failures,
                    address,
                    MfiDiscoveryError::InvalidCandidateAddress { actual: address },
                ),
            }
        }
        if valid_candidates.is_empty() {
            return result;
        }

        let started = Instant::now();
        loop {
            for &address_7bit in &valid_candidates {
                match self.read_device_version(address_7bit) {
                    Ok(device_version) => {
                        result.chip = Some(MfiDiscoveredChip {
                            address_7bit,
                            write_address_8bit: address_7bit << 1,
                            read_address_8bit: (address_7bit << 1) | READ_BIT,
                            device_version,
                        });
                        return result;
                    }
                    Err(error) => record_failure(&mut result.failures, i32::from(address_7bit), error),
                }
            }
            if started.elapsed() >= self.probe_timeout {
                return result;
            }
            thread::sleep(Duration::from_micros(RETRY_DELAY_MICROS));
        }
    }

    fn read_device_version(&self, address_7bit: u8) -> Result<u8, MfiDiscoveryError> {
        let select_response = self
            .transport
            .transaction(address_7bit, &[DEVICE_VERSION_REGISTER], 0)
            .map_err(MfiDiscoveryError::Transport)?;
        if !select_response.is_empty() {
            return Err(MfiDiscoveryError::UnexpectedResponseLength {
                expected: 0,
                actual: select_response.len(),
            });
        }

        let response = self
            .transport
            .transaction(address_7bit, &[], 1)
            .map_err(MfiDiscoveryError::Transport)?;
        let &[device_version] = response.as_slice() else {
            return Err(MfiDiscoveryError::UnexpectedResponseLength {
                expected: 1,
                actual: response.len(),
            });
        };
        if matches!(device_version, 0x00 | 0xff) {
            return Err(MfiDiscoveryError::InvalidDeviceVersion { actual: device_version });
        }
        Ok(device_version)
    }
}

fn record_failure(failures: &mut Vec<MfiDiscoveryFailure>, address_7bit: i32, error: MfiDiscoveryError) {
    if let Some(failure) = failures.iter_mut().find(|failure| failure.address_7bit == address_7bit) {
        failure.error = error;
    } else {
        failures.push(MfiDiscoveryFailure { address_7bit, error });
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MfiDiscoveryResult {
    pub chip: Option<MfiDiscoveredChip>,
    pub failures: Vec<MfiDiscoveryFailure>,
    pub interrupted: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MfiDiscoveredChip {
    pub address_7bit: u8,
    pub write_address_8bit: u8,
    pub read_address_8bit: u8,
    pub device_version: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MfiDiscoveryFailure {
    pub address_7bit: i32,
    pub error: MfiDiscoveryError,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MfiDiscoveryError {
    InvalidCandidateAddress { actual: i32 },
    Transport(I2cError),
    UnexpectedResponseLength { expected: usize, actual: usize },
    InvalidDeviceVersion { actual: u8 },
}
