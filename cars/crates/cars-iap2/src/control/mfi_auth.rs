// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/Iap2MfiAuthenticationClient.kt).

use std::sync::Arc;

use cars_core::Diag;
use cars_core::time::{deadline_after_millis, remaining_millis};
use cars_mfi::{DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH, MfiAuthenticator, MfiCertificateType, MfiError};

use crate::message::messages::Iap2AuthenticationMessages;
use crate::{CsmSession, Iap2Error, Iap2Frame};

const REQUEST_CERTIFICATE: u16 = 0xaa00;
const REQUEST_CHALLENGE: u16 = 0xaa02;
const AUTHENTICATION_FAILED: u16 = 0xaa04;
const AUTHENTICATION_SUCCEEDED: u16 = 0xaa05;
const MAXIMUM_CHALLENGE_BYTES: usize = 128;
const MAX_CSM_CERTIFICATE_BYTES: usize = 65_525;
const MAX_TIMEOUT_MILLIS: u64 = 5 * 60 * 1_000;

/// The accessory side of iAP2 authentication (0xAA00..0xAA05).
pub struct Iap2MfiAuthenticationClient {
    authentication: Arc<dyn MfiAuthenticator>,
    maximum_certificate_length: usize,
}

impl Iap2MfiAuthenticationClient {
    pub const DEFAULT_TIMEOUT_MILLIS: u64 = 30_000;

    pub fn new(authentication: Arc<dyn MfiAuthenticator>) -> Self {
        Self {
            authentication,
            maximum_certificate_length: DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH,
        }
    }

    pub fn with_maximum_certificate_length(
        authentication: Arc<dyn MfiAuthenticator>,
        maximum_certificate_length: usize,
    ) -> Result<Self, Iap2Error> {
        if !(1..=MAX_CSM_CERTIFICATE_BYTES).contains(&maximum_certificate_length) {
            return Err(Iap2Error::InvalidArgument(format!(
                "maximumCertificateLength must be in 1..{MAX_CSM_CERTIFICATE_BYTES}"
            )));
        }
        Ok(Self {
            authentication,
            maximum_certificate_length,
        })
    }

    pub fn run(&self, session: &dyn CsmSession, timeout_millis: u64, on_progress: &Diag) -> Result<(), Iap2Error> {
        if !(1..=MAX_TIMEOUT_MILLIS).contains(&timeout_millis) {
            return Err(Iap2Error::InvalidArgument(format!(
                "timeoutMillis must be in 1..{MAX_TIMEOUT_MILLIS}"
            )));
        }
        let deadline = deadline_after_millis(timeout_millis);
        let certificate = self.authentication.read_certificate(self.maximum_certificate_length)?;
        let (certificate_frame, certificate_type) = match self.authentication.certificate_type() {
            MfiCertificateType::Mfi => (Iap2AuthenticationMessages::accessory_certificate(&certificate)?, "MFI"),
            MfiCertificateType::Baa => (
                Iap2AuthenticationMessages::accessory_certificate_body(&certificate)?,
                "BAA",
            ),
        };
        let certificate_payload_bytes = certificate_frame.payload().len();
        on_progress(&format!(
            "mfi type={certificate_type} certificate loaded bytes={} payload bytes={certificate_payload_bytes}",
            certificate.len()
        ));

        loop {
            let wait_error = || authentication_error("Timed out waiting for iAP2 MFi authentication");
            let remaining = remaining_millis(deadline).min(MAX_TIMEOUT_MILLIS);
            if remaining == 0 {
                return Err(wait_error());
            }
            let frame = session.recv(remaining)?.ok_or_else(wait_error)?;
            match frame.message_id() {
                REQUEST_CERTIFICATE => {
                    on_progress("iap2 mfi rx=0xaa00 request-certificate");
                    send(session, &certificate_frame, deadline)?;
                    on_progress(&format!(
                        "iap2 mfi tx=0xaa01 certificate bytes={certificate_payload_bytes}"
                    ));
                }
                REQUEST_CHALLENGE => {
                    let challenge = Iap2AuthenticationMessages::challenge(&frame)
                        .map_err(|_| authentication_error("iAP2 MFi challenge is missing parameter 0"))?;
                    if !(1..=MAXIMUM_CHALLENGE_BYTES).contains(&challenge.len()) {
                        return Err(authentication_error(format!(
                            "Invalid iAP2 MFi challenge length {}",
                            challenge.len()
                        )));
                    }
                    on_progress(&format!("iap2 mfi rx=0xaa02 challenge bytes={}", challenge.len()));
                    let signature = self.authentication.sign_challenge(&challenge)?;
                    let response = Iap2AuthenticationMessages::response(&signature)?;
                    send(session, &response, deadline)?;
                    on_progress(&format!("iap2 mfi tx=0xaa03 signature bytes={}", signature.len()));
                }
                AUTHENTICATION_SUCCEEDED => {
                    on_progress("iap2 mfi rx=0xaa05 authentication-succeeded");
                    return Ok(());
                }
                AUTHENTICATION_FAILED => return Err(authentication_error("iPhone sent AuthenticationFailed")),
                id => return Err(authentication_error(format!("Unexpected iAP2 MFi message 0x{id:04x}"))),
            }
        }
    }
}

fn send(session: &dyn CsmSession, frame: &Iap2Frame, deadline: u64) -> Result<(), Iap2Error> {
    match remaining_millis(deadline).min(MAX_TIMEOUT_MILLIS) {
        0 => Err(authentication_error("Timed out sending iAP2 MFi authentication reply")),
        remaining => session.send(frame, remaining),
    }
}

fn authentication_error(message: impl Into<String>) -> Iap2Error {
    MfiError::Iap2Authentication(message.into()).into()
}

#[cfg(test)]
mod tests {
    use cars_core::diag::no_diag;
    use parking_lot::Mutex;

    use super::*;
    use crate::testing::ScriptedSession;

    const FAKE_CERTIFICATE: &[u8] = &[0x01, 0x02, 0x03];
    const FAKE_BAA_BODY: &[u8] = &[0, 5, 0, 0, 1, 0, 5, 0, 1, 1, 0, 5, 0, 2, 2];
    const FAKE_SIGNATURE: &[u8] = &[0x04, 0x05];

    struct FakeAuthenticator(MfiCertificateType);

    impl MfiAuthenticator for FakeAuthenticator {
        fn certificate_type(&self) -> MfiCertificateType {
            self.0
        }

        fn protocol_major(&self) -> Result<u8, MfiError> {
            Ok(3)
        }

        fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
            assert_eq!(maximum_output_length, DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH);
            Ok(match self.0 {
                MfiCertificateType::Mfi => FAKE_CERTIFICATE,
                MfiCertificateType::Baa => FAKE_BAA_BODY,
            }
            .to_vec())
        }

        fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
            assert_eq!(challenge, [0x06, 0x07]);
            Ok(FAKE_SIGNATURE.to_vec())
        }
    }

    fn client() -> Iap2MfiAuthenticationClient {
        Iap2MfiAuthenticationClient::new(Arc::new(FakeAuthenticator(MfiCertificateType::Mfi)))
    }

    #[test]
    fn certificate_request_challenge_and_success_use_fake_authentication() {
        let session = ScriptedSession::new();
        session.deliver_all([
            Iap2Frame::new(0xaa00, Vec::new()).unwrap(),
            Iap2Frame::new(0xaa02, vec![0, 6, 0, 0, 0x06, 0x07]).unwrap(),
            Iap2Frame::new(0xaa05, Vec::new()).unwrap(),
        ]);
        let progress = Arc::new(Mutex::new(Vec::new()));
        let log = progress.clone();
        let on_progress: Diag = Arc::new(move |message| log.lock().push(message.to_owned()));
        client().run(session.as_ref(), 1_000, &on_progress).unwrap();
        let replies = session.sent();
        assert_eq!(session.sent_ids(), [0xaa01, 0xaa03]);
        assert_eq!(
            replies[0].encoded_frame().unwrap(),
            [0x40, 0x40, 0, 13, 0xaa, 1, 0, 7, 0, 0, 1, 2, 3]
        );
        assert_eq!(
            replies[1].encoded_frame().unwrap(),
            [0x40, 0x40, 0, 12, 0xaa, 3, 0, 6, 0, 0, 4, 5]
        );
        assert_eq!(
            *progress.lock(),
            [
                "mfi type=MFI certificate loaded bytes=3 payload bytes=7",
                "iap2 mfi rx=0xaa00 request-certificate",
                "iap2 mfi tx=0xaa01 certificate bytes=7",
                "iap2 mfi rx=0xaa02 challenge bytes=2",
                "iap2 mfi tx=0xaa03 signature bytes=2",
                "iap2 mfi rx=0xaa05 authentication-succeeded",
            ]
        );
        assert!(!session.is_closed());
    }

    #[test]
    fn authentication_failed_returns_mfi_error() {
        let session = ScriptedSession::new();
        session.deliver(Iap2Frame::new(0xaa04, Vec::new()).unwrap());
        assert!(matches!(
            client().run(session.as_ref(), 1_000, &no_diag()),
            Err(Iap2Error::Mfi(MfiError::Iap2Authentication(message))) if message == "iPhone sent AuthenticationFailed"
        ));
        assert!(session.sent().is_empty());
    }

    #[test]
    fn unexpected_message_returns_mfi_error() {
        let session = ScriptedSession::new();
        session.deliver(Iap2Frame::new(0x0102, Vec::new()).unwrap());
        assert!(matches!(
            client().run(session.as_ref(), 1_000, &no_diag()),
            Err(Iap2Error::Mfi(MfiError::Iap2Authentication(message))) if message == "Unexpected iAP2 MFi message 0x0102"
        ));
        assert!(session.sent().is_empty());
    }

    #[test]
    fn baa_certificate_parameters_are_the_reply_body() {
        let session = ScriptedSession::new();
        session.deliver_all([
            Iap2Frame::new(0xaa00, Vec::new()).unwrap(),
            Iap2Frame::new(0xaa05, Vec::new()).unwrap(),
        ]);
        let client = Iap2MfiAuthenticationClient::new(Arc::new(FakeAuthenticator(MfiCertificateType::Baa)));
        client.run(session.as_ref(), 1_000, &no_diag()).unwrap();
        assert_eq!(session.sent_ids(), [0xaa01]);
        assert_eq!(session.sent()[0].payload(), FAKE_BAA_BODY);
    }

    #[test]
    fn malformed_or_invalid_challenges_fail_before_signing() {
        let oversized = [vec![0, 133, 0, 0], vec![0; 129]].concat();
        for (payload, expected) in [
            (vec![0, 3, 0, 0], "iAP2 MFi challenge is missing parameter 0"),
            (vec![0, 4, 0, 1], "iAP2 MFi challenge is missing parameter 0"),
            (vec![0, 4, 0, 0], "Invalid iAP2 MFi challenge length 0"),
            (oversized, "Invalid iAP2 MFi challenge length 129"),
        ] {
            let session = ScriptedSession::new();
            session.deliver(Iap2Frame::new(0xaa02, payload).unwrap());
            assert!(matches!(
                client().run(session.as_ref(), 1_000, &no_diag()),
                Err(Iap2Error::Mfi(MfiError::Iap2Authentication(message))) if message == expected
            ));
            assert!(session.sent().is_empty());
        }
    }
}
