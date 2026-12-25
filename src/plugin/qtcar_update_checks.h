#pragma once
#include <cstdint>
#include <link.h>

namespace allplay {
struct QtCarUpdateChecks {
    struct Binding {
        std::uintptr_t *slot = nullptr;
        std::uintptr_t original = 0;
    };
    Binding staged, softwarePage;
};

// Read only the two update bindings in the GUI object identified by LoadPlugin.
QtCarUpdateChecks qtCarUpdateChecks(const dl_phdr_info &gui);
} // namespace allplay
