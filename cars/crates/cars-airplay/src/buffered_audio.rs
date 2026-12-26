// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/BufferedAudioStream.kt).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cars_core::net::{NetStack, TcpConn, TcpListen};
use cars_core::time::{NanoClock, system_nano_clock};
use cars_core::{Closeable, Diag};
use cars_plist::{Dict, Value};
use parking_lot::{Condvar, Mutex, ReentrantMutex, ReentrantMutexGuard};

use crate::{AudioFormat, AudioStreamId, MediaSink};

/// CarPlay's main buffered audio (WWDC23 "Enhanced buffering"). For apps that support it (Apple Music),
/// the iPhone sends music ahead of time over TCP, here up to about two minutes, so short Wi-Fi gaps do
/// not interrupt playback. The car keeps the timing: SETRATE starts playback at an RTP time and the car
/// answers with the anchor (when that sample plays on the session's network clock); GETANCHOR reads it;
/// SETRATEANCHORTIME with rate 0 pauses; FLUSHBUFFERED drops what was sent before a track change.
///
/// Frames are length-prefixed RTP packets sealed with the stream's key (shk) like the other audio
/// streams. They are kept here and handed to the [`MediaSink`] about [`LEAD_MILLIS`] ahead of playback, so
/// the media renderer (focus, ducking, channel settings) treats them like any music stream.
///
/// The sink is called with the stream's monitor held, and the monitor is reentrant, so a sink may call
/// back into [`set_rate`](Self::set_rate), [`flush`](Self::flush) or [`close`](Self::close) from the same
/// thread, as the Kotlin `synchronized` block allows.
pub struct BufferedAudioStream {
    key: Vec<u8>,
    format: AudioFormat,
    sink: Arc<dyn MediaSink>,
    log: Diag,
    nano_time: NanoClock,
    pause: Arc<dyn Fn(u64) + Send + Sync>,
    expected_peer: IpAddr,
    id: AudioStreamId,
    closed: AtomicBool,
    started: AtomicBool,
    output_cleanup_complete: AtomicBool,
    server: Arc<dyn TcpListen>,
    bound_port: u16,
    monitor: Monitor,
    max_buffered_frames: usize,
    paced_fill_floor_frames: usize,
    paced_frame_millis: u64,
}

#[derive(Debug)]
pub struct Frame {
    pub sequence: u16,
    pub timestamp: u64,
    pub rtp: Vec<u8>,
}

struct State {
    cleanup_started: bool,
    client: Option<Arc<dyn TcpConn>>,
    queue: VecDeque<Arc<Frame>>,
    fed: VecDeque<Arc<Frame>>,
    queued_bytes: i64,
    rate: i32,
    flush_until: Option<u64>,
    anchor_rtp: Option<u64>,
    anchor_ntp: Option<u64>,
    feed_start_timestamp: Option<u64>,
    feed_start_ns: u64,
    fed_samples: u64,
    output_generation: u64,
}

type Guard<'a> = ReentrantMutexGuard<'a, RefCell<State>>;

/// The Kotlin `lock` object: a reentrant monitor with `wait` and `notifyAll`. Every `notify_all` is
/// issued with the monitor held and every `wait` reads the epoch before releasing it, so no wake-up is lost.
struct Monitor {
    state: ReentrantMutex<RefCell<State>>,
    epoch: Mutex<u64>,
    wake: Condvar,
}

impl Monitor {
    fn new(state: State) -> Self {
        Self {
            state: ReentrantMutex::new(RefCell::new(state)),
            epoch: Mutex::new(0),
            wake: Condvar::new(),
        }
    }

    fn lock(&self) -> Guard<'_> {
        self.state.lock()
    }

    /// `lock.wait(timeout)`; only valid with the monitor held exactly once.
    fn wait<'a>(&'a self, guard: Guard<'a>, timeout_millis: u64) -> Guard<'a> {
        let seen = *self.epoch.lock();
        drop(guard);
        {
            let mut epoch = self.epoch.lock();
            if *epoch == seen {
                self.wake.wait_for(&mut epoch, Duration::from_millis(timeout_millis));
            }
        }
        self.state.lock()
    }

    fn notify_all(&self) {
        *self.epoch.lock() += 1;
        self.wake.notify_all();
    }
}

struct FrameReader {
    conn: Arc<dyn TcpConn>,
    buffer: Vec<u8>,
    position: usize,
    end: usize,
}

impl FrameReader {
    fn new(conn: Arc<dyn TcpConn>) -> Self {
        Self {
            conn,
            buffer: vec![0; READ_BUFFER_BYTES],
            position: 0,
            end: 0,
        }
    }

    fn read_exact(&mut self, out: &mut [u8]) -> std::io::Result<()> {
        let mut filled = 0;
        while filled < out.len() {
            if self.position == self.end {
                let read = match self.conn.read(&mut self.buffer) {
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if read == 0 {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "end of stream"));
                }
                self.position = 0;
                self.end = read;
            }
            let count = (out.len() - filled).min(self.end - self.position);
            out[filled..filled + count].copy_from_slice(&self.buffer[self.position..self.position + count]);
            self.position += count;
            filled += count;
        }
        Ok(())
    }

    fn read_unsigned_short(&mut self) -> std::io::Result<usize> {
        let mut bytes = [0u8; 2];
        self.read_exact(&mut bytes)?;
        Ok(usize::from(u16::from_be_bytes(bytes)))
    }
}

const READ_BUFFER_BYTES: usize = 8192;
const ACCEPT_POLL_MILLIS: u64 = 100;
const WAIT_POLL_MILLIS: u64 = 100;

pub const STREAM_TYPE: i32 = 103;
/// Advertised and locally enforced; a full buffer applies TCP backpressure.
pub const AUDIO_BUFFER_BYTES: i64 = 8 * 1024 * 1024;
const MAX_BUFFER_MILLIS: u64 = 120_000;
/// Music queued before the fill is paced, so a gap right after a track starts is covered.
const PACED_FILL_FLOOR_MILLIS: u64 = 15_000;
/// Ceiling on the intake past that floor, as a multiple of real time.
const FILL_RATE_MULTIPLE: u64 = 4;
pub const LEAD_MILLIS: i64 = 1_000;
/// About when the first fed sample is heard: the media renderer's start level and the decoder.
pub const START_LATENCY_MILLIS: i64 = 400;
const FEED_POLL_MILLIS: u64 = 20;
const STATS_WINDOW_NS: u64 = 10_000_000_000;
const SAMPLES_PER_FRAME: u64 = 1024;
const LENGTH_BYTES: usize = 2;
const RTP_HEADER: usize = 12;
const NONCE_BYTES: usize = 8;
const TAG_BYTES: usize = 16;
const U32: u64 = 0xffff_ffff;
/// Seconds between NTP's 1900 epoch and the 1970 epoch the anchor's networkTimeSecs uses.
const NTP_UNIX_OFFSET: i64 = 2_208_988_800;

impl BufferedAudioStream {
    pub const STREAM_TYPE: i32 = STREAM_TYPE;
    pub const AUDIO_BUFFER_BYTES: i64 = AUDIO_BUFFER_BYTES;
    pub const LEAD_MILLIS: i64 = LEAD_MILLIS;
    pub const START_LATENCY_MILLIS: i64 = START_LATENCY_MILLIS;

    /// Binds the stream's listener on `[::]` and an ephemeral port; `expected_peer` is the control
    /// session's iPhone, the only sender accepted.
    pub fn new(
        key: Vec<u8>,
        format: AudioFormat,
        sink: Arc<dyn MediaSink>,
        net: Arc<dyn NetStack>,
        expected_peer: IpAddr,
    ) -> std::io::Result<Arc<Self>> {
        Self::with_options(
            key,
            format,
            sink,
            cars_core::no_diag(),
            system_nano_clock(),
            Arc::new(|millis| std::thread::sleep(Duration::from_millis(millis))),
            net,
            expected_peer,
        )
    }

    pub fn with_options(
        key: Vec<u8>,
        format: AudioFormat,
        sink: Arc<dyn MediaSink>,
        log: Diag,
        nano_time: NanoClock,
        pause: Arc<dyn Fn(u64) + Send + Sync>,
        net: Arc<dyn NetStack>,
        expected_peer: IpAddr,
    ) -> std::io::Result<Arc<Self>> {
        let id = AudioStreamId {
            stream_type: format.payload_type,
            audio_type: format.audio_type.clone(),
        };
        let listener = net.tcp_listen(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))?;
        let bound_port = listener.local_addr()?.port();
        let sample_rate = u64::from(format.sample_rate);
        let max_buffered_frames = (sample_rate * MAX_BUFFER_MILLIS / (SAMPLES_PER_FRAME * 1000)) as usize;
        let paced_fill_floor_frames = (sample_rate * PACED_FILL_FLOOR_MILLIS / (SAMPLES_PER_FRAME * 1000)) as usize;
        let paced_frame_millis = (SAMPLES_PER_FRAME * 1000 / (sample_rate.max(1) * FILL_RATE_MULTIPLE)).max(1);
        Ok(Arc::new(Self {
            key,
            format,
            sink,
            log,
            nano_time,
            pause,
            expected_peer,
            id,
            closed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            output_cleanup_complete: AtomicBool::new(false),
            server: Arc::from(listener),
            bound_port,
            monitor: Monitor::new(State {
                cleanup_started: false,
                client: None,
                queue: VecDeque::new(),
                fed: VecDeque::new(),
                queued_bytes: 0,
                rate: 0,
                flush_until: None,
                anchor_rtp: None,
                anchor_ntp: None,
                feed_start_timestamp: None,
                feed_start_ns: 0,
                fed_samples: 0,
                output_generation: 0,
            }),
            max_buffered_frames,
            paced_fill_floor_frames,
            paced_frame_millis,
        }))
    }

    pub fn port(&self) -> u16 {
        self.bound_port
    }

    pub fn output_cleanup_complete(&self) -> bool {
        self.output_cleanup_complete.load(Ordering::SeqCst)
    }

    pub fn start(self: &Arc<Self>) {
        if self.closed.load(Ordering::SeqCst)
            || self
                .started
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return;
        }
        let receiver = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("airplay-buffered-rx".to_owned())
            .spawn(move || receiver.receive())
        {
            self.log(&format!("Buffered audio: receive thread failed ({:?})", error.kind()));
        }
        let feeder = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("airplay-buffered-feed".to_owned())
            .spawn(move || feeder.feed())
        {
            self.log(&format!("Buffered audio: feed thread failed ({:?})", error.kind()));
        }
    }

    fn log(&self, message: &str) {
        (self.log)(message);
    }

    fn now(&self) -> u64 {
        (self.nano_time)()
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn receive(&self) {
        let mut accepted: Option<Arc<dyn TcpConn>> = None;
        if let Err(error) = self.receive_frames(&mut accepted)
            && !self.is_closed()
        {
            self.log(&format!("Buffered audio: connection ended ({:?})", error.kind()));
        }
        if let Some(conn) = accepted {
            conn.shutdown();
            let guard = self.monitor.lock();
            let mut state = guard.borrow_mut();
            if state.client.as_ref().is_some_and(|client| Arc::ptr_eq(client, &conn)) {
                state.client = None;
            }
        }
    }

    fn receive_frames(&self, accepted: &mut Option<Arc<dyn TcpConn>>) -> std::io::Result<()> {
        let Some(socket) = self.accept_peer()? else {
            return Ok(());
        };
        *accepted = Some(Arc::clone(&socket));
        self.server.close();
        self.log("Buffered audio: connected");
        let mut input = FrameReader::new(socket);
        let mut failures = 0u32;
        let mut received_bytes = 0u64;
        let mut window_start = self.now();
        while !self.is_closed() {
            let length = input.read_unsigned_short()?;
            if length < LENGTH_BYTES + RTP_HEADER + TAG_BYTES + NONCE_BYTES {
                self.log(&format!("Buffered audio: invalid frame length {length}; closed"));
                self.close();
                return Ok(());
            }
            let mut body = vec![0u8; length - LENGTH_BYTES];
            input.read_exact(&mut body)?;
            let Some(frame) = Self::open(&self.key, &body) else {
                if failures < 3 {
                    self.log(&format!("Buffered audio: frame did not open ({} bytes)", body.len()));
                }
                failures = failures.saturating_add(1);
                continue;
            };
            received_bytes += length as u64;
            let now = self.now();
            if now.wrapping_sub(window_start) >= STATS_WINDOW_NS {
                let queued_millis = {
                    let guard = self.monitor.lock();
                    let state = guard.borrow();
                    state.queue.len() as u64 * SAMPLES_PER_FRAME * 1000 / u64::from(self.format.sample_rate).max(1)
                };
                let window_micros = (now.wrapping_sub(window_start) / 1000).max(1);
                self.log(&format!(
                    "Buffered audio: queued {} s, received {} kbit/s",
                    queued_millis / 1000,
                    received_bytes.saturating_mul(8).saturating_mul(1_000_000) / window_micros / 1000
                ));
                received_bytes = 0;
                window_start = now;
            }
            if frame.rtp.len() <= RTP_HEADER {
                continue;
            }
            let frame = Arc::new(frame);
            let mut pacing = false;
            {
                let mut guard = self.monitor.lock();
                loop {
                    let blocked = {
                        let state = guard.borrow();
                        !self.is_closed()
                            && state.flush_until.map(|until| Self::before(frame.timestamp, until)) != Some(true)
                            && (state.queued_bytes + frame.rtp.len() as i64 > AUDIO_BUFFER_BYTES
                                || state.queue.len() + state.fed.len() >= self.max_buffered_frames)
                    };
                    if !blocked {
                        break;
                    }
                    // TCP backpressure preserves music rather than dropping an arbitrary part
                    // of a track. Close, playback and flush all wake the bounded receiver.
                    guard = self.monitor.wait(guard, WAIT_POLL_MILLIS);
                }
                if self.is_closed() {
                    return Ok(());
                }
                let mut state = guard.borrow_mut();
                let flushed = state.flush_until.map(|until| Self::before(frame.timestamp, until)) == Some(true);
                if !flushed {
                    state.queue.push_back(Arc::clone(&frame));
                    state.queued_bytes += frame.rtp.len() as i64;
                    self.monitor.notify_all();
                    // Past the floor, hold the intake near FILL_RATE_MULTIPLE times real time.
                    // Reading the remaining two minutes as fast as TCP allows is a multi-megabit
                    // burst that starves the realtime audio and the video sharing the link.
                    // Playback is anchored START_LATENCY_MILLIS after the first frame either way,
                    // so pacing the fill never delays the music, and a queue drained by playback
                    // or by a flush falls back below the floor and refills at full speed.
                    pacing = state.queue.len() + state.fed.len() >= self.paced_fill_floor_frames;
                }
            }
            if pacing {
                (self.pause)(self.paced_frame_millis);
            }
        }
        Ok(())
    }

    fn accept_peer(&self) -> std::io::Result<Option<Arc<dyn TcpConn>>> {
        let expected = self.expected_peer.to_canonical();
        while !self.is_closed() {
            let Some(socket) = self.server.accept(ACCEPT_POLL_MILLIS)? else {
                continue;
            };
            let socket: Arc<dyn TcpConn> = Arc::from(socket);
            let guard = self.monitor.lock();
            if self.is_closed() {
                socket.shutdown();
                return Ok(None);
            }
            let peer = socket.peer_addr().ok().map(|addr| addr.ip().to_canonical());
            if peer != Some(expected) {
                socket.shutdown();
                self.log("Buffered audio: rejected sender outside the control session");
            } else {
                guard.borrow_mut().client = Some(Arc::clone(&socket));
                return Ok(Some(socket));
            }
        }
        Ok(None)
    }

    /// Hands frames to the sink while playing, keeping about [`LEAD_MILLIS`] of audio ahead of real time.
    fn feed(&self) {
        let result = catch_unwind(AssertUnwindSafe(|| self.feed_loop()));
        if result.is_err() {
            if !self.is_closed() {
                tracing::warn!("buffered audio feed failed");
            }
            self.close();
        }
    }

    fn feed_loop(&self) {
        while !self.is_closed() {
            let mut guard = self.monitor.lock();
            if self.is_closed() {
                return;
            }
            {
                let mut state = guard.borrow_mut();
                self.retire_fed_locked(&mut state);
            }
            let idle = {
                let state = guard.borrow();
                state.rate == 0 || state.queue.is_empty() || self.lead_millis_locked(&state) >= LEAD_MILLIS
            };
            if idle {
                guard = self.monitor.wait(guard, FEED_POLL_MILLIS);
                drop(guard);
                continue;
            }
            let (frame, generation, first) = {
                let mut state = guard.borrow_mut();
                let Some(frame) = state.queue.pop_front() else {
                    continue;
                };
                state.fed.push_back(Arc::clone(&frame));
                let generation = state.output_generation;
                let first = state.feed_start_timestamp.is_none();
                if first {
                    state.feed_start_timestamp = Some(frame.timestamp);
                    state.feed_start_ns = self.now();
                    state.fed_samples = 0;
                }
                (frame, generation, first)
            };
            if first {
                self.sink
                    .on_audio_started(&self.id, &self.format, frame.timestamp as u32);
            }
            // A sink may synchronously report state back to its owner. Respect a
            // reentrant pause/flush/close just as a control call on another thread.
            {
                let mut state = guard.borrow_mut();
                if self.is_closed() || state.rate == 0 || generation != state.output_generation {
                    continue;
                }
                state.fed_samples += SAMPLES_PER_FRAME;
            }
            // The same lock orders every sink callback against pause/flush/close.
            // Otherwise a stale RTP callback can recreate a renderer after stop.
            self.sink
                .on_audio_rtp(&self.id, &self.format, &frame.rtp, frame.timestamp as u32);
        }
    }

    fn lead_millis_locked(&self, state: &State) -> i64 {
        if state.feed_start_timestamp.is_none() {
            return 0;
        }
        let played_millis = self.now().wrapping_sub(state.feed_start_ns) as i64 / 1_000_000;
        (state.fed_samples * 1000 / u64::from(self.format.sample_rate).max(1)) as i64 - played_millis
    }

    /// SETRATE / SETRATEANCHORTIME. Rate 1 starts at `rtp_time` (frames before it are dropped) about
    /// [`START_LATENCY_MILLIS`] from `now_ntp`; rate 0 pauses where playback is. Returns the new anchor.
    pub fn set_rate(&self, rtp_time: Option<u64>, new_rate: i32, now_ntp: u64) -> Option<Dict> {
        let guard = self.monitor.lock();
        if self.is_closed() {
            return None;
        }
        if new_rate > 0 {
            let start = {
                let mut state = guard.borrow_mut();
                let start = rtp_time
                    .or_else(|| self.position_locked(&state))
                    .or_else(|| state.queue.front().map(|frame| frame.timestamp));
                Self::restore_fed_locked(&mut state);
                if let Some(start) = start {
                    self.drop_before_locked(&mut state, start);
                }
                start
            };
            self.restart_output_locked(&guard);
            let mut state = guard.borrow_mut();
            state.anchor_rtp = start;
            state.anchor_ntp = Some(now_ntp.wrapping_add(Self::millis_to_ntp(START_LATENCY_MILLIS as u64)));
        } else {
            {
                let mut state = guard.borrow_mut();
                let position = self.position_locked(&state);
                Self::restore_fed_locked(&mut state);
                if let Some(position) = position {
                    state.anchor_rtp = Some(position);
                    self.drop_before_locked(&mut state, position);
                }
                state.anchor_ntp = Some(now_ntp);
            }
            self.restart_output_locked(&guard);
        }
        guard.borrow_mut().rate = new_rate.clamp(0, 1);
        self.monitor.notify_all();
        let state = guard.borrow();
        Self::anchor_locked(&state)
    }

    /// GETANCHOR: the current anchor, or None before the first SETRATE.
    pub fn anchor(&self) -> Option<Dict> {
        let guard = self.monitor.lock();
        let state = guard.borrow();
        Self::anchor_locked(&state)
    }

    /// FLUSHBUFFERED: drop what was sent before `until_timestamp` and restart the output there.
    pub fn flush(&self, until_timestamp: Option<u64>) {
        let guard = self.monitor.lock();
        if self.is_closed() {
            return;
        }
        {
            let mut state = guard.borrow_mut();
            Self::restore_fed_locked(&mut state);
            if let Some(until) = until_timestamp {
                self.drop_before_locked(&mut state, until);
            }
        }
        self.restart_output_locked(&guard);
        self.monitor.notify_all();
    }

    /// The /feedback entry for this stream: the sample playing now on the session clock.
    pub fn feedback(&self, now_ntp: u64, connection_id: Option<&Value>) -> Dict {
        let guard = self.monitor.lock();
        let state = guard.borrow();
        let mut entry = Dict::new();
        entry.insert("type".to_owned(), Value::Int(i64::from(self.format.payload_type)));
        entry.insert("sampleRate".to_owned(), Value::Int(i64::from(self.format.sample_rate)));
        let Some(position) = self.position_locked(&state) else {
            return entry;
        };
        entry.insert("streamConnectionID".to_owned(), Value::unsigned_integer(connection_id));
        entry.insert("timestamp".to_owned(), Value::UInt(now_ntp));
        entry.insert("timestampRawNs".to_owned(), Value::Int(self.now() as i64));
        entry.insert("sampleTime".to_owned(), Value::Int(position as i64));
        entry
    }

    fn position_locked(&self, state: &State) -> Option<u64> {
        if let Some(start) = state.feed_start_timestamp
            && state.rate > 0
        {
            let played_millis =
                (self.now().wrapping_sub(state.feed_start_ns) as i64 / 1_000_000 - START_LATENCY_MILLIS).max(0) as u64;
            return Some(
                start.wrapping_add(played_millis.wrapping_mul(u64::from(self.format.sample_rate)) / 1000) & U32,
            );
        }
        state.anchor_rtp
    }

    fn anchor_locked(state: &State) -> Option<Dict> {
        let rtp = state.anchor_rtp?;
        let at = state.anchor_ntp?;
        Some(Self::anchor_plist(rtp, at, state.rate))
    }

    fn drop_before_locked(&self, state: &mut State, timestamp: u64) {
        state.flush_until = Some(timestamp);
        while state
            .queue
            .front()
            .is_some_and(|frame| Self::before(frame.timestamp, timestamp))
        {
            if let Some(frame) = state.queue.pop_front() {
                state.queued_bytes -= frame.rtp.len() as i64;
            }
        }
        self.monitor.notify_all();
    }

    fn retire_fed_locked(&self, state: &mut State) {
        let Some(position) = self.position_locked(state) else {
            return;
        };
        while state.fed.front().is_some_and(|frame| {
            let end = frame.timestamp.wrapping_add(SAMPLES_PER_FRAME) & U32;
            end == position || Self::before(end, position)
        }) {
            if let Some(frame) = state.fed.pop_front() {
                state.queued_bytes -= frame.rtp.len() as i64;
            }
        }
        self.monitor.notify_all();
    }

    fn restore_fed_locked(state: &mut State) {
        while let Some(frame) = state.fed.pop_back() {
            state.queue.push_front(frame);
        }
    }

    /// Stops what the sink still holds, so a pause or a track change is heard at once.
    fn restart_output_locked(&self, guard: &Guard<'_>) {
        let started = {
            let mut state = guard.borrow_mut();
            state.output_generation += 1;
            state.feed_start_timestamp.is_some()
        };
        if started && catch_unwind(AssertUnwindSafe(|| self.sink.on_audio_stopped(&self.id))).is_err() {
            self.log("Buffered audio: output cleanup failed (panic)");
        }
        let mut state = guard.borrow_mut();
        state.feed_start_timestamp = None;
        state.fed_samples = 0;
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.server.close();
        let guard = self.monitor.lock();
        // A second external closer must wait for the first one's sink cleanup, rather
        // than return just because closed was set while a delivery callback was active.
        {
            let mut state = guard.borrow_mut();
            if state.cleanup_started {
                return;
            }
            state.cleanup_started = true;
            if let Some(client) = state.client.take() {
                client.shutdown();
            }
            state.queue.clear();
            state.fed.clear();
            state.queued_bytes = 0;
            state.rate = 0;
        }
        self.restart_output_locked(&guard);
        self.output_cleanup_complete.store(true, Ordering::SeqCst);
        self.monitor.notify_all();
    }

    /// One buffered frame: RTP header, ChaCha20-Poly1305 ciphertext and tag sealed with `key` (the
    /// header's timestamp and SSRC as associated data), then an 8-byte nonce. None when it does not open.
    pub fn open(key: &[u8], body: &[u8]) -> Option<Frame> {
        if body.len() < RTP_HEADER + TAG_BYTES + NONCE_BYTES {
            return None;
        }
        // This wire format has exactly a 12-byte RTP v2 header; extensions, padding and CSRCs
        // cannot be interpreted as ciphertext or passed to the AAC renderer.
        if body[0] != 0x80 {
            return None;
        }
        let sealed_end = body.len() - NONCE_BYTES;
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&body[sealed_end..]);
        let payload =
            cars_crypto::chacha_open(key, &nonce, &body[RTP_HEADER..sealed_end], &body[4..RTP_HEADER]).ok()?;
        let sequence = u16::from_be_bytes([body[2], body[3]]);
        let timestamp = u64::from(u32::from_be_bytes([body[4], body[5], body[6], body[7]]));
        let mut rtp = body[..RTP_HEADER].to_vec();
        rtp.extend_from_slice(&payload);
        Some(Frame {
            sequence,
            timestamp,
            rtp,
        })
    }

    /// The anchor plist: RTP sample `rtp` plays at `ntp` (NTP64 on the session's timing clock). The
    /// iPhone reads networkTimeSecs on the 1970 epoch and networkTimeFrac as a 64-bit fraction.
    pub fn anchor_plist(rtp: u64, ntp: u64, rate: i32) -> Dict {
        let mut anchor = Dict::new();
        anchor.insert("rtpTime".to_owned(), Value::Int((rtp & U32) as i64));
        anchor.insert(
            "networkTimeSecs".to_owned(),
            Value::Int(((ntp >> 32) as i64).wrapping_sub(NTP_UNIX_OFFSET)),
        );
        anchor.insert("networkTimeFrac".to_owned(), Value::UInt((ntp & U32) << 32));
        anchor.insert("rate".to_owned(), Value::Int(i64::from(rate)));
        anchor
    }

    pub fn millis_to_ntp(millis: u64) -> u64 {
        (u128::from(millis) << 32).wrapping_div(1000) as u64
    }

    /// Whether RTP timestamp `a` comes before `b`, across the 32-bit wrap.
    pub fn before(a: u64, b: u64) -> bool {
        (a.wrapping_sub(b) & U32) >= 0x8000_0000
    }

    #[cfg(test)]
    fn queued_bytes(&self) -> i64 {
        self.monitor.lock().borrow().queued_bytes
    }

    #[cfg(test)]
    fn queued_frames(&self) -> usize {
        self.monitor.lock().borrow().queue.len()
    }
}

impl Closeable for BufferedAudioStream {
    fn close(&self) {
        BufferedAudioStream::close(self);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpStream};
    use std::sync::OnceLock;
    use std::sync::mpsc;

    use cars_core::net::OsNetStack;
    use parking_lot::Condvar;

    use super::*;
    use crate::AudioCodecKind;

    fn key() -> Vec<u8> {
        (0..32).map(|i| (i + 1) as u8).collect()
    }

    fn format() -> AudioFormat {
        AudioFormat::new(AudioCodecKind::AacLc, 48_000, 2, STREAM_TYPE)
    }

    fn loopback() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    fn stream_with(sink: Arc<dyn MediaSink>) -> Arc<BufferedAudioStream> {
        BufferedAudioStream::new(key(), format(), sink, OsNetStack::shared(), loopback()).unwrap()
    }

    fn stream_with_clock(
        sink: Arc<dyn MediaSink>,
        nano_time: NanoClock,
        pause: Arc<dyn Fn(u64) + Send + Sync>,
    ) -> Arc<BufferedAudioStream> {
        BufferedAudioStream::with_options(
            key(),
            format(),
            sink,
            cars_core::no_diag(),
            nano_time,
            pause,
            OsNetStack::shared(),
            loopback(),
        )
        .unwrap()
    }

    fn connect(stream: &BufferedAudioStream) -> TcpStream {
        TcpStream::connect((Ipv4Addr::LOCALHOST, stream.port())).unwrap()
    }

    fn seal(sequence: u16, timestamp: u64, payload: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 12];
        header[0] = 0x80;
        header[1] = 0x60;
        header[2] = (sequence >> 8) as u8;
        header[3] = sequence as u8;
        for i in 0..4 {
            header[4 + i] = (timestamp >> (24 - 8 * i)) as u8;
        }
        let nonce_tail: Vec<u8> = (0..8).map(|i| (sequence as u8).wrapping_add(i)).collect();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&nonce_tail);
        let sealed = cars_crypto::chacha_seal(&key(), &nonce, payload, &header[4..12]);
        let mut body = header.to_vec();
        body.extend_from_slice(&sealed);
        body.extend_from_slice(&nonce_tail);
        body
    }

    fn frame_bytes(sequence: u16, timestamp: u64, payload: &[u8]) -> Vec<u8> {
        let body = seal(sequence, timestamp, payload);
        let mut out = ((body.len() + 2) as u16).to_be_bytes().to_vec();
        out.extend_from_slice(&body);
        out
    }

    fn wait_for(condition: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !condition() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(condition(), "condition not met in time");
    }

    struct Latch {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Latch {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                changed: Condvar::new(),
            })
        }

        fn count_down(&self) {
            *self.open.lock() = true;
            self.changed.notify_all();
        }

        fn await_for(&self, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            let mut open = self.open.lock();
            while !*open {
                if self.changed.wait_until(&mut open, deadline).timed_out() {
                    break;
                }
            }
            *open
        }
    }

    fn send_all(mut socket: TcpStream, data: Vec<u8>) -> mpsc::Receiver<()> {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = socket.write_all(&data);
            let _ = socket.flush();
            let _ = done.send(());
        });
        finished
    }

    #[derive(Default)]
    struct RecordingSink {
        started: Mutex<Vec<u32>>,
        rtp: Mutex<Vec<u32>>,
        stopped: Mutex<usize>,
    }

    impl MediaSink for RecordingSink {
        fn on_audio_started(&self, _id: &AudioStreamId, _format: &AudioFormat, first_sample: u32) {
            self.started.lock().push(first_sample);
        }

        fn on_audio_rtp(&self, _id: &AudioStreamId, _format: &AudioFormat, _rtp: &[u8], sample: u32) {
            self.rtp.lock().push(sample);
        }

        fn on_audio_stopped(&self, _id: &AudioStreamId) {
            *self.stopped.lock() += 1;
        }
    }

    #[test]
    fn paused_tcp_preload_cannot_exceed_the_advertised_byte_budget() {
        let stream = stream_with(Arc::new(RecordingSink::default()));
        stream.start();
        let socket = connect(&stream);
        let mut data = Vec::new();
        for i in 0..180u64 {
            data.extend(frame_bytes(i as u16, i * 1024, &vec![0u8; 60_000]));
        }
        let sending = send_all(socket.try_clone().unwrap(), data);
        wait_for(|| stream.queued_bytes() >= AUDIO_BUFFER_BYTES - 120_000);
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            stream.queued_bytes() <= AUDIO_BUFFER_BYTES,
            "TCP preload exceeded its advertised buffer"
        );
        stream.close();
        assert!(sending.recv_timeout(Duration::from_secs(30)).is_ok());
        drop(socket);
        stream.close();
    }

    #[test]
    fn the_fill_runs_free_to_the_floor_and_is_paced_beyond_it() {
        let floor = 48_000 * 15_000 / (1024 * 1000);
        let extra = 200;
        let pauses = Arc::new(Mutex::new(Vec::<u64>::new()));
        let recorded = Arc::clone(&pauses);
        let stream = stream_with_clock(
            Arc::new(RecordingSink::default()),
            system_nano_clock(),
            Arc::new(move |millis| recorded.lock().push(millis)),
        );
        stream.start();
        let socket = connect(&stream);
        let mut data = Vec::new();
        for i in 0..(floor + extra) as u64 {
            data.extend(frame_bytes(i as u16, i * 1024, &[0x21]));
        }
        let sending = send_all(socket.try_clone().unwrap(), data);
        wait_for(|| stream.queued_frames() >= floor + extra);
        assert!(sending.recv_timeout(Duration::from_secs(30)).is_ok());
        drop(socket);
        assert_eq!(stream.queued_frames(), floor + extra);
        let pauses = pauses.lock();
        assert_eq!(pauses.len(), extra + 1);
        assert!(pauses.iter().all(|&millis| millis == 5));
        drop(pauses);
        stream.close();
    }

    struct BlockingSink {
        delivering: Arc<Latch>,
        release: Arc<Latch>,
    }

    impl MediaSink for BlockingSink {
        fn on_audio_rtp(&self, _id: &AudioStreamId, _format: &AudioFormat, _rtp: &[u8], _sample: u32) {
            self.delivering.count_down();
            assert!(self.release.await_for(Duration::from_secs(3)));
        }
    }

    fn control_waits_for_delivery(control: impl FnOnce(Arc<BufferedAudioStream>) + Send + 'static) {
        let delivering = Latch::new();
        let release = Latch::new();
        let started_control = Latch::new();
        let completed_control = Latch::new();
        let stream = stream_with(Arc::new(BlockingSink {
            delivering: Arc::clone(&delivering),
            release: Arc::clone(&release),
        }));
        stream.start();
        let mut socket = connect(&stream);
        socket.write_all(&frame_bytes(0, 1024, &[0x21])).unwrap();
        socket.flush().unwrap();
        stream.set_rate(Some(1024), 1, 0);
        assert!(delivering.await_for(Duration::from_secs(3)));
        let action = {
            let stream = Arc::clone(&stream);
            let started_control = Arc::clone(&started_control);
            let completed_control = Arc::clone(&completed_control);
            std::thread::spawn(move || {
                started_control.count_down();
                control(stream);
                completed_control.count_down();
            })
        };
        assert!(started_control.await_for(Duration::from_secs(3)));
        assert!(
            !completed_control.await_for(Duration::from_millis(150)),
            "Control returned while a stale sink delivery was still in flight"
        );
        release.count_down();
        assert!(completed_control.await_for(Duration::from_secs(3)));
        action.join().unwrap();
        drop(socket);
        stream.close();
    }

    #[test]
    fn pause_waits_for_an_in_flight_sink_delivery() {
        control_waits_for_delivery(|stream| {
            stream.set_rate(None, 0, 0);
        });
    }

    #[test]
    fn flush_waits_for_an_in_flight_sink_delivery() {
        control_waits_for_delivery(|stream| stream.flush(Some(2048)));
    }

    #[test]
    fn close_waits_for_an_in_flight_sink_delivery() {
        control_waits_for_delivery(|stream| {
            stream.close();
            assert!(stream.output_cleanup_complete());
        });
    }

    #[test]
    fn pause_and_resume_retain_frames_already_fed_ahead_of_the_audible_position() {
        let sink = Arc::new(RecordingSink::default());
        let stream = stream_with_clock(sink.clone(), Arc::new(|| 0), Arc::new(|_| {}));
        stream.start();
        let mut socket = connect(&stream);
        let mut data = Vec::new();
        for i in 0..100u64 {
            data.extend(frame_bytes(i as u16, 1000 + i * 1024, &[0x21]));
        }
        socket.write_all(&data).unwrap();
        socket.flush().unwrap();
        stream.set_rate(Some(1000), 1, 0);
        wait_for(|| sink.rtp.lock().len() >= 47);
        let paused = stream.set_rate(None, 0, 0).unwrap();
        assert_eq!(paused.get("rtpTime"), Some(&Value::Int(1000)));
        stream.set_rate(Some(1000), 1, 0);
        wait_for(|| sink.started.lock().len() == 2);
        assert_eq!(
            sink.started.lock().last().copied(),
            Some(1000),
            "Resume skipped the one-second renderer preload"
        );
        drop(socket);
        stream.close();
    }

    #[test]
    fn frames_open_with_the_stream_key_and_keep_their_rtp_header() {
        let payload = [0x21, 0x6c, 0x4f, 0x55, 0x10];
        let body = seal(7, 0xffff_fc00, &payload);
        let frame = BufferedAudioStream::open(&key(), &body).unwrap();
        assert_eq!(frame.sequence, 7);
        assert_eq!(frame.timestamp, 0xffff_fc00);
        assert_eq!(&frame.rtp[12..], &payload);
        assert!(BufferedAudioStream::open(&[0u8; 32], &body).is_none());
        assert!(BufferedAudioStream::open(&key(), &body[..20]).is_none());
        let mut tampered_header = body.clone();
        tampered_header[4] ^= 1;
        assert!(BufferedAudioStream::open(&key(), &tampered_header).is_none());
        let mut tampered_nonce = body.clone();
        let nonce_index = tampered_nonce.len() - 1 - 8;
        tampered_nonce[nonce_index] ^= 1;
        assert!(BufferedAudioStream::open(&key(), &tampered_nonce).is_none());
        for invalid_header in [0x40u8, 0x81, 0x90, 0xa0] {
            let mut invalid = body.clone();
            invalid[0] = invalid_header;
            assert!(BufferedAudioStream::open(&key(), &invalid).is_none());
        }
    }

    #[test]
    fn malformed_length_closes_the_tcp_stream_without_reading_a_new_prefix() {
        let stream = stream_with(Arc::new(RecordingSink::default()));
        stream.start();
        let mut socket = connect(&stream);
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        socket.write_all(&1u16.to_be_bytes()).unwrap();
        socket.flush().unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(socket.read(&mut byte).unwrap_or(0), 0);
        assert!(stream.set_rate(Some(0), 1, 0).is_none());
        drop(socket);
        stream.close();
    }

    #[test]
    fn split_and_coalesced_tcp_frames_keep_payload_and_ordering() {
        struct PacketSink(Mutex<Vec<Vec<u8>>>);
        impl MediaSink for PacketSink {
            fn on_audio_rtp(&self, _id: &AudioStreamId, _format: &AudioFormat, rtp: &[u8], _sample: u32) {
                self.0.lock().push(rtp.to_vec());
            }
        }
        let sink = Arc::new(PacketSink(Mutex::new(Vec::new())));
        let stream = stream_with(sink.clone());
        stream.start();
        let mut socket = connect(&stream);
        socket.set_nodelay(true).unwrap();
        let first = seal(1, 1024, &[0x21, 1, 2]);
        let first_length = (first.len() + 2) as u16;
        socket.write_all(&[(first_length >> 8) as u8]).unwrap();
        socket.flush().unwrap();
        socket.write_all(&[first_length as u8]).unwrap();
        socket.write_all(&first[..5]).unwrap();
        socket.flush().unwrap();
        socket.write_all(&first[5..]).unwrap();
        socket.write_all(&frame_bytes(2, 2048, &[0x21, 3, 4])).unwrap();
        socket.flush().unwrap();
        stream.set_rate(Some(1024), 1, 0);
        wait_for(|| sink.0.lock().len() == 2);
        let packets = sink.0.lock();
        assert_eq!(&packets[0][12..], &[0x21, 1, 2]);
        assert_eq!(&packets[1][12..], &[0x21, 3, 4]);
        drop(packets);
        drop(socket);
        stream.close();
    }

    #[test]
    fn tiny_authenticated_frames_cannot_grow_an_unbounded_object_queue() {
        let stream = stream_with_clock(
            Arc::new(RecordingSink::default()),
            system_nano_clock(),
            Arc::new(|_| {}),
        );
        stream.start();
        let socket = connect(&stream);
        let mut data = Vec::new();
        for i in 0..5800u64 {
            data.extend(frame_bytes(i as u16, i * 1024, &[0x21]));
        }
        let sending = send_all(socket.try_clone().unwrap(), data);
        wait_for(|| stream.queued_bytes() >= 5625 * 13);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(stream.queued_bytes(), 5625 * 13);
        stream.close();
        assert!(sending.recv_timeout(Duration::from_secs(30)).is_ok());
        drop(socket);
        stream.close();
    }

    #[test]
    fn close_before_accept_and_after_accept_cannot_leave_a_readable_client_or_restart_playback() {
        let unconnected = stream_with(Arc::new(RecordingSink::default()));
        unconnected.start();
        unconnected.close();
        assert!(unconnected.set_rate(Some(0), 1, 0).is_none());
        unconnected.start();

        let connected = stream_with(Arc::new(RecordingSink::default()));
        connected.start();
        let mut socket = connect(&connected);
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        connected.close();
        let mut byte = [0u8; 1];
        match socket.read(&mut byte) {
            Ok(read) => assert_eq!(read, 0),
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ),
                "unexpected error {error:?}"
            ),
        }
        drop(socket);
        connected.close();
    }

    #[test]
    fn a_foreign_sender_cannot_claim_the_single_tcp_stream() {
        let stream = BufferedAudioStream::new(
            key(),
            format(),
            Arc::new(RecordingSink::default()),
            OsNetStack::shared(),
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
        )
        .unwrap();
        stream.start();
        for _ in 0..2 {
            let mut socket = connect(&stream);
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut byte = [0u8; 1];
            match socket.read(&mut byte) {
                Ok(read) => assert_eq!(read, 0),
                Err(error) => assert!(
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ),
                    "unexpected error {error:?}"
                ),
            }
        }
        assert!(stream.anchor().is_none());
        stream.close();
    }

    struct ReentrantPauseSink {
        stream: OnceLock<Arc<BufferedAudioStream>>,
        paused: Arc<Latch>,
        packets: Mutex<Vec<u32>>,
    }

    impl MediaSink for ReentrantPauseSink {
        fn on_audio_started(&self, _id: &AudioStreamId, _format: &AudioFormat, _first_sample: u32) {
            if let Some(stream) = self.stream.get() {
                stream.set_rate(None, 0, 0);
            }
            self.paused.count_down();
        }

        fn on_audio_rtp(&self, _id: &AudioStreamId, _format: &AudioFormat, _rtp: &[u8], sample: u32) {
            self.packets.lock().push(sample);
        }
    }

    #[test]
    fn reentrant_pause_during_sink_start_cannot_deliver_stale_rtp() {
        let sink = Arc::new(ReentrantPauseSink {
            stream: OnceLock::new(),
            paused: Latch::new(),
            packets: Mutex::new(Vec::new()),
        });
        let stream = stream_with(sink.clone());
        assert!(sink.stream.set(Arc::clone(&stream)).is_ok());
        stream.start();
        let mut socket = connect(&stream);
        socket.write_all(&frame_bytes(1, 1024, &[0x21])).unwrap();
        socket.flush().unwrap();
        stream.set_rate(Some(1024), 1, 0);
        assert!(sink.paused.await_for(Duration::from_secs(3)));
        std::thread::sleep(Duration::from_millis(100));
        assert!(sink.packets.lock().is_empty());
        assert_eq!(stream.queued_bytes(), 13);
        drop(socket);
        stream.close();
    }

    struct ReentrantCloseSink {
        stream: OnceLock<Arc<BufferedAudioStream>>,
        closed: Arc<Latch>,
    }

    impl MediaSink for ReentrantCloseSink {
        fn on_audio_rtp(&self, _id: &AudioStreamId, _format: &AudioFormat, _rtp: &[u8], _sample: u32) {
            if let Some(stream) = self.stream.get() {
                stream.close();
            }
            self.closed.count_down();
        }
    }

    #[test]
    fn close_during_delivery_completes_and_sets_output_cleanup_complete() {
        let sink = Arc::new(ReentrantCloseSink {
            stream: OnceLock::new(),
            closed: Latch::new(),
        });
        let stream = stream_with(sink.clone());
        assert!(sink.stream.set(Arc::clone(&stream)).is_ok());
        assert!(!stream.output_cleanup_complete());
        stream.start();
        let mut socket = connect(&stream);
        socket.write_all(&frame_bytes(1, 1024, &[0x21])).unwrap();
        socket.flush().unwrap();
        stream.set_rate(Some(1024), 1, 0);
        assert!(sink.closed.await_for(Duration::from_secs(3)));
        assert!(stream.output_cleanup_complete());
        assert!(stream.set_rate(Some(0), 1, 0).is_none());
        drop(socket);
        stream.close();
    }

    #[test]
    fn the_anchor_uses_the_1970_epoch_and_a_64_bit_fraction() {
        let ntp = ((2_208_988_800u64 + 131_959) << 32) | 0x8000_0000;
        let anchor = BufferedAudioStream::anchor_plist(0x1_0000_0010, ntp, 1);
        assert_eq!(anchor.get("rtpTime"), Some(&Value::Int(0x10)));
        assert_eq!(anchor.get("networkTimeSecs"), Some(&Value::Int(131_959)));
        assert_eq!(anchor.get("networkTimeFrac"), Some(&Value::UInt(1 << 63)));
        assert_eq!(anchor.get("rate"), Some(&Value::Int(1)));
    }

    #[test]
    fn timestamps_compare_across_the_wrap() {
        assert!(BufferedAudioStream::before(0xffff_ff00, 0x100));
        assert!(!BufferedAudioStream::before(0x100, 0xffff_ff00));
        assert!(BufferedAudioStream::before(1_000, 2_048));
        assert!(!BufferedAudioStream::before(2_048, 2_048));
    }

    #[test]
    fn set_rate_starts_playback_from_its_time_and_pauses_and_flushes_stop_the_output() {
        let sink = Arc::new(RecordingSink::default());
        let stream = stream_with(sink.clone());
        stream.start();
        assert!(stream.anchor().is_none());
        let mut socket = connect(&stream);
        let mut data = Vec::new();
        for i in 0..4u64 {
            data.extend(frame_bytes(i as u16, 1_000 + i * 1_024, &[0x21, i as u8]));
        }
        socket.write_all(&data).unwrap();
        socket.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(sink.rtp.lock().is_empty());

        let now = (2_208_988_800u64 + 100) << 32;
        let anchor = stream.set_rate(Some(2_024), 1, now).unwrap();
        assert_eq!(anchor.get("rtpTime"), Some(&Value::Int(2_024)));
        assert_eq!(anchor.get("networkTimeSecs"), Some(&Value::Int(100)));
        assert_eq!(Some(anchor), stream.anchor());
        wait_for(|| sink.rtp.lock().len() == 3);
        assert_eq!(*sink.rtp.lock(), vec![2_024, 3_048, 4_072]);
        assert_eq!(sink.started.lock().len(), 1);

        let paused = stream.set_rate(None, 0, now).unwrap();
        assert_eq!(paused.get("rate"), Some(&Value::Int(0)));
        assert!(*sink.stopped.lock() >= 1);
        let feedback = stream.feedback(now, Some(&Value::Int(42)));
        assert_eq!(feedback.get("type"), Some(&Value::Int(103)));
        assert_eq!(feedback.get("sampleTime"), paused.get("rtpTime"));

        let stops_before_flush = *sink.stopped.lock();
        stream.flush(Some(9_000));
        assert!(*sink.stopped.lock() >= stops_before_flush);
        drop(socket);
        stream.close();
    }
}
