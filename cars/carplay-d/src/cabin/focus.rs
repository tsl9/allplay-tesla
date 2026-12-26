//! Two fixed requests on a private local socket: read status, or pause if playing.
//! The launcher reuses its existing vehicle-side helper; no new service or bus policy.
use std::{io::{self,Read,Write}, os::{fd::{AsFd,FromRawFd},unix::net::UnixStream}, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zbus::{Connection,Proxy};

pub(super) const IDLE:u8=b'i';
pub(super) const PLAYING:u8=b'p';
pub(super) const CALL:u8=b'c';
pub(super) const WAIT:u8=b'w';
const UNKNOWN:u8=b'?';

pub(super) fn take_channel()->Option<UnixStream>{
    let fd=std::env::var("CARPLAY_FOCUS_FD").ok()?.parse::<i32>().ok()?;
    if fd<3 || unsafe{libc::fcntl(fd,libc::F_SETFD,libc::FD_CLOEXEC)}<0{return None;}
    let s=unsafe{UnixStream::from_raw_fd(fd)};
    s.peer_addr().ok()?;
    s.set_read_timeout(Some(Duration::from_millis(550))).ok()?;
    s.set_write_timeout(Some(Duration::from_millis(100))).ok()?;
    Some(s)
}

pub(super) fn check(channel:&mut Option<UnixStream>, once:bool)->u8 {
    let Some(sock)=channel.as_mut() else{return UNKNOWN};
    let mut data=[0u8];
    if sock.write_all(&[u8::from(once)]).and_then(|_|sock.read_exact(&mut data)).is_err(){
        // Do not consume a late reply as the answer to the next request.
        *channel=None;
        return UNKNOWN;
    }
    data[0]
}

fn decision(call:&str, playback:&str, once:bool)->u8 {
    match call.trim().to_ascii_lowercase().as_str() {
        "true"|"1"=>return CALL, "false"|"0"=>{}, _=>return UNKNOWN,
    }
    match playback.trim().to_ascii_lowercase().as_str(){
        "stopped"|"0"|"paused"|"2"=>IDLE,
        "playing"|"1" if once=>WAIT,
        "playing"|"1"=>PLAYING,
        _=>UNKNOWN,
    }
}

async fn evaluate(bus:&Connection,once:bool)->Option<u8>{
    let dv=Proxy::new(bus,"com.tesla.CenterDisplay","/LocalDataValue","com.tesla.LocalDataValue").await.ok()?;
    let (valid,state):(bool,String)=dv.call("DataGetValueRequest",&("GUI_mediaPlaybackStatus",)).await.ok()?;
    if !valid{return None;}
    let (valid,call):(bool,String)=dv.call("DataGetValueRequest",&("GUI_phoneCallActive",)).await.ok()?;
    if !valid{return None;}
    let action=decision(&call,&state,once);
    if action==WAIT {
        // Fixed, idempotent pause. No play/pause toggle, no device disconnect.
        bus.call_method(Some("com.tesla.CenterDisplayDbus"),"/CenterDisplayDbus",
            Some("com.tesla.CenterDisplayDbus"),"pauseMedia",&()).await.ok()?;
    }
    Some(action)
}

pub(crate) async fn serve()->io::Result<()> {
    // In the helper only, stdout is a separate full-duplex socket, never the GPS stream.
    let local=UnixStream::from(std::io::stdout().as_fd().try_clone_to_owned()?);
    local.peer_addr()?;
    local.set_nonblocking(true)?;
    let mut sock=tokio::net::UnixStream::from_std(local)?;
    let mut bus=None;
    while let Ok(cmd @ 0..=1)=sock.read_u8().await {
        let result=tokio::time::timeout(Duration::from_millis(420),async{
            if bus.is_none(){bus=Connection::system().await.ok();}
            evaluate(bus.as_ref()?,cmd==1).await
        }).await.ok().flatten();
        if result.is_none(){bus=None;}
        sock.write_u8(result.unwrap_or(UNKNOWN)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_pause_only_for_playing_music() {
        assert_eq!(decision("false","Playing",true),WAIT);
        assert_eq!(decision("0","1",true),WAIT);
        assert_eq!(decision("false","Playing",false),PLAYING);
        assert_eq!(decision("true","Playing",true),CALL);
        assert_eq!(decision("0","Paused",true),IDLE);
        assert_eq!(decision("0","Stopped",true),IDLE);
        assert_eq!(decision("","Playing",true),UNKNOWN);
        assert_eq!(decision("false","",true),UNKNOWN);
    }

    // This test runs only with private fake services in the disposable guest.
    #[tokio::test(flavor="multi_thread", worker_threads=2)]
    #[ignore = "requires isolated test bus and receiver executable"]
    async fn helper_private_bus() {
        use std::{os::fd::OwnedFd,process::{Command,Stdio},sync::atomic::{AtomicU8,Ordering::*}};
        assert_eq!(std::env::var("DBUS_SYSTEM_BUS_ADDRESS").unwrap(),"unix:path=/tmp/cp-test-bus");
        static MODE:AtomicU8=AtomicU8::new(1);
        static PAUSES:AtomicU8=AtomicU8::new(0);
        struct Local;
        #[zbus::interface(name="com.tesla.LocalDataValue")]
        impl Local {
            #[zbus(name="DataGetValueRequest")]
            fn get(&self,key:&str)->(bool,String) {
                let mode=MODE.load(Relaxed);
                match key {
                    "GUI_phoneCallActive"=>(true,(mode==3).to_string()),
                    "GUI_mediaPlaybackStatus"=>(mode!=4,if mode==2{"Paused"}else{"Playing"}.into()),
                    _=>panic!("unexpected DV"),
                }
            }
        }
        struct Media;
        #[zbus::interface(name="com.tesla.CenterDisplayDbus")]
        impl Media {
            #[zbus(name="pauseMedia")]
            fn pause(&self){PAUSES.fetch_add(1,Relaxed);MODE.store(2,Relaxed);}
        }
        let _svc=zbus::connection::Builder::system().unwrap()
            .name("com.tesla.CenterDisplay").unwrap().name("com.tesla.CenterDisplayDbus").unwrap()
            .serve_at("/LocalDataValue",Local).unwrap().serve_at("/CenterDisplayDbus",Media).unwrap()
            .build().await.unwrap();
        let (read,control)=UnixStream::pair().unwrap();
        let (gps,other)=UnixStream::pair().unwrap();
        let mut helper=Command::new("/carplay-d").arg("--position-reader")
            .stdin(Stdio::from(OwnedFd::from(gps))).stdout(Stdio::from(OwnedFd::from(read))).spawn().unwrap();
        control.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut control=Some(control);
        let mut observed=vec![check(&mut control,false),check(&mut control,true),check(&mut control,false)];
        MODE.store(3,Relaxed);
        observed.push(check(&mut control,true));
        MODE.store(4,Relaxed);
        observed.push(check(&mut control,true));
        drop((other,control));
        assert!(helper.wait().unwrap().success());
        assert_eq!(observed,[PLAYING,WAIT,IDLE,CALL,UNKNOWN]);
        assert_eq!(PAUSES.load(Relaxed),1);
        println!("Private bus: Playing -> pauseMedia x1 -> Paused; call and invalid DV skipped");
    }
}
