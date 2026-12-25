#pragma once
#include "layout_protocol.h"
#include "qtcar_display.h"
#include <optional>

// Native QtCar window policy. Time is monotonic milliseconds. QtCar owns
// the actual size and foreground, even when it declines a request.
namespace allplay {
enum class Gear { Unknown, Park, Reverse, Neutral, Drive };
enum class Layout { Off = 0, Right = 1, Full = 2 };
// Present moves just the content view between the native top and bottom bars.
enum class Action { Idle, Shrink, Select, Dismiss, Present };

// First failed layout gate. Never carry raw input values into the trace.
enum class ExpandBlock {
    Ready, Inactive, Popup, Reversing, Covered, AppNotAllowed, GearUnknown, GearReverse,
    NeedsCluster, WidthPolicy
};

// Metadata from the same read that produced WindowState::gear. No raw shift value.
enum class GearPath {
    Unobserved, ValidityRejected, ReverseHelper, InvalidVariant, ConversionFailed,
    UnmappedCode, Mapped
};
struct GearReadInfo {
    GearPath path = GearPath::Unobserved;
    int typeId = -1; // -1 when the Qt value was never requested
    bool nullVariant = false;
};

struct WindowState {
    Gear gear = Gear::Unknown;
    ScreenState screen = ScreenState::Unknown;
    bool connected = false;
    bool active = false, otherApp = false, covered = false;
    bool allowed = false, wide = false;
    bool presented = false; // content view is reparented to the center display
    bool settled = true;    // QtCar has finished opening/resizing the active app
    bool parkAssist = false; // the cluster is showing the proximity visualization
    bool driverAlert = false;
    GearReadInfo gearRead;

    bool needsCluster() const { return parkAssist || driverAlert; }
};

// QtCar normally releases a user-opened gear strip after five seconds.
// A cancelled gesture can leave that timer paused. Only time a fresh
// opening seen here, never a panel inherited from another app or gear.
class GearStripTimeout {
    Gear observed = Gear::Unknown;
    bool armed = false;
    long long idleSince = -1;
public:
    bool expired(Gear gear, bool showing, bool temporary, bool touched, long long now) {
        if (gear != observed || !showing || !temporary) {
            observed = gear;
            armed = !showing && (gear == Gear::Park || gear == Gear::Drive);
            idleSince = -1;
            return false;
        }
        if (!armed) return false;
        if (touched) idleSince = -1;
        else if (idleSince < 0) idleSince = now;
        // Give the stock timeout and its closing animation priority.
        if (idleSince < 0 || now - idleSince < 5500) return false;
        armed = false;
        return true;
    }
};

class LayoutPolicy {
    static constexpr long long foregroundGraceMs = 700;
    static constexpr long long restoreTimeoutMs = 10000;
    static constexpr long long wakeTimeoutMs = 30000;
    // Give QtCar time to start its intro and the input link time to
    // expire a stale pre-sleep session (750 ms).
    static constexpr long long wakeSettleMs = 900;
    bool autoRestore = true;
    long long rightWindowMs = ALLPLAY_RESTORE_DEFAULT_SECONDS * 1000;
    Layout restore = Layout::Off, saved = Layout::Off;
    bool camera = false, reversing = false, wantWide = false;
    // Timestamp of a valid toolbar request received during slide-in. Keep
    // it separate from wantWide so it cannot become a saved layout.
    std::optional<long long> legacyFullRequested;
    bool lastWide = false, lastPark = false;
    long long lastForeground = -1000;
    long long deadline = 0, retry = 0, nextShrink = 0;
    bool rightOpened = false;
    long long rightSince = -1;
    struct Wake {
        bool pending = false, selected = false, seenActive = false;
        bool delayed = false;
        long long readySince = -1;
    } wake;

    static bool fullWidthGear(Gear gear) {
        return gear == Gear::Park || gear == Gear::Drive;
    }

    ExpandBlock rightBlock(const WindowState &s) const {
        if (camera) return ExpandBlock::Popup;
        if (reversing) return ExpandBlock::Reversing;
        if (s.covered) return ExpandBlock::Covered;
        if (!s.allowed) return ExpandBlock::AppNotAllowed;
        if (s.gear == Gear::Unknown) return ExpandBlock::GearUnknown;
        if (s.gear == Gear::Reverse) return ExpandBlock::GearReverse;
        return ExpandBlock::Ready;
    }

    bool canShowRight(const WindowState &s) const {
        return rightBlock(s) == ExpandBlock::Ready;
    }

    bool canExpand(const WindowState &s, ExpandBlock *why = nullptr) const {
        auto block = s.active ? rightBlock(s) : ExpandBlock::Inactive;
        if (block == ExpandBlock::Ready && s.needsCluster()) block = ExpandBlock::NeedsCluster;
        if (block == ExpandBlock::Ready && !fullWidthGear(s.gear)) block = ExpandBlock::WidthPolicy;
        if (why) *why = block;
        return block == ExpandBlock::Ready;
    }

    void rememberForeground(const WindowState &s, long long now) {
        lastForeground = now;
        lastWide = s.wide || s.presented;
        lastPark = s.gear == Gear::Park;
    }

    void cancelRestore() {
        legacyFullRequested.reset();
        wake = {};
        restore = Layout::Off;
        lastForeground = -1000;
        rightOpened = false;
        rightSince = -1;
    }

    void resetTimers(long long now) {
        deadline = now + restoreTimeoutMs;
        retry = now;
        rightOpened = false;
        rightSince = -1;
    }

    void interrupted(const WindowState &s, long long now) {
        legacyFullRequested.reset();
        if (s.otherApp) {
            cancelRestore();
        } else if (wake.pending) {
            // The camera can dismiss a still-opening window. Keep the wake
            // target and connection requirement through that interruption.
            wake.delayed = true;
            wake.seenActive = wake.selected = false;
        } else if (restore == Layout::Off) {
            // The host may drop foreground or shrink before a popup or gear
            // notification. A second interruption keeps the original width.
            const bool recent = now - lastForeground <= foregroundGraceMs;
            if (s.active || recent)
                restore = s.wide || s.presented || wantWide || (recent && lastWide)
                        ? Layout::Full : Layout::Right;
        }
        wantWide = false;
        resetTimers(now);
    }

    Action shrink(long long now) {
        if (now < nextShrink) return Action::Idle;
        nextShrink = now + 1000;
        return Action::Shrink;
    }

    Action expand() {
        cancelRestore();
        wantWide = true;
        return Action::Present;
    }

    Action restoreWindow(const WindowState &s, long long now) {
        if (wake.pending) {
            if (wake.seenActive && !s.active) {
                cancelRestore(); // user closed it, including during slide-in
                return Action::Idle;
            }
            wake.seenActive = s.active;
            if (s.screen != ScreenState::Ready || now - wake.readySince < wakeSettleMs ||
                !s.connected || !fullWidthGear(s.gear) || s.needsCluster()) return Action::Idle;
        }
        // Warnings can overlap and outlast the restore timeout. Start
        // a fresh retry budget when the last one clears.
        if (rightOpened && s.needsCluster()) deadline = 0;
        else if (!deadline) deadline = now + restoreTimeoutMs;
        // Once the window has opened, the configured hold is additional
        // to the retry budget. Even a 10 s hold must be able to complete.
        if (deadline && now >= deadline + (rightOpened ? rightWindowMs : 0)) {
            cancelRestore();
            return Action::Idle;
        }
        if (rightOpened && !s.active) {
            // Never reselect after a swipe closed the window. Allow a camera
            // signal just after foreground loss to restart the sequence.
            rightSince = -1;
            if (now - lastForeground > foregroundGraceMs) cancelRestore();
            return Action::Idle;
        }
        if (rightOpened) lastForeground = now;
        if (!canShowRight(s)) {
            rightSince = -1;
            return Action::Idle;
        }
        if (!s.active) {
            if (now < retry || wake.selected) return Action::Idle;
            if (wake.pending) wake.selected = true;
            retry = now + 1800;
            return Action::Select;
        }
        if (wake.pending && s.presented && s.settled && restore == Layout::Full) {
            cancelRestore();
            wantWide = true;
            rememberForeground(s, now);
            return Action::Idle;
        }
        // Activation precedes the slide-in animation. Only time a fully
        // open, uncovered right-hand window, never the Select request.
        if (!s.settled || s.wide) {
            rightSince = -1;
            return s.wide && s.settled ? shrink(now) : Action::Idle;
        }
        if (restore == Layout::Right) {
            cancelRestore();
            rememberForeground(s, now);
            return Action::Idle;
        }
        if (wake.pending && !wake.delayed) return expand();
        if (!rightOpened) {
            rightOpened = true;
            lastForeground = now;
            deadline = s.needsCluster() ? 0 : now + restoreTimeoutMs;
        }
        // A warning can outlast the reverse camera. Keep the right window
        // open, but do not start its countdown yet.
        if (s.needsCluster()) return Action::Idle;
        if (rightSince < 0) rightSince = now;
        if (now - rightSince < rightWindowMs || !fullWidthGear(s.gear)) return Action::Idle;
        return expand();
    }

public:
    Layout savedLayout() const { return saved; }
    bool fullRequestPending() const { return legacyFullRequested.has_value(); }

    void configureRestore(bool enabled, unsigned seconds) {
        autoRestore = enabled;
        rightWindowMs = 1000LL * seconds;
        if (!enabled && wake.pending) cancelRestore();
    }

    // Also used when QtCar recreates the plugin on an already awake display.
    void resumeLayout(Layout layout) {
        cancelRestore();
        saved = layout;
        wantWide = false;
        deadline = retry = 0;
        if (autoRestore && saved != Layout::Off) {
            restore = saved;
            wake.pending = true;
        }
    }

    // QtCar puts the content back in the app window when it is hidden.
    // A temporary loss of foreground doesn't change the user's layout.
    // Preserve an existing wide surface until re-open, unless something
    // actually requires the right-hand view (camera, warning or shift).
    bool keepFullSurface(const WindowState &s) const {
        return wantWide && restore == Layout::Off && !camera && !reversing &&
               !s.needsCluster() && !s.otherApp && fullWidthGear(s.gear) &&
               !s.presented && (!s.active || !s.settled || !s.allowed || s.covered);
    }

    void presentationFailed() {
        wantWide = false;
        cancelRestore();
    }

    unsigned flags(const WindowState &s, ExpandBlock *why = nullptr) const {
        unsigned result = ALLPLAY_CONTROLS;
        if (s.wide) result |= ALLPLAY_WIDE;
        if (canExpand(s, why)) result |= ALLPLAY_CAN_EXPAND;
        return result;
    }

    void cameraShown(const WindowState &s, long long now) {
        if (camera) return;
        interrupted(s, now);
        camera = true;
    }

    void cameraDismissed(long long now) {
        if (!camera) return;
        camera = false;
        if (!reversing) resetTimers(now);
    }

    Action update(const WindowState &s, unsigned request, long long now) {
        if (s.screen == ScreenState::Inactive) {
            resumeLayout(saved);
            return Action::Idle;
        }
        if (legacyFullRequested && (request == ALLPLAY_SHRINK || s.presented || s.wide ||
            now - *legacyFullRequested >= restoreTimeoutMs || !canExpand(s)))
            legacyFullRequested.reset();
        if (wake.pending) {
            if (wake.readySince < 0 && s.screen == ScreenState::Ready) wake.readySince = now;
            if (camera || reversing || s.gear == Gear::Drive) wake.delayed = true;
            if (request || ((wake.selected || rightOpened) && !s.connected) ||
                (!rightOpened && wake.readySince >= 0 && now - wake.readySince >= wakeTimeoutMs))
                cancelRestore();
        }
        if (s.otherApp) {
            cancelRestore();
            wantWide = false;
        }
        // Reverse gear and the camera popup may arrive in either order.
        const bool mustHide = s.gear == Gear::Reverse;
        if (!reversing && mustHide) {
            if (!camera) interrupted(s, now);
            reversing = true;
        } else if (reversing && !mustHide && s.gear != Gear::Unknown) {
            reversing = false;
            if (!camera) resetTimers(now);
        }
        if (!fullWidthGear(s.gear)) wantWide = false;
        if (camera || reversing) {
            if (restore != Layout::Off && s.active && now >= retry) {
                retry = now + 1000;
                return Action::Dismiss;
            }
            if (!camera && restore == Layout::Off && s.active && s.wide) return shrink(now);
            return Action::Idle;
        }

        // Honor a manual shrink even if a warning arrives in the same tick.
        if (request == ALLPLAY_SHRINK && s.active && canShowRight(s)) {
            cancelRestore();
            saved = Layout::Right;
            wantWide = false;
            return s.wide || s.presented ? Action::Shrink : Action::Idle;
        }
        // Driver alerts and parking assistance share one uninterrupted
        // hold. Turn cameras stay above the app at either width.
        if (s.needsCluster()) {
            if (wake.pending) {
                wake.delayed = true;
                deadline = 0;
            }
            if (s.active && (s.wide || s.presented || wantWide)) {
                if (restore == Layout::Off) {
                    restore = Layout::Full;
                    resetTimers(now);
                    rightOpened = true; // never reselect after a manual swipe
                    lastForeground = now;
                }
                wantWide = false;
            }
            if (restore == Layout::Full) rightSince = -1;
            if (s.active && (s.wide || s.presented)) return Action::Shrink;
        }

        // Give the camera a chance to appear even on a direct P → D shift.
        if (restore == Layout::Off && lastPark &&
            (lastWide || wantWide) && now - lastForeground <= foregroundGraceMs &&
            (s.gear == Gear::Drive || s.gear == Gear::Neutral))
            interrupted(s, now);
        if (s.active && s.settled && s.gear != Gear::Unknown && restore == Layout::Off) {
            rememberForeground(s, now);
            // Remember confirmed presentation or the first normal opening.
            // Temporary returns to the right window must not replace Full.
            if (s.presented && s.wide) saved = Layout::Full;
            else if (saved == Layout::Off && !s.wide && canShowRight(s)) saved = Layout::Right;
        }
        if (s.active && s.wide && !fullWidthGear(s.gear)) return shrink(now);
        // Some hosts expose the toolbar before the right window has
        // settled. Only defer timing, never a failed permission check.
        if ((request == ALLPLAY_EXPAND || legacyFullRequested) && !s.presented &&
            !s.wide && !s.otherApp && canExpand(s)) {
            if (s.settled) return expand();
            if (request == ALLPLAY_EXPAND) legacyFullRequested = now;
            return Action::Idle;
        }
        if (restore != Layout::Off) return restoreWindow(s, now);
        if (canExpand(s) && s.settled && !s.presented) {
            if (s.wide) {
                // The host can restore its own maximized window. Release
                // it first so QtCar brings back the cluster and status row.
                wantWide = true;
                return shrink(now);
            }
            if (wantWide) return Action::Present;
        }
        return Action::Idle;
    }
};
} // namespace allplay
