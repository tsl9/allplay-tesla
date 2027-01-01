#pragma once

namespace allplay {
namespace driver_alerts {
// QtCar ClusterFSDMessage sets the image flag for the wheel (normal or
// red) and warning icon. Primary text alone also covers routine maneuvers.
constexpr char alertImage[] = "GUI_showingAlertImageContextMessage";
constexpr char takeover[] = "GUI_autopilotNotificationTakeover";
constexpr char takeoverNow[] = "GUI_centerDisplayTakeOverNow";
constexpr char handsOn[] = "DAS_autopilotHandsOnState";
constexpr char forwardCollision[] = "DAS_longCollisionWarning";
constexpr char distraction[] = "APP_ADDWSystemStatus";
constexpr char drowsiness[] = "APP_DDAWSystemStatus";
constexpr char distractionEnabled[] = "GUI_driverDistractionWarningEnabled";
constexpr char drowsinessEnabled[] = "GUI_driverDrowsinessWarningEnabled";
constexpr const char *watched[] = {
    alertImage, takeover, takeoverNow, handsOn, forwardCollision, distraction, drowsiness,
    distractionEnabled, drowsinessEnabled
};

// Keep simultaneous warnings distinct. A manual expansion covers only the
// warnings already present at the time of the tap.
using Mask = unsigned;
enum : Mask {
    AlertImage = 1u << 0, Takeover = 1u << 1, TakeoverNow = 1u << 2,
    HandsOn = 1u << 3, HandsOnChime = 1u << 4, HandsOnEscalated = 1u << 5,
    ForwardCollision = 1u << 6, CollisionNotice = 1u << 7,
    Distraction = 1u << 8, Drowsiness = 1u << 9, ParkAssist = 1u << 10,
    CollisionEvent = 1u << 11
};

// DAS and the visualization can report the same active FCW. Its alert and
// notification can appear later and outlive it. A tap covers those echoes
// but a fresh FCW after a clear must still interrupt a lingering alert.
constexpr Mask withCollisionSources(Mask warnings, bool visual, bool event, bool notice) {
    if (visual) warnings |= ForwardCollision;
    if (event || (warnings & ForwardCollision)) warnings |= CollisionEvent;
    if (notice || (warnings & CollisionEvent)) warnings |= CollisionNotice;
    return warnings;
}

// CollisionWarningNameMap on both supported hosts. Include CutInVehicle (7)
// even though the chime table skips it. None (0), reserved and SNA (15) are idle.
constexpr bool collisionActive(int value) {
    return value >= 1 && value <= 12;
}

// Read current indicators independently. A takeover can outlive ActiveFsd.
// Missing/invalid data is -1. Only an explicit preference off suppresses
// the corresponding standalone distraction or drowsiness warning.
template<class Read> Mask active(Read read) {
    Mask warnings = 0;
    if (collisionActive(read(forwardCollision))) warnings |= ForwardCollision;
    if (read(alertImage) == 1) warnings |= AlertImage;
    if (read(takeover) == 1) warnings |= Takeover;
    if (read(takeoverNow) == 1) warnings |= TakeoverNow;
    // Escalation adds a warning. Stepping down does not start another one.
    switch (read(handsOn)) {
    case 6: case 7:  // slowing, struck out
    case 9: case 10: // escalated chimes
        warnings |= HandsOn | HandsOnChime | HandsOnEscalated;
        break;
    case 4: case 5: warnings |= HandsOn | HandsOnChime; break;
    case 3: warnings |= HandsOn; break;
    default: break; // Includes NotDetected (2), Suspended (8) and SNA.
    }
    if (read(distraction) == 2 && read(distractionEnabled) != 0) warnings |= Distraction;
    if (read(drowsiness) == 1 && read(drowsinessEnabled) != 0) warnings |= Drowsiness;
    return warnings;
}
} // namespace driver_alerts
} // namespace allplay
