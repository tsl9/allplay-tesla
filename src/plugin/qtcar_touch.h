#pragma once
#include "layout_protocol.h"
#include "qtcar_window.h"
#include <functional>
#include <X11/Xlib.h>

// QtCar sends mouse compatibility events without IDs. The native
// iterator supplies the local positions of contacts owned by this view.
enum TouchState : int { TouchDown = 1, TouchMove = 2, TouchUp = 3 };
class TouchDevice {
public:
    int findActiveTouchId();
    void iterateTouchesForView(DisplayView *, bool,
        std::function<void(int, TouchState, const QPoint &)> &&);
};
extern TouchDevice *theTouchDevice;

namespace allplay {
class QtCarTouch {
    struct Finger {
        int id = -1;
        QPoint at;
    };
    Finger fingers[2];
    Display *d = nullptr;
    Atom atom = None;
    Window target = None;
    QSize size;
    unsigned seen = 0;
    bool expandOnly = false;

    void send(int slot, int phase, const QPoint &point) {
        XEvent event{};
        auto &message = event.xclient;
        message.type = ClientMessage;
        message.window = target;
        message.message_type = atom;
        message.format = 32;
        message.data.l[0] = phase | (slot ? ALLPLAY_SECOND : 0) |
                            (expandOnly && phase != ALLPLAY_CANCEL ? ALLPLAY_EXPAND_ONLY : 0);
        message.data.l[1] = point.x();
        message.data.l[2] = point.y();
        message.data.l[3] = size.width();
        message.data.l[4] = size.height();
        XSendEvent(d, target, False, NoEventMask, &event);
    }

public:
    void bind(Display *connection, DisplayView *view) {
        d = connection;
        atom = XInternAtom(d, ALLPLAY_TOUCH_ATOM, False);
        // Let the phone interpret a pinch. Otherwise QtCar consumes both
        // drags as one local gesture and never emits the individual moves.
        view->setTouchBehavior(DisplayView::SingleTouch, false);
        view->setTouchGesture(PairTouches, false);
    }

    bool enabled() const { return d && theTouchDevice; }

    void cancel() {
        if (target) {
            send(0, ALLPLAY_CANCEL, {});
            XFlush(d);
        }
        target = None;
        fingers[0] = fingers[1] = {};
        seen = 0;
    }

    void update(DisplayView *view, bool pressed, bool restrictToExpand) {
        if (!enabled() || !view) return;
        if (target && (size != view->size() || (restrictToExpand && !expandOnly))) cancel();
        if (!target) {
            if (!pressed) return;
            // Resolve the viewer again for every gesture after a restart.
            target = XGetSelectionOwner(d, atom);
            if (!target) return;
            size = view->size();
            // A popup closing mid-gesture must not turn a tap into phone input.
            expandOnly = restrictToExpand;
        }

        // Native IDs need not be consecutive. Keep the surviving contact
        // in its original HID slot even if the other finger lifts first.
        unsigned current = 0;
        theTouchDevice->iterateTouchesForView(view, false,
            [&](int id, TouchState state, const QPoint &point) {
                if (id < 0 || id >= 16) return;
                const unsigned bit = 1u << id;
                if (state == TouchDown || state == TouchMove) current |= bit;
                for (int i = 0; i < 2; ++i) {
                    auto &finger = fingers[i];
                    if (finger.id != id) continue;
                    if (state == TouchUp) {
                        send(i, ALLPLAY_UP, point);
                        finger = {};
                    } else if (finger.at != point) {
                        send(i, ALLPLAY_MOVE, point);
                        finger.at = point;
                    }
                    return;
                }
                // Never promote a third, already held finger on a move.
                if (!pressed || (seen & bit) || !(current & bit)) return;
                for (int i = 0; i < 2; ++i) {
                    if (fingers[i].id >= 0) continue;
                    fingers[i] = {id, point};
                    send(i, ALLPLAY_DOWN, point);
                    break;
                }
            });
        seen = current;
        for (const auto &finger : fingers) {
            if (finger.id >= 0 && !(current & (1u << finger.id))) {
                cancel(); // QtCar transferred the gesture to a different view.
                return;
            }
        }
        if (!current) target = None;
        XFlush(d);
    }
};
} // namespace allplay
