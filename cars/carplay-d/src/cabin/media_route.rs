//! Cabin music only. All audiod I/O runs in the existing PCM writer, never in RTP.
use super::focus;
use parking_lot::Mutex;
use std::{
    io::{self, Read, Write},
    os::{fd::FromRawFd, unix::net::UnixStream},
    sync::Arc,
    time::{Duration, Instant},
};

const SOCKET: &str = "/var/run/audiod/audiod.sock";
const DUMP: &str = "stream-dump\n";
const PROBE: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_secs(2);

#[derive(Default, Debug)]
struct View {
    ours: bool,
    shared: bool,
    busy: bool,
    music: bool,
}

fn invalid() -> io::Error { io::ErrorKind::InvalidData.into() }

// INFOZ prints one record per stream, including role/volume/sink_dev.
// A broken reply must never look like an empty list.
fn parse(reply: &str, us: &str) -> io::Result<View> {
    let mut lines = reply.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("stream list:") { return Err(invalid()); }
    let mut view = View::default();
    let mut next = lines.next();
    let mut media_seen = false;
    while let Some(line) = next {
        if line == "ok" && lines.next().is_none() { return Ok(view); }
        let name = line.strip_prefix("stream:").ok_or_else(invalid)?.trim();
        if name.is_empty() { return Err(invalid()); }
        let (mut pcm, mut owner, mut sink, mut role, mut enabled) = ("", "", "", "", "");
        loop {
            next = lines.next();
            let Some(field) = next else { return Err(invalid()) };
            if field.starts_with("stream:") || field == "ok" { break; }
            let (key, val) = field.split_once(':').ok_or_else(invalid)?;
            let slot = match key {
                "pcm" => &mut pcm, "owner" => &mut owner, "sink" => &mut sink,
                "enabled" => &mut enabled, "role" => &mut role, _ => continue,
            };
            if !slot.is_empty() { return Err(invalid()); }
            *slot = val.trim();
        }
        if owner.is_empty() || sink.is_empty() || pcm.is_empty() || !matches!(enabled,"0"|"1") {
            return Err(invalid());
        }
        let cabin = enabled == "1" && sink == "SINK_CABIN";
        if cabin && (owner == "master-source-controller"
            || matches!(name, "a2dp" | "chromium-app")
            || matches!(pcm, "a2dp" | "chromium-app" | "chromium_app")) {
            view.music = true;
        }
        if cabin && matches!(role, "ROLE_CALL" | "ROLE_SOC_CALL" | "ROLE_EMERGENCY"
            | "ROLE_RING_TONE" | "ROLE_VIDEOCHAT") {
            view.busy = true;
        }
        if name == "mediaserver" {
            if media_seen || pcm != "mediaserver" { return Err(invalid()); }
            media_seen = true;
            if !cabin { view.busy = true; }
            if owner == us { view.ours = true; }
            else if cabin { view.shared = true; }
        } else if pcm == "mediaserver" {
            if cabin { view.shared = true; }
            else if enabled == "1" { view.busy = true; }
        } else if cabin && role == "ROLE_MUSIC" && owner != "master-source-controller"
            && !matches!(name,"a2dp" | "chromium-app") {
            view.busy = true;
        }
    }
    Err(invalid())
}

// Linux AF_UNIX can block on a full accept queue even before the first write.
fn request(path: &str, cmd: &str) -> io::Result<String> {
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path.len() >= addr.sun_path.len() { return Err(invalid()); }
    addr.sun_family = libc::AF_UNIX as _;
    for (to, from) in addr.sun_path.iter_mut().zip(path.bytes()) { *to = from as _; }
    let mut sock = unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        if fd < 0 { return Err(io::Error::last_os_error()); }
        let socket = UnixStream::from_raw_fd(fd);
        if libc::connect(fd, (&addr as *const libc::sockaddr_un).cast(), std::mem::size_of_val(&addr) as _) < 0 {
            return Err(io::Error::last_os_error());
        }
        socket
    };
    sock.set_nonblocking(false)?;
    sock.set_write_timeout(Some(Duration::from_millis(150)))?;
    sock.write_all(cmd.as_bytes())?;
    let until = Instant::now() + Duration::from_millis(200);
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    while data.len() < 65536 {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err(io::ErrorKind::TimedOut.into()); }
        sock.set_read_timeout(Some(left))?;
        let n = sock.read(&mut buf)?;
        if n == 0 || n + data.len() > 65536 { return Err(invalid()); }
        data.extend_from_slice(&buf[..n]);
        if data.starts_with(b"error") { return Err(io::Error::other("audiod rejected request")); }
        if data == b"ok\n" || data.ends_with(b"\nok\n") {
            return String::from_utf8(data).map_err(|_| invalid());
        }
    }
    Err(invalid())
}

#[derive(Default)]
struct Inner {
    users: usize,
    issued: bool,
    closed: bool,
    probe: Option<Instant>,
    ready: bool,
    focus: Option<UnixStream>,
    can_pause: bool,
}

pub(super) struct MediaRoute {
    path: String,
    owner: String,
    inner: Mutex<Inner>,
    state: Mutex<&'static str>, // status requests never wait on socket I/O
}

impl Default for MediaRoute {
    fn default() -> Self {
        Self {
            path: SOCKET.into(), owner: format!("carplay-d-{}", std::process::id()),
            inner: Mutex::default(), state: Mutex::new("idle"),
        }
    }
}

impl MediaRoute {
    pub(super) fn attach_focus(&self) { self.inner.lock().focus = focus::take_channel(); }

    pub(super) fn status(&self) -> &'static str { *self.state.lock() }

    fn report(&self, state: &'static str) {
        let mut old = self.state.lock();
        if *old != state {
            *old = state;
            tracing::info!("CarPlay media route: {state}");
        }
    }

    fn view(&self) -> io::Result<View> {
        parse(&request(&self.path, DUMP)?, &self.owner)
    }

    fn release_owned(&self, inner: &mut Inner) -> io::Result<()> {
        if inner.issued {
            if self.view()?.ours {
                request(&self.path, &format!("stream {} disable mediaserver\n", self.owner))?;
            }
            inner.issued = false;
        }
        Ok(())
    }

    fn defer(&self, inner: &mut Inner, reason: &'static str) -> io::Result<bool> {
        self.release_owned(inner)?;
        self.report(reason);
        Ok(false)
    }

    fn probe(&self, inner: &mut Inner) -> io::Result<bool> {
        let mut view = self.view()?;
        if !view.ours { inner.issued = false; }
        if view.busy { return self.defer(inner,"busy"); }
        let once = std::mem::take(&mut inner.can_pause);
        let checked = view.music;
        if checked {
            match focus::check(&mut inner.focus,once) {
                focus::IDLE => (),
                focus::WAIT => return self.defer(inner,"pausing"),
                focus::PLAYING => return self.defer(inner,"music_active"),
                focus::CALL => { inner.can_pause = once; return self.defer(inner,"call"); }
                _ => return self.defer(inner,"focus_unavailable"),
            }
        }
        if !view.ours && !view.shared {
            // No writes before a complete snapshot. An ACK alone is not a route.
            inner.issued = true;
            request(&self.path, &format!("stream {} enable mediaserver cabin\n", self.owner))?;
            view = self.view()?;
            if !view.ours { inner.issued = false; }
            if !view.ours && !view.shared && !view.busy { return Err(invalid()); }
        }
        if view.busy || (view.music && !checked) { return self.defer(inner,"busy"); }
        self.report(if view.ours && inner.issued { "owned" } else { "shared" });
        Ok(true)
    }

    fn finish(&self, inner: &mut Inner) {
        inner.probe = None;
        inner.ready = false;
        if let Err(e) = self.release_owned(inner) {
            tracing::warn!("CarPlay media route release: {e}");
            self.report("release_failed");
        } else if self.status() != "unavailable" {
            self.report("idle");
        }
    }

    pub(super) fn shutdown(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        self.finish(&mut inner);
    }

    pub(super) fn playback(self: &Arc<Self>) -> Playback {
        Playback { route: self.clone(), last: None }
    }
}

// Several RTP streams can overlap. Only the last writer may release our route.
pub(super) struct Playback {
    route: Arc<MediaRoute>,
    last: Option<Instant>,
}

impl Playback {
    pub(super) fn tick(&mut self, now: Instant, audible: bool) -> io::Result<bool> {
        if self.last.is_some_and(|t| now.duration_since(t) >= IDLE) { self.stop(); }
        if !audible && self.last.is_none() { return Ok(false); }
        let mut inner = self.route.inner.lock();
        if inner.closed { return Ok(false); }
        if self.last.is_none() {
            if inner.users == 0 { inner.can_pause = true; }
            inner.users += 1;
        }
        if audible { self.last = Some(now); }
        let delay = if self.route.status()=="pausing" { Duration::from_millis(160) } else { PROBE };
        if audible && inner.probe.is_none_or(|t| now.duration_since(t) >= delay) {
            inner.probe = Some(now);
            inner.ready = false;
            match self.route.probe(&mut inner) {
                Ok(ready) => inner.ready = ready,
                Err(e) => {
                    self.route.report("unavailable");
                    return Err(e);
                }
            }
        }
        Ok(inner.ready)
    }

    fn stop(&mut self) {
        if self.last.take().is_none() { return; }
        let mut inner = self.route.inner.lock();
        inner.users -= 1;
        if inner.users == 0 && !inner.closed { self.route.finish(&mut inner); }
    }
}

impl Drop for Playback {
    fn drop(&mut self) { self.stop(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::{BufRead, BufReader}, os::unix::net::UnixListener,
        sync::atomic::{AtomicUsize, Ordering}, thread};

    const EMPTY: &str = "\nstream list:\nok\n";
    const OK: &str = "ok\n";
    const OURS: &str = "\nstream list:\n\nstream: mediaserver\n\towner: cp-test\n\trole: ROLE_MUSIC\n\tenabled: 1\n\tpersist: 0\n\tpcm: mediaserver\n\tsink: SINK_CABIN\n\tvolume: 1.000000\n\tsink_dev: SINK_DEV_MEDIA1\nok\n";
    const SHARED: &str = "stream list:\nstream: usb\nowner: stock\npcm: mediaserver\nsink: SINK_CABIN\nenabled: 1\nok\n";
    const BT: &str = "stream list:\nstream: a2dp\nowner: master-source-controller\npcm: a2dp\nsink: SINK_CABIN\nenabled: 1\nok\n";
    const ON: &str = "stream cp-test enable mediaserver cabin\n";
    const OFF: &str = "stream cp-test disable mediaserver\n";

    // The mock records every line, including any unexpected writes on drop.
    fn scenario(script: &[(&str, &str)], run: impl FnOnce(Arc<MediaRoute>)) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = format!("/tmp/cp-audio-{}-{}.sock", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let listener = UnixListener::bind(&path).unwrap();
        let route = Arc::new(MediaRoute {path: path.clone(), owner: "cp-test".into(), ..Default::default()});
        thread::scope(|pool| {
            let worker = pool.spawn(|| {
                let mut log = vec![];
                for c in listener.incoming() {
                    let mut c = BufReader::new(c.unwrap());
                    let mut line = String::new();
                    c.read_line(&mut line).unwrap();
                    if line == "stop\n" { break; }
                    let reply = script.get(log.len()).map(|s|s.1).unwrap_or("error unexpected\n");
                    log.push(line);
                    if reply == "stall" { thread::sleep(Duration::from_millis(320)); }
                    else { let _ = c.get_mut().write_all(reply.as_bytes()); }
                }
                log
            });
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(route)));
            UnixStream::connect(&path).unwrap().write_all(b"stop\n").unwrap();
            let log = worker.join().unwrap();
            std::fs::remove_file(&path).unwrap();
            if let Err(e) = result { std::panic::resume_unwind(e); }
            assert_eq!(log, script.iter().map(|s|s.0).collect::<Vec<_>>());
        });
    }

    #[test]
    fn inactive_disabled_or_malformed() {
        for bad in ["ok\n", "stream list:\nstream: mediaserver\nok\n",
            "stream list:\nstream: xxx\n", "stream list:\nbroken\nok\n"] {
            assert!(parse(bad, "cp-test").is_err());
        }
        assert!(parse(&OURS.replace("enabled: 1","enabled: 0"), "other").unwrap().busy);
        assert!(parse(&SHARED.replace("SINK_CABIN","SINK_BT_HEADSET"), "other").unwrap().busy);
        assert!(parse(&BT.replace("a2dp","chromium-app").replace("master-source-controller","other"), "other").unwrap().music);
        assert!(parse(&BT.replace("a2dp","voice").replace("master-source-controller","phone\nrole: ROLE_CALL"), "other").unwrap().busy);
        assert!(!parse(&BT.replace("enabled: 1","enabled: 0"), "other").unwrap().busy);
    }

    #[test]
    fn share_alias_or_existing_cabin_without_writes() {
        for shared in [SHARED, &OURS.replace("cp-test","other")] {
            scenario(&[(DUMP,shared)], |r| {
                let mut p = r.playback();
                assert!(p.tick(Instant::now(), true).unwrap());
                assert_eq!(r.status(),"shared");
            });
        }
    }

    #[test]
    fn overlapping_music_and_silence_release_only_once() {
        scenario(&[(DUMP,EMPTY),(ON,OK),(DUMP,OURS),(DUMP,OURS),(OFF,OK)], |r| {
            let t = Instant::now();
            let (mut a,mut b) = (r.playback(),r.playback());
            assert!(!a.tick(t,false).unwrap());
            assert!(a.tick(t,true).unwrap());
            assert!(b.tick(t,true).unwrap());
            drop(a);
            assert_eq!(r.status(),"owned");
            assert!(!b.tick(t+IDLE,false).unwrap());
            assert_eq!(r.status(),"idle");
        });
    }

    #[test]
    fn changed_owner_is_never_disabled() {
        scenario(&[(DUMP,EMPTY),(ON,OK),(DUMP,OURS),(DUMP,&OURS.replace("cp-test","foreign"))], |r| {
            assert!(r.playback().tick(Instant::now(),true).unwrap());
        });
    }

    #[test]
    fn busy_then_free_then_takeover() {
        let both = OURS.trim_end_matches("ok\n").to_owned()+BT.trim_start_matches("stream list:\n");
        scenario(&[(DUMP,BT),(DUMP,EMPTY),(ON,OK),(DUMP,OURS),(DUMP,&both),(DUMP,&both),(OFF,OK)], |r| {
            let t=Instant::now();
            let mut p = r.playback();
            assert!(!p.tick(t,true).unwrap());
            assert_eq!(r.status(),"focus_unavailable");
            assert!(p.tick(t+PROBE,true).unwrap());
            assert!(!p.tick(t+PROBE*2,true).unwrap());
            assert_eq!(r.status(),"focus_unavailable");
        });
    }

    #[test]
    fn ack_without_route_and_lost_reply() {
        for script in [vec![(DUMP,EMPTY),(ON,OK),(DUMP,EMPTY)],
                       vec![(DUMP,EMPTY),(ON,""),(DUMP,OURS),(OFF,OK)],
                       vec![(DUMP,EMPTY),(ON,"error denied\n"),(DUMP,SHARED)],
                       vec![(DUMP,"stall")],vec![(DUMP,"stream list:\n")]] {
            scenario(&script, |r| {
                assert!(r.playback().tick(Instant::now(),true).is_err());
                assert_eq!(r.status(),"unavailable");
            });
        }
    }

    #[test]
    fn service_shutdown_drains_active_route_once() {
        scenario(&[(DUMP,EMPTY),(ON,OK),(DUMP,OURS),(DUMP,OURS),(OFF,OK)], |r| {
            let mut p=r.playback();
            assert!(p.tick(Instant::now(),true).unwrap());
            r.shutdown();
            assert!(!p.tick(Instant::now(),true).unwrap());
            r.shutdown();
        });
    }

    #[test]
    fn paused_music_releases_focus_even_when_a2dp_remains_enabled() {
        let both = OURS.trim_end_matches("ok\n").to_owned()+BT.trim_start_matches("stream list:\n");
        scenario(&[(DUMP,BT),(DUMP,BT),(ON,OK),(DUMP,&both),(DUMP,&both),
                   (DUMP,&both),(OFF,OK),(DUMP,BT)], |r| {
            let (local,mut remote)=UnixStream::pair().unwrap();
            r.inner.lock().focus=Some(local);
            let responder=thread::spawn(move||{
                for (expected,reply) in [(1,focus::WAIT),(0,focus::IDLE),(0,focus::PLAYING),(0,focus::PLAYING)] {
                    let mut cmd=[0u8];remote.read_exact(&mut cmd).unwrap();
                    assert_eq!(cmd[0],expected);
                    remote.write_all(&[reply]).unwrap();
                }
            });
            let mut p=r.playback();
            let t=Instant::now();
            assert!(!p.tick(t,true).unwrap());
            assert_eq!(r.status(),"pausing");
            assert!(p.tick(t+Duration::from_millis(200),true).unwrap());
            assert_eq!(r.status(),"owned");
            assert!(!p.tick(t+Duration::from_millis(1200),true).unwrap());
            assert!(!p.tick(t+Duration::from_millis(2200),true).unwrap());
            assert_eq!(r.status(),"music_active");
            responder.join().unwrap();
        });
    }

    #[test]
    fn active_call_blocks_pause_and_enable() {
        let call = BT.trim_end_matches("ok\n").to_owned()+
            "stream: voice\nowner: phone\npcm: call\nsink: SINK_CABIN\nrole: ROLE_CALL\nenabled: 1\nok\n";
        scenario(&[(DUMP,&call)], |r| {
            assert!(!r.playback().tick(Instant::now(),true).unwrap());
        });
    }

    #[test]
    fn unavailable_falls_back_without_poisoning_next_page() {
        use super::super::Cabin;
        scenario(&[(DUMP,"error not available\n")], |r| {
            let c=Cabin { route:r, ..Default::default() };
            let (id,f)=track();
            let page=c.new_page();
            assert!(!c.output(&id,true,&[100;32],&f,false));
            c.grant(page,false,false,true);
            assert!(c.output(&id,true,&[100;32],&f,false));
            for _ in 0..100 {
                if c.status()["audio"]=="fallback" { break; }
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(c.status()["audio"],"fallback");
            assert!(!c.output(&id,true,&[100;32],&f,false));
            c.grant(c.new_page(),false,false,true);
            assert_eq!(c.status()["audio"],"waiting");
            c.disconnect();
        });
    }

    fn track()->(cars_airplay::AudioStreamId,cars_airplay::AudioFormat) {
        use cars_airplay::*;
        (AudioStreamId{stream_type:102,audio_type:"media".into()},
         AudioFormat{codec:AudioCodecKind::Lpcm, sample_rate:48000, channels:2,
            payload_type:96, audio_type:"media".into(),rtp_clock_rate:48000})
    }

    #[test]
    #[ignore = "requires isolated ALSA file sink under /tmp and stock aplay"]
    fn writer_to_alsa() {
        use super::super::Cabin;
        assert_eq!(std::env::var("ALSA_CONFIG_PATH").unwrap(),"/test-asound.conf");
        scenario(&[(DUMP,EMPTY),(ON,OK),(DUMP,OURS),(DUMP,OURS),(OFF,OK)], |r| {
            let c=Cabin{route:r,..Default::default()};
            let (id,f)=track();
            let page=c.new_page();
            c.grant(page,false,false,true);
            for _ in 0..14 {assert!(c.output(&id,true,&[1000;960],&f,false));}
            c.stop_output(&id);
            for _ in 0..180 {
                if std::fs::metadata("/tmp/music.raw").is_ok_and(|m|m.len()>0) &&
                    c.route.status()=="idle" { break; }
                thread::sleep(Duration::from_millis(10));
            }
            let raw=std::fs::read("/tmp/music.raw").unwrap();
            let count=raw.chunks_exact(2).filter(|s|*s==720i16.to_le_bytes()).count();
            println!("ALSA captured {count} nonzero S16_LE samples");
            assert_eq!(count,14*960);
            assert_eq!(c.route.status(),"idle");
            let mut alert=id.clone();
            alert.audio_type="alert".into();
            for _ in 0..8 {assert!(c.output(&alert,true,&[500;960],&f,false));}
            c.stop_output(&alert);
            for _ in 0..120 {
                if std::fs::metadata("/tmp/ann.raw").is_ok_and(|m|m.len()>=8*960*2) {break;}
                thread::sleep(Duration::from_millis(10));
            }
            let prompt=std::fs::read("/tmp/ann.raw").unwrap();
            assert_eq!(prompt.chunks_exact(2).filter(|s| *s==360i16.to_le_bytes()).count(),8*960);
            assert_eq!(c.route.status(),"idle");
        });
    }
}
