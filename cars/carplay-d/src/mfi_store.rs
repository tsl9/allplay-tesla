//! Offline software MFi identity manager (MFi v3 P-256 ECDSA + MFi v2 RSA)
//! plus Sentry/USB drive scanner and temporary 5-minute LAN QR upload portal.

use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Json};
use axum::routing::{get, post};
use base64::Engine as _;
use cars_mfi::linux_i2c::LinuxI2cTransport;
use cars_mfi::{
    DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH, LocalMfiAuthenticationClient, MfiAuthenticationClient,
    MfiAuthenticator, MfiError,
};
use parking_lot::{Mutex, RwLock};
use rsa::PrivateKey as RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey as RsaSigningKey;
use rsa::pkcs8::DecodePrivateKey as RsaDecodePkcs8;
use rsa::signature::{SignatureEncoding, Signer};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};

const KEY_FILE: &str = "identity.pk8";
const CERT_FILE: &str = "certificate.p7b";
const MAX_FILE_BYTES: usize = 32 * 1024;
pub const QR_PORTAL_PORT: u16 = 49531;

#[derive(Clone, Debug, Serialize)]
pub struct MfiStatus {
    pub ready: bool,
    pub key_type: String,
    pub cert_sha256: String,
    pub cert_bytes: usize,
    pub signatures_issued: usize,
    pub store_dir: String,
    pub error: Option<String>,
}

/// RSA MFi v2 fallback authenticator when a user imports an RSA identity.pk8.
struct RsaMfiAuthenticator {
    key: RsaPrivateKey,
    certificate: Vec<u8>,
    signatures: Arc<AtomicUsize>,
}

impl MfiAuthenticator for RsaMfiAuthenticator {
    fn protocol_major(&self) -> Result<u8, MfiError> {
        Ok(2)
    }

    fn read_certificate(&self, maximum_output_length: usize) -> Result<Vec<u8>, MfiError> {
        if self.certificate.len() > maximum_output_length {
            return Err(MfiError::InvalidData(format!(
                "certificate {} bytes exceeds max {}",
                self.certificate.len(),
                maximum_output_length
            )));
        }
        Ok(self.certificate.clone())
    }

    fn sign_challenge(&self, challenge: &[u8]) -> Result<Vec<u8>, MfiError> {
        let sig_bytes = if challenge.len() == 20 {
            let sk = RsaSigningKey::<Sha1>::new(self.key.clone());
            sk.sign(challenge).to_bytes().to_vec()
        } else {
            let sk = RsaSigningKey::<Sha256>::new(self.key.clone());
            sk.sign(challenge).to_bytes().to_vec()
        };
        self.signatures.fetch_add(1, Ordering::Relaxed);
        Ok(sig_bytes)
    }
}

pub struct LoadedMfi {
    pub authenticator: Arc<dyn MfiAuthenticator>,
    pub key_type: String,
    pub cert_sha256: String,
    pub cert_bytes: usize,
    pub signatures: Arc<AtomicUsize>,
}

pub fn load_mfi_bytes(key_bytes: &[u8], cert_bytes: &[u8]) -> Result<LoadedMfi, String> {
    if key_bytes.is_empty() || key_bytes.len() > MAX_FILE_BYTES {
        return Err(format!("identity.pk8 大小异常 ({} bytes)", key_bytes.len()));
    }
    if cert_bytes.is_empty() || cert_bytes.len() > MAX_FILE_BYTES {
        return Err(format!("certificate.p7b 大小异常 ({} bytes)", cert_bytes.len()));
    }

    let cert_sha256 = hex::encode(Sha256::digest(cert_bytes));
    let signatures = Arc::new(AtomicUsize::new(0));

    // 1. Primary path: MFi v3 ECDSA P-256 via cars-mfi (includes strict cert/key pair cryptographic check!)
    let sig_counter = signatures.clone();
    match LocalMfiAuthenticationClient::load(
        key_bytes,
        cert_bytes,
        Arc::new(move |_| {
            sig_counter.fetch_add(1, Ordering::Relaxed);
        }),
    ) {
        Ok(client) => {
            return Ok(LoadedMfi {
                authenticator: Arc::new(client),
                key_type: "ECDSA P-256 (MFi v3)".to_owned(),
                cert_sha256,
                cert_bytes: cert_bytes.len(),
                signatures,
            });
        }
        Err(p256_err) => {
            // 2. Fallback path: MFi v2 RSA (PKCS#8 DER/PEM or PKCS#1 DER/PEM)
            let rsa_key = parse_rsa_key(key_bytes);
            if let Ok(key) = rsa_key {
                let auth = Arc::new(RsaMfiAuthenticator {
                    key,
                    certificate: cert_bytes.to_vec(),
                    signatures: signatures.clone(),
                });
                // Self-check signing
                let probe = [0x42u8; 32];
                auth.sign_challenge(&probe)
                    .map_err(|e| format!("RSA 签名自检失败: {e}"))?;
                return Ok(LoadedMfi {
                    authenticator: auth,
                    key_type: "RSA (MFi v2)".to_owned(),
                    cert_sha256,
                    cert_bytes: cert_bytes.len(),
                    signatures,
                });
            }
            Err(format!("MFi 证书或私钥校验失败: {p256_err}"))
        }
    }
}

/// Car-native MFi: use the vehicle's built-in Apple MFi authentication coprocessor
/// over Linux I2C instead of imported offline identity files. On Tesla INFOZ the chip
/// sits on `/dev/i2c-2` (adapter "AMD MP2 i2c bus 0") at 7-bit address 0x10 and speaks
/// Apple authentication coprocessor 3.0 — the same chip allplay-tesla uses.
///
/// Override with env `CARPLAY_MFI_I2C_BUS` (default `/dev/i2c-2`) and
/// `CARPLAY_MFI_I2C_ADDR` (hex `0x10` or decimal, default `0x10`). Returns `Err` when
/// no chip answers so the caller can fall back to offline identity files.
///
/// The coprocessor is a single-owner resource: stop any other CarPlay daemon
/// (e.g. allplay-tesla's rootd) before relying on this path.
pub fn try_hardware_mfi() -> Result<LoadedMfi, String> {
    let bus = std::env::var("CARPLAY_MFI_I2C_BUS").unwrap_or_else(|_| "/dev/i2c-2".to_owned());
    let addr: u8 = match std::env::var("CARPLAY_MFI_I2C_ADDR") {
        Ok(v) => {
            let v = v.trim().to_owned();
            let parsed = if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
                u8::from_str_radix(hex, 16)
            } else {
                v.parse::<u8>()
            };
            parsed.map_err(|_| format!("CARPLAY_MFI_I2C_ADDR 非法: {v}"))?
        }
        Err(_) => 0x10,
    };

    if !Path::new(&bus).exists() {
        return Err(format!("i2c 总线不存在: {bus}"));
    }

    let transport = LinuxI2cTransport::open(&bus)
        .map_err(|e| format!("打开 {bus} 失败（检查进程用户是否在 i2c 组）: {e}"))?;
    let client = MfiAuthenticationClient::new(transport, addr)
        .map_err(|e| format!("MFi 协处理器初始化失败: {e}"))?;

    // Presence gate: a real coprocessor answers the protocol-major register.
    // (On this chip reg 0x02 reads 0x03 for MFi v3.) Certificate/signing happen
    // during the CarPlay handshake; do NOT require a cert pre-read here, since a
    // transient read must not keep the whole receiver in standby.
    let major = client
        .protocol_major()
        .map_err(|e| format!("未检测到 MFi 芯片 @ {bus} 0x{addr:02x}: {e}"))?;
    eprintln!("MFi: 使用车载协处理器 v{major} @ {bus} 0x{addr:02x}");

    // Best-effort certificate pre-read, only to populate status fields.
    let (cert_sha256, cert_bytes) =
        match client.read_certificate(DEFAULT_MAXIMUM_CERTIFICATE_OUTPUT_LENGTH) {
            Ok(c) if !c.is_empty() => (hex::encode(Sha256::digest(&c)), c.len()),
            Ok(_) => (String::new(), 0),
            Err(e) => {
                eprintln!("MFi: 证书预读失败（握手时再读）: {e}");
                (String::new(), 0)
            }
        };
    Ok(LoadedMfi {
        authenticator: Arc::new(client),
        key_type: format!("硬件 MFi 协处理器 v{major} ({bus} @ 0x{addr:02x})"),
        cert_sha256,
        cert_bytes,
        signatures: Arc::new(AtomicUsize::new(0)),
    })
}

fn parse_rsa_key(bytes: &[u8]) -> Result<RsaPrivateKey, String> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        if let Ok(k) = RsaPrivateKey::from_pkcs8_pem(text) {
            return Ok(k);
        }
        if let Ok(k) = RsaPrivateKey::from_pkcs1_pem(text) {
            return Ok(k);
        }
    }
    if let Ok(k) = RsaPrivateKey::from_pkcs8_der(bytes) {
        return Ok(k);
    }
    if let Ok(k) = RsaPrivateKey::from_pkcs1_der(bytes) {
        return Ok(k);
    }
    Err("not a valid RSA key".to_owned())
}

pub struct MfiStore {
    dir: PathBuf,
    loaded: RwLock<Option<Arc<LoadedMfi>>>,
    last_error: RwLock<Option<String>>,
    on_reload: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    qr_portal: Mutex<Option<QrPortalHandle>>,
}

struct QrPortalHandle {
    token: String,
    expires_at: Instant,
    abort: tokio::task::AbortHandle,
}

#[derive(Clone, Debug, Serialize)]
pub struct QrPortalStatus {
    pub active: bool,
    pub port: u16,
    pub urls: Vec<String>,
    pub remaining_secs: u64,
}

impl MfiStore {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        let _ = fs::create_dir_all(&dir);
        let store = Arc::new(Self {
            dir,
            loaded: RwLock::new(None),
            last_error: RwLock::new(None),
            on_reload: RwLock::new(None),
            qr_portal: Mutex::new(None),
        });
        let _ = store.reload_from_disk();
        store
    }

    pub fn set_on_reload(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.on_reload.write() = Some(cb);
    }

    pub fn authenticator(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.loaded.read().as_ref().map(|m| m.authenticator.clone())
    }

    pub fn status(&self) -> MfiStatus {
        let dir_s = self.dir.display().to_string();
        if let Some(m) = self.loaded.read().as_ref() {
            MfiStatus {
                ready: true,
                key_type: m.key_type.clone(),
                cert_sha256: m.cert_sha256[..16.min(m.cert_sha256.len())].to_owned(),
                cert_bytes: m.cert_bytes,
                signatures_issued: m.signatures.load(Ordering::Relaxed),
                store_dir: dir_s,
                error: None,
            }
        } else {
            MfiStatus {
                ready: false,
                key_type: "未导入".to_owned(),
                cert_sha256: String::new(),
                cert_bytes: 0,
                signatures_issued: 0,
                store_dir: dir_s,
                error: self.last_error.read().clone(),
            }
        }
    }

    pub fn reload_from_disk(&self) -> Result<MfiStatus, String> {
        // 1. Prefer imported offline identity files when they exist.
        let key_path = self.dir.join(KEY_FILE);
        let cert_path = self.dir.join(CERT_FILE);
        if key_path.exists() && cert_path.exists() {
            let key_bytes = fs::read(&key_path).map_err(|e| format!("读取私钥失败: {e}"))?;
            let cert_bytes = fs::read(&cert_path).map_err(|e| format!("读取证书失败: {e}"))?;
            match load_mfi_bytes(&key_bytes, &cert_bytes) {
                Ok(loaded) => {
                    *self.loaded.write() = Some(Arc::new(loaded));
                    *self.last_error.write() = None;
                    return Ok(self.status());
                }
                Err(e) => {
                    // Files present but invalid: try the car's built-in chip next.
                    eprintln!("MFi: 离线证书加载失败（将尝试车载芯片）: {e}");
                    *self.last_error.write() = Some(format!("离线证书无效，尝试车载芯片: {e}"));
                }
            }
        }
        // 2. Fall back to the vehicle's built-in MFi coprocessor (/dev/i2c-2 @ 0x10).
        match try_hardware_mfi() {
            Ok(loaded) => {
                *self.loaded.write() = Some(Arc::new(loaded));
                *self.last_error.write() = None;
                Ok(self.status())
            }
            Err(e) => {
                *self.loaded.write() = None;
                *self.last_error.write() = Some(format!(
                    "无可用 MFi：离线证书未导入/无效，且车载芯片不可用（{e}）。可导入 {KEY_FILE}+{CERT_FILE}，或检查 /dev/i2c-2。"
                ));
                Err("mfi unavailable".to_owned())
            }
        }
    }

    pub fn import_bytes(&self, key_bytes: &[u8], cert_bytes: &[u8]) -> Result<MfiStatus, String> {
        let loaded = load_mfi_bytes(key_bytes, cert_bytes)?;
        fs::create_dir_all(&self.dir).map_err(|e| format!("创建证书目录失败: {e}"))?;
        write_atomic_secure(&self.dir.join(KEY_FILE), key_bytes, 0o600)
            .map_err(|e| format!("保存 {KEY_FILE} 失败: {e}"))?;
        write_atomic_secure(&self.dir.join(CERT_FILE), cert_bytes, 0o644)
            .map_err(|e| format!("保存 {CERT_FILE} 失败: {e}"))?;

        *self.loaded.write() = Some(Arc::new(loaded));
        *self.last_error.write() = None;

        if let Some(cb) = self.on_reload.read().clone() {
            cb();
        }
        Ok(self.status())
    }

    /// Scans `/media/*` (up to depth 3) for `identity.pk8` + `certificate.p7b` and imports the first valid pair.
    pub fn scan_usb_and_import(&self) -> Result<(String, MfiStatus), String> {
        let roots = ["/media", "/mnt", "/run/media"];
        let mut candidates: Vec<(PathBuf, PathBuf)> = Vec::new();
        for root in roots {
            let p = Path::new(root);
            if p.is_dir() {
                collect_mfi_dirs(p, 0, 3, &mut candidates);
            }
        }
        if candidates.is_empty() {
            return Err("未在 U 盘 (/media/*) 找到 identity.pk8 与 certificate.p7b（请放到 U 盘根目录或 offline-mfi/ 文件夹）".to_owned());
        }
        let mut last_err = String::new();
        for (k, c) in candidates {
            let Ok(kb) = fs::read(&k) else { continue };
            let Ok(cb) = fs::read(&c) else { continue };
            match self.import_bytes(&kb, &cb) {
                Ok(st) => {
                    let src = k.parent().map(|d| d.display().to_string()).unwrap_or_default();
                    return Ok((src, st));
                }
                Err(e) => last_err = format!("{}: {e}", k.display()),
            }
        }
        Err(format!("找到文件但校验未通过: {last_err}"))
    }

    pub fn qr_portal_status(&self) -> QrPortalStatus {
        let mut guard = self.qr_portal.lock();
        if let Some(h) = guard.as_ref() {
            let now = Instant::now();
            if now >= h.expires_at {
                h.abort.abort();
                *guard = None;
                set_qr_firewall(false);
            } else {
                let rem = h.expires_at.saturating_duration_since(now).as_secs();
                let urls = discover_lan_urls(QR_PORTAL_PORT, &h.token);
                return QrPortalStatus {
                    active: true,
                    port: QR_PORTAL_PORT,
                    urls,
                    remaining_secs: rem,
                };
            }
        }
        QrPortalStatus {
            active: false,
            port: QR_PORTAL_PORT,
            urls: Vec::new(),
            remaining_secs: 0,
        }
    }

    pub fn stop_qr_portal(&self) -> QrPortalStatus {
        if let Some(h) = self.qr_portal.lock().take() {
            h.abort.abort();
        }
        set_qr_firewall(false);
        self.qr_portal_status()
    }

    pub async fn start_qr_portal(self: &Arc<Self>) -> Result<QrPortalStatus, String> {
        self.stop_qr_portal();
        let token = uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
        let addr = SocketAddr::from(([0, 0, 0, 0], QR_PORTAL_PORT));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("启动扫码上传端口 :{QR_PORTAL_PORT} 失败: {e}"))?;
        set_qr_firewall(true);

        let state = QrAppState {
            store: self.clone(),
            token: token.clone(),
        };
        let app = Router::new()
            .route("/setup", get(qr_setup_page))
            .route("/upload", post(qr_upload_handler))
            .with_state(state);

        let store_weak = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            let server = axum::serve(listener, app);
            tokio::select! {
                _ = server => {}
                _ = tokio::time::sleep(Duration::from_secs(300)) => {
                    if let Some(s) = store_weak.upgrade() {
                        s.qr_portal.lock().take();
                    }
                }
            }
            set_qr_firewall(false);
        });

        *self.qr_portal.lock() = Some(QrPortalHandle {
            token,
            expires_at: Instant::now() + Duration::from_secs(300),
            abort: handle.abort_handle(),
        });
        Ok(self.qr_portal_status())
    }

    pub fn list_local_fs(raw_path: Option<&str>) -> Result<serde_json::Value, String> {
        let quick_defs: [(&str, &str); 5] = [
            ("U盘 (/media)", "/media"),
            ("挂载盘 (/mnt)", "/mnt"),
            ("持久化区 (/opt/games/usr)", "/opt/games/usr"),
            ("应用数据 (/opt/games/var)", "/opt/games/var"),
            ("临时目录 (/tmp)", "/tmp"),
        ];
        let mut quick_roots = Vec::new();
        let mut default_dir: Option<PathBuf> = None;
        for (label, p) in quick_defs {
            let pb = PathBuf::from(p);
            if pb.is_dir() {
                if default_dir.is_none() {
                    default_dir = Some(pb.clone());
                }
                quick_roots.push(serde_json::json!({ "label": label, "path": p }));
            }
        }
        let target = match raw_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => PathBuf::from(s),
            None => default_dir.unwrap_or_else(|| PathBuf::from("/tmp")),
        };
        let canon = fs::canonicalize(&target).map_err(|e| format!("无法访问目录 {}: {e}", target.display()))?;
        if !is_allowed_local_path(&canon) {
            return Err("安全限制：仅允许浏览 U 盘 (/media, /mnt)、/opt/games、/home 与 /tmp 目录".to_owned());
        }
        if !canon.is_dir() {
            return Err(format!("{} 不是目录", canon.display()));
        }

        let parent_path = canon
            .parent()
            .filter(|p| is_allowed_local_path(p))
            .map(|p| p.display().to_string());

        let auto_key = canon.join(KEY_FILE);
        let auto_cert = canon.join(CERT_FILE);
        let auto_pair = auto_key.is_file() && auto_cert.is_file();

        let mut dirs: Vec<serde_json::Value> = Vec::new();
        let mut files: Vec<serde_json::Value> = Vec::new();
        let rd = fs::read_dir(&canon).map_err(|e| format!("读取目录失败: {e}"))?;
        for entry in rd.flatten() {
            let p = entry.path();
            let Some(name) = p.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push(serde_json::json!({
                    "name": name,
                    "path": p.display().to_string(),
                    "is_dir": true,
                    "size": 0,
                }));
            } else if meta.is_file() {
                let sz = meta.len();
                let lower = name.to_ascii_lowercase();
                let is_cert_ext = lower.ends_with(".pk8")
                    || lower.ends_with(".p7b")
                    || lower.ends_with(".der")
                    || lower.ends_with(".pem")
                    || lower.ends_with(".key")
                    || lower.ends_with(".cer")
                    || lower.ends_with(".crt")
                    || lower.ends_with(".p7c");
                if is_cert_ext || sz <= 65536 {
                    files.push(serde_json::json!({
                        "name": name,
                        "path": p.display().to_string(),
                        "is_dir": false,
                        "size": sz,
                        "is_cert_hint": is_cert_ext,
                    }));
                }
            }
        }
        dirs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        files.sort_by(|a, b| {
            let ah = a["is_cert_hint"].as_bool().unwrap_or(false);
            let bh = b["is_cert_hint"].as_bool().unwrap_or(false);
            bh.cmp(&ah).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
        });
        dirs.truncate(120);
        files.truncate(120);
        dirs.extend(files);

        Ok(serde_json::json!({
            "ok": true,
            "current_path": canon.display().to_string(),
            "parent_path": parent_path,
            "quick_roots": quick_roots,
            "auto_pair": auto_pair,
            "auto_key_path": if auto_pair { Some(auto_key.display().to_string()) } else { None },
            "auto_cert_path": if auto_pair { Some(auto_cert.display().to_string()) } else { None },
            "entries": dirs,
        }))
    }

    pub fn import_from_paths(&self, key_path: &str, cert_path: &str) -> Result<MfiStatus, String> {
        let kp = fs::canonicalize(key_path.trim()).map_err(|e| format!("无法找到私钥文件 {key_path}: {e}"))?;
        let cp = fs::canonicalize(cert_path.trim()).map_err(|e| format!("无法找到证书文件 {cert_path}: {e}"))?;
        if !is_allowed_local_path(&kp) || !is_allowed_local_path(&cp) {
            return Err("安全限制：仅允许从 /media、/mnt、/opt/games、/home 或 /tmp 导入证书".to_owned());
        }
        if !kp.is_file() || !cp.is_file() {
            return Err("所选路径必须是普通文件".to_owned());
        }
        let klen = fs::metadata(&kp).map_err(|e| format!("读取私钥属性失败: {e}"))?.len();
        let clen = fs::metadata(&cp).map_err(|e| format!("读取证书属性失败: {e}"))?.len();
        if klen == 0 || klen > MAX_FILE_BYTES as u64 {
            return Err(format!("私钥文件大小异常 ({klen} bytes)"));
        }
        if clen == 0 || clen > MAX_FILE_BYTES as u64 {
            return Err(format!("证书文件大小异常 ({clen} bytes)"));
        }
        let kb = fs::read(&kp).map_err(|e| format!("读取私钥失败: {e}"))?;
        let cb = fs::read(&cp).map_err(|e| format!("读取证书失败: {e}"))?;
        self.import_bytes(&kb, &cb)
    }
}

fn is_allowed_local_path(p: &Path) -> bool {
    const ROOTS: [&str; 6] = ["/media", "/mnt", "/run/media", "/opt/games", "/tmp", "/home"];
    ROOTS.iter().any(|r| p.starts_with(Path::new(r)))
}

fn set_qr_firewall(open: bool) {
    let port_s = QR_PORTAL_PORT.to_string();
    for _ in 0..4 {
        let ok = std::process::Command::new("iptables")
            .args(["-D", "INPUT", "-p", "tcp", "--dport", &port_s, "-j", "ACCEPT"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            break;
        }
    }
    if open {
        let _ = std::process::Command::new("iptables")
            .args(["-I", "INPUT", "1", "-p", "tcp", "--dport", &port_s, "-j", "ACCEPT"])
            .status();
    }
}

fn collect_mfi_dirs(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
    let k = dir.join(KEY_FILE);
    let c = dir.join(CERT_FILE);
    if k.is_file() && c.is_file() {
        out.push((k, c));
    }
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.starts_with('.') || name == "TeslaCam" || name == "SavedClips" || name == "SentryClips" {
                    continue;
                }
            }
            collect_mfi_dirs(&p, depth + 1, max_depth, out);
        }
    }
}

fn write_atomic_secure(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, data)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn discover_lan_urls(port: u16, token: &str) -> Vec<String> {
    let mut scored: Vec<(u8, String)> = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            let name = iface.name.to_ascii_lowercase();
            // Skip cellular modem & docker/internal bridge interfaces unreachable from phone LAN
            if name.starts_with("rmnet")
                || name.starts_with("wwan")
                || name.starts_with("ccmni")
                || name.starts_with("docker")
                || name.starts_with("veth")
            {
                continue;
            }
            if let IpAddr::V4(v4) = iface.ip() {
                if v4.is_link_local() {
                    continue;
                }
                let oct = v4.octets();
                // Skip Tesla internal APE/Gateway Ethernet subnets (192.168.90.x - 192.168.93.x)
                if oct[0] == 192 && oct[1] == 168 && (90..=93).contains(&oct[2]) {
                    continue;
                }
                let prio: u8 = if name.starts_with("wlan") || name.starts_with("wl") {
                    0
                } else if name.starts_with("zt") || name.starts_with("tailscale") {
                    1
                } else if name.starts_with("eth") || name.starts_with("en") {
                    2
                } else {
                    3
                };
                scored.push((prio, format!("http://{v4}:{port}/setup?t={token}")));
            }
        }
    }
    scored.sort();
    scored.dedup_by(|a, b| a.1 == b.1);
    let mut urls: Vec<String> = scored.into_iter().map(|(_, u)| u).collect();
    if urls.is_empty() {
        urls.push(format!("http://127.0.0.1:{port}/setup?t={token}"));
    }
    urls
}

#[derive(Clone)]
struct QrAppState {
    store: Arc<MfiStore>,
    token: String,
}

#[derive(Deserialize)]
struct TokenQuery {
    t: Option<String>,
}

#[derive(Deserialize)]
pub struct UploadMfiPayload {
    pub identity_b64: String,
    pub certificate_b64: String,
    pub token: Option<String>,
}

async fn qr_setup_page(State(st): State<QrAppState>, Query(q): Query<TokenQuery>) -> impl IntoResponse {
    if q.t.as_deref() != Some(st.token.as_str()) {
        return (StatusCode::FORBIDDEN, Html("<h3>链接已过期或无效，请在车机上重新点击扫码上传。</h3>".to_owned()));
    }
    let tok = &st.token;
    let html = format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>PlaidBox CarPlay · 上传离线 MFi 证书</title>
<style>body{{margin:0;padding:24px;background:#0a0f1c;color:#f1f5f9;font-family:-apple-system,BlinkMacSystemFont,sans-serif}}
.card{{max-width:460px;margin:0 auto;background:#111827;border:1px solid #1f2937;border-radius:18px;padding:22px}}
h2{{margin:0 0 8px;font-size:20px}}p{{color:#94a3b8;font-size:14px;line-height:1.5}}
label{{display:block;margin:16px 0 6px;font-weight:600;font-size:14px}}
input[type=file]{{width:100%;padding:12px;background:#0f172a;border:1px dashed #334155;border-radius:12px;color:#e2e8f0;box-sizing:border-box}}
button{{margin-top:20px;width:100%;padding:14px;border:0;border-radius:12px;background:#10b981;color:#fff;font-size:16px;font-weight:700}}
#msg{{margin-top:14px;font-size:14px;white-space:pre-wrap}}</style></head>
<body><div class="card"><h2>PlaidBox CarPlay 离线 MFi 投送</h2>
<p>直接从手机「文件」选择 <code>identity.pk8</code> 与 <code>certificate.p7b</code>，将通过局域网加密校验后直接存入车机本地持久化目录。</p>
<label>1. 私钥文件 (identity.pk8)</label><input id="f_key" type="file">
<label>2. 证书链文件 (certificate.p7b)</label><input id="f_cert" type="file">
<button id="btn" onclick="go()">上传并验签导入车机</button><div id="msg"></div></div>
<script>
function toB64(f){{return new Promise((res,rej)=>{{const r=new FileReader();r.onload=()=>{{const a=new Uint8Array(r.result);let s='';for(let i=0;i<a.length;i++)s+=String.fromCharCode(a[i]);res(btoa(s));}};r.onerror=rej;r.readAsArrayBuffer(f);}});}}
async function go(){{
  const fk=document.getElementById('f_key').files[0], fc=document.getElementById('f_cert').files[0], msg=document.getElementById('msg');
  if(!fk||!fc){{msg.textContent='请同时选择 identity.pk8 与 certificate.p7b';return;}}
  msg.textContent='正在上传并验签...';
  try{{
    const r=await fetch('/upload',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{token:'{tok}',identity_b64:await toB64(fk),certificate_b64:await toB64(fc)}})}});
    const j=await r.json();
    msg.textContent=j.ok?('✅ 导入成功！类型: '+j.mfi.key_type+'，指纹: '+j.mfi.cert_sha256+'，车机已自动热加载。'):('❌ 失败: '+(j.error||'未知错误'));
  }}catch(e){{msg.textContent='❌ 网络错误: '+e;}}
}}
</script></body></html>"#
    );
    (StatusCode::OK, Html(html))
}

async fn qr_upload_handler(State(st): State<QrAppState>, Json(p): Json<UploadMfiPayload>) -> impl IntoResponse {
    if p.token.as_deref() != Some(st.token.as_str()) {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"ok": false, "error": "令牌无效或已过期"})));
    }
    let kb = match base64::engine::general_purpose::STANDARD.decode(p.identity_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("key base64 解码失败: {e}")}))),
    };
    let cb = match base64::engine::general_purpose::STANDARD.decode(p.certificate_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("cert base64 解码失败: {e}")}))),
    };
    match st.store.import_bytes(&kb, &cb) {
        Ok(mfi) => (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi}))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}
