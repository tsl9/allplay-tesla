// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/ScreenStream.kt).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use cars_core::bytes::to_hex_string;
use cars_core::net::{NetStack, TcpConn, TcpListen, accept_from};
use cars_core::time::nano_time;
use cars_core::{Closeable, Diag};
use cars_crypto::{CryptoError, chacha_open, nonce64};
use parking_lot::{Mutex, RwLock};

use crate::AirPlayError;
use crate::stats::StreamReceiveStats;

const HEADER_LEN: usize = 128;
const OPCODE_OFFSET: usize = 4;
const OP_VIDEO_FRAME: u8 = 0;
const OP_VIDEO_CONFIG: u8 = 1;
const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
}

pub trait ScreenStreamListener: Send + Sync {
    fn on_codec(&self, codec: VideoCodec) {
        let _ = codec;
    }

    fn on_view_area(&self, _area: Option<[u16; 6]>) {}

    fn on_config(&self, codec_data: &[u8]) {
        let _ = codec_data;
    }

    fn on_frame(&self, nalu_bytes: Vec<u8>, sender_nanos: u64, arrival_nanos: u64) {
        let _ = (nalu_bytes, sender_nanos, arrival_nanos);
    }

    fn on_closed(&self, cause: Option<AirPlayError>) {
        let _ = cause;
    }
}

struct EmptyListener;

impl ScreenStreamListener for EmptyListener {}

pub struct ScreenStream {
    state: Arc<State>,
}

struct State {
    key: Vec<u8>,
    expected_peer: IpAddr,
    net: Arc<dyn NetStack>,
    on_diagnostic: Diag,
    closed: AtomicBool,
    frame_counter: AtomicU64,
    first_frame_logged: AtomicBool,
    active_threads: AtomicUsize,
    server: Mutex<Option<Arc<dyn TcpListen>>>,
    socket: Mutex<Option<Arc<dyn TcpConn>>>,
    listener: RwLock<Arc<dyn ScreenStreamListener>>,
}

impl ScreenStream {
    pub fn new(key: Vec<u8>, expected_peer: IpAddr, net: Arc<dyn NetStack>, on_diagnostic: Diag) -> Self {
        Self {
            state: Arc::new(State {
                key,
                expected_peer,
                net,
                on_diagnostic,
                closed: AtomicBool::new(false),
                frame_counter: AtomicU64::new(0),
                first_frame_logged: AtomicBool::new(false),
                active_threads: AtomicUsize::new(0),
                server: Mutex::new(None),
                socket: Mutex::new(None),
                listener: RwLock::new(Arc::new(EmptyListener)),
            }),
        }
    }

    pub fn listen(&self, listener: Arc<dyn ScreenStreamListener>) -> std::io::Result<u16> {
        self.listen_on(listener, SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))
    }

    pub(crate) fn listen_on(&self, listener: Arc<dyn ScreenStreamListener>, local: SocketAddr) -> std::io::Result<u16> {
        *self.state.listener.write() = listener;
        let bound: Arc<dyn TcpListen> = Arc::from(self.state.net.tcp_listen(local)?);
        let port = bound.local_addr()?.port();
        *self.state.server.lock() = Some(Arc::clone(&bound));
        self.state.active_threads.fetch_add(1, Ordering::AcqRel);
        let state = Arc::clone(&self.state);
        let thread_bound = Arc::clone(&bound);
        match std::thread::Builder::new()
            .name("airplay-screen".to_owned())
            .spawn(move || accept(state, thread_bound))
        {
            Ok(handle) => {
                drop(handle);
                Ok(port)
            }
            Err(error) => {
                self.state.active_threads.fetch_sub(1, Ordering::AcqRel);
                bound.close();
                drop(self.state.server.lock().take());
                Err(error)
            }
        }
    }

    pub fn close(&self) {
        if self.state.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(socket) = self.state.socket.lock().as_ref() {
            socket.shutdown();
        }
        if let Some(server) = self.state.server.lock().as_ref() {
            server.close();
        }
    }
}

impl Closeable for ScreenStream {
    fn close(&self) {
        ScreenStream::close(self);
    }
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        self.close();
    }
}

fn listener(state: &State) -> Arc<dyn ScreenStreamListener> {
    Arc::clone(&state.listener.read())
}

struct ActiveThreadGuard<'a> {
    active_threads: &'a AtomicUsize,
}

impl Drop for ActiveThreadGuard<'_> {
    fn drop(&mut self) {
        self.active_threads.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept(state: Arc<State>, bound: Arc<dyn TcpListen>) {
    let _guard = ActiveThreadGuard {
        active_threads: &state.active_threads,
    };
    let rejected = {
        let on_diagnostic = Arc::clone(&state.on_diagnostic);
        move |_peer: Option<IpAddr>| {
            on_diagnostic("Video: rejected sender outside the control session");
        }
    };
    match accept_from(&*bound, state.expected_peer, &state.closed, &rejected) {
        Ok(accepted) => {
            let accepted: Arc<dyn TcpConn> = Arc::from(accepted);
            *state.socket.lock() = Some(Arc::clone(&accepted));
            run(&state, accepted);
        }
        Err(error) => {
            if !state.closed.load(Ordering::Acquire) {
                listener(&state).on_closed(Some(AirPlayError::Io(error)));
            }
        }
    }
}

fn run(state: &Arc<State>, sock: Arc<dyn TcpConn>) {
    let mut failure = None;
    let mut stats = StreamReceiveStats::new("video", Arc::clone(&state.on_diagnostic));
    while !state.closed.load(Ordering::Acquire) {
        stats.reading();
        let header = match read_fully(&*sock, HEADER_LEN) {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(error) => {
                failure = Some(AirPlayError::Io(error));
                break;
            }
        };
        let body_size = read_u32_le(&header, 0) as usize;
        if body_size > MAX_BODY {
            break;
        }
        let body = match read_fully(&*sock, body_size) {
            Ok(Some(body)) => body,
            Ok(None) => break,
            Err(error) => {
                failure = Some(AirPlayError::Io(error));
                break;
            }
        };
        let arrival_nanos = nano_time();
        stats.received(HEADER_LEN + body_size, None, None);
        if let Err(error) = on_message(state, &header, body, &mut stats, arrival_nanos) {
            failure = Some(error);
            break;
        }
        stats.processed();
    }
    stats.flush(true);
    {
        let mut current = state.socket.lock();
        if current.as_ref().is_some_and(|socket| Arc::ptr_eq(socket, &sock)) {
            *current = None;
        }
    }
    sock.shutdown();
    if !state.closed.load(Ordering::Acquire) {
        listener(state).on_closed(failure);
    }
}

fn on_message(
    state: &State,
    header: &[u8],
    body: Vec<u8>,
    stats: &mut StreamReceiveStats,
    arrival_nanos: u64,
) -> Result<(), AirPlayError> {
    match header.get(OPCODE_OFFSET).copied().unwrap_or(0) {
        OP_VIDEO_FRAME => {
            if body.len() < ScreenCodec::TAG_SIZE {
                return Ok(());
            }
            let start = nano_time();
            let mut payload =
                ScreenCodec::decrypt_frame(&state.key, state.frame_counter.load(Ordering::Acquire), header, &body)?;
            stats.decrypted(nano_time().saturating_sub(start), body.len());
            state.frame_counter.fetch_add(1, Ordering::AcqRel);
            if state
                .first_frame_logged
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                tracing::info!(
                    "video first decrypted frame sealed={} plain={} head={} chacha={}",
                    body.len(),
                    payload.len(),
                    to_hex_string(&payload[..payload.len().min(16)]),
                    "RustCrypto"
                );
            }
            ScreenCodec::length_prefixed_to_annex_b(&mut payload);
            listener(state).on_frame(payload, ScreenCodec::sender_nanos(header), arrival_nanos);
        }
        OP_VIDEO_CONFIG => {
            let (codec, codec_data) = ScreenCodec::detect_config(&body);
            tracing::info!(
                "video codec config codec={:?} body={} data={}",
                codec,
                body.len(),
                codec_data.len()
            );
            let listener = listener(state);
            // The phone can change the visible rectangle without changing SPS/PPS.
            listener.on_view_area(ScreenCodec::view_area(header));
            if body.is_empty() { return Ok(()); }
            listener.on_codec(codec);
            listener.on_config(&codec_data);
        }
        _ => {}
    }
    Ok(())
}

fn read_fully(conn: &dyn TcpConn, length: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut output = vec![0u8; length];
    let mut offset = 0;
    while offset < length {
        let read = conn.read(&mut output[offset..length])?;
        if read == 0 {
            return Ok(None);
        }
        offset += read;
    }
    Ok(Some(output))
}

pub struct ScreenCodec;

impl ScreenCodec {
    pub const TAG_SIZE: usize = 16;

    /// Config header, in pixels: coded width/height and content x/y/width/height.
    /// Some senders omit the coded dimensions. The renderer uses the decoded size.
    pub fn view_area(header: &[u8]) -> Option<[u16; 6]> {
        if header.len() < 48 || header[OPCODE_OFFSET] != OP_VIDEO_CONFIG {
            return None;
        }
        let mut out = [0; 6];
        for (i, offset) in [0x10, 0x14, 0x20, 0x24, 0x28, 0x2c].into_iter().enumerate() {
            let px = f32::from_bits(read_u32_le(header, offset));
            if !(0.0..=16384.0).contains(&px) {
                if i < 2 { continue; }
                return None;
            }
            out[i] = px.round() as u16;
        }
        let [_, _, x, y, w, h] = out;
        (x == 0 && y == 0 && w > 0 && h > 0).then_some(out)
    }

    pub fn sender_nanos(header: &[u8]) -> u64 {
        const SENDER_TIME_OFFSET: usize = 8;
        if header.len() < SENDER_TIME_OFFSET + 8 {
            return 0;
        }
        let mut raw = 0u64;
        for index in (0..8).rev() {
            raw = (raw << 8) | u64::from(header[SENDER_TIME_OFFSET + index]);
        }
        (raw >> 32)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(((raw & 0xffff_ffff) * 1_000_000_000) >> 32)
    }

    pub fn decrypt_frame(key: &[u8], counter: u64, header: &[u8], body: &[u8]) -> Result<Vec<u8>, CryptoError> {
        chacha_open(key, &nonce64(counter), body, header)
    }

    pub fn length_prefixed_to_annex_b(payload: &mut [u8]) {
        if payload.len() < 4 || starts_with_start_code(payload) {
            return;
        }

        let mut offset = 0;
        while offset + 4 <= payload.len() {
            let length = read_u32_be(payload, offset) as usize;
            offset += 4;
            if length == 0 || length > payload.len().saturating_sub(offset) {
                return;
            }
            offset += length;
        }
        if offset != payload.len() {
            return;
        }

        offset = 0;
        while offset + 4 <= payload.len() {
            let length = read_u32_be(payload, offset) as usize;
            payload[offset] = 0;
            payload[offset + 1] = 0;
            payload[offset + 2] = 0;
            payload[offset + 3] = 1;
            offset += 4 + length;
        }
    }

    pub fn detect_config(payload: &[u8]) -> (VideoCodec, Vec<u8>) {
        let mut index = 4;
        while index + 4 <= payload.len() {
            let fourcc = &payload[index..index + 4];
            match fourcc {
                b"hvcC" => return (VideoCodec::H265, payload[index + 4..].to_vec()),
                b"avcC" => return (VideoCodec::H264, payload[index + 4..].to_vec()),
                _ => {}
            }
            index += 1;
        }
        if looks_like_avc_c(payload) {
            (VideoCodec::H264, payload.to_vec())
        } else {
            (VideoCodec::H265, payload.to_vec())
        }
    }
}

fn looks_like_avc_c(payload: &[u8]) -> bool {
    if payload.len() < 9 {
        return false;
    }
    if payload[5] & 0x1f < 1 {
        return false;
    }
    let sps_length = read_u16_be(payload, 6) as usize;
    if 8 + sps_length > payload.len() {
        return false;
    }
    payload[8] & 0x1f == 7
}

fn starts_with_start_code(payload: &[u8]) -> bool {
    payload.len() >= 4 && payload[0] == 0 && payload[1] == 0 && payload[2] == 0 && payload[3] == 1
}

fn read_u16_be(source: &[u8], offset: usize) -> u16 {
    (u16::from(source[offset]) << 8) | u16::from(source[offset + 1])
}

fn read_u32_be(source: &[u8], offset: usize) -> u32 {
    (u32::from(source[offset]) << 24)
        | (u32::from(source[offset + 1]) << 16)
        | (u32::from(source[offset + 2]) << 8)
        | u32::from(source[offset + 3])
}

fn read_u32_le(source: &[u8], offset: usize) -> u32 {
    u32::from(source[offset])
        | (u32::from(source[offset + 1]) << 8)
        | (u32::from(source[offset + 2]) << 16)
        | (u32::from(source[offset + 3]) << 24)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Ipv4Addr, SocketAddrV6, TcpStream};
    use std::time::{Duration, Instant};

    use cars_core::net::OsNetStack;
    use cars_core::no_diag;
    use cars_crypto::chacha_seal;
    use crossbeam_channel::{Receiver, Sender, unbounded};

    const OPCODE: usize = 4;
    const SETTLE_MILLIS: u64 = 700;

    struct TestListener {
        frames: Sender<Vec<u8>>,
        configs: Sender<Vec<u8>>,
        closes: Sender<String>,
    }

    impl TestListener {
        fn new() -> (Arc<Self>, Receiver<Vec<u8>>, Receiver<Vec<u8>>, Receiver<String>) {
            let (frames, frame_rx) = unbounded();
            let (configs, config_rx) = unbounded();
            let (closes, close_rx) = unbounded();
            (
                Arc::new(Self {
                    frames,
                    configs,
                    closes,
                }),
                frame_rx,
                config_rx,
                close_rx,
            )
        }
    }

    impl ScreenStreamListener for TestListener {
        fn on_config(&self, codec_data: &[u8]) {
            self.configs.send(codec_data.to_vec()).unwrap();
        }

        fn on_frame(&self, nalu_bytes: Vec<u8>, _sender_nanos: u64, _arrival_nanos: u64) {
            self.frames.send(nalu_bytes).unwrap();
        }

        fn on_closed(&self, cause: Option<AirPlayError>) {
            self.closes
                .send(cause.map_or_else(|| "peer EOF".to_owned(), |error| error.to_string()))
                .unwrap();
        }
    }

    fn stream(key: &[u8], expected_peer: IpAddr) -> Arc<ScreenStream> {
        Arc::new(ScreenStream::new(
            key.to_vec(),
            expected_peer,
            OsNetStack::shared(),
            no_diag(),
        ))
    }

    fn key() -> Vec<u8> {
        (0..32).map(|value| value as u8).collect()
    }

    fn header(opcode: u8, body_size: usize) -> Vec<u8> {
        let mut header = vec![0u8; HEADER_LEN];
        let size = body_size as u32;
        header[0..4].copy_from_slice(&size.to_le_bytes());
        header[OPCODE] = opcode;
        header
    }

    fn sealed_frame(key: &[u8], counter: u64, nal: &[u8]) -> Vec<u8> {
        let mut plain = (nal.len() as u32).to_be_bytes().to_vec();
        plain.extend_from_slice(nal);
        let head = header(0, plain.len() + ScreenCodec::TAG_SIZE);
        let mut message = head.clone();
        message.extend_from_slice(&chacha_seal(key, &nonce64(counter), &plain, &head));
        message
    }

    fn send(port: u16, bytes: &[u8]) {
        let mut socket = TcpStream::connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap();
        socket.write_all(bytes).unwrap();
        socket.flush().unwrap();
        std::thread::sleep(Duration::from_millis(SETTLE_MILLIS));
    }

    fn avc_c() -> Vec<u8> {
        vec![1, 0x64, 0, 0x1f, 0xff, 0xe1, 0, 4, 0x67, 0x64, 0, 0x1f]
    }

    fn ipv4_mapped_localhost() -> IpAddr {
        IpAddr::V6(Ipv6Addr::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1]))
    }

    fn wait_for_active_threads(stream: &ScreenStream, timeout: Duration) -> Option<Duration> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if stream.state.active_threads.load(Ordering::Acquire) == 0 {
                return Some(started.elapsed());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn valid_length_prefixes_become_annex_b_in_place() {
        let first = [0x40, 0x01];
        let second = [0x42, 0x01, 0x02];
        let mut payload = [0, 0, 0, first.len() as u8]
            .into_iter()
            .chain(first)
            .chain([0, 0, 0, second.len() as u8])
            .chain(second)
            .collect::<Vec<u8>>();
        let original_ptr = payload.as_ptr();

        ScreenCodec::length_prefixed_to_annex_b(&mut payload);

        assert_eq!(payload.as_ptr(), original_ptr);
        assert_eq!(
            payload,
            [0, 0, 0, 1]
                .into_iter()
                .chain(first)
                .chain([0, 0, 0, 1])
                .chain(second)
                .collect::<Vec<u8>>()
        );
    }

    #[test]
    fn malformed_lengths_leave_payload_untouched() {
        let mut payload = vec![0, 0, 0, 5, 0x40, 0x01];
        let original = payload.clone();

        ScreenCodec::length_prefixed_to_annex_b(&mut payload);

        assert_eq!(payload, original);
    }

    #[test]
    fn reads_the_frame_time_from_the_screen_header() {
        let mut header = vec![0u8; 128];
        let raw = (3u64 << 32) | 0x4000_0000;
        for i in 0..8 {
            header[8 + i] = (raw >> (8 * i)) as u8;
        }
        assert_eq!(3_250_000_000, ScreenCodec::sender_nanos(&header));
        let next = raw + 0x0444_4444;
        for i in 0..8 {
            header[8 + i] = (next >> (8 * i)) as u8;
        }
        assert_eq!(16_666_666, ScreenCodec::sender_nanos(&header) - 3_250_000_000);
        assert_eq!(0, ScreenCodec::sender_nanos(&[0u8; 12]));
    }

    #[test]
    fn a_strangers_bad_frame_does_not_end_the_session() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)));
        let (listener, _frames, _configs, closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        send(port, &[header(0, 32), vec![7; 32]].concat());
        assert!(
            closes.try_recv().is_err(),
            "session closed by stranger: {:?}",
            closes.try_recv()
        );
        stream.close();
    }

    #[test]
    fn a_strangers_config_is_not_delivered() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)));
        let (listener, _frames, configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        let config = avc_c();
        send(port, &[header(1, config.len()), config].concat());
        assert!(
            configs.try_recv().is_err(),
            "stranger config reached the decoder: {:?} bytes",
            configs.try_recv().map(|config| config.len())
        );
        stream.close();
    }

    #[test]
    fn a_frame_shorter_than_the_tag_is_dropped() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (listener, frames, _configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        send(port, &[header(0, 8), vec![0, 0, 0, 4, 1, 2, 3, 4]].concat());
        assert!(
            frames.try_recv().is_err(),
            "unsealed frame reached the decoder: {:?} bytes",
            frames.try_recv().map(|frame| frame.len())
        );
        stream.close();
    }

    #[test]
    fn the_control_peers_sealed_frame_is_delivered() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (listener, frames, _configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        send(port, &sealed_frame(&key, 0, &[0x65, 0x11]));
        assert_eq!(
            vec![0, 0, 0, 1, 0x65, 0x11],
            frames.recv_timeout(Duration::from_secs(3)).unwrap()
        );
        stream.close();
    }

    #[test]
    fn the_receive_summary_counts_header_and_body_bytes_when_the_stream_ends() {
        let key = key();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let diag: Diag = {
            let lines = Arc::clone(&lines);
            Arc::new(move |line: &str| lines.lock().push(line.to_owned()))
        };
        let stream = Arc::new(ScreenStream::new(
            key.clone(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            OsNetStack::shared(),
            diag,
        ));
        let (listener, frames, _configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        let message = sealed_frame(&key, 0, &[0x65, 0x11]);
        send(port, &message);
        frames.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(wait_for_active_threads(&stream, Duration::from_secs(3)).is_some());
        let lines = lines.lock();
        let summary = lines
            .iter()
            .find(|line| line.starts_with("Receive: video packets=1 "))
            .unwrap_or_else(|| panic!("no receive summary in {lines:?}"));
        assert!(summary.contains(&format!("bytes={} ", message.len())), "{summary}");
        assert!(summary.contains("ended=true"), "{summary}");
        assert!(summary.contains("decryptAvgUs="), "{summary}");
        stream.close();
    }

    #[test]
    fn the_control_peers_config_is_still_delivered() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (listener, _frames, configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        let config = avc_c();
        send(port, &[header(1, config.len()), config].concat());
        assert!(configs.recv_timeout(Duration::from_secs(3)).is_ok());
        stream.close();
    }

    #[test]
    fn a_stranger_holding_an_open_connection_does_not_block_the_control_peer() {
        let key = key();
        let ipv6_peer = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let stream = stream(&key, ipv6_peer);
        let (listener, frames, _configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        let _stranger = TcpStream::connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap();
        std::thread::sleep(Duration::from_millis(SETTLE_MILLIS));
        let mut peer = TcpStream::connect(SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0))).unwrap();
        peer.write_all(&sealed_frame(&key, 0, &[0x65, 0x22])).unwrap();
        assert_eq!(
            vec![0, 0, 0, 1, 0x65, 0x22],
            frames.recv_timeout(Duration::from_secs(3)).unwrap()
        );
        stream.close();
    }

    #[test]
    fn an_ipv4_mapped_control_peer_is_matched_to_its_ipv4_connection() {
        let key = key();
        let stream = stream(&key, ipv4_mapped_localhost());
        let (listener, frames, _configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        send(port, &sealed_frame(&key, 0, &[0x65, 0x33]));
        assert_eq!(
            vec![0, 0, 0, 1, 0x65, 0x33],
            frames.recv_timeout(Duration::from_secs(3)).unwrap()
        );
        stream.close();
    }

    #[test]
    fn close_from_another_thread_ends_the_accept_thread_within_300_ms() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (listener, _frames, _configs, _closes) = TestListener::new();
        stream.listen(listener).unwrap();
        let closer = Arc::clone(&stream);
        let close_thread = std::thread::spawn(move || closer.close());
        close_thread.join().unwrap();
        let ended = wait_for_active_threads(&stream, Duration::from_millis(300));
        assert!(ended.is_some_and(|elapsed| elapsed < Duration::from_millis(300)));
    }

    #[test]
    fn close_from_another_thread_ends_the_read_thread_within_300_ms() {
        let key = key();
        let stream = stream(&key, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (listener, _frames, _configs, _closes) = TestListener::new();
        let port = stream.listen(listener).unwrap();
        let _peer = TcpStream::connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while stream.state.socket.lock().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(stream.state.socket.lock().is_some());
        std::thread::sleep(Duration::from_millis(50));
        let closer = Arc::clone(&stream);
        let close_thread = std::thread::spawn(move || closer.close());
        close_thread.join().unwrap();
        let ended = wait_for_active_threads(&stream, Duration::from_millis(300));
        assert!(ended.is_some_and(|elapsed| elapsed < Duration::from_millis(300)));
    }
}
