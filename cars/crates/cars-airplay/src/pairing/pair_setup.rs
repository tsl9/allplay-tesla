// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/PairSetup.kt).

use std::sync::Arc;

use cars_core::bytes::concat_bytes;
use cars_crypto::{RandomSource, chacha_open, chacha_seal, ed25519_sign, ed25519_verify, hkdf_sha512, nonce_label};

use super::srp6a::{Srp6a, Srp6aSession};
use super::tlv8::*;
use crate::{AirPlayIdentity, PairingStore};

const SETUP_USERNAME: &str = "Pair-Setup";
const SETUP_CODE: &str = "3939";
const ENCRYPT_SALT: &[u8] = b"Pair-Setup-Encrypt-Salt";
const ENCRYPT_INFO: &[u8] = b"Pair-Setup-Encrypt-Info";
const CONTROLLER_SIGN_SALT: &[u8] = b"Pair-Setup-Controller-Sign-Salt";
const CONTROLLER_SIGN_INFO: &[u8] = b"Pair-Setup-Controller-Sign-Info";
const ACCESSORY_SIGN_SALT: &[u8] = b"Pair-Setup-Accessory-Sign-Salt";
const ACCESSORY_SIGN_INFO: &[u8] = b"Pair-Setup-Accessory-Sign-Info";
const MSG05: &str = "PS-Msg05";
const MSG06: &str = "PS-Msg06";

pub struct PairSetup {
    identity: AirPlayIdentity,
    pairings: Arc<PairingStore>,
    rng: Arc<dyn RandomSource>,
    srp: Option<Srp6aSession>,
    session_key: Option<[u8; 64]>,
    complete: bool,
}

impl PairSetup {
    pub fn new(identity: AirPlayIdentity, pairings: Arc<PairingStore>, rng: Arc<dyn RandomSource>) -> Self {
        Self {
            identity,
            pairings,
            rng,
            srp: None,
            session_key: None,
            complete: false,
        }
    }

    pub fn complete(&self) -> bool {
        self.complete
    }

    pub fn handle(&mut self, body: &[u8]) -> Vec<u8> {
        let tlv = Tlv8Codec::decode(body);
        match state(&tlv) {
            1 => self.m2(),
            3 => self.m4(&tlv).unwrap_or_else(|| err(4)),
            5 => self.m6(&tlv).unwrap_or_else(|| err(6)),
            other => err(other),
        }
    }

    fn m2(&mut self) -> Vec<u8> {
        let session = Srp6a::start(SETUP_USERNAME, SETUP_CODE, self.rng.as_ref());
        let response = Tlv8Codec::encode(&[
            (TYPE_STATE, &[2]),
            (TYPE_PUBLIC_KEY, &session.public_key),
            (TYPE_SALT, &session.salt),
        ]);
        self.srp = Some(session);
        response
    }

    fn m4(&mut self, tlv: &Tlv8Map) -> Option<Vec<u8>> {
        let session = self.srp.as_ref()?;
        let result = session.verify(tlv.get(&TYPE_PUBLIC_KEY)?, tlv.get(&TYPE_PROOF)?)?;
        self.session_key = Some(result.session_key);
        Some(Tlv8Codec::encode(&[
            (TYPE_STATE, &[4]),
            (TYPE_PROOF, &result.server_proof),
        ]))
    }

    fn m6(&mut self, tlv: &Tlv8Map) -> Option<Vec<u8>> {
        let encrypted = tlv.get(&TYPE_ENCRYPTED_DATA)?;
        let key = self.session_key.as_ref()?;
        let encryption_key = hkdf_sha512(key, ENCRYPT_SALT, ENCRYPT_INFO, 32);
        let Ok(plaintext) = chacha_open(&encryption_key, &nonce_label(MSG05), encrypted, &[]) else {
            return Some(err(5));
        };
        let sub = Tlv8Codec::decode(&plaintext);
        let controller_id = sub.get(&TYPE_IDENTIFIER)?;
        let controller_ltpk = sub.get(&TYPE_PUBLIC_KEY)?;
        let controller_signature = sub.get(&TYPE_SIGNATURE)?;
        let controller_sign_key = hkdf_sha512(key, CONTROLLER_SIGN_SALT, CONTROLLER_SIGN_INFO, 32);
        let controller_sign_data = concat_bytes(&[&controller_sign_key, controller_id, controller_ltpk]);
        if !ed25519_verify(controller_ltpk, &controller_sign_data, controller_signature) {
            return None;
        }
        self.pairings
            .save(&String::from_utf8_lossy(controller_id), controller_ltpk);

        let accessory_id = self.identity.pairing_id.as_bytes();
        let accessory_sign_key = hkdf_sha512(key, ACCESSORY_SIGN_SALT, ACCESSORY_SIGN_INFO, 32);
        let accessory_sign_data = concat_bytes(&[&accessory_sign_key, accessory_id, &self.identity.public_key]);
        let accessory_signature = ed25519_sign(&self.identity.private_key, &accessory_sign_data);
        let sub_response = Tlv8Codec::encode(&[
            (TYPE_IDENTIFIER, accessory_id),
            (TYPE_PUBLIC_KEY, &self.identity.public_key),
            (TYPE_SIGNATURE, &accessory_signature),
        ]);
        let sealed = chacha_seal(&encryption_key, &nonce_label(MSG06), &sub_response, &[]);
        self.complete = true;
        Some(Tlv8Codec::encode(&[(TYPE_STATE, &[6]), (TYPE_ENCRYPTED_DATA, &sealed)]))
    }
}
