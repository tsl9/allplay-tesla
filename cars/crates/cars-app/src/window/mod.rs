// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/media/VideoWindow.kt, io/github/numberonebot/chairplay/media/WindowLoop.kt, io/github/numberonebot/chairplay/media/WindowInput.kt).

#![allow(dead_code)]

pub mod demo;
mod direct_touch;
mod fonts;
pub mod input;
pub mod media_keys;
mod notice;
pub mod renderer;

use std::cell::RefCell;
use std::mem;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use cars_media::{ScreenKind, VideoFrame, VideoOutput};
use cars_session::data::bus::PhoneDataBus;
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Fullscreen, Window, WindowAttributes, WindowId};

use direct_touch::{DirectTouch, TouchGate};
pub use fonts::SystemFonts;
use input::{
    ContentArea, InputEvent, PointerSource, PointerTracker, ScrollDelta, ScrollDrag, WheelAccumulator, WindowDrag,
    content_area, letterbox,
};
use media_keys::MediaKeys;
use notice::NoticeFont;
use renderer::Renderer;

use crate::hud::window::HudWindow;
use crate::input::key_controls::WheelAction;

const HUD_TICK: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowConfig {
    pub title: String,
    /// The window's opening size in logical pixels, and the placeholder's shape before any picture.
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    pub wheel: WheelAction,
    pub wheel_invert: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: "cars".to_owned(),
            width: 800,
            height: 480,
            fullscreen: false,
            wheel: WheelAction::Scroll,
            wheel_invert: false,
        }
    }
}

enum UserEvent {
    Wake,
    WakeCluster,
    Title(String),
    FontsLoaded,
    ToggleFullscreen,
    Close,
    OpenHud(Arc<PhoneDataBus>),
    RefreshHud,
    DirectTouch(DirectTouch),
}

struct Shared {
    latest: Mutex<Option<VideoFrame>>,
    shown: Mutex<Option<VideoFrame>>,
    notice: Mutex<Option<String>>,
    clear: AtomicBool,
    wake_pending: AtomicBool,
    cluster: Option<ClusterPicture>,
    hud_pending: AtomicBool,
    proxy: Mutex<EventLoopProxy<UserEvent>>,
}

struct ClusterPicture {
    latest: Mutex<Option<VideoFrame>>,
    clear: AtomicBool,
    wake_pending: AtomicBool,
    open: AtomicBool,
}

impl ClusterPicture {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            clear: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
            open: AtomicBool::new(true),
        }
    }
}

impl Shared {
    fn send(&self, event: UserEvent) {
        let _ = self.proxy.lock().send_event(event);
    }

    fn wake(&self) {
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            self.send(UserEvent::Wake);
        }
    }

    fn open_cluster(&self) -> Option<&ClusterPicture> {
        self.cluster
            .as_ref()
            .filter(|picture| picture.open.load(Ordering::Acquire))
    }

    fn wake_cluster(&self, picture: &ClusterPicture) {
        if !picture.wake_pending.swap(true, Ordering::AcqRel) {
            self.send(UserEvent::WakeCluster);
        }
    }

    fn present_cluster(&self, frame: VideoFrame) {
        if let Some(picture) = self.open_cluster() {
            *picture.latest.lock() = Some(frame);
            self.wake_cluster(picture);
        }
    }

    fn clear_cluster(&self) {
        if let Some(picture) = self.open_cluster() {
            picture.latest.lock().take();
            picture.clear.store(true, Ordering::Release);
            self.wake_cluster(picture);
        }
    }

    fn refresh_hud(&self) -> bool {
        if self.hud_pending.swap(true, Ordering::AcqRel) {
            return true;
        }
        let sent = self.proxy.lock().send_event(UserEvent::RefreshHud).is_ok();
        if !sent {
            self.hud_pending.store(false, Ordering::Release);
        }
        sent
    }
}

/// The windows as any thread sees them. Frames replace each other until the event loop draws: the newest
/// wins and nothing queues, so latency stays one frame.
#[derive(Clone)]
pub struct WindowOutput {
    shared: Arc<Shared>,
}

impl WindowOutput {
    pub fn set_title(&self, title: impl Into<String>) {
        self.shared.send(UserEvent::Title(title.into()));
    }

    pub fn toggle_fullscreen(&self) {
        self.shared.send(UserEvent::ToggleFullscreen);
    }

    /// The picture the window draws now, as it last reached it; None while it shows the placeholder.
    pub fn picture(&self) -> Option<VideoFrame> {
        self.shared.shown.lock().clone()
    }

    /// Closes the windows; the event loop then returns.
    pub fn close(&self) {
        self.shared.send(UserEvent::Close);
    }

    /// Text the window shows while it has no picture; None for the plain placeholder.
    pub fn set_notice(&self, notice: Option<&str>) {
        let mut current = self.shared.notice.lock();
        if current.as_deref() != notice {
            *current = notice.map(str::to_owned);
            drop(current);
            self.shared.wake();
        }
    }

    /// Opens the HUD beside the main window, drawn from `bus` at each change and every second, as the next
    /// maneuver ages.
    pub fn show_hud(&self, bus: Arc<PhoneDataBus>) {
        let shared = Arc::downgrade(&self.shared);
        let _ = bus.add_listener(move |_| {
            if let Some(shared) = shared.upgrade() {
                shared.refresh_hud();
            }
        });
        self.shared.send(UserEvent::OpenHud(bus));
        let shared: Weak<Shared> = Arc::downgrade(&self.shared);
        let ticker = std::thread::Builder::new().name("hud-tick".to_owned()).spawn(move || {
            loop {
                std::thread::sleep(HUD_TICK);
                if !shared.upgrade().is_some_and(|shared| shared.refresh_hud()) {
                    return;
                }
            }
        });
        if let Err(error) = ticker {
            tracing::warn!("the HUD only redraws when the phone's data changes: {error}");
        }
    }

    /// Drops the picture shown, back to the placeholder until the next frame.
    pub fn clear_picture(&self) {
        self.shared.latest.lock().take();
        self.shared.shown.lock().take();
        self.shared.clear.store(true, Ordering::Release);
        self.shared.wake();
    }
}

impl VideoOutput for WindowOutput {
    fn present(&self, screen: ScreenKind, frame: VideoFrame) {
        match screen {
            ScreenKind::Main => {
                *self.shared.latest.lock() = Some(frame);
                self.shared.wake();
            }
            ScreenKind::Cluster => self.shared.present_cluster(frame),
        }
    }

    fn active(&self, screen: ScreenKind, active: bool) {
        match (screen, active) {
            (ScreenKind::Main, false) => self.clear_picture(),
            (ScreenKind::Cluster, false) => self.shared.clear_cluster(),
            (_, true) => {}
        }
    }
}

/// Builds the event loop on this thread, which must be the main one. Returns the window's output for the
/// session's threads and the loop itself, to run on this thread; it returns once the main window has closed. With
/// `cluster`, a second window shows the instrument cluster's picture; it takes no pointer input, and closing it leaves
/// the main window and the loop running.
pub fn run_window(
    config: WindowConfig,
    cluster: Option<WindowConfig>,
    fonts: &SystemFonts,
    events_tx: Sender<InputEvent>,
) -> anyhow::Result<(WindowOutput, impl FnOnce() -> anyhow::Result<()>)> {
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    let plain_until_fonts = cfg!(target_os = "macos") && !fonts.is_loaded();
    #[cfg(target_os = "macos")]
    if plain_until_fonts {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Accessory);
    }
    let event_loop = builder.build()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let shared = Arc::new(Shared {
        latest: Mutex::new(None),
        shown: Mutex::new(None),
        notice: Mutex::new(None),
        clear: AtomicBool::new(false),
        wake_pending: AtomicBool::new(false),
        cluster: cluster.as_ref().map(|_| ClusterPicture::new()),
        hud_pending: AtomicBool::new(false),
        proxy: Mutex::new(event_loop.create_proxy()),
    });
    if plain_until_fonts {
        let shared = shared.clone();
        fonts.when_loaded(move || shared.send(UserEvent::FontsLoaded));
    }
    let output = WindowOutput { shared: shared.clone() };
    let fonts = fonts.clone();
    let run = move || {
        let mut app = App::new(config, cluster, events_tx, shared, fonts, plain_until_fonts);
        event_loop.run_app(&mut app)?;
        match app.error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    };
    Ok((output, run))
}

struct ClusterWindow {
    title: String,
    placeholder: (u32, u32),
    window: Arc<Window>,
    renderer: Renderer,
    upload_failed: bool,
}

impl ClusterWindow {
    fn open(event_loop: &ActiveEventLoop, config: &WindowConfig, below: Option<&Window>) -> anyhow::Result<Self> {
        let mut attributes = window_attributes(config, monitor_size(event_loop), None);
        if let Some(above) = below
            && let Ok(position) = above.outer_position()
        {
            let height = above.outer_size().height;
            let y = position.y.saturating_add(i32::try_from(height).unwrap_or(i32::MAX));
            attributes = attributes.with_position(PhysicalPosition::new(position.x, y));
        }
        let window = Arc::new(event_loop.create_window(attributes)?);
        let renderer = Renderer::new(window.clone())?;
        window.request_redraw();
        Ok(Self {
            title: config.title.clone(),
            placeholder: (config.width, config.height),
            window,
            renderer,
            upload_failed: false,
        })
    }

    fn redraw(&mut self, picture: &ClusterPicture) {
        picture.wake_pending.store(false, Ordering::Release);
        if picture.clear.swap(false, Ordering::AcqRel) {
            self.renderer.clear_picture();
        }
        let fresh = picture.latest.lock().take();
        if let Some(frame) = fresh {
            match self.renderer.upload(&frame) {
                Ok(()) => self.upload_failed = false,
                Err(error) => {
                    if !self.upload_failed {
                        tracing::warn!("{} dropped a frame: {error:#}", self.title);
                    }
                    self.upload_failed = true;
                }
            }
        }
        self.renderer.render(self.placeholder, 0);
    }

    fn toggle_fullscreen(&self) {
        let next = match self.window.fullscreen() {
            Some(_) => None,
            None => Some(Fullscreen::Borderless(None)),
        };
        self.window.set_fullscreen(next);
    }
}

struct App {
    config: WindowConfig,
    cluster_config: Option<WindowConfig>,
    cluster: Option<ClusterWindow>,
    events: Sender<InputEvent>,
    shared: Arc<Shared>,
    fonts: SystemFonts,
    accessory: bool,
    band: f64,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    notice_font: Option<Option<NoticeFont>>,
    notice_drawn: Option<(String, (u32, u32))>,
    media_keys: Option<MediaKeys>,
    pointers: PointerTracker,
    wheel: WheelAccumulator,
    scroll: ScrollDrag,
    window_drag: WindowDrag,
    touch_gate: Rc<RefCell<TouchGate>>,
    touch_drag: Option<u64>,
    touch_seen: bool,
    #[cfg(target_os = "macos")]
    touch_recognizer: Option<objc2::rc::Retained<direct_touch::DirectTouchRecognizer>>,
    cursor: Option<PhysicalPosition<f64>>,
    upload_failed: bool,
    hud: Option<HudWindow>,
    hud_bus: Option<Arc<PhoneDataBus>>,
    error: Option<anyhow::Error>,
}

impl App {
    fn new(
        config: WindowConfig,
        cluster: Option<WindowConfig>,
        events: Sender<InputEvent>,
        shared: Arc<Shared>,
        fonts: SystemFonts,
        accessory: bool,
    ) -> Self {
        Self {
            scroll: ScrollDrag::new(config.wheel_invert),
            config,
            cluster_config: cluster,
            cluster: None,
            events,
            shared,
            fonts,
            accessory,
            band: 0.0,
            window: None,
            renderer: None,
            notice_font: None,
            notice_drawn: None,
            media_keys: None,
            pointers: PointerTracker::default(),
            wheel: WheelAccumulator::default(),
            window_drag: WindowDrag::default(),
            touch_gate: Rc::default(),
            touch_drag: None,
            touch_seen: false,
            #[cfg(target_os = "macos")]
            touch_recognizer: None,
            cursor: None,
            upload_failed: false,
            hud: None,
            hud_bus: None,
            error: None,
        }
    }

    fn emit(&self, event: InputEvent) {
        let _ = self.events.send(event);
    }

    fn open(&mut self, event_loop: &ActiveEventLoop) -> anyhow::Result<()> {
        let monitor = monitor_size(event_loop);
        let plain = !self.fonts.is_loaded();
        self.band = if plain { title_bar_height() } else { 0.0 };
        let attributes = window_attributes(&self.config, monitor, plain.then_some(self.band));
        let window = Arc::new(event_loop.create_window(attributes)?);
        self.renderer = Some(Renderer::new(window.clone())?);
        window.request_redraw();
        #[cfg(target_os = "macos")]
        self.attach_touch(&window);
        self.window = Some(window);
        self.media_keys = Some(MediaKeys::claim(self.events.clone()));
        if !plain {
            self.open_cluster(event_loop);
        }
        Ok(())
    }

    /// Opened once the fonts are loaded, since its title bar would otherwise load them on this thread.
    fn open_cluster(&mut self, event_loop: &ActiveEventLoop) {
        let Some(config) = self.cluster_config.take() else {
            return;
        };
        match ClusterWindow::open(event_loop, &config, self.window.as_deref()) {
            Ok(cluster) => self.cluster = Some(cluster),
            Err(error) => {
                tracing::warn!("the cluster window did not open: {error:#}");
                self.close_cluster();
            }
        }
    }

    fn close_cluster(&mut self) {
        self.cluster = None;
        if let Some(picture) = &self.shared.cluster
            && picture.open.swap(false, Ordering::AcqRel)
        {
            picture.latest.lock().take();
            self.emit(InputEvent::ClusterClosed);
        }
    }

    fn redraw_cluster(&mut self) {
        let shared = self.shared.clone();
        if let (Some(cluster), Some(picture)) = (self.cluster.as_mut(), shared.cluster.as_ref()) {
            cluster.redraw(picture);
        }
    }

    fn cluster_window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close_cluster(),
            WindowEvent::RedrawRequested => self.redraw_cluster(),
            WindowEvent::Resized(size) => {
                if let Some(cluster) = self.cluster.as_mut() {
                    cluster.renderer.resize(size.width, size.height);
                    cluster.window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => self.emit(InputEvent::Focus(focused)),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let pressed = event.state == ElementState::Pressed;
                if event.logical_key == Key::Named(NamedKey::F11) {
                    if pressed
                        && !event.repeat
                        && let Some(cluster) = &self.cluster
                    {
                        cluster.toggle_fullscreen();
                    }
                    return;
                }
                self.emit(InputEvent::Key {
                    key: event.logical_key,
                    pressed,
                    repeat: event.repeat,
                });
            }
            _ => {}
        }
    }

    fn fonts_loaded(&mut self, event_loop: &ActiveEventLoop) {
        let band = self.band_pixels();
        if let Some(window) = &self.window
            && !window.is_decorated()
        {
            let frame = window
                .fullscreen()
                .is_none()
                .then(|| (window.outer_position(), window.inner_size()));
            window.set_decorations(true);
            window.set_title(&self.config.title);
            // AppKit keeps the content size when the title bar is added and grows the frame upwards; giving the band
            // back puts the frame where it was, with the title bar over the band and the picture unmoved.
            if let Some((position, size)) = frame {
                let _ = window.request_inner_size(PhysicalSize::new(size.width, size.height.saturating_sub(band)));
                if let Ok(position) = position {
                    window.set_outer_position(position);
                }
            }
            window.request_redraw();
        }
        if mem::take(&mut self.accessory) {
            #[cfg(target_os = "macos")]
            macos_app::show_in_dock_and_menu_bar();
        }
        if self.window.is_some() {
            self.open_cluster(event_loop);
            self.open_hud(event_loop);
        }
    }

    /// The band left blank above the picture, in surface pixels, where the title bar will be once the fonts load.
    fn band_pixels(&self) -> u32 {
        match &self.window {
            Some(window) if !window.is_decorated() && window.fullscreen().is_none() => {
                (self.band * window.scale_factor()).round() as u32
            }
            _ => 0,
        }
    }

    /// Opened once the fonts are loaded, like the cluster's window.
    fn open_hud(&mut self, event_loop: &ActiveEventLoop) {
        if self.hud.is_some() || self.window.is_none() || !self.fonts.is_loaded() {
            return;
        }
        let Some(bus) = self.hud_bus.take() else {
            return;
        };
        match HudWindow::open(event_loop, bus) {
            Ok(hud) => self.hud = Some(hud),
            Err(error) => tracing::warn!("the HUD did not open: {error:#}"),
        }
    }

    fn content_and_picture(&self) -> Option<(ContentArea, (u32, u32))> {
        let renderer = self.renderer.as_ref()?;
        let picture = renderer
            .picture_size()
            .unwrap_or((self.config.width, self.config.height));
        Some((content_area(renderer.surface_size(), self.band_pixels()), picture))
    }

    /// The pointer at `cursor` in the window, in screen pixels.
    fn screen_pointer(&self, cursor: PhysicalPosition<f64>) -> Option<(f64, f64)> {
        let origin = self.window.as_ref()?.inner_position().ok()?;
        Some((f64::from(origin.x) + cursor.x, f64::from(origin.y) + cursor.y))
    }

    fn start_window_drag(&mut self, cursor: PhysicalPosition<f64>) {
        let Some(window) = &self.window else {
            return;
        };
        if let (Some(pointer), Ok(origin)) = (self.screen_pointer(cursor), window.outer_position()) {
            self.window_drag
                .start(pointer, (f64::from(origin.x), f64::from(origin.y)));
        }
    }

    fn follow_window_drag(&self, cursor: PhysicalPosition<f64>) {
        let Some(pointer) = self.screen_pointer(cursor) else {
            return;
        };
        if let (Some(window), Some((x, y))) = (&self.window, self.window_drag.moved(pointer)) {
            window.set_outer_position(PhysicalPosition::new(x, y));
        }
    }

    fn redraw(&mut self) {
        self.shared.wake_pending.store(false, Ordering::Release);
        let top = self.band_pixels();
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        if self.shared.clear.swap(false, Ordering::AcqRel) {
            renderer.clear_picture();
            self.shared.shown.lock().take();
        }
        let fresh = self.shared.latest.lock().take();
        if let Some(frame) = fresh {
            match renderer.upload(&frame) {
                Ok(()) => {
                    self.upload_failed = false;
                    *self.shared.shown.lock() = Some(frame);
                }
                Err(error) => {
                    if !self.upload_failed {
                        tracing::warn!("window dropped a frame: {error:#}");
                    }
                    self.upload_failed = true;
                }
            }
        }
        if !renderer.has_picture() {
            self.update_notice(top);
        }
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.render((self.config.width, self.config.height), top);
        }
    }

    /// Draws the notice at the size the placeholder takes on the surface, so its text stays sharp.
    fn update_notice(&mut self, top: u32) {
        let text = self.shared.notice.lock().clone();
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let size = letterbox(
            content_area(renderer.surface_size(), top).size,
            (self.config.width, self.config.height),
        )
        .map(|rect| (rect.width, rect.height));
        let wanted = text.zip(size);
        if wanted == self.notice_drawn {
            return;
        }
        let frame = match &wanted {
            Some((text, size)) => self
                .notice_font
                .get_or_insert_with(NoticeFont::system)
                .as_ref()
                .map(|font| font.render(text, *size)),
            None => None,
        };
        if let Err(error) = renderer.set_notice(frame.as_ref()) {
            tracing::debug!("the window's notice was not drawn: {error:#}");
        }
        self.notice_drawn = wanted;
    }

    fn toggle_fullscreen(&self) {
        if let Some(window) = &self.window {
            let next = match window.fullscreen() {
                Some(_) => None,
                None => Some(Fullscreen::Borderless(None)),
            };
            window.set_fullscreen(next);
        }
    }

    fn pointer(&mut self, source: PointerSource, phase: TouchPhase, position: PhysicalPosition<f64>) {
        let Some((area, picture)) = self.content_and_picture() else {
            return;
        };
        if phase == TouchPhase::Started {
            self.lift_scroll();
        }
        let at = area.local((position.x, position.y));
        if let Some(contact) = self.pointers.touch(source, phase, at, area.size, picture) {
            self.emit(InputEvent::Pointer(contact));
        }
    }

    #[cfg(target_os = "macos")]
    fn attach_touch(&mut self, window: &Window) {
        let shared = Arc::downgrade(&self.shared);
        let gate = self.touch_gate.clone();
        self.touch_recognizer = direct_touch::attach(window, move |touch| {
            gate.borrow_mut().touch(touch.phase, Instant::now());
            if let Some(shared) = shared.upgrade() {
                shared.send(UserEvent::DirectTouch(touch));
            }
        });
        if self.touch_recognizer.is_none() {
            tracing::warn!("touchscreen: the window's view was not reached; fingers arrive only as AppKit's mouse");
        }
    }

    /// A finger that lands on the band moves the window, as the mouse does there; any other finger touches the
    /// picture in its own slot.
    fn direct_touch(&mut self, touch: DirectTouch) {
        if !mem::replace(&mut self.touch_seen, true) {
            tracing::info!(
                "touchscreen: first direct touch at ({:.0}, {:.0}); fingers now go to the iPhone each in its own slot",
                touch.position.x,
                touch.position.y
            );
        }
        let dragging = self.touch_drag == Some(touch.id);
        match touch.phase {
            TouchPhase::Started => {
                let in_band = self
                    .content_and_picture()
                    .is_some_and(|(area, _)| area.in_band((touch.position.x, touch.position.y)));
                if in_band {
                    if !self.window_drag.is_active() {
                        self.touch_drag = Some(touch.id);
                        self.start_window_drag(touch.position);
                    }
                    return;
                }
                if let Some(lift) = self.pointers.release(PointerSource::Mouse) {
                    self.touch_gate.borrow_mut().swallow_held_mouse();
                    self.emit(InputEvent::Pointer(lift));
                }
            }
            TouchPhase::Moved if dragging => {
                self.follow_window_drag(touch.position);
                return;
            }
            TouchPhase::Ended | TouchPhase::Cancelled if dragging => {
                self.touch_drag = None;
                self.window_drag.end();
                return;
            }
            _ => {}
        }
        self.pointer(PointerSource::Touch(touch.id), touch.phase, touch.position);
    }

    fn lift_scroll(&mut self) {
        if let Some(lift) = self.scroll.cancel() {
            self.emit(InputEvent::Pointer(lift));
        }
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        match self.config.wheel {
            WheelAction::Scroll => self.scroll(delta),
            WheelAction::Knob => {
                let steps = match delta {
                    MouseScrollDelta::LineDelta(_, y) => self.wheel.lines(f64::from(y)),
                    MouseScrollDelta::PixelDelta(position) => self.wheel.pixels(position.y),
                };
                if let Some(steps) = steps {
                    self.emit(InputEvent::Wheel { steps });
                }
            }
            WheelAction::None => {}
        }
    }

    /// The scroll's drag needs slot 0, which a held click or touch may own, so a scroll never starts under one.
    fn scroll(&mut self, delta: MouseScrollDelta) {
        let (Some(cursor), Some((area, picture))) = (self.cursor, self.content_and_picture()) else {
            return;
        };
        if self.pointers.any_held() {
            return;
        }
        let delta = match delta {
            MouseScrollDelta::LineDelta(x, y) => ScrollDelta::Lines(f64::from(x), f64::from(y)),
            MouseScrollDelta::PixelDelta(position) => ScrollDelta::Pixels(position.x, position.y),
        };
        for contact in self.scroll.scroll(
            delta,
            area.local((cursor.x, cursor.y)),
            area.size,
            picture,
            Instant::now(),
        ) {
            self.emit(InputEvent::Pointer(contact));
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(error) = self.open(event_loop) {
            self.error = Some(error);
            event_loop.exit();
            return;
        }
        self.open_hud(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Wake => match &self.window {
                Some(window) => window.request_redraw(),
                None => self.shared.wake_pending.store(false, Ordering::Release),
            },
            UserEvent::WakeCluster => match (&self.cluster, &self.shared.cluster) {
                (Some(cluster), _) => cluster.window.request_redraw(),
                (None, Some(picture)) => picture.wake_pending.store(false, Ordering::Release),
                (None, None) => {}
            },
            UserEvent::Title(title) => {
                if let Some(window) = &self.window
                    && window.is_decorated()
                {
                    window.set_title(&title);
                }
                self.config.title = title;
            }
            UserEvent::FontsLoaded => self.fonts_loaded(event_loop),
            UserEvent::ToggleFullscreen => self.toggle_fullscreen(),
            UserEvent::Close => event_loop.exit(),
            UserEvent::OpenHud(bus) => {
                self.hud_bus = Some(bus);
                self.open_hud(event_loop);
            }
            UserEvent::DirectTouch(touch) => self.direct_touch(touch),
            UserEvent::RefreshHud => {
                self.shared.hud_pending.store(false, Ordering::Release);
                if let Some(hud) = self.hud.as_mut() {
                    hud.refresh();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if self.cluster.as_ref().is_some_and(|cluster| cluster.window.id() == id) {
            self.cluster_window_event(event);
            return;
        }
        if let Some(hud) = self.hud.as_mut()
            && hud.id() == id
        {
            if !hud.window_event(&event) {
                self.hud = None;
            }
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.emit(InputEvent::CloseRequested);
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size.width, size.height);
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.window_drag.end();
                    self.lift_scroll();
                }
                self.emit(InputEvent::Focus(focused));
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(position);
                if self.window_drag.is_active() {
                    self.follow_window_drag(position);
                } else if self.pointers.is_held(PointerSource::Mouse) {
                    self.pointer(PointerSource::Mouse, TouchPhase::Moved, position);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => match (state, self.cursor) {
                (ElementState::Pressed, _) if !self.touch_gate.borrow_mut().mouse_press(Instant::now()) => {}
                (ElementState::Released, _) if !self.touch_gate.borrow_mut().mouse_release() => {}
                (ElementState::Pressed, Some(position)) => {
                    let in_band = self
                        .content_and_picture()
                        .is_some_and(|(area, _)| area.in_band((position.x, position.y)));
                    if in_band {
                        self.start_window_drag(position);
                    } else {
                        self.pointer(PointerSource::Mouse, TouchPhase::Started, position);
                    }
                }
                (ElementState::Pressed, None) => {}
                (ElementState::Released, _) if self.window_drag.end() => {}
                (ElementState::Released, position) => {
                    self.pointer(PointerSource::Mouse, TouchPhase::Ended, position.unwrap_or_default());
                }
            },
            WindowEvent::Touch(touch) => {
                self.pointer(PointerSource::Touch(touch.id), touch.phase, touch.location);
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                if self.touch_gate.borrow_mut().scroll(phase, Instant::now()) {
                    self.wheel(delta);
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let pressed = event.state == ElementState::Pressed;
                if event.logical_key == Key::Named(NamedKey::F11) {
                    if pressed && !event.repeat {
                        self.toggle_fullscreen();
                    }
                    return;
                }
                self.emit(InputEvent::Key {
                    key: event.logical_key,
                    pressed,
                    repeat: event.repeat,
                });
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        for contact in self.scroll.tick(Instant::now()) {
            self.emit(InputEvent::Pointer(contact));
        }
        event_loop.set_control_flow(match self.scroll.deadline() {
            Some(deadline) => ControlFlow::WaitUntil(deadline),
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        {
            self.touch_recognizer = None;
        }
        self.hud = None;
        self.cluster = None;
        self.media_keys = None;
        self.renderer = None;
        self.window = None;
    }
}

/// With a `band`, the fonts are still loading: the window has no title bar and no title, since AppKit would load the
/// fonts for either on the main thread before showing anything, and is taller by the band where the title bar goes
/// once they load. Adding the title bar keeps the window's frame, so nothing on screen moves.
fn window_attributes(config: &WindowConfig, monitor: Option<(f64, f64)>, band: Option<f64>) -> WindowAttributes {
    let mut size = fit_window((config.width, config.height), monitor);
    size.height += band.unwrap_or(0.0);
    Window::default_attributes()
        .with_title(if band.is_none() {
            config.title.clone()
        } else {
            String::new()
        })
        .with_decorations(band.is_none())
        .with_inner_size(size)
        .with_min_inner_size(LogicalSize::new(160, 96))
        .with_resizable(true)
        .with_fullscreen(config.fullscreen.then_some(Fullscreen::Borderless(None)))
}

/// The title bar's height in points, which AppKit gives without loading any font.
fn title_bar_height() -> f64 {
    #[cfg(target_os = "macos")]
    return macos_app::title_bar_height();
    #[cfg(not(target_os = "macos"))]
    0.0
}

#[cfg(target_os = "macos")]
mod macos_app {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    const ACTIVATION_POLICY_REGULAR: isize = 0;
    const STYLE_TITLED_CLOSABLE_MINIATURIZABLE_RESIZABLE: usize = 1 | 2 | 4 | 8;

    pub(super) fn title_bar_height() -> f64 {
        let content = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(800.0, 480.0));
        let frame: NSRect = unsafe {
            msg_send![
                class!(NSWindow),
                frameRectForContentRect: content,
                styleMask: STYLE_TITLED_CLOSABLE_MINIATURIZABLE_RESIZABLE
            ]
        };
        (frame.size.height - content.size.height).max(0.0)
    }

    pub(super) fn show_in_dock_and_menu_bar() {
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            if !app.is_null() {
                let _: bool = msg_send![app, setActivationPolicy: ACTIVATION_POLICY_REGULAR];
            }
        }
    }
}

const MONITOR_SHARE: f64 = 0.9;

fn monitor_size(event_loop: &ActiveEventLoop) -> Option<(f64, f64)> {
    event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())
        .map(|monitor| {
            let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
            (size.width, size.height)
        })
}

/// The picture's size, shrunk to keep its aspect ratio when it would not fit on the monitor beside the menu bar,
/// title bar and dock.
fn fit_window(picture: (u32, u32), monitor: Option<(f64, f64)>) -> LogicalSize<f64> {
    let (width, height) = (f64::from(picture.0.max(1)), f64::from(picture.1.max(1)));
    let scale = monitor
        .filter(|(bound_width, bound_height)| *bound_width > 0.0 && *bound_height > 0.0)
        .map_or(1.0, |(bound_width, bound_height)| {
            (bound_width * MONITOR_SHARE / width)
                .min(bound_height * MONITOR_SHARE / height)
                .min(1.0)
        });
    LogicalSize::new((width * scale).round(), (height * scale).round())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_opens_without_title_or_title_bar_until_the_fonts_are_loaded() {
        let config = WindowConfig {
            title: "cars · 1280×720".to_owned(),
            ..WindowConfig::default()
        };
        let plain = window_attributes(&config, None, Some(32.0));
        assert!(!plain.decorations);
        assert!(plain.title.is_empty());
        let full = window_attributes(&config, None, None);
        assert!(full.decorations);
        assert_eq!(full.title, config.title);
    }

    #[test]
    fn the_plain_window_leaves_room_above_the_picture_for_the_title_bar() {
        let config = WindowConfig {
            width: 1280,
            height: 720,
            ..WindowConfig::default()
        };
        let plain = window_attributes(&config, None, Some(32.0));
        let full = window_attributes(&config, None, None);
        assert_eq!(plain.inner_size, Some(LogicalSize::new(1280.0, 752.0).into()));
        assert_eq!(full.inner_size, Some(LogicalSize::new(1280.0, 720.0).into()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn appkit_gives_the_title_bar_height() {
        let height = title_bar_height();
        assert!((20.0..=60.0).contains(&height), "{height}");
    }

    #[test]
    fn the_window_fits_the_monitor_at_the_pictures_aspect_ratio() {
        assert_eq!(
            fit_window((1280, 720), Some((1728.0, 1117.0))),
            LogicalSize::new(1280.0, 720.0)
        );
        assert_eq!(fit_window((1280, 720), None), LogicalSize::new(1280.0, 720.0));
        let tall = fit_window((720, 1920), Some((1728.0, 1117.0)));
        assert_eq!(tall.height, (1117.0_f64 * 0.9).round());
        assert!((tall.width / tall.height - 720.0 / 1920.0).abs() < 0.001, "{tall:?}");
        let wide = fit_window((3840, 720), Some((1728.0, 1117.0)));
        assert_eq!(wide.width, (1728.0_f64 * 0.9).round());
        assert_eq!(fit_window((800, 480), Some((0.0, 0.0))), LogicalSize::new(800.0, 480.0));
    }
}
