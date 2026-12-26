// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/mfi/LocalMfiAuthenticationClient.kt) and ChairPlay (io/github/numberonebot/chairplay/session/WirelessParts.kt).

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::Arc;

use cms::cert::CertificateChoices;
use cms::cert::x509::Certificate;
use cms::cert::x509::der::Decode;
use cms::cert::x509::der::oid::db::{rfc5911::ID_SIGNED_DATA, rfc5912::ID_EC_PUBLIC_KEY, rfc5912::SECP_256_R_1};
use cms::content_info::ContentInfo;
use cms::signed_data::SignedData;
use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::zeroize::Zeroizing;
use p256::pkcs8::DecodePrivateKey;
use rand::{TryRng, rngs::SysRng};

use crate::{MfiAuthenticator, MfiError};

const KEY_FILE: &str = "identity.pk8";
const CERTIFICATE_FILE: &str = "certificate.p7b";
const MAX_FILE_BYTES: usize = 16 * 1024;

/// MFi identity from key files: a PKCS#8 P-256 private key and its accessory certificate.
pub struct LocalMfiAuthenticationClient {
    private_key: SigningKey,
    certificate: Vec<u8>,
    on_signature: Arc<dyn Fn(usize) + Send + Sync>,
}

impl LocalMfiAuthenticationClient {
    pub const DIRECTORY: &str = "offline-mfi";

    pub fn load_dir(directory: &Path, on_signature: Arc<dyn Fn(usize) + Send + Sync>) -> Result<Self, MfiError> {
        let key_file = directory.join(KEY_FILE);
        let certificate_file = directory.join(CERTIFICATE_FILE);
        let is_directory = directory.is_dir();
        if path_missing(directory) || (is_directory && path_missing(&key_file) && path_missing(&certificate_file)) {
            return Err(MfiError::InvalidData(format!(
                "MFi files not found. Put identity.pk8 and certificate.p7b in {}",
                directory.display()
            )));
        }

        let load_user_identity = || {
            if !is_directory {
                return Err(invalid_data("Offline MFi directory is missing or invalid"));
            }
            let certificate = read_bounded(&certificate_file)?;
            let private_key = parse_private_key(&read_bounded(&key_file)?)?;
            Self::from_key(private_key, &certificate, on_signature)
        };
        load_user_identity().map_err(|error| {
            MfiError::InvalidData(format!(
                "The user MFi files are incomplete, unreadable, or invalid. Put a matching identity.pk8 and certificate.p7b in {}: {error}",
                directory.display()
            ))
        })
    }

    /// The caller retains ownership of the borrowed key bytes.
    pub fn load(
        encoded_key_pkcs8: &[u8],
        certificate: &[u8],
        on_signature: Arc<dyn Fn(usize) + Send + Sync>,
    ) -> Result<Self, MfiError> {
        check_file_length(encoded_key_pkcs8.len())?;
        check_file_length(certificate.len())?;
        Self::from_key(parse_private_key(encoded_key_pkcs8)?, certificate, on_signature)
    }

    fn from_key(
        private_key: SigningKey,
        certificate: &[u8],
        on_signature: Arc<dyn Fn(usize) + Send + Sync>,
    ) -> Result<Self, MfiError> {
        let public_key = certificate_verifying_key(certificate)?;
        let digest = random_digest()?;
        let signature: Signature = private_key
            .sign_prehash(&digest)
            .map_err(|_| invalid_data("Local MFi signature failed"))?;
        public_key
            .verify_prehash(&digest, &signature)
            .map_err(|_| invalid_data("Local private key does not match certificate"))?;
        Ok(Self {
            private_key,
            certificate: certificate.to_vec(),
            on_signature,
        })
    }
}

impl MfiAuthenticator for LocalMfiAuthenticationClient {
    fn protocol_major(&self) -> Result<u8, MfiError> {
        Ok(3)
    }

    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        if self.certificate.len() > maximum_output_length {
            return Err(invalid_data("Local certificate exceeds the requested output limit"));
        }
        Ok(self.certificate.clone())
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        if challenge.len() != 32 {
            return Err(invalid_data("Local MFi v3 expects a 32-byte digest"));
        }
        // iAP2 and AirPlay already supply a digest.
        let signature: Signature = self
            .private_key
            .sign_prehash(challenge)
            .map_err(|_| invalid_data("Local MFi signature failed"))?;
        (self.on_signature)(challenge.len());
        Ok(signature.to_bytes().to_vec())
    }
}

fn path_missing(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind() == ErrorKind::NotFound)
}

fn read_bounded(path: &Path) -> Result<Zeroizing<Vec<u8>>, MfiError> {
    let read = || -> Result<_, std::io::Error> {
        if !fs::metadata(path)?.is_file() {
            return Err(std::io::Error::new(ErrorKind::InvalidInput, "Expected a file"));
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_FILE_BYTES + 1));
        File::open(path)?
            .take((MAX_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().map_err(|error| {
        MfiError::Io(std::io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        ))
    })?;
    check_file_length(bytes.len())?;
    Ok(bytes)
}

fn check_file_length(length: usize) -> Result<(), MfiError> {
    if length == 0 {
        return Err(invalid_data("Local identity file is empty"));
    }
    if length > MAX_FILE_BYTES {
        return Err(invalid_data("Local identity file is too large"));
    }
    Ok(())
}

fn parse_private_key(encoded_key_pkcs8: &[u8]) -> Result<SigningKey, MfiError> {
    SigningKey::from_pkcs8_der(encoded_key_pkcs8).map_err(|_| invalid_data("Expected a PKCS#8 P-256 private key"))
}

fn parse_certificate(certificate: &[u8]) -> Result<Certificate, MfiError> {
    let invalid_certificate = || invalid_data("Expected a PKCS#7 bundle or X.509 certificate");
    let pem_input = certificate.trim_ascii_start();
    let blocks;
    let der = if pem_input.starts_with(b"-----BEGIN ") {
        blocks = pem::parse_many(pem_input).map_err(|_| invalid_certificate())?;
        let [pem_block] = blocks.as_slice() else {
            return Err(invalid_data("Expected one accessory certificate"));
        };
        match pem_block.tag() {
            "CERTIFICATE" => return Certificate::from_der(pem_block.contents()).map_err(|_| invalid_certificate()),
            "PKCS7" | "CMS" => pem_block.contents(),
            _ => return Err(invalid_certificate()),
        }
    } else {
        if let Ok(certificate) = Certificate::from_der(certificate) {
            return Ok(certificate);
        }
        certificate
    };

    let content = ContentInfo::from_der(der).map_err(|_| invalid_certificate())?;
    if content.content_type != ID_SIGNED_DATA {
        return Err(invalid_certificate());
    }
    let signed_data: SignedData = content.content.decode_as().map_err(|_| invalid_certificate())?;
    let certificates = signed_data
        .certificates
        .ok_or_else(|| invalid_data("Expected one accessory certificate"))?;
    let mut entries = certificates.0.into_vec().into_iter();
    match (entries.next(), entries.next()) {
        (Some(CertificateChoices::Certificate(certificate)), None) => Ok(certificate),
        _ => Err(invalid_data("Expected one accessory certificate")),
    }
}

pub(crate) fn certificate_verifying_key(certificate: &[u8]) -> Result<VerifyingKey, MfiError> {
    let certificate = parse_certificate(certificate)?;
    let public_key = certificate.tbs_certificate.subject_public_key_info;
    if public_key.algorithm.oid != ID_EC_PUBLIC_KEY {
        return Err(invalid_data("Expected an EC accessory certificate"));
    }
    let curve = public_key
        .algorithm
        .parameters
        .as_ref()
        .and_then(|parameters| parameters.decode_as().ok());
    if curve != Some(SECP_256_R_1) {
        return Err(invalid_data("Expected a P-256 accessory certificate"));
    }
    let sec1 = public_key
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| invalid_data("Invalid EC accessory public key"))?;
    VerifyingKey::from_sec1_bytes(sec1).map_err(|_| invalid_data("Invalid EC accessory public key"))
}

pub(crate) fn random_digest() -> Result<[u8; 32], MfiError> {
    let mut digest = [0; 32];
    SysRng.try_fill_bytes(&mut digest).map_err(|error| {
        MfiError::Io(std::io::Error::other(format!(
            "Could not generate an MFi digest: {error}"
        )))
    })?;
    Ok(digest)
}

fn invalid_data(message: &str) -> MfiError {
    MfiError::InvalidData(message.into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Duration;

    use cms::cert::x509::der::Encode;
    use cms::cert::x509::der::asn1::{BitString, GeneralizedTime, UtcTime};
    use cms::cert::x509::der::oid::db::rfc5912::ECDSA_WITH_SHA_256;
    use cms::cert::x509::serial_number::SerialNumber;
    use cms::cert::x509::spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
    use cms::cert::x509::time::{Time, Validity};
    use cms::cert::x509::{TbsCertificate, Version};
    use p256::ecdsa::signature::Signer;
    use p256::elliptic_curve::Generate;
    use p256::pkcs8::{EncodePrivateKey, EncodePublicKey, SecretDocument};

    use crate::{DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH, MfiCertificateType, local_probe};

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cars-mfi-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            builder.create(&path).unwrap();
            Self(path)
        }

        fn write_identity(&self, key: &SecretDocument, certificate: &[u8]) {
            fs::write(self.0.join(KEY_FILE), key.as_bytes()).unwrap();
            fs::write(self.0.join(CERTIFICATE_FILE), certificate).unwrap();
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn identity() -> (SecretDocument, Certificate) {
        let key = SigningKey::try_generate_from_rng(&mut SysRng).unwrap();
        let public_key_der = key.verifying_key().to_public_key_der().unwrap();
        let algorithm = AlgorithmIdentifierOwned {
            oid: ECDSA_WITH_SHA_256,
            parameters: None,
        };
        let name = "CN=DiPlay synthetic test only"
            .parse::<cms::cert::x509::name::Name>()
            .unwrap();
        let serial_number = SerialNumber::from(1u32);
        let tbs_certificate = TbsCertificate {
            version: Version::V3,
            serial_number,
            signature: algorithm.clone(),
            issuer: name.clone(),
            validity: Validity {
                not_before: Time::UtcTime(UtcTime::from_unix_duration(Duration::ZERO).unwrap()),
                not_after: Time::GeneralTime(
                    GeneralizedTime::from_unix_duration(Duration::from_secs(4_102_444_800)).unwrap(),
                ),
            },
            subject: name,
            subject_public_key_info: SubjectPublicKeyInfoOwned::from_der(public_key_der.as_bytes()).unwrap(),
            issuer_unique_id: None,
            subject_unique_id: None,
            extensions: None,
        };
        let signature: Signature = key.sign(&tbs_certificate.to_der().unwrap());
        let certificate = Certificate {
            tbs_certificate,
            signature_algorithm: algorithm,
            signature: BitString::from_bytes(signature.to_der().as_bytes()).unwrap(),
        };
        (key.to_pkcs8_der().unwrap(), certificate)
    }

    fn error<T>(result: Result<T, MfiError>) -> String {
        result.err().unwrap().to_string()
    }

    #[test]
    fn fresh_digests_verify_without_double_hashing_and_reject_replay() {
        let directory = TempDirectory::new();
        let (key, cert) = identity();
        directory.write_identity(&key, &cert.to_der().unwrap());
        let lengths = Arc::new(Mutex::new(Vec::new()));
        let signature_lengths = Arc::clone(&lengths);
        let client = LocalMfiAuthenticationClient::load_dir(
            &directory.0,
            Arc::new(move |length| signature_lengths.lock().unwrap().push(length)),
        )
        .unwrap();
        let bytes = client
            .read_certificate(DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH)
            .unwrap();
        let (_, certificate) = x509_parser::parse_x509_certificate(&bytes).unwrap();
        let verifying_key = VerifyingKey::from_sec1_bytes(&certificate.public_key().subject_public_key.data).unwrap();
        // SHA-256 of "challenge-0" through "challenge-7" from the upstream test.
        for hex_digest in [
            "04115cb3e1515def1f26db86aff8bf62b33e56815b38b42a25ac79824b7b4ce1",
            "023212d1fd4f0a3ad03c45c52a40871f468abc416ec181f6eebfc3226cc4753c",
            "b16b36bff6d0baefb5cda5f800d778c852cb838fcdca8c35f2bc9214172ae3d1",
            "298006194a28d4e6a7d4a6b95733eb195f9fafe5a35146a34a777df63e1bd45e",
            "880c86f10f479baeeda248636dc97e9b04706a3134495b30afaf0c3ac60a446e",
            "e0617decce8a0882e50415575ae1c0f2edfe896843ce9d76c73bb30b4f073510",
            "7e9b59e5e4a752dbaa655b33570d4190f9fcb79bfac4ea0abe30c6fd5aa7852d",
            "5a8682efe10be804b64ce1bde23122cfab82ea11bffaa21872338d5a65918381",
        ] {
            let mut digest =
                std::array::from_fn::<_, 32, _>(|index| u8::from_str_radix(&hex_digest[index * 2..][..2], 16).unwrap());
            let raw = client.sign_challenge(&digest).unwrap();
            assert_eq!(raw.len(), 64);
            let signature = Signature::from_slice(&raw).unwrap();
            verifying_key.verify_prehash(&digest, &signature).unwrap();
            digest[0] ^= 1;
            assert!(verifying_key.verify_prehash(&digest, &signature).is_err());
        }
        assert_eq!(*lengths.lock().unwrap(), vec![32; 8]);
        assert_eq!(client.protocol_major().unwrap(), 3);
        assert_eq!(client.certificate_type(), MfiCertificateType::Mfi);
    }

    #[test]
    fn rejects_different_private_key() {
        let directory = TempDirectory::new();
        let (_, cert) = identity();
        let (different_key, _) = identity();
        directory.write_identity(&different_key, &cert.to_der().unwrap());
        let message = error(LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})));
        assert!(message.contains("Local private key does not match certificate"));
    }

    #[test]
    fn rejects_incomplete_identity_and_wrong_challenge_length() {
        let directory = TempDirectory::new();
        assert!(LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})).is_err());
        let (key, cert) = identity();
        directory.write_identity(&key, &cert.to_der().unwrap());
        let client = LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})).unwrap();
        for length in [0, 20, 31, 33, 64] {
            assert_eq!(
                error(client.sign_challenge(&vec![0; length])),
                "Local MFi v3 expects a 32-byte digest"
            );
        }
        for limit in [0, 1] {
            assert_eq!(
                error(client.read_certificate(limit)),
                "Local certificate exceeds the requested output limit"
            );
        }
    }

    #[test]
    fn certificate_is_returned_as_independent_copy_and_survives_reload() {
        let directory = TempDirectory::new();
        let (key, cert) = identity();
        let cert_der = cert.to_der().unwrap();
        directory.write_identity(&key, &cert_der);
        let first = LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})).unwrap();
        let mut certificate = first.read_certificate(cert_der.len()).unwrap();
        let second = LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})).unwrap();
        assert_eq!(certificate, second.read_certificate(cert_der.len()).unwrap());
        certificate.fill(0);
        assert_eq!(first.read_certificate(cert_der.len()).unwrap(), cert_der);
        let digest = std::array::from_fn::<_, 32, _>(|index| index as u8);
        assert_eq!(second.sign_challenge(&digest).unwrap().len(), 64);
    }

    #[test]
    fn only_loads_a_complete_valid_user_pair() {
        let root = TempDirectory::new();
        let directory = root.0.join(LocalMfiAuthenticationClient::DIRECTORY);
        let load = || LocalMfiAuthenticationClient::load_dir(&directory, Arc::new(|_| {}));
        let missing = format!(
            "MFi files not found. Put identity.pk8 and certificate.p7b in {}",
            directory.display()
        );
        assert_eq!(error(load()), missing);
        assert!(!directory.exists());
        fs::create_dir(&directory).unwrap();
        assert_eq!(error(load()), missing);

        let key_file = directory.join(KEY_FILE);
        let cert_file = directory.join(CERTIFICATE_FILE);
        let (key, cert) = identity();
        let cert_der = cert.to_der().unwrap();
        let assert_user_error = || {
            let message = error(load());
            assert!(message.starts_with("The user MFi files are incomplete, unreadable, or invalid."));
            assert!(message.contains(&directory.display().to_string()));
        };
        fs::write(&key_file, key.as_bytes()).unwrap();
        assert_user_error();
        fs::remove_file(&key_file).unwrap();
        fs::write(&cert_file, &cert_der).unwrap();
        assert_user_error();
        fs::write(&key_file, [0]).unwrap();
        assert_user_error();
        fs::write(&key_file, key.as_bytes()).unwrap();
        let (_, other_cert) = identity();
        fs::write(&cert_file, other_cert.to_der().unwrap()).unwrap();
        assert_user_error();
        fs::write(&cert_file, &cert_der).unwrap();
        assert_eq!(load().unwrap().read_certificate(cert_der.len()).unwrap(), cert_der);
        fs::remove_file(&key_file).unwrap();
        fs::remove_file(&cert_file).unwrap();
        assert_eq!(error(load()), missing);
        fs::remove_dir(&directory).unwrap();
        fs::write(&directory, []).unwrap();
        assert_user_error();
    }

    #[test]
    fn rejects_empty_and_oversized_identity_files() {
        let directory = TempDirectory::new();
        let (key, cert) = identity();
        let cert_der = cert.to_der().unwrap();
        for file in [KEY_FILE, CERTIFICATE_FILE] {
            for (length, reason) in [
                (0, "Local identity file is empty"),
                (MAX_FILE_BYTES + 1, "Local identity file is too large"),
            ] {
                directory.write_identity(&key, &cert_der);
                fs::write(directory.0.join(file), vec![0; length]).unwrap();
                let message = error(LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})));
                assert!(message.contains(reason), "{message}");
            }
        }
    }

    #[test]
    fn rejects_non_p256_private_key() {
        use p256::pkcs8::der::asn1::{ObjectIdentifier, OctetStringRef};
        use p256::pkcs8::{AlgorithmIdentifierRef, PrivateKeyInfoRef};

        // RFC 8410 wraps a 32-byte Ed25519 seed in an inner OCTET STRING.
        let seed = Zeroizing::new(random_digest().unwrap());
        let seed_octets = OctetStringRef::new(seed.as_slice()).unwrap();
        let inner = Zeroizing::new(p256::pkcs8::der::Encode::to_der(&seed_octets).unwrap());
        let algorithm = AlgorithmIdentifierRef {
            oid: ObjectIdentifier::new_unwrap("1.3.101.112"),
            parameters: None,
        };
        let key = PrivateKeyInfoRef::new(algorithm, OctetStringRef::new(&inner).unwrap());
        let key = SecretDocument::encode_msg(&key).unwrap();
        let (_, cert) = identity();
        let directory = TempDirectory::new();
        directory.write_identity(&key, &cert.to_der().unwrap());
        let message = error(LocalMfiAuthenticationClient::load_dir(&directory.0, Arc::new(|_| {})));
        assert!(message.contains("Expected a PKCS#8 P-256 private key"), "{message}");
    }

    #[test]
    fn byte_loader_preserves_der_and_pem_certificate_and_bundle() {
        let (key, cert) = identity();
        let cert_der = cert.to_der().unwrap();
        let bundle_der = ContentInfo::try_from(cert).unwrap().to_der().unwrap();
        let cert_pem = pem::encode(&pem::Pem::new("CERTIFICATE", cert_der.clone()));
        let bundle_pem = pem::encode(&pem::Pem::new("PKCS7", bundle_der.clone()));
        for bytes in [&cert_der, &bundle_der, cert_pem.as_bytes(), bundle_pem.as_bytes()] {
            let client = LocalMfiAuthenticationClient::load(key.as_bytes(), bytes, Arc::new(|_| {})).unwrap();
            assert_eq!(client.read_certificate(bytes.len()).unwrap(), bytes);
        }
    }

    #[test]
    fn rejects_certificate_inputs_with_zero_or_multiple_certificates() {
        let (key, cert) = identity();
        let (_, other_cert) = identity();
        let certs_pem = pem::encode_many(&[
            pem::Pem::new("CERTIFICATE", cert.to_der().unwrap()),
            pem::Pem::new("CERTIFICATE", other_cert.to_der().unwrap()),
        ]);
        let empty_bundle = ContentInfo::try_from(Vec::<Certificate>::new())
            .unwrap()
            .to_der()
            .unwrap();
        let multi_bundle = ContentInfo::try_from(vec![cert, other_cert]).unwrap().to_der().unwrap();
        for bytes in [&empty_bundle, &multi_bundle, certs_pem.as_bytes()] {
            assert_eq!(
                error(LocalMfiAuthenticationClient::load(
                    key.as_bytes(),
                    bytes,
                    Arc::new(|_| {})
                )),
                "Expected one accessory certificate"
            );
        }
    }

    #[test]
    fn probe_checks_three_signatures_on_each_startup() {
        let directory = TempDirectory::new();
        let (key, cert) = identity();
        directory.write_identity(&key, &cert.to_der().unwrap());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let reporter = Arc::clone(&logs);
        local_probe::run(
            &directory.0,
            Arc::new(move |message| reporter.lock().unwrap().push(message.to_owned())),
        )
        .unwrap();
        let logs = logs.lock().unwrap();
        assert_eq!(logs.len(), 7);
        assert_eq!(
            logs[0],
            "offline-probe startup=1 trial=1 signatureBytes=64 verifies=true changedChallengeRejected=true"
        );
        assert_eq!(
            logs[5],
            "offline-probe startup=2 trial=3 signatureBytes=64 verifies=true changedChallengeRejected=true"
        );
        assert_eq!(
            logs[6],
            "offline-probe PASS localSignatures=6 remoteRequests=0 (provider has no network operations)"
        );
    }
}
