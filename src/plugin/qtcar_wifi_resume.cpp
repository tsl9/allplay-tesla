#include "qtcar_wifi_resume.h"
#include "radio_snapshot.h"
#include <cstdio>
#include <cstring>
#include <ctime>
#include <dlfcn.h>
#include <link.h>
#include <sys/mman.h>
#include <unistd.h>

namespace allplay {
namespace {
constexpr char dependency[] = "_ZN11WifiManager21wifiDependencyChangedEv";
// Offset from the exported function in the Build-ID-checked GUI. Only the
// parked SoftAP branch tests WIFI_powered here. Its failure path releases
// the DataValue lock and leaves Wi-Fi unchanged. Never replace setWifiEnabled:
// the manual switch and other policies use the same setter.
#ifdef ALLPLAY_QTCAR_2026_2_11
constexpr unsigned offset = 0x11b5;
constexpr unsigned char jump[] = {0x31, 0xf3, 0xff, 0xff};
#else
constexpr unsigned offset = 0x1425;
constexpr unsigned char jump[] = {0x4d, 0xf6, 0xff, 0xff};
#endif
constexpr unsigned char check[] = {
    0x41, 0xf6, 0x44, 0x24, 0x34, 0x01, 0x0f, 0x84, // test valid bit, je unchanged
    jump[0], jump[1], jump[2], jump[3],
    0x45, 0x0f, 0xb6, 0x64, 0x24, 0x49, 0x45, 0x84, 0xe4, 0x0f, 0x84
};
unsigned users = 0;
unsigned char *owned = nullptr;

bool changeMask(unsigned char *mask, bool on) {
    // Change only the immediate of TEST, never a DataValue or a jump target.
    const long size = sysconf(_SC_PAGESIZE);
    if (size <= 0) return false;
    const auto addr = reinterpret_cast<std::uintptr_t>(mask);
    auto *page = reinterpret_cast<void *>(addr - addr % size);
    if (mprotect(page, size, PROT_READ | PROT_WRITE | PROT_EXEC)) return false;
    unsigned char expected = on ? 1 : 0;
    const bool changed = __atomic_compare_exchange_n(mask, &expected, on ? 0 : 1, false,
                                                     __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE);
    if (mprotect(page, size, PROT_READ | PROT_EXEC))
        std::perror("AllPlay: protecting Wi-Fi policy page");
    return changed;
}
} // namespace

bool wifiResumeActive(const char *path, uid_t owner, long long bootSeconds) {
    char text[48], extra;
    long long start;
    return radio_read(path, text, sizeof text, owner) &&
           std::sscanf(text, "v1 %lld%c", &start, &extra) == 1 &&
           start >= 0 && start <= bootSeconds && bootSeconds - start < 30;
}

unsigned char *wifiResumeMask(unsigned char *fn, std::size_t size) {
    if (!fn || size < offset + sizeof check || std::memcmp(fn + offset, check, sizeof check))
        return nullptr;
    return fn + offset + 5;
}

unsigned char *findWifiResumeMask(std::uintptr_t gui) {
    unsigned char *mask = nullptr;
    auto *fn = static_cast<unsigned char *>(dlsym(RTLD_DEFAULT, dependency));
    Dl_info info{};
    void *entry = nullptr;
    if (gui && fn && dladdr1(fn, &info, &entry, RTLD_DL_SYMENT) && entry &&
        info.dli_saddr == fn && reinterpret_cast<std::uintptr_t>(info.dli_fbase) == gui) {
        const auto *symbol = static_cast<const Elf64_Sym *>(entry);
        if (ELF64_ST_TYPE(symbol->st_info) == STT_FUNC)
            mask = users ? owned : wifiResumeMask(fn, symbol->st_size);
    }
    std::fprintf(stderr, "[AllPlayWifi] resume policy %s\n", mask ? "ready" : "unavailable");
    return mask;
}

bool WifiResumeFilter::restoring() const {
    struct timespec now{};
    return mask && !clock_gettime(CLOCK_BOOTTIME, &now) &&
           wifiResumeActive(WIFI_RESUME_PATH, 0, now.tv_sec);
}

void WifiResumeFilter::sync(bool restoring, int userSelected) {
    if (restoring && lastSelection != userSelected)
        std::fprintf(stderr, "[AllPlayWifi] hotspot resume userSelected=%d\n", userSelected);
    lastSelection = restoring ? userSelected : -2;
    const bool on = restoring && userSelected == 1;
    if (!mask || held == on) return;
    if (on) {
        if (users && owned != mask) return;
        if (!users && !changeMask(mask, true)) {
            std::perror("[AllPlayWifi] cannot guard SAP auto-off");
            mask = nullptr;
            return;
        }
        owned = mask;
        ++users;
    } else {
        if (users == 1 && !changeMask(mask, false)) {
            std::perror("[AllPlayWifi] cannot restore SAP policy");
            return;
        }
        if (!--users) owned = nullptr;
    }
    held = on;
    std::fprintf(stderr, "[AllPlayWifi] SAP auto-off %s userSelected=%d\n",
                 on ? "guarded" : "restored", userSelected);
}

WifiResumeFilter::~WifiResumeFilter() {
    sync(false, -1);
}
} // namespace allplay
