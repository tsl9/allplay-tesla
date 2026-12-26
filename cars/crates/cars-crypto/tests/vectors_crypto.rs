// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AirPlayCrypto.kt, com/shilapi/xcertplay/airplay/MfiSapAuthSetup.kt).

#![allow(clippy::unwrap_used)]

#[allow(dead_code)]
#[path = "../../cars-plist/tests/support/vectors_json.rs"]
mod vectors_json;

use cars_crypto::{
    FixedRandom, aes_ctr128, chacha_open, chacha_seal, ed25519_generate, ed25519_sign, ed25519_verify, hkdf_sha512,
    nonce_label, nonce64, sha1, sha256, sha512, x25519_generate, x25519_shared,
};
use vectors_json::Json;

#[test]
fn jvm_crypto_vectors() {
    for case in Json::cases(include_str!("../../../testdata/vectors/crypto.json")) {
        let inputs = case.field("inputs");
        let outputs = case.field("outputs");
        let name = case.field("name").text();
        let input = |key| inputs.field(key).hex();
        let check = |field, bytes: &[u8]| case.assert_bytes(field, bytes);
        let rng = FixedRandom::new(case.field("random").hex());

        match name {
            "hash" => {
                let data = input("data");
                check("sha1", &sha1(&[&data]));
                check("sha256", &sha256(&[&data]));
                check("sha512", &sha512(&[&data]));
            }
            "aes_ctr128" => {
                let key = input("key").try_into().unwrap();
                let iv = input("iv").try_into().unwrap();
                let data = input("data");
                check("ciphertext", &aes_ctr128(&key, &iv, &data));
                assert_eq!(aes_ctr128(&key, &iv, &outputs.field("ciphertext").hex()), data);
            }
            "hkdf_sha512" => check(
                "derived",
                &hkdf_sha512(
                    &input("ikm"),
                    &input("salt"),
                    &input("info"),
                    inputs.field("length").int(),
                ),
            ),
            "nonce64" | "nonce_label" => {
                let nonce = match inputs.get("counter") {
                    Some(counter) => nonce64(counter.int()),
                    None => nonce_label(inputs.field("label").text()),
                };
                let key = input("key");
                let aad = input("aad");
                check("nonce", &nonce);
                check("sealed", &chacha_seal(&key, &nonce, &input("plaintext"), &aad));
                let opened = chacha_open(&key, &nonce, &outputs.field("sealed").hex(), &aad).unwrap();
                check("opened", &opened);
            }
            "x25519" => {
                let local = x25519_generate(&rng);
                let peer = x25519_generate(&rng);
                assert_eq!(local.private_key.as_slice(), input("private_key"));
                assert_eq!(peer.public_key.as_slice(), input("peer_public_key"));
                check("public_key", &local.public_key);
                check("peer_private_key", &peer.private_key);
                check("shared", &x25519_shared(&local.private_key, &peer.public_key));
                check("shared", &x25519_shared(&peer.private_key, &local.public_key));
            }
            "ed25519" => {
                let signing = ed25519_generate(&rng);
                let mut data = input("data");
                let signature = outputs.field("signature").hex();
                check("private_key", &signing.private_key);
                check("public_key", &signing.public_key);
                check("signature", &ed25519_sign(&signing.private_key, &data));
                assert_eq!(
                    ed25519_verify(&signing.public_key, &data, &signature),
                    outputs.field("verified").bool(),
                );
                data.push(0);
                assert_eq!(
                    ed25519_verify(&signing.public_key, &data, &signature),
                    outputs.field("modified_verified").bool(),
                );
            }
            _ => panic!("unhandled crypto vector {name}"),
        }
        assert_eq!(rng.remaining(), 0, "{name}");
    }
}
