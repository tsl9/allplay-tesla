// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/ScreenStream.kt, com/shilapi/xcertplay/airplay/AudioStream.kt, com/shilapi/xcertplay/airplay/IapTunnel.kt).

use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::time::Instant;

use cars_airplay::AirPlayError;
use cars_airplay::control_cipher::ControlCipher;
use cars_airplay::microphone::{MicrophoneCounters, MicrophonePacketizer};
use cars_airplay::screen_stream::ScreenCodec;
use cars_core::net::{TcpConn, UdpSock};
use cars_crypto::{CryptoError, chacha_seal, nonce64};

use super::{request_deadline, run_tcp_until};

const SCREEN_HEADER_LEN: usize = 128;
const SCREEN_MAX_BODY: usize = 8 * 1024 * 1024;
const MAX_AUDIO_DATAGRAM: usize = 4096;
const IAP_HEADER_LEN: usize = 32;
const IAP_MAX_PACKAGE: usize = 4 * 1024 * 1024;

/// Wraps H.264 decoder configuration bytes in the avcC box carried by a clear screen record.
pub fn build_screen_config(avcc: &[u8]) -> Result<Vec<u8>, AirPlayError> {
    let box_len = record_size(avcc, 8, SCREEN_MAX_BODY, "Screen configuration")?;
    let mut record = screen_header(box_len, 1, 0).to_vec();
    record.extend_from_slice(&box_len.to_be_bytes());
    record.extend_from_slice(b"avcC");
    record.extend_from_slice(avcc);
    Ok(record)
}

/// Seals one screen record. Frame bytes can be Annex B or four-byte length-prefixed NAL units.
/// The sender timestamp is an NTP 32.32 value.
pub fn build_screen_frame(key: &[u8], counter: u64, sender_ntp: u64, frame: &[u8]) -> Result<Vec<u8>, AirPlayError> {
    if key.len() != 32 {
        return Err(CryptoError::InvalidKeyLength(key.len()).into());
    }
    let body_len = record_size(frame, ScreenCodec::TAG_SIZE, SCREEN_MAX_BODY, "Screen frame")?;
    let header = screen_header(body_len, 0, sender_ntp);
    let sealed = chacha_seal(key, &nonce64(counter), frame, &header);
    let mut record = header.to_vec();
    record.extend_from_slice(&sealed);
    Ok(record)
}

fn screen_header(body_len: u32, opcode: u8, sender_ntp: u64) -> [u8; SCREEN_HEADER_LEN] {
    let mut header = [0; SCREEN_HEADER_LEN];
    header[..4].copy_from_slice(&body_len.to_le_bytes());
    header[4] = opcode;
    header[8..16].copy_from_slice(&sender_ntp.to_le_bytes());
    header
}

pub struct ScreenSender {
    conn: Box<dyn TcpConn>,
    key: Vec<u8>,
    counter: u64,
}

impl ScreenSender {
    pub(super) fn new(conn: Box<dyn TcpConn>, key: Vec<u8>) -> Self {
        Self { conn, key, counter: 0 }
    }

    pub fn send_config(&self, avcc: &[u8]) -> Result<(), AirPlayError> {
        write_record(self.conn.as_ref(), &build_screen_config(avcc)?)
    }

    pub fn send_frame(&mut self, sender_ntp: u64, frame: &[u8]) -> Result<(), AirPlayError> {
        let record = build_screen_frame(&self.key, self.counter, sender_ntp, frame)?;
        self.counter = self.counter.wrapping_add(1);
        write_record(self.conn.as_ref(), &record)
    }
}

impl Drop for ScreenSender {
    fn drop(&mut self) {
        self.conn.shutdown();
    }
}

/// Builds an audio datagram using the same RTP header, authenticated tail and nonce as the
/// microphone packetizer. The sample count advances the RTP clock for the next packet.
pub fn build_audio_packet(
    key: &[u8],
    payload_type: u8,
    counters: &mut MicrophoneCounters,
    payload: &[u8],
    samples: u32,
) -> Result<Vec<u8>, AirPlayError> {
    record_size(
        payload,
        MicrophonePacketizer::SEAL_OVERHEAD,
        MAX_AUDIO_DATAGRAM,
        "Audio datagram",
    )?;
    MicrophonePacketizer::seal_packet(key, i32::from(payload_type), counters, payload, samples)
}

pub struct AudioSender {
    socket: Box<dyn UdpSock>,
    destination: SocketAddr,
    key: Vec<u8>,
    stream_type: u8,
    counters: MicrophoneCounters,
}

impl AudioSender {
    pub(super) fn new(socket: Box<dyn UdpSock>, destination: SocketAddr, key: Vec<u8>, stream_type: u8) -> Self {
        Self {
            socket,
            destination,
            key,
            stream_type,
            counters: MicrophoneCounters::default(),
        }
    }

    pub fn send_packet(&mut self, payload: &[u8], samples: u32) -> Result<(), AirPlayError> {
        let mut next = self.counters;
        let packet = build_audio_packet(&self.key, self.stream_type, &mut next, payload, samples)?;
        // Each sealed packet consumes its nonce, including packets rejected by the socket.
        self.counters.nonce = next.nonce;
        let sent = self.socket.send_to(&packet, self.destination)?;
        if sent != packet.len() {
            return Err(Error::new(ErrorKind::WriteZero, "Incomplete audio datagram").into());
        }
        self.counters = next;
        Ok(())
    }
}

impl Drop for AudioSender {
    fn drop(&mut self) {
        self.socket.close();
    }
}

pub struct IapSender {
    conn: Box<dyn TcpConn>,
    cipher: ControlCipher,
}

impl IapSender {
    pub(super) fn new(conn: Box<dyn TcpConn>, key: Vec<u8>) -> Self {
        // This socket carries controller writes; receiver iAP replies arrive on the event channel.
        Self {
            conn,
            cipher: ControlCipher::new([0; 32], key),
        }
    }

    pub fn send_comm(&mut self, bytes: &[u8]) -> Result<(), AirPlayError> {
        let size = record_size(bytes, IAP_HEADER_LEN, IAP_MAX_PACKAGE, "iAP2 package")?;
        let mut package = vec![0; IAP_HEADER_LEN];
        package[..4].copy_from_slice(&size.to_be_bytes());
        package[16..20].copy_from_slice(b"comm");
        package.extend_from_slice(bytes);
        write_record(self.conn.as_ref(), &self.cipher.encrypt(&package))
    }
}

impl Drop for IapSender {
    fn drop(&mut self) {
        self.conn.shutdown();
    }
}

fn record_size(payload: &[u8], overhead: usize, max: usize, name: &str) -> Result<u32, AirPlayError> {
    payload
        .len()
        .checked_add(overhead)
        .filter(|&len| len <= max)
        .and_then(|len| u32::try_from(len).ok())
        .ok_or_else(|| AirPlayError::InvalidArgument(format!("{name} exceeds {max} bytes")))
}

fn write_record(conn: &dyn TcpConn, bytes: &[u8]) -> Result<(), AirPlayError> {
    write_record_until(conn, bytes, request_deadline())
}

pub(super) fn write_record_until(conn: &dyn TcpConn, bytes: &[u8], deadline: Instant) -> Result<(), AirPlayError> {
    run_tcp_until(conn, deadline, || Ok(conn.write_all(bytes)?)).inspect_err(|_| conn.shutdown())
}
