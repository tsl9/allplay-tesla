//! One private IPv4 lease for the paired station. No default route, DNS or relaying.
//! The parent binds only the AP socket. All packet processing runs as bt.
use std::{io,net::UdpSocket,os::fd::{FromRawFd,OwnedFd},process::Stdio};
use tokio::process::{Child,Command};
const SERVER:[u8;4]=[192,168,22,2];
pub(crate) async fn launch()->io::Result<Child>{
    let sock=unsafe{
        let fd=libc::socket(libc::AF_INET,libc::SOCK_DGRAM|libc::SOCK_CLOEXEC,0);
        if fd<0{return Err(io::Error::last_os_error());}
        let socket=UdpSocket::from_raw_fd(fd);
        let name=c"wlan1".to_bytes_with_nul();
        let mut addr:libc::sockaddr_in=std::mem::zeroed();
        addr.sin_family=libc::AF_INET as _;
        addr.sin_port=67u16.to_be();
        if libc::setsockopt(fd,libc::SOL_SOCKET,libc::SO_BINDTODEVICE,name.as_ptr().cast(),name.len() as _)!=0 ||
           libc::bind(fd,(&addr as *const libc::sockaddr_in).cast(),size_of_val(&addr) as _)!=0{
            return Err(io::Error::last_os_error());
        }
        socket
    };
    sock.set_broadcast(true)?;
    Command::new("/sbin/chpst").args(["-u","bt"]).arg(std::env::current_exe()?).arg("--vehicle-lease")
        .stdin(Stdio::from(OwnedFd::from(sock))).kill_on_drop(true).spawn()
}
fn answer(b:&[u8],out:&mut [u8;300])->Option<u8>{
    if b.len()<244 || b[..4]!=[1,1,6,0] || b[24..28]!=[0;4] || b[236..240]!=[99,130,83,99] {return None;}
    let ip=[192,168,22,35+b[33]%63];
    let (mut opts,mut kind,mut wanted)=(&b[240..],0,None);
    loop {
        let (&k,tail)=opts.split_first()?;
        if k==255{break;}
        if k==0{opts=tail;continue;}
        let (&n,tail)=tail.split_first()?;
        let val=tail.get(..n as usize)?;
        opts=&tail[n as usize..];
        match k {
            53 if n==1=>kind=val[0],
            54 if val!=SERVER=>return None,
            50=>wanted=Some(val),
            _=>{}
        }
    }
    let reply=match kind{
        1=>2,
        3 if wanted.map_or(b[12..16]==ip,|a|a==ip)=>5,
        _=>return None
    };
    out.fill(0);
    out[..12].copy_from_slice(&b[..12]);out[0]=2;
    out[16..20].copy_from_slice(&ip);
    out[28..34].copy_from_slice(&b[28..34]);
    out[236..240].copy_from_slice(&b[236..240]);
    let opt=[53,1,reply,54,4,192,168,22,2,51,4,0,0,14,16,1,4,255,255,255,0,255];
    out[240..240+opt.len()].copy_from_slice(&opt);
    Some(reply)
}
pub(crate) fn run()->io::Result<()>{
    if unsafe{libc::geteuid()}==0{return Err(io::ErrorKind::PermissionDenied.into());}
    let initial=unsafe{libc::getppid()};
    if initial==1 || unsafe{libc::prctl(libc::PR_SET_PDEATHSIG,libc::SIGTERM)}<0 || unsafe{libc::getppid()}!=initial{
        return Err(io::ErrorKind::Interrupted.into());
    }
    use std::os::fd::AsFd;
    let s=UdpSocket::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    if s.local_addr()?.port()!=67 {return Err(io::ErrorKind::InvalidInput.into());}
    let (mut b,mut out)=([0;1536],[0;300]);
    let mut logged=false;
    loop {
        let (n,src)=s.recv_from(&mut b)?;
        if src.port()!=68 {continue;}
        if let Some(reply)=answer(&b[..n],&mut out) {
            let dst=if reply==5 && !src.ip().is_unspecified() && b[12..16]==out[16..20] {
                std::net::Ipv4Addr::new(192,168,22,out[19])
            }else{std::net::Ipv4Addr::BROADCAST};
            if s.send_to(&out,(dst,68)).is_ok() && reply==5 && !logged{
                logged=true;eprintln!("Vehicle Wi-Fi: DHCP ACK on dedicated AP");
            }
        }
    }
}
