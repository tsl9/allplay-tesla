// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/NtpClock.kt).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cars_core::Closeable;
use cars_core::net::{NetStack, ScopedAddress, UdpSock};
use cars_core::time::{deadline_after_millis, nano_time, remaining_millis};
use parking_lot::{Condvar, Mutex};

use crate::AirPlayError;
use crate::java_math::java_round;

const PT_REQUEST: u8 = 210;
const PT_RESPONSE: u8 = 211;
const NTP_PACKET_BYTES: usize = 32;
const NTP_ORIGINATE_OFFSET: usize = 8;
const NTP_RECEIVE_OFFSET: usize = 16;
const NTP_TRANSMIT_OFFSET: usize = 24;
const REQUEST_INTERVAL_MS: u64 = 1_000;
const FAST_REQUEST_INTERVAL_MS: u64 = 100;
const FAST_REQUEST_COUNT: u32 = 30;
const RECEIVE_BUFFER_BYTES: usize = 2_048;
const RECEIVE_POLL_MILLIS: u64 = 100;
const STEP_THRESHOLD_SEC: f64 = 0.128;
const SLEW_GAIN: f64 = 1.0 / 8.0;
const DELAY_WINDOW: usize = 8;
const PICK_COUNT: i32 = 2;
const TWO32_DOUBLE: f64 = 4_294_967_296.0;
const NTP_EPOCH_OFFSET: u64 = 2_208_988_800;
const NANOS_PER_SECOND: u64 = 1_000_000_000;

pub struct NtpClock {
    shared: Arc<Shared>,
}

struct Shared {
    net: Arc<dyn NetStack>,
    running: AtomicBool,
    socket: Mutex<Option<Arc<dyn UdpSock>>>,
    peer: Mutex<Option<SocketAddr>>,
    clock: Mutex<ClockState>,
    pick: Mutex<PickState>,
    sync_changed: Condvar,
    sleep_lock: Mutex<()>,
    sleep_changed: Condvar,
    receiver: Mutex<Option<JoinHandle<()>>>,
    sender: Mutex<Option<JoinHandle<()>>>,
    fast_requests: AtomicU32,
}

struct ClockState {
    clock_offset_ns: i64,
    delays: [f64; DELAY_WINDOW],
    delay_index: usize,
    pending_t1: Option<u64>,
    synced: bool,
}

struct PickState {
    pick_count: i32,
    pick_rtt: f64,
    pick_offset: f64,
}

impl NtpClock {
    pub fn new(net: Arc<dyn NetStack>) -> Self {
        let now = nano_time() as i64;
        Self {
            shared: Arc::new(Shared {
                net,
                running: AtomicBool::new(false),
                socket: Mutex::new(None),
                peer: Mutex::new(None),
                clock: Mutex::new(ClockState {
                    clock_offset_ns: wall_clock_ntp_offset_ns(now),
                    delays: [f64::INFINITY; DELAY_WINDOW],
                    delay_index: 0,
                    pending_t1: None,
                    synced: false,
                }),
                pick: Mutex::new(PickState {
                    pick_count: PICK_COUNT,
                    pick_rtt: f64::INFINITY,
                    pick_offset: 0.0,
                }),
                sync_changed: Condvar::new(),
                sleep_lock: Mutex::new(()),
                sleep_changed: Condvar::new(),
                receiver: Mutex::new(None),
                sender: Mutex::new(None),
                fast_requests: AtomicU32::new(0),
            }),
        }
    }

    pub fn listen(&self) -> Result<u16, AirPlayError> {
        if self.shared.running.swap(true, Ordering::AcqRel) {
            return Err(AirPlayError::IllegalState("NtpClock is already running".into()));
        }
        let result = self.listen_bound();
        if result.is_err() {
            self.close();
        }
        result
    }

    fn listen_bound(&self) -> Result<u16, AirPlayError> {
        let bound = self
            .shared
            .net
            .udp_bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))?;
        let port = bound.local_addr()?.port();
        let socket: Arc<dyn UdpSock> = Arc::from(bound);
        *self.shared.socket.lock() = Some(socket);
        let shared = self.shared.clone();
        let receiver = std::thread::Builder::new()
            .name("airplay-ntp-rx".into())
            .spawn(move || run_receiver(&shared))?;
        *self.shared.receiver.lock() = Some(receiver);
        Ok(port)
    }

    /// The peer keeps its IPv6 zone so requests reach a link-local iPhone; responses still match on the IP alone.
    pub fn start(&self, peer_address: impl Into<ScopedAddress>, port: u16) -> Result<(), AirPlayError> {
        if port == 0 {
            return Err(AirPlayError::InvalidArgument("timing port must be positive".into()));
        }
        *self.shared.peer.lock() = Some(peer_address.into().socket_addr(port));
        let shared = self.shared.clone();
        let sender = std::thread::Builder::new()
            .name("airplay-ntp-tx".into())
            .spawn(move || run_sender(&shared))?;
        *self.shared.sender.lock() = Some(sender);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn peer(&self) -> Option<SocketAddr> {
        *self.shared.peer.lock()
    }

    #[cfg(test)]
    pub(crate) fn threads_finished(&self) -> bool {
        let finished =
            |thread: &Mutex<Option<JoinHandle<()>>>| thread.lock().as_ref().is_none_or(JoinHandle::is_finished);
        finished(&self.shared.receiver) && finished(&self.shared.sender)
    }

    pub fn started(&self) -> bool {
        self.shared.peer.lock().is_some()
    }

    pub fn await_synced(&self, timeout_millis: u64) -> bool {
        let deadline = deadline_after_millis(timeout_millis);
        let mut clock = self.shared.clock.lock();
        loop {
            if clock.synced {
                return true;
            }
            let left = remaining_millis(deadline);
            if left == 0 {
                return false;
            }
            self.shared
                .sync_changed
                .wait_for(&mut clock, Duration::from_millis(left.min(RECEIVE_POLL_MILLIS)));
        }
    }

    /// Now in the phone's synchronized clock domain, as an unsigned NTP64 value.
    pub fn synced_ntp(&self) -> u64 {
        synced_ntp(&self.shared)
    }

    pub fn close(&self) {
        self.shared.running.store(false, Ordering::Release);
        if let Some(socket) = self.shared.socket.lock().take() {
            socket.close();
        }
        self.shared.sleep_changed.notify_all();
    }
}

impl Closeable for NtpClock {
    fn close(&self) {
        NtpClock::close(self);
    }
}

impl Drop for NtpClock {
    fn drop(&mut self) {
        self.close();
    }
}

fn synced_ntp(shared: &Shared) -> u64 {
    let offset = shared.clock.lock().clock_offset_ns;
    ntp_from_nanos((nano_time() as i64).wrapping_add(offset))
}

fn current_socket(shared: &Shared) -> Option<Arc<dyn UdpSock>> {
    shared.socket.lock().clone()
}

fn run_sender(shared: &Shared) {
    while shared.running.load(Ordering::Acquire) {
        send_request(shared);
        interruptible_sleep(shared, next_request_delay_ms(shared));
    }
}

fn next_request_delay_ms(shared: &Shared) -> u64 {
    let synced = shared.clock.lock().synced;
    if !synced && shared.fast_requests.fetch_add(1, Ordering::Relaxed) < FAST_REQUEST_COUNT {
        FAST_REQUEST_INTERVAL_MS
    } else {
        REQUEST_INTERVAL_MS
    }
}

fn interruptible_sleep(shared: &Shared, timeout_millis: u64) {
    let deadline = deadline_after_millis(timeout_millis);
    let mut guard = shared.sleep_lock.lock();
    while shared.running.load(Ordering::Acquire) {
        let left = remaining_millis(deadline);
        if left == 0 {
            return;
        }
        shared
            .sleep_changed
            .wait_for(&mut guard, Duration::from_millis(left.min(RECEIVE_POLL_MILLIS)));
    }
}

fn send_request(shared: &Shared) {
    let Some(destination) = *shared.peer.lock() else {
        return;
    };
    let mut packet = [0u8; NTP_PACKET_BYTES];
    packet[0] = 0x80;
    packet[1] = PT_REQUEST;
    write_u16_be(&mut packet, 2, 7);
    let t1 = synced_ntp(shared);
    shared.clock.lock().pending_t1 = Some(t1);
    packet[NTP_TRANSMIT_OFFSET..NTP_PACKET_BYTES].copy_from_slice(&t1.to_be_bytes());
    if let Some(socket) = current_socket(shared) {
        let _ = socket.send_to(&packet, destination);
    }
}

fn run_receiver(shared: &Shared) {
    let mut buffer = [0u8; RECEIVE_BUFFER_BYTES];
    while shared.running.load(Ordering::Acquire) {
        let Some(socket) = current_socket(shared) else {
            return;
        };
        match socket.recv_from(&mut buffer, RECEIVE_POLL_MILLIS) {
            Ok(Some((length, source))) => {
                if length >= NTP_PACKET_BYTES {
                    let message = buffer[..length].to_vec();
                    if handle_message(shared, &message, source).is_err() {
                        return;
                    }
                }
            }
            Ok(None) => {}
            Err(_) if shared.running.load(Ordering::Acquire) => {}
            Err(_) => return,
        }
    }
}

fn handle_message(shared: &Shared, message: &[u8], source: SocketAddr) -> std::io::Result<()> {
    match message[1] {
        PT_REQUEST => respond_to_request(shared, message, source),
        PT_RESPONSE => {
            let matches_peer = shared
                .peer
                .lock()
                .is_some_and(|peer| canonical_ip(peer.ip()) == canonical_ip(source.ip()));
            if matches_peer {
                handle_response(shared, message);
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn respond_to_request(shared: &Shared, request: &[u8], source: SocketAddr) -> std::io::Result<()> {
    let mut response = [0u8; NTP_PACKET_BYTES];
    response[0] = 0x80;
    response[1] = PT_RESPONSE;
    write_u16_be(&mut response, 2, 7);
    response[NTP_ORIGINATE_OFFSET..NTP_RECEIVE_OFFSET].copy_from_slice(&request[NTP_TRANSMIT_OFFSET..NTP_PACKET_BYTES]);
    response[NTP_RECEIVE_OFFSET..NTP_TRANSMIT_OFFSET].copy_from_slice(&synced_ntp(shared).to_be_bytes());
    response[NTP_TRANSMIT_OFFSET..NTP_PACKET_BYTES].copy_from_slice(&synced_ntp(shared).to_be_bytes());
    if let Some(socket) = current_socket(shared) {
        socket.send_to(&response, source)?;
    }
    Ok(())
}

fn handle_response(shared: &Shared, response: &[u8]) {
    let t4 = synced_ntp(shared);
    let t1 = read_ntp(response, NTP_ORIGINATE_OFFSET);
    let t2 = read_ntp(response, NTP_RECEIVE_OFFSET);
    let t3 = read_ntp(response, NTP_TRANSMIT_OFFSET);

    {
        let mut clock = shared.clock.lock();
        if clock.pending_t1 != Some(t1) {
            return;
        }
        clock.pending_t1 = None;
    }

    let offset = ((signed_difference(t2, t1) + signed_difference(t3, t4)) as f64) * 0.5 / TWO32_DOUBLE;
    let rtt = (signed_difference(t4, t1) - signed_difference(t3, t2)) as f64 / TWO32_DOUBLE;
    if rtt < 0.0 {
        return;
    }

    let (selected_rtt, selected_offset) = {
        let mut pick = shared.pick.lock();
        if rtt < pick.pick_rtt {
            pick.pick_rtt = rtt;
            pick.pick_offset = offset;
        }
        pick.pick_count -= 1;
        if pick.pick_count > 0 {
            return;
        }
        let selected = (pick.pick_rtt, pick.pick_offset);
        pick.pick_count = PICK_COUNT;
        pick.pick_rtt = f64::INFINITY;
        selected
    };

    let stepped = {
        let mut clock = shared.clock.lock();
        let use_sample = clock.delays.iter().all(|&delay| selected_rtt <= delay);
        let delay_index = clock.delay_index;
        clock.delays[delay_index] = selected_rtt;
        clock.delay_index = (delay_index + 1) % DELAY_WINDOW;
        use_sample && apply_offset(&mut clock, selected_offset)
    };
    if stepped {
        shared.sync_changed.notify_all();
    }
}

fn apply_offset(clock: &mut ClockState, offset_sec: f64) -> bool {
    let stepping = !clock.synced || offset_sec.abs() > STEP_THRESHOLD_SEC;
    let applied = if stepping { offset_sec } else { offset_sec * SLEW_GAIN };
    clock.clock_offset_ns = clock.clock_offset_ns.wrapping_add(java_round(applied * 1e9));
    if stepping {
        clock.delays.fill(f64::INFINITY);
        clock.delay_index = 0;
        clock.pending_t1 = None;
        clock.synced = true;
    }
    stepping
}

fn signed_difference(left: u64, right: u64) -> i128 {
    left as i128 - right as i128
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

fn wall_clock_ntp_offset_ns(mono_ns: i64) -> i64 {
    let ntp_ns = ((ntp64_now() as u128 * NANOS_PER_SECOND as u128) >> 32) as u64;
    (ntp_ns as i64).wrapping_sub(mono_ns)
}

fn ntp64_now() -> u64 {
    let millis = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as f64,
        Err(error) => -(error.duration().as_millis() as f64),
    };
    let seconds = millis / 1000.0 + NTP_EPOCH_OFFSET as f64;
    let whole = seconds.floor();
    let fraction = ((seconds - whole) * TWO32_DOUBLE).floor();
    ((whole as i64 as u64) << 32) | (fraction as i64 as u64)
}

fn ntp_from_nanos(ns: i64) -> u64 {
    let seconds = ns.div_euclid(NANOS_PER_SECOND as i64);
    let nanos = ns.rem_euclid(NANOS_PER_SECOND as i64) as u64;
    ((seconds as u64) << 32) | ((nanos << 32) / NANOS_PER_SECOND)
}

fn read_ntp(value: &[u8], offset: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&value[offset..offset + 8]);
    u64::from_be_bytes(bytes)
}

fn write_u16_be(target: &mut [u8], offset: usize, value: u16) {
    target[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    use cars_core::net::OsNetStack;

    const ORIGINATE: usize = 8;
    const RECEIVE: usize = 16;
    const TRANSMIT: usize = 24;
    const SKEW: u64 = 3600u64 << 32;
    const PHONE_UNIX_SECONDS: u64 = 100_000;

    fn ipv6_loopback_available() -> bool {
        OsNetStack::shared()
            .tcp_listen(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0))
            .is_ok()
    }

    fn unix_seconds() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs())
    }

    fn skewed_response(request: &[u8]) -> [u8; NTP_PACKET_BYTES] {
        let mut t1 = [0u8; 8];
        t1.copy_from_slice(&request[TRANSMIT..TRANSMIT + 8]);
        let t1 = u64::from_be_bytes(t1);
        let stamp = t1.wrapping_add(SKEW).to_be_bytes();
        let mut response = [0u8; NTP_PACKET_BYTES];
        response[0] = 0x80;
        response[1] = PT_RESPONSE;
        response[ORIGINATE..ORIGINATE + 8].copy_from_slice(&t1.to_be_bytes());
        response[RECEIVE..RECEIVE + 8].copy_from_slice(&stamp);
        response[TRANSMIT..TRANSMIT + 8].copy_from_slice(&stamp);
        response
    }

    fn drift_seconds(ntp: &NtpClock) -> i64 {
        let synced = ntp.synced_ntp() >> 32;
        (synced as i128 - (unix_seconds() + NTP_EPOCH_OFFSET) as i128) as i64
    }

    fn run_exchange(reply_from: IpAddr) -> i64 {
        let iphone = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let net = OsNetStack::shared();
        let ntp = NtpClock::new(net.clone());
        let phone = net.udp_bind(SocketAddr::new(iphone, 0)).unwrap();
        let replier = net.udp_bind(SocketAddr::new(reply_from, 0)).unwrap();
        let port = ntp.listen().unwrap();
        ntp.start(iphone, phone.local_addr().unwrap().port()).unwrap();
        for _ in 0..2 {
            let mut request = [0u8; 64];
            let (length, _) = phone
                .recv_from(&mut request, 3000)
                .unwrap()
                .expect("timed out waiting for a timing request");
            assert!(length >= NTP_PACKET_BYTES);
            let response = skewed_response(&request[..NTP_PACKET_BYTES]);
            replier.send_to(&response, SocketAddr::new(reply_from, port)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(300));
        let drift = drift_seconds(&ntp);
        ntp.close();
        phone.close();
        replier.close();
        drift
    }

    #[test]
    fn a_strangers_response_cannot_move_the_clock() {
        if !ipv6_loopback_available() {
            return;
        }
        let drift = run_exchange(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(drift.abs() < 60, "clock skewed by a non-peer source: drift={drift}s");
    }

    #[test]
    fn the_phones_response_still_moves_the_clock() {
        if !ipv6_loopback_available() {
            return;
        }
        let drift = run_exchange(IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert!(drift > 3000, "clock did not follow the peer: drift={drift}s");
    }

    struct FakeTimingPeer {
        socket: Arc<dyn UdpSock>,
        request_times_ns: Arc<Mutex<Vec<u64>>>,
        answering: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl FakeTimingPeer {
        fn new(answering: bool) -> Self {
            let socket = OsNetStack::shared()
                .udp_bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .unwrap();
            let socket: Arc<dyn UdpSock> = Arc::from(socket);
            let start_ns = nano_time();
            let request_times_ns = Arc::new(Mutex::new(Vec::new()));
            let answering = Arc::new(AtomicBool::new(answering));
            let closed = Arc::new(AtomicBool::new(false));
            let thread = {
                let socket = socket.clone();
                let request_times_ns = request_times_ns.clone();
                let answering = answering.clone();
                let closed = closed.clone();
                std::thread::Builder::new()
                    .name("fake-timing-peer".into())
                    .spawn(move || serve_fake_timing_peer(socket, start_ns, request_times_ns, answering, closed))
                    .unwrap()
            };
            Self {
                socket,
                request_times_ns,
                answering,
                closed,
                thread: Some(thread),
            }
        }

        fn port(&self) -> u16 {
            self.socket.local_addr().unwrap().port()
        }

        fn await_requests(&self, count: usize, timeout_ms: u64) -> bool {
            let deadline = deadline_after_millis(timeout_ms);
            while self.request_times_ns.lock().len() < count && nano_time() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.request_times_ns.lock().len() >= count
        }

        fn gap_ms(&self, index: usize) -> u64 {
            let times = self.request_times_ns.lock();
            (times[index] - times[index - 1]) / 1_000_000
        }

        fn close(&mut self) {
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            self.socket.close();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for FakeTimingPeer {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn serve_fake_timing_peer(
        socket: Arc<dyn UdpSock>,
        start_ns: u64,
        request_times_ns: Arc<Mutex<Vec<u64>>>,
        answering: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
    ) {
        let mut buffer = [0u8; 64];
        while !closed.load(Ordering::Acquire) {
            let (length, source) = match socket.recv_from(&mut buffer, 100) {
                Ok(Some(received)) => received,
                Ok(None) => continue,
                Err(_) => return,
            };
            if length < NTP_PACKET_BYTES || buffer[1] != PT_REQUEST {
                continue;
            }
            request_times_ns.lock().push(nano_time());
            if !answering.load(Ordering::Acquire) {
                continue;
            }
            let now = fake_phone_ntp(start_ns).to_be_bytes();
            let mut response = [0u8; NTP_PACKET_BYTES];
            response[0] = 0x80;
            response[1] = PT_RESPONSE;
            write_u16_be(&mut response, 2, 7);
            response[NTP_ORIGINATE_OFFSET..NTP_RECEIVE_OFFSET]
                .copy_from_slice(&buffer[NTP_TRANSMIT_OFFSET..NTP_PACKET_BYTES]);
            response[NTP_RECEIVE_OFFSET..NTP_TRANSMIT_OFFSET].copy_from_slice(&now);
            response[NTP_TRANSMIT_OFFSET..NTP_PACKET_BYTES].copy_from_slice(&now);
            let _ = socket.send_to(&response, source);
        }
    }

    fn fake_phone_ntp(start_ns: u64) -> u64 {
        let elapsed = nano_time() - start_ns;
        let fraction = (elapsed % NANOS_PER_SECOND) * (1u64 << 32) / NANOS_PER_SECOND;
        ((PHONE_UNIX_SECONDS + NTP_EPOCH_OFFSET + elapsed / NANOS_PER_SECOND) << 32) + fraction
    }

    fn elapsed_ms(since: u64) -> u64 {
        (nano_time() - since) / 1_000_000
    }

    fn with_clock<T>(mut peer: FakeTimingPeer, block: impl FnOnce(&NtpClock, &FakeTimingPeer) -> T) -> T {
        let clock = NtpClock::new(OsNetStack::shared());
        clock.listen().unwrap();
        clock.start(IpAddr::V4(Ipv4Addr::LOCALHOST), peer.port()).unwrap();
        let result = block(&clock, &peer);
        clock.close();
        peer.close();
        result
    }

    #[test]
    fn waiting_for_the_sync_gives_up_after_its_timeout_when_the_iphone_does_not_answer() {
        with_clock(FakeTimingPeer::new(false), |clock, _| {
            let start = nano_time();
            assert!(!clock.await_synced(300));
            let waited = elapsed_ms(start);
            assert!((250..=1500).contains(&waited), "waited {waited} ms");
        });
    }

    #[test]
    fn a_clock_that_was_never_started_does_not_wait() {
        let clock = NtpClock::new(OsNetStack::shared());
        clock.listen().unwrap();
        assert!(!clock.started());
        let start = nano_time();
        assert!(!clock.await_synced(0));
        assert!(elapsed_ms(start) < 200);
        clock.close();
    }

    #[test]
    fn waiting_ends_soon_after_the_iphone_answers_on_the_iphones_clock() {
        with_clock(FakeTimingPeer::new(true), |clock, _| {
            assert!(clock.started());
            let start = nano_time();
            assert!(clock.await_synced(3000));
            let waited = elapsed_ms(start);
            assert!(waited < 700, "synced after {waited} ms");
            assert!(clock.await_synced(0));
            let seconds = (clock.synced_ntp() >> 32) as i64 - NTP_EPOCH_OFFSET as i64;
            assert!(
                (seconds - PHONE_UNIX_SECONDS as i64).abs() < 60,
                "clock reads {seconds}"
            );
        });
    }

    #[test]
    fn requests_come_every_100_ms_before_the_sync_and_every_second_after_it() {
        with_clock(FakeTimingPeer::new(false), |clock, peer| {
            assert!(peer.await_requests(3, 2000));
            assert!(peer.gap_ms(1) < 500, "gap {} ms", peer.gap_ms(1));
            peer.answering.store(true, Ordering::Release);
            assert!(clock.await_synced(3000));
            let synced = peer.request_times_ns.lock().len();
            assert!(peer.await_requests(synced + 2, 4000));
            assert!(peer.gap_ms(synced + 1) >= 800, "gap {} ms", peer.gap_ms(synced + 1));
        });
    }

    #[test]
    fn an_iphone_that_answers_none_of_the_fast_requests_is_asked_every_second_again() {
        with_clock(FakeTimingPeer::new(false), |_, peer| {
            assert!(peer.await_requests(32, 7000));
            assert!(peer.gap_ms(1) < 500, "gap {} ms", peer.gap_ms(1));
            assert!(peer.gap_ms(31) >= 800, "gap {} ms", peer.gap_ms(31));
        });
    }

    #[test]
    fn a_scoped_peer_keeps_its_zone_while_responses_match_on_the_ip_alone() {
        let peer = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let clock = NtpClock::new(OsNetStack::shared());
        clock.start(ScopedAddress::new(IpAddr::V6(peer), 7), 7010).unwrap();
        assert_eq!(
            clock.peer(),
            Some(SocketAddr::V6(std::net::SocketAddrV6::new(peer, 7010, 0, 7)))
        );

        let t1 = 0x0123_4567_89ab_cdefu64;
        let mut response = [0u8; NTP_PACKET_BYTES];
        response[1] = PT_RESPONSE;
        response[NTP_ORIGINATE_OFFSET..NTP_RECEIVE_OFFSET].copy_from_slice(&t1.to_be_bytes());
        clock.shared.clock.lock().pending_t1 = Some(t1);
        let stranger = SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 3)), 7010);
        handle_message(&clock.shared, &response, stranger).unwrap();
        assert_eq!(clock.shared.clock.lock().pending_t1, Some(t1));
        handle_message(&clock.shared, &response, SocketAddr::new(IpAddr::V6(peer), 7010)).unwrap();
        assert_eq!(clock.shared.clock.lock().pending_t1, None);
        clock.close();
        assert!(wait_threads_finished(&clock));
    }

    fn wait_threads_finished(clock: &NtpClock) -> bool {
        let start = nano_time();
        while elapsed_ms(start) < 300 {
            if clock.threads_finished() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        clock.threads_finished()
    }

    #[test]
    fn close_stops_both_threads_within_300_ms() {
        let peer = FakeTimingPeer::new(false);
        let clock = NtpClock::new(OsNetStack::shared());
        clock.listen().unwrap();
        clock.start(IpAddr::V4(Ipv4Addr::LOCALHOST), peer.port()).unwrap();
        assert!(peer.await_requests(1, 1000));
        let start = nano_time();
        clock.close();
        loop {
            let receiver_done = clock
                .shared
                .receiver
                .lock()
                .as_ref()
                .is_none_or(JoinHandle::is_finished);
            let sender_done = clock.shared.sender.lock().as_ref().is_none_or(JoinHandle::is_finished);
            if receiver_done && sender_done {
                break;
            }
            assert!(elapsed_ms(start) < 300, "threads still running after 300 ms");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
