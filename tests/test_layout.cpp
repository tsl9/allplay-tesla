// Exercise the QtCar window policy with a simulated clock, without Qt or X11.
#include "layout_policy.h"
#include "expand_trace.h"
#include "driver_alerts.h"
#include "qtcar_fcw.h"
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
    s.allowed = true;
    s.warnings = driver_alerts::HandsOn;
    record(15012, ExpandBlock::Ready);
    s.warnings = 0;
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
    checkLog("firstBlock=none candidate=11");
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

void manualFullDuringWarning(driver_alerts::Mask warning) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    s.warnings = warning;
    CHECK(p.update(s, 0, 100) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.flags(s) & ALLPLAY_CAN_EXPAND);
    CHECK(p.update(s, ALLPLAY_EXPAND, 200) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 300) == Action::Idle);
    CHECK(p.update(s, 0, 60000) == Action::Idle);
    s.warnings = 0;
    CHECK(p.update(s, 0, 60100) == Action::Idle);
    s.warnings = warning;
    CHECK(p.update(s, 0, 60200) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.update(s, 0, 60300) == Action::Idle);
    s.warnings = 0;
    CHECK(p.update(s, 0, 60400) == Action::Idle);
    CHECK(p.update(s, 0, 65399) == Action::Idle);
    CHECK(p.update(s, 0, 65400) == Action::Present);
}

void manualFullOverlappingWarnings() {
    using namespace driver_alerts;
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    s.warnings = HandsOn | ParkAssist;
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    s.warnings = HandsOn;
    CHECK(p.update(s, 0, 200) == Action::Idle);
    s.warnings |= ForwardCollision;
    CHECK(p.update(s, 0, 300) == Action::Shrink);
    s.wide = s.presented = false;
    s.warnings = HandsOn;
    CHECK(p.update(s, 0, 400) == Action::Idle);
    CHECK(p.update(s, 0, 5399) == Action::Idle);
    CHECK(p.update(s, 0, 5400) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 5500) == Action::Idle);
    // Parking cleared while the wheel prompt stayed on. It can now interrupt again.
    s.warnings |= ParkAssist;
    CHECK(p.update(s, 0, 5600) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.update(s, ALLPLAY_EXPAND, 5700) == Action::Present);
    s.wide = s.presented = true;
    s.warnings |= HandsOnChime;
    CHECK(p.update(s, 0, 5800) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.update(s, ALLPLAY_EXPAND, 5900) == Action::Present);
    s.wide = s.presented = true;
    s.warnings = HandsOn;
    CHECK(p.update(s, 0, 6000) == Action::Idle);
    CHECK(p.update(s, ALLPLAY_SHRINK, 6100) == Action::Shrink);
    s.wide = s.presented = false;
    s.warnings = 0;
    CHECK(p.update(s, 0, 6200) == Action::Idle);
    CHECK(p.update(s, 0, 12000) == Action::Idle);
}

void manualFullDuringSlideIn() {
    for (auto initial : {0u, unsigned(driver_alerts::HandsOn)}) {
        LayoutPolicy p;
        auto s = parked();
        s.settled = false;
        s.warnings = initial;
        CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Idle);
        CHECK(p.fullRequestPending());
        // A new warning cancels an earlier tap before the host is ready.
        s.warnings |= driver_alerts::ForwardCollision;
        s.settled = true;
        CHECK(p.update(s, 0, 100) == Action::Idle);
        CHECK(!p.fullRequestPending());
        s.settled = false;
        CHECK(p.update(s, ALLPLAY_EXPAND, 200) == Action::Idle);
        CHECK(p.fullRequestPending());
        s.settled = true;
        CHECK(p.update(s, 0, 300) == Action::Present);
        s.wide = s.presented = true;
        CHECK(p.update(s, 0, 400) == Action::Idle);
        p.cameraShown(s, 500);
        CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
        CHECK(p.update(s, ALLPLAY_EXPAND, 500) == Action::Dismiss);
        s.wide = s.presented = false;
        s.gear = Gear::Reverse;
        p.cameraDismissed(600);
        CHECK(p.update(s, ALLPLAY_EXPAND, 600) != Action::Present);
        CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
    }
}

void visualCollisionField() {
    CHECK(!visualCollisionActive(nullptr));
    // A different valid placement from the native APVZ fixture, with
    // another active bool immediately preceding the FCW field.
    unsigned char frame[76] = {58, 0, 12, 0};
    auto *root = frame + 60;
    root[0] = 60;
    frame[0x34] = 4;
    root[4] = root[7] = 1;
    CHECK(!visualCollisionActive(root));
    frame[0x36] = 7;
    CHECK(visualCollisionActive(root));
    root[7] = 0;
    CHECK(!visualCollisionActive(root));
    root[7] = 1;
    frame[0] = 54;
    CHECK(!visualCollisionActive(root)); // older frame without the field
    frame[0] = 58;
    frame[0x36] = 12;
    CHECK(!visualCollisionActive(root)); // outside the object
    root[0] = 0;
    CHECK(!visualCollisionActive(root));
}

void repeatedCollisionDuringNotice() {
    using namespace driver_alerts;
    CHECK(withCollisionSources(HandsOn, false, false, false) == HandsOn);
    const Mask visual = withCollisionSources(0, true, false, false);
    const Mask event = withCollisionSources(0, false, true, false);
    const Mask notice = withCollisionSources(0, false, false, true);
    CHECK(visual == withCollisionSources(ForwardCollision, false, false, false));
    CHECK(visual == (ForwardCollision | CollisionEvent | CollisionNotice));
    CHECK(event == (CollisionEvent | CollisionNotice));
    CHECK(notice == CollisionNotice);
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    s.warnings = visual;
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 50) == Action::Idle);
    // Both changes happen before the next poll. The notification is still up.
    CHECK(p.observeWarnings(withCollisionSources(ForwardCollision, true, true, true)) == 0);
    CHECK(p.observeWarnings(event) == 0);
    CHECK(p.observeWarnings(notice) == 0);
    CHECK(p.observeWarnings(event) == CollisionEvent);
    CHECK(p.observeWarnings(visual) == (ForwardCollision | CollisionEvent));
    CHECK(p.update(s, 0, 100) == Action::Shrink);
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
    CHECK(p.flags(s, nullptr, true) ==
          (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND | ALLPLAY_KEEP_WIDE_VIDEO));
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
        if (scenario == 1) hidden.warnings = driver_alerts::ParkAssist;
        if (scenario == 2) hidden.gear = Gear::Drive;
        if (scenario == 3) hidden.otherApp = true;
        if (scenario == 4) hidden.warnings = driver_alerts::HandsOn;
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
        s.warnings = driver_alerts::ParkAssist;
        CHECK(p.update(s, 0, 50) == Action::Shrink);
        s.presented = s.wide = false;
        CHECK(p.update(s, 0, 60) == Action::Idle);
        CHECK(p.savedLayout() == Layout::Full);
    }
    s.warnings = 0;
    s.active = s.settled = false;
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
        s.warnings = driver_alerts::HandsOn;
        CHECK(p.update(s, 0, 7000) == Action::Idle);
        s.warnings = 0;
        CHECK(p.update(s, 0, 8000) == Action::Idle);
        CHECK(p.update(s, 0, 12999) == Action::Idle);
        CHECK(p.update(s, 0, 13000) == Action::Present);
    }
    LayoutPolicy p;
    p.resumeLayout(Layout::Right);
    auto s = parked();
    s.screen = ScreenState::Ready;
    s.warnings = driver_alerts::ParkAssist;
    s.wide = true;
    CHECK(p.update(s, 0, 0) == Action::Shrink);
    s.warnings = 0;
    s.wide = false;
    CHECK(p.update(s, 0, 500) == Action::Idle);
    CHECK(p.update(s, 0, 6000) == Action::Idle); // Still disconnected.
    s.connected = true;
    CHECK(p.update(s, 0, 6500) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Right);
}

void fixedWindowSize() {
    using namespace driver_alerts;
    LayoutPolicy p;
    auto s = parked();
    CHECK(!p.sizeFixed());
    p.configureRestore(false, 10, true);
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 10) == Action::Idle);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 20) == Action::Idle);
    s.warnings = withCollisionSources(HandsOn | HandsOnEscalated | Takeover | TakeoverNow |
                                     AlertImage | ParkAssist | Distraction | Drowsiness, true, true, true);
    CHECK(p.observeWarnings(s.warnings) == 0);
    CHECK(p.update(s, 0, 30) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Full);
    s.active = s.wide = s.presented = false;
    CHECK(p.keepFullSurface(s));
    s.otherApp = true;
    CHECK(p.update(s, 0, 40) == Action::Idle);
    CHECK(!p.keepFullSurface(s));
    s.otherApp = false;
    s.active = true;
    CHECK(p.update(s, 0, 50) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, ALLPLAY_SHRINK, 60) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.flags(s) & ALLPLAY_CAN_EXPAND);
    CHECK(p.update(s, 0, 70) == Action::Idle);
    s.warnings = 0;
    CHECK(p.update(s, 0, 20000) == Action::Idle);
    CHECK(p.savedLayout() == Layout::Right);

    // A short warning must not cancel an expansion waiting for the host.
    s.settled = false;
    CHECK(p.update(s, ALLPLAY_EXPAND, 20100) == Action::Idle);
    s.warnings = ForwardCollision;
    CHECK(p.update(s, 0, 20200) == Action::Idle && p.fullRequestPending());
    s.settled = true;
    CHECK(p.update(s, 0, 20300) == Action::Present);
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 20400) == Action::Idle);
    p.configureRestore(false, 10, false);
    CHECK(p.update(s, 0, 20500) == Action::Shrink);
    s.wide = s.presented = false;
    CHECK(p.update(s, 0, 20600) == Action::Idle);
    p.configureRestore(false, 10, true);
    CHECK(p.update(s, 0, 20700) == Action::Present);

    // Reverse and the camera retain priority, then restore without the delay.
    s.wide = s.presented = true;
    p.cameraShown(s, 20800);
    s.gear = Gear::Reverse;
    CHECK(p.update(s, ALLPLAY_EXPAND, 20800) == Action::Dismiss);
    s.wide = s.presented = false;
    p.cameraDismissed(20900);
    CHECK(!(p.flags(s) & ALLPLAY_CAN_EXPAND));
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 21000) == Action::Present);

    // The independent entry preference still decides whether to open.
    s.active = false;
    s.connected = true;
    s.screen = ScreenState::Ready;
    p.resumeLayout(Layout::Full);
    CHECK(p.update(s, 0, 22000) == Action::Idle);
    CHECK(p.update(s, 0, 24000) == Action::Idle);
    p.configureRestore(true, 10, true);
    p.resumeLayout(Layout::Full);
    CHECK(p.update(s, 0, 25000) == Action::Idle);
    CHECK(p.update(s, 0, 26000) == Action::Select);
    s.active = true;
    CHECK(p.update(s, 0, 26100) == Action::Present);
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
            if (cause == 0) window.warnings = driver_alerts::ParkAssist;
            if (cause == 1) window.warnings = driver_alerts::HandsOn;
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
            window.warnings = 0;
            CHECK(q.update(window, 0, 500) == Action::Idle);
            const auto due = 500 + seconds * 1000;
            CHECK(q.update(window, 0, due - 1) == Action::Idle);
            CHECK(q.update(window, 0, due) == Action::Present);
        }
    }

    // A live setting change updates the running hold without resetting its start.
    s = parked();
    s.warnings = driver_alerts::ParkAssist;
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 7000) == Action::Shrink);
    s.warnings = 0;
    s.wide = s.presented = false;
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

void manualFullAfterDriveStart() {
    using namespace driver_alerts;
    enum Stage { Countdown, Sliding, Covered, BetweenWindows };
    for (auto stage : {Countdown, Sliding, Covered, BetweenWindows}) {
        LayoutPolicy p;
        p.configureRestore(true, 10);
        auto s = parked();
        CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
        s.wide = s.presented = true;
        CHECK(p.update(s, 0, 50) == Action::Idle);
        s.gear = Gear::Drive;
        CHECK(p.update(s, 0, 100) == Action::Shrink);
        s.wide = s.presented = false;
        if (stage == BetweenWindows) CHECK(p.update(s, 0, 125) == Action::Idle);
        s.active = stage != BetweenWindows;
        s.settled = stage != Sliding && s.active;
        s.covered = stage == Covered;
        if (stage != Countdown) s.warnings = ParkAssist;
        CHECK(p.update(s, 0, 150) == Action::Idle);
        CHECK(p.flags(s) == (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND));
        if (stage == Countdown) {
            CHECK(p.update(s, ALLPLAY_EXPAND, 200) == Action::Present);
        } else {
            CHECK(p.update(s, ALLPLAY_EXPAND, 200) == Action::Idle);
            CHECK(p.fullRequestPending());
            CHECK(p.update(s, 0, 250) == Action::Idle);
            s.active = s.settled = true;
            s.covered = false;
            CHECK(p.update(s, 0, 300) == Action::Present);
        }
        s.wide = s.presented = true;
        CHECK(!p.fullRequestPending());
        // An invalid gear sample can fall back to Park while the host
        // settles. The next valid Drive sample is not a second start.
        s.gear = Gear::Park;
        s.assumedPark = true;
        CHECK(p.update(s, 0, 400) == Action::Idle);
        s.gear = Gear::Drive;
        s.assumedPark = false;
        CHECK(p.update(s, 0, 500) == Action::Idle);
        CHECK(p.update(s, 0, 11000) == Action::Idle);
        s.warnings |= ForwardCollision;
        CHECK(p.update(s, 0, 11100) == Action::Shrink);
        s.wide = s.presented = false;
        s.warnings &= ~ForwardCollision;
        CHECK(p.update(s, 0, 11200) == Action::Idle);
        CHECK(p.update(s, 0, 21199) == Action::Idle);
        CHECK(p.update(s, 0, 21200) == Action::Present);
    }
}

void cancelDriveStartTap() {
    LayoutPolicy p;
    auto s = parked();
    s.wide = s.presented = true;
    CHECK(p.update(s, 0, 0) == Action::Idle);
    s.gear = Gear::Drive;
    CHECK(p.update(s, 0, 100) == Action::Shrink);
    s.wide = s.presented = false;
    s.covered = true;
    CHECK(p.update(s, ALLPLAY_EXPAND, 200) == Action::Idle);
    CHECK(p.fullRequestPending());
    auto interrupted = [&](auto change) {
        auto q = p;
        auto next = s;
        change(q, next);
        CHECK(q.update(next, 0, 300) != Action::Present);
        CHECK(!q.fullRequestPending());
        CHECK(!(q.flags(next) & ALLPLAY_CAN_EXPAND));
    };
    interrupted([](LayoutPolicy &q, WindowState &s) { q.cameraShown(s, 250); });
    interrupted([](LayoutPolicy &, WindowState &s) { s.gear = Gear::Reverse; });
    interrupted([](LayoutPolicy &, WindowState &s) { s.allowed = false; });
    interrupted([](LayoutPolicy &, WindowState &s) { s.active = false; s.otherApp = true; });
    s.covered = false;
    s.warnings = driver_alerts::ForwardCollision;
    CHECK(p.update(s, 0, 300) == Action::Idle);
    CHECK(!p.fullRequestPending());
    CHECK(p.flags(s) & ALLPLAY_CAN_EXPAND);
    CHECK(p.update(s, 0, 500) == Action::Idle);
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
    for (int warning = -1; warning <= 16; ++warning) {
        values["DAS_longCollisionWarning"] = warning;
        CHECK(active() == (warning >= 1 && warning <= 12 ? driver_alerts::ForwardCollision : 0u));
    }
    // Neither acknowledgement may clear the other warning.
    values["DAS_longCollisionWarning"] = 6;
    values["DAS_autopilotHandsOnState"] = 3;
    CHECK(active() == (driver_alerts::ForwardCollision | driver_alerts::HandsOn));
    values["DAS_autopilotHandsOnState"] = 1;
    CHECK(active());
    values["DAS_autopilotHandsOnState"] = 3;
    values["DAS_longCollisionWarning"] = 0;
    CHECK(active());
    values["DAS_autopilotHandsOnState"] = 1;
    CHECK(!active());
    values["GUI_driverAttentionMonitoringActive"] = 1;
    values["GUI_showingPrimaryContextMessage"] = 1;
    values["APP_ADDWSystemStatus"] = 1; // monitoring active
    values["APP_DDAWSystemStatus"] = 0;
    for (int level = -1; level <= 16; ++level) {
        values["DAS_autopilotHandsOnState"] = level;
        CHECK(bool(active()) == ((level >= 3 && level <= 7) || level == 9 || level == 10));
        CHECK(bool(active() & driver_alerts::HandsOnChime) ==
              ((level >= 4 && level <= 7) || level == 9 || level == 10));
        CHECK(bool(active() & driver_alerts::HandsOnEscalated) ==
              (level == 6 || level == 7 || level == 9 || level == 10));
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

// Exercise the actual input predicate and the policy together. No FSD state
// or alert image accompanies the hands-on or forward collision warning here.
void driverWarningRecovery() {
    for (unsigned seconds : {1u, 5u, 10u}) {
        for (bool collision : {false, true}) {
            LayoutPolicy p;
            p.configureRestore(false, seconds);
            auto s = parked();
            s.gear = Gear::Drive;
            CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
            s.wide = s.presented = true;
            CHECK(p.update(s, 0, 100) == Action::Idle);
            int hands = collision ? 1 : 3;
            int fcw = collision ? 6 : 0;
            auto tick = [&](int now) {
                s.warnings = driver_alerts::active([&](const char *key) {
                    if (key == driver_alerts::handsOn) return hands;
                    if (key == driver_alerts::forwardCollision) return fcw;
                    return -1;
                });
                return p.update(s, 0, now);
            };
            CHECK(tick(200) == Action::Shrink);
            s.wide = s.presented = false;
            CHECK(tick(300) == Action::Idle);
            CHECK(p.flags(s) & ALLPLAY_CAN_EXPAND);
            s.active = s.settled = false;
            CHECK(tick(1200) == Action::Idle);
            CHECK(tick(25000) == Action::Idle);
            hands = 1; // Driver acknowledged the wheel prompt.
            fcw = 0;
            CHECK(tick(25100) == Action::Idle); // Don't reopen a closed app.
            s.active = true;
            CHECK(tick(26500) == Action::Idle);
            s.settled = true;
            CHECK(tick(27000) == Action::Idle);
            CHECK(p.savedLayout() == Layout::Full);
            const int due = 27000 + seconds * 1000;
            CHECK(tick(due - 1) == Action::Idle);
            CHECK(tick(due) == Action::Present);
        }
    }
}

void driverWarningInterrupted() {
    enum Scenario { Covered, Opening, Disallowed, Closed, Switched };
    for (auto scenario : {Covered, Opening, Disallowed, Closed, Switched}) {
        LayoutPolicy p;
        auto s = parked();
        s.gear = Gear::Drive;
        s.wide = s.presented = true;
        CHECK(p.update(s, 0, 0) == Action::Idle);
        // QtCar can already have returned the content to its narrow window
        // when the first warning reaches the layout policy.
        s.active = s.wide = s.presented = false;
        s.warnings = driver_alerts::HandsOn;
        CHECK(p.update(s, 0, 100) == Action::Idle);
        CHECK(p.update(s, 0, 2000) == Action::Idle);
        s.active = true;
        CHECK(p.update(s, 0, 2100) == Action::Idle);
        s.warnings = 0;
        s.covered = scenario == Covered;
        s.settled = scenario != Opening;
        s.allowed = scenario != Disallowed;
        s.active = scenario != Closed && scenario != Switched;
        s.otherApp = scenario == Switched;
        const bool shouldRestore = s.active;
        CHECK(p.update(s, 0, 2200) == Action::Idle);
        CHECK(p.update(s, 0, 30000) == Action::Idle);
        s.active = s.settled = s.allowed = true;
        s.otherApp = s.covered = false;
        CHECK(p.update(s, 0, 31000) == Action::Idle);
        CHECK(p.update(s, 0, 35999) == Action::Idle);
        CHECK(p.update(s, 0, 36000) == (shouldRestore ? Action::Present : Action::Idle));
    }
}

void overlappingWarnings() {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    CHECK(p.update(s, ALLPLAY_EXPAND, 0) == Action::Present);
    s.presented = true; // warning arrives before the full frame settles
    s.warnings = driver_alerts::HandsOn;
    CHECK(p.update(s, ALLPLAY_EXPAND, 10) == Action::Shrink);
    s.presented = false;
    CHECK(p.flags(s) == (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, 0, 20) == Action::Idle);
    s.warnings |= driver_alerts::ParkAssist;
    CHECK(p.update(s, 0, 11000) == Action::Idle);
    s.warnings = driver_alerts::ParkAssist;
    CHECK(p.update(s, 0, 20000) == Action::Idle);
    s.warnings = 0;
    CHECK(p.update(s, 0, 26000) == Action::Idle);
    s.warnings = driver_alerts::HandsOn;
    CHECK(p.update(s, 0, 30999) == Action::Idle);
    CHECK(p.update(s, 0, 50000) == Action::Idle);
    s.warnings = 0;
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
        s.warnings = driver_alerts::HandsOn;
        // A simultaneous manual shrink cancels any automatic restoration.
        CHECK(p.update(s, wide ? ALLPLAY_SHRINK : 0, 100) ==
              (wide ? Action::Shrink : Action::Idle));
        s.wide = s.presented = false;
        CHECK(p.update(s, 0, 200) == Action::Idle);
        s.warnings = 0;
        CHECK(p.update(s, 0, 300) == Action::Idle);
        CHECK(p.update(s, 0, 5300) == Action::Idle);
    }
}

using Warning = driver_alerts::Mask;

void swipeDuringWarning(Warning warning) {
    LayoutPolicy p;
    auto s = parked();
    s.gear = Gear::Drive;
    s.wide = s.presented = true;
    s.warnings = warning;
    CHECK(p.update(s, 0, 0) == Action::Shrink);
    s.wide = s.presented = s.active = false;
    CHECK(p.update(s, 0, 100) == Action::Idle);
    s.warnings = 0;
    CHECK(p.update(s, 0, 2000) == Action::Idle);
    CHECK(p.update(s, 0, 8000) == Action::Idle);
    // A much later camera should not reopen the swiped-away window.
    p.cameraShown(s, 8500);
    p.cameraDismissed(9000);
    CHECK(p.update(s, 0, 9200) == Action::Idle);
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
    s.warnings = warning;
    CHECK(p.update(s, 0, 200) == (startedWide ? Action::Shrink : Action::Idle));
    s.wide = s.presented = false;
    CHECK(p.flags(s) == (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND));
    CHECK(p.update(s, 0, 300) == Action::Idle);
    CHECK(p.update(s, 0, 60000) == Action::Idle);
    s.warnings = 0;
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
    s.warnings = warning;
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
    CHECK(p.update(s, 0, 25000) == Action::Idle);
    s.warnings = 0;
    CHECK(p.update(s, 0, 25100) == Action::Idle);
    // A second warning just before the deadline resets the full five seconds.
    s.warnings = warning;
    CHECK(p.update(s, 0, 30099) == Action::Idle);
    s.warnings = 0;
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
    s.warnings = driver_alerts::ParkAssist;
    CHECK(p.update(s, 0, 227) == Action::Idle);
    CHECK(p.update(s, 0, 5450) == Action::Idle);
    s.gear = Gear::Park;
    CHECK(p.update(s, 0, 9467) == Action::Idle);
    s.warnings = 0;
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
    fixedWindowSize();
    restorePreferences();
    driveControls();
    parkToDrive();
    manualFullAfterDriveStart();
    cancelDriveStartTap();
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
    driverWarningRecovery();
    driverWarningInterrupted();
    overlappingWarnings();
    driverAlertStayNarrow();
    manualFullOverlappingWarnings();
    manualFullDuringSlideIn();
    visualCollisionField();
    repeatedCollisionDuringNotice();
    for (Warning warning : {driver_alerts::ParkAssist, driver_alerts::HandsOn, driver_alerts::ForwardCollision,
                            driver_alerts::CollisionEvent, driver_alerts::CollisionNotice,
                            driver_alerts::Takeover, driver_alerts::TakeoverNow, driver_alerts::AlertImage,
                            driver_alerts::Distraction, driver_alerts::Drowsiness}) {
        manualFullDuringWarning(warning);
        swipeDuringWarning(warning);
        warningInDrive(warning, true);
        warningInDrive(warning, false);
        warningAfterReverse(warning);
    }
    parkAssistAcrossShift();
    std::puts("OK: AllPlay controls, entry restore, cameras, alerts, park assist and configurable delay");
}
