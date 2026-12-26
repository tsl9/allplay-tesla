// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/PairSetup.kt, com/shilapi/xcertplay/airplay/PairVerify.kt, com/shilapi/xcertplay/airplay/MfiSapAuthSetup.kt).

use cars_airplay::AirPlayError;
use cars_airplay::pairing::srp6a::Srp6a;
use cars_airplay::pairing::tlv8::*;
use cars_airplay::rtsp::HeaderMap;
use cars_crypto::{
    RandomSource, aes_ctr128, chacha_open, chacha_seal, ed25519_sign, ed25519_verify, hkdf_sha512, nonce_label, sha1,
    sha512, x25519_generate, x25519_shared,
};
use num_bigint::BigUint;

use super::{FakePhone, protocol};

const SETUP_USERNAME: &[u8] = b"Pair-Setup";
const SETUP_PIN: &[u8] = b"3939";
const PAIRING: &str = "application/pairing+tlv8";
const OCTET_STREAM: &str = "application/octet-stream";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessoryPairing {
    pub identifier: String,
    pub public_key: [u8; 32],
}

pub struct AuthSetupResponse {
    pub certificate: Vec<u8>,
    pub signature: Vec<u8>,
    pub intermediate_certificate: Option<Vec<u8>>,
}

impl FakePhone {
    pub fn pair_setup(&mut self) -> Result<AccessoryPairing, AirPlayError> {
        self.require_plaintext_pairing()?;
        let m2 = self.pair_exchange("/pair-setup", &[(TYPE_STATE, &[1]), (TYPE_METHOD, &[0])], 2)?;
        let srp = SrpProof::new(field(&m2, TYPE_SALT)?, field(&m2, TYPE_PUBLIC_KEY)?, self.rng.as_ref())?;
        let m4 = self.pair_exchange(
            "/pair-setup",
            &[
                (TYPE_STATE, &[3]),
                (TYPE_PUBLIC_KEY, &srp.public),
                (TYPE_PROOF, &srp.client_proof),
            ],
            4,
        )?;
        if field(&m4, TYPE_PROOF)? != srp.server_proof {
            return Err(pairing_error("Invalid pair-setup server proof"));
        }

        let id = self.identity.pairing_id.as_bytes();
        let public_key = self.identity.public_key;
        let signing_key = hkdf_sha512(
            &srp.session_key,
            b"Pair-Setup-Controller-Sign-Salt",
            b"Pair-Setup-Controller-Sign-Info",
            32,
        );
        let signed = [&signing_key, id, &public_key].concat();
        let signature = ed25519_sign(&self.identity.private_key, &signed);
        let key = hkdf_sha512(
            &srp.session_key,
            b"Pair-Setup-Encrypt-Salt",
            b"Pair-Setup-Encrypt-Info",
            32,
        );
        let m5 = seal_exchange(
            &key,
            "PS-Msg05",
            &[
                (TYPE_IDENTIFIER, id),
                (TYPE_PUBLIC_KEY, &public_key),
                (TYPE_SIGNATURE, &signature),
            ],
        );
        let m6 = self.pair_exchange("/pair-setup", &[(TYPE_STATE, &[5]), (TYPE_ENCRYPTED_DATA, &m5)], 6)?;
        let accessory = open_exchange(&key, "PS-Msg06", &m6)?;
        let identifier = field(&accessory, TYPE_IDENTIFIER)?;
        let public_key = public_key_field(&accessory)?;
        let signing_key = hkdf_sha512(
            &srp.session_key,
            b"Pair-Setup-Accessory-Sign-Salt",
            b"Pair-Setup-Accessory-Sign-Info",
            32,
        );
        let signed = [&signing_key, identifier, public_key].concat();
        if !ed25519_verify(public_key, &signed, field(&accessory, TYPE_SIGNATURE)?) {
            return Err(pairing_error("Invalid pair-setup accessory signature"));
        }
        let identifier = std::str::from_utf8(identifier)
            .map_err(|_| pairing_error("Invalid pair-setup accessory identifier"))?
            .to_owned();
        Ok(AccessoryPairing {
            identifier,
            public_key: *public_key,
        })
    }

    /// Verifies a paired accessory and switches control framing after the plaintext M4 response.
    pub fn pair_verify(&mut self, accessory: &AccessoryPairing) -> Result<(), AirPlayError> {
        self.require_plaintext_pairing()?;
        let pair = x25519_generate(self.rng.as_ref());
        let m2 = self.pair_exchange(
            "/pair-verify",
            &[(TYPE_STATE, &[1]), (TYPE_PUBLIC_KEY, &pair.public_key)],
            2,
        )?;
        let peer_key = public_key_field(&m2)?;
        let shared = x25519_shared(&pair.private_key, peer_key);
        if shared == [0; 32] {
            return Err(pairing_error("Invalid pair-verify shared secret"));
        }
        let key = hkdf_sha512(&shared, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info", 32);
        let sub = open_exchange(&key, "PV-Msg02", &m2)?;
        let id = field(&sub, TYPE_IDENTIFIER)?;
        let signed = [peer_key.as_slice(), id, &pair.public_key].concat();
        if id != accessory.identifier.as_bytes()
            || !ed25519_verify(&accessory.public_key, &signed, field(&sub, TYPE_SIGNATURE)?)
        {
            return Err(pairing_error("Invalid pair-verify accessory identity or signature"));
        }

        let id = self.identity.pairing_id.as_bytes();
        let signed = [pair.public_key.as_slice(), id, peer_key].concat();
        let signature = ed25519_sign(&self.identity.private_key, &signed);
        let m3 = seal_exchange(&key, "PV-Msg03", &[(TYPE_IDENTIFIER, id), (TYPE_SIGNATURE, &signature)]);
        self.pair_exchange("/pair-verify", &[(TYPE_STATE, &[3]), (TYPE_ENCRYPTED_DATA, &m3)], 4)?;

        let read = hkdf_sha512(&shared, b"Control-Salt", b"Control-Read-Encryption-Key", 32);
        let write = hkdf_sha512(&shared, b"Control-Salt", b"Control-Write-Encryption-Key", 32);
        self.control.enable_encryption(read, write)?;
        self.shared = Some(shared);
        Ok(())
    }

    /// Uses verified control to parse the SAP response and open its signature for fixture assertions.
    pub fn auth_setup(&mut self) -> Result<AuthSetupResponse, AirPlayError> {
        self.shared_secret()?;
        let pair = x25519_generate(self.rng.as_ref());
        let request = [&[1u8][..], &pair.public_key].concat();
        let reply = self
            .request(
                "POST",
                "/auth-setup",
                &HeaderMap::from([("Content-Type", OCTET_STREAM)]),
                &request,
            )?
            .ok()?;
        parse_auth_setup(&reply.body, &pair.private_key)
    }

    fn require_plaintext_pairing(&self) -> Result<(), AirPlayError> {
        if self.shared.is_some() {
            Err(AirPlayError::IllegalState("Control channel is already paired".into()))
        } else {
            Ok(())
        }
    }

    fn pair_exchange(
        &mut self,
        path: &str,
        items: &[Tlv8Item<'_>],
        expected_state: u8,
    ) -> Result<Tlv8Map, AirPlayError> {
        let reply = self
            .request(
                "POST",
                path,
                &HeaderMap::from([("Content-Type", PAIRING)]),
                &Tlv8Codec::encode(items),
            )?
            .ok()?;
        let tlv = Tlv8Codec::decode(&reply.body);
        if let Some(error) = tlv.get(&TYPE_ERROR) {
            return Err(pairing_error(format!("{path} returned pairing error {error:?}")));
        }
        if field(&tlv, TYPE_STATE)? != [expected_state] {
            return Err(pairing_error(format!("{path} expected pairing state {expected_state}")));
        }
        Ok(tlv)
    }
}

struct SrpProof {
    public: Vec<u8>,
    client_proof: [u8; 64],
    session_key: [u8; 64],
    server_proof: [u8; 64],
}

impl SrpProof {
    fn new(salt: &[u8], server_public: &[u8], rng: &dyn RandomSource) -> Result<Self, AirPlayError> {
        let modulus = Srp6a::modulus();
        let modulus_bytes = modulus.to_bytes_be();
        let generator = Srp6a::generator();
        if salt.len() != 16 || server_public.len() != modulus_bytes.len() {
            return Err(pairing_error("Invalid pair-setup SRP salt or public key size"));
        }
        let server_public_value = BigUint::from_bytes_be(server_public);
        if server_public_value == BigUint::ZERO || &server_public_value >= modulus {
            return Err(pairing_error("Invalid pair-setup SRP public key"));
        }

        let mut private = [0; 32];
        rng.fill(&mut private);
        let private = BigUint::from_bytes_be(&private);
        if private == BigUint::ZERO {
            return Err(pairing_error("Invalid pair-setup SRP private exponent"));
        }
        let public = Srp6a::pad(&generator.modpow(&private, modulus));
        let multiplier = BigUint::from_bytes_be(&sha512(&[&modulus_bytes, &Srp6a::pad(&generator)]));
        let scramble = BigUint::from_bytes_be(&sha512(&[&public, server_public]));
        let credentials = sha512(&[SETUP_USERNAME, b":", SETUP_PIN]);
        let password_exponent = BigUint::from_bytes_be(&sha512(&[salt, &credentials]));
        let verifier = generator.modpow(&password_exponent, modulus);
        let base = (server_public_value + modulus - (multiplier * verifier) % modulus) % modulus;
        if base == BigUint::ZERO || scramble == BigUint::ZERO {
            return Err(pairing_error("Invalid pair-setup SRP challenge"));
        }
        let secret = base.modpow(&(private + scramble * password_exponent), modulus);
        let session_key = sha512(&[&secret.to_bytes_be()]);
        let mut group_hash = sha512(&[&modulus_bytes]);
        for (byte, other) in group_hash.iter_mut().zip(sha512(&[&generator.to_bytes_be()])) {
            *byte ^= other;
        }
        let client_proof = sha512(&[
            &group_hash,
            &sha512(&[SETUP_USERNAME]),
            salt,
            &public,
            server_public,
            &session_key,
        ]);
        let server_proof = sha512(&[&public, &client_proof, &session_key]);
        Ok(Self {
            public,
            client_proof,
            session_key,
            server_proof,
        })
    }
}

fn field(tlv: &Tlv8Map, tag: u8) -> Result<&[u8], AirPlayError> {
    tlv.get(&tag)
        .filter(|field| !field.is_empty())
        .map(Vec::as_slice)
        .ok_or_else(|| pairing_error(format!("Missing pairing field {tag}")))
}

fn public_key_field(tlv: &Tlv8Map) -> Result<&[u8; 32], AirPlayError> {
    field(tlv, TYPE_PUBLIC_KEY)?
        .try_into()
        .map_err(|_| pairing_error("Invalid pairing public key length"))
}

fn seal_exchange(key: &[u8], label: &str, items: &[Tlv8Item<'_>]) -> Vec<u8> {
    chacha_seal(key, &nonce_label(label), &Tlv8Codec::encode(items), &[])
}

fn open_exchange(key: &[u8], label: &str, tlv: &Tlv8Map) -> Result<Tlv8Map, AirPlayError> {
    let plaintext = chacha_open(key, &nonce_label(label), field(tlv, TYPE_ENCRYPTED_DATA)?, &[])?;
    Ok(Tlv8Codec::decode(&plaintext))
}

fn pairing_error(message: impl Into<String>) -> AirPlayError {
    AirPlayError::Pairing(message.into())
}

pub(super) fn parse_auth_setup(body: &[u8], private: &[u8; 32]) -> Result<AuthSetupResponse, AirPlayError> {
    let (peer, rest) = body
        .split_first_chunk::<32>()
        .ok_or_else(|| protocol("Truncated auth-setup public key"))?;
    let (certificate, rest) = auth_field(rest)?;
    let (encrypted_signature, rest) = auth_field(rest)?;
    let intermediate_certificate = if rest.is_empty() {
        None
    } else {
        let (field, trailing) = auth_field(rest)?;
        if !trailing.is_empty() {
            return Err(protocol("Unexpected trailing auth-setup bytes"));
        }
        Some(parse_intermediate(field)?.to_vec())
    };
    let shared = x25519_shared(private, peer);
    if shared == [0; 32] {
        return Err(AirPlayError::Authentication("Invalid auth-setup shared secret".into()));
    }
    let mut key = [0; 16];
    let mut iv = [0; 16];
    key.copy_from_slice(&sha1(&[b"AES-KEY", &shared])[..16]);
    iv.copy_from_slice(&sha1(&[b"AES-IV", &shared])[..16]);
    Ok(AuthSetupResponse {
        certificate: certificate.to_vec(),
        signature: aes_ctr128(&key, &iv, encrypted_signature),
        intermediate_certificate,
    })
}

fn auth_field(body: &[u8]) -> Result<(&[u8], &[u8]), AirPlayError> {
    let (size, rest) = body
        .split_first_chunk::<4>()
        .ok_or_else(|| protocol("Missing auth-setup field length"))?;
    let size = u32::from_be_bytes(*size) as usize;
    rest.split_at_checked(size)
        .filter(|(field, _)| !field.is_empty())
        .ok_or_else(|| protocol("Invalid auth-setup field size"))
}

fn parse_intermediate(field: &[u8]) -> Result<&[u8], AirPlayError> {
    let blob = field
        .strip_prefix(b"\xe1\x44baIC")
        .ok_or_else(|| protocol("Invalid auth-setup BAA field"))?;
    let (size, cert) = match blob {
        [size @ 0x70..=0x90, cert @ ..] => (u32::from(*size - 0x70), cert),
        [0x91, size, cert @ ..] => (u32::from(*size), cert),
        [0x92, low, high, cert @ ..] => (u32::from(u16::from_le_bytes([*low, *high])), cert),
        [0x93, a, b, c, d, cert @ ..] => (u32::from_le_bytes([*a, *b, *c, *d]), cert),
        _ => return Err(protocol("Invalid auth-setup BAA field length")),
    };
    if size == 0 || size as usize != cert.len() {
        return Err(protocol("Invalid auth-setup BAA certificate size"));
    }
    Ok(cert)
}
