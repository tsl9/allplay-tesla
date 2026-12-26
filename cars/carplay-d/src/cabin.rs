//! Optional cabin I/O. No device is opened by discovery, pairing or SETUP alone.
use std::{collections::HashMap, io::{Read,Write}, process::{Child,Command,Stdio}, sync::{Arc,atomic::{AtomicBool,AtomicU64,Ordering::*}}, time::Duration, thread};
use parking_lot::Mutex;
use cars_airplay::{AudioFormat,AudioStreamId,MicrophoneConfig,MicrophoneUplink};
use cars_core::Closeable;
use cars_media::{MediaError,MicrophoneSource,microphone::{MicrophoneSender,open_microphone_sender_from}};
use crossbeam_channel::{Sender,Receiver,TrySendError,bounded};

mod media_route;
pub(crate) mod focus;
use media_route::MediaRoute;

#[derive(Default)]
struct Options {
    playback_error:Arc<AtomicBool>,
    owner:u64, mic:bool, native:bool,
    tx:Option<(AudioStreamId, MicrophoneSender)>,
    error:bool,
    outputs:HashMap<AudioStreamId,Output>,
}
#[derive(Default)]
pub struct Cabin {
    page:AtomicU64, options:Mutex<Options>,
    pub gps:AtomicBool, pub gps_state:Mutex<&'static str>, pub fixes:AtomicU64,
    pub feed:Mutex<Option<std::os::unix::net::UnixStream>>,
    pub generation:AtomicU64,
    capture:Arc<AtomicBool>, dropped:Arc<AtomicU64>,
    route:Arc<MediaRoute>,
}
impl Cabin {
    pub fn new()->Arc<Self> {
        let this=Arc::new(Self::default());
        *this.feed.lock()=crate::position::take_feed();
        this.route.attach_focus();
        this
    }
    pub fn new_page(&self)->u64 { self.page.fetch_add(1,Relaxed)+1 }
    pub fn grant(&self,page:u64,mic:bool,gps:bool,native:bool) {
        let mut o=self.options.lock();
        if o.owner>page{return;}
        if o.owner!=page { *o=Options::default(); }
        o.owner=page;
        if !mic || mic!=o.mic { o.tx.take();o.error=false; }
        if !native || native!=o.native {o.outputs.clear();o.playback_error=Arc::default();}
        o.mic=mic;
        o.native=native;
        if self.gps.swap(gps,AcqRel)!=gps {
            self.generation.fetch_add(1,AcqRel);
            *self.gps_state.lock()=if gps{"waiting"}else{"off"};
        }
    }
    pub fn release(&self,page:u64){
        let mut o=self.options.lock();
        if page!=0 && page!=o.owner{return;}
        self.gps.store(false,Release);
        self.generation.fetch_add(1,AcqRel);
        *self.gps_state.lock()="off";
        *o=Options::default();
    }
    pub fn disconnect(&self){self.release(0);}
    pub fn shutdown(&self){self.route.shutdown();self.disconnect();}
    pub fn status(&self)->serde_json::Value{
        let o=self.options.lock();
        let stats=o.tx.as_ref().map(|(_,s)|s.stats()).unwrap_or_default();
        let input=if !o.mic{"off"}else if o.error || (o.tx.is_some()&&!self.capture.load(Acquire)) || stats.send_errors>0{"error"}
            else if stats.udp_sent>0{"sending"}else if o.tx.is_some(){"opening"}else{"waiting"};
        let route=self.route.status();
        let audio=if !o.native{"web"}else if o.playback_error.load(Acquire){"fallback"}else if o.outputs.is_empty() || (!matches!(route,"owned"|"shared") && o.outputs.values().any(|out| out.media)){"waiting"}else{"native"};
        serde_json::json!({"mic":input,"sent":stats.udp_sent,"send_errors":stats.send_errors,"gps":if self.gps.load(Acquire){*self.gps_state.lock()}else{"off"},"fixes":self.fixes.load(Relaxed),"audio":audio,"media_route":route,"dropped":self.dropped.load(Relaxed)})
    }
    pub fn open_mic(&self,id:&AudioStreamId,config:&MicrophoneConfig,uplink:&MicrophoneUplink){
        let mut o=self.options.lock();
        if !o.mic || id.stream_type!=100 || !matches!(id.audio_type.to_lowercase().as_str(),"speechrecognition"|"telephony"){return;}
        let peer=uplink.destination();
        if !matches!(peer.ip().to_canonical(),std::net::IpAddr::V4(a) if matches!(a.octets(),[192,168,22,35..=97])) || peer.port()<1024 {o.error=true;return;}
        o.tx.take();
        let source=SpeechInput(self.capture.clone());
        let log:cars_core::Diag=Arc::new(|_|tracing::info!("Voice uplink diagnostic"));
        let local=[7028,7029].map(|port|std::net::SocketAddr::from(([192,168,22,2],port)));
        let Some(sender)=open_microphone_sender_from(config,uplink,&log,&source,&local) else {o.error=true;return;};
        o.error=false;
        sender.start();
        o.tx=Some((id.clone(),sender));
    }
    pub fn close_mic(&self,id:&AudioStreamId){
        let mut o=self.options.lock();
        if o.tx.as_ref().is_some_and(|(key,_)|key==id) {o.tx.take();}
    }
    pub fn output(&self,id:&AudioStreamId,media:bool,pcm:&[i16],format:&AudioFormat,duck:bool)->bool{
        let mut o=self.options.lock();
        if !o.native{return false;}
        if o.playback_error.load(Acquire) { o.outputs.clear();return false; }
        // Type 102 defaults to music, but an explicit non-music label takes priority.
        let media=media && !matches!(id.audio_type.as_str(),"alert"|"speechrecognition"|"telephony"|"navigation"|"siri");
        if !o.outputs.contains_key(id) {
            let Some(out)=Output::new(media,format,media.then(|| self.route.playback()),o.playback_error.clone(),self.dropped.clone()) else {
                o.playback_error.store(true,Release);return false;
            };
            o.outputs.insert(id.clone(),out);
        }
        let chan=&o.outputs[id];
        let amp=if media && duck{0.16}else{0.72};
        chan.push(pcm.iter().flat_map(|v| ((*v as f32 * amp) as i16).to_le_bytes()).collect())
    }
    pub fn stop_output(&self,id:&AudioStreamId){
        if let Some(mut out)=self.options.lock().outputs.remove(id) { out.drain=true; }
    }
}

fn audio_client(path:&str)->Command{
    let mut cmd=Command::new(path);
    cmd.env("PIPEWIRE_RUNTIME_DIR","/var/run/pipewire").env("PIPEWIRE_CONFIG_NAME","client.conf");
    cmd
}

struct SpeechInput(Arc<AtomicBool>);
struct Capture {
    child:Mutex<Child>,
    thread:Mutex<Option<thread::JoinHandle<()>>>,
}
impl Closeable for Capture {
    fn close(&self){
        let mut child=self.child.lock();
        let _=child.kill();let _=child.wait();
        if let Some(handle)=self.thread.lock().take(){let _=handle.join();}
    }
}
impl Drop for Capture {fn drop(&mut self){self.close();}}
impl MicrophoneSource for SpeechInput {
    fn start(&self,rate:u32,ch:u16,ms:u32,mut on_frame:Box<dyn FnMut(&[i16])+Send>)->Result<Box<dyn Closeable>,MediaError>{
        if ch!=1 || !matches!(rate,8000|16000|24000|32000|48000) || !(1..=100).contains(&ms){
            return Err(MediaError::Unsupported("speech format".into()));
        }
        let mut child=audio_client("/usr/bin/arecord")
            .args(["-q","-D","plug:speechrec","-t","raw","-f","S16_LE","-c","1","-r",&rate.to_string(),"--buffer-time=80000","--period-time=10000"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let mut stdout=child.stdout.take().unwrap();
        let open=self.0.clone();
        let handle=Capture{child:Mutex::new(child),thread:Mutex::new(None)};
        open.store(true,Release);
        *handle.thread.lock()=Some(thread::Builder::new().name("cabin-voice".into()).spawn(move ||{
            let size=(rate*ms/1000) as usize;
            let mut raw=vec![0u8;size*2];
            let mut frame=vec![0i16;size];
            while stdout.read_exact(&mut raw).is_ok(){
                for (s,b) in frame.iter_mut().zip(raw.chunks_exact(2)){*s=i16::from_le_bytes([b[0],b[1]]);}
                on_frame(&frame);
            }
            open.store(false,Release);
        })?);
        Ok(Box::new(handle))
    }
}

// One bounded writer per active stream. Playback is optional because a successfully
// opened PCM does not guarantee the vehicle has routed that PCM to the cabin.
struct Output {
    tx:Sender<Vec<u8>>, oldest:Receiver<Vec<u8>>, drop_count:Arc<AtomicU64>,
    stop:Arc<AtomicBool>,drain:bool,media:bool,
}
impl Output {
    fn new(media:bool,f:&AudioFormat,mut playback:Option<media_route::Playback>,failed:Arc<AtomicBool>,drop_count:Arc<AtomicU64>)->Option<Self>{
        let device=if media{"plug:mediaserver"}else{"plug:app_out_announcement"};
        let mut command=audio_client("/usr/bin/aplay");
        command.args(["-q","-D",device,"-t","raw","-f","S16_LE","-c",&f.channels.to_string(),"-r",&f.sample_rate.to_string(),"--buffer-time=100000","--period-time=10000"])
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let (tx,rx)=bounded::<Vec<u8>>(if media{40}else{12});
        let oldest=rx.clone();
        let stop=Arc::new(AtomicBool::new(false));let exit=stop.clone();
        thread::Builder::new().name("cabin-play".into()).spawn(move ||{
            use std::os::fd::AsRawFd;
            let mut player:Option<Child>=None;
            let mut bad=false;
            'play: loop{
                if exit.load(Acquire)||failed.load(Acquire){break;}
                if player.as_mut().is_some_and(|c| c.try_wait().ok().flatten().is_some()){bad=true;break;}
                let samples=match rx.recv_timeout(Duration::from_millis(80)){
                    Ok(v)=>v,Err(crossbeam_channel::RecvTimeoutError::Timeout)=>Vec::new(),
                    Err(_)=>break
                };
                if exit.load(Acquire)||failed.load(Acquire){break;}
                if let Some(p)=playback.as_mut(){
                    match p.tick(std::time::Instant::now(),samples.iter().any(|&b| b!=0)){
                        Ok(true)=>{},
                        Ok(false)=>{
                            if let Some(mut child)=player.take(){let _=child.kill();let _=child.wait();}
                            continue;
                        },
                        Err(e)=>{tracing::warn!("CarPlay media route unavailable: {e}");bad=true;break;}
                    }
                }
                if samples.is_empty(){continue;}
                if exit.load(Acquire)||failed.load(Acquire){break;}
                if player.is_none(){
                    match command.spawn(){
                        Ok(child)=>player=Some(child),
                        Err(e)=>{tracing::warn!("CarPlay PCM open: {e}");bad=true;break;}
                    }
                }
                let Some(input)=player.as_mut().and_then(|c| c.stdin.as_mut()) else{bad=true;break;};
                let fd=input.as_raw_fd();
                for bytes in samples.chunks(4096){
                    let mut p=libc::pollfd{fd,events:libc::POLLOUT,revents:0};
                    if unsafe{libc::poll(&mut p,1,350)}<=0 || input.write_all(bytes).is_err(){bad=true;break 'play;}
                }
            }
            if bad {failed.store(true,Release);}
            let Some(mut child)=player else{return;};
            drop(child.stdin.take());
            if !bad && !exit.load(Acquire) {
                for _ in 0..20{ if child.try_wait().ok().flatten().is_some(){break;} thread::sleep(Duration::from_millis(10)); }
            }
            let _=child.kill();let _=child.wait();
        }).ok()?;
        Some(Self{tx,oldest,stop,drop_count,drain:false,media})
    }
    fn push(&self,v:Vec<u8>)->bool {
        match self.tx.try_send(v){
            Ok(())=>true,
            Err(TrySendError::Full(v))=>{
                if self.oldest.try_recv().is_ok(){self.drop_count.fetch_add(1,Relaxed);}
                self.tx.try_send(v).is_ok()
            }
            Err(_)=>false,
        }
    }
}
impl Drop for Output {fn drop(&mut self){if !self.drain{self.stop.store(true,Release);}}}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_consent_does_not_survive_disconnect() {
        let c=Cabin::new();
        let a=c.new_page();let b=c.new_page();
        assert_eq!(c.status()["mic"],"off");
        c.grant(a,true,false,false);
        c.grant(b,false,true,false);
        c.release(a);
        assert_eq!(c.status()["mic"],"off");assert_eq!(c.status()["gps"],"waiting");
        c.disconnect();
        assert_eq!(c.status()["gps"],"off");
        assert_eq!(c.status()["audio"],"web");
    }
    #[test]
    fn info_contains_refresh_interval_and_viewports() {
        use cars_airplay::{AirPlayConfig, AirPlayDisplayConfig,AirPlayViewArea,AirPlayInfoPlist};
        use cars_plist::Value;
        for fps in [30,60]{
            let mut display=AirPlayDisplayConfig::new(1920,1080);
            display.fps=fps;
            display.view_areas=Some(vec![AirPlayViewArea::new(1920,1080),AirPlayViewArea::new(1280,1080)]);
            let cfg=AirPlayConfig::new("Test","00:00:00:00:00:00","","1.0",display);
            let info=AirPlayInfoPlist::build(&cfg);
            let item=info["displays"].as_array().unwrap()[0].as_dict().unwrap();
            assert_eq!(item["maxFPS"].as_i64(),Some(fps.into()));
            assert_eq!(item["refreshRate"],Value::Real(1.0/f64::from(fps)));
            assert_eq!(item["viewAreas"].as_array().unwrap().len(),2);
            assert_eq!(item["adjacentViewAreas"].as_array().unwrap()[0].as_i64(),Some(1));
            let cmd=AirPlayInfoPlist::view_area_command(1,2);
            assert_eq!(cmd["type"].as_str(),Some("updateViewArea"));
            assert_eq!(cmd["params"].as_dict().unwrap()["viewAreaIndex"].as_i64(),Some(1));
        }
    }
    struct SilentBlock;
    impl Closeable for SilentBlock {fn close(&self){}}
    impl MicrophoneSource for SilentBlock{
        fn start(&self,rate:u32,ch:u16,ms:u32,mut send:Box<dyn FnMut(&[i16])+Send>)->Result<Box<dyn Closeable>,MediaError>{
            send(&vec![0;(rate*ms/1000) as usize*ch as usize]); Ok(Box::new(SilentBlock))
        }
    }
    #[test]
    fn silent_mic_uplink_over_loopback(){
        use cars_core::net::{OsNetStack,ScopedAddress};
        use std::net::{IpAddr,Ipv4Addr,UdpSocket};
        let receiver=UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let target=MicrophoneUplink::new(OsNetStack::shared(),ScopedAddress::unscoped(IpAddr::V4(Ipv4Addr::LOCALHOST)),receiver.local_addr().unwrap().port());
        for opus in [false,true]{
            let mut cfg=MicrophoneConfig::new("speechrecognition",if opus{48000}else{16000},1,100,20,vec![0u8;32]);
            if opus { cfg.codec=cars_airplay::AudioCodecKind::Opus; }
            let sender=open_microphone_sender_from(&cfg,&target,&cars_core::no_diag(),&SilentBlock,&["127.0.0.1:0".parse().unwrap()]).unwrap();
            sender.start();
            let mut packet=[0u8;2048];
            assert!(receiver.recv(&mut packet).unwrap()>12);
            sender.close();
            assert!(sender.stats().udp_sent>=1);
        }
    }
}
