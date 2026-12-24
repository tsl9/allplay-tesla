// Linux socketpair regression for the in-process Bluetooth workers. No BlueZ,
// external sockets or actual accessory credentials are required.
#include "rootd_iap2.h"
#include "iap2/link.h"
#include "iap2/wire.h"

#include <atomic>
#include <cerrno>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fcntl.h>
#include <openssl/ec.h>
#include <poll.h>
#include <set>
#include <string>
#include <sys/socket.h>
#include <thread>
#include <unistd.h>
#include <vector>

#define CHECK(t) do { if (!(t)) { std::fprintf(stderr, "rootd iAP2 test failed line %d: %s\n", \
    __LINE__, #t); std::exit(1); } } while (0)

#include "test_rootd_fixture.h"

namespace {
using namespace std::chrono_literals;
using Clock = std::chrono::steady_clock;
constexpr char iap[] = "/org/allplay/profile/iap2";
constexpr char carplay[] = "/org/allplay/profile/carplay";

void verifyChallenge(const std::vector<uint8_t>& cert, const std::vector<uint8_t>& digest,
                     const std::vector<uint8_t>& response) {
    const auto* p = cert.data();
    auto* key = d2i_PUBKEY(nullptr, &p, long(cert.size()));
    CHECK(key && p == cert.data() + cert.size() && response.size() == 64);
    // Convert the protocol's fixed-width r and s into OpenSSL's DER format.
    auto* sig = ECDSA_SIG_new();
    CHECK(sig && ECDSA_SIG_set0(sig, BN_bin2bn(response.data(), 32, nullptr),
                                BN_bin2bn(response.data() + 32, 32, nullptr)));
    unsigned char* der = nullptr;
    int n = i2d_ECDSA_SIG(sig, &der);
    auto* ctx = EVP_PKEY_CTX_new(key, nullptr);
    CHECK(n > 0 && ctx && EVP_PKEY_verify_init(ctx) == 1);
    CHECK(EVP_PKEY_verify(ctx, der, size_t(n), digest.data(), digest.size()) == 1);
    EVP_PKEY_CTX_free(ctx);
    OPENSSL_free(der);
    ECDSA_SIG_free(sig);
    EVP_PKEY_free(key);
}

struct Link {
    int fd[2]{};
    Link(const char *profile, const char *device, bool accepted = true) {
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fd) == 0);
        CHECK(rootd_iap2_connect(profile, device, fd[0]) == accepted);
        if (accepted) CHECK(fcntl(fd[0], F_GETFD) == FD_CLOEXEC);
        else closed();
    }
    ~Link() { close(fd[1]); }
    void closed() const {
        CHECK(fcntl(fd[0], F_GETFD) == -1 && errno == EBADF);
    }
    void awaitReap() const {
        for (int i = 0; i < 200 && fcntl(fd[0], F_GETFD) >= 0; ++i) {
            std::this_thread::sleep_for(5ms);
            rootd_iap2_reap();
        }
        closed();
    }
    void detect() const {
        pollfd p{fd[1], POLLIN, 0};
        CHECK(poll(&p, 1, 2000) == 1);
        uint8_t bytes[6];
        CHECK(recv(fd[1], bytes, sizeof bytes, MSG_DONTWAIT) == 6);
        CHECK(!std::memcmp(bytes, "\xff\x55\x02\x00\xee\x10", 6));
    }
    void identify(const char *expected, const std::vector<uint8_t> &expectedMac,
                  const RootdMfiIdentity* identity, const char* expectedIp, uint8_t channel) const {
        using namespace core::iap2;
        LinkConfig config;
        config.maxAcknowledgements = 1;
        LinkEngine phone(config);
        CsmFramer framer;
        const auto deadline = Clock::now() + 6s;
        auto flush = [&] {
            std::vector<uint8_t> out;
            if (phone.takeOutput(&out))
                CHECK(send(fd[1], out.data(), out.size(), MSG_NOSIGNAL) == ssize_t(out.size()));
        };
        auto notify = [&](uint16_t id, const Params& body = {}) {
            CHECK(phone.sendControl(csmFrame(id, body.encode()), 0));
            flush();
        };
        auto receive = [&] {
            CHECK(Clock::now() < deadline);
            pollfd p{fd[1], POLLIN, 0};
            CHECK(poll(&p, 1, 3000) == 1);
            uint8_t buf[4096];
            auto n = recv(fd[1], buf, sizeof buf, MSG_DONTWAIT);
            CHECK(n > 0);
            phone.feed(buf, size_t(n), 0);
            CHECK(!phone.dead());
            flush(); // Include ACKs even when we have no more requests to send.
        };
        auto next = [&](uint16_t &id) {
            std::vector<uint8_t> data, body;
            while (!framer.next(&id, &body)) {
                if (!phone.nextControl(&data)) { receive(); continue; }
                framer.feed(data.data(), data.size());
            }
            std::vector<Param> params;
            CHECK(parseParams(body.data(), body.size(), &params));
            return params;
        };
        phone.start(0);
        flush();
        while (!phone.ready()) receive();
        notify(0x1d00);
        uint16_t id;
        const auto params = next(id);
        CHECK(id == 0x1d01);
        CHECK(findParam(params, 0) && paramString(*findParam(params, 0)) == "AllPlay");
        CHECK(findParam(params, 3) && paramString(*findParam(params, 3)) == expected);
        const auto *bluetooth = findParam(params, 17);
        std::vector<Param> transport;
        CHECK(bluetooth && parseParams(bluetooth->payload.data(), bluetooth->payload.size(), &transport));
        const auto *address = findParam(transport, 3);
        CHECK(address && address->payload == expectedMac);
        auto checkList = [&](uint16_t key, const std::vector<uint16_t>& ids) {
            const auto* p = findParam(params, key);
            CHECK(p && p->payload.size() == ids.size() * 2);
            for (size_t i = 0; i < ids.size(); ++i)
                CHECK(((p->payload[2*i] << 8) | p->payload[2*i+1]) == ids[i]);
        };
        checkList(6, {0x4154, 0x4156, 0x4157, 0x4159, 0x4301, 0x5000, 0x5002, 0x5200,
                      0x5203, 0x5703, 0xaa01, 0xaa03, 0xae00, 0xae02});
        checkList(7, {0x4155, 0x4158, 0x4300, 0x4e0d, 0x4e0e, 0x5001, 0x5201, 0x5202,
                      0x5204, 0x5702, 0xaa00, 0xaa02, 0xaa04, 0xaa05, 0xae01, 0xea00, 0xea01});
        const auto* group = findParam(params, 30);
        std::vector<Param> display;
        CHECK(group && parseParams(group->payload.data(), group->payload.size(), &display));
        CHECK(findParam(display, 0) && paramU16(*findParam(display, 0)) == 42);
        CHECK(findParam(display, 6) && paramU16(*findParam(display, 6)) == 512);

        // Accept the accessory only after verifying the injected identity's
        // response. The final certificate request brackets the subscription
        // burst so early or duplicate subscriptions cannot go unnoticed.
        notify(0x1d02);
        notify(0xaa00);
        const auto cert = next(id);
        CHECK(id == 0xaa01 && cert.size() == 1 && cert[0].id == 0);
        CHECK(cert[0].payload == identity->certificate());
        std::vector<uint8_t> digest(32);
        for (size_t i = 0; i < digest.size(); ++i) digest[i] = uint8_t(i + 1);
        notify(0xaa02, Params{}.bytes(0, digest));
        const auto response = next(id);
        CHECK(id == 0xaa03 && response.size() == 1 && response[0].id == 0);
        verifyChallenge(cert[0].payload, digest, response[0].payload);
        notify(0xaa05);
        notify(0x1d02);
        notify(0xaa05);
        notify(0xaa00);
        std::set<uint16_t> pending{0x5000, 0x5200, 0xae00, 0x4157, 0x4154};
        while (!pending.empty()) {
            const auto request = next(id);
            CHECK(pending.erase(id) == 1);
            if (id != 0x5200) continue;
            CHECK(request.size() == 4 && request[0].id == 0 && paramU16(request[0]) == 42);
            for (size_t i = 1; i < request.size(); ++i)
                CHECK(request[i].id == i && request[i].payload.empty());
        }
        next(id);
        CHECK(id == 0xaa01 && phone.outputDrained());

        // Decode the actual messages on this link, including the snapshot
        // taken before the dispatcher switched to a different hotspot.
        notify(0x5702);
        const auto wifi = next(id);
        CHECK(id == 0x5703);
        const auto* wifiChannel = findParam(wifi, 4);
        CHECK(wifiChannel && wifiChannel->payload == std::vector<uint8_t>{channel});
        const auto* security = findParam(wifi, 3);
        CHECK(security && security->payload == std::vector<uint8_t>{2});
        notify(0x4300);
        const auto start = next(id);
        CHECK(id == 0x4301);
        const auto* port = findParam(start, 2);
        CHECK(port && port->payload.size() == 4 && paramU32(*port) == 7000);
        const auto* wireless = findParam(start, 1);
        std::vector<Param> fields;
        CHECK(wireless && parseParams(wireless->payload.data(), wireless->payload.size(), &fields));
        const auto* startChannel = findParam(fields, 2);
        CHECK(startChannel && startChannel->payload == wifiChannel->payload);
        const auto* ip = findParam(fields, 3);
        CHECK(ip && paramString(*ip) == expectedIp);
        const auto* startSecurity = findParam(fields, 4);
        CHECK(startSecurity && startSecurity->payload == security->payload);
    }
};

void blockedWriter() {
    int fd[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fd) == 0);
    const int small = 1024;
    CHECK(setsockopt(fd[0], SOL_SOCKET, SO_SNDBUF, &small, sizeof small) == 0);
    const char bytes[1024] = {};
    while (send(fd[0], bytes, sizeof bytes, MSG_DONTWAIT | MSG_NOSIGNAL) > 0) {}
    CHECK(errno == EAGAIN);
    CHECK(rootd_iap2_connect(iap, "stalled", fd[0]));
    std::this_thread::sleep_for(50ms);
    const auto start = Clock::now();
    rootd_iap2_disconnect(iap, "stalled");
    CHECK(Clock::now() - start < 1s);
    CHECK(fcntl(fd[0], F_GETFD) == -1 && errno == EBADF);
    close(fd[1]);
}
} // namespace

int main() {
    Fixture fixture;
    CHECK(!rootd_iap2_configure(nullptr));
    Link disabled(iap, "A", false);
    fixture.configure("unavailable", true);
    Link noIdentity(iap, "A", false);
    fixture.configure("old", false, "02:11:22:33:44:55");
    int nonSocket[2];
    CHECK(pipe(nonSocket) == 0);
    CHECK(!rootd_iap2_connect(iap, "A", nonSocket[0]));
    CHECK(fcntl(nonSocket[0], F_GETFD) == -1 && errno == EBADF);
    close(nonSocket[1]);
    blockedWriter();
    Link a(iap, "A");
    const std::string publicKey(64, '1');
    RootdIap2Config onboard{"06:AB:CD:EF:00:12", "192.168.247.1", "lab", "test-only",
                            "new", publicKey.c_str(), 7000, fixture.identity.get(), 149};
    CHECK(rootd_iap2_configure(&onboard));
    Link b(carplay, "A");
    a.identify("old", {0x02, 0x11, 0x22, 0x33, 0x44, 0x55}, fixture.identity.get(), "127.0.0.1", 0);
    b.identify("new", {0x06, 0xab, 0xcd, 0xef, 0x00, 0x12}, fixture.identity.get(), "192.168.247.1", 149);
    Link c(iap, "B");
    Link d(carplay, "B");
    c.detect();
    d.detect();
    Link full(iap, "C", false);
    Link replacement(iap, "A");
    replacement.detect();
    a.closed();
    rootd_iap2_disconnect(nullptr, "A");
    replacement.closed();
    b.closed();
    CHECK(fcntl(c.fd[0], F_GETFD) >= 0 && fcntl(d.fd[0], F_GETFD) >= 0);
    rootd_iap2_disconnect(iap, nullptr);
    c.closed();
    CHECK(fcntl(d.fd[0], F_GETFD) >= 0);
    CHECK(shutdown(d.fd[1], SHUT_RDWR) == 0);
    d.awaitReap();

    // Concurrent hotspot refresh and repeated enable/stop must leave neither
    // blocked workers nor stale descriptor owners.
    std::atomic<bool> done{false};
    std::thread refresh([&] {
        while (!done) {
            fixture.configure("updated");
            std::this_thread::sleep_for(1ms);
        }
    });
    for (int i = 0; i < 12; ++i) {
        Link link(iap, "A");
        link.detect();
        rootd_iap2_disconnect(nullptr, nullptr);
        link.closed();
    }
    done = true;
    refresh.join();
    Link active(iap, "A");
    active.detect();
    const auto start = Clock::now();
    rootd_iap2_stop();
    CHECK(Clock::now() - start < 1s);
    active.closed();
    Link stopped(iap, "A", false);
    fixture.configure();
    Link resumed(iap, "A");
    resumed.detect();
    rootd_iap2_stop();
    resumed.closed();
    rootd_iap2_stop();
    std::puts("PASS rootd iAP2 identification, authentication, subscriptions, snapshots, worker limit, blocked writes, reconnect and cleanup");
}
