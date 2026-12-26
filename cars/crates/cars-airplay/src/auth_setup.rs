// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/MfiSapAuthSetup.kt).

use cars_core::bytes::concat_bytes;
use cars_crypto::{RandomSource, aes_ctr128, sha1, sha256, x25519_generate, x25519_shared};
use cars_mfi::{DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH, MfiAuthenticator, MfiCertificateType};

use crate::AirPlayError;

const VERSION: u8 = 1;
const PUBLIC_KEY_BYTES: usize = 32;

pub struct MfiSapAuthSetup;

impl MfiSapAuthSetup {
    pub fn handle(
        body: &[u8],
        mfi: &dyn MfiAuthenticator,
        rng: &dyn RandomSource,
    ) -> Result<Option<Vec<u8>>, AirPlayError> {
        let [VERSION, peer @ ..] = body else {
            return Ok(None);
        };
        let Ok(peer_public_key) = <&[u8; PUBLIC_KEY_BYTES]>::try_from(peer) else {
            return Ok(None);
        };
        let pair = x25519_generate(rng);
        let shared = x25519_shared(&pair.private_key, peer_public_key);
        if shared == [0; 32] {
            return Ok(None);
        }
        let mut aes_key = [0; 16];
        let mut aes_iv = [0; 16];
        aes_key.copy_from_slice(&sha1(&[b"AES-KEY", &shared])[..16]);
        aes_iv.copy_from_slice(&sha1(&[b"AES-IV", &shared])[..16]);

        let public_keys: [&[u8]; 2] = [&pair.public_key, peer_public_key];
        let (certificate, signature, intermediate) = match mfi.certificate_type() {
            MfiCertificateType::Mfi => {
                let certificate = mfi.read_certificate(DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH)?;
                let signature = if mfi.protocol_major()? == 2 {
                    mfi.sign_challenge(&sha1(&public_keys))?
                } else {
                    mfi.sign_challenge(&sha256(&public_keys))?
                };
                (certificate, signature, None)
            }
            MfiCertificateType::Baa => {
                let certificates = mfi.baa_certificates()?;
                let signature = mfi.sign_challenge(&concat_bytes(&public_keys))?;
                (certificates.leaf, signature, Some(certificates.intermediate))
            }
        };
        let encrypted_signature = aes_ctr128(&aes_key, &aes_iv, &signature);
        let mut response = pair.public_key.to_vec();
        put_field(&mut response, &certificate)?;
        put_field(&mut response, &encrypted_signature)?;
        if let Some(intermediate) = intermediate {
            put_field(&mut response, &encode_baa_intermediate(&intermediate)?)?;
        }
        Ok(Some(response))
    }
}

fn field_length(data: &[u8]) -> Result<u32, AirPlayError> {
    u32::try_from(data.len()).map_err(|_| AirPlayError::InvalidArgument("MFiSAP field too long".into()))
}

fn put_field(response: &mut Vec<u8>, data: &[u8]) -> Result<(), AirPlayError> {
    response.extend_from_slice(&field_length(data)?.to_be_bytes());
    response.extend_from_slice(data);
    Ok(())
}

fn encode_baa_intermediate(intermediate: &[u8]) -> Result<Vec<u8>, AirPlayError> {
    let mut blob = b"\xe1\x44baIC".to_vec();
    let length = field_length(intermediate)?;
    match length {
        0..=0x20 => blob.push(0x70 + length as u8),
        0x21..=0xff => blob.extend_from_slice(&[0x91, length as u8]),
        0x100..=0xffff => {
            blob.push(0x92);
            blob.extend_from_slice(&(length as u16).to_le_bytes());
        }
        _ => {
            blob.push(0x93);
            blob.extend_from_slice(&length.to_le_bytes());
        }
    }
    blob.extend_from_slice(intermediate);
    Ok(blob)
}
