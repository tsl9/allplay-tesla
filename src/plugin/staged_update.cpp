#include "staged_update.h"
#include "qtcar_inputs.h"
#include "qtcar_update_checks.h"
#include "update_prompt.h"
#include <QtCore/QCoreApplication>
#include <atomic>
#include <cstdio>
#include <dlfcn.h>
#include <string>
#include <sys/mman.h>
#include <unistd.h>
#include <utility>

class SoftwareUpdateManager;
class VersionInfoAndReleaseNotes;

namespace allplay {
namespace {
enum class Check { Staged, SoftwarePage };
using Instance = SoftwareUpdateManager *(*)();
using Rescan = void (*)(SoftwareUpdateManager *);
struct UpdateApi {
    std::uintptr_t gui;
    QtCarUpdateChecks checks;
    Instance instance;
    Rescan rescan;
};
UpdateApi api{};

int findChecks(dl_phdr_info *lib, size_t, void *) {
    // Only inspect the object whose GNU Build ID LoadPlugin verified.
    if (lib->dlpi_addr != api.gui) return 0;
    api.checks = qtCarUpdateChecks(*lib);
    return 1;
}

void resolveChecks(std::uintptr_t gui) {
    if (api.gui || !gui) return;
    api.gui = gui;
    dl_iterate_phdr(findChecks, nullptr);
    // Avoid mandatory QtCar imports. Without a rescan we cannot restore
    // the current staged status, but the page check remains independent.
    api.instance = reinterpret_cast<Instance>(
        dlsym(RTLD_DEFAULT, "_ZN21SoftwareUpdateManager8instanceEv"));
    api.rescan = reinterpret_cast<Rescan>(
        dlsym(RTLD_DEFAULT, "_ZN21SoftwareUpdateManager27checkForStagedIndicatorFileEv"));
}

unsigned users = 0; // View lifetime and rescans run on the Qt thread.
std::atomic<bool> stagedBound{false}, pageBound{false}, masked{false};

int readStaged(SoftwareUpdateManager *manager, std::string folder) {
    // Call the verified original directly, outside its GUI binding.
    const auto read = reinterpret_cast<decltype(&readStaged)>(api.checks.staged.original);
    const int result = read(manager, std::move(folder));
    if (!stagedBound) return result;
    const int filtered = update_prompt::stagedResult(result);
    if (filtered != result) masked = true;
    return filtered;
}

// onAboutControlsPanelShown asks this before showing the spinner or
// issuing check_for_firmware_update. Leave the last real check time alone.
bool shouldQueryFirmware(const VersionInfoAndReleaseNotes *view) {
    const auto query = reinterpret_cast<decltype(&shouldQueryFirmware)>(api.checks.softwarePage.original);
    return !pageBound && query(view);
}

bool bindCheck(Check check, bool install) {
    // Both builds use BIND_NOW and RELRO. Change just the verified data slot,
    // never executable memory or another plugin's binding.
    const bool staged = check == Check::Staged;
    const auto [slot, reader] = staged ? api.checks.staged : api.checks.softwarePage;
    if (!slot || !reader) return false;
    const auto filter = staged ? reinterpret_cast<std::uintptr_t>(&readStaged)
                               : reinterpret_cast<std::uintptr_t>(&shouldQueryFirmware);
    auto expected = install ? reader : filter;
    if (__atomic_load_n(slot, __ATOMIC_ACQUIRE) != expected) return false;
    const long pageSize = sysconf(_SC_PAGESIZE);
    if (pageSize <= 0) return false;
    const auto address = reinterpret_cast<std::uintptr_t>(slot);
    auto *page = reinterpret_cast<void *>(address - address % pageSize);
    if (mprotect(page, pageSize, PROT_READ | PROT_WRITE)) {
        // If the host denies detachment, the disabled reader must remain
        // callable even after the view's library handle is released.
        if (!install) {
            Dl_info info{};
            if (dladdr(reinterpret_cast<void *>(filter), &info) && info.dli_fname)
                dlopen(info.dli_fname, RTLD_NOW | RTLD_NOLOAD);
        }
        return false;
    }
    const bool changed = __atomic_compare_exchange_n(slot, &expected, install ? filter : reader,
                                                     false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE);
    if (!mprotect(page, pageSize, PROT_READ)) return changed;
    if (install && changed) {
        expected = filter;
        __atomic_compare_exchange_n(slot, &expected, reader, false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE);
    }
    if (mprotect(page, pageSize, PROT_READ)) std::perror("AllPlay: restoring QtCar update check page");
    return !install && changed;
}
} // namespace

void StagedUpdateFilter::sync(bool on) {
    if (requested == on) return;
    if (on) {
        resolveChecks(gui);
        if (!gui || api.gui != gui) return;
    }
    requested = on;
    if (on) {
        if (++users != 1) return;
        // Each check can fall back independently on a binding mismatch.
        stagedBound = api.instance && api.rescan && bindCheck(Check::Staged, true);
        pageBound = bindCheck(Check::SoftwarePage, true);
        if (!stagedBound)
            std::fputs("AllPlay: staged reader unavailable, keeping native scan\n", stderr);
        if (!pageBound)
            std::fputs("AllPlay: software page check unavailable, keeping native query\n", stderr);
        // QtCar usually scanned before the view was loaded. Do not create
        // an update manager in an uninitialised host.
        if (!stagedBound || !readQtCarValue(update_prompt::available).toBool()) return;
    } else {
        if (--users) return;
        // A check left in place by a failed detach must stay inactive even
        // when the other check is successfully enabled later.
        const bool detachPage = pageBound.exchange(false);
        const bool detachStaged = stagedBound.exchange(false);
        if (detachPage && !bindCheck(Check::SoftwarePage, false))
            std::fputs("AllPlay: could not detach software page check\n", stderr);
        if (detachStaged && !bindCheck(Check::Staged, false))
            std::fputs("AllPlay: could not detach staged reader\n", stderr);
        if (!masked.exchange(false) || QCoreApplication::closingDown()) return;
    }
    // Re-evaluate current files, including a package removed while hidden.
    if (auto *manager = api.instance()) api.rescan(manager);
}

StagedUpdateFilter::~StagedUpdateFilter() {
    sync(false);
}
} // namespace allplay
