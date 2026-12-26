// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/VideoSettingsChannel.kt).

use std::io::{Error, ErrorKind};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cars_core::net::{NetStack, ScopedAddress, TcpConn, TcpListen, accept_from};
use cars_core::{Closeable, Diag};
use cars_crypto::{chacha_open, chacha_seal, nonce64};
use parking_lot::Mutex;

const HEADER: usize = 32;
const TAG: usize = 16;
const MAX_PACKAGE: i32 = 8 * 1024 * 1024;
const READ_POLL_MILLIS: u64 = 100;

/// The "CarPlayVideo Settings App" data stream (type 130, `VideoInCar::SETTINGS_CHANNEL_UUID`) the iPhone
/// opens once video in car is declared; it tears the session down when this stream is refused. Framing
/// as the iAP tunnel: ChaCha20-Poly1305 frames with a 2-byte little-endian length, carrying packages
/// with a 32-byte header (size, 12-byte type such as "sync"/"rply", 4-byte command, 8-byte sequence
/// number) and a body. Each "sync" is answered with an empty "rply", as AirPlay data streams expect;
/// the bodies are not needed to play.
pub struct VideoSettingsChannel {
    read_key: Vec<u8>,
    write_key: Vec<u8>,
    expected_peer: IpAddr,
    log: Diag,
    closed: AtomicBool,
    server: Mutex<Option<Arc<dyn TcpListen>>>,
    socket: Mutex<Option<Arc<dyn TcpConn>>>,
}

impl VideoSettingsChannel {
    pub fn new(read_key: Vec<u8>, write_key: Vec<u8>, expected_peer: IpAddr, log: Diag) -> Arc<Self> {
        Arc::new(Self {
            read_key,
            write_key,
            expected_peer,
            log,
            closed: AtomicBool::new(false),
            server: Mutex::new(None),
            socket: Mutex::new(None),
        })
    }

    pub fn listen(
        self: &Arc<Self>,
        net: &dyn NetStack,
        bind_address: impl Into<ScopedAddress>,
    ) -> std::io::Result<u16> {
        let bound: Arc<dyn TcpListen> = Arc::from(net.tcp_listen(bind_address.into().socket_addr(0))?);
        let port = bound.local_addr()?.port();
        *self.server.lock() = Some(bound.clone());
        let channel = self.clone();
        std::thread::Builder::new()
            .name("diplay-video-settings".to_owned())
            .spawn(move || channel.accept(bound.as_ref()))?;
        Ok(port)
    }

    fn accept(&self, bound: &dyn TcpListen) {
        let outcome = self.accept_and_serve(bound);
        if let Err(error) = outcome
            && !self.closed.load(Ordering::SeqCst)
        {
            (self.log)(&format!("video settings channel ended: {error}"));
        }
        self.close();
    }

    fn accept_and_serve(&self, bound: &dyn TcpListen) -> std::io::Result<()> {
        let accepted = accept_from(bound, self.expected_peer, &self.closed, &|_| {
            (self.log)("video settings channel rejected sender outside the control session");
        })?;
        let accepted: Arc<dyn TcpConn> = Arc::from(accepted);
        *self.socket.lock() = Some(accepted.clone());
        if self.closed.load(Ordering::SeqCst) {
            accepted.shutdown();
            return Ok(());
        }
        (self.log)("video settings channel connected");
        self.run(accepted.as_ref())
    }

    fn run(&self, sock: &dyn TcpConn) -> std::io::Result<()> {
        sock.set_read_timeout_millis(Some(READ_POLL_MILLIS))?;
        let mut buffer = vec![0u8; 16 * 1024];
        let mut ciphertext: Vec<u8> = Vec::new();
        let mut plaintext: Vec<u8> = Vec::new();
        let mut read_counter = 0u64;
        let mut write_counter = 0u64;
        while !self.closed.load(Ordering::SeqCst) {
            let read = match sock.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => continue,
                Err(error) => return Err(error),
            };
            ciphertext.extend_from_slice(&buffer[..read]);
            let mut offset = 0usize;
            while ciphertext.len() - offset >= 2 {
                let length = usize::from(ciphertext[offset]) | (usize::from(ciphertext[offset + 1]) << 8);
                let frame = 2 + length + TAG;
                if ciphertext.len() - offset < frame {
                    break;
                }
                let aad = &ciphertext[offset..offset + 2];
                let opened = chacha_open(
                    &self.read_key,
                    &nonce64(read_counter),
                    &ciphertext[offset + 2..offset + frame],
                    aad,
                )
                .map_err(|error| Error::other(error.to_string()))?;
                read_counter += 1;
                plaintext.extend_from_slice(&opened);
                offset += frame;
            }
            ciphertext.drain(..offset);
            self.handle_packages(&mut plaintext, sock, &mut write_counter)?;
        }
        Ok(())
    }

    fn handle_packages(
        &self,
        buffer: &mut Vec<u8>,
        sock: &dyn TcpConn,
        write_counter: &mut u64,
    ) -> std::io::Result<()> {
        let mut offset = 0usize;
        while buffer.len() - offset >= HEADER {
            let size = i32::from_be_bytes([
                buffer[offset],
                buffer[offset + 1],
                buffer[offset + 2],
                buffer[offset + 3],
            ]);
            if size < HEADER as i32 || size > MAX_PACKAGE {
                return Err(Error::other(format!("bad package size {size}")));
            }
            let size = size as usize;
            if buffer.len() - offset < size {
                break;
            }
            if ascii_type(&buffer[offset + 4..offset + 16]) == b"sync" {
                let mut seq = [0u8; 8];
                seq.copy_from_slice(&buffer[offset + 20..offset + 28]);
                self.reply(sock, &seq, write_counter)?;
            }
            offset += size;
        }
        buffer.drain(..offset);
        Ok(())
    }

    fn reply(&self, sock: &dyn TcpConn, seq: &[u8; 8], write_counter: &mut u64) -> std::io::Result<()> {
        let mut header = [0u8; HEADER];
        header[3] = HEADER as u8;
        header[4..8].copy_from_slice(b"rply");
        header[20..28].copy_from_slice(seq);
        let aad = [(HEADER & 0xff) as u8, (HEADER >> 8) as u8];
        let sealed = chacha_seal(&self.write_key, &nonce64(*write_counter), &header, &aad);
        *write_counter += 1;
        let mut out = Vec::with_capacity(aad.len() + sealed.len());
        out.extend_from_slice(&aad);
        out.extend_from_slice(&sealed);
        sock.write_all(&out)
    }
}

impl Closeable for VideoSettingsChannel {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let socket = self.socket.lock().take();
        if let Some(socket) = socket {
            socket.shutdown();
        }
        let server = self.server.lock().take();
        if let Some(server) = server {
            server.close();
        }
    }
}

fn ascii_type(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|byte| *byte != 0).map_or(0, |last| last + 1);
    &bytes[..end]
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpStream};
    use std::time::Duration;

    use cars_core::net::OsNetStack;

    use super::*;

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn logs() -> (Arc<Mutex<Vec<String>>>, Diag) {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let log: Diag = Arc::new(move |message: &str| sink.lock().push(message.to_owned()));
        (logs, log)
    }

    #[test]
    fn a_strangers_bad_frame_does_not_end_the_channel() {
        let (logs, log) = logs();
        let channel = VideoSettingsChannel::new(vec![1; 32], vec![2; 32], IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), log);
        let port = channel.listen(&OsNetStack, LOOPBACK).unwrap();
        {
            let mut stranger = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            let mut frame = vec![32u8, 0];
            frame.extend(std::iter::repeat_n(9u8, 32 + 16));
            let _ = stranger.write_all(&frame);
            let _ = stranger.flush();
            std::thread::sleep(Duration::from_millis(700));
        }
        let seen = logs.lock().clone();
        assert!(
            seen.iter().all(|line| !line.contains("ended")),
            "stranger ended the channel: {seen:?}"
        );
        channel.close();
    }

    #[test]
    fn the_control_peers_sync_is_answered() {
        let (_logs, log) = logs();
        let read_key = vec![1u8; 32];
        let write_key = vec![2u8; 32];
        let channel = VideoSettingsChannel::new(read_key.clone(), write_key.clone(), LOOPBACK, log);
        let port = channel.listen(&OsNetStack, LOOPBACK).unwrap();
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut sync = [0u8; 32];
        sync[3] = 32;
        sync[4..8].copy_from_slice(b"sync");
        let aad = [32u8, 0];
        let mut frame = aad.to_vec();
        frame.extend(chacha_seal(&read_key, &nonce64(0), &sync, &aad));
        socket.write_all(&frame).unwrap();
        socket.flush().unwrap();
        let mut reply = [0u8; 2 + 32 + 16];
        socket.read_exact(&mut reply).unwrap();
        let plain = chacha_open(&write_key, &nonce64(0), &reply[2..], &reply[..2]).unwrap();
        assert_eq!(&plain[4..8], b"rply");
        channel.close();
    }
}
