#pragma once
#include <cstdint>

namespace allplay {
// Runtime switch for the service-mode geofence hook. It patches every
// verified in-process copy of VehicleUtils::isServiceModeAllowedOutsideGeofence
// only while the advanced-feature switch is enabled.
class GeofenceFilter {
public:
    explicit GeofenceFilter(std::uintptr_t guiBase) : gui(guiBase) {}
    GeofenceFilter(const GeofenceFilter &) = delete;
    GeofenceFilter &operator=(const GeofenceFilter &) = delete;
    ~GeofenceFilter();
    void sync(bool enabled);

private:
    const std::uintptr_t gui;
    bool requested = false;
};
} // namespace allplay
