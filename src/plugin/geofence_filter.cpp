#include "geofence_filter.h"
#include "qtcar_geofence.h"
#include <cstdio>

namespace allplay {
namespace {
// View lifetime and toggle updates run on the Qt thread.
QtCarGeofenceBindings targets{};
std::uintptr_t resolvedGui = 0;
unsigned users = 0;

bool installAll(bool enabled) {
    unsigned changed = 0;
    for (; changed < targets.count; ++changed)
        if (!qtCarGeofenceBind(targets.items[changed], enabled)) break;
    if (changed == targets.count) return true;
    bool rolledBack = true;
    for (unsigned i = 0; i < changed; ++i)
        if (!qtCarGeofenceBind(targets.items[i], !enabled)) rolledBack = false;
    if (!rolledBack)
        std::fputs("[AllPlayGeofence] rollback incomplete, retrying later\n", stderr);
    return false;
}
} // namespace

void GeofenceFilter::sync(bool on) {
    if (requested == on) return;
    if (on) {
        if (!resolvedGui) {
            resolvedGui = gui;
            targets = qtCarFindGeofenceBindings(gui);
            if (!targets.count)
                std::fputs("[AllPlayGeofence] hook unavailable, keeping native check\n", stderr);
        }
        if (resolvedGui != gui || !targets.count) return;
    }
    if (on) {
        if (!users) {
            if (!installAll(true)) {
                std::fputs("[AllPlayGeofence] could not install every hook\n", stderr);
                requested = true; // Keep the native check until the switch changes.
                return;
            }
            std::fprintf(stderr, "[AllPlayGeofence] hook enabled, bindings=%u\n", targets.count);
        }
        ++users;
        requested = true;
    } else {
        if (users && --users) {
            requested = false;
            return;
        }
        if (!installAll(false)) {
            std::fputs("[AllPlayGeofence] could not restore every hook\n", stderr);
            if (!users) ++users; // Retry on the next poll while requested stays true.
            return;
        }
        std::fputs("[AllPlayGeofence] hook disabled\n", stderr);
        requested = false;
    }
}

GeofenceFilter::~GeofenceFilter() {
    sync(false);
}
} // namespace allplay
