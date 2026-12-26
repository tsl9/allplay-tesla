// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/TlsDuplexChannel.kt, com/shilapi/xcertplay/transport/LockdownTlsEngineFactory.kt).

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cars_core::DuplexStream;
use parking_lot::Mutex;
use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};

use crate::{LockdownPairRecord, UsbError};

const RECEIVE_CHUNK_BYTES: usize = 16 * 1024;
const PLAINTEXT_READ_BYTES: usize = 16 * 1024;
const TLS_RECORD_HEADER_BYTES: usize = 5;
const PEER_HOST: &str = "Device";
const HANDSHAKE_TIMED_OUT: &str = "TLS handshake timed out";
const CHANNEL_CLOSED: &str = "TLS channel is closed";

/// TLS client over `stream` with the pair record's root certificate and key, accepting the device
/// certificate. Takes ownership of `stream`: it is closed when the handshake fails.
pub fn connect(
    stream: Arc<dyn DuplexStream>,
    pair_record: &LockdownPairRecord,
    handshake_timeout_millis: u64,
) -> Result<Arc<dyn DuplexStream>, UsbError> {
    if handshake_timeout_millis == 0 {
        return Err(UsbError::InvalidArgument(
            "handshakeTimeoutMillis must be positive".into(),
        ));
    }
    let mut tracker = RecordTracker::default();
    let opened = client_connection(pair_record).and_then(|mut conn| {
        perform_handshake(&mut conn, stream.as_ref(), &mut tracker, handshake_timeout_millis)?;
        Ok(conn)
    });
    match opened {
        Ok(conn) => Ok(Arc::new(TlsDuplexChannel {
            underlying: stream,
            conn: Mutex::new(conn),
            state: Mutex::new(ChannelState::default()),
            read_lock: Mutex::new(ReadState {
                tracker,
                pending: Vec::new(),
            }),
            write_lock: Mutex::new(()),
        })),
        Err(error) => {
            stream.close();
            Err(error)
        }
    }
}

fn client_connection(pair_record: &LockdownPairRecord) -> Result<ClientConnection, UsbError> {
    // Lockdown presents the root identity from the pair record for both the session and service
    // TLS channels. HostCertificate is part of pairing, not this TLS identity.
    let certificate = decode_certificate(pair_record.root_certificate_pem())?;
    let private_key = decode_pkcs8_pem(pair_record.root_private_key_pem())?;
    let provider = Arc::new(ring_provider());
    let verifier = UsbLockdownServerCertVerifier {
        schemes: provider.signature_verification_algorithms.supported_schemes(),
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(security_error)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(vec![certificate], private_key)
        .map_err(security_error)?;
    config.enable_sni = false;
    config.resumption = Resumption::disabled();
    let server_name =
        ServerName::try_from(PEER_HOST).map_err(|_| UsbError::Security("Invalid TLS peer name".into()))?;
    ClientConnection::new(Arc::new(config), server_name).map_err(security_error)
}

// The ring provider is deprecated only for lacking post-quantum key exchange, which this USB-local
// channel does not need.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn security_error(error: rustls::Error) -> UsbError {
    UsbError::Security(format!("TLS client setup failed ({error})"))
}

fn decode_pkcs8_pem(pem_bytes: &[u8]) -> Result<PrivateKeyDer<'static>, UsbError> {
    let invalid = || UsbError::Security("Invalid PKCS#8 private key PEM".into());
    let parsed = pem::parse(pem_bytes).map_err(|_| invalid())?;
    if parsed.tag() != "PRIVATE KEY" {
        return Err(invalid());
    }
    Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(parsed.into_contents())))
}

fn decode_certificate(certificate: &[u8]) -> Result<CertificateDer<'static>, UsbError> {
    match pem::parse(certificate) {
        Ok(parsed) if parsed.tag() == "CERTIFICATE" => Ok(CertificateDer::from(parsed.into_contents())),
        Ok(_) => Err(UsbError::Security("Invalid certificate PEM".into())),
        Err(_) => Ok(CertificateDer::from(certificate.to_vec())),
    }
}

fn perform_handshake(
    conn: &mut ClientConnection,
    stream: &dyn DuplexStream,
    tracker: &mut RecordTracker,
    timeout_millis: u64,
) -> Result<(), UsbError> {
    let deadline = Deadline::new(timeout_millis);
    let mut io = StreamIo {
        stream,
        deadline: &deadline,
        tracker,
    };
    while conn.is_handshaking() {
        deadline.require_remaining_millis()?;
        if conn.wants_write() {
            conn.write_tls(&mut io).map_err(handshake_io_error)?;
            continue;
        }
        if conn.read_tls(&mut io).map_err(handshake_io_error)? == 0 {
            return Err(UsbError::Protocol("TLS transport ended during handshake".into()));
        }
        conn.process_new_packets().map_err(handshake_tls_error)?;
    }
    while conn.wants_write() {
        conn.write_tls(&mut io).map_err(handshake_io_error)?;
    }
    deadline.require_remaining_millis()?;
    Ok(())
}

fn handshake_io_error(error: io::Error) -> UsbError {
    if error.kind() == io::ErrorKind::TimedOut {
        UsbError::TimedOut(HANDSHAKE_TIMED_OUT.into())
    } else {
        UsbError::Io(error)
    }
}

fn handshake_tls_error(error: rustls::Error) -> UsbError {
    match error {
        rustls::Error::AlertReceived(rustls::AlertDescription::CloseNotify) => {
            UsbError::Protocol("TLS peer closed during handshake".into())
        }
        other => UsbError::Protocol(format!("TLS handshake failed ({other})")),
    }
}

struct StreamIo<'a> {
    stream: &'a dyn DuplexStream,
    deadline: &'a Deadline,
    tracker: &'a mut RecordTracker,
}

impl Read for StreamIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let timed_out = || io::Error::new(io::ErrorKind::TimedOut, HANDSHAKE_TIMED_OUT);
        let remaining = self.deadline.remaining_millis().ok_or_else(timed_out)?;
        let incoming = self.stream.recv(buf.len(), remaining)?.ok_or_else(timed_out)?;
        let Some(target) = buf.get_mut(..incoming.len()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stream returned more than requested",
            ));
        };
        target.copy_from_slice(&incoming);
        self.tracker.feed(&incoming);
        Ok(incoming.len())
    }
}

impl Write for StreamIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.send(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Accepts any device certificate and skips handshake signature checks. This channel only runs over
/// the USB link to a phone the user already paired, matching DiPlay's trust-all Lockdown engine;
/// verifying a signature from an unauthenticated certificate would add nothing, and device keys are
/// not guaranteed to meet ring's 2048-bit RSA floor.
#[derive(Debug)]
struct UsbLockdownServerCertVerifier {
    schemes: Vec<SignatureScheme>,
}

impl ServerCertVerifier for UsbLockdownServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.clone()
    }
}

#[derive(Clone)]
struct Failure {
    kind: io::ErrorKind,
    message: String,
}

impl Failure {
    fn to_error(&self) -> io::Error {
        io::Error::new(self.kind, self.message.clone())
    }
}

#[derive(Default)]
struct ChannelState {
    closed: bool,
    inbound_ended: bool,
    failure: Option<Failure>,
}

enum Plaintext {
    Data(Vec<u8>),
    Ended,
    Empty,
}

struct TlsDuplexChannel {
    underlying: Arc<dyn DuplexStream>,
    conn: Mutex<ClientConnection>,
    state: Mutex<ChannelState>,
    read_lock: Mutex<ReadState>,
    write_lock: Mutex<()>,
}

impl DuplexStream for TlsDuplexChannel {
    fn send(&self, data: &[u8]) -> io::Result<()> {
        let _write = self.write_lock.lock();
        self.check_writable()?;
        if data.is_empty() {
            return Ok(());
        }
        self.send_locked(data).map_err(|error| self.fail(error))
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> io::Result<Option<Vec<u8>>> {
        if max_bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "maxBytes must be positive"));
        }
        if timeout_millis == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "timeoutMillis must be positive",
            ));
        }
        let mut read = self.read_lock.lock();
        self.receive_locked(&mut read, max_bytes, &Deadline::new(timeout_millis))
            .map_err(|error| self.fail(error))
    }

    fn close(&self) {
        {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
        }
        {
            let _write = self.write_lock.lock();
            let close_notify = {
                let mut conn = self.conn.lock();
                conn.send_close_notify();
                drain_tls(&mut conn)
            };
            if let Ok(bytes) = close_notify {
                let _ = self.send_encrypted(&bytes);
            }
        }
        self.underlying.close();
    }
}

impl TlsDuplexChannel {
    fn send_locked(&self, data: &[u8]) -> io::Result<()> {
        let mut rest = data;
        while !rest.is_empty() {
            let (written, encrypted) = {
                let mut conn = self.conn.lock();
                let written = conn.writer().write(rest)?;
                (written, drain_tls(&mut conn)?)
            };
            self.send_encrypted(&encrypted)?;
            if written == 0 && encrypted.is_empty() {
                return Err(protocol_error("TLS send made no progress"));
            }
            rest = rest.get(written..).unwrap_or_default();
        }
        Ok(())
    }

    fn receive_locked(
        &self,
        read: &mut ReadState,
        max_bytes: usize,
        deadline: &Deadline,
    ) -> io::Result<Option<Vec<u8>>> {
        loop {
            let plaintext = read_plaintext(&mut self.conn.lock(), max_bytes)?;
            match plaintext {
                Plaintext::Data(bytes) => return Ok(Some(bytes)),
                Plaintext::Ended => {
                    self.finish_inbound();
                    return Ok(Some(Vec::new()));
                }
                Plaintext::Empty => {}
            }
            {
                let state = self.state.lock();
                if let Some(failure) = &state.failure {
                    return Err(failure.to_error());
                }
                if state.inbound_ended {
                    return Ok(Some(Vec::new()));
                }
                if state.closed {
                    return Err(closed_error());
                }
            }
            if !read.pending.is_empty() {
                let pending = std::mem::take(&mut read.pending);
                self.process_ciphertext(read, &pending)?;
                continue;
            }
            let Some(remaining) = deadline.remaining_millis() else {
                return Ok(None);
            };
            let incoming = match self.underlying.recv(RECEIVE_CHUNK_BYTES, remaining) {
                Ok(Some(incoming)) => incoming,
                Ok(None) => return Ok(None),
                Err(_) if self.is_closed() => return Err(closed_error()),
                Err(error) => return Err(error),
            };
            if incoming.is_empty() {
                if self.is_closed() {
                    return Err(closed_error());
                }
                if read.tracker.inside_record() {
                    return Err(protocol_error("TLS transport ended inside a record"));
                }
                return Err(protocol_error("TLS transport ended without close_notify"));
            }
            read.tracker.feed(&incoming);
            self.process_ciphertext(read, &incoming)?;
        }
    }

    fn process_ciphertext(&self, read: &mut ReadState, ciphertext: &[u8]) -> io::Result<()> {
        let wants_write = {
            let mut conn = self.conn.lock();
            read.pending = feed_tls(&mut conn, ciphertext)?;
            conn.wants_write()
        };
        if wants_write {
            self.flush_post_handshake()?;
        }
        Ok(())
    }

    fn flush_post_handshake(&self) -> io::Result<()> {
        let _write = self.write_lock.lock();
        if self.is_closed() {
            return Ok(());
        }
        let encrypted = drain_tls(&mut self.conn.lock())?;
        self.send_encrypted(&encrypted)
    }

    fn send_encrypted(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.underlying.send(bytes)
    }

    fn finish_inbound(&self) {
        self.state.lock().inbound_ended = true;
        self.close();
    }

    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn check_writable(&self) -> io::Result<()> {
        let state = self.state.lock();
        if let Some(failure) = &state.failure {
            return Err(failure.to_error());
        }
        if state.closed {
            return Err(closed_error());
        }
        Ok(())
    }

    fn fail(&self, error: io::Error) -> io::Error {
        let (should_close, failure) = {
            let mut state = self.state.lock();
            let failure = state
                .failure
                .get_or_insert_with(|| Failure {
                    kind: error.kind(),
                    message: error.to_string(),
                })
                .clone();
            let should_close = !state.closed;
            state.closed = true;
            (should_close, failure)
        };
        if should_close {
            self.underlying.close();
        }
        failure.to_error()
    }
}

fn read_plaintext(conn: &mut ClientConnection, max_bytes: usize) -> io::Result<Plaintext> {
    let mut out = Vec::new();
    let mut chunk = [0u8; PLAINTEXT_READ_BYTES];
    while out.len() < max_bytes {
        let want = (max_bytes - out.len()).min(chunk.len());
        match conn.reader().read(&mut chunk[..want]) {
            Ok(0) if out.is_empty() => return Ok(Plaintext::Ended),
            Ok(0) => break,
            Ok(count) => out.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) if !out.is_empty() => break,
            Err(error) => return Err(error),
        }
    }
    Ok(if out.is_empty() {
        Plaintext::Empty
    } else {
        Plaintext::Data(out)
    })
}

/// Feeds ciphertext until plaintext is available and returns the part not yet fed, so rustls's
/// bounded plaintext buffer is drained before more records are decrypted.
fn feed_tls(conn: &mut ClientConnection, mut incoming: &[u8]) -> io::Result<Vec<u8>> {
    while !incoming.is_empty() {
        if conn.read_tls(&mut incoming)? == 0 {
            return Ok(Vec::new());
        }
        let io_state = conn
            .process_new_packets()
            .map_err(|error| protocol_error(&format!("TLS channel failed ({error})")))?;
        if io_state.plaintext_bytes_to_read() > 0 {
            return Ok(incoming.to_vec());
        }
    }
    Ok(Vec::new())
}

fn drain_tls(conn: &mut ClientConnection) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    while conn.wants_write() {
        conn.write_tls(&mut out)?;
    }
    Ok(out)
}

fn protocol_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, CHANNEL_CLOSED)
}

struct ReadState {
    tracker: RecordTracker,
    pending: Vec<u8>,
}

#[derive(Default)]
struct RecordTracker {
    header: [u8; TLS_RECORD_HEADER_BYTES],
    header_len: usize,
    body_remaining: usize,
}

impl RecordTracker {
    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.body_remaining > 0 {
                let count = self.body_remaining.min(data.len());
                self.body_remaining -= count;
                data = data.get(count..).unwrap_or_default();
                continue;
            }
            let count = (TLS_RECORD_HEADER_BYTES - self.header_len).min(data.len());
            let (head, rest) = data.split_at(count);
            if let Some(target) = self.header.get_mut(self.header_len..self.header_len + count) {
                target.copy_from_slice(head);
            }
            self.header_len += count;
            data = rest;
            if self.header_len == TLS_RECORD_HEADER_BYTES {
                let [_, _, _, high, low] = self.header;
                self.body_remaining = usize::from(u16::from_be_bytes([high, low]));
                self.header_len = 0;
            }
        }
    }

    fn inside_record(&self) -> bool {
        self.header_len > 0 || self.body_remaining > 0
    }
}

struct Deadline {
    end: Option<Instant>,
}

impl Deadline {
    fn new(timeout_millis: u64) -> Self {
        Self {
            end: Instant::now().checked_add(Duration::from_millis(timeout_millis)),
        }
    }

    fn remaining_millis(&self) -> Option<u64> {
        let Some(end) = self.end else {
            return Some(u64::MAX);
        };
        let remaining = end.saturating_duration_since(Instant::now()).as_nanos();
        if remaining == 0 {
            return None;
        }
        Some(u64::try_from((remaining - 1) / 1_000_000 + 1).unwrap_or(u64::MAX))
    }

    fn require_remaining_millis(&self) -> Result<u64, UsbError> {
        self.remaining_millis()
            .ok_or_else(|| UsbError::TimedOut(HANDSHAKE_TIMED_OUT.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cars_core::testing::duplex_pair;
    use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{DistinguishedName, ServerConfig, ServerConnection, SupportedProtocolVersion};
    use std::sync::OnceLock;
    use std::thread;

    const MEBIBYTE: usize = 1024 * 1024;

    struct Identity {
        key_pkcs8: Vec<u8>,
        certificate: Vec<u8>,
    }

    struct Fixture {
        client: Identity,
        server: Identity,
    }

    fn fixture() -> &'static Fixture {
        static FIXTURE: OnceLock<Fixture> = OnceLock::new();
        FIXTURE.get_or_init(|| Fixture {
            client: identity(),
            server: identity(),
        })
    }

    fn der(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else {
            let bytes = len.to_be_bytes();
            let skip = bytes.iter().take_while(|b| **b == 0).count();
            out.push(0x80 | (bytes.len() - skip) as u8);
            out.extend_from_slice(&bytes[skip..]);
        }
        out.extend_from_slice(content);
        out
    }

    fn seq(parts: &[&[u8]]) -> Vec<u8> {
        der(0x30, &parts.concat())
    }

    fn sha256_with_rsa() -> Vec<u8> {
        let oid = der(0x06, &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]);
        seq(&[&oid, &der(0x05, &[])])
    }

    fn bit_string(bytes: &[u8]) -> Vec<u8> {
        der(0x03, &[&[0u8][..], bytes].concat())
    }

    fn identity() -> Identity {
        let key = rsa::PrivateKey::new(&mut rand::rng(), 2048).unwrap();
        let key_pkcs8 = key.to_pkcs8_der().unwrap().as_bytes().to_vec();
        let spki = key.to_public_key().to_public_key_der().unwrap().as_bytes().to_vec();
        let empty_name = seq(&[]);
        let basic_constraints = seq(&[
            &der(0x06, &[0x55, 0x1d, 0x13]),
            &der(0x01, &[0xff]),
            &der(0x04, &seq(&[&der(0x01, &[0xff])])),
        ]);
        let tbs = seq(&[
            &der(0xa0, &der(0x02, &[2])),
            &der(0x02, &[0]),
            &sha256_with_rsa(),
            &empty_name,
            &seq(&[&der(0x17, b"250101000000Z"), &der(0x17, b"350101000000Z")]),
            &empty_name,
            &spki,
            &der(0xa3, &seq(&[&basic_constraints])),
        ]);
        let signer = ring_provider()
            .key_provider
            .load_private_key(PrivateKeyDer::Pkcs8(key_pkcs8.clone().into()))
            .unwrap()
            .choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256])
            .unwrap();
        let signature = signer.sign(&tbs).unwrap();
        let certificate = seq(&[&tbs, &sha256_with_rsa(), &bit_string(&signature)]);
        Identity { key_pkcs8, certificate }
    }

    fn pair_record(fixture: &Fixture) -> LockdownPairRecord {
        let key_pem = pem::encode(&pem::Pem::new("PRIVATE KEY", fixture.client.key_pkcs8.clone()));
        let cert_pem = pem::encode(&pem::Pem::new("CERTIFICATE", fixture.client.certificate.clone()));
        let unused = b"unused".as_slice();
        LockdownPairRecord::restore(
            "HOST",
            "BUID",
            "aa:bb:cc:dd:ee:ff",
            unused,
            unused,
            unused,
            unused,
            key_pem.as_bytes(),
            cert_pem.as_bytes(),
        )
        .unwrap()
    }

    #[derive(Debug)]
    struct RecordingClientVerifier {
        presented: Mutex<Option<Vec<u8>>>,
        schemes: Vec<SignatureScheme>,
        algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
    }

    impl ClientCertVerifier for RecordingClientVerifier {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            *self.presented.lock() = Some(end_entity.to_vec());
            Ok(ClientCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.schemes.clone()
        }
    }

    struct Server {
        conn: ServerConnection,
        stream: Arc<dyn DuplexStream>,
        verifier: Arc<RecordingClientVerifier>,
        plaintext: Vec<u8>,
        peer_closed: bool,
    }

    impl Server {
        fn new(stream: Arc<dyn DuplexStream>, version: &'static SupportedProtocolVersion) -> Self {
            let fixture = fixture();
            let provider = Arc::new(ring_provider());
            let verifier = Arc::new(RecordingClientVerifier {
                presented: Mutex::new(None),
                schemes: provider.signature_verification_algorithms.supported_schemes(),
                algorithms: provider.signature_verification_algorithms,
            });
            let config = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[version])
                .unwrap()
                .with_client_cert_verifier(verifier.clone())
                .with_single_cert(
                    vec![CertificateDer::from(fixture.server.certificate.clone())],
                    PrivateKeyDer::Pkcs8(fixture.server.key_pkcs8.clone().into()),
                )
                .unwrap();
            Self {
                conn: ServerConnection::new(Arc::new(config)).unwrap(),
                stream,
                verifier,
                plaintext: Vec::new(),
                peer_closed: false,
            }
        }

        fn flush(&mut self) {
            let mut out = Vec::new();
            while self.conn.wants_write() {
                self.conn.write_tls(&mut out).unwrap();
            }
            if !out.is_empty() {
                self.stream.send(&out).unwrap();
            }
        }

        fn pump(&mut self, timeout_millis: u64) -> bool {
            match self.stream.recv(RECEIVE_CHUNK_BYTES, timeout_millis).unwrap() {
                None => true,
                Some(bytes) if bytes.is_empty() => false,
                Some(bytes) => {
                    let mut slice = bytes.as_slice();
                    while !slice.is_empty() {
                        if self.conn.read_tls(&mut slice).unwrap() == 0 {
                            break;
                        }
                        self.conn.process_new_packets().unwrap();
                        self.drain_plaintext();
                    }
                    self.flush();
                    true
                }
            }
        }

        fn handshake(&mut self) {
            while self.conn.is_handshaking() {
                self.flush();
                assert!(self.pump(5_000), "client ended the stream during the handshake");
            }
            self.flush();
        }

        fn drain_plaintext(&mut self) {
            let mut buf = [0u8; 4096];
            loop {
                match self.conn.reader().read(&mut buf) {
                    Ok(0) => {
                        self.peer_closed = true;
                        return;
                    }
                    Ok(count) => self.plaintext.extend_from_slice(&buf[..count]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                    Err(error) => panic!("server read failed: {error}"),
                }
            }
        }

        fn read_available(&mut self, out: &mut Vec<u8>) -> bool {
            out.append(&mut self.plaintext);
            !self.peer_closed
        }

        fn send(&mut self, data: &[u8]) {
            self.conn.writer().write_all(data).unwrap();
            self.flush();
        }
    }

    fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect()
    }

    fn connected(version: &'static SupportedProtocolVersion) -> (Arc<dyn DuplexStream>, Server) {
        let (client_end, server_end) = duplex_pair();
        let server = thread::spawn(move || {
            let mut server = Server::new(server_end, version);
            server.handshake();
            server
        });
        let client = connect(client_end, &pair_record(fixture()), 5_000).unwrap();
        (client, server.join().unwrap())
    }

    fn transfers_a_mebibyte_each_way(version: &'static SupportedProtocolVersion) {
        let (client, server) = connected(version);
        let upload = pattern(MEBIBYTE, 1);
        let download = pattern(MEBIBYTE, 2);

        let presented = server.verifier.presented.lock().clone().unwrap();
        assert_eq!(presented, fixture().client.certificate);
        let (_, parsed) = x509_parser::parse_x509_certificate(&presented).unwrap();
        assert!(parsed.subject().iter().next().is_none());
        assert!(parsed.issuer().iter().next().is_none());
        let rsa_key = match parsed.public_key().parsed().unwrap() {
            x509_parser::public_key::PublicKey::RSA(key) => key,
            _ => panic!("expected an RSA key"),
        };
        assert_eq!(rsa_key.key_size(), 2048);

        let server_download = download.clone();
        let server_thread = thread::spawn(move || {
            let mut server = server;
            let mut received = Vec::new();
            let mut sent = 0;
            while received.len() < MEBIBYTE || sent < server_download.len() {
                if sent < server_download.len() {
                    let end = (sent + 50_000).min(server_download.len());
                    server.send(&server_download[sent..end]);
                    sent = end;
                }
                assert!(server.pump(10));
                assert!(server.read_available(&mut received));
            }
            (server, received)
        });

        let sender = Arc::clone(&client);
        let sent_upload = upload.clone();
        let send_thread = thread::spawn(move || {
            for chunk in sent_upload.chunks(70_001) {
                sender.send(chunk).unwrap();
            }
        });
        let receiver = Arc::clone(&client);
        let recv_thread = thread::spawn(move || {
            let mut received = Vec::new();
            while received.len() < MEBIBYTE {
                let bytes = receiver.recv(32 * 1024, 5_000).unwrap().unwrap();
                assert!(!bytes.is_empty());
                received.extend_from_slice(&bytes);
            }
            received
        });

        send_thread.join().unwrap();
        assert_eq!(recv_thread.join().unwrap(), download);
        let (_server, received) = server_thread.join().unwrap();
        assert_eq!(received, upload);
    }

    #[test]
    fn transfers_a_mebibyte_each_way_over_tls13() {
        transfers_a_mebibyte_each_way(&rustls::version::TLS13);
    }

    #[test]
    fn transfers_a_mebibyte_each_way_over_tls12() {
        transfers_a_mebibyte_each_way(&rustls::version::TLS12);
    }

    #[test]
    fn recv_times_out_with_none_and_keeps_working() {
        let (client, mut server) = connected(&rustls::version::TLS13);
        let started = Instant::now();
        assert_eq!(client.recv(16, 50).unwrap(), None);
        assert!(started.elapsed() >= Duration::from_millis(45));
        server.send(b"after timeout");
        assert_eq!(client.recv(64, 1_000).unwrap(), Some(b"after timeout".to_vec()));
    }

    #[test]
    fn buffered_plaintext_is_returned_before_blocking() {
        let (client, mut server) = connected(&rustls::version::TLS13);
        let data = pattern(100, 3);
        server.send(&data);
        assert_eq!(client.recv(10, 1_000).unwrap(), Some(data[..10].to_vec()));
        let started = Instant::now();
        assert_eq!(client.recv(1_000, 5_000).unwrap(), Some(data[10..].to_vec()));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn partial_records_are_reassembled() {
        let (client, mut server) = connected(&rustls::version::TLS12);
        server.conn.writer().write_all(b"split record").unwrap();
        let mut encrypted = Vec::new();
        while server.conn.wants_write() {
            server.conn.write_tls(&mut encrypted).unwrap();
        }
        let reader = Arc::clone(&client);
        let pending = thread::spawn(move || reader.recv(64, 5_000));
        for byte in &encrypted {
            server.stream.send(&[*byte]).unwrap();
            thread::sleep(Duration::from_micros(200));
        }
        assert_eq!(pending.join().unwrap().unwrap(), Some(b"split record".to_vec()));
    }

    #[test]
    fn client_close_sends_close_notify_once_and_closes_the_stream() {
        let (client, mut server) = connected(&rustls::version::TLS13);
        client.send(b"bye").unwrap();
        client.close();
        client.close();
        let mut received = Vec::new();
        let mut open = true;
        while open {
            assert!(server.pump(1_000));
            open = server.read_available(&mut received);
        }
        assert_eq!(received, b"bye");
        assert_eq!(server.stream.recv(64, 1_000).unwrap(), Some(Vec::new()));
        assert_eq!(client.send(b"x").unwrap_err().kind(), io::ErrorKind::NotConnected);
        assert!(client.recv(16, 100).is_err());
    }

    #[test]
    fn peer_close_notify_returns_buffered_data_then_end_of_stream() {
        let (client, mut server) = connected(&rustls::version::TLS13);
        server.send(b"last words");
        server.conn.send_close_notify();
        server.flush();
        assert_eq!(client.recv(64, 1_000).unwrap(), Some(b"last words".to_vec()));
        assert_eq!(client.recv(64, 1_000).unwrap(), Some(Vec::new()));
        assert_eq!(client.recv(64, 1_000).unwrap(), Some(Vec::new()));
        assert!(client.send(b"x").is_err());
        assert!(server.pump(1_000));
        assert!(!server.read_available(&mut Vec::new()));
        assert_eq!(server.stream.recv(64, 1_000).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn transport_end_without_close_notify_is_an_error() {
        let (client, server) = connected(&rustls::version::TLS13);
        server.stream.close();
        let error = client.recv(64, 1_000).unwrap_err();
        assert!(error.to_string().contains("without close_notify"), "{error}");
        assert_eq!(client.recv(64, 1_000).unwrap_err().to_string(), error.to_string());
        assert_eq!(client.send(b"x").unwrap_err().to_string(), error.to_string());
    }

    #[test]
    fn transport_end_inside_a_record_is_an_error() {
        let (client, mut server) = connected(&rustls::version::TLS13);
        server.conn.writer().write_all(b"truncated").unwrap();
        let mut encrypted = Vec::new();
        server.conn.write_tls(&mut encrypted).unwrap();
        server.stream.send(&encrypted[..encrypted.len() / 2]).unwrap();
        server.stream.close();
        let error = client.recv(64, 1_000).unwrap_err();
        assert!(error.to_string().contains("inside a record"), "{error}");
    }

    #[test]
    fn close_unblocks_a_pending_recv() {
        let (client, _server) = connected(&rustls::version::TLS13);
        let reader = Arc::clone(&client);
        let pending = thread::spawn(move || reader.recv(16, u64::MAX));
        thread::sleep(Duration::from_millis(50));
        client.close();
        assert!(pending.join().unwrap().is_err());
    }

    #[test]
    fn handshake_timeout_is_an_error_and_closes_the_stream() {
        let (client_end, server_end) = duplex_pair();
        let started = Instant::now();
        let error = connect(client_end, &pair_record(fixture()), 200).err().unwrap();
        assert!(matches!(error, UsbError::TimedOut(_)), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
        let client_hello = server_end.recv(64 * 1024, 1_000).unwrap().unwrap();
        assert_eq!(client_hello.first(), Some(&0x16));
        assert_eq!(server_end.recv(64, 1_000).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn peer_closing_mid_handshake_is_an_error() {
        let (client_end, server_end) = duplex_pair();
        let peer = thread::spawn(move || {
            let client_hello = server_end.recv(64 * 1024, 5_000).unwrap().unwrap();
            assert!(!client_hello.is_empty());
            server_end.close();
        });
        let started = Instant::now();
        let error = connect(client_end, &pair_record(fixture()), 5_000).err().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(matches!(error, UsbError::Protocol(_)), "{error:?}");
        peer.join().unwrap();
    }

    #[test]
    fn peer_closing_after_its_first_flight_is_an_error() {
        let (client_end, server_end) = duplex_pair();
        let peer = thread::spawn(move || {
            let mut server = Server::new(server_end, &rustls::version::TLS12);
            assert!(server.pump(5_000));
            let client_flight = server.stream.recv(64 * 1024, 5_000).unwrap().unwrap();
            assert!(!client_flight.is_empty());
            thread::sleep(Duration::from_millis(100));
            server.stream.close();
        });
        let error = connect(client_end, &pair_record(fixture()), 5_000).err().unwrap();
        assert!(
            matches!(&error, UsbError::Protocol(message) if message.contains("during handshake")),
            "{error:?}"
        );
        peer.join().unwrap();
    }

    #[test]
    fn rejects_bad_arguments_and_key_material() {
        let (client_end, _server_end) = duplex_pair();
        let record = pair_record(fixture());
        assert!(matches!(
            connect(Arc::clone(&client_end), &record, 0),
            Err(UsbError::InvalidArgument(_))
        ));
        let bad = LockdownPairRecord::restore(
            "HOST",
            "BUID",
            "aa:bb:cc:dd:ee:ff",
            b"x",
            b"x",
            b"x",
            b"x",
            b"-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n",
            record.root_certificate_pem(),
        )
        .unwrap();
        assert!(matches!(connect(client_end, &bad, 1_000), Err(UsbError::Security(_))));

        let (client, _server) = connected(&rustls::version::TLS13);
        assert_eq!(client.recv(0, 100).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(client.recv(16, 0).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        client.send(&[]).unwrap();
    }

    #[test]
    fn record_tracker_follows_boundaries() {
        let mut tracker = RecordTracker::default();
        assert!(!tracker.inside_record());
        tracker.feed(&[0x17, 0x03]);
        assert!(tracker.inside_record());
        tracker.feed(&[0x03, 0x00, 0x02, 0xaa]);
        assert!(tracker.inside_record());
        tracker.feed(&[0xbb, 0x17, 0x03, 0x03, 0x00, 0x00]);
        assert!(!tracker.inside_record());
    }
}
