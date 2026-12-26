//! Vehicle position is available only through a private, read-only local service.
//! No coordinates are sent to the browser, persisted or printed.
use std::{collections::BTreeSet,io::{self,Read,Write},os::fd::{AsFd,FromRawFd},os::unix::net::UnixStream,
    sync::{Arc,atomic::{AtomicBool,AtomicU8,Ordering::*}},time::{Duration,SystemTime,UNIX_EPOCH}};
use parking_lot::Mutex;
use cars_iap2::{Iap2LocationProvider,control::location::{CarPlayLocationFix,NmeaLocationEncoder}};
use crate::cabin::Cabin;
use tokio::io::{AsyncReadExt,AsyncWriteExt};
use zbus::{Proxy,Connection};

pub fn take_feed()->Option<UnixStream>{
    let fd=std::env::var("CARPLAY_POSITION_FD").ok()?.parse::<i32>().ok()?;
    if fd<3 || unsafe{libc::fcntl(fd,libc::F_SETFD,libc::FD_CLOEXEC)}<0{return None;}
    let s=unsafe{UnixStream::from_raw_fd(fd)};
    s.peer_addr().ok()?;
    s.set_read_timeout(Some(Duration::from_millis(850))).ok()?;
    s.set_write_timeout(Some(Duration::from_millis(200))).ok()?;
    Some(s)
}
fn now()->u64 {SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64}
async fn get(p:&Proxy<'_>,name:&str)->Option<String>{
    let (ok,text):(bool,String)=p.call("DataGetValueRequest",&(name,)).await.ok()?;
    ok.then_some(text)
}
async fn num(p:&Proxy<'_>,name:&str)->Option<f64>{
    let v:f64=get(p,name).await?.trim().parse().ok()?;
    v.is_finite().then_some(v)
}
fn flag(v:&str)->bool {matches!(v.trim(),"1"|"true"|"TRUE"|"True")}
fn sentence(s:&str)->String{
    let c=s.as_bytes().iter().fold(0u8,|n,b|n^b);
    format!("${s}*{c:02X}\r\n")
}
fn fresh(t:u64,clock:u64)->bool { t!=0 && t<=clock.saturating_add(1000) && clock<=t.saturating_add(3000) }
fn nmea(f:&CarPlayLocationFix,mask:u8,sats:Option<f64>,hdop:Option<f64>)->Option<String>{
    if !fresh(f.timestamp_millis?,now()) || (f.latitude_degrees==0. && f.longitude_degrees==0.) {return None;}
    let encoded=NmeaLocationEncoder::encode(f).ok()?;
    let mut out=String::new();
    for line in encoded.lines(){
        let mut fields:Vec<_>=line.strip_prefix('$')?.split('*').next()?.split(',').map(str::to_owned).collect();
        match fields[0].as_str(){
            "GPGGA" if mask&1!=0=>{
                // The generic encoder has synthetic defaults. Omit unavailable fields.
                fields[7]=sats.filter(|s|(1.0..=99.0).contains(s)).map(|v|format!("{v:02.0}")).unwrap_or_default();
                fields[8]=hdop.filter(|v|*v>0.0).map(|v|format!("{v:.1}")).unwrap_or_default();
                if f.altitude_meters.is_none(){fields[9].clear();fields[10].clear();}
                fields[11].clear();fields[12].clear();
            }
            "GPRMC" if mask&2!=0=>{if f.speed_meters_per_second.is_none(){fields[7].clear();}}
            _=>continue,
        }
        out.push_str(&sentence(&fields.join(",")));
    }
    (!out.is_empty()).then_some(out)
}
async fn sample(bus:&Connection,mask:u8)->Option<(u64,String)>{
    let p=Proxy::new(bus,"com.tesla.CenterDisplay","/LocalDataValue","com.tesla.LocalDataValue").await.ok()?;
    if !flag(&get(&p,"LOC_geoValidFix").await?){return None;}
    let t=num(&p,"LOC_geoTimestamp").await?;
    let stamp=(1000.0*t) as u64;
    if !fresh(stamp,now()){return None;}
    let mut f=CarPlayLocationFix::new(num(&p,"LOC_geoLat").await?,num(&p,"LOC_geoLon").await?).ok()?;
    f.timestamp_millis=Some(stamp);
    let mut sats=None;let mut hdop=None;
    if mask&1!=0{
        f.altitude_meters=num(&p,"LOC_geoElv").await;
        sats=num(&p,"LOC_geoSatellitesInUse").await;
        hdop=num(&p,"LOC_geoHDOP").await;
    }
    if mask&2!=0{
        f.speed_meters_per_second=num(&p,"LOC_geoSpd").await.filter(|v|(0.0..=150.0).contains(v));
        if f.speed_meters_per_second.unwrap_or_default()>=0.5 && get(&p,"LOC_geoUsingTrueHeading").await.is_some_and(|v|flag(&v)){
            f.bearing_degrees=num(&p,"LOC_geoHdg").await.filter(|v|(0.0..360.0).contains(v));
        }
    }
    if num(&p,"LOC_geoTimestamp").await?!=t || !flag(&get(&p,"LOC_geoValidFix").await?){return None;}
    Some((stamp,nmea(&f,mask,sats,hdop)?))
}
pub async fn reader()->io::Result<()>{
    let sock=UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    sock.peer_addr()?;
    sock.set_nonblocking(true)?;
    let mut sock=tokio::net::UnixStream::from_std(sock)?;
    let mut bus=None;
    while let Ok(cmd @ 1..=3)=sock.read_u8().await{
        let result=tokio::time::timeout(Duration::from_millis(650),async{
            if bus.is_none(){bus=Connection::system().await.ok();}
            sample(bus.as_ref()?,cmd).await
        }).await.ok().flatten();
        let (stamp,s)=result.unwrap_or_default();
        if stamp==0 {bus=None;}
        sock.write_u64(stamp).await?;
        sock.write_u16(s.len() as u16).await?;
        sock.write_all(s.as_bytes()).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(())
}
fn read_one(s:&mut UnixStream,mask:u8)->io::Result<(u64,String)>{
    s.write_all(&[mask])?;
    let mut header=[0;10];s.read_exact(&mut header)?;
    let n=u16::from_be_bytes([header[8],header[9]]) as usize;
    if n>384{return Err(io::ErrorKind::InvalidData.into());}
    let mut data=vec![0;n];s.read_exact(&mut data)?;
    Ok((u64::from_be_bytes(header[..8].try_into().unwrap()),String::from_utf8(data).map_err(|_|io::ErrorKind::InvalidData)?))
}
#[derive(Default)]
struct Slot{busy:bool,pending:Option<(u64,u64,String)>,last:u64}
pub struct Provider{
    cabin:Arc<Cabin>, active:AtomicBool, mask:AtomicU8, slot:Arc<Mutex<Slot>>,
}
impl Provider{
    pub fn new(cabin:Arc<Cabin>)->Arc<Self>{
        Arc::new(Self{cabin,active:AtomicBool::new(false),mask:AtomicU8::new(3),slot:Arc::default()})
    }
}
impl Iap2LocationProvider for Provider{
    fn on_requested(&self,ids:&BTreeSet<u16>){
        let mask=u8::from(ids.contains(&1)) | (u8::from(ids.contains(&2))<<1);
        self.mask.store(if mask==0 && !ids.contains(&4){3}else{mask},Release);
    }
    fn start(&self)->bool{
        self.active.store(true,Release);
        self.slot.lock().pending=None;
        self.mask.load(Acquire)!=0
    }
    fn stop(&self){
        self.active.store(false,Release);
        self.slot.lock().pending=None;
        if self.cabin.gps.load(Acquire){*self.cabin.gps_state.lock()="waiting";}
    }
    fn latest_nmea(&self)->Option<String>{
        let c=self.cabin.clone();
        if !self.active.load(Acquire)||!c.gps.load(Acquire){self.slot.lock().pending=None;return None;}
        let mask=self.mask.load(Acquire);
        let generation=c.generation.load(Acquire);
        let mut slot=self.slot.lock();
        let ready=slot.pending.take().and_then(|(g,t,s)|{
            if generation!=g||slot.last>=t||!fresh(t,now()) {return None;}
            slot.last=t;
            c.fixes.fetch_add(1,Relaxed);
            Some(s)
        });
        if !slot.busy && mask>0 {
            let slot2=self.slot.clone();
            slot.busy=true;
            if std::thread::Builder::new().name("location-read".into()).spawn(move||{
                let mut feed=c.feed.lock();
                let fix=if generation==c.generation.load(Acquire)&&c.gps.load(Acquire){
                    feed.as_mut().and_then(|s|read_one(s,mask).ok())
                }else{None};
                let mut lock=slot2.lock();
                lock.busy=false;
                if generation!=c.generation.load(Acquire)||!c.gps.load(Acquire){return;}
                match fix{
                    Some((t,s)) if fresh(t,now())&&!s.is_empty()=>{
                        lock.pending=Some((generation,t,s));
                        *c.gps_state.lock()="valid";
                    }
                    Some(_)=>*c.gps_state.lock()="no_fix",
                    _=>{feed.take();*c.gps_state.lock()="unavailable";}
                }
            }).is_err(){slot.busy=false;}
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_age_components_and_checksum() {
        let mut fix=CarPlayLocationFix::new(0.,0.).unwrap();
        fix.timestamp_millis=Some(now());
        assert!(nmea(&fix,3,None,None).is_none());
        fix.latitude_degrees=10.5;
        fix.longitude_degrees=-20.25;
        let both=nmea(&fix,3,None,None).unwrap();
        assert_eq!(both.lines().count(),2);
        for l in both.lines(){
            let (body,checksum)=l[1..].split_once('*').unwrap();
            assert_eq!(u8::from_str_radix(checksum,16).unwrap(),body.as_bytes().iter().fold(0u8,|s,b|s^b));
        }
        assert!(nmea(&fix,2,None,None).unwrap().starts_with("$GPRMC,"));
        assert!(!nmea(&fix,1,None,None).unwrap().contains("GPRMC"));
        fix.timestamp_millis=Some(now().saturating_sub(3_500));
        assert!(nmea(&fix,3,None,None).is_none());
        fix.timestamp_millis=Some(now()+2_000);
        assert!(nmea(&fix,3,None,None).is_none());
    }
    #[test]
    fn request_and_consent_are_both_required() {
        let cabin=Cabin::new();
        let p=Provider::new(cabin.clone());
        let (rx,mut tx)=UnixStream::pair().unwrap();
        *cabin.feed.lock()=Some(rx);
        assert!(p.start());
        assert!(p.latest_nmea().is_none());
        assert!(!p.slot.lock().busy);
        p.stop();
        let owner=cabin.new_page();
        cabin.grant(owner,false,true,false);
        assert!(p.latest_nmea().is_none());
        assert!(!p.slot.lock().busy);
        p.on_requested(&BTreeSet::from([2]));
        assert!(p.start());
        assert!(p.latest_nmea().is_none());
        let mut req=[0u8;1];tx.read_exact(&mut req).unwrap();assert_eq!(req[0],2);
        tx.write_all(&now().to_be_bytes()).unwrap();
        tx.write_all(&[0,4,b'T',b'E',b'S',b'T']).unwrap();
        for _ in 0..100{
            if !p.slot.lock().busy{break;}
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(p.latest_nmea().as_deref(),Some("TEST"));
        cabin.release(owner);
        assert!(p.latest_nmea().is_none());
        assert_eq!(cabin.status()["gps"],"off");
        p.close();
    }
}
