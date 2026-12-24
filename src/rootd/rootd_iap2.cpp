#include "rootd_iap2.h"
#include "common/log.h"
#include "iap2/wireless_client.h"

#include <array>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <fcntl.h>
#include <memory>
#include <poll.h>
#include <string>
#include <sys/socket.h>
#include <thread>
#include <unistd.h>
#include <utility>

namespace {
using namespace std::chrono_literals;
std::atomic<int> receiver{RX_STOPPED};
std::atomic<uint64_t> hotspot{0};

// The snapshot identifies the hotspot even when an update arrives between
// NewConnection taking the snapshot and the dispatcher recording the link.
struct Config : core::iap2::WirelessTriggerConfig {
    const uint64_t generation = hotspot.load();
};

// Only the dispatcher owns and closes the descriptor. shutdown() interrupts
// both directions without allowing the fd number to be reused before join().
class Session final : public core::IByteStream {
    const std::string profile_, device_;
    const int fd_;
    const uint64_t generation_;
    std::atomic<bool> cancelled_{false}, finished_{false};
    std::thread worker_;

    int read(uint8_t *buf, size_t size, int timeoutMs) override {
        if (cancelled_) return -1;
        pollfd p{fd_, POLLIN, 0};
        const int ready = ::poll(&p, 1, timeoutMs);
        if (cancelled_) return -1;
        if (ready <= 0) return ready < 0 && errno != EINTR ? -1 : 0;
        if (!(p.revents & POLLIN)) return -1;
        const auto n = ::recv(fd_, buf, size, MSG_DONTWAIT);
        if (n < 0 && (errno == EAGAIN || errno == EINTR)) return 0;
        return n > 0 ? int(n) : -1;
    }

    bool writeAll(const uint8_t *buf, size_t size) override {
        using Clock = std::chrono::steady_clock;
        const auto deadline = Clock::now() + 4s;
        while (size) {
            if (cancelled_ || Clock::now() >= deadline) return false;
            // Stop stale announcements even before the next dispatcher tick.
            if (!currentHotspot() && receiver.load() < RX_CONNECTING) return false;
            const auto n = ::send(fd_, buf, size, MSG_DONTWAIT | MSG_NOSIGNAL);
            if (n > 0) {
                buf += n;
                size -= size_t(n);
                continue;
            }
            if (!n) return false;
            if (errno == EINTR) continue;
            if (errno != EAGAIN) return false;
            pollfd p{fd_, POLLOUT, 0};
            if (::poll(&p, 1, 100) < 0 && errno != EINTR) return false;
            if (p.revents & (POLLERR | POLLHUP | POLLNVAL)) return false;
        }
        return true;
    }

    void close() override {
        if (!cancelled_.exchange(true)) ::shutdown(fd_, SHUT_RDWR);
    }

public:
    Session(const char *profile, const char *device, int fd, uint64_t generation)
        : profile_(profile), device_(device), fd_(fd), generation_(generation) {}
    ~Session() override {
        close();
        if (worker_.joinable()) worker_.join();
        ::close(fd_);
    }

    bool matches(const char *profile, const char *device) const {
        return (!profile || profile_ == profile) && (!device || device_ == device);
    }
    bool finished() const { return finished_.load(); }
    bool currentHotspot() const { return generation_ == hotspot.load(); }

    void start(Config config) {
        config.cancel = &cancelled_;
        worker_ = std::thread([this, cfg = std::move(config)]() mutable {
            try {
                const auto channel = cfg.channel;
                const auto port = cfg.airPlayPort;
                const auto ip = cfg.ipAddresses.front();
                const auto security = cfg.securityType;
                core::iap2::WirelessTrigger trigger(this, std::move(cfg));
                trigger.setStageCb([channel, port, ip, security](core::iap2::TriggerStage stage) {
                    std::fprintf(stderr, "allplay-rootd: iAP2 stage=%d%s\n", int(stage),
                        stage == core::iap2::TriggerStage::Authenticated ? " MFi accepted by phone" : "");
                    if (stage == core::iap2::TriggerStage::WifiConfigSent)
                        std::fprintf(stderr, "allplay-rootd: iAP2 0x5703 channel=%d security=%d\n",
                                     channel, security);
                    if (stage == core::iap2::TriggerStage::StartSessionSent)
                        std::fprintf(stderr, "allplay-rootd: iAP2 0x4301 endpoint=%s:%u channel=%d security=%d\n",
                                     ip.c_str(), unsigned(port), channel, security);
                });
                if (!trigger.run() && !cancelled_)
                    std::fputs("allplay-rootd: iAP2 ended before handoff\n", stderr);
            } catch (...) {
                std::fputs("allplay-rootd: iAP2 worker failed\n", stderr);
            }
            close();
            finished_ = true;
        });
    }
};

// Both profiles can be active during handoff. Bound the number of simultaneous
// workers even when callbacks for a second device race with disconnects.
std::array<std::unique_ptr<Session>, 4> sessions;
std::shared_ptr<Config> current;
std::atomic<long long> lastHeartbeat{0};

long long elapsedMs() {
    return std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now().time_since_epoch()).count();
}

bool present(const char *s) { return s && *s; }
} // namespace

bool rootd_iap2_configure(const RootdIap2Config *cfg) {
    if (!cfg || !present(cfg->bt_mac) || !present(cfg->ip) || !cfg->port ||
        !present(cfg->ssid) || !present(cfg->passphrase) || !cfg->identity ||
        !present(cfg->device_id) || !present(cfg->public_key_hex) ||
        std::strlen(cfg->public_key_hex) != 64) return false;
    try {
        // The upstream info-level trace includes raw messages and identifiers.
        core::setLogLevel(core::Level::Error);
        auto next = std::make_shared<Config>();
        next->btMac = cfg->bt_mac;
        next->ipAddresses = {cfg->ip};
        next->airPlayPort = cfg->port;
        next->channel = cfg->channel;
        next->ssid = cfg->ssid;
        next->passphrase = cfg->passphrase;
        next->securityType = 2;
        next->mfiIdentity = cfg->identity;
        next->name = ALLPLAY_RECEIVER_NAME;
        next->serial = next->deviceIdentifier = cfg->device_id;
        next->publicKeyHex = cfg->public_key_hex;
        next->phoneConnected = [] { return rootd_iap2_receiver_state() >= RX_CONNECTING; };
        std::atomic_store(&current, std::move(next));
        return true;
    } catch (...) {
        return false;
    }
}

bool rootd_iap2_connect(const char *profile, const char *device, int fd) {
    if (fd < 0) return false;
    auto config = std::atomic_load(&current);
    int type = 0;
    socklen_t length = sizeof(type);
    if (!config || !present(profile) || !present(device) ||
        ::fcntl(fd, F_SETFD, FD_CLOEXEC) < 0 ||
        ::getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &length) != 0 || type != SOCK_STREAM) {
        ::close(fd);
        return false;
    }
    rootd_iap2_reap();
    rootd_iap2_disconnect(profile, device);
    for (auto &slot : sessions) {
        if (slot) continue;
        try {
            auto session = std::make_unique<Session>(profile, device, fd, config->generation);
            fd = -1; // session now owns the descriptor even if thread creation fails
            session->start(*config);
            slot = std::move(session);
            return true;
        } catch (...) {
            break;
        }
    }
    if (fd >= 0) ::close(fd);
    return false;
}

void rootd_iap2_disconnect(const char *profile, const char *device) {
    for (auto &session : sessions)
        if (session && session->matches(profile, device)) session.reset();
}

void rootd_iap2_reap() {
    for (auto &session : sessions)
        if (session && session->finished()) session.reset();
}

void rootd_iap2_receiver(int state) {
    receiver.store(state);
    lastHeartbeat.store(elapsedMs());
}

int rootd_iap2_receiver_state() {
    if (elapsedMs() - lastHeartbeat.load() > 7000) return RX_STALE;
    return receiver.load();
}

bool rootd_iap2_busy() {
    for (const auto &slot : sessions)
        if (slot && !slot->finished()) return true;
    return false;
}

void rootd_iap2_clear_config() {
    std::atomic_store(&current, std::shared_ptr<Config>{});
}

void rootd_iap2_hotspot_changed() {
    ++hotspot;
}

bool rootd_iap2_keep_current_hotspot(const char *device) {
    bool fresh = false;
    for (auto &session : sessions) {
        if (!session || !session->matches(nullptr, device)) continue;
        if (session->currentHotspot()) fresh = true;
        else session.reset();
    }
    return fresh;
}

void rootd_iap2_stop() {
    rootd_iap2_disconnect(nullptr, nullptr);
    rootd_iap2_clear_config();
}
