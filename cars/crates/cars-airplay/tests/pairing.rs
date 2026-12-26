#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use cars_airplay::auth_setup::MfiSapAuthSetup;
use cars_airplay::pairing::pair_setup::PairSetup;
use cars_airplay::pairing::pair_verify::PairVerify;
use cars_airplay::pairing::srp6a::Srp6a;
use cars_airplay::pairing::tlv8::{Tlv8Codec, Tlv8Map};
use cars_airplay::{AirPlayIdentity, PairingStore};
use cars_core::bytes::concat_bytes;
use cars_crypto::{
    Ed25519KeyPair, FixedRandom, RandomSource, aes_ctr128, chacha_open, chacha_seal, ed25519_generate, ed25519_sign,
    ed25519_verify, hkdf_sha512, nonce_label, nonce64, sha1, sha256, sha512, x25519_generate, x25519_shared,
};
use cars_mfi::{
    BaaCertificatePair, DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH, MfiAuthenticator, MfiCertificateType, MfiError,
};
use num_bigint::BigUint;

const CONTROLLER_ID: &str = "test-controller";

fn derive(key: &[u8], purpose: &str) -> Vec<u8> {
    hkdf_sha512(
        key,
        format!("{purpose}-Salt").as_bytes(),
        format!("{purpose}-Info").as_bytes(),
        32,
    )
}

fn open_message(outer: &Tlv8Map, key: &[u8], label: &str) -> Tlv8Map {
    let plaintext = chacha_open(key, &nonce_label(label), &outer[&5], &[]).unwrap();
    Tlv8Codec::decode(&plaintext)
}

fn sealed_message(state: u8, key: &[u8], label: &str, inner: &[u8]) -> Vec<u8> {
    let sealed = chacha_seal(key, &nonce_label(label), inner, &[]);
    Tlv8Codec::encode(&[(6, &[state]), (5, &sealed)])
}

struct Controller {
    keys: Ed25519KeyPair,
    rng: Arc<dyn RandomSource>,
}

struct Proof {
    public: Vec<u8>,
    proof: [u8; 64],
    key: [u8; 64],
}

impl Proof {
    fn message(&self) -> Vec<u8> {
        Tlv8Codec::encode(&[(6, &[3]), (3, &self.public), (4, &self.proof)])
    }
}

impl Controller {
    fn new() -> Self {
        let rng = Arc::new(FixedRandom::new((0..=255).rev().collect::<Vec<_>>()));
        Self {
            keys: ed25519_generate(rng.as_ref()),
            rng,
        }
    }

    fn start_setup(&self, setup: &mut PairSetup, pin: &str) -> Proof {
        let reply = Tlv8Codec::decode(&setup.handle(&[6, 1, 1, 0, 1, 0]));
        assert_eq!(reply[&6], [2]);
        let salt = &reply[&2];
        let server = &reply[&3];
        assert_eq!(salt.len(), 16);
        assert_eq!(server.len(), 384);
        let modulus = Srp6a::modulus();
        let generator = BigUint::from(5u8);
        let mut private = [0; 32];
        self.rng.fill(&mut private);
        let private = BigUint::from_bytes_be(&private);
        let public = Srp6a::pad(&generator.modpow(&private, modulus));
        let multiplier = BigUint::from_bytes_be(&sha512(&[&modulus.to_bytes_be(), &Srp6a::pad(&generator)]));
        let credentials = sha512(&[format!("Pair-Setup:{pin}").as_bytes()]);
        let exponent = BigUint::from_bytes_be(&sha512(&[salt, &credentials]));
        let scramble = BigUint::from_bytes_be(&sha512(&[&public, server]));
        let offset = (multiplier * generator.modpow(&exponent, modulus)) % modulus;
        let base = BigUint::from_bytes_be(server) + modulus - offset;
        let shared = base.modpow(&(private + scramble * exponent), modulus);
        let key = sha512(&[&shared.to_bytes_be()]);
        let mut group = sha512(&[&modulus.to_bytes_be()]);
        for (byte, other) in group.iter_mut().zip(sha512(&[&[5]])) {
            *byte ^= other;
        }
        let proof = sha512(&[&group, &sha512(&[b"Pair-Setup"]), salt, &public, server, &key]);
        Proof { public, proof, key }
    }

    fn finish_setup(&self, setup: &mut PairSetup, proof: &Proof, tamper: bool) -> Vec<u8> {
        let reply = Tlv8Codec::decode(&setup.handle(&proof.message()));
        assert_eq!(reply[&6], [4]);
        assert_eq!(reply[&4], sha512(&[&proof.public, &proof.proof, &proof.key]));
        let controller_id = CONTROLLER_ID.as_bytes();
        let signing_key = derive(&proof.key, "Pair-Setup-Controller-Sign");
        let data = concat_bytes(&[&signing_key, controller_id, &self.keys.public_key]);
        let mut signature = ed25519_sign(&self.keys.private_key, &data);
        if tamper {
            signature[0] ^= 1;
        }
        let inner = Tlv8Codec::encode(&[(1, controller_id), (3, &self.keys.public_key), (10, &signature)]);
        let key = derive(&proof.key, "Pair-Setup-Encrypt");
        setup.handle(&sealed_message(5, &key, "PS-Msg05", &inner))
    }

    fn verify(&self, verify: &mut PairVerify, accessory: &AirPlayIdentity, tamper: bool) -> ([u8; 32], Vec<u8>) {
        let ephemeral = x25519_generate(self.rng.as_ref());
        let request = Tlv8Codec::encode(&[(6, &[1]), (3, &ephemeral.public_key)]);
        let reply = Tlv8Codec::decode(&verify.handle(&request));
        assert_eq!(reply[&6], [2]);
        assert!(!verify.is_verified());
        assert!(verify.control_keys().is_none());
        let peer = reply[&3].as_slice().try_into().unwrap();
        let shared = x25519_shared(&ephemeral.private_key, peer);
        let key = derive(&shared, "Pair-Verify-Encrypt");
        let sub = open_message(&reply, &key, "PV-Msg02");
        assert_eq!(sub[&1], accessory.pairing_id.as_bytes());
        let signed = concat_bytes(&[peer, &sub[&1], &ephemeral.public_key]);
        assert!(ed25519_verify(&accessory.public_key, &signed, &sub[&10]));
        let identifier = CONTROLLER_ID.as_bytes();
        let data = concat_bytes(&[&ephemeral.public_key, identifier, peer]);
        let mut signature = ed25519_sign(&self.keys.private_key, &data);
        if tamper {
            signature[42] ^= 1;
        }
        let inner = Tlv8Codec::encode(&[(1, identifier), (10, &signature)]);
        (shared, verify.handle(&sealed_message(3, &key, "PV-Msg03", &inner)))
    }
}

fn accessory() -> (AirPlayIdentity, Arc<PairingStore>, Arc<FixedRandom>) {
    let rng = Arc::new(FixedRandom::new((0..128).collect::<Vec<_>>()));
    let identity = AirPlayIdentity::generate(rng.as_ref());
    assert_eq!(identity.pairing_id, "20212223-2425-4627-a829-2a2b2c2d2e2f");
    assert_eq!(rng.consumed(), 48);
    (identity, Arc::new(PairingStore::new(None)), rng)
}

#[test]
fn setup_verify_and_exchange_control_messages() {
    let controller = Controller::new();
    let (identity, store, rng) = accessory();
    let mut setup = PairSetup::new(identity.clone(), store.clone(), rng.clone());
    let proof = controller.start_setup(&mut setup, "3939");
    let reply = Tlv8Codec::decode(&controller.finish_setup(&mut setup, &proof, false));
    assert_eq!(reply[&6], [6]);
    let sub = open_message(&reply, &derive(&proof.key, "Pair-Setup-Encrypt"), "PS-Msg06");
    assert_eq!(sub[&1], identity.pairing_id.as_bytes());
    assert_eq!(sub[&3], identity.public_key);
    let signed = concat_bytes(&[&derive(&proof.key, "Pair-Setup-Accessory-Sign"), &sub[&1], &sub[&3]]);
    assert!(ed25519_verify(&sub[&3], &signed, &sub[&10]));
    assert!(setup.complete());
    assert_eq!(store.get(CONTROLLER_ID).unwrap(), controller.keys.public_key);
    let mut verify = PairVerify::new(identity.clone(), store.clone(), rng.clone());
    let (shared, reply) = controller.verify(&mut verify, &identity, false);
    assert_eq!(reply, [6, 1, 4]);
    assert!(verify.is_verified());
    assert_eq!(verify.verified_controller_id(), Some(CONTROLLER_ID));
    assert_eq!(verify.shared(), Some(&shared));
    assert_eq!(rng.remaining(), 0);
    let keys = verify.control_keys().unwrap();
    let write = hkdf_sha512(&shared, b"Control-Salt", b"Control-Write-Encryption-Key", 32);
    let read = hkdf_sha512(&shared, b"Control-Salt", b"Control-Read-Encryption-Key", 32);
    let request = chacha_seal(&write, &nonce64(0), b"hello", &[5, 0]);
    assert_eq!(
        chacha_open(&keys.read_key, &nonce64(0), &request, &[5, 0]).unwrap(),
        b"hello"
    );
    let response = chacha_seal(&keys.write_key, &nonce64(0), b"world", &[5, 0]);
    assert_eq!(chacha_open(&read, &nonce64(0), &response, &[5, 0]).unwrap(), b"world");
    store.clear();
    assert!(store.get(CONTROLLER_ID).is_none());
}

#[test]
fn wrong_pin_and_tampered_proof_fail_at_m4() {
    for pin in ["1234", "3939"] {
        let (identity, store, rng) = accessory();
        let mut setup = PairSetup::new(identity, store.clone(), rng);
        let mut proof = Controller::new().start_setup(&mut setup, pin);
        if pin == "3939" {
            proof.proof[17] ^= 1;
        }
        assert_eq!(setup.handle(&proof.message()), [6, 1, 4, 7, 1, 2]);
        assert!(!setup.complete());
        assert!(store.get(CONTROLLER_ID).is_none());
    }
}

#[test]
fn bad_setup_signature_does_not_save_controller() {
    let controller = Controller::new();
    let (identity, store, rng) = accessory();
    let mut setup = PairSetup::new(identity, store.clone(), rng);
    let proof = controller.start_setup(&mut setup, "3939");
    assert_eq!(controller.finish_setup(&mut setup, &proof, true), [6, 1, 6, 7, 1, 2]);
    assert!(!setup.complete());
    assert!(store.get(CONTROLLER_ID).is_none());
}

#[test]
fn unknown_controller_and_bad_verify_signature_do_not_yield_keys() {
    for known in [false, true] {
        let controller = Controller::new();
        let (identity, store, rng) = accessory();
        if known {
            store.save(CONTROLLER_ID, &controller.keys.public_key);
        }
        let mut verify = PairVerify::new(identity.clone(), store, rng);
        let (_, reply) = controller.verify(&mut verify, &identity, known);
        assert_eq!(reply, [6, 1, 4, 7, 1, 2]);
        assert!(!verify.is_verified());
        assert!(verify.verified_controller_id().is_none());
        assert!(verify.control_keys().is_none());
    }
}

#[test]
fn failed_replacement_m1_invalidates_pending_exchange() {
    let controller = Controller::new();
    let (identity, store, rng) = accessory();
    store.save(CONTROLLER_ID, &controller.keys.public_key);
    let mut verify = PairVerify::new(identity.clone(), store, rng);
    let ephemeral = x25519_generate(controller.rng.as_ref());
    let m1 = Tlv8Codec::encode(&[(6, &[1]), (3, &ephemeral.public_key)]);
    let reply = Tlv8Codec::decode(&verify.handle(&m1));
    assert_eq!(reply[&6], [2]);
    let peer: &[u8; 32] = reply[&3].as_slice().try_into().unwrap();
    let shared = x25519_shared(&ephemeral.private_key, peer);
    let key = derive(&shared, "Pair-Verify-Encrypt");
    let identifier = CONTROLLER_ID.as_bytes();
    let data = concat_bytes(&[&ephemeral.public_key, identifier, peer]);
    let signature = ed25519_sign(&controller.keys.private_key, &data);
    let inner = Tlv8Codec::encode(&[(1, identifier), (10, &signature)]);
    let valid_m3 = sealed_message(3, &key, "PV-Msg03", &inner);
    let poisoned_m1 = Tlv8Codec::encode(&[(6, &[1]), (3, &[0u8; 32])]);
    assert_eq!(verify.handle(&poisoned_m1), [6, 1, 1, 7, 1, 2]);
    assert_eq!(verify.handle(&valid_m3), [6, 1, 4, 7, 1, 2]);
    assert!(!verify.is_verified());
    assert!(verify.control_keys().is_none());
}

enum FakeAuthenticator {
    Mfi(u8),
    Baa(usize),
}

impl MfiAuthenticator for FakeAuthenticator {
    fn certificate_type(&self) -> MfiCertificateType {
        match self {
            Self::Mfi(_) => MfiCertificateType::Mfi,
            Self::Baa(_) => MfiCertificateType::Baa,
        }
    }

    fn protocol_major(&self) -> Result<u8, MfiError> {
        match self {
            Self::Mfi(major) => Ok(*major),
            Self::Baa(_) => unreachable!(),
        }
    }

    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        assert!(matches!(self, Self::Mfi(_)));
        assert_eq!(maximum_output_length, DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH);
        Ok(b"fake certificate".to_vec())
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        Ok(concat_bytes(&[b"signed:", challenge]))
    }

    fn baa_certificates(&self) -> Result<BaaCertificatePair, MfiError> {
        match self {
            Self::Baa(size) => BaaCertificatePair::new(b"fake leaf".to_vec(), vec![0x42; *size]),
            Self::Mfi(_) => unreachable!(),
        }
    }
}

fn take_field<'a>(response: &mut &'a [u8]) -> &'a [u8] {
    let (bytes, rest) = response.split_first_chunk::<4>().unwrap();
    let (field, tail) = rest.split_at(u32::from_be_bytes(*bytes) as usize);
    *response = tail;
    field
}

fn auth_exchange(authenticator: FakeAuthenticator, opack_length: &[u8]) {
    let rng = Arc::new(FixedRandom::new((0..64).collect::<Vec<_>>()));
    let controller = x25519_generate(rng.as_ref());
    let request = concat_bytes(&[&[1], &controller.public_key]);
    let response = MfiSapAuthSetup::handle(&request, &authenticator, rng.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(rng.remaining(), 0);
    let (peer, mut fields) = response.split_first_chunk::<32>().unwrap();
    let shared = x25519_shared(&controller.private_key, peer);
    let certificate = take_field(&mut fields);
    let ciphertext = take_field(&mut fields);
    let key = sha1(&[b"AES-KEY", &shared]);
    let iv = sha1(&[b"AES-IV", &shared]);
    let signature = aes_ctr128(key.first_chunk().unwrap(), iv.first_chunk().unwrap(), ciphertext);
    let signed = concat_bytes(&[peer, &controller.public_key]);
    let challenge = match authenticator {
        FakeAuthenticator::Mfi(major) => {
            assert_eq!(certificate, b"fake certificate");
            if major == 2 {
                sha1(&[&signed]).to_vec()
            } else {
                sha256(&[&signed]).to_vec()
            }
        }
        FakeAuthenticator::Baa(size) => {
            assert_eq!(certificate, b"fake leaf");
            let blob = take_field(&mut fields);
            assert_eq!(blob, concat_bytes(&[b"\xe1\x44baIC", opack_length, &vec![0x42; size]]));
            signed
        }
    };
    assert_eq!(signature, concat_bytes(&[b"signed:", &challenge]));
    assert!(fields.is_empty());
}

#[test]
fn auth_setup_decrypts_mfi_v2_and_v3_signatures() {
    auth_exchange(FakeAuthenticator::Mfi(2), &[]);
    auth_exchange(FakeAuthenticator::Mfi(3), &[]);
}

#[test]
fn baa_signs_raw_keys_and_encodes_intermediate_lengths() {
    for (size, length) in [
        (32, &[0x90][..]),
        (33, &[0x91, 33]),
        (255, &[0x91, 255]),
        (256, &[0x92, 0, 1]),
        (65535, &[0x92, 255, 255]),
        (65536, &[0x93, 0, 0, 1, 0]),
    ] {
        auth_exchange(FakeAuthenticator::Baa(size), length);
    }
}

#[test]
fn malformed_auth_requests_and_zero_shared_secret_return_none() {
    let mfi = FakeAuthenticator::Mfi(3);
    let rng = Arc::new(FixedRandom::new((0..32).collect::<Vec<_>>()));
    for input in [&[][..], &[1; 32], &[1; 34], &[2; 33]] {
        assert!(MfiSapAuthSetup::handle(input, &mfi, rng.as_ref()).unwrap().is_none());
    }
    assert_eq!(rng.consumed(), 0);
    let mut low_order = [0; 33];
    low_order[0] = 1;
    assert!(
        MfiSapAuthSetup::handle(&low_order, &mfi, rng.as_ref())
            .unwrap()
            .is_none()
    );
    assert_eq!(rng.consumed(), 32);
}
