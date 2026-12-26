// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/config/PairingFiles.kt, io/github/numberonebot/chairplay/config/ConfigFiles.kt).
#![allow(dead_code)]

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use cars_airplay::{AirPlayIdentity, PairingStore};
use cars_core::bytes::{from_hex, to_hex_string};
use cars_crypto::{OsRandom, RandomSource, ed25519_generate};
use cars_session::wired::bootstrap::HostIds;
use cars_usb::{LockdownPairRecord, PairRecordSource, PairRecordsFor, UsbError};
use toml::{Table, Value};

pub(crate) const IDENTITY_FILE: &str = "identity.toml";
pub(crate) const HOST_FILE: &str = "host.toml";
pub(crate) const PAIRINGS_DIR: &str = "pairings";
pub(crate) const LOCKDOWN_DIR: &str = "lockdown";
const DAMAGED_PAIRINGS_DIR: &str = "logs/damaged-pairings";
const DAMAGED_LOCKDOWN_DIR: &str = "logs/damaged-lockdown";
const KEY_BYTES: usize = 32;

static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(crate) enum StoreError {
    Damaged {
        path: PathBuf,
        problem: String,
        remedy: &'static str,
    },
    Io {
        path: PathBuf,
        error: io::Error,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Damaged { path, problem, remedy } => write!(f, "{} {problem}. {remedy}", path.display()),
            Self::Io { path, error } => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for StoreError {}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> StoreError + '_ {
    move |error| StoreError::Io {
        path: path.to_owned(),
        error,
    }
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Replaces `path` with `bytes` in one step: a complete copy is flushed beside it and renamed over it, so a crash
/// leaves the previous contents. The file is readable and writable by the user alone on Unix.
pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_private_dir(dir)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = dir.join(format!(
        ".{name}.{}.{}.saving",
        std::process::id(),
        TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn random_uuid(rng: &dyn RandomSource) -> String {
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = to_hex_string(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// A small TOML store: its line of the parse error only, since the parser quotes the line and these files hold keys.
fn read_table(path: &Path, remedy: &'static str) -> Result<Option<Table>, StoreError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(path)(error)),
    };
    let damaged = |problem: String| StoreError::Damaged {
        path: path.to_owned(),
        problem,
        remedy,
    };
    let text = String::from_utf8(bytes).map_err(|_| damaged("is not UTF-8 text".into()))?;
    text.parse::<Table>().map(Some).map_err(|error| {
        let line = error
            .span()
            .map(|span| text.get(..span.start).unwrap_or(&text).matches('\n').count() + 1);
        damaged(match line {
            Some(line) => format!("is not valid TOML (line {line})"),
            None => "is not valid TOML".into(),
        })
    })
}

fn text_field<'a>(table: &'a Table, name: &str) -> Option<&'a str> {
    table
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn key_field(table: &Table, name: &str) -> Option<[u8; KEY_BYTES]> {
    text_field(table, name)
        .and_then(from_hex)
        .and_then(|bytes| <[u8; KEY_BYTES]>::try_from(bytes).ok())
}

fn toml_string(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

const IDENTITY_REMEDY: &str = "Delete it to make a new one; every iPhone then pairs with cars again";

pub(crate) fn load_identity(dir: &Path) -> Result<AirPlayIdentity, StoreError> {
    load_identity_with(dir, &OsRandom)
}

fn load_identity_with(dir: &Path, rng: &dyn RandomSource) -> Result<AirPlayIdentity, StoreError> {
    let path = dir.join(IDENTITY_FILE);
    if let Some(table) = read_table(&path, IDENTITY_REMEDY)? {
        let damaged = |problem: &str| StoreError::Damaged {
            path: path.clone(),
            problem: problem.to_owned(),
            remedy: IDENTITY_REMEDY,
        };
        let private_key = key_field(&table, "private_key").ok_or_else(|| damaged("has no valid private_key"))?;
        let public_key = key_field(&table, "public_key").ok_or_else(|| damaged("has no valid public_key"))?;
        let pairing_id = text_field(&table, "pairing_id").ok_or_else(|| damaged("has no pairing_id"))?;
        return Ok(AirPlayIdentity {
            private_key,
            public_key,
            pairing_id: pairing_id.to_owned(),
        });
    }
    let keys = ed25519_generate(rng);
    let identity = AirPlayIdentity {
        private_key: keys.private_key,
        public_key: keys.public_key,
        pairing_id: random_uuid(rng),
    };
    let text = format!(
        "# The receiver's AirPlay identity. Deleting this file makes a new one, and every iPhone then pairs again.\n\
         private_key = {}\npublic_key = {}\npairing_id = {}\n",
        toml_string(&to_hex_string(&identity.private_key)),
        toml_string(&to_hex_string(&identity.public_key)),
        toml_string(&identity.pairing_id),
    );
    write_private_file(&path, text.as_bytes()).map_err(io_error(&path))?;
    Ok(identity)
}

const HOST_REMEDY: &str = "Delete it to make a new one; every iPhone then asks to trust this computer again";

pub(crate) fn load_host_ids(dir: &Path) -> Result<HostIds, StoreError> {
    load_host_ids_with(dir, &OsRandom)
}

fn load_host_ids_with(dir: &Path, rng: &dyn RandomSource) -> Result<HostIds, StoreError> {
    let path = dir.join(HOST_FILE);
    if let Some(table) = read_table(&path, HOST_REMEDY)? {
        let damaged = |problem: &str| StoreError::Damaged {
            path: path.clone(),
            problem: problem.to_owned(),
            remedy: HOST_REMEDY,
        };
        let host_id = text_field(&table, "host_id").ok_or_else(|| damaged("has no host_id"))?;
        let system_buid = text_field(&table, "system_buid").ok_or_else(|| damaged("has no system_buid"))?;
        return Ok(HostIds {
            host_id: host_id.to_owned(),
            system_buid: system_buid.to_owned(),
        });
    }
    let ids = HostIds {
        host_id: random_uuid(rng).to_uppercase(),
        system_buid: random_uuid(rng).to_uppercase(),
    };
    let text = format!(
        "# This computer's Lockdown identity for wired iPhones, made once.\nhost_id = {}\nsystem_buid = {}\n",
        toml_string(&ids.host_id),
        toml_string(&ids.system_buid),
    );
    write_private_file(&path, text.as_bytes()).map_err(io_error(&path))?;
    Ok(ids)
}

/// Moves a damaged file under `damaged_dir`, out of the way of startup and of the next save, and says where.
fn preserve_damaged(file: &Path, damaged_dir: &Path, what: &str) {
    let moved = (|| {
        create_private_dir(damaged_dir)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let backup = damaged_dir.join(format!("{name}-{stamp}.damaged"));
        std::fs::rename(file, &backup)?;
        Ok::<_, io::Error>(backup)
    })();
    match moved {
        Ok(backup) => tracing::warn!(
            "A damaged {what} was moved to {}. Pair the iPhone again.",
            backup.display()
        ),
        Err(_) => tracing::warn!(
            "A damaged {what} could not be read or moved out of {}. Check file permissions and pair the iPhone again.",
            file.display()
        ),
    }
}

/// One file per paired controller in `pairings/`: the name is the identifier in hex, as Windows forbids some of
/// its characters, and the contents are its 32-byte long-term public key in hex.
pub(crate) struct PairingFiles {
    dir: PathBuf,
    damaged_dir: PathBuf,
}

impl PairingFiles {
    pub(crate) fn open(config_dir: &Path) -> io::Result<Self> {
        let dir = config_dir.join(PAIRINGS_DIR);
        create_private_dir(&dir)?;
        Ok(Self {
            dir,
            damaged_dir: config_dir.join(DAMAGED_PAIRINGS_DIR),
        })
    }

    /// Every valid pairing; a damaged one is moved out of `pairings/` so it neither blocks startup nor marks an
    /// iPhone as known.
    pub(crate) fn load_all(&self) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut pairings = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            match Self::read_pairing(&name, &entry.path()) {
                Some(pairing) => pairings.push(pairing),
                None => preserve_damaged(&entry.path(), &self.damaged_dir, "iPhone pairing"),
            }
        }
        pairings.sort();
        Ok(pairings)
    }

    fn read_pairing(name: &str, path: &Path) -> Option<(String, Vec<u8>)> {
        let identifier = String::from_utf8(from_hex(name)?).ok()?;
        let text = String::from_utf8(std::fs::read(path).ok()?).ok()?;
        let key = from_hex(text.trim())?;
        (!identifier.is_empty() && key.len() == KEY_BYTES).then_some((identifier, key))
    }

    pub(crate) fn save(&self, identifier: &str, key: &[u8]) -> io::Result<()> {
        let path = self.dir.join(to_hex_string(identifier.as_bytes()));
        write_private_file(&path, to_hex_string(key).as_bytes())
    }

    pub(crate) fn iphone_known(&self) -> bool {
        std::fs::read_dir(&self.dir)
            .map(|entries| {
                entries
                    .flatten()
                    .any(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            })
            .unwrap_or(false)
    }
}

/// The paired controllers from `pairings/`, with every later save written there. PairingStore holds keys in memory
/// only; its on_save hook is the persistence, and is quiet while the saved records are loaded back into it.
pub(crate) fn load_pairings(config_dir: &Path) -> io::Result<Arc<PairingStore>> {
    let files = Arc::new(PairingFiles::open(config_dir)?);
    let loaded = Arc::new(AtomicBool::new(false));
    let hook_files = Arc::clone(&files);
    let hook_loaded = Arc::clone(&loaded);
    let store = PairingStore::new(Some(Arc::new(move |identifier: &str, key: &[u8]| {
        if !hook_loaded.load(Ordering::Acquire) {
            return;
        }
        if let Err(error) = hook_files.save(identifier, key) {
            tracing::error!(
                "an iPhone pairing could not be saved in {}: {error}",
                hook_files.dir.display()
            );
        }
    })));
    for (identifier, key) in files.load_all()? {
        store.save(&identifier, &key);
    }
    loaded.store(true, Ordering::Release);
    Ok(Arc::new(store))
}

/// Each wired iPhone's Lockdown pair record in `lockdown/`, keyed by its UDID; an iPhone that gives none shares one.
pub(crate) fn pair_records(config_dir: &Path) -> Arc<PairRecordsFor> {
    let config_dir = config_dir.to_owned();
    Arc::new(move |udid: Option<&str>| {
        let file = PairRecordFile::for_udid(&config_dir, udid.unwrap_or(UNKNOWN_IPHONE))?;
        Ok(Arc::new(file) as Arc<dyn PairRecordSource>)
    })
}

const UNKNOWN_IPHONE: &str = "iphone";
const PAIR_RECORD_REMEDY: &str = "Delete it to pair the iPhone again";
const PAIR_RECORD_FIELDS: [&str; 6] = [
    "device_public_key",
    "device_certificate",
    "host_private_key",
    "host_certificate",
    "root_private_key",
    "root_certificate",
];

pub(crate) struct PairRecordFile {
    path: PathBuf,
    damaged_dir: PathBuf,
}

impl PairRecordFile {
    pub(crate) fn for_udid(config_dir: &Path, udid: &str) -> Result<Self, UsbError> {
        let valid = !udid.is_empty() && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !valid {
            return Err(UsbError::InvalidArgument(format!(
                "UDID must be letters, digits and dashes, not \"{}\"",
                udid.escape_debug()
            )));
        }
        Ok(Self {
            path: config_dir.join(LOCKDOWN_DIR).join(format!("{udid}.toml")),
            damaged_dir: config_dir.join(DAMAGED_LOCKDOWN_DIR),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<Option<LockdownPairRecord>, StoreError> {
        let Some(table) = read_table(&self.path, PAIR_RECORD_REMEDY)? else {
            return Ok(None);
        };
        let damaged = |problem: String| StoreError::Damaged {
            path: self.path.clone(),
            problem,
            remedy: PAIR_RECORD_REMEDY,
        };
        let text = |name: &str| text_field(&table, name).ok_or_else(|| damaged(format!("has no {name}")));
        let host_id = text("host_id")?;
        let system_buid = text("system_buid")?;
        let wifi_mac_address = text("wifi_mac_address")?;
        let mut pems = Vec::with_capacity(PAIR_RECORD_FIELDS.len());
        for name in PAIR_RECORD_FIELDS {
            let pem = table
                .get(name)
                .and_then(Value::as_str)
                .filter(|pem| !pem.trim().is_empty())
                .ok_or_else(|| damaged(format!("has no {name}")))?;
            pems.push(pem.as_bytes());
        }
        LockdownPairRecord::restore(
            host_id,
            system_buid,
            wifi_mac_address,
            pems[0],
            pems[1],
            pems[2],
            pems[3],
            pems[4],
            pems[5],
        )
        .map(Some)
        .map_err(|error| damaged(format!("is not a usable pair record ({error})")))
    }

    fn render(record: &LockdownPairRecord) -> Result<String, UsbError> {
        let pem = |name: &str, bytes: &[u8]| {
            std::str::from_utf8(bytes)
                .map(toml_string)
                .map_err(|_| UsbError::InvalidArgument(format!("{name} must be PEM text")))
        };
        Ok(format!(
            "# The Lockdown pairing with one iPhone. Deleting this file makes the iPhone ask to trust this computer again.\n\
             host_id = {}\nsystem_buid = {}\nwifi_mac_address = {}\n\
             device_public_key = {}\ndevice_certificate = {}\nhost_private_key = {}\n\
             host_certificate = {}\nroot_private_key = {}\nroot_certificate = {}\n",
            toml_string(record.host_id()),
            toml_string(record.system_buid()),
            toml_string(record.wifi_mac_address()),
            pem("device_public_key", record.device_public_key_pem())?,
            pem("device_certificate", record.device_certificate_pem())?,
            pem("host_private_key", record.host_private_key_pem())?,
            pem("host_certificate", record.host_certificate_pem())?,
            pem("root_private_key", record.root_private_key_pem())?,
            pem("root_certificate", record.root_certificate_pem())?,
        ))
    }
}

fn usb_error(error: StoreError) -> UsbError {
    match error {
        StoreError::Io { error, .. } => UsbError::Io(error),
        damaged @ StoreError::Damaged { .. } => UsbError::IllegalState(damaged.to_string()),
    }
}

impl PairRecordSource for PairRecordFile {
    /// A damaged record is an error naming the file; it stays where it is.
    fn load(&self) -> Result<Option<LockdownPairRecord>, UsbError> {
        self.read().map_err(usb_error)
    }

    /// A damaged record in the way is moved aside, with a warning, before the new one replaces it.
    fn save(&self, record: &LockdownPairRecord) -> Result<(), UsbError> {
        let text = Self::render(record)?;
        if let Err(StoreError::Damaged { .. }) = self.read() {
            preserve_damaged(&self.path, &self.damaged_dir, "Lockdown pair record");
        }
        write_private_file(&self.path, text.as_bytes()).map_err(UsbError::Io)
    }

    fn clear(&self) -> Result<(), UsbError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(UsbError::Io(error)),
        }
    }

    fn can_pair(&self) -> bool {
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use cars_crypto::FixedRandom;

    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cars-app-test-{}-{}",
                std::process::id(),
                TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn files_in(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    found.extend(files_in(&path));
                } else {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    #[cfg(unix)]
    fn assert_private(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{}", path.display());
    }

    #[cfg(not(unix))]
    fn assert_private(_path: &Path) {}

    fn record(host_id: &str) -> LockdownPairRecord {
        LockdownPairRecord::restore(
            host_id,
            "BUID",
            "aa:bb:cc:dd:ee:ff",
            b"-----BEGIN RSA PUBLIC KEY-----\nAAAA\n-----END RSA PUBLIC KEY-----\n",
            b"device cert",
            b"host key",
            b"host cert",
            b"root key",
            b"root cert",
        )
        .unwrap()
    }

    #[test]
    fn atomic_writes_replace_contents_and_leave_no_temporary() {
        let dir = TempDir::new();
        let path = dir.path().join("a").join("store.toml");
        write_private_file(&path, b"one").unwrap();
        write_private_file(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(files_in(dir.path()), vec![path.clone()]);
        assert_private(&path);
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_loses_wider_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let path = dir.path().join("store.toml");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private_file(&path, b"new").unwrap();
        assert_private(&path);
    }

    #[test]
    fn identity_is_generated_once_and_survives_reload() {
        let dir = TempDir::new();
        let first = load_identity(dir.path()).unwrap();
        let path = dir.path().join(IDENTITY_FILE);
        assert_private(&path);
        let second = load_identity(dir.path()).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.pairing_id.len(), 36);
        let signature = cars_crypto::ed25519_sign(&first.private_key, b"data");
        assert!(cars_crypto::ed25519_verify(&first.public_key, b"data", &signature));
    }

    #[test]
    fn identity_generation_is_pinned_by_the_random_source() {
        let dir = TempDir::new();
        let mut stream = vec![7u8; 32];
        stream.extend([0u8; 16]);
        let identity = load_identity_with(dir.path(), &FixedRandom::new(stream)).unwrap();
        assert_eq!(identity.private_key, [7u8; 32]);
        assert_eq!(identity.pairing_id, "00000000-0000-4000-8000-000000000000");
    }

    #[test]
    fn a_damaged_identity_is_reported_and_kept() {
        let dir = TempDir::new();
        let path = dir.path().join(IDENTITY_FILE);
        for (contents, problem) in [
            (
                "public_key = \"00ff\"\npairing_id = \"x\"\n",
                "has no valid private_key",
            ),
            (
                "private_key = \"not hex\"\npublic_key = \"00ff\"\npairing_id = \"x\"\n",
                "has no valid private_key",
            ),
            ("private_key = \"00\"\n", "has no valid private_key"),
            ("private_key = [1, 2\n", "is not valid TOML (line 1)"),
        ] {
            std::fs::write(&path, contents).unwrap();
            let error = load_identity(dir.path()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{} {problem}. {IDENTITY_REMEDY}", path.display())
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
        let keys = format!(
            "private_key = \"{}\"\npublic_key = \"{}\"\n",
            "11".repeat(32),
            "22".repeat(32)
        );
        std::fs::write(&path, &keys).unwrap();
        let error = load_identity(dir.path()).unwrap_err().to_string();
        assert!(error.contains("has no pairing_id"), "{error}");
        assert!(!error.contains(&"11".repeat(32)), "{error}");
    }

    #[test]
    fn host_ids_survive_reload_and_damage_is_reported() {
        let dir = TempDir::new();
        let ids = load_host_ids(dir.path()).unwrap();
        assert_eq!(ids.host_id.len(), 36);
        assert_eq!(ids.host_id, ids.host_id.to_uppercase());
        assert_ne!(ids.host_id, ids.system_buid);
        assert_private(&dir.path().join(HOST_FILE));
        assert_eq!(load_host_ids(dir.path()).unwrap(), ids);

        std::fs::write(dir.path().join(HOST_FILE), "host_id = \"A\"\n").unwrap();
        let error = load_host_ids(dir.path()).unwrap_err().to_string();
        assert!(
            error.ends_with(&format!("has no system_buid. {HOST_REMEDY}")),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(HOST_FILE)).unwrap(),
            "host_id = \"A\"\n"
        );
    }

    fn key() -> Vec<u8> {
        (1..=32).collect()
    }

    #[test]
    fn saving_and_replacing_a_pairing_persists_a_complete_key() {
        let dir = TempDir::new();
        let files = PairingFiles::open(dir.path()).unwrap();
        assert!(!files.iphone_known());
        files.save("phone", &key()).unwrap();
        let reloaded = PairingFiles::open(dir.path()).unwrap();
        assert_eq!(reloaded.load_all().unwrap(), vec![("phone".to_owned(), key())]);
        let replacement: Vec<u8> = key().into_iter().rev().collect();
        files.save("phone", &replacement).unwrap();
        assert_eq!(files.load_all().unwrap(), vec![("phone".to_owned(), replacement)]);
        let stored = files_in(&dir.path().join(PAIRINGS_DIR));
        assert_eq!(stored.len(), 1);
        assert_private(&stored[0]);
        assert!(files.iphone_known());
    }

    #[test]
    fn damaged_pairing_does_not_block_valid_pairings() {
        let dir = TempDir::new();
        let pairings = dir.path().join(PAIRINGS_DIR);
        std::fs::create_dir_all(&pairings).unwrap();
        std::fs::write(pairings.join(to_hex_string(b"good")), to_hex_string(&key())).unwrap();
        let broken = pairings.join(to_hex_string(b"broken"));
        std::fs::write(&broken, [0u8; 64]).unwrap();

        let files = PairingFiles::open(dir.path()).unwrap();
        assert_eq!(files.load_all().unwrap(), vec![("good".to_owned(), key())]);
        assert!(files.iphone_known());
        assert!(!broken.exists());
        let preserved = files_in(&dir.path().join("logs"));
        assert_eq!(preserved.len(), 1);
        assert_eq!(std::fs::read(&preserved[0]).unwrap(), vec![0u8; 64]);
    }

    #[test]
    fn invalid_records_do_not_count_as_a_known_iphone() {
        for contents in ["", "0", "gg", "00", &"00".repeat(33), &"\u{0}".repeat(64)] {
            let dir = TempDir::new();
            let pairings = dir.path().join(PAIRINGS_DIR);
            std::fs::create_dir_all(&pairings).unwrap();
            std::fs::write(pairings.join(to_hex_string(b"phone")), contents).unwrap();
            let files = PairingFiles::open(dir.path()).unwrap();
            assert!(files.load_all().unwrap().is_empty(), "{contents:?}");
            assert!(!files.iphone_known(), "{contents:?}");
        }
    }

    #[test]
    fn bad_filenames_and_non_utf8_records_do_not_block_loading() {
        let dir = TempDir::new();
        let pairings = dir.path().join(PAIRINGS_DIR);
        std::fs::create_dir_all(&pairings).unwrap();
        std::fs::write(pairings.join("not-hex"), to_hex_string(&key())).unwrap();
        std::fs::write(pairings.join("70686f6e65"), [0xff]).unwrap();
        std::fs::write(pairings.join(to_hex_string(&[0xff, 0xfe])), to_hex_string(&key())).unwrap();
        let files = PairingFiles::open(dir.path()).unwrap();
        assert!(files.load_all().unwrap().is_empty());
        assert!(files_in(&pairings).is_empty());
        assert_eq!(files_in(&dir.path().join(DAMAGED_PAIRINGS_DIR)).len(), 3);
    }

    #[test]
    fn hidden_files_are_neither_pairings_nor_damage() {
        let dir = TempDir::new();
        let pairings = dir.path().join(PAIRINGS_DIR);
        std::fs::create_dir_all(&pairings).unwrap();
        std::fs::write(pairings.join(".DS_Store"), b"finder").unwrap();
        let files = PairingFiles::open(dir.path()).unwrap();
        assert!(files.load_all().unwrap().is_empty());
        assert!(!files.iphone_known());
        assert!(pairings.join(".DS_Store").exists());
    }

    #[test]
    fn pairing_store_saves_through_its_hook_and_reloads() {
        let dir = TempDir::new();
        let store = load_pairings(dir.path()).unwrap();
        store.save("phone", &key());
        assert_eq!(load_pairings(dir.path()).unwrap().get("phone"), Some(key()));
        assert_eq!(files_in(&dir.path().join(PAIRINGS_DIR)).len(), 1);
    }

    #[test]
    fn pair_records_survive_reload_and_clear() {
        let dir = TempDir::new();
        let file = PairRecordFile::for_udid(dir.path(), "00008030-001A2C3E0E12802E").unwrap();
        assert_eq!(file.load().unwrap(), None);
        assert!(file.can_pair());
        file.save(&record("HOST")).unwrap();
        assert_private(file.path());
        let reloaded = PairRecordFile::for_udid(dir.path(), "00008030-001A2C3E0E12802E").unwrap();
        assert_eq!(reloaded.load().unwrap(), Some(record("HOST")));
        reloaded.save(&record("OTHER")).unwrap();
        assert_eq!(file.load().unwrap(), Some(record("OTHER")));
        file.clear().unwrap();
        assert_eq!(file.load().unwrap(), None);
        file.clear().unwrap();
    }

    #[test]
    fn pair_records_are_per_udid() {
        let dir = TempDir::new();
        let first = PairRecordFile::for_udid(dir.path(), "AAAA").unwrap();
        let second = PairRecordFile::for_udid(dir.path(), "BBBB").unwrap();
        first.save(&record("FIRST")).unwrap();
        assert_eq!(second.load().unwrap(), None);
        assert!(PairRecordFile::for_udid(dir.path(), "../escape").is_err());
        assert!(PairRecordFile::for_udid(dir.path(), "").is_err());
    }

    #[test]
    fn wired_pair_records_are_the_udids_files() {
        let dir = TempDir::new();
        let records = pair_records(dir.path());
        records(Some("AAAA")).unwrap().save(&record("FIRST")).unwrap();
        records(None).unwrap().save(&record("UNKNOWN")).unwrap();
        let lockdown = dir.path().join(LOCKDOWN_DIR);
        assert_eq!(
            files_in(&lockdown),
            vec![lockdown.join("AAAA.toml"), lockdown.join("iphone.toml")]
        );
        assert_eq!(
            PairRecordFile::for_udid(dir.path(), "AAAA").unwrap().load().unwrap(),
            Some(record("FIRST"))
        );
        assert!(records(Some("../escape")).is_err());
    }

    #[test]
    fn a_damaged_pair_record_is_reported_then_moved_aside_by_a_save() {
        let dir = TempDir::new();
        let file = PairRecordFile::for_udid(dir.path(), "UDID").unwrap();
        std::fs::create_dir_all(file.path().parent().unwrap()).unwrap();
        let damaged = "host_id = \"HOST\"\nhost_private_key = \"-----BEGIN PRIVATE KEY-----\"\n";
        std::fs::write(file.path(), damaged).unwrap();

        let error = file.load().unwrap_err().to_string();
        assert_eq!(
            error,
            format!("{} has no system_buid. {PAIR_RECORD_REMEDY}", file.path().display())
        );
        assert!(!error.contains("PRIVATE KEY"));
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), damaged);

        file.save(&record("HOST")).unwrap();
        assert_eq!(file.load().unwrap(), Some(record("HOST")));
        let preserved = files_in(&dir.path().join(DAMAGED_LOCKDOWN_DIR));
        assert_eq!(preserved.len(), 1);
        assert_eq!(std::fs::read_to_string(&preserved[0]).unwrap(), damaged);
    }

    #[test]
    fn random_uuids_are_version_4() {
        let uuid = random_uuid(&FixedRandom::new(vec![0xffu8; 16]));
        assert_eq!(uuid, "ffffffff-ffff-4fff-bfff-ffffffffffff");
    }
}
