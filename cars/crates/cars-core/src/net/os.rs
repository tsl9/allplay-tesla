// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/TcpLiveness.kt) and ChairPlay (com/shilapi/xcertplay/network/TcpLiveness.kt).

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};

use super::{NetStack, ScopedAddress, TcpConn, TcpListen, UdpSock, canonical, scoped_remote};
use crate::NO_TIMEOUT_MILLIS;
use crate::time::{deadline_after_millis, nano_time, remaining_millis};

const ACCEPT_POLL_MILLIS: u64 = 10;
const RECEIVE_POLL_MILLIS: u64 = 100;
const LISTEN_BACKLOG: i32 = 50;
const KEEPALIVE_IDLE_SECONDS: u64 = 10;
const KEEPALIVE_INTERVAL_SECONDS: u64 = 3;
const KEEPALIVE_COUNT: u32 = 3;
#[cfg(target_os = "linux")]
const KEEPALIVE_DEADLINE_SECONDS: u64 = 20;

/// The operating system's sockets. Binding the unspecified IPv6 address (`[::]`) is dual-stack.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsNetStack;

impl OsNetStack {
    pub fn new() -> Self {
        Self
    }

    pub fn shared() -> Arc<dyn NetStack> {
        Arc::new(Self)
    }
}

fn closed_error() -> std::io::Error {
    std::io::Error::new(ErrorKind::NotConnected, "socket closed")
}

fn bound_socket(addr: SocketAddr, ty: Type, protocol: Protocol) -> std::io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), ty, Some(protocol))?;
    if addr.is_ipv6() && addr.ip().is_unspecified() {
        socket.set_only_v6(false)?;
    }
    if ty == Type::STREAM && cfg!(unix) {
        socket.set_reuse_address(true)?;
    }
    socket.bind(&addr.into())?;
    Ok(socket)
}

fn local_socket_addr(socket: &Socket) -> std::io::Result<SocketAddr> {
    socket
        .local_addr()?
        .as_socket()
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "not an internet socket"))
}

fn poll_slice_millis(deadline_nanos: u64, cap_millis: u64) -> u64 {
    remaining_millis(deadline_nanos).clamp(1, cap_millis)
}

impl NetStack for OsNetStack {
    fn tcp_listen(&self, addr: SocketAddr) -> std::io::Result<Box<dyn TcpListen>> {
        let socket = bound_socket(addr, Type::STREAM, Protocol::TCP)?;
        socket.listen(LISTEN_BACKLOG)?;
        socket.set_nonblocking(true)?;
        let local = canonical(local_socket_addr(&socket)?);
        Ok(Box::new(OsTcpListen {
            listener: Mutex::new(Some(socket.into())),
            closed: AtomicBool::new(false),
            local,
        }))
    }

    fn tcp_connect(
        &self,
        local: Option<ScopedAddress>,
        remote: SocketAddr,
        timeout_millis: u64,
    ) -> std::io::Result<Box<dyn TcpConn>> {
        let remote = scoped_remote(local, remote);
        let socket = Socket::new(Domain::for_address(remote), Type::STREAM, Some(Protocol::TCP))?;
        if let Some(local) = local {
            socket.bind(&local.socket_addr(0).into())?;
        }
        if timeout_millis == 0 || timeout_millis == NO_TIMEOUT_MILLIS {
            socket.connect(&remote.into())?;
        } else {
            socket.connect_timeout(&remote.into(), Duration::from_millis(timeout_millis))?;
        }
        Ok(Box::new(OsTcpConn::new(socket.into())))
    }

    fn udp_bind(&self, addr: SocketAddr) -> std::io::Result<Box<dyn UdpSock>> {
        let socket = bound_socket(addr, Type::DGRAM, Protocol::UDP)?;
        let local = local_socket_addr(&socket)?;
        Ok(Box::new(OsUdpSock {
            socket: RwLock::new(Some(Arc::new(socket.into()))),
            closed: AtomicBool::new(false),
            read_timeout: Mutex::new(None),
            local,
        }))
    }
}

struct OsTcpListen {
    listener: Mutex<Option<TcpListener>>,
    closed: AtomicBool,
    local: SocketAddr,
}

impl TcpListen for OsTcpListen {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        if self.closed.load(Ordering::Acquire) {
            return Err(closed_error());
        }
        Ok(self.local)
    }

    fn accept(&self, timeout_millis: u64) -> std::io::Result<Option<Box<dyn TcpConn>>> {
        let deadline = deadline_after_millis(timeout_millis);
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(closed_error());
            }
            let attempt = match self.listener.lock().as_ref() {
                Some(listener) => listener.accept(),
                None => return Err(closed_error()),
            };
            match attempt {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    return Ok(Some(Box::new(OsTcpConn::new(stream))));
                }
                Err(error) if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::ConnectionAborted) => {
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
            if timeout_millis != NO_TIMEOUT_MILLIS && nano_time() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(poll_slice_millis(deadline, ACCEPT_POLL_MILLIS)));
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        drop(self.listener.lock().take());
    }
}

struct OsTcpConn {
    stream: TcpStream,
    shut: AtomicBool,
}

impl OsTcpConn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            shut: AtomicBool::new(false),
        }
    }
}

impl TcpConn for OsTcpConn {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(canonical(self.stream.peer_addr()?))
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(canonical(self.stream.local_addr()?))
    }

    fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        match (&self.stream).read(buf) {
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                Err(std::io::Error::new(ErrorKind::TimedOut, "read timed out"))
            }
            result => result,
        }
    }

    fn write_all(&self, data: &[u8]) -> std::io::Result<()> {
        (&self.stream).write_all(data)
    }

    fn set_read_timeout_millis(&self, timeout_millis: Option<u64>) -> std::io::Result<()> {
        let timeout = timeout_millis.filter(|&millis| millis > 0).map(Duration::from_millis);
        self.stream.set_read_timeout(timeout)
    }

    fn set_nodelay(&self, on: bool) -> std::io::Result<()> {
        self.stream.set_nodelay(on)
    }

    /// With `on`, also applies TcpLiveness's timing: probes after 10 s idle, every 3 s, 3 misses, and a
    /// 20 s deadline (`TCP_USER_TIMEOUT`, Linux only; no equivalent exists in socket2 elsewhere). A system
    /// that refuses the timing keeps plain keep-alive, as the Kotlin does.
    fn set_keepalive(&self, on: bool) -> std::io::Result<()> {
        let socket = SockRef::from(&self.stream);
        socket.set_keepalive(on)?;
        if on {
            let timing = TcpKeepalive::new()
                .with_time(Duration::from_secs(KEEPALIVE_IDLE_SECONDS))
                .with_interval(Duration::from_secs(KEEPALIVE_INTERVAL_SECONDS))
                .with_retries(KEEPALIVE_COUNT);
            let _ = socket.set_tcp_keepalive(&timing);
            #[cfg(target_os = "linux")]
            let _ = socket.set_tcp_user_timeout(Some(Duration::from_secs(KEEPALIVE_DEADLINE_SECONDS)));
        }
        Ok(())
    }

    fn set_linger_zero(&self) -> std::io::Result<()> {
        SockRef::from(&self.stream).set_linger(Some(Duration::ZERO))
    }

    fn shutdown(&self) {
        if !self.shut.swap(true, Ordering::AcqRel) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
}

struct OsUdpSock {
    socket: RwLock<Option<Arc<UdpSocket>>>,
    closed: AtomicBool,
    read_timeout: Mutex<Option<Duration>>,
    local: SocketAddr,
}

impl OsUdpSock {
    fn current(&self) -> std::io::Result<Arc<UdpSocket>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(closed_error());
        }
        self.socket.read().clone().ok_or_else(closed_error)
    }

    fn set_timeout(&self, socket: &UdpSocket, millis: u64) -> std::io::Result<()> {
        let wanted = Some(Duration::from_millis(millis));
        let mut current = self.read_timeout.lock();
        if *current != wanted {
            socket.set_read_timeout(wanted)?;
            *current = wanted;
        }
        Ok(())
    }

    fn destination(&self, to: SocketAddr) -> SocketAddr {
        match (self.local, to) {
            (SocketAddr::V6(_), SocketAddr::V4(v4)) => {
                SocketAddr::V6(SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0))
            }
            _ => to,
        }
    }
}

impl UdpSock for OsUdpSock {
    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        if self.closed.load(Ordering::Acquire) {
            return Err(closed_error());
        }
        Ok(canonical(self.local))
    }

    fn recv_from(&self, buf: &mut [u8], timeout_millis: u64) -> std::io::Result<Option<(usize, SocketAddr)>> {
        let deadline = deadline_after_millis(timeout_millis);
        loop {
            let socket = self.current()?;
            let slice = if timeout_millis == NO_TIMEOUT_MILLIS {
                RECEIVE_POLL_MILLIS
            } else {
                poll_slice_millis(deadline, RECEIVE_POLL_MILLIS)
            };
            self.set_timeout(&socket, slice)?;
            match socket.recv_from(buf) {
                Ok((length, from)) => return Ok(Some((length, canonical(from)))),
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if timeout_millis != NO_TIMEOUT_MILLIS && nano_time() >= deadline {
                        if self.closed.load(Ordering::Acquire) {
                            return Err(closed_error());
                        }
                        return Ok(None);
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn send_to(&self, data: &[u8], to: SocketAddr) -> std::io::Result<usize> {
        self.current()?.send_to(data, self.destination(to))
    }

    fn set_recv_buffer_bytes(&self, bytes: usize) -> std::io::Result<usize> {
        let socket = self.current()?;
        let socket = SockRef::from(&*socket);
        socket.set_recv_buffer_size(bytes)?;
        socket.recv_buffer_size()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        drop(self.socket.write().take());
    }
}
