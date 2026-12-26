// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::Arc;

use cars_media::{ColorSpace, PixelFormat, VideoFrame};
use cars_session::data::bus::PhoneDataBus;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId, WindowLevel};

use super::paint::Painter;
use super::state::{HudState, hud_state, local_utc_offset};
use crate::window::renderer::Renderer;

pub const TITLE: &str = "cars · HUD";
const SIZE: (f64, f64) = (460.0, 150.0);
const MARGIN: f64 = 24.0;
const TOP: f64 = 48.0;

/// The always-on-top window with the next maneuver, drawn on the CPU and shown through the window's renderer.
pub struct HudWindow {
    window: Arc<Window>,
    renderer: Renderer,
    painter: Painter,
    bus: Arc<PhoneDataBus>,
    state: HudState,
}

impl HudWindow {
    pub fn open(event_loop: &ActiveEventLoop, bus: Arc<PhoneDataBus>) -> anyhow::Result<Self> {
        let mut attributes = Window::default_attributes()
            .with_title(TITLE)
            .with_inner_size(LogicalSize::new(SIZE.0, SIZE.1))
            .with_min_inner_size(LogicalSize::new(240.0, 80.0))
            .with_resizable(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_active(false);
        if let Some(monitor) = event_loop.primary_monitor() {
            let scale = monitor.scale_factor();
            let origin = monitor.position().to_logical::<f64>(scale);
            let size = monitor.size().to_logical::<f64>(scale);
            attributes = attributes.with_position(LogicalPosition::new(
                origin.x + (size.width - SIZE.0 - MARGIN).max(0.0),
                origin.y + TOP,
            ));
        }
        let window = Arc::new(event_loop.create_window(attributes)?);
        let renderer = Renderer::new(window.clone())?;
        let mut hud = Self {
            window,
            renderer,
            painter: Painter::new()?,
            bus,
            state: HudState::default(),
        };
        hud.state = hud.current();
        hud.window.request_redraw();
        Ok(hud)
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    fn current(&self) -> HudState {
        hud_state(&self.bus.snapshot(), local_utc_offset)
    }

    /// Reads the bus again, which also ages the next maneuver, and redraws when what the HUD shows changed.
    pub fn refresh(&mut self) {
        let next = self.current();
        if next != self.state {
            tracing::debug!("hud: {next:?}");
            self.state = next;
            self.window.request_redraw();
        }
    }

    /// False once the window asked to close: the caller drops it.
    pub fn window_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::CloseRequested => return false,
            WindowEvent::Resized(size) => {
                self.renderer.resize(size.width, size.height);
                self.window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
        true
    }

    fn redraw(&mut self) {
        let (width, height) = self.renderer.surface_size();
        let Some(pixmap) = self.painter.paint(&self.state, width, height) else {
            return;
        };
        let frame = VideoFrame {
            width,
            height,
            format: PixelFormat::Rgba,
            planes: vec![pixmap.take()],
            strides: vec![width as usize * 4],
            sender_nanos: 0,
            color: ColorSpace::default(),
        };
        if let Err(error) = self.renderer.upload(&frame) {
            tracing::warn!("the HUD was not drawn: {error:#}");
            return;
        }
        self.renderer.render((width, height), 0);
    }
}
