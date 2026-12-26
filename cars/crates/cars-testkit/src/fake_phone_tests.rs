// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

#![allow(clippy::unwrap_used)]

use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Condvar, Mutex};
use std::thread;

use cars_airplay::PairingStore;
use cars_airplay::VideoCodec;
use cars_airplay::audio_stream::{AudioStream, AudioStreamListener};
use cars_airplay::control_cipher::ControlCipher;
use cars_airplay::iap_tunnel::{IapTunnel, Listener};
use cars_airplay::pairing::pair_setup::PairSetup;
use cars_airplay::pairing::pair_verify::PairVerify;
use cars_airplay::rtsp::{Request, Response, RtspMessage};
use cars_airplay::screen_stream::ScreenCodec;
use cars_core::net::{OsNetStack, UdpSock};
use cars_core::testing::duplex_pair;
use cars_core::{DuplexStream, no_diag};
use cars_crypto::{FixedRandom, aes_ctr128, sha1, x25519_generate, x25519_shared};

use super::*;

const WAIT: Duration = Duration::from_secs(5);
const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const SHORT_DEADLINE: Duration = Duration::from_millis(150);

#[test]
fn pairs_in_memory_and_switches_to_encrypted_rtsp() {
    let (controller, receiver) = duplex_pair();
    let receiver_rng = fixed(17);
    let accessory = AirPlayIdentity::generate(receiver_rng.as_ref());
    let pairings = Arc::new(PairingStore::new(None));
    let controller_rng = fixed(93);
    let identity = AirPlayIdentity::generate(controller_rng.as_ref());
    let mut phone = FakePhone::from_connection(
        Arc::new(OsNetStack),
        Box::new(MemoryTcp(controller)),
        identity.clone(),
        controller_rng,
    )
    .unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let conn = MemoryTcp(receiver.clone());
            let mut setup = PairSetup::new(accessory.clone(), pairings.clone(), receiver_rng.clone());
            let mut verify = PairVerify::new(accessory.clone(), pairings.clone(), receiver_rng.clone());
            let mut cipher = None;
            for path in [
                "/info",
                "/pair-setup",
                "/pair-setup",
                "/pair-setup",
                "/pair-verify",
                "/pair-verify",
                "/auth-setup",
                "/",
                "/",
                "/feedback",
                "/command",
                "/",
            ] {
                let request = receive_request(&conn, cipher.as_mut());
                assert_eq!(request.path, path);
                let body = match path {
                    "/info" => bplist::encode(&Value::Dict(Dict::from_iter([(
                        "model".into(),
                        "test receiver".into(),
                    )])))
                    .unwrap(),
                    "/pair-setup" => setup.handle(&request.body),
                    "/pair-verify" => verify.handle(&request.body),
                    "/auth-setup" => auth_setup_fixture(&request.body),
                    "/" if request.method == "SETUP" => session_setup_fixture(&request.body),
                    "/" if request.method == "RECORD" => Vec::new(),
                    "/command" => {
                        let body = decode_dict(request.body.clone()).unwrap();
                        assert_eq!(body["type"].as_str(), Some("duckAudio"));
                        Vec::new()
                    }
                    "/" => {
                        assert_eq!(request.method, "TEARDOWN");
                        Vec::new()
                    }
                    _ => Vec::new(),
                };
                let clear = RtspMessage::build_response(
                    &request,
                    &Response {
                        body,
                        ..Response::default()
                    },
                );
                let wire = match &mut cipher {
                    Some(cipher) => cipher.encrypt(&clear),
                    None => clear,
                };
                // Force both plaintext and encrypted response headers to straddle reads.
                for part in wire.chunks(9) {
                    receiver.send(part).unwrap();
                }
                if cipher.is_none()
                    && let Some(keys) = verify.control_keys()
                {
                    cipher = Some(ControlCipher::new(keys.read_key.clone(), keys.write_key.clone()));
                }
            }
            assert!(setup.complete());
            assert_eq!(verify.verified_controller_id(), Some(identity.pairing_id.as_str()));
        });

        assert_eq!(phone.info().unwrap()["model"].as_str(), Some("test receiver"));
        let saved = phone.pair_setup().unwrap();
        assert_eq!(saved.identifier, accessory.pairing_id);
        assert_eq!(saved.public_key, accessory.public_key);
        assert_eq!(pairings.get(&identity.pairing_id).unwrap(), identity.public_key);
        phone.pair_verify(&saved).unwrap();
        let auth = phone.auth_setup().unwrap();
        assert_eq!(auth.certificate, b"synthetic leaf");
        assert_eq!(auth.signature, b"synthetic signature");
        assert_eq!(auth.intermediate_certificate.as_deref(), Some(b"fixture".as_slice()));
        assert_eq!(
            phone.setup_session(true, &["fixtureFeature"]).unwrap(),
            SessionSetup {
                timing_port: 7002,
                event_port: 7003,
                keep_alive_port: Some(7004),
                enabled_features: vec!["fixtureFeature".into()],
            },
        );
        phone.record().unwrap();
        assert_eq!(phone.feedback().unwrap(), None);
        assert_eq!(phone.command("duckAudio", Dict::new()).unwrap(), None);
        phone.teardown().unwrap();
        server.join().unwrap();
    });
}

#[test]
fn screen_records_open_with_receiver_codec() {
    let key = [0x35; 32];
    let avcc = [1, 66, 0, 30, 0xff, 0xe1, 0, 2, 0x67, 0x42, 1, 0, 2, 0x68, 0];
    let config = build_screen_config(&avcc).unwrap();
    assert_eq!(config[4], 1);
    assert_eq!(
        u32::from_le_bytes(config[..4].try_into().unwrap()) as usize,
        config.len() - 128
    );
    assert_eq!(
        ScreenCodec::detect_config(&config[128..]),
        (VideoCodec::H264, avcc.to_vec())
    );
    let annex_b = [0, 0, 0, 1, 0x65, 0x12, 0, 0, 0, 1, 0x41, 0x34];
    let length_prefixed = [0, 0, 0, 2, 0x65, 0x12, 0, 0, 0, 2, 0x41, 0x34];
    for (number, payload) in [&annex_b, &length_prefixed].into_iter().enumerate() {
        let counter = number as u64;
        let timestamp = (7 << 32) | 0x8000_0000;
        let wire = build_screen_frame(&key, counter, timestamp, payload).unwrap();
        let (header, sealed) = wire.split_at(128);
        assert_eq!(header[4], 0);
        assert_eq!(ScreenCodec::sender_nanos(header), 7_500_000_000);
        assert_eq!(
            u32::from_le_bytes(header[..4].try_into().unwrap()) as usize,
            sealed.len()
        );
        let mut frame = ScreenCodec::decrypt_frame(&key, counter, header, sealed).unwrap();
        assert_eq!(&frame, payload);
        ScreenCodec::length_prefixed_to_annex_b(&mut frame);
        assert_eq!(frame, annex_b);
        assert!(ScreenCodec::decrypt_frame(&key, counter + 1, header, sealed).is_err());
    }
}

#[test]
fn audio_packets_open_on_real_receiver_data_port() {
    struct RtpListener(Sender<(Vec<u8>, u32)>);
    impl AudioStreamListener for RtpListener {
        fn on_rtp(&self, rtp: &[u8], sample: u32) {
            self.0.send((rtp.to_vec(), sample)).unwrap();
        }
    }

    let net = Arc::new(OsNetStack);
    let key = vec![0x61; 32];
    let receiver = AudioStream::new(net.clone(), key.clone(), 101, no_diag());
    let (send, recv) = mpsc::channel();
    let (port, _) = receiver.listen(Arc::new(RtpListener(send))).unwrap();
    let mut phone = AudioSender::new(
        net.udp_bind(SocketAddr::new(LOOPBACK, 0)).unwrap(),
        SocketAddr::new(LOOPBACK, port),
        key,
        101,
    );
    phone.send_packet(&[1, 2, 3, 4], 160).unwrap();
    phone.send_packet(&[5, 6], 160).unwrap();
    for (sequence, sample, payload) in [(0u16, 0u32, &[1, 2, 3, 4][..]), (1, 160, &[5, 6][..])] {
        let (rtp, opened_sample) = recv.recv_timeout(WAIT).unwrap();
        assert_eq!(opened_sample, sample);
        assert_eq!(&rtp[..2], &[0x80, 101]);
        assert_eq!(&rtp[2..4], &sequence.to_be_bytes());
        assert_eq!(&rtp[4..8], &sample.to_be_bytes());
        assert_eq!(&rtp[12..], payload);
    }
    receiver.close();
}

#[test]
fn iap_receiver_opens_comm_across_encrypted_frames() {
    struct IapListener(Sender<Vec<u8>>);
    impl Listener for IapListener {
        fn on_iap(&self, bytes: Vec<u8>) {
            self.0.send(bytes).unwrap();
        }
    }

    let net = Arc::new(OsNetStack);
    let key = vec![0x85; 32];
    let receiver = IapTunnel::new(key.clone(), LOOPBACK, net.clone());
    let (send, recv) = mpsc::channel();
    let port = receiver.listen(Arc::new(IapListener(send))).unwrap();
    let conn = net
        .tcp_connect(None, SocketAddr::new(LOOPBACK, port), REQUEST_TIMEOUT_MILLIS)
        .unwrap();
    let mut phone = IapSender::new(conn, key);
    for payload in [vec![3; 17_000], vec![7; 12]] {
        phone.send_comm(&payload).unwrap();
        assert_eq!(recv.recv_timeout(WAIT).unwrap(), payload);
    }
    receiver.close();
}

#[test]
fn event_commands_are_acknowledged_and_queued_in_order() {
    let (controller, receiver) = duplex_pair();
    let net = Arc::new(OsNetStack);
    let mut phone = FakePhone::from_connection(
        net.clone(),
        Box::new(MemoryTcp(controller)),
        AirPlayIdentity::generate(fixed(50).as_ref()),
        fixed(51),
    )
    .unwrap();
    let listener = net.tcp_listen(SocketAddr::new(LOOPBACK, 0)).unwrap();
    let shared = [0x62; 32];
    phone.shared = Some(shared);
    phone.connect_events(listener.local_addr().unwrap().port()).unwrap();
    let events = listener.accept(REQUEST_TIMEOUT_MILLIS).unwrap().unwrap();
    events.set_read_timeout_millis(Some(REQUEST_TIMEOUT_MILLIS)).unwrap();
    let write = hkdf_sha512(&shared, b"Events-Salt", b"Events-Write-Encryption-Key", 32);
    let read = hkdf_sha512(&shared, b"Events-Salt", b"Events-Read-Encryption-Key", 32);
    let mut cipher = ControlCipher::new(read, write);
    for (sequence, command_type) in ["hidSendReport", "iAPSendMessage", "forceKeyFrame"]
        .into_iter()
        .enumerate()
    {
        let params = Dict::from_iter([("data".into(), Value::Data(vec![1, 2]))]);
        let body = Value::Dict(Dict::from_iter([
            ("type".into(), command_type.into()),
            ("params".into(), Value::Dict(params)),
        ]));
        let body = bplist::encode(&body).unwrap();
        let wire = format!(
            "POST /command HTTP/1.1\r\nCSeq: {sequence}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        events
            .write_all(&cipher.encrypt(&[wire.as_bytes(), &body].concat()))
            .unwrap();
        let reply = receive_request(events.as_ref(), Some(&mut cipher));
        assert_eq!(reply.method, "HTTP/1.1");
        assert_eq!(reply.path, "200");
        assert_eq!(reply.headers.get("cseq"), Some(sequence.to_string().as_str()));
    }
    for name in ["hidSendReport", "iAPSendMessage", "forceKeyFrame"] {
        let event = phone.recv_event(WAIT).unwrap().unwrap();
        assert_eq!(event.command_type, name);
        if name == "iAPSendMessage" {
            assert_eq!(event.iap_message(), Some(&[1, 2][..]));
        }
    }
    assert!(phone.recv_event(Duration::ZERO).unwrap().is_none());
    receiver.close();
    events.shutdown();
}

#[test]
fn phone_timing_answers_receiver_requests() {
    let (controller, _receiver) = duplex_pair();
    let net = Arc::new(OsNetStack);
    let mut phone = FakePhone::from_connection(
        net.clone(),
        Box::new(MemoryTcp(controller)),
        AirPlayIdentity::generate(fixed(14).as_ref()),
        fixed(15),
    )
    .unwrap();
    let port = phone.start_timing().unwrap();
    assert_eq!(phone.start_timing().unwrap(), port);
    let receiver = NtpClock::new(net);
    receiver.listen().unwrap();
    receiver.start(LOOPBACK, port).unwrap();
    assert!(receiver.await_synced(REQUEST_TIMEOUT_MILLIS));
}

#[test]
fn rtsp_deadline_bounds_a_write_the_peer_never_reads() {
    let stalled = StalledTcp::default();
    let mut phone = FakePhone::from_connection(
        Arc::new(OsNetStack),
        Box::new(stalled.clone()),
        AirPlayIdentity::generate(fixed(21).as_ref()),
        fixed(22),
    )
    .unwrap();
    let started = Instant::now();
    let result = phone
        .control
        .request("GET", "/info", &HeaderMap::new(), &[], started + SHORT_DEADLINE);
    assert!(matches!(result, Err(AirPlayError::TimedOut(_))), "{result:?}");
    assert!(started.elapsed() < WAIT);
    assert_eq!(stalled.writes(), 1);
    assert!(stalled.is_shut());
}

#[test]
fn rtsp_deadline_bounds_a_reply_the_peer_never_sends() {
    let (controller, receiver) = duplex_pair();
    let mut phone = FakePhone::from_connection(
        Arc::new(OsNetStack),
        Box::new(MemoryTcp(controller)),
        AirPlayIdentity::generate(fixed(23).as_ref()),
        fixed(24),
    )
    .unwrap();
    let started = Instant::now();
    let result = phone
        .control
        .request("GET", "/info", &HeaderMap::new(), &[], started + SHORT_DEADLINE);
    assert!(matches!(result, Err(AirPlayError::TimedOut(_))), "{result:?}");
    assert!(started.elapsed() < WAIT);
    let request = receive_request(&MemoryTcp(receiver.clone()), None);
    assert_eq!(request.path, "/info");
    assert!(receiver.send(b"late").is_err());
}

#[test]
fn media_write_deadline_bounds_a_stalled_reader() {
    let stalled = StalledTcp::default();
    let started = Instant::now();
    let result = media::write_record_until(&stalled, &[0; 64], started + SHORT_DEADLINE);
    assert!(matches!(result, Err(AirPlayError::TimedOut(_))), "{result:?}");
    assert!(started.elapsed() < WAIT);
    assert!(stalled.is_shut());
}

#[test]
fn empty_stream_teardown_sends_nothing() {
    let (controller, receiver) = duplex_pair();
    let mut phone = FakePhone::from_connection(
        Arc::new(OsNetStack),
        Box::new(MemoryTcp(controller)),
        AirPlayIdentity::generate(fixed(25).as_ref()),
        fixed(26),
    )
    .unwrap();
    phone.teardown_streams(&[]).unwrap();
    assert_eq!(receiver.recv(64, 0).unwrap(), None);
    phone.control.ensure_open().unwrap();
}

#[test]
fn failed_audio_send_consumes_only_its_nonce() {
    let socket = FlakyUdp::default();
    let destination = SocketAddr::new(LOOPBACK, 7010);
    let mut phone = AudioSender::new(Box::new(socket.clone()), destination, vec![0x44; 32], 100);
    phone.send_packet(&[1], 160).unwrap();
    socket.fail_next.store(true, Ordering::Release);
    assert!(phone.send_packet(&[2], 160).is_err());
    phone.send_packet(&[3], 160).unwrap();
    let sent = socket.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    for (packet, sequence, timestamp, nonce) in [(&sent[0], 0u16, 0u32, 0u64), (&sent[1], 1, 160, 2)] {
        assert_eq!(&packet[2..4], &sequence.to_be_bytes());
        assert_eq!(&packet[4..8], &timestamp.to_be_bytes());
        assert_eq!(&packet[packet.len() - 8..], &nonce.to_le_bytes());
    }
}

fn fixed(byte: u8) -> Arc<FixedRandom> {
    Arc::new(FixedRandom::new(vec![byte; 512]))
}

fn auth_setup_fixture(request: &[u8]) -> Vec<u8> {
    let [1, public @ ..] = request else {
        panic!("invalid auth-setup request")
    };
    let pair = x25519_generate(fixed(49).as_ref());
    let shared = x25519_shared(&pair.private_key, public.try_into().unwrap());
    let key: [u8; 16] = sha1(&[b"AES-KEY", &shared])[..16].try_into().unwrap();
    let iv: [u8; 16] = sha1(&[b"AES-IV", &shared])[..16].try_into().unwrap();
    let signature = aes_ctr128(&key, &iv, b"synthetic signature");
    let mut response = pair.public_key.to_vec();
    for field in [b"synthetic leaf".as_slice(), &signature, b"\xe1\x44baIC\x77fixture"] {
        response.extend_from_slice(&(field.len() as u32).to_be_bytes());
        response.extend_from_slice(field);
    }
    response
}

fn session_setup_fixture(body: &[u8]) -> Vec<u8> {
    let request = decode_dict(body.to_vec()).unwrap();
    assert!(request["timingPort"].as_u64().unwrap() > 0);
    assert_eq!(request["keepAliveLowPower"].as_bool(), Some(true));
    assert_eq!(request["features"].as_array().unwrap(), [Value::from("fixtureFeature")]);
    let reply = Value::Dict(Dict::from_iter([
        ("timingPort".into(), Value::UInt(7002)),
        ("eventPort".into(), Value::UInt(7003)),
        ("keepAlivePort".into(), Value::UInt(7004)),
        ("enabledFeatures".into(), request["features"].clone()),
    ]));
    bplist::encode(&reply).unwrap()
}

fn receive_request(conn: &dyn TcpConn, mut cipher: Option<&mut ControlCipher>) -> Request {
    let mut encrypted = Vec::new();
    let mut plaintext = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(REQUEST_TIMEOUT_MILLIS);
    let mut buffer = [0; 137];
    loop {
        assert!(std::time::Instant::now() < deadline, "receiver timed out");
        let size = match conn.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => continue,
            result => result.unwrap(),
        };
        let bytes = &buffer[..size];
        assert!(!bytes.is_empty());
        if let Some(cipher) = cipher.as_deref_mut() {
            encrypted.extend_from_slice(bytes);
            let decrypted = cipher.decrypt(&encrypted).unwrap();
            plaintext.extend_from_slice(&decrypted.data);
            encrypted = decrypted.rest;
        } else {
            plaintext.extend_from_slice(bytes);
        }
        let parsed = RtspMessage::parse_messages(&plaintext).unwrap();
        if let Some(message) = parsed.messages.into_iter().next() {
            assert!(parsed.rest.is_empty());
            assert!(encrypted.is_empty());
            return message;
        }
    }
}

struct MemoryTcp(Arc<dyn DuplexStream>);

impl TcpConn for MemoryTcp {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(LOOPBACK, 7000))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(LOOPBACK, 7001))
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.0.recv(buf.len().min(11), 100)?.ok_or(io::ErrorKind::TimedOut)?;
        buf[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        self.0.send(data)
    }

    fn set_read_timeout_millis(&self, _: Option<u64>) -> io::Result<()> {
        Ok(())
    }

    fn set_nodelay(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    fn set_keepalive(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    fn set_linger_zero(&self) -> io::Result<()> {
        Ok(())
    }

    fn shutdown(&self) {
        self.0.close();
    }
}

#[derive(Clone, Default)]
struct StalledTcp(Arc<StalledState>);

#[derive(Default)]
struct StalledState {
    shut: Mutex<bool>,
    changed: Condvar,
    writes: AtomicUsize,
}

impl StalledTcp {
    fn is_shut(&self) -> bool {
        *self.0.shut.lock().unwrap()
    }

    fn writes(&self) -> usize {
        self.0.writes.load(Ordering::Acquire)
    }
}

impl TcpConn for StalledTcp {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(LOOPBACK, 7000))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(LOOPBACK, 7001))
    }

    fn read(&self, _: &mut [u8]) -> io::Result<usize> {
        let shut = self.0.shut.lock().unwrap();
        let (shut, _) = self
            .0
            .changed
            .wait_timeout_while(shut, Duration::from_millis(100), |shut| !*shut)
            .unwrap();
        if *shut {
            Ok(0)
        } else {
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    fn write_all(&self, _: &[u8]) -> io::Result<()> {
        self.0.writes.fetch_add(1, Ordering::AcqRel);
        let shut = self.0.shut.lock().unwrap();
        drop(self.0.changed.wait_while(shut, |shut| !*shut).unwrap());
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn set_read_timeout_millis(&self, _: Option<u64>) -> io::Result<()> {
        Ok(())
    }

    fn set_nodelay(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    fn set_keepalive(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    fn set_linger_zero(&self) -> io::Result<()> {
        Ok(())
    }

    fn shutdown(&self) {
        *self.0.shut.lock().unwrap() = true;
        self.0.changed.notify_all();
    }
}

#[derive(Clone, Default)]
struct FlakyUdp {
    fail_next: Arc<AtomicBool>,
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl UdpSock for FlakyUdp {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(LOOPBACK, 7011))
    }

    fn recv_from(&self, _: &mut [u8], _: u64) -> io::Result<Option<(usize, SocketAddr)>> {
        Ok(None)
    }

    fn send_to(&self, data: &[u8], _: SocketAddr) -> io::Result<usize> {
        if self.fail_next.swap(false, Ordering::AcqRel) {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        self.sent.lock().unwrap().push(data.to_vec());
        Ok(data.len())
    }

    fn set_recv_buffer_bytes(&self, bytes: usize) -> io::Result<usize> {
        Ok(bytes)
    }

    fn close(&self) {}
}
