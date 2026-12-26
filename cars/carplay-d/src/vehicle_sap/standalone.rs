//! QCA front radio. No bridge, station takeover, internet sharing or stored credentials.
//! The manager only accepts opcodes on the socket inherited from the vehicle launcher.
mod lease;
pub(crate) use lease::run as lease_worker;
use super::{channel,local_sap};
use anyhow::{ensure, Context, Result};
use std::{collections::HashMap,io::{self,Read},path::Path,process::Stdio,time::Duration};
use tokio::{io::{AsyncReadExt,AsyncWriteExt},process::{Child,Command},time::{sleep,timeout}};
use zbus::{Connection,Proxy,zvariant::{Value,OwnedObjectPath}};
const W:&str="fi.w1.wpa_supplicant1";
const ROOT:&str="/fi/w1/wpa_supplicant1";
const IF:&str="fi.w1.wpa_supplicant1.Interface";
const IP:&str="/sbin/ip";
const IW:&str="/usr/sbin/iw";
const NIC:&str="wlan1";
type Wifi=(String,String,u8,String);

async fn cmd(bin:&str,args:&[&str])->Result<String>{
    let out=timeout(Duration::from_secs(4),Command::new(bin).args(args)
        .stdin(Stdio::null()).kill_on_drop(true).output()).await??;
    ensure!(out.status.success(),"{} {:?} failed ({})",bin,args,out.status);
    Ok(String::from_utf8(out.stdout)?)
}

// Keep the connected station on its channel. When idle, prefer a channel on
// the same PHY which does not require DFS or prohibit initiating an AP.
fn allowed(info: &str, mhz: u32) -> bool {
    let prefix = format!("* {mhz} MHz [");
    info.lines().any(|line| {
        let Some(raw) = line.trim_start().strip_prefix(&prefix) else { return false; };
        let Some((number, flags)) = raw.split_once(']') else { return false; };
        let flags = flags.to_ascii_lowercase();
        local_sap::channel(mhz) == number.parse::<u8>().ok() &&
            !["disabled","no ir","no-ir","no_ir","passive","radar","dfs","indoor","no 20mhz","no 20 mhz","no ap"]
                .iter().any(|s| flags.contains(s))
    })
}

fn idle_channel(info: &str, fallback: bool) -> Result<(u32, &'static str)> {
    if !fallback && let Some(f) = [5745,5785,5765,5805,5180,5220,5200,5240,5825]
        .into_iter().find(|&f| allowed(info, f)) {
        return Ok((f, "prefer5"));
    }
    let mhz = if info.is_empty() { 2437 } else {
        [2437,2412,2462,2417,2422,2427,2432,2442,2447,2452,2457,2467,2472]
            .into_iter().find(|&f| allowed(info,f)).context("no usable AP channel")?
    };
    Ok((mhz, if fallback {"failed5"} else if info.is_empty() {"unverified"} else {"no5"}))
}

async fn frequency(fallback:bool)->Result<(u32,&'static str)>{
    let dump = cmd(IW,&["dev"]).await?;
    let (mut station,mut managed,mut freq)=(false,false,None);
    let (mut phy,mut radio)=(None,None);
    for s in dump.lines().map(str::trim){
        if let Some(id)=s.strip_prefix("phy#") { phy=id.parse::<u32>().ok();station=false; }
        if let Some(dev)=s.strip_prefix("Interface "){station=dev=="wlan0"; if station {radio=phy;}}
        ensure!(s!="type AP" && s!="type P2P-GO","another access point is active");
        if !station {continue;}
        if s=="type managed" {managed=true;}
        if s.starts_with("channel "){
            let raw=s.split_once('(').context("channel details")?.1;
            freq=Some(raw.split_ascii_whitespace().next().context("frequency")?.parse::<u32>()?);
        }
    }
    ensure!(managed,"no managed wlan0");
    let link=cmd(IW,&["dev","wlan0","link"]).await.unwrap_or_default();
    if link.trim()!="Not connected." {
        let current=link.lines().find_map(|s|s.trim().strip_prefix("freq:")?.trim().parse::<u32>().ok()).or(freq);
        if let Some(mhz)=current {
            ensure!(matches!(local_sap::channel(mhz),Some(1..=13|36|40|44|48|149|153|157|161|165)),
                    "station channel is not in the non-DFS set");
            return Ok((mhz,"follow"));
        }
        ensure!(!link.contains("Connected to"),"connected station channel unknown");
        return Ok((2437,"unverified"));
    }
    let info=if let Some(id)=radio {
        cmd(IW,&["phy",&format!("phy{id}"),"info"]).await.unwrap_or_default()
    } else {String::new()};
    idle_channel(&info,fallback)
}

#[derive(Default)]
struct Ap {
    index:Option<u32>, iface:Option<OwnedObjectPath>, network:Option<OwnedObjectPath>,
    lease:Option<Child>, wifi:Option<Wifi>
}
fn index()->Option<u32>{std::fs::read_to_string("/sys/class/net/wlan1/ifindex").ok()?.trim().parse().ok()}
impl Ap {
    fn owns(&self)->bool{self.index.is_some() && self.index==index()}
    async fn start(&mut self,c:&Connection)->Result<&'static str>{
        ensure!(!Path::new("/sys/class/net/wlan1").exists(),"wlan1 occupied");
        for scope in ["root","match"]{
            let route=cmd(IP,&["-4","route","show",scope,"192.168.22.0/24"]).await?;
            ensure!(route.lines().all(|s|s.trim().is_empty()||s.starts_with("default ")),"AP subnet occupied");
        }
        let (mhz,why)=frequency(false).await?;
        match self.open(c,mhz).await {
            Ok(()) => Ok(why),
            Err(e) if why=="prefer5" && self.wifi.is_none() && self.lease.is_none() => {
                eprintln!("Vehicle Wi-Fi: 5 GHz start failed, rechecking station ({e})");
                self.stop(c).await;
                ensure!(index().is_none(),"wlan1 still occupied");
                let (retry,reason)=frequency(true).await?;
                self.open(c,retry).await?;
                Ok(reason)
            }
            Err(e) => Err(e),
        }
    }
    async fn open(&mut self,c:&Connection,mhz:u32)->Result<()> {
        let mut seed=[0;20];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut seed)?;
        let name=format!("CarPlay-{}",hex::encode(&seed[..4]));
        let pass=hex::encode(&seed[4..]);
        let mgr=Proxy::new(c,W,ROOT,W).await?;
        cmd(IW,&["dev","wlan0","interface","add",NIC,"type","__ap"]).await?;
        self.index=index();
        ensure!(self.owns(),"new AP interface disappeared");
        let opts=HashMap::from([("Ifname",Value::from(NIC)),("Driver",Value::from("nl80211"))]);
        let path:OwnedObjectPath=mgr.call("CreateInterface",&(opts,)).await.context("CreateInterface")?;
        self.iface=Some(path.clone());
        let ap=Proxy::new(c,W,path.as_str(),IF).await?;
        let params=HashMap::from([("ssid",Value::from(name.as_str())),("mode",Value::from(2i32)),
            ("frequency",Value::from(mhz as i32)),("key_mgmt",Value::from("WPA-PSK")),
            ("proto",Value::from("RSN")),("pairwise",Value::from("CCMP")),
            ("group",Value::from("CCMP")),("psk",Value::from(pass.as_str()))]);
        let net:OwnedObjectPath=ap.call("AddNetwork",&(params,)).await.context("AddNetwork")?;
        self.network=Some(net.clone());
        let _:()=ap.call("SelectNetwork",&(net,)).await.context("SelectNetwork")?;
        for _ in 0..40 {
            if ap.get_property::<String>("State").await?=="completed"{break;}
            sleep(Duration::from_millis(200)).await;
        }
        ensure!(self.owns() && ap.get_property::<String>("State").await?=="completed","AP did not start");
        let dump=cmd(IW,&["dev"]).await?;
        let local_sap::State::Ready(n,ch)=local_sap::inspect(&dump,&name) else{anyhow::bail!("AP identity unavailable")};
        ensure!(n==NIC && Some(ch)==local_sap::channel(mhz),"AP channel mismatch");
        cmd(IP,&["addr","add","192.168.22.2/24","dev",NIC]).await?;
        self.lease=Some(lease::launch().await?);
        self.wifi=Some((name,pass,ch,NIC.into()));
        eprintln!("Vehicle Wi-Fi: standalone AP enabled on {NIC}, channel {ch}");
        Ok(())
    }
    async fn ready(&mut self,c:&Connection)->Result<()> {
        ensure!(self.owns() && self.wifi.is_some(),"interface lost");
        ensure!(self.lease.as_mut().context("no DHCP")?.try_wait()?.is_none(),"DHCP exited");
        let path=self.iface.as_ref().context("no AP")?;
        let ap=Proxy::new(c,W,path.as_str(),IF).await?;
        let net:OwnedObjectPath=ap.get_property("CurrentNetwork").await?;
        ensure!(Some(&net)==self.network.as_ref() && ap.get_property::<String>("State").await?=="completed","AP inactive");
        ensure!(if_addrs::get_if_addrs()?.iter().any(|i|i.name==NIC && i.ip().to_string()=="192.168.22.2"),"IPv4 missing");
        Ok(())
    }
    async fn stop(&mut self,c:&Connection) {
        if let Some(mut child)=self.lease.take(){let _=child.kill().await;}
        if self.owns() {
            if let Some(path)=self.iface.take(){
                if let Ok(mgr)=Proxy::new(c,W,ROOT,W).await{
                    let r:zbus::Result<()>=mgr.call("RemoveInterface",&(path,)).await;
                    if r.is_err(){eprintln!("Vehicle Wi-Fi: RemoveInterface failed");}
                }
            }
            if self.owns(){let _=cmd(IP,&["link","set",NIC,"down"]).await;}
            if self.owns() && cmd(IW,&["dev",NIC,"del"]).await.is_err(){eprintln!("Vehicle Wi-Fi: AP cleanup failed");}
        }
        *self=Self::default();
    }
}

pub(super) async fn serve()->io::Result<()> {
    let mut socket=channel()?;
    let c=Connection::system().await.map_err(io::Error::other)?;
    let mut ap=Ap::default();
    let mut selection="";
    eprintln!("Vehicle Wi-Fi backend: QCA / wpa_supplicant standalone");
    let result:io::Result<()>=async {
        loop {
            let request=socket.read_u8().await?;
            if request>2{return Err(io::ErrorKind::InvalidInput.into());}
            if request==2 { ap.stop(&c).await;continue; }
            if request==1 && ap.index.is_none() {
                match ap.start(&c).await {
                    Ok(policy) => selection=policy,
                    Err(e) => {
                        eprintln!("Vehicle Wi-Fi: AP setup failed: {e}");
                        ap.stop(&c).await;
                    }
                }
            }
            if ap.wifi.is_some() && let Err(e)=ap.ready(&c).await {
                eprintln!("Vehicle Wi-Fi: AP not ready: {e}");
                ap.stop(&c).await;
            }
            let data=serde_json::to_vec(&(&ap.wifi,selection))?;
            socket.write_u16(data.len() as u16).await?;
            socket.write_all(&data).await?;
        }
    }.await;
    ap.stop(&c).await;
    eprintln!("Vehicle Wi-Fi: standalone manager stopped");
    result
}
