// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/carplay/CarPlayLink.kt).

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cars_airplay::{AirPlayMediaHandler, AirPlaySession, IapTunnelHandler, Session, SessionHandle};
use cars_core::time::{NanoClock, system_nano_clock};
use cars_media::ScreenKind;
use cars_plist::Dict;
use parking_lot::ReentrantMutex;

use super::control::CarPlayControl;
use crate::phone::{PhoneControl, PhoneLink};

pub type Keyframes = Arc<dyn Fn(ScreenKind) + Send + Sync>;

/// A live CarPlay session: its keys and touches (CarPlayControl) and its night mode; a keyframe goes through
/// `keyframes`, the screens' rate-limited request (CarPlayMediaSink::keyframe).
pub struct CarPlayLink {
    session: Arc<AirPlaySession>,
    keyframes: Keyframes,
    nano_time: NanoClock,
    control: Arc<CarPlayControl>,
    heard_nanos: AtomicU64,
}

impl CarPlayLink {
    pub fn new(session: Arc<AirPlaySession>, keyframes: Keyframes) -> Self {
        Self::with_clock(session, keyframes, system_nano_clock())
    }

    pub fn with_clock(session: Arc<AirPlaySession>, keyframes: Keyframes, nano_time: NanoClock) -> Self {
        Self {
            control: Arc::new(CarPlayControl::new(session.clone())),
            heard_nanos: AtomicU64::new(nano_time()),
            session,
            keyframes,
            nano_time,
        }
    }

    pub fn session(&self) -> &Arc<AirPlaySession> {
        &self.session
    }

    /// The iPhone spoke on this session: its feedback comes every two seconds while it is there.
    pub fn heard(&self) {
        self.heard_nanos.store((self.nano_time)(), Ordering::Release);
    }
}

impl PhoneLink for CarPlayLink {
    fn control(&self) -> Arc<dyn PhoneControl> {
        self.control.clone()
    }

    fn night_mode(&self, on: bool) -> bool {
        self.session.set_night_mode(on)
    }

    fn keyframe(&self, screen: ScreenKind) {
        (self.keyframes)(screen);
    }

    fn heard_nanos(&self) -> u64 {
        self.heard_nanos.load(Ordering::Acquire)
    }

    fn cluster_ui(&self, shown: bool) -> bool {
        self.session.set_cluster_ui_shown(shown)
    }
}

type Report = Arc<dyn Fn(Option<Arc<dyn PhoneLink>>) + Send + Sync>;

/// The live link of a CarPlay connection, told to `report`: each session as it goes active, and None as that one
/// ends. A session that ends after another went active, or a /info probe or pairing retry, which never does, leaves
/// the link as it is: resetting for them would cut a drag on the live session short, and its release would never
/// reach the iPhone. DiPlay reports a session active on every RECORD: the live one is reported again as the same
/// link.
pub struct CarPlayLinks {
    keyframes: Keyframes,
    nano_time: NanoClock,
    report: Report,
    live: ReentrantMutex<RefCell<Option<Arc<CarPlayLink>>>>,
}

impl CarPlayLinks {
    pub fn new(keyframes: Keyframes, report: Report) -> Self {
        Self::with_clock(keyframes, system_nano_clock(), report)
    }

    pub fn with_clock(keyframes: Keyframes, nano_time: NanoClock, report: Report) -> Self {
        Self {
            keyframes,
            nano_time,
            report,
            live: ReentrantMutex::new(RefCell::new(None)),
        }
    }

    /// The link of the session that went active last and has not ended.
    pub fn live(&self) -> Option<Arc<CarPlayLink>> {
        self.live.lock().borrow().clone()
    }

    pub fn active(&self, session: &Arc<AirPlaySession>) {
        let guard = self.live.lock();
        let current = guard
            .borrow()
            .as_ref()
            .filter(|link| Arc::ptr_eq(&link.session, session))
            .cloned();
        let link = current.unwrap_or_else(|| {
            Arc::new(CarPlayLink::with_clock(
                session.clone(),
                self.keyframes.clone(),
                self.nano_time.clone(),
            ))
        });
        *guard.borrow_mut() = Some(link.clone());
        (self.report)(Some(link));
    }

    pub fn ended(&self, session: &Arc<AirPlaySession>) {
        let guard = self.live.lock();
        let is_live = guard
            .borrow()
            .as_ref()
            .is_some_and(|link| Arc::ptr_eq(&link.session, session));
        if !is_live {
            return;
        }
        *guard.borrow_mut() = None;
        (self.report)(None);
    }

    /// A retired bring-up's sessions end unheard: the live link, if `owned` names its session, ends now instead,
    /// so the app lets go of the session.
    pub fn retired(&self, owned: impl Fn(&Arc<AirPlaySession>) -> bool) {
        let guard = self.live.lock();
        let live = guard.borrow().as_ref().map(|link| link.session.clone());
        if let Some(session) = live.filter(|session| owned(session)) {
            self.ended(&session);
        }
    }

    /// `session`'s feedback: the live link's sign of life, another session's none.
    pub fn heard(&self, session: &Session) {
        let guard = self.live.lock();
        let link = guard
            .borrow()
            .as_ref()
            .filter(|link| link.session.id() == session.id())
            .cloned();
        if let Some(link) = link {
            link.heard();
        }
    }
}

struct ReportingFeedback {
    engine: Arc<dyn AirPlayMediaHandler>,
    heard: Arc<dyn Fn(&Session) + Send + Sync>,
}

impl AirPlayMediaHandler for ReportingFeedback {
    fn on_screen(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<u16> {
        self.engine.on_screen(session, stream_type, stream)
    }

    fn on_audio(&self, session: &Session, stream_type: i32, stream: &Dict) -> Option<Dict> {
        self.engine.on_audio(session, stream_type, stream)
    }

    fn on_data_stream(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        self.engine.on_data_stream(session, stream)
    }

    fn on_buffered_audio(&self, session: &Session, stream: &Dict) -> Option<Dict> {
        self.engine.on_buffered_audio(session, stream)
    }

    fn on_buffered_audio_control(&self, session: &Session, method: &str, body: &Dict) -> Option<Dict> {
        self.engine.on_buffered_audio_control(session, method, body)
    }

    fn on_feedback(&self, session: &Session) -> Option<Dict> {
        (self.heard)(session);
        self.engine.on_feedback(session)
    }

    fn on_teardown(&self, session: &Session, stream_type: i32) {
        self.engine.on_teardown(session, stream_type);
    }

    fn on_session_closed(&self, session: &Session) {
        self.engine.on_session_closed(session);
    }

    fn set_iap_tunnel_handler(&self, handler: Option<IapTunnelHandler>) {
        self.engine.set_iap_tunnel_handler(handler);
    }

    fn on_setup_response_sent(&self, session: &Session) {
        self.engine.on_setup_response_sent(session);
    }

    fn on_audio_duck(&self, session: &Session, ducked: bool, params: &Dict) {
        self.engine.on_audio_duck(session, ducked, params);
    }
}

/// This media handler, telling `heard` first of each feedback the iPhone sends, the session's sign of life.
pub fn reporting_feedback(
    engine: Arc<dyn AirPlayMediaHandler>,
    heard: Arc<dyn Fn(&Session) + Send + Sync>,
) -> Arc<dyn AirPlayMediaHandler> {
    Arc::new(ReportingFeedback { engine, heard })
}

#[cfg(test)]
pub(crate) mod idle {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use cars_airplay::{
        AirPlayConfig, AirPlayDisplayConfig, AirPlayIdentity, AirPlayMediaHandler, AirPlaySession,
        AirPlaySessionListener, PairingStore,
    };
    use cars_core::net::{OsNetStack, TcpConn};
    use cars_crypto::OsRandom;

    struct DetachedConn;

    impl TcpConn for DetachedConn {
        fn peer_addr(&self) -> std::io::Result<SocketAddr> {
            Err(std::io::ErrorKind::NotConnected.into())
        }

        fn local_addr(&self) -> std::io::Result<SocketAddr> {
            Err(std::io::ErrorKind::NotConnected.into())
        }

        fn read(&self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }

        fn write_all(&self, _data: &[u8]) -> std::io::Result<()> {
            Err(std::io::ErrorKind::NotConnected.into())
        }

        fn set_read_timeout_millis(&self, _timeout_millis: Option<u64>) -> std::io::Result<()> {
            Ok(())
        }

        fn set_nodelay(&self, _on: bool) -> std::io::Result<()> {
            Ok(())
        }

        fn set_keepalive(&self, _on: bool) -> std::io::Result<()> {
            Ok(())
        }

        fn set_linger_zero(&self) -> std::io::Result<()> {
            Ok(())
        }

        fn shutdown(&self) {}
    }

    struct Nothing;

    impl AirPlaySessionListener for Nothing {}

    impl AirPlayMediaHandler for Nothing {}

    /// A CarPlay session with no iPhone behind it: nothing it sends goes out.
    pub(crate) fn idle_session() -> Arc<AirPlaySession> {
        AirPlaySession::new(
            Box::new(DetachedConn),
            OsNetStack::shared(),
            AirPlayConfig::new(
                "test",
                "02:00:00:00:00:02",
                "02:00:00:00:00:01",
                "1.0",
                AirPlayDisplayConfig::new(800, 480),
            ),
            AirPlayIdentity::generate(&OsRandom),
            Arc::new(PairingStore::new(None)),
            None,
            Arc::new(Nothing),
            Arc::new(Nothing),
            Arc::new(OsRandom),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use cars_airplay::MediaSink;
    use cars_core::{Closeable, no_diag};
    use cars_media::lines::NullLineFactory;
    use cars_media::{CarPlayMediaSink, VideoFrame, VideoOutput};
    use parking_lot::Mutex;

    use super::idle::idle_session;
    use super::*;

    struct NoOutput;

    impl VideoOutput for NoOutput {
        fn present(&self, _screen: ScreenKind, _frame: VideoFrame) {}

        fn active(&self, _screen: ScreenKind, _active: bool) {}
    }

    type Reported = Arc<Mutex<Vec<Option<Arc<dyn PhoneLink>>>>>;

    fn recording_links() -> (Reported, CarPlayLinks) {
        let reported = Reported::default();
        let sink = reported.clone();
        let links = CarPlayLinks::new(Arc::new(|_| {}), Arc::new(move |link| sink.lock().push(link)));
        (reported, links)
    }

    fn address(link: &Option<Arc<dyn PhoneLink>>) -> *const () {
        Arc::as_ptr(link.as_ref().unwrap()).cast()
    }

    #[test]
    fn a_keyframe_takes_the_screens_rate_limited_request() {
        let sink = CarPlayMediaSink::new(Arc::new(NoOutput), Arc::new(NullLineFactory), None, no_diag()).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        sink.set_video_recovery_handler(
            110,
            Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })),
        );
        let target = sink.clone();
        let link = CarPlayLink::new(idle_session(), Arc::new(move |screen| target.keyframe(screen)));

        link.keyframe(ScreenKind::Main);
        link.keyframe(ScreenKind::Main);
        let deadline = Instant::now() + Duration::from_secs(5);
        while asked.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(200));

        assert_eq!(asked.load(Ordering::SeqCst), 1);
        sink.close();
    }

    #[test]
    fn the_link_is_carplays_with_the_sessions_night_mode() {
        let session = idle_session();
        let link = CarPlayLink::new(session.clone(), Arc::new(|_| {}));

        assert!(!link.night_mode(true));
        assert!(Arc::ptr_eq(link.session(), &session));
    }

    #[test]
    fn a_session_is_the_link_from_going_active_to_its_end() {
        let (reported, links) = recording_links();
        let session = idle_session();

        links.active(&session);
        assert!(Arc::ptr_eq(links.live().unwrap().session(), &session));
        links.ended(&session);

        let reported = reported.lock();
        assert_eq!(reported.len(), 2);
        assert!(reported[0].is_some());
        assert!(reported[1].is_none());
        assert!(links.live().is_none());
    }

    #[test]
    fn a_session_reported_active_again_stays_the_same_link() {
        let (reported, links) = recording_links();
        let session = idle_session();

        links.active(&session);
        links.active(&session);
        links.active(&idle_session());

        let reported = reported.lock();
        assert_eq!(reported.len(), 3);
        assert_eq!(address(&reported[0]), address(&reported[1]));
        assert_ne!(address(&reported[1]), address(&reported[2]));
    }

    #[test]
    fn a_retired_bring_up_ends_only_its_own_live_link() {
        let (reported, links) = recording_links();
        let session = idle_session();
        links.active(&session);

        links.retired(|_| false);
        assert!(links.live().is_some());
        links.retired(|retired| Arc::ptr_eq(retired, &session));

        assert!(links.live().is_none());
        let reported = reported.lock();
        assert_eq!(reported.len(), 2);
        assert!(reported[1].is_none());
    }

    #[test]
    fn a_session_that_never_went_active_leaves_the_link() {
        let (reported, links) = recording_links();
        links.active(&idle_session());

        links.ended(&idle_session());

        assert_eq!(reported.lock().len(), 1);
    }

    #[test]
    fn the_end_of_a_session_replaced_since_leaves_the_link() {
        let (reported, links) = recording_links();
        let first = idle_session();
        let second = idle_session();
        links.active(&first);
        links.active(&second);

        links.ended(&first);

        let reported = reported.lock();
        assert_eq!(reported.len(), 2);
        assert!(reported.iter().all(Option::is_some));
        assert!(Arc::ptr_eq(links.live().unwrap().session(), &second));
    }

    #[test]
    fn the_live_sessions_feedback_marks_its_link_heard() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock = now.clone();
        let reported = Reported::default();
        let sink = reported.clone();
        let links = CarPlayLinks::with_clock(
            Arc::new(|_| {}),
            Arc::new(move || clock.load(Ordering::SeqCst)),
            Arc::new(move |link| sink.lock().push(link)),
        );
        let session = idle_session();
        links.active(&session);
        let heard_nanos = || reported.lock()[0].as_ref().unwrap().heard_nanos();

        now.store(9_000, Ordering::SeqCst);
        let other: Session = idle_session();
        links.heard(&other);
        assert_eq!(heard_nanos(), 1_000);
        let live: Session = session;
        links.heard(&live);
        assert_eq!(heard_nanos(), 9_000);
    }

    #[test]
    fn feedback_reaches_the_link_and_diplays_engine_alike() {
        struct Engine(Dict);

        impl AirPlayMediaHandler for Engine {
            fn on_feedback(&self, _session: &Session) -> Option<Dict> {
                Some(self.0.clone())
            }
        }

        let heard: Arc<Mutex<Vec<cars_airplay::SessionId>>> = Arc::default();
        let answer = cars_plist::dict! { "streams" => Vec::<cars_plist::Value>::new() };
        let session: Session = idle_session();
        let recorder = heard.clone();

        let media = reporting_feedback(
            Arc::new(Engine(answer.clone())),
            Arc::new(move |session| recorder.lock().push(session.id())),
        );

        assert_eq!(media.on_feedback(&session), Some(answer));
        assert_eq!(*heard.lock(), vec![session.id()]);
    }
}
