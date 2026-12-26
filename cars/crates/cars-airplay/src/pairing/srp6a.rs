// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/Srp6a.kt).

use std::sync::LazyLock;

use cars_crypto::{RandomSource, sha512};
use num_bigint::BigUint;

const SALT_BYTES: usize = 16;
const PRIVATE_BYTES: usize = 32;
const N_BYTES: usize = 384;
const N_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183",
    "995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A",
    "85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7AB",
    "F5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D8",
    "7602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208",
    "E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
);

static MODULUS: LazyLock<BigUint> = LazyLock::new(|| {
    BigUint::parse_bytes(N_HEX.as_bytes(), 16).unwrap_or_else(|| unreachable!("invalid RFC 5054 modulus"))
});
static MULTIPLIER: LazyLock<BigUint> =
    LazyLock::new(|| BigUint::from_bytes_be(&sha512(&[&MODULUS.to_bytes_be(), &Srp6a::pad(&Srp6a::generator())])));

pub struct Srp6a;

impl Srp6a {
    pub fn start(username: &str, password: &str, rng: &dyn RandomSource) -> Srp6aSession {
        let mut salt = [0; SALT_BYTES];
        let mut private = [0; PRIVATE_BYTES];
        rng.fill(&mut salt);
        rng.fill(&mut private);
        Self::start_with(username, password, &salt, &private)
    }

    pub fn start_with(username: &str, password: &str, salt: &[u8], private: &[u8]) -> Srp6aSession {
        let identifier = username.as_bytes();
        let credentials = sha512(&[identifier, b":", password.as_bytes()]);
        let exponent = BigUint::from_bytes_be(&sha512(&[salt, &credentials]));
        let generator = Self::generator();
        let verifier = generator.modpow(&exponent, &MODULUS);
        let private_exponent = BigUint::from_bytes_be(private);
        let public = (&*MULTIPLIER * &verifier + generator.modpow(&private_exponent, &MODULUS)) % &*MODULUS;
        Srp6aSession {
            salt: salt.to_vec(),
            public_key: Self::pad(&public),
            identifier: identifier.to_vec(),
            verifier,
            private_exponent,
        }
    }

    pub fn pad(value: &BigUint) -> Vec<u8> {
        let bytes = value.to_bytes_be();
        if bytes.len() >= N_BYTES {
            return bytes;
        }
        let mut padded = vec![0; N_BYTES - bytes.len()];
        padded.extend_from_slice(&bytes);
        padded
    }

    pub fn modulus() -> &'static BigUint {
        &MODULUS
    }

    pub fn generator() -> BigUint {
        BigUint::from(5u8)
    }
}

pub struct Srp6aResult {
    pub session_key: [u8; 64],
    pub server_proof: [u8; 64],
}

pub struct Srp6aSession {
    pub salt: Vec<u8>,
    pub public_key: Vec<u8>,
    identifier: Vec<u8>,
    verifier: BigUint,
    private_exponent: BigUint,
}

impl Srp6aSession {
    fn shared_secret(&self, public: &BigUint, padded: &[u8]) -> Option<BigUint> {
        let modulus = Srp6a::modulus();
        let reduced = public % modulus;
        if reduced == BigUint::ZERO {
            return None;
        }
        let scramble = BigUint::from_bytes_be(&sha512(&[padded, &self.public_key]));
        let base = (reduced * self.verifier.modpow(&scramble, modulus)) % modulus;
        Some(base.modpow(&self.private_exponent, modulus))
    }

    pub fn verify(&self, public_key_a: &[u8], client_proof: &[u8]) -> Option<Srp6aResult> {
        let public = BigUint::from_bytes_be(public_key_a);
        let padded = Srp6a::pad(&public);
        let shared = self.shared_secret(&public, &padded)?;
        let session_key = sha512(&[&shared.to_bytes_be()]);
        let mut hash_xor = sha512(&[&MODULUS.to_bytes_be()]);
        for (byte, other) in hash_xor.iter_mut().zip(sha512(&[&Srp6a::generator().to_bytes_be()])) {
            *byte ^= other;
        }
        let expected = sha512(&[
            &hash_xor,
            &sha512(&[&self.identifier]),
            &self.salt,
            &padded,
            &self.public_key,
            &session_key,
        ]);
        if expected != client_proof {
            return None;
        }
        Some(Srp6aResult {
            session_key,
            server_proof: sha512(&[&padded, client_proof, &session_key]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cars_core::bytes::from_hex;
    use cars_crypto::FixedRandom;

    #[test]
    fn short_public_value_is_padded_but_shared_secret_is_not() {
        let session = Srp6a::start_with("user", "pin", &[0; 16], &[0; 32]);
        let mut padded = [0; 384];
        padded[383] = 1;
        let key = sha512(&[&[1]]);
        let mut group = sha512(&[&MODULUS.to_bytes_be()]);
        for (byte, other) in group.iter_mut().zip(sha512(&[&[5]])) {
            *byte ^= other;
        }
        let proof = sha512(&[
            &group,
            &sha512(&[b"user"]),
            &session.salt,
            &padded,
            &session.public_key,
            &key,
        ]);
        let result = session.verify(&[0, 1], &proof).unwrap();
        assert_eq!(result.session_key, key);
        assert_eq!(result.server_proof, sha512(&[&padded, &proof, &key]));
    }

    #[test]
    fn homekit_3072_sha512() {
        let (_, vector) = include_str!("../../../../testdata/vectors/srp.json")
            .split_once("homekit_3072_sha512")
            .unwrap();
        let field = |name: &str| {
            let (_, value) = vector.split_once(&format!("\"{name}\": \"")).unwrap();
            from_hex(value.split_once('"').unwrap().0).unwrap()
        };
        let session = Srp6a::start_with("alice", "password123", &field("salt"), &field("b"));
        assert_eq!(session.public_key, field("B"));
        let public = BigUint::from_bytes_be(&field("A"));
        let shared = session.shared_secret(&public, &Srp6a::pad(&public)).unwrap();
        assert_eq!(shared.to_bytes_be(), field("S"));
        let result = session.verify(&field("A"), &field("M1")).unwrap();
        assert_eq!(result.session_key.as_slice(), field("K"));
        assert_eq!(result.server_proof.as_slice(), field("M2"));

        let rng = FixedRandom::new(field("random"));
        let replay = Srp6a::start("alice", "password123", &rng);
        assert_eq!(rng.remaining(), 0);
        assert_eq!(replay.salt, session.salt);
        assert_eq!(replay.public_key, session.public_key);
        assert!(replay.verify(&[], &field("M1")).is_none());
        assert!(replay.verify(&MODULUS.to_bytes_be(), &field("M1")).is_none());
    }
}
