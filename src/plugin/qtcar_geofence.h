#pragma once
#include <cstdint>
#include <link.h>

namespace allplay {
// One R_X86_64_JUMP_SLOT binding of VehicleUtils::isServiceModeAllowedOutsideGeofence().
struct QtCarGeofenceBinding {
    std::uintptr_t *slot = nullptr;
    std::uintptr_t original = 0;
};

struct QtCarGeofenceBindings {
    static constexpr unsigned capacity = 8;
    QtCarGeofenceBinding items[capacity];
    unsigned count = 0;
};

// Read only the jump-slot bindings for the function in one loaded ELF object.
QtCarGeofenceBindings qtCarGeofenceBindings(const dl_phdr_info &lib);

// Find the bindings in the live process whose slot currently resolves to one
// of the exported copies of the function (both QtCarGUI and QtCarVAPI).
QtCarGeofenceBindings qtCarFindGeofenceBindings(std::uintptr_t guiBase);

// Redirect one validated jump-slot binding to a wrapper that returns true, or
// restore its original target. The slot lives in RELRO; executable memory is
// never changed.
bool qtCarGeofenceBind(const QtCarGeofenceBinding &binding, bool installed);
} // namespace allplay
