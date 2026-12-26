// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::mem;
use std::sync::Arc;

use parking_lot::Mutex;

type Callback = Box<dyn FnOnce() + Send>;

enum State {
    Loading(Vec<Callback>),
    Loaded,
}

/// Whether the system's UI fonts are loaded. On macOS, AppKit loads them on the main thread for a title bar, a window
/// title or the menu bar, and building the font registry can take seconds; until it is done, the window opens without
/// those so the picture shows at once.
#[derive(Clone)]
pub struct SystemFonts {
    state: Arc<Mutex<State>>,
}

impl SystemFonts {
    pub fn loaded() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::Loaded)),
        }
    }

    fn loading() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::Loading(Vec::new()))),
        }
    }

    /// Starts loading the fonts on a thread of their own, overlapping the rest of start-up.
    pub fn preload() -> Self {
        #[cfg(target_os = "macos")]
        {
            let fonts = Self::loading();
            let loader = fonts.clone();
            let spawned = std::thread::Builder::new().name("fonts".to_owned()).spawn(move || {
                let started = std::time::Instant::now();
                macos::load_system_font();
                let elapsed = started.elapsed();
                if elapsed >= std::time::Duration::from_millis(500) {
                    tracing::info!("the system fonts took {:.1} s to load", elapsed.as_secs_f64());
                }
                loader.mark_loaded();
            });
            if let Err(error) = spawned {
                tracing::debug!("the fonts are not preloaded: {error}");
                fonts.mark_loaded();
            }
            fonts
        }
        #[cfg(not(target_os = "macos"))]
        Self::loaded()
    }

    pub fn is_loaded(&self) -> bool {
        matches!(*self.state.lock(), State::Loaded)
    }

    /// Runs `callback` once the fonts are loaded: on this thread now if they are, else on the loading thread.
    pub fn when_loaded(&self, callback: impl FnOnce() + Send + 'static) {
        let mut state = self.state.lock();
        match &mut *state {
            State::Loading(callbacks) => callbacks.push(Box::new(callback)),
            State::Loaded => {
                drop(state);
                callback();
            }
        }
    }

    fn mark_loaded(&self) {
        let previous = mem::replace(&mut *self.state.lock(), State::Loaded);
        if let State::Loading(callbacks) = previous {
            for callback in callbacks {
                callback();
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;

    const UI_FONT_SYSTEM: u32 = 2;

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontCreateUIFontForLanguage(ui_type: u32, size: f64, language: *const c_void) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(object: *const c_void);
    }

    pub(super) fn load_system_font() {
        unsafe {
            let font = CTFontCreateUIFontForLanguage(UI_FONT_SYSTEM, 0.0, std::ptr::null());
            if !font.is_null() {
                CFRelease(font);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn counter(fonts: &SystemFonts) -> Arc<AtomicUsize> {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        fonts.when_loaded(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        });
        calls
    }

    #[test]
    fn a_callback_waits_for_the_fonts_and_runs_once() {
        let fonts = SystemFonts::loading();
        let calls = counter(&fonts);
        assert!(!fonts.is_loaded());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        fonts.mark_loaded();
        assert!(fonts.is_loaded());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        fonts.mark_loaded();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_callback_runs_at_once_when_the_fonts_are_loaded() {
        let calls = counter(&SystemFonts::loaded());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn preloading_finishes() {
        let fonts = SystemFonts::preload();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        fonts.when_loaded(move || {
            let _ = done_tx.send(());
        });
        assert!(done_rx.recv_timeout(std::time::Duration::from_secs(60)).is_ok());
        assert!(fonts.is_loaded());
    }
}
