// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/MicrophonePacketizer.kt, com/shilapi/xcertplay/airplay/MicrophoneStart.kt).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cars_core::net::{NetStack, ScopedAddress};
use parking_lot::{Condvar, Mutex};

use crate::{AirPlayError, AudioCodecKind};

/// How one captured microphone stream encodes and seals its samples; where they go is its [MicrophoneUplink].
#[derive(Clone, PartialEq, Eq)]
pub struct MicrophoneConfig {
    pub audio_type: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub payload_type: i32,
    pub frame_millis: u32,
    pub key: Vec<u8>,
    pub codec: AudioCodecKind,
    pub bitrate: Option<u32>,
    /// The CarPlay clock of an Opus stream; capture and encoding stay at 48 kHz.
    pub opus_clock_rate: u32,
}

impl MicrophoneConfig {
    pub const OPUS_CAPTURE_RATE: u32 = 48_000;
    const OPUS_SAMPLES_PER_PACKET: u32 = 960;
    const OPUS_FRAME_MILLIS: u32 = 20;
    const PCM_FRAME_MILLIS: [u32; 3] = [20, 10, 5];
    /// A 1,500-byte link MTU less the 40-byte IPv6 and 8-byte UDP headers.
    const MAX_UDP_PAYLOAD: u32 = 1500 - 40 - 8;

    /// An LPCM stream with the defaults DiPlay's `MicrophoneConfig` uses; its host and port are the uplink's.
    pub fn new(
        audio_type: impl Into<String>,
        sample_rate: u32,
        channels: u16,
        payload_type: i32,
        frame_millis: u32,
        key: Vec<u8>,
    ) -> Self {
        Self {
            audio_type: audio_type.into(),
            sample_rate,
            channels,
            payload_type,
            frame_millis,
            key,
            codec: AudioCodecKind::Lpcm,
            bitrate: None,
            opus_clock_rate: Self::OPUS_CAPTURE_RATE,
        }
    }

    pub fn samples_per_packet(&self) -> u32 {
        if self.codec == AudioCodecKind::Opus {
            Self::OPUS_SAMPLES_PER_PACKET
        } else {
            (self.sample_rate.saturating_mul(self.frame_millis) / 1000).max(1)
        }
    }

    /// The clock the RTP timestamps count in: the Opus format's rate, or the PCM sample rate.
    pub fn rtp_clock_rate(&self) -> u32 {
        if self.codec == AudioCodecKind::Opus {
            self.opus_clock_rate
        } else {
            self.sample_rate
        }
    }

    /// How far each packet moves the RTP timestamp, on the negotiated clock.
    pub fn rtp_samples_per_packet(&self) -> u32 {
        if self.codec == AudioCodecKind::Opus {
            self.opus_clock_rate.saturating_mul(Self::OPUS_FRAME_MILLIS) / 1000
        } else {
            self.samples_per_packet()
        }
    }

    pub fn frame_bytes(&self) -> usize {
        (self.samples_per_packet() as usize)
            .saturating_mul(usize::from(self.channels))
            .saturating_mul(2)
    }

    /// The negotiated Opus format's rate: 48, 24 or 16 kHz; 48 kHz when no Opus bit is set.
    pub fn opus_clock_rate(format_bits: u64) -> u32 {
        if format_bits & 0x4000_0000 != 0 {
            48_000
        } else if format_bits & 0x2000_0000 != 0 {
            24_000
        } else if format_bits & 0x1000_0000 != 0 {
            16_000
        } else {
            Self::OPUS_CAPTURE_RATE
        }
    }

    /// Milliseconds of PCM per packet when the iPhone names no framesPerPacket: the longest of 20, 10 and 5 ms whose
    /// sealed packet still fits one 1,500-byte link MTU with its IPv6 and UDP headers. 20 ms of 48 kHz mono is a
    /// 1,956-byte packet that leaves as IP fragments, and over USB every such recording came out silent while 24 kHz
    /// Siri packets (996 bytes) worked. 48 kHz mono therefore sends 10 ms.
    pub fn pcm_frame_millis(sample_rate: u32, channels: u16) -> u32 {
        let fits = |millis: u32| {
            let samples = u64::from(sample_rate) * u64::from(millis) / 1000;
            let bytes = u64::from(MicrophonePacketizer::SEAL_OVERHEAD as u32) + samples * u64::from(channels) * 2;
            bytes <= u64::from(Self::MAX_UDP_PAYLOAD)
        };
        Self::PCM_FRAME_MILLIS
            .iter()
            .copied()
            .find(|millis| fits(*millis))
            .unwrap_or(Self::PCM_FRAME_MILLIS[2])
    }
}

impl std::fmt::Debug for MicrophoneConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicrophoneConfig")
            .field("audio_type", &self.audio_type)
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .field("payload_type", &self.payload_type)
            .field("frame_millis", &self.frame_millis)
            .field("key", &"<redacted>")
            .field("codec", &self.codec)
            .field("bitrate", &self.bitrate)
            .field("opus_clock_rate", &self.opus_clock_rate)
            .finish()
    }
}

/// Where one microphone stream's packets go: out of the network of the session that set the stream up, to the
/// iPhone's data port on that session's control peer. A link-local IPv6 peer keeps its zone, which the OS stack
/// needs to pick the interface; an IPv4 peer or one reached over the NCM stack sends unscoped.
#[derive(Clone)]
pub struct MicrophoneUplink {
    net: Arc<dyn NetStack>,
    destination: SocketAddr,
}

impl MicrophoneUplink {
    pub fn new(net: Arc<dyn NetStack>, peer: ScopedAddress, port: u16) -> Self {
        Self {
            net,
            destination: peer.socket_addr(port),
        }
    }

    pub fn net(&self) -> &Arc<dyn NetStack> {
        &self.net
    }

    pub fn destination(&self) -> SocketAddr {
        self.destination
    }
}

impl std::fmt::Debug for MicrophoneUplink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicrophoneUplink")
            .field("destination", &self.destination)
            .finish_non_exhaustive()
    }
}

/// Mutable RTP/ChaCha counters for one microphone uplink.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicrophoneCounters {
    pub sequence: u16,
    pub timestamp: u32,
    pub nonce: u64,
}

/// Seals one PCM microphone frame in the wired CarPlay RTP layout.
///
/// The 12-byte RTP header is clear; its timestamp and SSRC are authenticated as AAD. The packet
/// tail repeats the eight-byte little-endian nonce counter after the 16-byte Poly1305 tag.
pub struct MicrophonePacketizer;

impl MicrophonePacketizer {
    pub const RTP_HEADER_LEN: usize = 12;
    pub const TAG_LEN: usize = 16;
    pub const NONCE_LEN: usize = 8;
    /// Bytes a sealed packet adds to its samples: the RTP header, the Poly1305 tag and the nonce.
    pub const SEAL_OVERHEAD: usize = Self::RTP_HEADER_LEN + Self::TAG_LEN + Self::NONCE_LEN;

    pub fn seal_packet(
        key: &[u8],
        payload_type: i32,
        counters: &mut MicrophoneCounters,
        body: &[u8],
        samples: u32,
    ) -> Result<Vec<u8>, AirPlayError> {
        if key.len() != 32 {
            return Err(AirPlayError::Crypto(cars_crypto::CryptoError::InvalidKeyLength(
                key.len(),
            )));
        }
        let mut header = [0u8; Self::RTP_HEADER_LEN];
        header[0] = 0x80;
        header[1] = (payload_type & 0x7f) as u8;
        header[2..4].copy_from_slice(&counters.sequence.to_be_bytes());
        header[4..8].copy_from_slice(&counters.timestamp.to_be_bytes());

        let nonce = cars_crypto::nonce64(counters.nonce);
        let sealed = cars_crypto::chacha_seal(key, &nonce, body, &header[4..]);

        let mut packet = Vec::with_capacity(Self::RTP_HEADER_LEN + sealed.len() + Self::NONCE_LEN);
        packet.extend_from_slice(&header);
        packet.extend_from_slice(&sealed);
        packet.extend_from_slice(&counters.nonce.to_le_bytes());

        counters.sequence = counters.sequence.wrapping_add(1);
        counters.timestamp = counters.timestamp.wrapping_add(samples);
        counters.nonce = counters.nonce.wrapping_add(1);
        Ok(packet)
    }

    /// Captured PCM is little-endian; CarPlay's wired microphone payload is big-endian.
    pub fn to_wire_pcm(pcm_little_endian: &[u8]) -> Vec<u8> {
        let mut output = pcm_little_endian.to_vec();
        for pair in output.as_chunks_mut::<2>().0 {
            pair.swap(0, 1);
        }
        output
    }
}

struct SilentStartTimer {
    cancelled: Mutex<bool>,
    wakeup: Condvar,
}

impl SilentStartTimer {
    fn cancel(&self) {
        *self.cancelled.lock() = true;
        self.wakeup.notify_all();
    }

    fn wait(&self, delay_millis: u64) -> bool {
        let deadline = Instant::now().checked_add(Duration::from_millis(delay_millis));
        let mut cancelled = self.cancelled.lock();
        while !*cancelled {
            match deadline {
                Some(deadline) => {
                    if self.wakeup.wait_until(&mut cancelled, deadline).timed_out() {
                        break;
                    }
                }
                None => self.wakeup.wait(&mut cancelled),
            }
        }
        !*cancelled
    }
}

/// Starts one stream's microphone at most once: at the first downlink packet, or [`Self::SILENT_START_MILLIS`]
/// after SETUP when the iPhone asks for input but plays nothing. An app voice message opens a speech-recognition
/// stream without downlink audio, and capture waited for a packet that never came. Calls still wait for their
/// downlink: call capture uses the far-end audio as its echo reference.
pub struct MicrophoneStart {
    start: Box<dyn Fn() + Send + Sync>,
    claimed: AtomicBool,
    silent_start: Mutex<Option<Arc<SilentStartTimer>>>,
    #[cfg(test)]
    timer_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl MicrophoneStart {
    pub const SILENT_START_MILLIS: u64 = 500;

    pub fn new(start: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            start: Box::new(start),
            claimed: AtomicBool::new(false),
            silent_start: Mutex::new(None),
            #[cfg(test)]
            timer_thread: Mutex::new(None),
        })
    }

    pub fn starts_without_downlink(audio_type: &str) -> bool {
        audio_type != "telephony"
    }

    /// The first downlink packet arrived.
    pub fn on_downlink(&self) {
        let timer = self.silent_start.lock().clone();
        if let Some(timer) = timer {
            timer.cancel();
        }
        if self.claim() {
            (self.start)();
        }
    }

    /// Starts capture after `delay_millis` unless the downlink started it first. `while_current` runs the
    /// given start only while the stream still owns its microphone; the start returns true when it
    /// started capture.
    pub fn schedule_silent_start(
        self: &Arc<Self>,
        delay_millis: u64,
        while_current: impl FnOnce(&dyn Fn() -> bool) + Send + 'static,
    ) {
        let timer = Arc::new(SilentStartTimer {
            cancelled: Mutex::new(false),
            wakeup: Condvar::new(),
        });
        *self.silent_start.lock() = Some(timer.clone());
        let owner = self.clone();
        let spawned = std::thread::Builder::new()
            .name("airplay-microphone-start".to_owned())
            .spawn(move || {
                if !timer.wait(delay_millis) {
                    return;
                }
                while_current(&|| {
                    if owner.claim() {
                        (owner.start)();
                        true
                    } else {
                        false
                    }
                });
            });
        match spawned {
            Ok(_handle) => {
                #[cfg(test)]
                {
                    *self.timer_thread.lock() = Some(_handle);
                }
            }
            Err(error) => tracing::warn!("microphone silent start thread failed: {error}"),
        }
    }

    fn claim(&self) -> bool {
        self.claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[cfg(test)]
    fn drain(&self) {
        let handle = self.timer_thread.lock().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddrV6};
    use std::sync::atomic::AtomicUsize;

    use cars_core::net::OsNetStack;

    use super::*;

    #[test]
    fn an_uplink_keeps_a_link_local_peers_zone_and_sends_ipv4_unscoped() {
        let net: Arc<dyn NetStack> = OsNetStack::shared();
        let link_local = "fe80::1".parse().unwrap();
        let scoped = MicrophoneUplink::new(net.clone(), ScopedAddress::new(IpAddr::V6(link_local), 7), 50_000);
        assert_eq!(
            SocketAddr::V6(SocketAddrV6::new(link_local, 50_000, 0, 7)),
            scoped.destination()
        );
        let ncm = MicrophoneUplink::new(net.clone(), ScopedAddress::unscoped(IpAddr::V6(link_local)), 50_000);
        assert_eq!(
            SocketAddr::V6(SocketAddrV6::new(link_local, 50_000, 0, 0)),
            ncm.destination()
        );
        let ipv4 = MicrophoneUplink::new(
            net,
            ScopedAddress::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 7),
            50_001,
        );
        assert_eq!("192.0.2.1:50001".parse::<SocketAddr>().unwrap(), ipv4.destination());
        assert_eq!(
            "MicrophoneUplink { destination: [fe80::1%7]:50000, .. }",
            format!("{scoped:?}")
        );
    }

    fn config(codec: AudioCodecKind, sample_rate: u32, opus_clock_rate: u32) -> MicrophoneConfig {
        MicrophoneConfig {
            audio_type: "speechrecognition".to_owned(),
            sample_rate,
            channels: 1,
            payload_type: 100,
            frame_millis: 20,
            key: vec![0; 32],
            codec,
            bitrate: None,
            opus_clock_rate,
        }
    }

    #[test]
    fn new_uses_the_kotlin_defaults() {
        let config = MicrophoneConfig::new("speechrecognition", 16_000, 1, 100, 20, vec![0; 32]);
        assert_eq!(config.codec, AudioCodecKind::Lpcm);
        assert_eq!(config.bitrate, None);
        assert_eq!(config.opus_clock_rate, MicrophoneConfig::OPUS_CAPTURE_RATE);
    }

    fn test_key() -> Vec<u8> {
        (0..32u8).map(|index| index + 1).collect()
    }

    fn open(key: &[u8], packet: &[u8]) -> Vec<u8> {
        let sealed_end = packet.len() - MicrophonePacketizer::NONCE_LEN;
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&packet[sealed_end..]);
        cars_crypto::chacha_open(
            key,
            &nonce,
            &packet[MicrophonePacketizer::RTP_HEADER_LEN..sealed_end],
            &packet[4..MicrophonePacketizer::RTP_HEADER_LEN],
        )
        .unwrap()
    }

    #[test]
    fn packet_uses_rtp_header_and_input_key_aad() {
        let key = test_key();
        let mut counters = MicrophoneCounters::default();
        let body = [0x28, 0x01, 0x02, 0x03];

        let packet = MicrophonePacketizer::seal_packet(&key, 100, &mut counters, &body, 480).unwrap();

        assert_eq!(0x80, packet[0]);
        assert_eq!(100, packet[1]);
        assert_eq!(0, u16::from_be_bytes([packet[2], packet[3]]));
        assert_eq!(0, u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]));
        assert_eq!(body.to_vec(), open(&key, &packet));
        assert_eq!(1, counters.sequence);
        assert_eq!(480, counters.timestamp);
        assert_eq!(1, counters.nonce);
    }

    #[test]
    fn a_key_of_the_wrong_length_is_rejected() {
        let mut counters = MicrophoneCounters::default();
        assert!(MicrophonePacketizer::seal_packet(&[0; 16], 100, &mut counters, &[1], 1).is_err());
        assert_eq!(MicrophoneCounters::default(), counters);
    }

    #[test]
    fn pcm_is_converted_to_big_endian() {
        assert_eq!(
            vec![0x12, 0x34, 0x56, 0x78],
            MicrophonePacketizer::to_wire_pcm(&[0x34, 0x12, 0x78, 0x56])
        );
        assert_eq!(
            vec![0x02, 0x01, 0x03],
            MicrophonePacketizer::to_wire_pcm(&[0x01, 0x02, 0x03])
        );
    }

    #[test]
    fn opus_timestamps_count_in_the_clock_the_iphone_chose() {
        assert_eq!(24_000, MicrophoneConfig::opus_clock_rate(0x2000_0000));
        assert_eq!(48_000, MicrophoneConfig::opus_clock_rate(0x4000_0000));
        assert_eq!(16_000, MicrophoneConfig::opus_clock_rate(0x1000_0000));
        assert_eq!(48_000, MicrophoneConfig::opus_clock_rate(0));

        let siri = config(AudioCodecKind::Opus, 48_000, 24_000);
        assert_eq!(960, siri.samples_per_packet());
        assert_eq!(1920, siri.frame_bytes());
        assert_eq!(480, siri.rtp_samples_per_packet());
        assert_eq!(
            960,
            config(AudioCodecKind::Opus, 48_000, 48_000).rtp_samples_per_packet()
        );
        assert_eq!(
            320,
            config(AudioCodecKind::Lpcm, 16_000, 48_000).rtp_samples_per_packet()
        );
    }

    #[test]
    fn the_reported_microphone_clock_is_the_one_its_timestamps_count_in() {
        let wired_siri = config(AudioCodecKind::Lpcm, 24_000, 48_000);
        assert_eq!(24_000, wired_siri.rtp_clock_rate());
        assert_eq!(wired_siri.rtp_clock_rate() / 50, wired_siri.rtp_samples_per_packet());
        let wireless_siri = config(AudioCodecKind::Opus, 48_000, 24_000);
        assert_eq!(24_000, wireless_siri.rtp_clock_rate());
        assert_eq!(
            wireless_siri.rtp_clock_rate() / 50,
            wireless_siri.rtp_samples_per_packet()
        );
    }

    fn assert_packet_sequence(format: u64, expected_step: u32) {
        let stream = config(AudioCodecKind::Opus, 48_000, MicrophoneConfig::opus_clock_rate(format));
        assert_eq!(960, stream.samples_per_packet());
        assert_eq!(1920, stream.frame_bytes());
        let key = test_key();
        let mut counters = MicrophoneCounters::default();
        for index in 0..3u8 {
            let payload = [0xf8, index, 0x31, 0x42];
            let packet = MicrophonePacketizer::seal_packet(
                &key,
                stream.payload_type,
                &mut counters,
                &payload,
                stream.rtp_samples_per_packet(),
            )
            .unwrap();
            assert_eq!(u16::from(index), u16::from_be_bytes([packet[2], packet[3]]));
            assert_eq!(
                u32::from(index) * expected_step,
                u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]])
            );
            let nonce_start = packet.len() - MicrophonePacketizer::NONCE_LEN;
            let mut counter = [0u8; 8];
            counter.copy_from_slice(&packet[nonce_start..]);
            assert_eq!(u64::from(index), u64::from_le_bytes(counter));
            assert_eq!(payload.to_vec(), open(&key, &packet));
        }
        assert_eq!(3 * expected_step, counters.timestamp);
        assert_eq!(3, counters.sequence);
        assert_eq!(3, counters.nonce);
    }

    #[test]
    fn observed_siri_packets_use_480_ticks_without_changing_captured_samples_or_payload() {
        assert_packet_sequence(0x2000_0000, 480);
    }

    #[test]
    fn call_packets_and_formats_without_opus_bits_keep_the_standard_960_tick_clock() {
        for format in [0x4000_0000, 0, 0x6000_0000] {
            assert_packet_sequence(format, 960);
        }
    }

    #[test]
    fn opus_16_khz_packets_use_320_ticks() {
        assert_packet_sequence(0x1000_0000, 320);
    }

    #[test]
    fn pcm_packets_fit_one_link_mtu_with_their_ipv6_and_udp_headers() {
        assert_eq!(10, MicrophoneConfig::pcm_frame_millis(48_000, 1));
        assert_eq!(20, MicrophoneConfig::pcm_frame_millis(24_000, 1));
        assert_eq!(20, MicrophoneConfig::pcm_frame_millis(16_000, 1));
        assert_eq!(5, MicrophoneConfig::pcm_frame_millis(48_000, 2));

        for (sample_rate, channels) in [
            (48_000, 1),
            (48_000, 2),
            (44_100, 1),
            (24_000, 1),
            (16_000, 1),
            (8_000, 1),
        ] {
            let millis = MicrophoneConfig::pcm_frame_millis(sample_rate, channels);
            let mut pcm = config(AudioCodecKind::Lpcm, sample_rate, 48_000);
            pcm.channels = channels;
            pcm.frame_millis = millis;
            let packet = MicrophonePacketizer::seal_packet(
                &[0; 32],
                100,
                &mut MicrophoneCounters::default(),
                &vec![0; pcm.frame_bytes()],
                pcm.samples_per_packet(),
            )
            .unwrap();
            assert!(
                40 + 8 + packet.len() <= 1500,
                "{sample_rate} Hz x{channels}: {} bytes",
                packet.len()
            );
        }
        let mut pcm = config(AudioCodecKind::Lpcm, 48_000, 48_000);
        pcm.frame_millis = 10;
        assert_eq!(480, pcm.samples_per_packet());
    }

    fn counting_gate() -> (Arc<AtomicUsize>, Arc<MicrophoneStart>) {
        let starts = Arc::new(AtomicUsize::new(0));
        let counted = starts.clone();
        let gate = MicrophoneStart::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        (starts, gate)
    }

    #[test]
    fn a_voice_message_without_downlink_audio_starts_the_microphone_once() {
        let (starts, gate) = counting_gate();
        let started = Arc::new(Mutex::new(None));
        let recorded = started.clone();
        gate.schedule_silent_start(0, move |start_now| {
            *recorded.lock() = Some(start_now());
        });
        gate.drain();

        assert_eq!(Some(true), *started.lock());
        assert_eq!(1, starts.load(Ordering::SeqCst));
        gate.on_downlink();
        assert_eq!(1, starts.load(Ordering::SeqCst));
    }

    #[test]
    fn the_first_downlink_packet_starts_capture_and_cancels_the_silent_start() {
        let (starts, gate) = counting_gate();
        let checks = Arc::new(AtomicUsize::new(0));
        let counted = checks.clone();
        gate.schedule_silent_start(60_000, move |start_now| {
            counted.fetch_add(1, Ordering::SeqCst);
            start_now();
        });

        gate.on_downlink();
        gate.on_downlink();
        gate.drain();

        assert_eq!(1, starts.load(Ordering::SeqCst));
        assert_eq!(0, checks.load(Ordering::SeqCst));
    }

    #[test]
    fn a_stream_torn_down_before_the_delay_never_starts_late() {
        let (starts, gate) = counting_gate();
        gate.schedule_silent_start(0, |_start_now| {});
        gate.drain();

        assert_eq!(0, starts.load(Ordering::SeqCst));
    }

    #[test]
    fn a_silent_start_after_the_downlink_does_not_start_twice() {
        let (starts, gate) = counting_gate();
        gate.on_downlink();
        let started = Arc::new(Mutex::new(None));
        let recorded = started.clone();
        gate.schedule_silent_start(0, move |start_now| {
            *recorded.lock() = Some(start_now());
        });
        gate.drain();

        assert_eq!(Some(false), *started.lock());
        assert_eq!(1, starts.load(Ordering::SeqCst));
    }

    #[test]
    fn calls_wait_for_their_downlink_and_other_input_streams_do_not() {
        assert!(!MicrophoneStart::starts_without_downlink("telephony"));
        assert!(MicrophoneStart::starts_without_downlink("speechrecognition"));
        assert!(MicrophoneStart::starts_without_downlink("default"));
    }
}
