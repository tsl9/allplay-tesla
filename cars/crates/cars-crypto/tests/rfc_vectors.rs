#![allow(clippy::unwrap_used)]

use cars_core::bytes::from_hex;
use cars_crypto::*;

fn hex(text: &str) -> Vec<u8> {
    from_hex(text).unwrap()
}

fn hex32(text: &str) -> [u8; 32] {
    hex(text).try_into().unwrap()
}

fn hex12(text: &str) -> [u8; 12] {
    hex(text).try_into().unwrap()
}

const RFC8439_2_8_2_PLAINTEXT: &str = "Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

#[test]
fn rfc8439_2_8_2_seal() {
    let key = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f");
    let nonce = hex12("070000004041424344454647");
    let aad = hex("50515253c0c1c2c3c4c5c6c7");
    let sealed = chacha_seal(&key, &nonce, RFC8439_2_8_2_PLAINTEXT.as_bytes(), &aad);
    let expected = hex(concat!(
        "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6",
        "3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36",
        "92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc",
        "3ff4def08e4b7a9de576d26586cec64b6116",
        "1ae10b594f09e26a7e902ecbd0600691",
    ));
    assert_eq!(sealed, expected);
    assert_eq!(
        chacha_open(&key, &nonce, &sealed, &aad).unwrap(),
        RFC8439_2_8_2_PLAINTEXT.as_bytes()
    );
}

#[test]
fn rfc8439_a_5_open() {
    let key = hex("1c9240a5eb55d38af333888604f6b5f0473917c1402b80099dca5cbc207075c0");
    let nonce = hex12("000000000102030405060708");
    let aad = hex("f33388860000000000004e91");
    let mut sealed = hex(concat!(
        "64a0861575861af460f062c79be643bd5e805cfd345cf389f108670ac76c8cb24c6cfc18755d43eea09ee94e382d26b0",
        "bdb7b73c321b0100d4f03b7f355894cf332f830e710b97ce98c8a84abd0b948114ad176e008d33bd60f982b1ff37c855",
        "9797a06ef4f0ef61c186324e2b3506383606907b6a7c02b0f9f6157b53c867e4b9166c767b804d46a59b5216cde7a4e9",
        "9040c5a40433225ee282a1b0a06c523eaf4534d7f83fa1155b0047718cbc546a0d072b04b3564eea1b422273f548271a",
        "0bb2316053fa76991955ebd63159434ecebb4e466dae5a1073a6727627097a1049e617d91d361094fa68f0ff77987130",
        "305beaba2eda04df997b714d6c6f2c29a6ad5cb4022b02709b",
    ));
    sealed.extend(hex("eead9d67890cbb22392336fea1851f38"));
    let plaintext = chacha_open(&key, &nonce, &sealed, &aad).unwrap();
    let expected = hex(concat!(
        "496e7465726e65742d4472616674732061726520647261667420646f63756d656e74732076616c696420666f722061206d",
        "6178696d756d206f6620736978206d6f6e74687320616e64206d617920626520757064617465642c207265706c616365",
        "642c206f72206f62736f6c65746564206279206f7468657220646f63756d656e747320617420616e792074696d652e20",
        "497420697320696e617070726f70726961746520746f2075736520496e7465726e65742d447261667473206173207265",
        "666572656e6365206d6174657269616c206f7220746f2063697465207468656d206f74686572207468616e206173202f",
        "e2809c776f726b20696e2070726f67726573732e2fe2809d",
    ));
    assert_eq!(plaintext, expected);

    let last = sealed.len() - 1;
    sealed[last] ^= 1;
    assert!(matches!(
        chacha_open(&key, &nonce, &sealed, &aad),
        Err(CryptoError::BadTag)
    ));
}

#[test]
fn chacha_rejects_wrong_key_lengths() {
    let nonce = nonce64(0);
    assert!(chacha_seal(&[0u8; 16], &nonce, b"x", b"").is_empty());
    assert!(matches!(
        chacha_open(&[0u8; 31], &nonce, &[0u8; 17], b""),
        Err(CryptoError::InvalidKeyLength(31))
    ));
}

#[test]
fn chacha_round_trip_without_aad_and_empty_plaintext() {
    let key = [7u8; 32];
    let nonce = nonce_label("PV-Msg02");
    let sealed = chacha_seal(&key, &nonce, b"", b"");
    assert_eq!(sealed.len(), 16);
    assert!(chacha_open(&key, &nonce, &sealed, b"").unwrap().is_empty());
    assert!(chacha_open(&key, &nonce, &sealed[..15], b"").is_err());
}

#[test]
fn rfc7748_5_2_x25519() {
    assert_eq!(
        x25519_shared(
            &hex32("a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4"),
            &hex32("e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c"),
        ),
        hex32("c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552"),
    );
    assert_eq!(
        x25519_shared(
            &hex32("4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d"),
            &hex32("e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493"),
        ),
        hex32("95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957"),
    );
}

#[test]
fn rfc7748_5_2_x25519_iterations() {
    let mut k = [0u8; 32];
    k[0] = 9;
    let mut u = k;
    for iteration in 1..=1_000 {
        let next = x25519_shared(&k, &u);
        u = k;
        k = next;
        if iteration == 1 {
            assert_eq!(
                k,
                hex32("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079")
            );
        }
    }
    assert_eq!(
        k,
        hex32("684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51")
    );
}

#[test]
fn rfc7748_6_1_diffie_hellman() {
    let alice_private = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let bob_private = hex("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
    let alice = x25519_generate(&FixedRandom::new(alice_private));
    let bob = x25519_generate(&FixedRandom::new(bob_private));
    assert_eq!(
        alice.public_key,
        hex32("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")
    );
    assert_eq!(
        bob.public_key,
        hex32("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")
    );
    let shared = hex32("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742");
    assert_eq!(x25519_shared(&alice.private_key, &bob.public_key), shared);
    assert_eq!(x25519_shared(&bob.private_key, &alice.public_key), shared);
}

#[test]
fn x25519_generate_clamps_like_bouncy_castle() {
    let pair = x25519_generate(&FixedRandom::new(vec![0xffu8; 32]));
    assert_eq!(pair.private_key[0], 0xf8);
    assert_eq!(pair.private_key[31], 0x7f);
}

struct Ed25519Case {
    secret: &'static str,
    public: &'static str,
    message: &'static str,
    signature: &'static str,
}

const RFC8032_7_1: [Ed25519Case; 3] = [
    Ed25519Case {
        secret: "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        public: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        message: "",
        signature: "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
    },
    Ed25519Case {
        secret: "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
        public: "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        message: "72",
        signature: "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
    },
    Ed25519Case {
        secret: "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
        public: "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
        message: "af82",
        signature: "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
    },
];

#[test]
fn rfc8032_7_1_ed25519() {
    for case in &RFC8032_7_1 {
        let pair = ed25519_generate(&FixedRandom::new(hex(case.secret)));
        assert_eq!(pair.private_key, hex32(case.secret));
        assert_eq!(pair.public_key, hex32(case.public));
        let message = hex(case.message);
        let signature = ed25519_sign(&pair.private_key, &message);
        assert_eq!(signature.to_vec(), hex(case.signature));
        assert!(ed25519_verify(&pair.public_key, &message, &signature));

        let mut tampered = signature;
        tampered[0] ^= 1;
        assert!(!ed25519_verify(&pair.public_key, &message, &tampered));
        assert!(!ed25519_verify(&pair.public_key[..31], &message, &signature));
        assert!(!ed25519_verify(&pair.public_key, &message, &signature[..63]));
    }
}

fn hmac(hash: fn(&[&[u8]]) -> Vec<u8>, block: usize, key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut key = if key.len() > block { hash(&[key]) } else { key.to_vec() };
    key.resize(block, 0);
    let inner_pad: Vec<u8> = key.iter().map(|b| b ^ 0x36).collect();
    let outer_pad: Vec<u8> = key.iter().map(|b| b ^ 0x5c).collect();
    let inner = hash(&[&inner_pad, message]);
    hash(&[&outer_pad, &inner])
}

fn reference_hkdf(
    hash: fn(&[&[u8]]) -> Vec<u8>,
    block: usize,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    length: usize,
) -> Vec<u8> {
    let prk = hmac(hash, block, salt, ikm);
    let mut okm = Vec::new();
    let mut previous = Vec::new();
    let mut counter = 1u8;
    while okm.len() < length {
        let mut input = previous.clone();
        input.extend_from_slice(info);
        input.push(counter);
        previous = hmac(hash, block, &prk, &input);
        okm.extend_from_slice(&previous);
        counter += 1;
    }
    okm.truncate(length);
    okm
}

fn sha256_vec(parts: &[&[u8]]) -> Vec<u8> {
    sha256(parts).to_vec()
}

fn sha512_vec(parts: &[&[u8]]) -> Vec<u8> {
    sha512(parts).to_vec()
}

struct HkdfCase {
    ikm: &'static str,
    salt: &'static str,
    info: &'static str,
    length: usize,
    sha256_okm: &'static str,
}

const RFC5869_A: [HkdfCase; 3] = [
    HkdfCase {
        ikm: "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
        salt: "000102030405060708090a0b0c",
        info: "f0f1f2f3f4f5f6f7f8f9",
        length: 42,
        sha256_okm: "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
    },
    HkdfCase {
        ikm: "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f",
        salt: "606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9fa0a1a2a3a4a5a6a7a8a9aaabacadaeaf",
        info: "b0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0c1c2c3c4c5c6c7c8c9cacbcccdcecfd0d1d2d3d4d5d6d7d8d9dadbdcdddedfe0e1e2e3e4e5e6e7e8e9eaebecedeeeff0f1f2f3f4f5f6f7f8f9fafbfcfdfeff",
        length: 82,
        sha256_okm: "b11e398dc80327a1c8e7f78c596a49344f012eda2d4efad8a050cc4c19afa97c59045a99cac7827271cb41c65e590e09da3275600c2f09b8367793a9aca3db71cc30c58179ec3e87c14c01d5c1f3434f1d87",
    },
    HkdfCase {
        ikm: "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
        salt: "",
        info: "",
        length: 42,
        sha256_okm: "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d9d201395faa4b61a96c8",
    },
];

#[test]
fn rfc4231_hmac_sha512_reference() {
    assert_eq!(
        hmac(sha512_vec, 128, &[0x0b; 20], b"Hi There"),
        hex(
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"
        ),
    );
    assert_eq!(
        hmac(sha512_vec, 128, b"Jefe", b"what do ya want for nothing?"),
        hex(
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        ),
    );
}

#[test]
fn rfc5869_hkdf_reference_and_sha512() {
    for case in &RFC5869_A {
        let (ikm, salt, info) = (hex(case.ikm), hex(case.salt), hex(case.info));
        assert_eq!(
            reference_hkdf(sha256_vec, 64, &ikm, &salt, &info, case.length),
            hex(case.sha256_okm)
        );
        assert_eq!(
            hkdf_sha512(&ikm, &salt, &info, case.length),
            reference_hkdf(sha512_vec, 128, &ikm, &salt, &info, case.length),
        );
    }
    assert_eq!(hkdf_sha512(b"k", b"s", b"i", 32).len(), 32);
    assert!(hkdf_sha512(b"k", b"s", b"i", 255 * 64 + 1).is_empty());
}

#[test]
fn sha_digests_of_abc() {
    assert_eq!(
        sha1(&[b"a", b"bc"]).to_vec(),
        hex("a9993e364706816aba3e25717850c26c9cd0d89d")
    );
    assert_eq!(
        sha256(&[b"abc"]).to_vec(),
        hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
    );
    assert_eq!(
        sha512(&[b"ab", b"c"]).to_vec(),
        hex(
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        ),
    );
}

#[test]
fn sp800_38a_f_5_1_aes128_ctr() {
    let key: [u8; 16] = hex("2b7e151628aed2a6abf7158809cf4f3c").try_into().unwrap();
    let iv: [u8; 16] = hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff").try_into().unwrap();
    let plaintext = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
    let ciphertext = aes_ctr128(&key, &iv, &plaintext);
    assert_eq!(
        ciphertext,
        hex("874d6191b620e3261bef6864990db6ce9806f66b7970fdff8617187bb9fffdff")
    );
    assert_eq!(aes_ctr128(&key, &iv, &ciphertext), plaintext);
}

#[test]
fn nonces() {
    assert_eq!(nonce64(0x0102), hex12("000000000201000000000000"));
    assert_eq!(nonce64(u64::MAX), hex12("00000000ffffffffffffffff"));
    assert_eq!(nonce_label("PV-Msg02"), hex12("0000000050562d4d73673032"));
    assert_eq!(nonce_label("PS-Msg05-extra"), hex12("0000000050532d4d73673035"));
    assert_eq!(nonce_label("ab"), hex12("000000006162000000000000"));
}

#[test]
fn fixed_random_replays_in_order() {
    let random = FixedRandom::new(vec![1, 2, 3, 4, 5]);
    let mut first = [0u8; 2];
    random.fill(&mut first);
    assert_eq!(first, [1, 2]);
    assert_eq!(random.consumed(), 2);
    assert_eq!(random.remaining(), 3);
    let mut os = [0u8; 32];
    OsRandom.fill(&mut os);
    assert_ne!(os, [0u8; 32]);
}

#[test]
#[should_panic(expected = "FixedRandom exhausted")]
fn fixed_random_panics_when_exhausted() {
    FixedRandom::new(vec![1]).fill(&mut [0u8; 2]);
}
