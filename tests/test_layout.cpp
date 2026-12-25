// Exercise the QtCar window policy with a simulated clock, without Qt or X11.
#include "layout_policy.h"
#include "expand_trace.h"
#include "driver_alerts.h"
#include <cstdio>
#include <cstdlib>
#include <map>
#include <string>

namespace {
using namespace allplay;

#define CHECK(test) do { if (!(test)) { \
    std::fprintf(stderr, "layout test failed at line %d: %s\n", __LINE__, #test); \
    std::exit(1); } } while (0)

WindowState parked() {
    WindowState s;
    s.gear = Gear::Park;
    s.active = s.allowed = true;
    return s;
}

void gearStripTimeout() {
    GearStripTimeout t;
    const auto p = Gear::Park, d = Gear::Drive;
    // Do not claim a strip already open on entry.
    CHECK(!t.expired(p, true, true, false, 0));
    CHECK(!t.expired(p, true, true, false, 12000));
    CHECK(!t.expired(p, false, false, false, 13000));
    CHECK(!t.expired(p, true, true, false, 14000));
    CHECK(!t.expired(p, true, true, true, 19499));
    CHECK(!t.expired(p, true, true, true, 30000));
    CHECK(!t.expired(p, true, true, false, 31000));
    CHECK(!t.expired(p, true, true, false, 36499));
    CHECK(t.expired(p, true, true, false, 36500));
    CHECK(!t.expired(p, true, true, false, 45000));
    // Either a gear change or a native hold disarms this opening.
    CHECK(!t.expired(p, false, false, false, 46000));
    CHECK(!t.expired(p, true, true, false, 47000));
    CHECK(!t.expired(d, true, true, false, 53000));
    CHECK(!t.expired(d, true, true, false, 60000));
    CHECK(!t.expired(d, false, false, false, 61000));
    CHECK(!t.expired(d, true, true, false, 62000));
    CHECK(!t.expired(d, true, false, false, 67500));
    CHECK(!t.expired(d, true, false, false, 240000));
    CHECK(!t.expired(d, true, true, false, 250000));
    CHECK(!t.expired(d, false, false, false, 251000));
    CHECK(!t.expired(d, true, true, false, 252000));
    CHECK(t.expired(d, true, true, false, 257500));
}

void expansionDiagnostics() {
    LayoutPolicy p;
    ExpandTrace trace;
    auto s = parked();
    FILE *log = std::tmpfile();
    CHECK(log);
    auto record = [&](long long now, ExpandBlock expected, bool wait = false) {
        ExpandBlock reason;
        const auto flags = p.flags(s, &reason) | ALLPLAY_MULTITOUCH;
        CHECK(reason == expected);
        CHECK(bool(flags & ALLPLAY_CAN_EXPAND) == (expected == ExpandBlock::Ready));
        trace.record(s, reason, flags, 9, wait, false, !wait && flags != 9, now, log);
    };
    s.active = false;
    record(0, ExpandBlock::Inactive);
    s.active = s.covered = true;
    record(10, ExpandBlock::Covered);
    const auto length = std::ftell(log);
    record(15009, ExpandBlock::Covered);
    CHECK(std::ftell(log) == length);
    record(15010, ExpandBlock::Covered);
    CHECK(std::ftell(log) > length);
    s.covered = s.allowed = false;
    record(15011, ExpandBlock::AppNotAllowed);
    s.allowed = s.driverAlert = true;
    record(15012, ExpandBlock::NeedsCluster);
    s.driverAlert = false;
    s.gear = Gear::Unknown;
    record(15013, ExpandBlock::GearUnknown);
    s.gear = Gear::Neutral;
    record(15014, ExpandBlock::WidthPolicy);
    s = parked();
    p.cameraShown(s, 15015);
    record(15015, ExpandBlock::Popup);
    p.cameraDismissed(15016);
    s.settled = false;
    record(15016, ExpandBlock::Ready, true);
    record(15017, ExpandBlock::Ready);
    s.wide = true;
    record(15018, ExpandBlock::Ready);
    std::rewind(log);
    char buf[512];
    auto checkLog = [&](const char *text) {
        CHECK(std::fgets(buf, sizeof buf, log));
        const std::string line(buf);
        CHECK(line.find(text) != std::string::npos);
        for (const char *key : {"gear=", "speed=", "assist=", "driver_alert="})
            CHECK(line.find(key) == std::string::npos);
    };
    checkLog("firstBlock=inactive");
    checkLog("firstBlock=covered");
    checkLog("t_ms=15010");
    checkLog("firstBlock=appNotAllowed");
    checkLog("firstBlock=needsCluster");
    checkLog("firstBlock=gearUnknown");
    checkLog("firstBlock=fullWidthGear");
    checkLog("firstBlock=overlay");
    checkLog("candidate=11 previous=9 effective=9 delivery=waitingSize button=disabled");
    checkLog("effective=11 delivery=publish button=expand");
    checkLog("effective=15 delivery=publish button=shrink");
    CHECK(!std::fgets(buf, sizeof buf, log));
    std::fclose(log);
}

void gearDiagnostics() {
    LayoutPolicy policy;
    ExpandTrace trace([](int type) -> const char * {
        return type == 2 ? "int" : type == 10 ? "QString" : nullptr;
    });
    FILE *log = std::tmpfile();
    CHECK(log);
    auto s = parked();
    long long now = 0;
    auto record = [&](ExpandBlock expected) {
        ExpandBlock reason;
        const unsigned flags = policy.flags(s, &reason) | ALLPLAY_MULTITOUCH;
        CHECK(reason == expected);
        CHECK(flags == (expected == ExpandBlock::Ready ? 11u : 9u));
        trace.record(s, reason, flags, 9, false, false, flags != 9, ++now, log);
    };
    // Same button and same firstBlock: path, type and nullness must each
    // independently invalidate the trace snapshot.
    s.gear = Gear::Unknown;
    s.gearRead = {GearPath::ValidityRejected};
    record(ExpandBlock::GearUnknown);
    s.gearRead = {GearPath::InvalidVariant, 0, true};
    record(ExpandBlock::GearUnknown);
    s.gearRead = {GearPath::ConversionFailed, 10, false};
    record(ExpandBlock::GearUnknown);
    s.gearRead.typeId = 300;
    record(ExpandBlock::GearUnknown);
    s.gearRead.nullVariant = true;
    record(ExpandBlock::GearUnknown);
    s.gearRead = {GearPath::UnmappedCode, 2, false};
    record(ExpandBlock::GearUnknown);

    // Compare a direct sample to the normal update-before-publication path.
    s.gear = Gear::Reverse;
    s.gearRead = {GearPath::Mapped, 2, false};
    record(ExpandBlock::GearReverse);
    policy.update(s, 0, now);
    record(ExpandBlock::Reversing);
    s.gearRead = {GearPath::ReverseHelper};
    record(ExpandBlock::Reversing);
    s.gear = Gear::Unknown;
    s.gearRead = {GearPath::ValidityRejected};
    policy.update(s, 0, now);
    record(ExpandBlock::Reversing);
    s = parked();
    policy.update(s, 0, now);
    record(ExpandBlock::Ready);

    std::rewind(log);
    char line[512];
    auto expect = [&](const char *part) {
        CHECK(std::fgets(line, sizeof line, log));
        CHECK(std::string(line).find(part) != std::string::npos);
    };
    expect("currentGear=isGearValidFalse qtTypeId=-1 qtType=notRead qtNull=-1");
    expect("currentGear=invalidVariant qtTypeId=0");
    expect("currentGear=toIntFailed qtTypeId=10 qtType=QString qtNull=0");
    expect("qtTypeId=300 qtType=unknown qtNull=0");
    expect("qtTypeId=300 qtType=unknown qtNull=1");
    expect("currentGear=unmappedCode qtTypeId=2 qtType=int");
    expect("firstBlock=gearReverse reversing=0 gearUnknown=0 gearReverse=1 currentGear=mapped");
    expect("firstBlock=reversing reversing=1 gearUnknown=0 gearReverse=1 currentGear=mapped");
    expect("currentGear=isGearReverseTrue qtTypeId=-1 qtType=notRead");
    expect("firstBlock=reversing reversing=1 gearUnknown=1 gearReverse=0 currentGear=isGearValidFalse");
    expect("firstBlock=none candidate=11");
    CHECK(!std::fgets(line, sizeof line, log));
    std::fclose(log);
}

void controls() {
    LayoutPolicy p;
    auto s = parked();
    CHECK(p.flags(s) == (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    CHECK(!(p.flags(s) & ALLPLAY_WIDE));  // Wait for QtCar to confirm the size.
    s.wide = s.presented = true;
    CHECK(p.flags(s) & ALLPLAY_WIDE);
    CHECK(p.update(s, ALLPLAY_SHRINK, 20) == Action::Shrink);
    s.wide = s.presented = false;
    s.allowed = false;
    CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, ALLPLAY_EXPAND, 40) == Action::Idle);
    s.allowed = true;
    s.active = false;
    CHECK(p.update(s, ALLPLAY_EXPAND, 50) == Action::Idle);
    s.wide = true;
    CHECK(p.update(s, ALLPLAY_SHRINK, 70) == Action::Idle);
}

void earlyFullRequest() {
    auto s = parked();
    s.settled = false;
    LayoutPolicy p;
    CHECK(p.flags(s) & ALLPLAY_CAN_EXPAND);
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Idle);
    CHECK(p.fullRequestPending() && !p.keepFullSurface(s));
    CHECK(p.update(s, 0, 100) == Action::Idle);
    CHECK(p.fullRequestPending() && p.savedLayout() == Layout::Off);
    s.settled = true;
    CHECK(p.update(s, 0, 300) == Action::Present);
    CHECK(!p.fullRequestPending() && p.savedLayout() != Layout::Full);
    s.presented = true;
    CHECK(p.update(s, 0, 310) == Action::Idle);
    s.wide = true;
    CHECK(p.update(s, 0, 400) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Full);
    CHECK(p.update(s, ALLPLAY_SHRINK, 410) == Action::Shrink);

    // Two toolbar commands can be in the same X11 batch. Last intent wins.
    LayoutPolicy batch;
    s = parked();
    s.settled = false;
    CHECK(batch.update(s, ALLPLAY_EXPAND, 0) == Action::Idle);
    CHECK(batch.update(s, ALLPLAY_SHRINK, 0) == Action::Idle);
    CHECK(!batch.fullRequestPending());
    s.settled = true;
    CHECK(batch.update(s, 0, 100) == Action::Idle);
    s.settled = false;
    CHECK(batch.update(s, ALLPLAY_EXPAND, 200) == Action::Idle);
    CHECK(batch.update(s, 0, 10199) == Action::Idle);
    CHECK(batch.fullRequestPending());
    s.settled = true;
    CHECK(batch.update(s, 0, 10200) == Action::Idle);
    CHECK(!batch.fullRequestPending());
}

void cancelEarlyFullRequest() {
    auto opening = parked();
    opening.settled = false;
    auto interrupted = [&](auto change) {
        LayoutPolicy p;
        CHECK(p.update(opening, ALLPLAY_EXPAND, 0) == Action::Idle);
        CHECK(p.fullRequestPending());
        auto next = parked();
        change(next);
        CHECK(p.update(next, 0, 100) != Action::Present);
        CHECK(!p.fullRequestPending());
        CHECK(p.update(parked(), 0, 200) != Action::Present);
        // A blocked request must not be saved for when the gate clears.
        LayoutPolicy blocked;
        next.settled = false;
        CHECK(blocked.update(next, ALLPLAY_EXPAND, 0) != Action::Present);
        CHECK(!blocked.fullRequestPending());
        CHECK(blocked.update(parked(), 0, 100) != Action::Present);
    };
    interrupted([](WindowState &s) { s.allowed = false; });
    interrupted([](WindowState &s) { s.active = false; });
    interrupted([](WindowState &s) { s.active = false; s.otherApp = true; });
    interrupted([](WindowState &s) { s.covered = true; });
    interrupted([](WindowState &s) { s.screen = ScreenState::Inactive; });
    interrupted([](WindowState &s) { s.driverAlert = true; });
    interrupted([](WindowState &s) { s.parkAssist = true; });
    for (Gear gear : {Gear::Unknown, Gear::Reverse, Gear::Neutral})
        interrupted([gear](WindowState &s) { s.gear = gear; });

    // Even a popup that disappears between two timer ticks invalidates it.
    LayoutPolicy p;
    p.update(opening, ALLPLAY_EXPAND, 0);
    p.cameraShown(opening, 10);
    p.cameraDismissed(50);
    CHECK(!p.fullRequestPending());
    CHECK(p.update(parked(), 0, 100) == Action::Idle);
    p.update(opening, ALLPLAY_EXPAND, 200);
    CHECK(p.fullRequestPending());
    p.presentationFailed();
    CHECK(!p.fullRequestPending());
    CHECK(p.update(parked(), 0, 300) == Action::Idle);
}

void minimizeAndReopen() {
    LayoutPolicy p;
    auto s = parked();
    s.active = s.settled = false;
    CHECK(!p.keepFullSurface(s));
    s.active = s.settled = true;
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.presented = s.wide = true;
    CHECK(p.update(s, 0, 30) == Action::Idle);
    s.presented = s.wide = s.active = s.settled = false;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    CHECK(p.keepFullSurface(s));
    s.active = true;
    CHECK(p.update(s, 0, 5100) == Action::Idle);
    CHECK(p.keepFullSurface(s)); // still sliding in
    s.settled = true;
    s.covered = true;
    CHECK(p.update(s, 0, 5300) == Action::Idle);
    CHECK(p.keepFullSurface(s));
    s.covered = false;
    CHECK(p.update(s, 0, 5600) == Action::Present);
    s.presented = s.wide = true;
    CHECK(p.update(s, ALLPLAY_SHRINK, 6000) == Action::Shrink);
    s.presented = s.wide = s.active = s.settled = false;
    CHECK(!p.keepFullSurface(s));

    for (int scenario = 0; scenario < 5; ++scenario) {
        LayoutPolicy q;
        auto hidden = parked();
        CHECK(q.update(hidden, ALLPLAY_EXPAND, 0) == Action::Present);
        hidden.wide = hidden.presented = true;
        q.update(hidden, 0, 10);
        hidden.active = hidden.wide = hidden.presented = false;
        q.update(hidden, 0, 20);
        CHECK(q.keepFullSurface(hidden));
        if (scenario == 0) q.cameraShown(hidden, 30);
        if (scenario == 1) hidden.parkAssist = true;
        if (scenario == 2) hidden.gear = Gear::Drive;
        if (scenario == 3) hidden.otherApp = true;
        if (scenario == 4) hidden.driverAlert = true;
        q.update(hidden, 0, 40);
        CHECK(!q.keepFullSurface(hidden));
    }
}

void displayInputs() {
    std::map<std::string, int> values;
    const auto screen = [&] {
        return qtcar_display::state([&](const char *name) {
            const auto it = values.find(name);
            return it == values.end() ? -1 : it->second;
        });
    };
    CHECK(screen() == ScreenState::Unknown);
    values["GUI_allReady"] = 1;
    CHECK(screen() == ScreenState::Unknown);
    for (int display : {0, 5, 6, 7, 8, 10}) {
        values["CD_displayState"] = display;
        CHECK(screen() == ScreenState::Inactive);
    }
    for (int display : {1, 9, 99}) {
        values["CD_displayState"] = display;
        CHECK(screen() == ScreenState::Unknown);
    }
    for (int display : {2, 3, 4}) {
        values["CD_displayState"] = display;
        CHECK(screen() == ScreenState::Ready);
    }
    values["GUI_allReady"] = 0;
    CHECK(screen() == ScreenState::Inactive);
    values["GUI_allReady"] = 1;
    values["GUI_introVideoPlaying"] = 1;
    CHECK(screen() == ScreenState::Inactive);
    values["GUI_splashVideoActivelyPlaying"] = 1;
    values["GUI_introVideoPlaying"] = 0;
    CHECK(screen() == ScreenState::Inactive);
    values["GUI_splashVideoActivelyPlaying"] = 0;
    CHECK(screen() == ScreenState::Ready);
}

void wakeLayout(bool full) {
    LayoutPolicy p;
    auto s = parked();
    s.screen = ScreenState::Ready;
    s.connected = true;
    s.active = false;
    CHECK(p.update(s, 0, 0) == Action::Idle); // No previous layout.
    s.active = true;
    CHECK(p.update(s, 0, 10) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Right);
    if (full) {
        CHECK(p.update(s, ALLPLAY_EXPAND, 20) == Action::Present);
        s.presented = s.wide = true;
        CHECK(p.update(s, 0, 30) == Action::Idle);
        s.parkAssist = true;
        CHECK(p.update(s, 0, 50) == Action::Shrink);
        s.presented = s.wide = false;
        CHECK(p.update(s, 0, 60) == Action::Idle);
        CHECK(p.savedLayout() == Layout::Full);
    }
    s.parkAssist = s.active = s.settled = false;
    s.screen = ScreenState::Inactive;
    CHECK(p.update(s, 0, 1000) == Action::Idle);
    s.screen = ScreenState::Ready;
    CHECK(p.update(s, 0, 50000) == Action::Idle);
    // Display on precedes the vehicle intro. Coalesce both into one wake.
    s.screen = ScreenState::Inactive;
    CHECK(p.update(s, 0, 50500) == Action::Idle);
    s.screen = ScreenState::Ready;
    CHECK(p.update(s, 0, 53000) == Action::Idle);
    CHECK(p.update(s, 0, 53899) == Action::Idle);
    CHECK(p.update(s, 0, 53900) == Action::Select);
    CHECK(p.update(s, 0, 55900) == Action::Idle); // Do not toggle an opening window.
    s.active = true;
    CHECK(p.update(s, 0, 56000) == Action::Idle);
    s.settled = true;
    CHECK(p.update(s, 0, 56500) == (full ? Action::Present : Action::Idle));
    s.presented = s.wide = full;
    CHECK(p.update(s, 0, 56600) == Action::Idle);
    if (full) CHECK(p.update(s, ALLPLAY_SHRINK, 56700) == Action::Shrink);
    CHECK(p.savedLayout() == Layout::Right);
    s.active = s.settled = s.presented = s.wide = false;
    CHECK(p.update(s, 0, 59000) == Action::Idle); // Swipe closed.
    s.connected = false;
    CHECK(p.update(s, 0, 60000) == Action::Idle);
    s.connected = true;
    CHECK(p.update(s, 0, 61000) == Action::Idle); // Reconnection isn't entry.
}

void resumeAfterRestart() {
    LayoutPolicy p;
    p.resumeLayout(Layout::Full);
    auto s = parked();
    s.active = false;
    s.screen = ScreenState::Ready;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    CHECK(p.update(s, 0, 5000) == Action::Idle); // No CarPlay session.
    s.connected = true;
    s.gear = Gear::Unknown;
    CHECK(p.update(s, 0, 6000) == Action::Idle);
    s.gear = Gear::Park;
    s.allowed = false;
    CHECK(p.update(s, 0, 6500) == Action::Idle);
    s.allowed = s.covered = true;
    CHECK(p.update(s, 0, 7000) == Action::Idle);
    s.covered = false;
    CHECK(p.update(s, 0, 7500) == Action::Select);
    s.active = s.wide = true; // Host restored native maximize.
    CHECK(p.update(s, 0, 8000) == Action::Shrink);
    s.wide = false;
    CHECK(p.update(s, 0, 8200) == Action::Present);

    // A live app already restored by QtCar needs no second selection.
    p.resumeLayout(Layout::Right);
    CHECK(p.update(s, 0, 10000) == Action::Idle);
    CHECK(p.update(s, 0, 11000) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Right);
}

void cancelWake() {
    for (int scenario = 0; scenario < 5; ++scenario) {
        LayoutPolicy p;
        p.resumeLayout(Layout::Full);
        auto s = parked();
        s.active = false;
        s.screen = ScreenState::Ready;
        CHECK(p.update(s, 0, 0) == Action::Idle);
        if (scenario == 0) CHECK(p.update(s, 0, 30000) == Action::Idle);
        if (scenario == 1) {
            s.otherApp = true;
            CHECK(p.update(s, 0, 1000) == Action::Idle);
            s.otherApp = false;
        }
        s.connected = true;
        if (scenario >= 2) {
            CHECK(p.update(s, 0, 1000) == Action::Select);
            s.active = true;
            s.settled = false;
            CHECK(p.update(s, 0, 1100) == Action::Idle);
            s.settled = true;
            if (scenario == 2) s.connected = false;
            if (scenario == 3) s.active = false;
            CHECK(p.update(s, scenario == 4 ? ALLPLAY_SHRINK : 0, 1200) == Action::Idle);
            s.connected = true;
        }
        CHECK(p.update(s, 0, scenario == 0 ? 31000 : 8000) == Action::Idle);
    }
}

void wakeInterrupted() {
    for (bool connected : {false, true}) {
        LayoutPolicy p;
        p.resumeLayout(Layout::Full);
        auto s = parked();
        s.screen = ScreenState::Ready;
        s.active = s.settled = false;
        s.connected = true;
        CHECK(p.update(s, 0, 0) == Action::Idle);
        CHECK(p.update(s, 0, 1000) == Action::Select);
        s.active = true;
        CHECK(p.update(s, 0, 1100) == Action::Idle);
        // Reverse during the slide-in must leave the original target intact.
        s.gear = Gear::Reverse;
        p.cameraShown(s, 1200);
        CHECK(p.update(s, 0, 1200) == Action::Dismiss);
        s.active = false;
        s.connected = connected;
        s.gear = Gear::Drive;
        CHECK(p.update(s, 0, 1500) == Action::Idle);
        p.cameraDismissed(2000);
        CHECK(p.savedLayout() == Layout::Full);
        CHECK(p.update(s, 0, 2100) == (connected ? Action::Select : Action::Idle));
        if (!connected) continue;
        s.active = s.settled = true;
        CHECK(p.update(s, 0, 2500) == Action::Idle);
        s.driverAlert = true;
        CHECK(p.update(s, 0, 7000) == Action::Idle);
        s.driverAlert = false;
        CHECK(p.update(s, 0, 8000) == Action::Idle);
        CHECK(p.update(s, 0, 12999) == Action::Idle);
        CHECK(p.update(s, 0, 13000) == Action::Present);
    }
    LayoutPolicy p;
    p.resumeLayout(Layout::Right);
    auto s = parked();
    s.screen = ScreenState::Ready;
    s.parkAssist = s.wide = true;
    CHECK(p.update(s, 0, 0) == Action::Shrink);
    s.wide = s.parkAssist = false;
    CHECK(p.update(s, 0, 500) == Action::Idle);
    CHECK(p.update(s, 0, 6000) == Action::Idle); // Still disconnected.
    s.connected = true;
    CHECK(p.update(s, 0, 6500) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Right);
}

void restorePreferences() {
    LayoutPolicy p;
    p.configureRestore(false, 1);
    p.resumeLayout(Layout::Full);
    auto s = parked();
    s.active = false;
    s.connected = true;
    s.screen = ScreenState::Ready;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    CHECK(p.update(s, 0, 1500) == Action::Idle);
    p.configureRestore(true, 1);
    CHECK(p.update(s, 0, 3000) == Action::Idle); // Turning on is not an entry.
    s.screen = ScreenState::Inactive;
    CHECK(p.update(s, 0, 4000) == Action::Idle);
    s.screen = ScreenState::Ready;
    CHECK(p.update(s, 0, 5000) == Action::Idle);
    p.configureRestore(false, 1); // Cancels a pending wake without losing the layout.
    CHECK(p.update(s, 0, 6000) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Full);

    for (unsigned seconds : {1u, 10u}) {
        // All safety interruptions use the same delay, independent of the entry switch.
        for (int cause = 0; cause < 4; ++cause) {
            LayoutPolicy q;
            q.configureRestore(false, seconds);
            auto window = parked();
            window.wide = window.presented = true;
            CHECK(q.update(window, 0, 0) == Action::Idle);
            if (cause == 0) window.parkAssist = true;
            if (cause == 1) window.driverAlert = true;
            if (cause == 2) window.gear = Gear::Drive;
            if (cause == 3) q.cameraShown(window, 100);
            CHECK(q.update(window, 0, 100) == (cause == 3 ? Action::Dismiss : Action::Shrink));
            window.wide = window.presented = false;
            if (cause == 3) {
                window.active = false;
                q.cameraDismissed(200);
                CHECK(q.update(window, 0, 200) == Action::Select);
                window.active = true;
            }
            window.parkAssist = window.driverAlert = false;
            CHECK(q.update(window, 0, 500) == Action::Idle);
            const auto due = 500 + seconds * 1000;
            CHECK(q.update(window, 0, due - 1) == Action::Idle);
            CHECK(q.update(window, 0, due) == Action::Present);
        }
    }

    // A live setting change updates the running hold without resetting its start.
    s = parked();
    s.wide = s.presented = s.parkAssist = true;
    CHECK(p.update(s, 0, 7000) == Action::Shrink);
    s.wide = s.presented = s.parkAssist = false;
    CHECK(p.update(s, 0, 7100) == Action::Idle);
    p.configureRestore(false, 10);
    CHECK(p.update(s, 0, 10000) == Action::Idle);
    p.configureRestore(false, 2);
    CHECK(p.update(s, 0, 10100) == Action::Present);
}

// Both P and D use the area between the system bars.
void driveControls() {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    CHECK(p.flags(s) == (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.flags(s) & ALLPLAY_WIDE);
    CHECK(p.update(s, 0, 50) == Action::Idle);
    CHECK(p.update(s, ALLPLAY_SHRINK, 70) == Action::Shrink);
    s.wide = s.presented = false;
    s.allowed = false;
    CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, ALLPLAY_EXPAND, 90) == Action::Idle);
}

// Without a camera popup, still wait for the right window to settle.
void parkToDrive() {
    LayoutPolicy p;
    auto s = parked();
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 100) == Action::Shrink);
    s.settled = false;
    s.presented = false;
    CHECK(p.update(s, 0, 200) == Action::Idle);
    s.wide = false;
    CHECK(p.update(s, 0, 300) == Action::Idle);
    s.settled = true;
    CHECK(p.update(s, 0, 900) == Action::Idle);
    CHECK(p.update(s, 0, 5899) == Action::Idle);
    CHECK(p.update(s, 0, 5900) == Action::Present);
    s.presented = s.wide = true;
    CHECK(p.update(s, 0, 6000) == Action::Idle);
    CHECK(p.update(s, ALLPLAY_SHRINK, 6100) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.update(s, ALLPLAY_EXPAND, 6200) == Action::Present);
    s.wide = s.presented = true;
    s.gear = Gear::Park;
    CHECK(p.update(s, 0, 6300) == Action::Idle);
}

void outsideFullWidth(Gear gear) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = gear;
    CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Idle);
    s.wide = true;
    CHECK(p.update(s, ALLPLAY_EXPAND, 100) == Action::Shrink);
    CHECK(p.update(s, 0, 200) == Action::Idle);
    CHECK(p.update(s, 0, 1100) == Action::Shrink);
}

// Start from confirmed P full width. Either QtCar or the policy may dismiss
// AllPlay first, and the reverse gear and popup signals are independent.
LayoutPolicy reverseCamera(WindowState &s, bool hostDismissed = false) {
    LayoutPolicy p;
    s = parked();
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    if (hostDismissed) {
        s.gear = Gear::Unknown;
        s.active = s.wide = s.presented = false;
        CHECK(p.update(s, 0, 100) == Action::Idle);
    }
    s.gear = Gear::Reverse;
    p.cameraShown(s, 200);
    s.allowed = false;
    CHECK(p.update(s, 0, 300) == (hostDismissed ? Action::Idle : Action::Dismiss));
    CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
    s.active = s.wide = s.presented = false;
    s.allowed = true;
    return p;
}

void restoreDrive(bool hostDismissed) {
    WindowState s;
    auto p = reverseCamera(s, hostDismissed);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 600) == Action::Idle);
    CHECK(p.update(s, 0, 20000) == Action::Idle); // Camera still up in Drive.
    p.cameraDismissed(21000);
    CHECK(p.update(s, 0, 21000) == Action::Select);
    CHECK(p.update(s, 0, 21100) == Action::Idle); // Don't toggle the opening app.
    s.active = true;
    s.settled = false;
    CHECK(p.update(s, 0, 21300) == Action::Idle);
    s.settled = true;
    CHECK(p.update(s, 0, 22100) == Action::Idle);
    CHECK(p.update(s, 0, 26000) == Action::Idle); // 5s after dismissal is too early.
    CHECK(p.update(s, 0, 27099) == Action::Idle);
    CHECK(p.update(s, 0, 27100) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 27200) == Action::Idle);
}

void gearFirst(bool popup) {
    LayoutPolicy p;
    auto s = parked();
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    s.gear = Gear::Reverse;
    CHECK(p.update(s, 0, 100) == Action::Dismiss);
    s.active = s.wide = s.presented = false;
    if (popup) {
        p.cameraShown(s, 1000);
        p.cameraDismissed(2000);
    }
    CHECK(p.update(s, 0, 20000) == Action::Idle); // Still reversing.
    s.gear = Gear::Unknown;
    CHECK(p.update(s, 0, 21000) == Action::Idle);
    s.gear = Gear::Park;
    s.covered = true;
    CHECK(p.update(s, 0, 22000) == Action::Idle);
    s.covered = s.allowed = false;
    CHECK(p.update(s, 0, 22100) == Action::Idle);
    s.allowed = true;
    CHECK(p.update(s, 0, 22200) == Action::Select);
    s.active = s.wide = true; // QtCar remembered the maximized window.
    CHECK(p.update(s, 0, 22500) == Action::Shrink);
    s.wide = false;
    CHECK(p.update(s, 0, 23200) == Action::Idle);
    CHECK(p.update(s, 0, 28199) == Action::Idle);
    CHECK(p.update(s, 0, 28200) == Action::Present);
}

void repeatedCamera() {
    LayoutPolicy p;
    auto s = parked();
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    p.cameraShown(s, 100); // Popup precedes the gear update.
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 1000) == Action::Dismiss);
    s.wide = s.active = s.presented = false;
    p.cameraDismissed(1100);
    CHECK(p.update(s, 0, 1100) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 2000) == Action::Idle);
    p.cameraShown(s, 6900);
    CHECK(p.update(s, ALLPLAY_EXPAND, 6900) == Action::Dismiss);
    s.active = false;
    CHECK(p.update(s, 0, 7000) == Action::Idle);
    p.cameraDismissed(8100);
    CHECK(p.update(s, 0, 8100) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 9000) == Action::Idle);
    CHECK(p.update(s, 0, 13999) == Action::Idle);
    CHECK(p.update(s, 0, 14000) == Action::Present);
}

void cancelRestore() {
    WindowState s;
    auto p = reverseCamera(s);
    s.gear = Gear::Drive;
    s.otherApp = true;
    CHECK(p.update(s, 0, 500) == Action::Idle);
    s.otherApp = false;
    p.cameraDismissed(1000);
    CHECK(p.update(s, 0, 2000) == Action::Idle);

    p = reverseCamera(s);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 500) == Action::Idle);
    p.cameraDismissed(1000);
    CHECK(p.update(s, 0, 11000) == Action::Idle); // Timed out awaiting activation.

    for (int i = 0; i < 3; ++i) {
        p = reverseCamera(s);
        s.gear = Gear::Drive;
        p.cameraDismissed(1000);
        CHECK(p.update(s, 0, 1100) == Action::Select);
        s.active = true;
        CHECK(p.update(s, 0, 2000) == Action::Idle);
        if (i == 0) CHECK(p.update(s, ALLPLAY_SHRINK, 2500) == Action::Idle);
        else {
            s.settled = false; // QtCar enters Tracking before a swipe closes the app.
            CHECK(p.update(s, 0, 2400) == Action::Idle);
            s.active = false;
            s.otherApp = i == 1; // Switch to another app, or close the right window.
            CHECK(p.update(s, 0, 2500) == Action::Idle);
            s.otherApp = false;
        }
        CHECK(p.update(s, 0, 7000) == Action::Idle);
    }
}

void interruptedOpening() {
    WindowState s;
    auto p = reverseCamera(s);
    s.gear = Gear::Drive;
    p.cameraDismissed(1000);
    CHECK(p.update(s, 0, 1100) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 2000) == Action::Idle);
    CHECK(p.update(s, 0, 3000) == Action::Idle);
    s.active = false; // Host hides the window just before the second camera.
    CHECK(p.update(s, 0, 3100) == Action::Idle);
    p.cameraShown(s, 3200);
    CHECK(p.update(s, 0, 9000) == Action::Idle);
    p.cameraDismissed(10000);
    CHECK(p.update(s, 0, 10000) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 11000) == Action::Idle);
    s.covered = true;
    CHECK(p.update(s, 0, 13000) == Action::Idle);
    s.covered = false;
    CHECK(p.update(s, 0, 13500) == Action::Idle);
    CHECK(p.update(s, 0, 18499) == Action::Idle);
    CHECK(p.update(s, 0, 18500) == Action::Present);
}

void narrowCamera(Gear gear, bool hostDismissed) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = gear;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    if (hostDismissed) s.active = false;
    s.gear = Gear::Reverse;
    p.cameraShown(s, 100);
    CHECK(p.update(s, 0, 200) == (hostDismissed ? Action::Idle : Action::Dismiss));
    s.active = false;
    s.gear = gear;
    CHECK(p.update(s, 0, 500) == Action::Idle);
    p.cameraDismissed(1000);
    CHECK(p.update(s, 0, 1000) == Action::Select);
    s.active = true;
    s.settled = false;
    CHECK(p.update(s, 0, 1100) == Action::Idle);
    s.settled = true;
    CHECK(p.update(s, 0, 1800) == Action::Idle);
    CHECK(p.update(s, 0, 6800) == Action::Idle);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 9000) == Action::Idle);
}

void cameraWithoutShift(Gear gear) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = gear;
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = true;
    s.presented = true;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    p.cameraShown(s, 200);
    CHECK(p.update(s, 0, 300) == Action::Dismiss);
    s.active = s.wide = s.presented = false;
    p.cameraDismissed(500);
    CHECK(p.update(s, 0, 500) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 1200) == Action::Idle);
    CHECK(p.update(s, 0, 6199) == Action::Idle);
    CHECK(p.update(s, 0, 6200) == Action::Present);
}

void hiddenBeforeCamera() {
    LayoutPolicy p;
    auto s = parked();
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    s.active = false;
    p.cameraShown(s, 2000);
    p.cameraDismissed(3000);
    CHECK(p.update(s, 0, 3100) == Action::Idle);
    CHECK(p.update(s, 0, 8500) == Action::Idle);
}

void driverAlertInputs() {
    std::map<std::string, int> values;
    auto active = [&] {
        return driver_alerts::active([&](const char *name) {
            const auto it = values.find(name);
            return it == values.end() ? -1 : it->second;
        });
    };
    CHECK(!active());
    values["GUI_driverAttentionMonitoringActive"] = 1;
    values["GUI_showingPrimaryContextMessage"] = 1;
    values["APP_ADDWSystemStatus"] = 1; // monitoring active
    values["APP_DDAWSystemStatus"] = 0;
    for (int level = -1; level <= 16; ++level) {
        values["DAS_autopilotHandsOnState"] = level;
        CHECK(active() == ((level >= 3 && level <= 7) || level == 9 || level == 10));
    }
    values["DAS_autopilotHandsOnState"] = 2; // not yet a visual warning
    for (const char *key : {"GUI_showingAlertImageContextMessage",
                            "GUI_autopilotNotificationTakeover", "GUI_centerDisplayTakeOverNow"}) {
        values[key] = 1;
        CHECK(active());
        values[key] = 0;
        CHECK(!active());
    }
    values["APP_ADDWSystemStatus"] = 2;
    CHECK(active());
    values["GUI_driverDistractionWarningEnabled"] = 0;
    CHECK(!active());
    values["APP_ADDWSystemStatus"] = 3;
    values["GUI_driverDistractionWarningEnabled"] = 1;
    CHECK(!active());
    values["APP_DDAWSystemStatus"] = 1;
    CHECK(active());
    values["GUI_driverDrowsinessWarningEnabled"] = 0;
    CHECK(!active());
    values["APP_DDAWSystemStatus"] = 2;
    values["GUI_driverDrowsinessWarningEnabled"] = 1;
    CHECK(!active());
}

void overlappingWarnings() {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.presented = true; // warning arrives before the full frame settles
    s.driverAlert = true;
    CHECK(p.update(s, ALLPLAY_EXPAND, 10) == Action::Shrink);
    s.presented = false;
    CHECK(p.flags(s) == ALLPLAY_CONTROLS);
    CHECK(p.update(s, ALLPLAY_EXPAND, 20) == Action::Idle);
    s.parkAssist = true;
    CHECK(p.update(s, 0, 11000) == Action::Idle);
    s.driverAlert = false;
    CHECK(p.update(s, 0, 20000) == Action::Idle);
    s.parkAssist = false;
    CHECK(p.update(s, 0, 26000) == Action::Idle);
    s.driverAlert = true;
    CHECK(p.update(s, 0, 30999) == Action::Idle);
    CHECK(p.update(s, 0, 50000) == Action::Idle);
    s.driverAlert = false;
    CHECK(p.update(s, 0, 50100) == Action::Idle);
    CHECK(p.update(s, 0, 55099) == Action::Idle);
    CHECK(p.update(s, 0, 55100) == Action::Present);
}

void driverAlertStayNarrow() {
    for (bool wide : {false, true}) {
        LayoutPolicy p;
        auto s = parked();
        s.gear = Gear::Drive;
        s.wide = s.presented = wide;
        CHECK(p.update(s, 0, 0) == Action::Idle);
        s.driverAlert = true;
        // A simultaneous manual shrink cancels any automatic restoration.
        CHECK(p.update(s, wide ? ALLPLAY_SHRINK : ALLPLAY_EXPAND, 100) ==
              (wide ? Action::Shrink : Action::Idle));
        s.wide = s.presented = false;
        CHECK(p.update(s, ALLPLAY_EXPAND, 200) == Action::Idle);
        s.driverAlert = false;
        CHECK(p.update(s, 0, 300) == Action::Idle);
        CHECK(p.update(s, 0, 5300) == Action::Idle);
    }
}

using Warning = bool WindowState::*;

void swipeDuringWarning(Warning warning) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    s.wide = s.presented = true;
    s.*warning = true;
    CHECK(p.update(s, 0, 0) == Action::Shrink);
    s.wide = s.presented = s.active = false;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    s.*warning = false;
    CHECK(p.update(s, 0, 2000) == Action::Idle);
    CHECK(p.update(s, 0, 8000) == Action::Idle);
}

void warningInDrive(Warning warning, bool startedWide) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    if (startedWide) {
        CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
        s.wide = s.presented = true;
    }
    CHECK(p.update(s, 0, 100) == Action::Idle);
    s.*warning = true;
    CHECK(p.update(s, 0, 200) == (startedWide ? Action::Shrink : Action::Idle));
    s.wide = s.presented = false;
    CHECK(p.flags(s) == ALLPLAY_CONTROLS);
    CHECK(p.update(s, ALLPLAY_EXPAND, 300) == Action::Idle);
    CHECK(p.update(s, 0, 60000) == Action::Idle);
    s.*warning = false;
    CHECK(p.update(s, 0, 69100) == Action::Idle);
    CHECK(p.update(s, 0, 74099) == Action::Idle);
    CHECK(p.update(s, 0, 74100) == (startedWide ? Action::Present : Action::Idle));
}

void warningAfterReverse(Warning warning) {
    LayoutPolicy p;
    auto s = parked();
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    s.*warning = true;
    s.gear = Gear::Reverse;
    p.cameraShown(s, 110);
    CHECK(p.update(s, 0, 120) == Action::Dismiss);
    s.active = s.wide = s.presented = false;
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 2000) == Action::Idle);
    p.cameraDismissed(2300);
    CHECK(p.update(s, 0, 2300) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 3300) == Action::Idle);
    CHECK(p.update(s, ALLPLAY_EXPAND, 25000) == Action::Idle);
    s.*warning = false;
    CHECK(p.update(s, 0, 25100) == Action::Idle);
    // A second warning just before the deadline resets the full five seconds.
    s.*warning = true;
    CHECK(p.update(s, 0, 30099) == Action::Idle);
    s.*warning = false;
    CHECK(p.update(s, 0, 30200) == Action::Idle);
    CHECK(p.update(s, 0, 35199) == Action::Idle);
    CHECK(p.update(s, 0, 35200) == Action::Present);
}

void parkAssistAcrossShift() {
    // Replay a P -> D -> P maneuver. The warning began 27 ms after the
    // shift to Drive and remained active beyond the original 5 s timer.
    LayoutPolicy p;
    auto s = parked();
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 200) == Action::Shrink);
    s.wide = s.presented = false;
    s.parkAssist = true;
    CHECK(p.update(s, 0, 227) == Action::Idle);
    CHECK(p.update(s, 0, 5450) == Action::Idle);
    s.gear = Gear::Park;
    CHECK(p.update(s, 0, 9467) == Action::Idle);
    s.parkAssist = false;
    CHECK(p.update(s, 0, 9489) == Action::Idle);
    CHECK(p.update(s, 0, 14488) == Action::Idle);
    CHECK(p.update(s, 0, 14489) == Action::Present);
}

} // namespace

int main() {
    expansionDiagnostics();
    gearDiagnostics();
    gearStripTimeout();
    controls();
    earlyFullRequest();
    cancelEarlyFullRequest();
    minimizeAndReopen();
    displayInputs();
    wakeLayout(false);
    wakeLayout(true);
    resumeAfterRestart();
    cancelWake();
    wakeInterrupted();
    restorePreferences();
    driveControls();
    parkToDrive();
    outsideFullWidth(allplay::Gear::Neutral);
    outsideFullWidth(allplay::Gear::Unknown);
    restoreDrive(false);
    restoreDrive(true);
    gearFirst(true);
    gearFirst(false);
    repeatedCamera();
    cancelRestore();
    interruptedOpening();
    narrowCamera(allplay::Gear::Park, false);
    narrowCamera(allplay::Gear::Drive, true);
    narrowCamera(allplay::Gear::Neutral, false);
    cameraWithoutShift(allplay::Gear::Park);
    cameraWithoutShift(allplay::Gear::Drive);
    hiddenBeforeCamera();
    driverAlertInputs();
    overlappingWarnings();
    driverAlertStayNarrow();
    for (Warning warning : {&WindowState::parkAssist, &WindowState::driverAlert}) {
        swipeDuringWarning(warning);
        warningInDrive(warning, true);
        warningInDrive(warning, false);
        warningAfterReverse(warning);
    }
    parkAssistAcrossShift();
    std::puts("OK: AllPlay controls, entry restore, cameras, alerts, park assist and configurable delay");
}
