// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/MfiAuthenticationClient.kt, com/shilapi/xcertplay/transport/I2cTransport.kt).

pub mod ch341;
pub mod coprocessor;
#[cfg(target_os = "linux")]
pub mod linux_i2c;
pub mod local;
pub mod local_probe;
pub mod scanner;
pub mod self_check;

pub use coprocessor::MfiAuthenticationClient;
pub use local::LocalMfiAuthenticationClient;

pub const DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH: usize = 65_525;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MfiCertificateType {
    Mfi,
    Baa,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaaCertificatePair {
    pub leaf: Vec<u8>,
    pub intermediate: Vec<u8>,
}

impl BaaCertificatePair {
    pub fn new(leaf: Vec<u8>, intermediate: Vec<u8>) -> Result<Self, MfiError> {
        if leaf.is_empty() {
            return Err(MfiError::InvalidData("BAA leaf certificate must not be empty".into()));
        }
        if intermediate.is_empty() {
            return Err(MfiError::InvalidData(
                "BAA intermediate certificate must not be empty".into(),
            ));
        }
        Ok(Self { leaf, intermediate })
    }
}

/// Common certificate and signing contract of key files, coprocessors and remote services.
pub trait MfiAuthenticator: Send + Sync {
    fn certificate_type(&self) -> MfiCertificateType {
        MfiCertificateType::Mfi
    }
    fn protocol_major(&self) -> Result<u8, MfiError>;
    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError>;
    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError>;
    fn baa_certificates(&self) -> Result<BaaCertificatePair, MfiError> {
        Err(MfiError::InvalidData(
            "Authenticator does not provide BAA certificates".into(),
        ))
    }
}

/// One I2C transaction: write `write_data`, then, when `read_length` is positive, a repeated-start read of
/// exactly `read_length` bytes. `address_7bit` is in 0x00..=0x7f. Empty `write_data` or a zero `read_length`
/// make a read-only or write-only transaction.
pub trait I2cTransport: Send + Sync {
    fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError>;
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum I2cError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    DeviceUnavailable(String),
    #[error("{0}")]
    PermissionDenied(String),
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    Nack(String),
    #[error("{0}")]
    Protocol(String),
}

#[derive(Debug, thiserror::Error)]
pub enum MfiError {
    #[error("{0}")]
    InvalidData(String),
    #[error("{}", match error_code {
        None => "MFi authentication failed (error code unavailable)".to_owned(),
        Some(code) => format!("MFi authentication failed with error 0x{code:x}"),
    })]
    AuthenticationFailed { error_code: Option<u8> },
    #[error("{0}")]
    Iap2Authentication(String),
    #[error(transparent)]
    I2c(#[from] I2cError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Minimal;

    impl MfiAuthenticator for Minimal {
        fn protocol_major(&self) -> Result<u8, MfiError> {
            Ok(3)
        }
        fn read_certificate(&self, _maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
            Ok(vec![1])
        }
        fn sign_challenge(&self, _challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
            Ok(vec![2])
        }
    }

    #[test]
    fn defaults_match_the_kotlin_interface() {
        assert_eq!(Minimal.certificate_type(), MfiCertificateType::Mfi);
        let error = Minimal.baa_certificates().unwrap_err();
        assert_eq!(error.to_string(), "Authenticator does not provide BAA certificates");
    }

    #[test]
    fn error_messages_match_the_kotlin_exceptions() {
        assert_eq!(
            MfiError::AuthenticationFailed { error_code: None }.to_string(),
            "MFi authentication failed (error code unavailable)"
        );
        assert_eq!(
            MfiError::AuthenticationFailed { error_code: Some(0x0a) }.to_string(),
            "MFi authentication failed with error 0xa"
        );
        assert!(BaaCertificatePair::new(Vec::new(), vec![1]).is_err());
        assert!(BaaCertificatePair::new(vec![1], vec![1]).is_ok());
    }
}
