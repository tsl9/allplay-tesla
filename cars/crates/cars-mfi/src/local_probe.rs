// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/LocalMfiProbe.kt).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cars_core::Diag;
use p256::ecdsa::Signature;
use p256::ecdsa::signature::hazmat::PrehashVerifier;

use crate::local::{certificate_verifying_key, random_digest};
use crate::{DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH, LocalMfiAuthenticationClient, MfiAuthenticator, MfiError};

/// Exercise a user identity independently of a CarPlay session.
pub fn run(directory: &Path, on_diagnostic: Diag) -> Result<(), MfiError> {
    let signature_count = Arc::new(AtomicUsize::new(0));
    for startup in 1..=2 {
        let count = Arc::clone(&signature_count);
        let client = LocalMfiAuthenticationClient::load_dir(
            directory,
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
            }),
        )?;
        let certificate = client.read_certificate(DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH)?;
        let public_key = certificate_verifying_key(&certificate)?;
        for trial in 1..=3 {
            let mut digest = random_digest()?;
            let raw = client.sign_challenge(&digest)?;
            let signature =
                Signature::from_slice(&raw).map_err(|_| MfiError::InvalidData("Invalid ECDSA signature".into()))?;
            public_key
                .verify_prehash(&digest, &signature)
                .map_err(|_| MfiError::InvalidData("Signature verification failed".into()))?;
            digest[0] ^= 1;
            if public_key.verify_prehash(&digest, &signature).is_ok() {
                return Err(MfiError::InvalidData(
                    "Changed challenge was incorrectly accepted".into(),
                ));
            }
            on_diagnostic(&format!(
                "offline-probe startup={startup} trial={trial} signatureBytes=64 verifies=true changedChallengeRejected=true"
            ));
        }
    }
    let count = signature_count.load(Ordering::Relaxed);
    on_diagnostic(&format!(
        "offline-probe PASS localSignatures={count} remoteRequests=0 (provider has no network operations)"
    ));
    Ok(())
}
