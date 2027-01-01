#pragma once
#include <cstddef>
#include <cstdint>
#include <sys/types.h>

namespace allplay {
bool wifiResumeActive(const char *path, uid_t owner, long long bootSeconds);
unsigned char *wifiResumeMask(unsigned char *dependencyChanged, std::size_t size);
unsigned char *findWifiResumeMask(std::uintptr_t gui);

// The Qt thread owns both the view and WifiManager. A transiently invalid
// DataValue is never permission to change a station setting.
class WifiResumeFilter {
    unsigned char *mask = nullptr;
    bool held = false;
    int lastSelection = -2;
public:
    explicit WifiResumeFilter(unsigned char *validatedMask) : mask(validatedMask) {}
    ~WifiResumeFilter();
    WifiResumeFilter(const WifiResumeFilter &) = delete;
    WifiResumeFilter &operator=(const WifiResumeFilter &) = delete;
    void sync(bool restoring, int userSelected);
    bool restoring() const;
};
} // namespace allplay
