// SPDX-License-Identifier: GPL-3.0-only

use std::time::{Duration, Instant};

use winit::dpi::PhysicalPosition;
use winit::event::TouchPhase;

/// How long after the last finger lifts the window still takes a click or scroll to be AppKit's imitation of that
/// finger rather than the user's mouse.
pub const EMULATION_GRACE: Duration = Duration::from_millis(400);

/// One finger on the screen, in surface pixels from the window's top left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DirectTouch {
    pub id: u64,
    pub phase: TouchPhase,
    pub position: PhysicalPosition<f64>,
}

/// Gives each live finger a number of its own for as long as it is down. AppKit's touch identities are objects
/// that may be reused once their finger lifts, so the number is never handed out twice.
#[derive(Debug)]
pub struct TouchIds<K> {
    live: Vec<(K, u64)>,
    next: u64,
}

impl<K> Default for TouchIds<K> {
    fn default() -> Self {
        Self {
            live: Vec::new(),
            next: 1,
        }
    }
}

impl<K: PartialEq> TouchIds<K> {
    pub fn begin(&mut self, key: K) -> u64 {
        if let Some(id) = self.get(&key) {
            return id;
        }
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.live.push((key, id));
        id
    }

    pub fn get(&self, key: &K) -> Option<u64> {
        self.live.iter().find(|(live, _)| live == key).map(|(_, id)| *id)
    }

    pub fn end(&mut self, key: &K) -> Option<u64> {
        let index = self.live.iter().position(|(live, _)| live == key)?;
        Some(self.live.remove(index).1)
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

pub fn view_to_surface(point: (f64, f64), view_height: f64, flipped: bool, scale: f64) -> PhysicalPosition<f64> {
    let y = if flipped { point.1 } else { view_height - point.1 };
    PhysicalPosition::new(point.0 * scale, y * scale)
}

/// Keeps AppKit's mouse and scroll imitation of a finger away from the phone while the finger itself is sent.
/// A press or a scroll that starts with a finger down, or within [`EMULATION_GRACE`] of the last lift, is dropped
/// to its end, including the scroll's momentum that follows the lift.
#[derive(Debug, Default)]
pub struct TouchGate {
    active: usize,
    last_lift: Option<Instant>,
    mouse_swallowed: bool,
    scroll_swallowed: bool,
}

impl TouchGate {
    pub fn touch(&mut self, phase: TouchPhase, now: Instant) {
        match phase {
            TouchPhase::Started => self.active += 1,
            TouchPhase::Moved => {}
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.active = self.active.saturating_sub(1);
                if self.active == 0 {
                    self.last_lift = Some(now);
                }
            }
        }
    }

    pub fn engaged(&self, now: Instant) -> bool {
        self.active > 0
            || self
                .last_lift
                .is_some_and(|lift| now.saturating_duration_since(lift) < EMULATION_GRACE)
    }

    /// True when the left button's press is the user's and goes on to the phone.
    pub fn mouse_press(&mut self, now: Instant) -> bool {
        self.mouse_swallowed = self.engaged(now);
        !self.mouse_swallowed
    }

    /// True when the release belongs to a press that went on to the phone.
    pub fn mouse_release(&mut self) -> bool {
        !std::mem::take(&mut self.mouse_swallowed)
    }

    /// A finger came down while the mouse was held, so the press was most likely the finger's imitation; its
    /// release is dropped.
    pub fn swallow_held_mouse(&mut self) {
        self.mouse_swallowed = true;
    }

    /// True when a scroll event with `phase` goes on to the phone.
    pub fn scroll(&mut self, phase: TouchPhase, now: Instant) -> bool {
        match phase {
            TouchPhase::Started => {
                self.scroll_swallowed = self.engaged(now);
                !self.scroll_swallowed
            }
            TouchPhase::Moved => !(self.scroll_swallowed || self.engaged(now)),
            TouchPhase::Ended | TouchPhase::Cancelled => {
                !(std::mem::take(&mut self.scroll_swallowed) || self.engaged(now))
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use appkit::{DirectTouchRecognizer, attach};

#[cfg(target_os = "macos")]
mod appkit {
    use std::cell::{Cell, RefCell};
    use std::ptr;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, MessageReceiver, NSObject, NSObjectProtocol, Sel};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, extern_class, msg_send};
    use objc2_foundation::{NSPoint, NSRect};
    use winit::event::TouchPhase;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    use super::{DirectTouch, TouchIds, view_to_surface};

    const TOUCH_PHASE_BEGAN: usize = 1 << 0;
    const TOUCH_PHASE_MOVED: usize = 1 << 1;
    const TOUCH_PHASE_ENDED: usize = 1 << 3;
    const TOUCH_PHASE_CANCELLED: usize = 1 << 4;
    const TOUCH_TYPE_DIRECT: isize = 0;
    const TOUCH_TYPE_MASK_DIRECT: usize = 1 << TOUCH_TYPE_DIRECT;

    const STATE_POSSIBLE: isize = 0;
    const STATE_BEGAN: isize = 1;
    const STATE_CHANGED: isize = 2;
    const STATE_ENDED: isize = 3;
    const STATE_CANCELLED: isize = 4;

    extern_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        pub struct NSGestureRecognizer;
    );

    struct Identity(Retained<AnyObject>);

    impl PartialEq for Identity {
        fn eq(&self, other: &Self) -> bool {
            unsafe { msg_send![&*self.0, isEqual: &*other.0] }
        }
    }

    pub struct Ivars {
        on_touch: Box<dyn Fn(DirectTouch)>,
        ids: RefCell<TouchIds<Identity>>,
        last_in_window: Cell<NSPoint>,
    }

    define_class!(
        // Direct touches on macOS 27 reach an app only through gesture recognizers: they bypass the responder
        // chain, event monitors and NSApp/NSWindow sendEvent:, so winit never sees them.
        #[unsafe(super(NSGestureRecognizer, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "CarsDirectTouchRecognizer"]
        #[ivars = Ivars]
        pub struct DirectTouchRecognizer;

        unsafe impl NSObjectProtocol for DirectTouchRecognizer {}

        impl DirectTouchRecognizer {
            #[unsafe(method(touchesBeganWithEvent:))]
            fn touches_began(&self, event: &AnyObject) {
                self.deliver(event, TOUCH_PHASE_BEGAN, TouchPhase::Started);
            }

            #[unsafe(method(touchesMovedWithEvent:))]
            fn touches_moved(&self, event: &AnyObject) {
                self.deliver(event, TOUCH_PHASE_MOVED, TouchPhase::Moved);
            }

            #[unsafe(method(touchesEndedWithEvent:))]
            fn touches_ended(&self, event: &AnyObject) {
                self.deliver(event, TOUCH_PHASE_ENDED, TouchPhase::Ended);
            }

            #[unsafe(method(touchesCancelledWithEvent:))]
            fn touches_cancelled(&self, event: &AnyObject) {
                self.deliver(event, TOUCH_PHASE_CANCELLED, TouchPhase::Cancelled);
            }

            // Built against the macOS 27 SDK, a subclass that leaves this out reports the zero point and logs an
            // error.
            #[unsafe(method(locationInView:))]
            fn location_in_view(&self, view: *mut AnyObject) -> NSPoint {
                let in_window = self.ivars().last_in_window.get();
                if view.is_null() {
                    return in_window;
                }
                unsafe { msg_send![view, convertPoint: in_window, fromView: ptr::null_mut::<AnyObject>()] }
            }

            #[unsafe(method(gestureRecognizer:shouldAttemptToRecognizeWithEvent:))]
            fn should_attempt_mouse(&self, _recognizer: &AnyObject, _event: &AnyObject) -> bool {
                false
            }

            #[unsafe(method(gestureRecognizer:shouldReceiveTouch:))]
            fn should_receive_touch(&self, _recognizer: &AnyObject, touch: &AnyObject) -> bool {
                is_direct(touch)
            }
        }
    );

    fn is_direct(touch: &AnyObject) -> bool {
        let kind: isize = unsafe { MessageReceiver::send_message(touch, Sel::register(c"type"), ()) };
        kind == TOUCH_TYPE_DIRECT
    }

    impl DirectTouchRecognizer {
        fn deliver(&self, event: &AnyObject, mask: usize, phase: TouchPhase) {
            let view: *mut AnyObject = unsafe { msg_send![self, view] };
            let Some(view) = (unsafe { view.as_ref() }) else {
                return;
            };
            let bounds: NSRect = unsafe { msg_send![view, bounds] };
            let flipped: bool = unsafe { msg_send![view, isFlipped] };
            let window: *mut AnyObject = unsafe { msg_send![view, window] };
            let scale = match unsafe { window.as_ref() } {
                Some(window) => unsafe { msg_send![window, backingScaleFactor] },
                None => 1.0,
            };
            let touches: *mut AnyObject =
                unsafe { msg_send![event, touchesMatchingPhase: mask, inView: ptr::null_mut::<AnyObject>()] };
            let Some(touches) = (unsafe { touches.as_ref() }) else {
                return;
            };
            let all: *mut AnyObject = unsafe { msg_send![touches, allObjects] };
            let Some(all) = (unsafe { all.as_ref() }) else {
                return;
            };
            let count: usize = unsafe { msg_send![all, count] };
            for index in 0..count {
                let touch: *mut AnyObject = unsafe { msg_send![all, objectAtIndex: index] };
                let Some(touch) = (unsafe { touch.as_ref() }) else {
                    continue;
                };
                if !is_direct(touch) {
                    continue;
                }
                let identity: *mut AnyObject = unsafe { msg_send![touch, identity] };
                let Some(identity) = (unsafe { Retained::retain(identity) }) else {
                    continue;
                };
                let identity = Identity(identity);
                let id = {
                    let mut ids = self.ivars().ids.borrow_mut();
                    match phase {
                        TouchPhase::Started => Some(ids.begin(identity)),
                        TouchPhase::Moved => ids.get(&identity),
                        TouchPhase::Ended | TouchPhase::Cancelled => ids.end(&identity),
                    }
                };
                let Some(id) = id else {
                    continue;
                };
                let in_view: NSPoint = unsafe { msg_send![touch, locationInView: view] };
                let in_window: NSPoint = unsafe { msg_send![touch, locationInView: ptr::null_mut::<AnyObject>()] };
                self.ivars().last_in_window.set(in_window);
                let position = view_to_surface((in_view.x, in_view.y), bounds.size.height, flipped, scale);
                (self.ivars().on_touch)(DirectTouch { id, phase, position });
            }
            self.advance(phase);
        }

        fn advance(&self, phase: TouchPhase) {
            let state: isize = unsafe { msg_send![self, state] };
            let lifted = self.ivars().ids.borrow().is_empty();
            if let Some(next) = next_state(phase, state, lifted) {
                let _: () = unsafe { msg_send![self, setState: next] };
            }
        }
    }

    fn next_state(phase: TouchPhase, state: isize, lifted: bool) -> Option<isize> {
        let recognizing = state == STATE_BEGAN || state == STATE_CHANGED;
        match phase {
            TouchPhase::Started if state == STATE_POSSIBLE => Some(STATE_BEGAN),
            _ if !recognizing => None,
            TouchPhase::Ended if lifted => Some(STATE_ENDED),
            TouchPhase::Cancelled if lifted => Some(STATE_CANCELLED),
            _ => Some(STATE_CHANGED),
        }
    }

    pub fn attach(
        window: &Window,
        on_touch: impl Fn(DirectTouch) + 'static,
    ) -> Option<Retained<DirectTouchRecognizer>> {
        let mtm = MainThreadMarker::new()?;
        let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let view = unsafe { handle.ns_view.cast::<AnyObject>().as_ref() };
        Some(attach_to_view(view, mtm, Box::new(on_touch)))
    }

    fn attach_to_view(
        view: &AnyObject,
        mtm: MainThreadMarker,
        on_touch: Box<dyn Fn(DirectTouch)>,
    ) -> Retained<DirectTouchRecognizer> {
        let this = DirectTouchRecognizer::alloc(mtm).set_ivars(Ivars {
            on_touch,
            ids: RefCell::new(TouchIds::default()),
            last_in_window: Cell::new(NSPoint::new(0.0, 0.0)),
        });
        let recognizer: Retained<DirectTouchRecognizer> = unsafe { msg_send![super(this), init] };
        unsafe {
            let _: () = msg_send![&recognizer, setAllowedTouchTypes: TOUCH_TYPE_MASK_DIRECT];
            let _: () = msg_send![&recognizer, setDelegate: &*recognizer];
            let _: () = msg_send![view, addGestureRecognizer: &*recognizer];
        }
        recognizer
    }

    #[cfg(test)]
    mod tests {
        use std::rc::Rc;

        use objc2::rc::Retained;
        use objc2::runtime::{AnyObject, NSObject};
        use objc2::{AnyThread, DefinedClass, MainThreadMarker, class, define_class, msg_send};
        use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
        use winit::dpi::PhysicalPosition;
        use winit::event::TouchPhase;

        use super::{
            DirectTouch, STATE_BEGAN, STATE_CANCELLED, STATE_CHANGED, STATE_ENDED, STATE_POSSIBLE, TOUCH_PHASE_BEGAN,
            TOUCH_PHASE_ENDED, TOUCH_PHASE_MOVED, TOUCH_TYPE_DIRECT, TOUCH_TYPE_MASK_DIRECT, attach_to_view,
            next_state,
        };

        struct TouchIvars {
            kind: isize,
            name: &'static str,
            at: NSPoint,
        }

        define_class!(
            #[unsafe(super(NSObject))]
            #[name = "CarsTestTouch"]
            #[ivars = TouchIvars]
            struct FakeTouch;

            impl FakeTouch {
                #[unsafe(method(type))]
                fn kind(&self) -> isize {
                    self.ivars().kind
                }

                #[unsafe(method_id(identity))]
                fn identity(&self) -> Retained<NSString> {
                    NSString::from_str(self.ivars().name)
                }

                #[unsafe(method(locationInView:))]
                fn location(&self, _view: *mut AnyObject) -> NSPoint {
                    self.ivars().at
                }
            }
        );

        struct EventIvars {
            phase: usize,
            touches: Vec<Retained<FakeTouch>>,
        }

        define_class!(
            #[unsafe(super(NSObject))]
            #[name = "CarsTestTouchEvent"]
            #[ivars = EventIvars]
            struct FakeEvent;

            impl FakeEvent {
                #[unsafe(method(touchesMatchingPhase:inView:))]
                fn matching(&self, phase: usize, _view: *mut AnyObject) -> *mut AnyObject {
                    assert_eq!(phase, self.ivars().phase);
                    (self as *const Self).cast_mut().cast()
                }

                #[unsafe(method(allObjects))]
                fn all_objects(&self) -> *mut AnyObject {
                    (self as *const Self).cast_mut().cast()
                }

                #[unsafe(method(count))]
                fn count(&self) -> usize {
                    self.ivars().touches.len()
                }

                #[unsafe(method(objectAtIndex:))]
                fn object_at(&self, index: usize) -> *mut AnyObject {
                    Retained::as_ptr(&self.ivars().touches[index]).cast_mut().cast()
                }
            }
        );

        fn touch(kind: isize, name: &'static str, x: f64, y: f64) -> Retained<FakeTouch> {
            let this = FakeTouch::alloc().set_ivars(TouchIvars {
                kind,
                name,
                at: NSPoint::new(x, y),
            });
            unsafe { msg_send![super(this), init] }
        }

        fn event(phase: usize, touches: Vec<Retained<FakeTouch>>) -> Retained<FakeEvent> {
            let this = FakeEvent::alloc().set_ivars(EventIvars { phase, touches });
            unsafe { msg_send![super(this), init] }
        }

        #[test]
        fn the_recognizer_begins_with_the_first_finger_and_ends_with_the_last() {
            assert_eq!(
                next_state(TouchPhase::Started, STATE_POSSIBLE, false),
                Some(STATE_BEGAN)
            );
            assert_eq!(next_state(TouchPhase::Started, STATE_BEGAN, false), Some(STATE_CHANGED));
            assert_eq!(next_state(TouchPhase::Moved, STATE_CHANGED, false), Some(STATE_CHANGED));
            assert_eq!(next_state(TouchPhase::Ended, STATE_CHANGED, false), Some(STATE_CHANGED));
            assert_eq!(next_state(TouchPhase::Ended, STATE_CHANGED, true), Some(STATE_ENDED));
            assert_eq!(
                next_state(TouchPhase::Cancelled, STATE_BEGAN, true),
                Some(STATE_CANCELLED)
            );
            assert_eq!(next_state(TouchPhase::Moved, STATE_POSSIBLE, false), None);
            assert_eq!(next_state(TouchPhase::Ended, STATE_ENDED, true), None);
        }

        #[test]
        fn the_recognizer_numbers_direct_fingers_and_follows_them_until_they_lift() {
            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(400.0, 300.0));
            let view: Retained<AnyObject> =
                unsafe { msg_send![msg_send![class!(NSView), alloc], initWithFrame: frame] };
            let seen = Rc::new(std::cell::RefCell::new(Vec::<DirectTouch>::new()));
            let sink = seen.clone();
            let recognizer = attach_to_view(&view, mtm, Box::new(move |touch| sink.borrow_mut().push(touch)));

            let types: usize = unsafe { msg_send![&recognizer, allowedTouchTypes] };
            assert_eq!(types, TOUCH_TYPE_MASK_DIRECT);
            let attached: *mut AnyObject = unsafe { msg_send![&recognizer, view] };
            assert_eq!(attached, Retained::as_ptr(&view).cast_mut());
            let wants_mouse: bool = unsafe {
                msg_send![&recognizer, gestureRecognizer: &*recognizer, shouldAttemptToRecognizeWithEvent: &*view]
            };
            assert!(!wants_mouse);
            let indirect = touch(TOUCH_TYPE_DIRECT + 1, "x", 0.0, 0.0);
            let takes_indirect: bool =
                unsafe { msg_send![&recognizer, gestureRecognizer: &*recognizer, shouldReceiveTouch: &*indirect] };
            assert!(!takes_indirect);

            let began = event(
                TOUCH_PHASE_BEGAN,
                vec![
                    touch(TOUCH_TYPE_DIRECT, "a", 10.0, 290.0),
                    touch(TOUCH_TYPE_DIRECT, "b", 300.0, 100.0),
                    indirect,
                ],
            );
            let _: () = unsafe { msg_send![&recognizer, touchesBeganWithEvent: &*began] };
            let moved = event(TOUCH_PHASE_MOVED, vec![touch(TOUCH_TYPE_DIRECT, "b", 310.0, 90.0)]);
            let _: () = unsafe { msg_send![&recognizer, touchesMovedWithEvent: &*moved] };
            let first_up = event(TOUCH_PHASE_ENDED, vec![touch(TOUCH_TYPE_DIRECT, "a", 10.0, 290.0)]);
            let _: () = unsafe { msg_send![&recognizer, touchesEndedWithEvent: &*first_up] };
            let in_window: NSPoint =
                unsafe { msg_send![&recognizer, locationInView: std::ptr::null_mut::<AnyObject>()] };
            assert_eq!((in_window.x, in_window.y), (10.0, 290.0));
            let last_up = event(TOUCH_PHASE_ENDED, vec![touch(TOUCH_TYPE_DIRECT, "b", 310.0, 90.0)]);
            let _: () = unsafe { msg_send![&recognizer, touchesEndedWithEvent: &*last_up] };

            let seen = seen.borrow();
            let (a, b) = (seen[0].id, seen[1].id);
            assert_ne!(a, b);
            let at = |x, y| PhysicalPosition::new(x, y);
            assert_eq!(
                *seen,
                vec![
                    DirectTouch {
                        id: a,
                        phase: TouchPhase::Started,
                        position: at(10.0, 10.0)
                    },
                    DirectTouch {
                        id: b,
                        phase: TouchPhase::Started,
                        position: at(300.0, 200.0)
                    },
                    DirectTouch {
                        id: b,
                        phase: TouchPhase::Moved,
                        position: at(310.0, 210.0)
                    },
                    DirectTouch {
                        id: a,
                        phase: TouchPhase::Ended,
                        position: at(10.0, 10.0)
                    },
                    DirectTouch {
                        id: b,
                        phase: TouchPhase::Ended,
                        position: at(310.0, 210.0)
                    },
                ]
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finger_keeps_its_number_until_it_lifts_and_a_reused_identity_gets_a_new_one() {
        let mut ids = TouchIds::default();
        let a = ids.begin("a");
        let b = ids.begin("b");
        assert_ne!(a, b);
        assert_eq!(ids.begin("a"), a);
        assert_eq!(ids.get(&"a"), Some(a));
        assert_eq!(ids.end(&"a"), Some(a));
        assert_eq!(ids.get(&"a"), None);
        assert_eq!(ids.end(&"a"), None);
        assert!(!ids.is_empty());
        let again = ids.begin("a");
        assert_ne!(again, a);
        assert_ne!(again, b);
        assert_eq!(ids.end(&"b"), Some(b));
        assert_eq!(ids.end(&"a"), Some(again));
        assert!(ids.is_empty());
    }

    #[test]
    fn view_points_become_surface_pixels_from_the_top_left() {
        assert_eq!(
            view_to_surface((100.0, 50.0), 480.0, true, 2.0),
            PhysicalPosition::new(200.0, 100.0)
        );
        assert_eq!(
            view_to_surface((100.0, 50.0), 480.0, false, 2.0),
            PhysicalPosition::new(200.0, 860.0)
        );
        assert_eq!(
            view_to_surface((0.0, 480.0), 480.0, false, 1.0),
            PhysicalPosition::new(0.0, 0.0)
        );
    }

    #[test]
    fn the_mouse_goes_through_when_no_finger_is_or_was_just_down() {
        let mut gate = TouchGate::default();
        let now = Instant::now();
        assert!(!gate.engaged(now));
        assert!(gate.mouse_press(now));
        assert!(gate.mouse_release());
        assert!(gate.scroll(TouchPhase::Started, now));
        assert!(gate.scroll(TouchPhase::Moved, now));
        assert!(gate.scroll(TouchPhase::Ended, now));
    }

    #[test]
    fn a_click_during_or_just_after_a_finger_is_dropped_with_its_release() {
        let mut gate = TouchGate::default();
        let start = Instant::now();
        gate.touch(TouchPhase::Started, start);
        assert!(!gate.mouse_press(start));
        assert!(!gate.mouse_release());
        gate.touch(TouchPhase::Ended, start);
        let tap = start + Duration::from_millis(5);
        assert!(!gate.mouse_press(tap));
        assert!(!gate.mouse_release());
        let later = start + EMULATION_GRACE + Duration::from_millis(1);
        assert!(gate.mouse_press(later));
        assert!(gate.mouse_release());
    }

    #[test]
    fn the_gate_stays_shut_until_the_last_of_several_fingers_lifts() {
        let mut gate = TouchGate::default();
        let start = Instant::now();
        gate.touch(TouchPhase::Started, start);
        gate.touch(TouchPhase::Started, start);
        gate.touch(TouchPhase::Ended, start);
        let much_later = start + EMULATION_GRACE * 10;
        assert!(gate.engaged(much_later));
        gate.touch(TouchPhase::Cancelled, much_later);
        assert!(gate.engaged(much_later));
        assert!(!gate.engaged(much_later + EMULATION_GRACE));
    }

    #[test]
    fn a_scroll_begun_by_a_finger_is_dropped_with_its_momentum() {
        let mut gate = TouchGate::default();
        let start = Instant::now();
        gate.touch(TouchPhase::Started, start);
        assert!(!gate.scroll(TouchPhase::Started, start));
        assert!(!gate.scroll(TouchPhase::Moved, start));
        let lift = start + Duration::from_millis(300);
        gate.touch(TouchPhase::Ended, lift);
        assert!(!gate.scroll(TouchPhase::Ended, lift));
        assert!(!gate.scroll(TouchPhase::Started, lift + Duration::from_millis(10)));
        let gliding = lift + EMULATION_GRACE * 3;
        assert!(!gate.scroll(TouchPhase::Moved, gliding));
        assert!(!gate.scroll(TouchPhase::Ended, gliding));
        assert!(gate.scroll(TouchPhase::Started, gliding));
        assert!(gate.scroll(TouchPhase::Moved, gliding));
    }

    #[test]
    fn a_held_mouse_taken_over_by_a_finger_loses_its_release() {
        let mut gate = TouchGate::default();
        let now = Instant::now();
        assert!(gate.mouse_press(now));
        gate.swallow_held_mouse();
        assert!(!gate.mouse_release());
        assert!(gate.mouse_release());
    }
}
