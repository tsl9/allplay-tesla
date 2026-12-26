// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayCrypto.kt).

use aes::Aes128;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use parking_lot::Mutex;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

const NONCE_SIZE: usize = 12;
const LABEL_SIZE: usize = 8;
const CHACHA_KEY_BYTES: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("ChaCha20-Poly1305 key must be {CHACHA_KEY_BYTES} bytes, not {0}")]
    InvalidKeyLength(usize),
    #[error("mac check in ChaCha20Poly1305 failed")]
    BadTag,
}

pub trait RandomSource: Send + Sync {
    fn fill(&self, out: &mut [u8]);
}

/// The operating system's random generator.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsRandom;

impl RandomSource for OsRandom {
    fn fill(&self, out: &mut [u8]) {
        use rand::{Rng, TryRng};
        if rand::rngs::SysRng.try_fill_bytes(out).is_err() {
            rand::rng().fill_bytes(out);
        }
    }
}

/// Replays a fixed byte stream, for tests and golden vectors. Drawing past its end panics: the caller
/// consumed more randomness than the recorded transcript did.
pub struct FixedRandom {
    stream: Mutex<(Vec<u8>, usize)>,
}

impl FixedRandom {
    pub fn new(stream: impl Into<Vec<u8>>) -> Self {
        Self {
            stream: Mutex::new((stream.into(), 0)),
        }
    }

    pub fn consumed(&self) -> usize {
        self.stream.lock().1
    }

    pub fn remaining(&self) -> usize {
        let stream = self.stream.lock();
        stream.0.len() - stream.1
    }
}

impl RandomSource for FixedRandom {
    fn fill(&self, out: &mut [u8]) {
        let mut stream = self.stream.lock();
        let (bytes, position) = &mut *stream;
        let end = position.saturating_add(out.len());
        if end > bytes.len() {
            panic!(
                "FixedRandom exhausted: {} bytes requested, {} left",
                out.len(),
                bytes.len() - *position
            );
        }
        out.copy_from_slice(&bytes[*position..end]);
        *position = end;
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct X25519KeyPair {
    pub private_key: [u8; 32],
    pub public_key: [u8; 32],
}

#[derive(Clone, PartialEq, Eq)]
pub struct Ed25519KeyPair {
    pub private_key: [u8; 32],
    pub public_key: [u8; 32],
}

impl std::fmt::Debug for X25519KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("X25519KeyPair")
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Ed25519KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ed25519KeyPair")
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

/// Draws 32 bytes and clamps them as BouncyCastle's X25519.generatePrivateKey does, so the stored private
/// key matches the JVM's for the same random stream.
pub fn x25519_generate(rng: &dyn RandomSource) -> X25519KeyPair {
    let mut private_key = [0u8; 32];
    rng.fill(&mut private_key);
    private_key[0] &= 0xf8;
    private_key[31] &= 0x7f;
    private_key[31] |= 0x40;
    let secret = x25519_dalek::StaticSecret::from(private_key);
    let public_key = x25519_dalek::PublicKey::from(&secret).to_bytes();
    X25519KeyPair {
        private_key,
        public_key,
    }
}

/// All zeros when the peer key is a low-order point, where BouncyCastle throws.
pub fn x25519_shared(private_key: &[u8; 32], peer_public_key: &[u8; 32]) -> [u8; 32] {
    let secret = x25519_dalek::StaticSecret::from(*private_key);
    let peer = x25519_dalek::PublicKey::from(*peer_public_key);
    secret.diffie_hellman(&peer).to_bytes()
}

pub fn ed25519_generate(rng: &dyn RandomSource) -> Ed25519KeyPair {
    let mut private_key = [0u8; 32];
    rng.fill(&mut private_key);
    let public_key = SigningKey::from_bytes(&private_key).verifying_key().to_bytes();
    Ed25519KeyPair {
        private_key,
        public_key,
    }
}

pub fn ed25519_sign(private_key: &[u8; 32], data: &[u8]) -> [u8; 64] {
    SigningKey::from_bytes(private_key).sign(data).to_bytes()
}

pub fn ed25519_verify(public_key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    let Ok(public_key) = <&[u8; 32]>::try_from(public_key) else {
        return false;
    };
    let Ok(signature) = <&[u8; 64]>::try_from(signature) else {
        return false;
    };
    let Ok(key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    key.verify_strict(data, &ed25519_dalek::Signature::from_bytes(signature))
        .is_ok()
}

/// Empty when `length` exceeds HKDF-SHA512's limit of 255 * 64 bytes.
pub fn hkdf_sha512(ikm: &[u8], salt: &[u8], info: &[u8], length: usize) -> Vec<u8> {
    let mut output = vec![0u8; length];
    match Hkdf::<Sha512>::new(Some(salt), ikm).expand(info, &mut output) {
        Ok(()) => output,
        Err(_) => Vec::new(),
    }
}

pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut digest = Sha512::new();
    for part in parts {
        digest.update(part);
    }
    digest.finalize().into()
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part);
    }
    digest.finalize().into()
}

pub fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut digest = Sha1::new();
    for part in parts {
        digest.update(part);
    }
    digest.finalize().into()
}

fn chacha(key: &[u8]) -> Result<ChaCha20Poly1305, CryptoError> {
    if key.len() != CHACHA_KEY_BYTES {
        return Err(CryptoError::InvalidKeyLength(key.len()));
    }
    ChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::InvalidKeyLength(key.len()))
}

/// Ciphertext followed by the 16-byte tag. Empty for a key that is not 32 bytes long.
pub fn chacha_seal(key: &[u8], nonce: &[u8; 12], plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
    let Ok(cipher) = chacha(key) else {
        return Vec::new();
    };
    cipher
        .encrypt(nonce.into(), Payload { msg: plaintext, aad })
        .unwrap_or_default()
}

pub fn chacha_open(
    key: &[u8],
    nonce: &[u8; 12],
    ciphertext_and_tag: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    chacha(key)?
        .decrypt(
            nonce.into(),
            Payload {
                msg: ciphertext_and_tag,
                aad,
            },
        )
        .map_err(|_| CryptoError::BadTag)
}

/// Four zero bytes followed by the counter in eight little-endian bytes.
pub fn nonce64(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; NONCE_SIZE];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

/// Four zero bytes followed by up to eight bytes of the label's ASCII encoding.
pub fn nonce_label(label: &str) -> [u8; 12] {
    let mut nonce = [0u8; NONCE_SIZE];
    let ascii: Vec<u8> = label
        .chars()
        .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
        .collect();
    let count = ascii.len().min(LABEL_SIZE);
    nonce[4..4 + count].copy_from_slice(&ascii[..count]);
    nonce
}

/// AES-128 in CTR mode with a 128-bit big-endian counter, as the JVM's AES/CTR/NoPadding.
pub fn aes_ctr128(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut output = data.to_vec();
    let mut cipher = ctr::Ctr128BE::<Aes128>::new(key.into(), iv.into());
    cipher.apply_keystream(&mut output);
    output
}
