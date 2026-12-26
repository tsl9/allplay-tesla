// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/LockdownPairRecord.kt, com/shilapi/xcertplay/AirPlayPersistence.kt).

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use cars_plist::{Dict, Value};
use rsa::pkcs8::EncodePrivateKey;
use rsa::sha2::Sha256;
use rsa::traits::PublicKeyParts;
use rsa::{Pkcs1v15Sign, PrivateKey, PublicKey};
use x509_cert::Certificate;
use x509_cert::der::Decode;

use crate::UsbError;

/// The host's Lockdown pairing with one iPhone: identities and PEM key material.
#[derive(Clone, PartialEq, Eq)]
pub struct LockdownPairRecord {
    host_id: String,
    system_buid: String,
    wifi_mac_address: String,
    device_public_key_pem: Vec<u8>,
    device_certificate_pem: Vec<u8>,
    host_private_key_pem: Vec<u8>,
    host_certificate_pem: Vec<u8>,
    root_private_key_pem: Vec<u8>,
    root_certificate_pem: Vec<u8>,
}

const KEY_LOCKDOWN_HOST_ID: &str = "lockdown_host_id";
const KEY_LOCKDOWN_SYSTEM_BUID: &str = "lockdown_system_buid";
const KEY_LOCKDOWN_WIFI_MAC: &str = "lockdown_wifi_mac";
const KEY_LOCKDOWN_DEVICE_PUBLIC: &str = "lockdown_device_public";
const KEY_LOCKDOWN_DEVICE_CERT: &str = "lockdown_device_cert";
const KEY_LOCKDOWN_HOST_PRIVATE: &str = "lockdown_host_private";
const KEY_LOCKDOWN_HOST_CERT: &str = "lockdown_host_cert";
const KEY_LOCKDOWN_ROOT_PRIVATE: &str = "lockdown_root_private";
const KEY_LOCKDOWN_ROOT_CERT: &str = "lockdown_root_cert";

const STORED_KEYS: [&str; 9] = [
    KEY_LOCKDOWN_HOST_ID,
    KEY_LOCKDOWN_SYSTEM_BUID,
    KEY_LOCKDOWN_WIFI_MAC,
    KEY_LOCKDOWN_DEVICE_PUBLIC,
    KEY_LOCKDOWN_DEVICE_CERT,
    KEY_LOCKDOWN_HOST_PRIVATE,
    KEY_LOCKDOWN_HOST_CERT,
    KEY_LOCKDOWN_ROOT_PRIVATE,
    KEY_LOCKDOWN_ROOT_CERT,
];

impl LockdownPairRecord {
    /// Rebuilds a record from previously persisted material.
    pub fn restore(
        host_id: &str,
        system_buid: &str,
        wifi_mac_address: &str,
        device_public_key_pem: &[u8],
        device_certificate_pem: &[u8],
        host_private_key_pem: &[u8],
        host_certificate_pem: &[u8],
        root_private_key_pem: &[u8],
        root_certificate_pem: &[u8],
    ) -> Result<Self, UsbError> {
        Self::checked(
            host_id,
            system_buid,
            Some(wifi_mac_address),
            device_public_key_pem,
            device_certificate_pem,
            host_private_key_pem,
            host_certificate_pem,
            root_private_key_pem,
            root_certificate_pem,
        )
    }

    pub(crate) fn create(
        host_id: &str,
        system_buid: &str,
        wifi_mac_address: &str,
        device_public_key_pem: &[u8],
        material: CertificateMaterial,
    ) -> Self {
        Self {
            host_id: host_id.to_owned(),
            system_buid: system_buid.to_owned(),
            wifi_mac_address: wifi_mac_address.to_owned(),
            device_public_key_pem: device_public_key_pem.to_vec(),
            device_certificate_pem: material.device_certificate_pem,
            host_private_key_pem: material.host_private_key_pem,
            host_certificate_pem: material.host_certificate_pem,
            root_private_key_pem: material.root_private_key_pem,
            root_certificate_pem: material.root_certificate_pem,
        }
    }

    /// Adopts the pair record a system usbmuxd returns from `ReadPairRecord`.
    ///
    /// usbmuxd records carry no device public key, so it is taken from the device certificate.
    /// A record without `WiFiMACAddress` has an empty Wi-Fi address and cannot go through
    /// [`Self::restore_stored`]; the OS owns such records, so they are never stored by us.
    pub fn from_usbmuxd_pair_record(record: &Dict) -> Result<Self, UsbError> {
        let host_id = usbmuxd_text(record, "HostID")?;
        let system_buid = usbmuxd_text(record, "SystemBUID")?;
        let host_certificate = usbmuxd_data(record, "HostCertificate")?;
        let host_private_key = usbmuxd_data(record, "HostPrivateKey")?;
        let root_certificate = usbmuxd_data(record, "RootCertificate")?;
        let root_private_key = usbmuxd_data(record, "RootPrivateKey")?;
        let device_certificate = usbmuxd_data(record, "DeviceCertificate")?;
        let wifi_mac_address = match record.get("WiFiMACAddress") {
            None => None,
            Some(Value::String(value)) => Some(value.as_str()),
            Some(_) => {
                return Err(UsbError::InvalidArgument(
                    "usbmuxd pair record field WiFiMACAddress is not a string".into(),
                ));
            }
        };
        let device_public_key = device_public_key_from_certificate(device_certificate)?;
        Self::checked(
            host_id,
            system_buid,
            wifi_mac_address,
            &device_public_key,
            device_certificate,
            host_private_key,
            host_certificate,
            root_private_key,
            root_certificate,
        )
    }

    fn checked(
        host_id: &str,
        system_buid: &str,
        wifi_mac_address: Option<&str>,
        device_public_key_pem: &[u8],
        device_certificate_pem: &[u8],
        host_private_key_pem: &[u8],
        host_certificate_pem: &[u8],
        root_private_key_pem: &[u8],
        root_certificate_pem: &[u8],
    ) -> Result<Self, UsbError> {
        require(!host_id.trim().is_empty(), "hostId must not be blank")?;
        require(!system_buid.trim().is_empty(), "systemBuid must not be blank")?;
        if let Some(wifi_mac_address) = wifi_mac_address {
            require(!wifi_mac_address.trim().is_empty(), "wifiMacAddress must not be blank")?;
        }
        let material = [
            device_public_key_pem,
            device_certificate_pem,
            host_private_key_pem,
            host_certificate_pem,
            root_private_key_pem,
            root_certificate_pem,
        ];
        for pem in material {
            require(!pem.is_empty(), "PEM material must not be empty")?;
        }
        Ok(Self {
            host_id: host_id.to_owned(),
            system_buid: system_buid.to_owned(),
            wifi_mac_address: wifi_mac_address.unwrap_or_default().to_owned(),
            device_public_key_pem: device_public_key_pem.to_vec(),
            device_certificate_pem: device_certificate_pem.to_vec(),
            host_private_key_pem: host_private_key_pem.to_vec(),
            host_certificate_pem: host_certificate_pem.to_vec(),
            root_private_key_pem: root_private_key_pem.to_vec(),
            root_certificate_pem: root_certificate_pem.to_vec(),
        })
    }

    /// The persisted form: one `key=hex` line per field, in a fixed order.
    pub fn to_stored(&self) -> Vec<u8> {
        let values: [&[u8]; 9] = [
            self.host_id.as_bytes(),
            self.system_buid.as_bytes(),
            self.wifi_mac_address.as_bytes(),
            &self.device_public_key_pem,
            &self.device_certificate_pem,
            &self.host_private_key_pem,
            &self.host_certificate_pem,
            &self.root_private_key_pem,
            &self.root_certificate_pem,
        ];
        let mut out = String::new();
        for (key, value) in STORED_KEYS.iter().zip(values) {
            out.push_str(key);
            out.push('=');
            out.push_str(&to_hex(value));
            out.push('\n');
        }
        out.into_bytes()
    }

    /// Reads the form written by [`Self::to_stored`].
    pub fn restore_stored(stored: &[u8]) -> Result<Self, UsbError> {
        let text = std::str::from_utf8(stored)
            .map_err(|_| UsbError::InvalidArgument("Stored pair record is not UTF-8 text".into()))?;
        let mut values: [Option<Vec<u8>>; 9] = Default::default();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let Some((key, value)) = line.split_once('=') else {
                return Err(UsbError::InvalidArgument(
                    "Stored pair record has a line without '='".into(),
                ));
            };
            let Some(index) = STORED_KEYS.iter().position(|known| *known == key) else {
                continue;
            };
            let decoded = from_hex(value)
                .ok_or_else(|| UsbError::InvalidArgument(format!("Stored pair record has invalid {key}")))?;
            if let Some(slot) = values.get_mut(index) {
                *slot = Some(decoded);
            }
        }
        let mut fields = Vec::with_capacity(STORED_KEYS.len());
        for (key, value) in STORED_KEYS.iter().zip(values) {
            fields
                .push(value.ok_or_else(|| UsbError::InvalidArgument(format!("Stored pair record is missing {key}")))?);
        }
        let [
            host_id,
            system_buid,
            wifi_mac_address,
            device_public_key,
            device_certificate,
            host_private_key,
            host_certificate,
            root_private_key,
            root_certificate,
        ]: [Vec<u8>; 9] = fields
            .try_into()
            .map_err(|_| UsbError::IllegalState("Stored pair record field count".into()))?;
        let text_field = |key: &str, bytes: Vec<u8>| {
            String::from_utf8(bytes)
                .map_err(|_| UsbError::InvalidArgument(format!("Stored pair record has invalid {key}")))
        };
        Self::restore(
            &text_field(KEY_LOCKDOWN_HOST_ID, host_id)?,
            &text_field(KEY_LOCKDOWN_SYSTEM_BUID, system_buid)?,
            &text_field(KEY_LOCKDOWN_WIFI_MAC, wifi_mac_address)?,
            &device_public_key,
            &device_certificate,
            &host_private_key,
            &host_certificate,
            &root_private_key,
            &root_certificate,
        )
    }

    /// Builds only the nested Pair request value; EscrowBag is intentionally unavailable yet.
    pub fn to_pair_request_dictionary(&self) -> Dict {
        let mut dict = Dict::new();
        dict.insert(
            "DeviceCertificate".into(),
            Value::Data(self.device_certificate_pem.clone()),
        );
        dict.insert("HostCertificate".into(), Value::Data(self.host_certificate_pem.clone()));
        dict.insert("HostID".into(), Value::String(self.host_id.clone()));
        dict.insert("RootCertificate".into(), Value::Data(self.root_certificate_pem.clone()));
        dict.insert("SystemBUID".into(), Value::String(self.system_buid.clone()));
        dict
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn system_buid(&self) -> &str {
        &self.system_buid
    }

    pub fn wifi_mac_address(&self) -> &str {
        &self.wifi_mac_address
    }

    pub fn device_public_key_pem(&self) -> &[u8] {
        &self.device_public_key_pem
    }

    pub fn device_certificate_pem(&self) -> &[u8] {
        &self.device_certificate_pem
    }

    pub fn host_private_key_pem(&self) -> &[u8] {
        &self.host_private_key_pem
    }

    pub fn host_certificate_pem(&self) -> &[u8] {
        &self.host_certificate_pem
    }

    pub fn root_private_key_pem(&self) -> &[u8] {
        &self.root_private_key_pem
    }

    pub fn root_certificate_pem(&self) -> &[u8] {
        &self.root_certificate_pem
    }
}

impl std::fmt::Debug for LockdownPairRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LockdownPairRecord(redacted)")
    }
}

fn usbmuxd_text<'a>(record: &'a Dict, key: &str) -> Result<&'a str, UsbError> {
    match record.get(key) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(UsbError::InvalidArgument(format!(
            "usbmuxd pair record field {key} is not a string"
        ))),
        None => Err(UsbError::InvalidArgument(format!(
            "usbmuxd pair record is missing {key}"
        ))),
    }
}

fn usbmuxd_data<'a>(record: &'a Dict, key: &str) -> Result<&'a [u8], UsbError> {
    match record.get(key) {
        Some(Value::Data(value)) => Ok(value),
        Some(_) => Err(UsbError::InvalidArgument(format!(
            "usbmuxd pair record field {key} is not data"
        ))),
        None => Err(UsbError::InvalidArgument(format!(
            "usbmuxd pair record is missing {key}"
        ))),
    }
}

fn device_public_key_from_certificate(certificate_pem: &[u8]) -> Result<Vec<u8>, UsbError> {
    let invalid = || UsbError::InvalidArgument("Invalid usbmuxd DeviceCertificate".into());
    let parsed = pem::parse(certificate_pem).map_err(|_| invalid())?;
    let certificate = Certificate::from_der(parsed.contents()).map_err(|_| invalid())?;
    let key_bits = certificate
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .raw_bytes();
    Ok(pem_encode("RSA PUBLIC KEY", key_bits))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let digits = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(digits, 16).ok()
        })
        .collect()
}

fn require(condition: bool, message: &str) -> Result<(), UsbError> {
    if condition {
        Ok(())
    } else {
        Err(UsbError::InvalidArgument(message.into()))
    }
}

/// Generates a Lockdown PairRecord from values supplied by the caller, without any USB I/O.
pub struct LockdownPairRecordGenerator;

impl LockdownPairRecordGenerator {
    pub fn generate(
        device_public_key_pkcs1_pem: &[u8],
        wifi_address: &str,
        host_id: &str,
        system_buid: &str,
    ) -> Result<LockdownPairRecord, UsbError> {
        require(
            !device_public_key_pkcs1_pem.is_empty(),
            "devicePublicKeyPkcs1Pem must not be empty",
        )?;
        require(!wifi_address.trim().is_empty(), "wifiAddress must not be blank")?;
        require(!host_id.trim().is_empty(), "hostId must not be blank")?;
        require(!system_buid.trim().is_empty(), "systemBuid must not be blank")?;

        let material = generate_certificate_material(device_public_key_pkcs1_pem)?;
        Ok(LockdownPairRecord::create(
            host_id,
            system_buid,
            wifi_address,
            device_public_key_pkcs1_pem,
            material,
        ))
    }
}

pub(crate) struct CertificateMaterial {
    device_certificate_pem: Vec<u8>,
    host_private_key_pem: Vec<u8>,
    host_certificate_pem: Vec<u8>,
    root_private_key_pem: Vec<u8>,
    root_certificate_pem: Vec<u8>,
}

const RSA_KEY_BITS: usize = 2048;
const CERTIFICATE_LIFETIME_SECONDS: u64 = 10 * 365 * 24 * 60 * 60;
const MILLIS_PER_SECOND: u64 = 1_000;
const UTC_TIME_LAST_YEAR: i64 = 2049;
const SHA256_WITH_RSA: &str = "1.2.840.113549.1.1.11";
const RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";

struct RsaPublicNumbers {
    modulus: Vec<u8>,
    exponent: Vec<u8>,
}

impl RsaPublicNumbers {
    fn of(key: &PublicKey) -> Self {
        Self {
            modulus: key.n().as_ref().to_be_bytes().into_vec(),
            exponent: key.e().to_be_bytes().into_vec(),
        }
    }
}

fn security(message: &str) -> UsbError {
    UsbError::Security(message.into())
}

fn generate_certificate_material(device_public_key_pem: &[u8]) -> Result<CertificateMaterial, UsbError> {
    let device_public_key = parse_pkcs1_rsa_public_key(device_public_key_pem)?;
    let root_key =
        PrivateKey::new(&mut rand::rngs::SysRng, RSA_KEY_BITS).map_err(|_| security("RSA key generation failed"))?;
    let host_key =
        PrivateKey::new(&mut rand::rngs::SysRng, RSA_KEY_BITS).map_err(|_| security("RSA key generation failed"))?;
    let root_public_key = root_key.to_public_key();
    let host_public_key = host_key.to_public_key();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| UsbError::InvalidArgument("Invalid certificate validity".into()))?
        .as_millis();
    let now = u64::try_from(now).map_err(|_| UsbError::InvalidArgument("Invalid certificate validity".into()))?;
    let empty_name = distinguished_name(None)?;
    let root_der = certificate(
        &empty_name,
        &empty_name,
        &RsaPublicNumbers::of(&root_public_key),
        &root_key,
        &root_public_key,
        now,
        &root_extensions()?,
    )?;
    let host_der = certificate(
        &empty_name,
        &empty_name,
        &RsaPublicNumbers::of(&host_public_key),
        &root_key,
        &root_public_key,
        now,
        &leaf_extensions(&RsaPublicNumbers::of(&host_public_key), false)?,
    )?;
    let device_der = certificate(
        &empty_name,
        &empty_name,
        &device_public_key,
        &root_key,
        &root_public_key,
        now,
        &leaf_extensions(&device_public_key, true)?,
    )?;
    Ok(CertificateMaterial {
        device_certificate_pem: pem_encode("CERTIFICATE", &device_der),
        host_private_key_pem: pem_encode("PRIVATE KEY", &pkcs8(&host_key)?),
        host_certificate_pem: pem_encode("CERTIFICATE", &host_der),
        root_private_key_pem: pem_encode("PRIVATE KEY", &pkcs8(&root_key)?),
        root_certificate_pem: pem_encode("CERTIFICATE", &root_der),
    })
}

fn pkcs8(key: &PrivateKey) -> Result<Vec<u8>, UsbError> {
    let document = key.to_pkcs8_der().map_err(|_| security("PKCS#8 encoding failed"))?;
    Ok(document.as_bytes().to_vec())
}

fn certificate(
    issuer: &[u8],
    subject: &[u8],
    certificate_public_key: &RsaPublicNumbers,
    signing_key: &PrivateKey,
    signing_public_key: &PublicKey,
    now_millis: u64,
    extensions: &[u8],
) -> Result<Vec<u8>, UsbError> {
    let public_key_bits = pkcs1_public_key(certificate_public_key);
    let not_after_millis = CERTIFICATE_LIFETIME_SECONDS
        .checked_mul(MILLIS_PER_SECOND)
        .and_then(|lifetime| now_millis.checked_add(lifetime))
        .ok_or_else(|| UsbError::InvalidArgument("Invalid certificate validity".into()))?;
    let sha256_with_rsa = algorithm_identifier(SHA256_WITH_RSA)?;
    let tbs = sequence(&[
        &explicit(0, &integer(&[2])),
        &integer(&[]),
        &sha256_with_rsa,
        issuer,
        &sequence(&[&certificate_time(now_millis)?, &certificate_time(not_after_millis)?]),
        subject,
        &sequence(&[
            &algorithm_identifier(RSA_ENCRYPTION)?,
            &bit_string(&public_key_bits, 0)?,
        ]),
        &explicit(3, extensions),
    ]);
    let tbs_hash = cars_crypto::sha256(&[&tbs]);
    let signature = signing_key
        .sign(Pkcs1v15Sign::new::<Sha256>(), &tbs_hash)
        .map_err(|_| security("Certificate signing failed"))?;
    let encoded = sequence(&[&tbs, &sha256_with_rsa, &bit_string(&signature, 0)?]);
    verify_generated_certificate(&tbs_hash, &signature, signing_public_key)?;
    Ok(encoded)
}

fn verify_generated_certificate(
    tbs_hash: &[u8],
    signature: &[u8],
    signing_public_key: &PublicKey,
) -> Result<(), UsbError> {
    signing_public_key
        .verify(Pkcs1v15Sign::new::<Sha256>(), tbs_hash, signature)
        .map_err(|_| security("Generated certificate signature does not verify"))
}

fn root_extensions() -> Result<Vec<u8>, UsbError> {
    Ok(sequence(&[&extension(
        "2.5.29.19",
        true,
        &sequence(&[&boolean(true)]),
    )?]))
}

fn leaf_extensions(public_key: &RsaPublicNumbers, include_subject_key_identifier: bool) -> Result<Vec<u8>, UsbError> {
    let mut extensions = vec![extension("2.5.29.19", true, &sequence(&[]))?];
    if include_subject_key_identifier {
        extensions.push(extension(
            "2.5.29.14",
            false,
            &octet_string(&cars_crypto::sha1(&[&pkcs1_public_key(public_key)])),
        )?);
    }
    extensions.push(extension("2.5.29.15", true, &bit_string(&[0xa0], 5)?)?);
    Ok(der(0x30, &extensions.concat()))
}

fn extension(oid: &str, critical: bool, value: &[u8]) -> Result<Vec<u8>, UsbError> {
    let oid = object_identifier(oid)?;
    Ok(if critical {
        sequence(&[&oid, &boolean(true), &octet_string(value)])
    } else {
        sequence(&[&oid, &octet_string(value)])
    })
}

fn parse_pkcs1_rsa_public_key(pem: &[u8]) -> Result<RsaPublicNumbers, UsbError> {
    const BEGIN: &str = "-----BEGIN RSA PUBLIC KEY-----";
    const END: &str = "-----END RSA PUBLIC KEY-----";
    let text = std::str::from_utf8(pem).unwrap_or_default().trim();
    let body = text
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.strip_suffix(END))
        .ok_or_else(|| UsbError::InvalidArgument("Expected a PKCS#1 RSA public key".into()))?;
    let encoded: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let lenient = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let der = lenient
        .decode(encoded)
        .map_err(|_| UsbError::InvalidArgument("Invalid Base64 in RSA public key".into()))?;
    let mut outer = DerReader::new(&der);
    let mut sequence = outer.read_constructed(0x30)?;
    let modulus = sequence.read_positive_integer()?;
    let exponent = sequence.read_positive_integer()?;
    require(
        sequence.exhausted() && outer.exhausted(),
        "Trailing data in RSA public key",
    )?;
    Ok(RsaPublicNumbers { modulus, exponent })
}

fn pkcs1_public_key(public_key: &RsaPublicNumbers) -> Vec<u8> {
    sequence(&[&integer(&public_key.modulus), &integer(&public_key.exponent)])
}

fn distinguished_name(common_name: Option<&str>) -> Result<Vec<u8>, UsbError> {
    Ok(match common_name {
        None => sequence(&[]),
        Some(common_name) => set(&[&sequence(&[&object_identifier("2.5.4.3")?, &utf8_string(common_name)])]),
    })
}

fn pem_encode(label: &str, der: &[u8]) -> Vec<u8> {
    let encoded = STANDARD.encode(der);
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(64)
        .filter_map(|line| std::str::from_utf8(line).ok())
        .collect();
    format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n")).into_bytes()
}

fn algorithm_identifier(oid: &str) -> Result<Vec<u8>, UsbError> {
    Ok(sequence(&[&object_identifier(oid)?, &der(0x05, &[])]))
}

fn sequence(values: &[&[u8]]) -> Vec<u8> {
    der(0x30, &values.concat())
}

fn set(values: &[&[u8]]) -> Vec<u8> {
    der(0x31, &values.concat())
}

fn explicit(number: u8, value: &[u8]) -> Vec<u8> {
    der(0xa0 + number, value)
}

fn utf8_string(value: &str) -> Vec<u8> {
    der(0x0c, value.as_bytes())
}

fn certificate_time(value_millis: u64) -> Result<Vec<u8>, UsbError> {
    let seconds = i64::try_from(value_millis / MILLIS_PER_SECOND)
        .map_err(|_| UsbError::InvalidArgument("Invalid certificate validity".into()))?;
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = second_of_day % 3_600 / 60;
    let second = second_of_day % 60;
    let utc_time = year <= UTC_TIME_LAST_YEAR;
    let formatted = if utc_time {
        format!(
            "{:02}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z",
            year.rem_euclid(100)
        )
    } else {
        format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z")
    };
    Ok(der(if utc_time { 0x17 } else { 0x18 }, formatted.as_bytes()))
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn integer(magnitude: &[u8]) -> Vec<u8> {
    let first_significant = magnitude.iter().position(|byte| *byte != 0).unwrap_or(magnitude.len());
    let trimmed = magnitude.get(first_significant..).unwrap_or_default();
    let mut content = Vec::with_capacity(trimmed.len() + 1);
    if trimmed.first().is_none_or(|byte| byte & 0x80 != 0) {
        content.push(0);
    }
    content.extend_from_slice(trimmed);
    der(0x02, &content)
}

fn boolean(value: bool) -> Vec<u8> {
    der(0x01, &[if value { 0xff } else { 0 }])
}

fn octet_string(value: &[u8]) -> Vec<u8> {
    der(0x04, value)
}

fn bit_string(value: &[u8], unused_bits: u8) -> Result<Vec<u8>, UsbError> {
    require(unused_bits <= 7, "Invalid number of unused bits")?;
    let mut content = Vec::with_capacity(value.len() + 1);
    content.push(unused_bits);
    content.extend_from_slice(value);
    Ok(der(0x03, &content))
}

fn object_identifier(value: &str) -> Result<Vec<u8>, UsbError> {
    let invalid = || UsbError::InvalidArgument("Invalid object identifier".into());
    let arcs = value
        .split('.')
        .map(|arc| arc.parse::<u64>().map_err(|_| invalid()))
        .collect::<Result<Vec<u64>, UsbError>>()?;
    let (first, second, rest) = match arcs.as_slice() {
        [first, second, rest @ ..] => (*first, *second, rest),
        _ => return Err(invalid()),
    };
    if first > 2 || (first != 2 && second >= 40) {
        return Err(invalid());
    }
    let mut output = Vec::new();
    write_base128(&mut output, (first * 40).checked_add(second).ok_or_else(invalid)?);
    for arc in rest {
        write_base128(&mut output, *arc);
    }
    Ok(der(0x06, &output))
}

fn write_base128(output: &mut Vec<u8>, value: u64) {
    let mut bytes = vec![(value & 0x7f) as u8];
    let mut remaining = value >> 7;
    while remaining != 0 {
        bytes.push(((remaining & 0x7f) as u8) | 0x80);
        remaining >>= 7;
    }
    bytes.reverse();
    output.extend_from_slice(&bytes);
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(1 + 5 + content.len());
    output.push(tag);
    if content.len() < 0x80 {
        output.push(content.len() as u8);
    } else {
        let length = content.len().to_be_bytes();
        let first_significant = length.iter().position(|byte| *byte != 0).unwrap_or(length.len());
        let significant = length.get(first_significant..).unwrap_or_default();
        output.push(0x80 | significant.len() as u8);
        output.extend_from_slice(significant);
    }
    output.extend_from_slice(content);
    output
}

struct DerReader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> DerReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn read_constructed(&mut self, expected_tag: u8) -> Result<DerReader<'a>, UsbError> {
        Ok(DerReader::new(self.read_value(expected_tag)?))
    }

    fn read_positive_integer(&mut self) -> Result<Vec<u8>, UsbError> {
        let value = self.read_value(0x02)?;
        let first = value.first().copied();
        require(
            first.is_some_and(|byte| byte & 0x80 == 0),
            "Invalid positive DER integer",
        )?;
        require(
            value.len() == 1 || first != Some(0) || value.get(1).is_some_and(|byte| byte & 0x80 != 0),
            "Non-minimal positive DER integer",
        )?;
        Ok(value.to_vec())
    }

    fn exhausted(&self) -> bool {
        self.offset == self.bytes.len()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let byte = self.bytes.get(self.offset).copied()?;
        self.offset += 1;
        Some(byte)
    }

    fn read_value(&mut self, expected_tag: u8) -> Result<&'a [u8], UsbError> {
        require(self.next_byte() == Some(expected_tag), "Unexpected DER tag")?;
        let first = self
            .next_byte()
            .ok_or_else(|| UsbError::InvalidArgument("Missing DER length".into()))?;
        let length = if first < 0x80 {
            usize::from(first)
        } else {
            let count = usize::from(first & 0x7f);
            require(
                (1..=4).contains(&count) && self.offset + count <= self.bytes.len(),
                "Invalid DER length",
            )?;
            require(self.bytes.get(self.offset) != Some(&0), "Non-minimal DER length")?;
            let mut result: usize = 0;
            for _ in 0..count {
                let byte = self
                    .next_byte()
                    .ok_or_else(|| UsbError::InvalidArgument("Invalid DER length".into()))?;
                result = (result << 8) | usize::from(byte);
            }
            let minimum_count = (usize::BITS - result.leading_zeros()).div_ceil(8) as usize;
            require(result >= 0x80 && count == minimum_count, "Non-minimal DER length")?;
            result
        };
        let end = self
            .offset
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| UsbError::InvalidArgument("DER value is truncated".into()))?;
        let value = self.bytes.get(self.offset..end).unwrap_or_default();
        self.offset = end;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use rsa::pkcs1::{DecodeRsaPublicKey, EncodeRsaPublicKey};
    use rsa::pkcs8::DecodePrivateKey;
    use x509_parser::prelude::{FromDer, ParsedExtension, X509Certificate};

    use super::*;

    fn restore(host_id: &str, pem: &[u8]) -> Result<LockdownPairRecord, UsbError> {
        LockdownPairRecord::restore(host_id, "BUID", "aa:bb:cc:dd:ee:ff", pem, pem, pem, pem, pem, pem)
    }

    struct Fixture {
        device_key: PrivateKey,
        device_public_key_pem: Vec<u8>,
        record: LockdownPairRecord,
    }

    fn fixture() -> &'static Fixture {
        static FIXTURE: OnceLock<Fixture> = OnceLock::new();
        FIXTURE.get_or_init(|| {
            let device_key = PrivateKey::new(&mut rand::rngs::SysRng, 2048).unwrap();
            let device_public_key_pem = device_key
                .to_public_key()
                .to_pkcs1_pem(rsa::pkcs1::LineEnding::LF)
                .unwrap()
                .into_bytes();
            let record = LockdownPairRecordGenerator::generate(
                &device_public_key_pem,
                "aa:bb:cc:dd:ee:ff",
                "HOST-ID",
                "SYSTEM-BUID",
            )
            .unwrap();
            Fixture {
                device_key,
                device_public_key_pem,
                record,
            }
        })
    }

    fn der_of(pem_bytes: &[u8], label: &str) -> Vec<u8> {
        let parsed = pem::parse(pem_bytes).unwrap();
        assert_eq!(parsed.tag(), label);
        parsed.contents().to_vec()
    }

    fn verify_signed_by(certificate: &X509Certificate<'_>, issuer: &PublicKey) {
        let tbs_hash = cars_crypto::sha256(&[certificate.tbs_certificate.as_ref()]);
        issuer
            .verify(
                Pkcs1v15Sign::new::<Sha256>(),
                &tbs_hash,
                &certificate.signature_value.data,
            )
            .unwrap();
    }

    fn extension_summary(certificate: &X509Certificate<'_>) -> Vec<(String, bool)> {
        certificate
            .extensions()
            .iter()
            .map(|extension| (extension.oid.to_id_string(), extension.critical))
            .collect()
    }

    fn root_public_key(record: &LockdownPairRecord) -> PublicKey {
        let root_private_der = der_of(record.root_private_key_pem(), "PRIVATE KEY");
        PrivateKey::from_pkcs8_der(&root_private_der).unwrap().to_public_key()
    }

    #[test]
    fn restore_validates_and_redacts() {
        let record = restore("HOST", b"pem").unwrap();
        assert_eq!(record.host_id(), "HOST");
        assert_eq!(record.root_certificate_pem(), b"pem");
        assert_eq!(format!("{record:?}"), "LockdownPairRecord(redacted)");
        assert_eq!(
            restore(" ", b"pem").unwrap_err().to_string(),
            "hostId must not be blank"
        );
        assert_eq!(
            restore("HOST", b"").unwrap_err().to_string(),
            "PEM material must not be empty"
        );
    }

    #[test]
    fn generated_certificates_parse_and_verify_against_root() {
        let fixture = fixture();
        let record = &fixture.record;
        let root_key = root_public_key(record);

        let root_der = der_of(record.root_certificate_pem(), "CERTIFICATE");
        let host_der = der_of(record.host_certificate_pem(), "CERTIFICATE");
        let device_der = der_of(record.device_certificate_pem(), "CERTIFICATE");
        let (rest, root) = X509Certificate::from_der(&root_der).unwrap();
        assert!(rest.is_empty());
        let (rest, host) = X509Certificate::from_der(&host_der).unwrap();
        assert!(rest.is_empty());
        let (rest, device) = X509Certificate::from_der(&device_der).unwrap();
        assert!(rest.is_empty());

        for certificate in [&root, &host, &device] {
            verify_signed_by(certificate, &root_key);
            assert_eq!(certificate.version().0, 2);
            assert_eq!(certificate.raw_serial(), &[0]);
            assert_eq!(certificate.issuer().as_raw(), &[0x30, 0x00]);
            assert_eq!(certificate.subject().as_raw(), &[0x30, 0x00]);
            assert_eq!(
                certificate.signature_algorithm.algorithm.to_id_string(),
                SHA256_WITH_RSA
            );
            assert_eq!(
                certificate.tbs_certificate.signature.algorithm.to_id_string(),
                SHA256_WITH_RSA
            );
            let validity = certificate.validity();
            let lifetime = validity.not_after.timestamp() - validity.not_before.timestamp();
            assert_eq!(lifetime, CERTIFICATE_LIFETIME_SECONDS as i64);
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
            assert!((validity.not_before.timestamp() - now).abs() < 600);
        }

        let host_private_der = der_of(record.host_private_key_pem(), "PRIVATE KEY");
        let host_public = PrivateKey::from_pkcs8_der(&host_private_der).unwrap().to_public_key();
        assert_eq!(
            host.public_key().subject_public_key.data.as_ref(),
            host_public.to_pkcs1_der().unwrap().as_bytes()
        );
        assert_eq!(
            root.public_key().subject_public_key.data.as_ref(),
            root_key.to_pkcs1_der().unwrap().as_bytes()
        );
        assert_eq!(
            device.public_key().subject_public_key.data.as_ref(),
            fixture.device_key.to_public_key().to_pkcs1_der().unwrap().as_bytes()
        );
        assert_eq!(root_key.size() * 8, RSA_KEY_BITS);
        assert_eq!(host_public.size() * 8, RSA_KEY_BITS);
    }

    #[test]
    fn generated_extensions_match_kotlin() {
        let record = &fixture().record;
        let root_der = der_of(record.root_certificate_pem(), "CERTIFICATE");
        let host_der = der_of(record.host_certificate_pem(), "CERTIFICATE");
        let device_der = der_of(record.device_certificate_pem(), "CERTIFICATE");
        let (_, root) = X509Certificate::from_der(&root_der).unwrap();
        let (_, host) = X509Certificate::from_der(&host_der).unwrap();
        let (_, device) = X509Certificate::from_der(&device_der).unwrap();

        assert_eq!(extension_summary(&root), vec![("2.5.29.19".to_owned(), true)]);
        assert_eq!(
            extension_summary(&host),
            vec![("2.5.29.19".to_owned(), true), ("2.5.29.15".to_owned(), true)]
        );
        assert_eq!(
            extension_summary(&device),
            vec![
                ("2.5.29.19".to_owned(), true),
                ("2.5.29.14".to_owned(), false),
                ("2.5.29.15".to_owned(), true)
            ]
        );

        let root_constraints = root.basic_constraints().unwrap().unwrap().value;
        assert!(root_constraints.ca);
        for leaf in [&host, &device] {
            let constraints = leaf.basic_constraints().unwrap().unwrap().value;
            assert!(!constraints.ca);
            assert_eq!(constraints.path_len_constraint, None);
            let usage = leaf.key_usage().unwrap().unwrap().value;
            assert!(usage.digital_signature());
            assert!(usage.key_encipherment());
            assert!(!usage.non_repudiation());
            assert!(!usage.data_encipherment());
        }

        let expected_identifier = cars_crypto::sha1(&[device.public_key().subject_public_key.data.as_ref()]);
        let identifier = device
            .extensions()
            .iter()
            .find_map(|extension| match extension.parsed_extension() {
                ParsedExtension::SubjectKeyIdentifier(identifier) => Some(identifier.0.to_vec()),
                _ => None,
            })
            .unwrap();
        assert_eq!(identifier, expected_identifier);
    }

    #[test]
    fn generated_pem_layout_matches_kotlin() {
        let record = &fixture().record;
        for (label, pem_bytes) in [
            ("CERTIFICATE", record.root_certificate_pem()),
            ("CERTIFICATE", record.host_certificate_pem()),
            ("CERTIFICATE", record.device_certificate_pem()),
            ("PRIVATE KEY", record.host_private_key_pem()),
            ("PRIVATE KEY", record.root_private_key_pem()),
        ] {
            let text = std::str::from_utf8(pem_bytes).unwrap();
            assert!(text.starts_with(&format!("-----BEGIN {label}-----\n")));
            assert!(text.ends_with(&format!("\n-----END {label}-----\n")));
            let lines: Vec<&str> = text.lines().collect();
            let body = &lines[1..lines.len() - 1];
            assert!(body[..body.len() - 1].iter().all(|line| line.len() == 64));
            assert!(body[body.len() - 1].len() <= 64);
        }
        assert_eq!(
            record.device_public_key_pem(),
            fixture().device_public_key_pem.as_slice()
        );
        assert_eq!(record.host_id(), "HOST-ID");
        assert_eq!(record.system_buid(), "SYSTEM-BUID");
        assert_eq!(record.wifi_mac_address(), "aa:bb:cc:dd:ee:ff");
    }

    #[test]
    fn pair_request_dictionary_has_kotlin_keys() {
        let record = &fixture().record;
        let dict = record.to_pair_request_dictionary();
        let keys: Vec<&str> = dict.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "DeviceCertificate",
                "HostCertificate",
                "HostID",
                "RootCertificate",
                "SystemBUID"
            ]
        );
        assert_eq!(
            dict.get("DeviceCertificate"),
            Some(&Value::Data(record.device_certificate_pem().to_vec()))
        );
        assert_eq!(
            dict.get("HostCertificate"),
            Some(&Value::Data(record.host_certificate_pem().to_vec()))
        );
        assert_eq!(
            dict.get("RootCertificate"),
            Some(&Value::Data(record.root_certificate_pem().to_vec()))
        );
        assert_eq!(dict.get("HostID"), Some(&Value::String("HOST-ID".into())));
        assert_eq!(dict.get("SystemBUID"), Some(&Value::String("SYSTEM-BUID".into())));
    }

    #[test]
    fn stored_record_round_trips_byte_for_byte() {
        let record = &fixture().record;
        let stored = record.to_stored();
        let restored = LockdownPairRecord::restore_stored(&stored).unwrap();
        assert_eq!(&restored, record);
        assert_eq!(restored.to_stored(), stored);
        assert_eq!(restored.root_private_key_pem(), record.root_private_key_pem());
        assert_eq!(restored.device_public_key_pem(), record.device_public_key_pem());
    }

    #[test]
    fn stored_record_with_missing_field_fails() {
        let stored = String::from_utf8(fixture().record.to_stored()).unwrap();
        for key in STORED_KEYS {
            let without: String = stored
                .lines()
                .filter(|line| !line.starts_with(&format!("{key}=")))
                .map(|line| format!("{line}\n"))
                .collect();
            assert_eq!(
                LockdownPairRecord::restore_stored(without.as_bytes())
                    .unwrap_err()
                    .to_string(),
                format!("Stored pair record is missing {key}")
            );
        }
        let corrupted = stored.replacen("lockdown_root_cert=", "lockdown_root_cert=zz", 1);
        assert_eq!(
            LockdownPairRecord::restore_stored(corrupted.as_bytes())
                .unwrap_err()
                .to_string(),
            "Stored pair record has invalid lockdown_root_cert"
        );
        let blank = stored.replacen(
            &format!("lockdown_host_id={}", to_hex(b"HOST-ID")),
            &format!("lockdown_host_id={}", to_hex(b" ")),
            1,
        );
        assert_eq!(
            LockdownPairRecord::restore_stored(blank.as_bytes())
                .unwrap_err()
                .to_string(),
            "hostId must not be blank"
        );
    }

    fn usbmuxd_record(record: &LockdownPairRecord, wifi: Option<&str>) -> Dict {
        let mut dict = Dict::new();
        dict.insert(
            "DeviceCertificate".into(),
            Value::Data(record.device_certificate_pem().to_vec()),
        );
        dict.insert("EscrowBag".into(), Value::Data(vec![1, 2, 3]));
        dict.insert(
            "HostCertificate".into(),
            Value::Data(record.host_certificate_pem().to_vec()),
        );
        dict.insert("HostID".into(), Value::String(record.host_id().into()));
        dict.insert(
            "HostPrivateKey".into(),
            Value::Data(record.host_private_key_pem().to_vec()),
        );
        dict.insert(
            "RootCertificate".into(),
            Value::Data(record.root_certificate_pem().to_vec()),
        );
        dict.insert(
            "RootPrivateKey".into(),
            Value::Data(record.root_private_key_pem().to_vec()),
        );
        dict.insert("SystemBUID".into(), Value::String(record.system_buid().into()));
        if let Some(wifi) = wifi {
            dict.insert("WiFiMACAddress".into(), Value::String(wifi.into()));
        }
        dict
    }

    #[test]
    fn restores_from_usbmuxd_pair_record() {
        let fixture = fixture();
        let record = &fixture.record;
        let adopted =
            LockdownPairRecord::from_usbmuxd_pair_record(&usbmuxd_record(record, Some("aa:bb:cc:dd:ee:ff"))).unwrap();
        assert_eq!(&adopted, record);

        let without_wifi = LockdownPairRecord::from_usbmuxd_pair_record(&usbmuxd_record(record, None)).unwrap();
        assert_eq!(without_wifi.wifi_mac_address(), "");
        assert_eq!(without_wifi.host_id(), record.host_id());
        let derived =
            rsa::PublicKey::from_pkcs1_pem(std::str::from_utf8(without_wifi.device_public_key_pem()).unwrap()).unwrap();
        assert_eq!(derived, fixture.device_key.to_public_key());

        for key in [
            "HostID",
            "SystemBUID",
            "HostCertificate",
            "HostPrivateKey",
            "RootCertificate",
            "RootPrivateKey",
            "DeviceCertificate",
        ] {
            let mut dict = usbmuxd_record(record, None);
            dict.shift_remove(key);
            assert_eq!(
                LockdownPairRecord::from_usbmuxd_pair_record(&dict)
                    .unwrap_err()
                    .to_string(),
                format!("usbmuxd pair record is missing {key}")
            );
        }
        let mut wrong_type = usbmuxd_record(record, None);
        wrong_type.insert("HostID".into(), Value::Data(b"HOST".to_vec()));
        assert_eq!(
            LockdownPairRecord::from_usbmuxd_pair_record(&wrong_type)
                .unwrap_err()
                .to_string(),
            "usbmuxd pair record field HostID is not a string"
        );
    }

    #[test]
    fn generate_validates_inputs() {
        let pem = fixture().device_public_key_pem.clone();
        let message = |pem: &[u8], wifi: &str, host: &str, buid: &str| {
            LockdownPairRecordGenerator::generate(pem, wifi, host, buid)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(message(b"", "w", "h", "b"), "devicePublicKeyPkcs1Pem must not be empty");
        assert_eq!(message(&pem, " ", "h", "b"), "wifiAddress must not be blank");
        assert_eq!(message(&pem, "w", "", "b"), "hostId must not be blank");
        assert_eq!(message(&pem, "w", "h", "\t"), "systemBuid must not be blank");
        assert_eq!(
            message(
                b"-----BEGIN PUBLIC KEY-----\nAA==\n-----END PUBLIC KEY-----",
                "w",
                "h",
                "b"
            ),
            "Expected a PKCS#1 RSA public key"
        );
    }

    #[test]
    fn pkcs1_parser_rejects_malformed_der() {
        let wrap = |der: &[u8]| pem_encode("RSA PUBLIC KEY", der);
        let error = |der: &[u8]| parse_pkcs1_rsa_public_key(&wrap(der)).err().unwrap().to_string();
        assert_eq!(error(&[0x31, 0x00]), "Unexpected DER tag");
        assert_eq!(error(&[0x30]), "Missing DER length");
        assert_eq!(error(&[0x30, 0x05, 0x02]), "DER value is truncated");
        assert_eq!(error(&[0x30, 0x81, 0x03, 0x02, 0x01, 0x01]), "Non-minimal DER length");
        assert_eq!(error(&[0x30, 0x03, 0x02, 0x01, 0x81]), "Invalid positive DER integer");
        assert_eq!(
            error(&[0x30, 0x04, 0x02, 0x02, 0x00, 0x01]),
            "Non-minimal positive DER integer"
        );
        assert_eq!(
            error(&[0x30, 0x06, 0x02, 0x01, 0x05, 0x02, 0x01, 0x03, 0x00]),
            "Trailing data in RSA public key"
        );
        let parsed =
            parse_pkcs1_rsa_public_key(&wrap(&[0x30, 0x07, 0x02, 0x02, 0x00, 0x81, 0x02, 0x01, 0x03])).unwrap();
        assert_eq!(parsed.modulus, vec![0x00, 0x81]);
        assert_eq!(parsed.exponent, vec![0x03]);
        assert_eq!(
            pkcs1_public_key(&parsed),
            vec![0x30, 0x07, 0x02, 0x02, 0x00, 0x81, 0x02, 0x01, 0x03]
        );
    }

    #[test]
    fn der_writer_encodings() {
        assert_eq!(integer(&[]), vec![0x02, 0x01, 0x00]);
        assert_eq!(integer(&[0, 0, 2]), vec![0x02, 0x01, 0x02]);
        assert_eq!(integer(&[0x80]), vec![0x02, 0x02, 0x00, 0x80]);
        assert_eq!(
            object_identifier(SHA256_WITH_RSA).unwrap(),
            vec![0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]
        );
        assert_eq!(
            object_identifier("2.5.29.19").unwrap(),
            vec![0x06, 0x03, 0x55, 0x1d, 0x13]
        );
        assert!(object_identifier("1.40").is_err());
        assert!(object_identifier("3.1").is_err());
        assert!(object_identifier("1").is_err());
        assert_eq!(bit_string(&[0xa0], 5).unwrap(), vec![0x03, 0x02, 0x05, 0xa0]);
        assert!(bit_string(&[], 8).is_err());
        let long = der(0x04, &[0u8; 300]);
        assert_eq!(&long[..4], &[0x04, 0x82, 0x01, 0x2c]);
        assert_eq!(der(0x04, &[0u8; 0x80])[..3], [0x04, 0x81, 0x80]);
        assert_eq!(distinguished_name(None).unwrap(), vec![0x30, 0x00]);
    }

    #[test]
    fn certificate_time_switches_to_generalized_time_in_2050() {
        assert_eq!(certificate_time(0).unwrap(), {
            let mut expected = vec![0x17, 13];
            expected.extend_from_slice(b"700101000000Z");
            expected
        });
        let last_utc_second = 2_524_607_999_000;
        assert_eq!(&certificate_time(last_utc_second).unwrap()[2..], b"491231235959Z");
        assert_eq!(certificate_time(last_utc_second).unwrap()[0], 0x17);
        let first_generalized = 2_524_608_000_000;
        let encoded = certificate_time(first_generalized).unwrap();
        assert_eq!(encoded[0], 0x18);
        assert_eq!(&encoded[2..], b"20500101000000Z");
        assert_eq!(&certificate_time(951_782_400_000).unwrap()[2..], b"000229000000Z");
    }

    #[test]
    fn openssl_accepts_root_certificate() {
        let available = std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success());
        if !available {
            return;
        }
        let root_der = der_of(fixture().record.root_certificate_pem(), "CERTIFICATE");
        let mut child = std::process::Command::new("openssl")
            .args(["x509", "-inform", "DER", "-noout", "-text"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(&root_der).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("sha256WithRSAEncryption"));
        assert!(text.contains("CA:TRUE"));
    }
}
