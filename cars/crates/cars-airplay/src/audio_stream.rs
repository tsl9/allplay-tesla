// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/AudioStream.kt).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cars_core::bytes::to_hex_string;
use cars_core::net::{NetStack, UdpSock};
use cars_core::{Closeable, Diag};
use parking_lot::Mutex;

use crate::{AirPlayError, MicrophoneConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioCodecKind {
    AacLc,
    Opus,
    Lpcm,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub codec: AudioCodecKind,
    pub sample_rate: u32,
    pub channels: u16,
    pub payload_type: i32,
    pub audio_type: String,
    /// The rate of the stream's RTP timestamps. Opus always decodes at 48 kHz, but audioFormat 0x10000000
    /// and 0x20000000 count at 16 and 24 kHz.
    pub rtp_clock_rate: u32,
}

impl AudioFormat {
    /// The Kotlin defaults: audio type "media", RTP clock at the sample rate.
    pub fn new(codec: AudioCodecKind, sample_rate: u32, channels: u16, payload_type: i32) -> Self {
        Self {
            codec,
            sample_rate,
            channels,
            payload_type,
            audio_type: "media".to_owned(),
            rtp_clock_rate: sample_rate,
        }
    }
}

const DATAGRAM_BYTES: usize = 4_096;
const AUDIO_RECEIVE_BUFFER_BYTES: usize = 512 * 1024;
const RTP_HEADER_LEN: usize = 12;
const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 8;
const TAIL_LEN: usize = TAG_LEN + NONCE_LEN;
const FIRST_PACKET_LOG_COUNT: u32 = 3;
const PACKET_LOG_INTERVAL: u32 = 100;
const RECEIVE_POLL_MILLIS: u64 = 100;

pub trait AudioStreamListener: Send + Sync {
    fn on_started(&self, _first_sample: u32) {}
    fn on_rtp(&self, _rtp: &[u8], _sample: u32) {}
    fn on_packet(&self, _wire: &[u8], _rtp: Option<&[u8]>, _sample: Option<u32>, _error: Option<&AirPlayError>) {}
}

struct Shared {
    key: Vec<u8>,
    stream_type: i32,
    on_diagnostic: Diag,
    closed: AtomicBool,
    received_packets: AtomicU32,
    decrypted_packets: AtomicU32,
    authentication_failures: AtomicU32,
}

#[derive(Default)]
struct Sockets {
    data: Option<Arc<dyn UdpSock>>,
    control: Option<Arc<dyn UdpSock>>,
}

/// Binds the RTP data and RTCP control UDP ports for one CarPlay audio stream.
///
/// Wire layout follows LIVI `livi_audio_stream`: one RTP packet per datagram, a 12-byte header,
/// ciphertext, a 16-byte tag, then an 8-byte little-endian nonce. The header's last eight bytes
/// (timestamp + SSRC) are the AEAD associated data.
pub struct AudioStream {
    local: Option<IpAddr>,
    net: Arc<dyn NetStack>,
    shared: Arc<Shared>,
    sockets: Mutex<Sockets>,
}

impl AudioStream {
    pub fn new(net: Arc<dyn NetStack>, key: Vec<u8>, stream_type: i32, on_diagnostic: Diag) -> Self {
        Self {
            net,
            local: None,
            shared: Arc::new(Shared {
                key,
                stream_type,
                on_diagnostic,
                closed: AtomicBool::new(false),
                received_packets: AtomicU32::new(0),
                decrypted_packets: AtomicU32::new(0),
                authentication_failures: AtomicU32::new(0),
            }),
            sockets: Mutex::new(Sockets::default()),
        }
    }

    /// Returns the data and control ports.
    pub fn listen(&self, listener: Arc<dyn AudioStreamListener>) -> std::io::Result<(u16, u16)> {
        let data: Arc<dyn UdpSock> = Arc::from(self.bind_any_port()?);
        let actual = data.set_recv_buffer_bytes(AUDIO_RECEIVE_BUFFER_BYTES).unwrap_or(0);
        (self.shared.on_diagnostic)(&format!(
            "Audio UDP receive buffer type={} original=unknown requested={AUDIO_RECEIVE_BUFFER_BYTES} actual={actual}",
            self.shared.stream_type
        ));
        let control: Arc<dyn UdpSock> = Arc::from(self.bind_any_port()?);
        let ports = (data.local_addr()?.port(), control.local_addr()?.port());
        {
            let mut sockets = self.sockets.lock();
            sockets.data = Some(data.clone());
            sockets.control = Some(control.clone());
        }
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("airplay-audio-rx".to_owned())
            .spawn(move || run_data(&shared, data.as_ref(), listener.as_ref()))?;
        let shared = self.shared.clone();
        std::thread::Builder::new()
            .name("airplay-rtcp-rx".to_owned())
            .spawn(move || run_control(&shared, control.as_ref()))?;
        Ok(ports)
    }

    pub fn close(&self) {
        if self.shared.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let (data, control) = {
            let mut sockets = self.sockets.lock();
            (sockets.data.take(), sockets.control.take())
        };
        if let Some(data) = data {
            data.close();
        }
        if let Some(control) = control {
            control.close();
        }
    }

    pub(crate) fn on_interface(mut self, address: Option<SocketAddr>) -> Self {
        self.local = address.map(|a| a.ip().to_canonical());
        self
    }

    fn bind_any_port(&self) -> std::io::Result<Box<dyn UdpSock>> {
        // Four simultaneous RTP/RTCP pairs on the dedicated AP only. Keep other transports unchanged.
        if let Some(ip) = self.local.filter(|a| *a == IpAddr::from([192,168,22,2])) {
            for port in 7020..=7027 {
                match self.net.udp_bind(SocketAddr::new(ip,port)) {
                    Err(e) if e.kind()==std::io::ErrorKind::AddrInUse => continue,
                    result => return result,
                }
            }
            return Err(std::io::ErrorKind::AddrInUse.into());
        }
        self.net.udp_bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0))
    }
}

impl Closeable for AudioStream {
    fn close(&self) {
        AudioStream::close(self);
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.close();
    }
}

fn read_u32_be(source: &[u8], offset: usize) -> Option<u32> {
    let bytes = source.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn run_data(shared: &Shared, socket: &dyn UdpSock, listener: &dyn AudioStreamListener) {
    let mut buffer = [0u8; DATAGRAM_BYTES];
    let mut started = false;
    while !shared.closed.load(Ordering::Acquire) {
        let length = match socket.recv_from(&mut buffer, RECEIVE_POLL_MILLIS) {
            Ok(Some((length, _from))) => length,
            Ok(None) => continue,
            Err(_) => {
                if shared.closed.load(Ordering::Acquire) {
                    return;
                }
                continue;
            }
        };
        let wire = &buffer[..length.min(DATAGRAM_BYTES)];
        let packet_number = shared.received_packets.fetch_add(1, Ordering::AcqRel) + 1;
        if wire.len() < RTP_HEADER_LEN + TAIL_LEN {
            if packet_number == 1 {
                tracing::warn!(
                    "audio stream type={} short packet bytes={}",
                    shared.stream_type,
                    wire.len()
                );
            }
            let error = AirPlayError::Io(std::io::Error::other("audio packet shorter than RTP header plus tail"));
            listener.on_packet(wire, None, None, Some(&error));
            continue;
        }

        let sealed_end = wire.len() - NONCE_LEN;
        let aad = &wire[4..RTP_HEADER_LEN];
        let sealed = &wire[RTP_HEADER_LEN..sealed_end];
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&wire[sealed_end..]);
        let Some(sample) = read_u32_be(wire, 4) else {
            continue;
        };

        let payload = match cars_crypto::chacha_open(&shared.key, &nonce, sealed, aad) {
            Ok(payload) => payload,
            Err(error) => {
                let failure_number = shared.authentication_failures.fetch_add(1, Ordering::AcqRel) + 1;
                if failure_number == 1 {
                    tracing::warn!(
                        "audio stream type={} first decrypt failure wire={}: {error}",
                        shared.stream_type,
                        to_hex_string(wire)
                    );
                }
                listener.on_packet(wire, None, Some(sample), Some(&AirPlayError::Crypto(error)));
                continue;
            }
        };
        let mut rtp = Vec::with_capacity(RTP_HEADER_LEN + payload.len());
        rtp.extend_from_slice(&wire[..RTP_HEADER_LEN]);
        rtp.extend_from_slice(&payload);
        let decrypted_number = shared.decrypted_packets.fetch_add(1, Ordering::AcqRel) + 1;
        if decrypted_number <= FIRST_PACKET_LOG_COUNT {
            tracing::info!(
                "audio stream type={} packet={decrypted_number} sample={sample} wireBytes={} payloadBytes={} payloadHead={}",
                shared.stream_type,
                wire.len(),
                payload.len(),
                to_hex_string(&payload[..payload.len().min(16)])
            );
        } else if decrypted_number.is_multiple_of(PACKET_LOG_INTERVAL) {
            tracing::info!(
                "audio stream type={} decrypted={decrypted_number} authFailures={}",
                shared.stream_type,
                shared.authentication_failures.load(Ordering::Acquire)
            );
        }
        listener.on_packet(wire, Some(&rtp), Some(sample), None);
        if !started {
            started = true;
            listener.on_started(sample);
        }
        listener.on_rtp(&rtp, sample);
    }
}

fn run_control(shared: &Shared, socket: &dyn UdpSock) {
    let mut buffer = [0u8; DATAGRAM_BYTES];
    while !shared.closed.load(Ordering::Acquire) {
        if socket.recv_from(&mut buffer, RECEIVE_POLL_MILLIS).is_err() && shared.closed.load(Ordering::Acquire) {
            return;
        }
    }
}

/// Maps the phone's negotiated audioFormat bits to a decode/render format.
pub struct AudioStreamCodec;

impl AudioStreamCodec {
    const AAC_LC_44K_STEREO: u64 = 0x40_0000;
    const AAC_LC_48K_STEREO: u64 = 0x80_0000;
    const OPUS_MONO: u64 = 0x1000_0000 | 0x2000_0000 | 0x4000_0000;

    pub fn from_format_bits(bits: u64, payload_type: i32, audio_type: &str) -> AudioFormat {
        let is_aac_lc = bits & (Self::AAC_LC_44K_STEREO | Self::AAC_LC_48K_STEREO) != 0;
        let is_opus = bits & Self::OPUS_MONO != 0;
        let audio_type = audio_type.to_owned();
        if is_opus {
            AudioFormat {
                codec: AudioCodecKind::Opus,
                sample_rate: 48_000,
                channels: 1,
                payload_type,
                audio_type,
                rtp_clock_rate: MicrophoneConfig::opus_clock_rate(bits),
            }
        } else if is_aac_lc {
            let sample_rate = if bits & Self::AAC_LC_48K_STEREO != 0 {
                48_000
            } else {
                44_100
            };
            AudioFormat {
                audio_type,
                ..AudioFormat::new(AudioCodecKind::AacLc, sample_rate, 2, payload_type)
            }
        } else {
            let (sample_rate, channels) = Self::pcm_format(bits).unwrap_or((44_100, 2));
            AudioFormat {
                audio_type,
                ..AudioFormat::new(AudioCodecKind::Lpcm, sample_rate, channels, payload_type)
            }
        }
    }

    fn pcm_format(bits: u64) -> Option<(u32, u16)> {
        match bits {
            0x4 => Some((8_000, 1)),
            0x8 => Some((8_000, 2)),
            0x10 => Some((16_000, 1)),
            0x20 => Some((16_000, 2)),
            0x40 => Some((24_000, 1)),
            0x80 => Some((24_000, 2)),
            0x100 => Some((32_000, 1)),
            0x200 => Some((32_000, 2)),
            0x400 => Some((44_100, 1)),
            0x800 => Some((44_100, 2)),
            0x4000 => Some((48_000, 1)),
            0x8000 => Some((48_000, 2)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;
    use std::time::Duration;

    use cars_core::net::OsNetStack;
    use cars_core::no_diag;
    use crossbeam_channel::{Receiver, Sender};

    use super::*;
    use crate::microphone::{MicrophoneCounters, MicrophonePacketizer};

    #[test]
    fn opus_decodes_at_48_khz_but_keeps_the_negotiated_rtp_clock() {
        for (bits, clock) in [(0x1000_0000, 16_000), (0x2000_0000, 24_000), (0x4000_0000, 48_000)] {
            let format = AudioStreamCodec::from_format_bits(bits, 100, "telephony");
            assert_eq!(AudioCodecKind::Opus, format.codec);
            assert_eq!(48_000, format.sample_rate);
            assert_eq!(clock, format.rtp_clock_rate);
        }
    }

    #[test]
    fn other_formats_count_at_their_sample_rate() {
        assert_eq!(
            48_000,
            AudioStreamCodec::from_format_bits(0x80_0000, 102, "media").rtp_clock_rate
        );
        assert_eq!(
            44_100,
            AudioStreamCodec::from_format_bits(0x40_0000, 102, "media").rtp_clock_rate
        );
        assert_eq!(
            16_000,
            AudioStreamCodec::from_format_bits(0x10, 100, "media").rtp_clock_rate
        );
    }

    #[test]
    fn format_bits_map_to_codec_rate_channels_and_audio_type() {
        let aac = AudioStreamCodec::from_format_bits(0x80_0000, 96, "alert");
        assert_eq!(
            (AudioCodecKind::AacLc, 48_000, 2, 96, "alert"),
            (
                aac.codec,
                aac.sample_rate,
                aac.channels,
                aac.payload_type,
                aac.audio_type.as_str()
            )
        );
        assert_eq!(
            44_100,
            AudioStreamCodec::from_format_bits(0x40_0000, 96, "media").sample_rate
        );
        let mono = AudioStreamCodec::from_format_bits(0x4000, 96, "media");
        assert_eq!(
            (AudioCodecKind::Lpcm, 48_000, 1),
            (mono.codec, mono.sample_rate, mono.channels)
        );
        let stereo = AudioStreamCodec::from_format_bits(0x8, 96, "media");
        assert_eq!((8_000, 2), (stereo.sample_rate, stereo.channels));
        let unknown = AudioStreamCodec::from_format_bits(0x1, 96, "media");
        assert_eq!(
            (AudioCodecKind::Lpcm, 44_100, 2),
            (unknown.codec, unknown.sample_rate, unknown.channels)
        );
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        Started(u32),
        Rtp(Vec<u8>, u32),
        Packet {
            wire: Vec<u8>,
            rtp: Option<Vec<u8>>,
            sample: Option<u32>,
            error: Option<String>,
        },
    }

    struct Recorder(Sender<Event>);

    impl AudioStreamListener for Recorder {
        fn on_started(&self, first_sample: u32) {
            let _ = self.0.send(Event::Started(first_sample));
        }

        fn on_rtp(&self, rtp: &[u8], sample: u32) {
            let _ = self.0.send(Event::Rtp(rtp.to_vec(), sample));
        }

        fn on_packet(&self, wire: &[u8], rtp: Option<&[u8]>, sample: Option<u32>, error: Option<&AirPlayError>) {
            let _ = self.0.send(Event::Packet {
                wire: wire.to_vec(),
                rtp: rtp.map(<[u8]>::to_vec),
                sample,
                error: error.map(ToString::to_string),
            });
        }
    }

    fn next(events: &Receiver<Event>) -> Event {
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn rtp_for(wire: &[u8], payload: &[u8]) -> Vec<u8> {
        [&wire[..RTP_HEADER_LEN], payload].concat()
    }

    #[test]
    fn a_sealed_datagram_reaches_the_listener_and_a_tampered_one_does_not_stop_the_stream() {
        let key = vec![7u8; 32];
        let stream = AudioStream::new(Arc::new(OsNetStack), key.clone(), 100, no_diag());
        let (sender, events) = crossbeam_channel::unbounded();
        let (data_port, control_port) = stream.listen(Arc::new(Recorder(sender))).unwrap();
        assert_ne!(0, data_port);
        assert_ne!(0, control_port);
        assert_ne!(data_port, control_port);

        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = ("127.0.0.1", data_port);
        let mut counters = MicrophoneCounters {
            timestamp: 960,
            ..MicrophoneCounters::default()
        };
        let payload = [0xaa, 0xbb, 0xcc, 0xdd, 0xee];

        let first = MicrophonePacketizer::seal_packet(&key, 96, &mut counters, &payload, 480).unwrap();
        phone.send_to(&first, target).unwrap();
        assert_eq!(
            Event::Packet {
                wire: first.clone(),
                rtp: Some(rtp_for(&first, &payload)),
                sample: Some(960),
                error: None
            },
            next(&events)
        );
        assert_eq!(Event::Started(960), next(&events));
        assert_eq!(Event::Rtp(rtp_for(&first, &payload), 960), next(&events));

        let mut tampered = MicrophonePacketizer::seal_packet(&key, 96, &mut counters, &payload, 480).unwrap();
        tampered[RTP_HEADER_LEN] ^= 0x01;
        phone.send_to(&tampered, target).unwrap();
        match next(&events) {
            Event::Packet {
                wire,
                rtp: None,
                sample: Some(1440),
                error: Some(message),
            } => {
                assert_eq!(tampered, wire);
                assert!(!message.is_empty());
            }
            other => panic!("unexpected event {other:?}"),
        }

        phone.send_to(&[0u8; 20], target).unwrap();
        match next(&events) {
            Event::Packet {
                wire,
                rtp: None,
                sample: None,
                error: Some(message),
            } => {
                assert_eq!(vec![0u8; 20], wire);
                assert_eq!("audio packet shorter than RTP header plus tail", message);
            }
            other => panic!("unexpected event {other:?}"),
        }

        let third = MicrophonePacketizer::seal_packet(&key, 96, &mut counters, &payload, 480).unwrap();
        phone.send_to(&third, target).unwrap();
        assert!(matches!(next(&events), Event::Packet { error: None, .. }));
        assert_eq!(Event::Rtp(rtp_for(&third, &payload), 1920), next(&events));

        stream.close();
        stream.close();
    }

    #[test]
    fn closing_stops_the_receive_threads_and_releases_the_ports() {
        let stream = AudioStream::new(Arc::new(OsNetStack), vec![0u8; 32], -1, no_diag());
        let (sender, events) = crossbeam_channel::unbounded();
        let (data_port, _) = stream.listen(Arc::new(Recorder(sender))).unwrap();
        stream.close();
        std::thread::sleep(Duration::from_millis(300));

        let phone = UdpSocket::bind("127.0.0.1:0").unwrap();
        let _ = phone.send_to(&[0u8; 64], ("127.0.0.1", data_port));
        assert!(events.recv_timeout(Duration::from_millis(300)).is_err());
    }
}
