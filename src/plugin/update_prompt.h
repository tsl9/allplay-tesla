#pragma once
#include "layout_protocol.h"
#include <cstring>

namespace allplay::update_prompt {
constexpr char scheduled[] = "GUI_softwareUpdateScheduled";
constexpr char autoScheduled[] = "GUI_softwareUpdateAutoScheduled";
constexpr char installing[] = "GUI_softwareUpdateInProgress";
constexpr char gatewayInstalling[] = "GUI_softwareUpdateGatewayInProgress";
constexpr char mandatory[] = "GUI_softwareUpdateUndismissable";
constexpr char statusIcon[] = "SCHEDULE_statusIcon";
constexpr char available[] = "GUI_softwareUpdateAvailable";
constexpr char mapUpdate[] = "GUI_softwareUpdateIsMapUpdate";
constexpr char gameUpdate[] = "GUI_softwareUpdateIsGameUpdate";

// software_update.uiml uses SoftwareInstallPopup for countdown and
// failure. Never match a base class or a translated title.
inline bool matches(const char *type) {
    return type && !std::strcmp(type, "SoftwareUpdatePopup");
}

inline bool freshViewer(const unsigned long *report, unsigned long owner, unsigned long now) {
    return owner && report[0] == owner && report[1] == 1 && report[2] &&
           now >= report[2] && now - report[2] <= 2;
}

template<class Viewer> int switchSource(Viewer viewer) {
    return viewer() ? ALLPLAY_OTA_VIEWER : ALLPLAY_OTA_UNKNOWN;
}

struct Suppression {
    bool prompt, status;
};

// checkForStagedIndicatorFile uses the result for each spool separately.
// Zero continues the search, including a map in the second spool.
constexpr int stagedResult(int result) {
    return result == 1 ? 0 : result;
}

template<class Read> bool filterStaged(Suppression suppress, Read flag, bool separateAutoSchedule = true) {
    return suppress.prompt && (!separateAutoSchedule || flag(autoScheduled) == 0) &&
           flag(installing) == 0 && flag(gatewayInstalling) == 0;
}

template<class Read> Suppression suppression(int source, int icon, int required, Read flag) {
    if ((source != ALLPLAY_OTA_ROOTD && source != ALLPLAY_OTA_VIEWER) || required == 1)
        return {};
    // ScheduleStatusBarItem uses both clocks for software updates, but
    // shares the two download frames with maps and games. Keep the actual
    // appointment screen accessible even when its clock is hidden.
    const bool alarm = (icon == 1 || icon == 2) && (required == 0 || flag(available) == 1);
    const bool download = required == 0 && (icon == 3 || icon == 4) &&
                          flag(mapUpdate) == 0 && flag(gameUpdate) == 0;
    return {required == 0 && flag(scheduled) == 0, alarm || download};
}
} // namespace allplay::update_prompt
