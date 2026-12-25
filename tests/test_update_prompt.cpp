#include "update_prompt.h"
#include <cassert>
#include <cstring>
#include <initializer_list>

namespace {
auto suppression(int icon, int scheduled = 0, int mandatory = 0, int map = 0, int game = 0,
                 int available = -1, bool viewer = false) {
    const int source = allplay::update_prompt::switchSource([=] { return viewer; });
    return allplay::update_prompt::suppression(source, icon, mandatory, [=](const char *key) {
        if (!std::strcmp(key, "GUI_softwareUpdateScheduled")) return scheduled;
        if (!std::strcmp(key, "GUI_softwareUpdateAvailable")) return available;
        if (!std::strcmp(key, "GUI_softwareUpdateIsMapUpdate")) return map;
        if (!std::strcmp(key, "GUI_softwareUpdateIsGameUpdate")) return game;
        return -1;
    });
}

bool allowed(int scheduled = 0, int mandatory = 0, bool viewer = true) {
    return suppression(1, scheduled, mandatory, 0, 0, -1, viewer).prompt;
}
} // namespace

int main() {
    using allplay::update_prompt::stagedResult;
    static_assert(stagedResult(1) == 0);
    static_assert(stagedResult(0) == 0 && stagedResult(2) == 2);
    static_assert(stagedResult(-1) == -1 && stagedResult(3) == 3);
    using allplay::update_prompt::filterStaged;
    auto clear = [](const char *) { return 0; };
    const auto ordinary = suppression(1, 0, 0, 0, 0, 1, true);
    assert(filterStaged(ordinary, clear));
    assert(!filterStaged(suppression(1), clear));
    assert(!filterStaged(suppression(2, 1, 0, 0, 0, 1, true), clear));
    assert(!filterStaged(suppression(1, 0, 1, 0, 0, 1, true), clear));
    const auto legacy = [](const char *flag) {
        return std::strcmp(flag, "GUI_softwareUpdateAutoScheduled") ? 0 : -1;
    };
    assert(!filterStaged(ordinary, legacy));
    assert(filterStaged(ordinary, legacy, false));
    for (int state : {-1, 1}) {
        assert(!filterStaged(suppression(1, state, 0, 0, 0, 1, true), legacy, false));
        assert(!filterStaged(suppression(1, 0, state, 0, 0, 1, true), legacy, false));
    }
    for (auto *key : {"GUI_softwareUpdateAutoScheduled", "GUI_softwareUpdateInProgress",
                      "GUI_softwareUpdateGatewayInProgress"}) {
        for (int state : {-1, 1}) {
            auto read = [=](const char *flag) { return std::strcmp(flag, key) ? 0 : state; };
            assert(!filterStaged(ordinary, read));
            if (std::strcmp(key, "GUI_softwareUpdateAutoScheduled"))
                assert(!filterStaged(ordinary, read, false));
        }
    }

    using allplay::update_prompt::matches;
    using allplay::update_prompt::switchSource;
    assert(matches("SoftwareUpdatePopup"));
    assert(!matches(nullptr) && !matches("PopupView") && !matches("CameraPopupV2"));
    assert(!matches("SoftwareUpdatePopupV2") && !matches("SoftwareInstallPopup"));
    assert(!matches("AutoScheduleReminderPopup") && !matches("EarlyReleaseSoftwareUpdatePopup"));

    int reads = 0;
    assert(switchSource([&] { return ++reads, true; }) == ALLPLAY_OTA_VIEWER && reads == 1);
    assert(switchSource([&] { return ++reads, false; }) == ALLPLAY_OTA_UNKNOWN && reads == 2);

    using allplay::update_prompt::freshViewer;
    unsigned long report[] = {123, 1, 42};
    assert(freshViewer(report, 123, 44));
    assert(!freshViewer(report, 0, 42) && !freshViewer(report, 321, 42));
    assert(!freshViewer(report, 123, 45) && !freshViewer(report, 123, 41));
    report[1] = 0;
    assert(!freshViewer(report, 123, 42));

    // Without a fresh viewer-owned relay the switch is unknown, never assumed on.
    assert(!allowed(0, 0, false) && !suppression(1).status);
    assert(suppression(1, 0, 0, 0, 0, 1, true).status);
    assert(allowed());
    assert(!allowed(0, 0, false));
    assert(!allowed(1, 0) && !allowed(0, 1));
    assert(!allowed(-1, 0) && !allowed(0, -1));
    assert(suppression(1, 0, 0, 0, 0, -1, true).status);
    assert(suppression(2, 1, 0, 0, 0, -1, true).status &&
           !suppression(2, 1, 0, 0, 0, -1, true).prompt);
    assert(!suppression(1, 0, 1, 0, 0, -1, true).status &&
           !suppression(1, 0, -1, 0, 0, -1, true).status);
    auto clock = suppression(1, 0, -1, 0, 0, 1, true);
    assert(clock.status && !clock.prompt);
    assert(!suppression(1, 0, 1, 0, 0, 1, true).status);
    assert(!suppression(1, 0, 0, 0, 0, -1, false).status);
    assert(!suppression(-1, 0, 0, 0, 0, -1, true).status);
    assert(!suppression(0, 0, 0, 0, 0, -1, true).status);
    assert(!suppression(5, 0, 0, 0, 0, -1, true).status);
    for (int icon = 3; icon <= 4; ++icon) {
        assert(suppression(icon, 0, 0, 0, 0, -1, true).status);
        assert(!suppression(icon, 0, 0, 1, 0, -1, true).status);
        assert(!suppression(icon, 0, 0, 0, 1, -1, true).status);
        assert(!suppression(icon, 0, 0, -1, 0, -1, true).status);
    }
}
