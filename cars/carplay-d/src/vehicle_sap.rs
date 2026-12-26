//! Offline vehicle integration. The bus authorizes two different Unix users.
//! Private socket pair only. No TCP listener, credentials in files, or radio overrides.
mod local_sap;
mod standalone;
pub(crate) use standalone::lease_worker;
fn direct()->bool {std::env::var("CARPLAY_SAP_BACKEND").as_deref()==Ok("standalone")}
use super::{AppState, Iap2WirelessSecurity, WifiConfig};
use std::{io, os::fd::OwnedFd, os::unix::{net::UnixStream, process::CommandExt}, process::{Command, Stdio}, sync::Arc, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, time::{sleep,timeout}};
use zbus::{Connection, Proxy, zvariant::OwnedValue};

const SERVICE: &str = "com.tesla.ConnmanDbus";
const PATH: &str = "/ConnmanDbus";

pub fn launcher() -> io::Error {
    let result = (|| -> io::Result<io::Error> {
        let (a,b) = UnixStream::pair()?;
        let exe=std::env::current_exe()?;
        let start = |user:&str, role:&str, sock:UnixStream| {
            let mut cmd=Command::new("/sbin/chpst");
            cmd.args(["-u",user]).arg(&exe).arg(role).stdin(Stdio::from(OwnedFd::from(sock)));
            cmd
        };
        use std::os::fd::AsRawFd;
        let browser=crate::netns::bind_tcp_in_netns(crate::netns::BROWSER,super::CARPLAY_PORT)?;
        let fd=browser.as_raw_fd();
        let mut sap=if direct(){
            Command::new(&exe).env_clear().env("PATH","/sbin:/usr/sbin:/bin:/usr/bin")
                .env("CARPLAY_SAP_BACKEND","standalone").arg("--vehicle-sap")
                .stdin(Stdio::from(OwnedFd::from(a))).spawn()?
        }else{start("tesla","--vehicle-sap",a).spawn()?};
        if unsafe { libc::fcntl(fd,libc::F_SETFD,0) } < 0 {
            let err=io::Error::last_os_error();
            let _=sap.kill(); let _=sap.wait(); return Err(err);
        }
        // chpst -u with only a name discards supplementary groups. Preserve the
    // existing bt membership of the two stock audio groups, if present.
    let mut user="bt:bt".to_owned();
    if let Ok(groups)=std::fs::read_to_string("/etc/group"){
        for name in ["audio","pipewire"]{
            if groups.lines().any(|l| {
                let mut fields=l.split(':');
                fields.next()==Some(name) && fields.nth(2).is_some_and(|users|users.split(',').any(|x|x=="bt"))
            }){ user.push(':');user.push_str(name); }
        }
    }
    let mut bt=start(&user,"--vehicle-bt",b);
    bt.env("CARPLAY_BROWSER_FD",fd.to_string());
    // Keep the display listener private to the receiver. The fixed-function DV reader
    // gets only a socketpair, no public port and no caller-supplied method or DV names.
    unsafe {libc::fcntl(fd,libc::F_SETFD,libc::FD_CLOEXEC);}
    // Separate socket for fixed media focus queries. Keep the GPS channel read-only.
    let mut focus=None;
    let gps=UnixStream::pair().ok().and_then(|(read,send)|{
        let mut reader=start("tesla","--position-reader",read);
        reader.stdout(Stdio::null()).stderr(Stdio::null());
        let pair=UnixStream::pair().ok().map(|(local,remote)|{
            reader.stdout(Stdio::from(OwnedFd::from(local)));
            remote
        });
        reader.spawn().ok()?;
        if let Some(remote)=pair {
            let m=remote.as_raw_fd();
            if unsafe{libc::fcntl(m,libc::F_SETFD,0)}==0{
                bt.env("CARPLAY_FOCUS_FD",m.to_string());
                focus=Some(remote);
            }
        }
        let n=send.as_raw_fd();
        if unsafe{libc::fcntl(n,libc::F_SETFD,0)}<0{return None;}
        bt.env("CARPLAY_POSITION_FD",n.to_string());
        Some(send)
    });
    if unsafe{libc::fcntl(fd,libc::F_SETFD,0)}<0{return Err(io::Error::last_os_error());}
    let err=bt.exec();
    drop((gps,focus));
        let _=sap.kill(); let _=sap.wait();
        Ok(err)
    })();
    result.unwrap_or_else(|e|e)
}

fn channel() -> io::Result<tokio::net::UnixStream> {
    let s=UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    s.peer_addr()?;
    s.set_nonblocking(true)?;
    tokio::net::UnixStream::from_std(s)
}
use std::os::fd::AsFd;

async fn read(p:&Proxy<'_>, name:&str)->zbus::Result<OwnedValue>{
    p.call("Get",&(SERVICE,name)).await
}
// Wait for the modem to leave HT_SCAN/DFS, not just for a VLAN address.
// hostapd-bridge is the same read-only status helper used by wifi-sap-power.
async fn active_channel(p: &Proxy<'_>) -> Option<u8> {
    let ch = i32::try_from(read(p, "SapChannel").await.ok()?).ok()?;
    let out = tokio::process::Command::new("/usr/bin/hostapd-bridge")
        .arg("status").stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true)
        .output().await.ok()?;
    let status = std::str::from_utf8(&out.stdout).ok()?;
    let value = |k: &str| status.lines().find_map(|l| l.strip_prefix(k));
    if !out.status.success() || value("state=") != Some("ENABLED") { return None; }
    let from_freq = value("freq=").and_then(|v| v.parse::<u32>().ok()).and_then(local_sap::channel);
    let reported = value("channel=").and_then(|v| v.parse::<u8>().ok()).filter(|c| *c>0);
    let dbus = u8::try_from(ch).ok().filter(|c| *c>0 && *c<234);
    let candidates = [dbus, reported, from_freq];
    let selected = candidates.iter().flatten().next().copied()?;
    if candidates.iter().flatten().any(|v| *v != selected) { return None; }
    eprintln!("Vehicle Wi-Fi: AP enabled, channel {selected}, SapChannel={ch}");
    Some(selected)
}
async fn request_sap(c: &Connection) -> Option<()> {
    let sap=Proxy::new(c,SERVICE,PATH,SERVICE).await.ok()?;
    let _:()=sap.call("ToggleSap",&(true,)).await.ok()?;
    eprintln!("Vehicle Wi-Fi: ToggleSap requested");
    Some(())
}

// Preserve the TCU path. Local ConnMan uses neither hostapd-bridge nor a fixed L3 device.
async fn query(enable:bool, local:bool)->Option<(String,String,u8,String)> {
    let c=Connection::system().await.ok()?;
    let p=Proxy::new(&c,SERVICE,PATH,"org.freedesktop.DBus.Properties").await.ok()?;
    let (name, channel, interface) = if local {
        let out = tokio::process::Command::new("/usr/sbin/iw").arg("dev")
            .env("LC_ALL", "C").stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true)
            .output().await.ok()?;
        if !out.status.success() { return None; }
        let name=String::try_from(read(&p,"SapSsid").await.ok()?).ok()?;
        let dump=std::str::from_utf8(&out.stdout).ok()?;
        match local_sap::inspect(dump, &name) {
            local_sap::State::Idle => {
                if enable { request_sap(&c).await?; }
                return None;
            }
            local_sap::State::Unknown => {
                if enable { eprintln!("Vehicle Wi-Fi: AP present, cannot verify unique SSID/channel"); }
                return None;
            }
            local_sap::State::Ready(radio, channel) => {
                let interface = local_sap::endpoint(std::path::Path::new("/sys/class/net"), radio)?;
                let has_addr=if_addrs::get_if_addrs().ok()?.iter().any(|i| i.name==interface
                    && matches!(i.ip(), std::net::IpAddr::V4(ip) if ip.is_private()));
                if !has_addr {
                    if enable { eprintln!("Vehicle Wi-Fi: waiting for IPv4 on {interface}"); }
                    return None;
                }
                (name, channel, interface)
            }
        }
    } else {
        let enabled=bool::try_from(read(&p,"SapEnabled").await.ok()?).ok()?;
        if !enabled {
            if enable { request_sap(&c).await?; }
            return None;
        }
        let addr=String::try_from(read(&p,"SapIpAddr").await.ok()?).ok()?;
        if !if_addrs::get_if_addrs().ok()?.iter().any(|i| i.name=="wlan1" && i.ip().is_ipv4() && i.ip().to_string()==addr) {return None;}
        let channel=active_channel(&p).await?;
        let name=String::try_from(read(&p,"SapSsid").await.ok()?).ok()?;
        (name, channel, String::from("wlan1"))
    };
    let key=String::try_from(read(&p,"SapPwd").await.ok()?).ok()?;
    if !(1..=32).contains(&name.len()) || !(8..=63).contains(&key.len()) ||
       name.contains('\0') || key.contains('\0') { return None; }
    Some((name,key,channel,interface))
}

// QCA uses a restricted management role. The TCU path uses tesla.
pub async fn serve()->io::Result<()> {
    if direct(){return standalone::serve().await;}
    let mut socket=channel()?;
    let local=std::env::var("CARPLAY_SAP_BACKEND").as_deref()==Ok("connman");
    eprintln!("Vehicle Wi-Fi backend: {}", if local { "ConnMan/local" } else { "TCU" });
    loop {
        let cmd=socket.read_u8().await?;
        if cmd>1 {return Err(io::ErrorKind::InvalidInput.into());}
        let cfg=timeout(Duration::from_secs(5),query(cmd==1,local)).await.ok().flatten();
        let bytes=serde_json::to_vec(&cfg)?;
        socket.write_u16(bytes.len() as u16).await?;
        socket.write_all(&bytes).await?;
    }
}

async fn connected(st:&AppState)->Option<String> {
    let Ok((alias,devices))=st.bt.list_devices().await else { st.event("BT_ERROR");return None; };
    *st.vehicle_alias.write()=alias;
    let preferred=st.prefs.read().iphone_bt_mac.clone();
    let mut matches=devices.into_iter().filter(|d|d.connected && d.paired && d.iap2 &&
        (preferred.is_empty() || d.address.eq_ignore_ascii_case(&preferred)));
    let first=matches.next()?;
    matches.next().is_none().then_some(first.address)
}

pub async fn follow(st:Arc<AppState>)->io::Result<()> {
    let mut socket=channel()?;
    let mut last=None;
    let mut requested=false;
    let mut refresh=tokio::time::Instant::now();
    let mut unavailable=0u8;
    let mut next=tokio::time::Instant::now();
    loop {
        sleep(Duration::from_secs(2)).await;
        if !st.mfi.status().ready || st.prefs.read().mode!="wireless" {continue;}
        let phone=connected(&st).await;
        if phone!=last {
            last=phone.clone();
            next=tokio::time::Instant::now();
            continue;
        }
        let (current,present)=st.vehicle_wifi.read().as_ref().map(|(a,w,_)| {
            let present=w.interface.as_ref().is_some_and(|n|std::path::Path::new("/sys/class/net").join(n).exists());
            (Some(a.clone()),present)
        }).unwrap_or((None,false));
        if *st.connected_transport.read() != "none" {continue;}
        if direct() && requested && phone.is_none() {
            socket.write_u8(2).await?;
            requested=false;
        }
        if current.is_some() && (current!=phone || !present) {
            *st.vehicle_wifi.write()=None;
            st.restart_supervisors();
            continue;
        }
        let Some(address)=phone else {
            if st.phase.read().0 == "VEHICLE_AP" {
                st.set_phase("VEHICLE_BT","等待 iPhone 蓝牙连接…");
            }
            continue;
        };
        let now=tokio::time::Instant::now();
        if current.is_some() && now < refresh {continue;}
        refresh=now+Duration::from_secs(10);
        let enable=current.is_none() && now>=next;
        if enable {next=now+Duration::from_secs(45);}
        if current.is_none() {st.set_phase("VEHICLE_AP","正在开启车载热点…");}
        requested |= enable;
        socket.write_u8(enable as u8).await?;
        let size=socket.read_u16().await? as usize;
        if size>768 {return Err(io::ErrorKind::InvalidData.into());}
        let mut data=vec![0;size];
        socket.read_exact(&mut data).await?;
        let (profile,policy):(Option<(String,String,u8,String)>,&str)=if direct() {
            serde_json::from_slice(&data)?
        } else { (serde_json::from_slice(&data)?,"native") };
        let Some((ssid,passphrase,channel,interface))=profile else {
            if enable {st.event("AP_PENDING");}
            if current.is_some() && *st.connected_transport.read()=="none" {
                unavailable+=1;
                if unavailable>=2 {
                    *st.vehicle_wifi.write()=None;
                    st.restart_supervisors();
                    unavailable=0;
                }
            }
            continue;
        };
        unavailable=0;
        if connected(&st).await.as_ref()!=Some(&address) {continue;}
        let wifi=WifiConfig{ssid,passphrase,security:Iap2WirelessSecurity::WpaWpa2,interface:Some(interface.clone())};
        let fresh=(address,wifi,channel);
        if *st.connected_transport.read()!="none" || st.vehicle_wifi.read().as_ref()==Some(&fresh) {continue;}
        *st.vehicle_wifi.write()=Some(fresh);
        st.event("AP_READY");
        match policy {
            "follow" => st.event("AP_FOLLOW"),
            "no5" => st.event("AP_NO5"),
            "failed5" => st.event("AP_RETRY24"),
            "unverified" => st.event("AP_UNVERIFIED"),
            "prefer5" => st.event("AP_PREFER5"),
            _ => {}
        }
        eprintln!("Vehicle Wi-Fi: hotspot verified on {interface}, channel {channel}; starting wireless session");
        st.restart_supervisors();
    }
}
