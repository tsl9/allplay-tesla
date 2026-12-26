//! Race-free multi-netns TCP listener for Tesla INFOZ Chromium namespaces.
//!
//! Never calls `setns(CLONE_NEWNET)` inside a multi-threaded Tokio worker.
//! Instead forks a tiny single-threaded child that calls `setns`, binds
//! `127.0.0.1:<port>`, and passes the listening FD back over an anonymous
//! `AF_UNIX` `SCM_RIGHTS` socketpair.

use std::ffi::CString;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::mpsc;

pub const BROWSER: &str = "/var/run/netns/chromium";

fn bind_loopback_raw(port: u16) -> io::Result<RawFd> {
    let fd = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    let rc = unsafe {
        libc::bind(
            fd,
            (&addr as *const libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err);
    }
    if unsafe { libc::listen(fd, 128) } != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err);
    }
    Ok(fd)
}

fn send_fd(sock: RawFd, fd_to_send: RawFd) -> bool {
    let mut byte = [1u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return false;
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::copy_nonoverlapping(
            &fd_to_send as *const RawFd as *const u8,
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<RawFd>(),
        );
        libc::sendmsg(sock, &msg, 0) == 1
    }
}

fn recv_fd(sock: RawFd) -> io::Result<OwnedFd> {
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
    let mut cmsg_buf = vec![0u8; cmsg_space];

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_space as _;

    let mut event = libc::pollfd { fd: sock, events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut event, 1, 2000) };
    if ready < 0 { return Err(io::Error::last_os_error()); }
    if ready == 0 { return Err(io::ErrorKind::TimedOut.into()); }
    let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT) };
    if n <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "netns child exited without returning listening socket",
        ));
    }
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null()
            || (*cmsg).cmsg_level != libc::SOL_SOCKET
            || (*cmsg).cmsg_type != libc::SCM_RIGHTS
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing SCM_RIGHTS control message",
            ));
        }
        let mut received: RawFd = -1;
        std::ptr::copy_nonoverlapping(
            libc::CMSG_DATA(cmsg),
            &mut received as *mut RawFd as *mut u8,
            std::mem::size_of::<RawFd>(),
        );
        if received < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid received fd"));
        }
        Ok(OwnedFd::from_raw_fd(received))
    }
}

/// Binds `127.0.0.1:<port>` inside `ns_path` via a single-threaded `fork()` helper.
pub fn bind_tcp_in_netns(ns_path: &str, port: u16) -> io::Result<StdTcpListener> {
    let c_path = CString::new(ns_path)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid netns path"))?;

    let mut fds = [-1 as RawFd; 2];
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(err);
    }

    if pid == 0 {
        // Single-threaded child process: safe to call setns(CLONE_NEWNET).
        unsafe { libc::close(fds[0]) };
        let ns_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if ns_fd < 0 {
            unsafe { libc::_exit(2) };
        }
        if unsafe { libc::setns(ns_fd, libc::CLONE_NEWNET) } != 0 {
            unsafe { libc::_exit(3) };
        }
        unsafe { libc::close(ns_fd) };
        let lfd = match bind_loopback_raw(port) {
            Ok(fd) => fd,
            Err(_) => unsafe { libc::_exit(4) },
        };
        let ok = send_fd(fds[1], lfd);
        unsafe {
            libc::close(lfd);
            libc::close(fds[1]);
            libc::_exit(if ok { 0 } else { 5 });
        }
    }

    // Parent process
    unsafe { libc::close(fds[1]) };
    let res = recv_fd(fds[0]);
    unsafe { libc::close(fds[0]) };
    let mut status: libc::c_int = 0;
    if res.is_err() { unsafe { libc::kill(pid, libc::SIGKILL); } }
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted { break; }
    }

    let owned = res?;
    let raw = owned.as_raw_fd();
    std::mem::forget(owned);
    Ok(unsafe { StdTcpListener::from_raw_fd(raw) })
}

/// Live netns attachment summary for `/api/status`.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct NetnsStatus {
    pub host_port: u16,
    pub attached_netns: Vec<String>,
}

/// The existing service launcher supplies the one browser-side listener.
/// No network-namespace changes in the unprivileged executor.
pub fn spawn_multi_netns_acceptor(
    port: u16,
    tx: mpsc::Sender<(tokio::net::TcpStream, SocketAddr)>,
    status: Arc<parking_lot::RwLock<NetnsStatus>>,
) -> io::Result<()> {
    let fd: i32 = std::env::var("CARPLAY_BROWSER_FD").ok()
        .and_then(|s| s.parse().ok()).filter(|n| *n >= 3)
        .ok_or(io::ErrorKind::InvalidInput)?;
    if unsafe {libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC)} < 0 {
        return Err(io::Error::last_os_error());
    }
    let sock = unsafe { StdTcpListener::from_raw_fd(fd) };
    if sock.local_addr()? != SocketAddr::from((Ipv4Addr::LOCALHOST,port)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    sock.set_nonblocking(true)?;
    let listener = TcpListener::from_std(sock)?;
    status.write().attached_netns = vec![BROWSER.to_string()];
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let _ = stream.set_nodelay(true);
                    if tx.send((stream, peer)).await.is_err() { break; }
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    });
    Ok(())
}
