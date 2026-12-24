// Exercise ParkProtocol and the real event writer against an in-memory phone.
#include "park_protocol.h"
#include "park_proxy.h"
#include "airplay/info.h"
#include "airplay/event_channel.h"
#include "airplay/session.h"
#include "crypto/hkdf.h"

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstdlib>
#include <deque>
#include <future>
#include <mutex>
#include <thread>

namespace {
using namespace core::bplist;
using namespace std::chrono_literals;
using Bytes = std::vector<uint8_t>;

#define CHECK(expr) do { if (!(expr)) { \
    std::fprintf(stderr, "park session failed at line %d: %s\n", __LINE__, #expr); \
    std::abort(); } } while (false)

NodePtr decode(const Ptr& object) {
    const auto encoded = serialize(object);
    auto result = parse(encoded.data(), encoded.size());
    CHECK(result);
    return result;
}

struct Phone {
    core::airplay::ControlCipher cipher;
    std::mutex mutex;
    std::condition_variable ready;
    std::deque<std::pair<std::string, NodePtr>> messages;

    explicit Phone(const Bytes& fixture)
        : cipher(core::crypto::hkdfSha512(fixture, "Events-Salt", "Events-Write-Encryption-Key").data(),
                 core::crypto::hkdfSha512(fixture, "Events-Salt", "Events-Read-Encryption-Key").data()) {}

    void receive(const uint8_t* data, size_t size) {
        cipher.feed(data, size);
        Bytes plain, frame;
        while (cipher.next(&frame)) plain.insert(plain.end(), frame.begin(), frame.end());
        CHECK(!cipher.failed());
        const std::string text(plain.begin(), plain.end());
        const auto end = text.find("\r\n\r\n");
        CHECK(end != text.npos && text.find("POST /command RTSP/1.0\r\n") == 0);
        auto body = parse(plain.data() + end + 4, plain.size() - end - 4);
        std::string stream;
        const std::string header = "\r\nX-Apple-StreamID: ";
        const auto at = text.find(header);
        if (at < end) {
            const auto start = at + header.size();
            stream = text.substr(start, text.find("\r\n", start) - start);
            const auto bytes = dataOf(dictGet(dictGet(body, "params"), "data"));
            body = parse(bytes.data(), bytes.size());
        }
        CHECK(body && body->type == NodeType::Dict);
        std::lock_guard<std::mutex> guard(mutex);
        messages.emplace_back(std::move(stream), std::move(body));
        ready.notify_one();
    }

    // State changes are asynchronous. Leave unrelated messages for their own checks.
    NodePtr take(const std::string& stream, const std::string& type, const std::string& name = {}) {
        std::unique_lock<std::mutex> lock(mutex);
        NodePtr message;
        if (!ready.wait_for(lock, 3s, [&] {
            for (auto it = messages.begin(); it != messages.end(); ++it) {
                const auto& [id, body] = *it;
                if (id != stream || strOf(dictGet(body, "type")) != type) continue;
                if (!name.empty() && strOf(dictGet(body, "name")) != name) continue;
                message = body;
                messages.erase(it);
                return true;
            }
            return false;
        })) {
            std::fprintf(stderr, "missing stream=%s type=%s name=%s\n", stream.c_str(), type.c_str(), name.c_str());
            std::abort();
        }
        return message;
    }

    void status(bool allowed, const std::string& expected) {
        auto params = dictGet(take("", "setVideoPlaybackAllowed"), "params");
        auto permission = dictGet(params, "videoPlaybackAllowed");
        CHECK(permission && permission->type == NodeType::Bool && permission->b == allowed);
        CHECK(strOf(dictGet(params, "playbackStatus")) == expected);
    }
};

struct Stream final : core::ITcpStream {
    Phone& phone;
    explicit Stream(Phone& p) : phone(p) {}
    int read(uint8_t*, size_t, int) override { std::this_thread::sleep_for(1ms); return 0; }
    bool writeAll(const uint8_t* data, size_t size) override { phone.receive(data, size); return true; }
    void close() override {}
};

struct Listener final : core::ITcpListener {
    std::unique_ptr<Stream> stream;
    explicit Listener(Phone& phone) : stream(std::make_unique<Stream>(phone)) {}
    bool start(const std::string&, uint16_t, std::string*) override { return true; }
    std::unique_ptr<core::ITcpStream> accept(int) override { return std::move(stream); }
    uint16_t port() const override { return 1; }
    void stop() override {}
};

struct Video final : allplay::ParkVideo {
    std::atomic<bool> permitted{true};
    mutable std::mutex mutex;
    allplay::ParkState current;
    std::shared_ptr<allplay::ParkResources> resources;

    bool allowed() const override { return permitted; }
    void permitUntil(uint64_t) override {}
    bool load(const std::string& url, double pos) override { return loadWithResources(url, pos, {}); }
    bool loadWithResources(const std::string&, double, std::shared_ptr<allplay::ParkResources> r) override {
        std::lock_guard<std::mutex> lock(mutex);
        resources = std::move(r);
        current = {};
        current.active = true;
        return true;
    }
    void play(bool on) override {
        std::lock_guard<std::mutex> lock(mutex);
        current.playWhenReady = on;
        current.playing = current.prepared && on;
        if (on) current.visible = true;
    }
    void firstFrame() {
        std::lock_guard<std::mutex> lock(mutex);
        CHECK(current.playWhenReady);
        current.prepared = current.playing = true;
        current.position = 1.5;
        current.duration = 30;
    }
    void mute(bool on) override { std::lock_guard<std::mutex> lock(mutex); current.muted = on; }
    void show() override {}
    void seek(double) override {}
    void stop() override { std::lock_guard<std::mutex> lock(mutex); current = {}; resources.reset(); }
    allplay::ParkState state() const override { std::lock_guard<std::mutex> lock(mutex); return current; }
    std::shared_ptr<allplay::ParkResources> source() const {
        std::lock_guard<std::mutex> lock(mutex);
        return resources;
    }
};

std::string uuid(const NodePtr& parent, const char* key) {
    return strOf(dictGet(dictGet(parent, key), "uuid"));
}

void checkProjectionOnly(const std::shared_ptr<Video>& video) {
    using namespace core::airplay;
    DeviceInfo device;
    device.splitWidth = 800;
    device.splitHeight = 600;
    SessionConfig cfg;
    cfg.parkVideo = video;
    cfg.info = &device;
    Session session(cfg);
    auto request = [&](const char* method, const Ptr& body = {}) {
        RtspRequest req;
        req.method = method;
        req.uri = req.method == "GET" ? "/info" : "/";
        if (body) req.body = serialize(body);
        const auto reply = session.handle(req);
        CHECK(reply.status == 200);
        return reply.body;
    };
    const auto full = buildInfoPlist(device, allplay::ParkProtocol(video).info(device));
    const auto projection = buildInfoPlist(device);
    CHECK(full != projection && request("GET") == full);
    // This phone uses projection but does not negotiate parked video.
    request("SETUP", dict({{"features", array({str("viewAreas"), str("iAPChannel")})}}));
    CHECK(request("GET") == projection);
    request("RECORD");
    request("SETUP", dict({{"streams", array({})}}));
    request("TEARDOWN", dict({{"streams", array({})}}));
    CHECK(request("GET") == projection);
    request("TEARDOWN", dict({}));
    CHECK(request("GET") == full);
    request("SETUP", dict({}));
    CHECK(request("GET") == projection);
    session.markDisconnected();
    CHECK(request("GET") == full);
}
} // namespace

int main() {
    const Bytes fixture(32, 42);
    Phone phone(fixture);
    core::airplay::EventChannel events(std::make_unique<Listener>(phone), fixture, 800, 600);
    auto video = std::make_shared<Video>();
    video->createProxy = allplay::ParkProxy::create;
    checkProjectionOnly(video);
    allplay::ParkProtocol park(video);
    core::airplay::DeviceInfo device;
    auto infoBytes = core::airplay::buildInfoPlist(device, park.info(device));
    auto profile = parse(infoBytes.data(), infoBytes.size());
    CHECK(uintOf(dictGet(profile, "features")) == 0x200695653aef3ULL);
    CHECK(strOf(dictGet(dictGet(profile, "videoPlaybackInfo"), "featuresEx")) == "865TVmkAAgAB");
    core::UdpPeer peer{};
    peer.valid = true;
    peer.address[0] = 0xfe;
    peer.address[1] = 0x80;
    peer.address[15] = 2;
    peer.scope = 4;
    CHECK(park.begin(decode(array({str("videoPlayback")})), &events, peer));
    CHECK(core::airplay::buildInfoPlist(device, park.info(device)) == infoBytes);
    phone.status(true, "idle");

    auto setup = [&](uint64_t connection) {
        auto request = decode(dict({{"type", u(130)}, {"controlType", u(1)},
            {"clientTypeUUID", str("A6B27562-B43A-4F2D-B75F-82391E250194")},
            {"streamConnectionID", u(connection)}}));
        auto reply = park.setup(request, nullptr, fixture, peer);
        CHECK(reply);
        auto id = uintOf(dictGet(decode(reply), "streamID"));
        CHECK(id > 2);
        return std::to_string(id);
    };
    auto command = [&](const std::string& id, const Ptr& message) {
        auto payload = core::bplist::data(serialize(message));
        CHECK(park.command(id, decode(dict({{"params", dict({{"data", payload}})}}))));
    };
    auto insert = [&](const std::string& id, const std::string& item, const std::string& url) {
        command(id, dict({{"type", str("insertPlayQueueItem")},
            {"item", dict({{"uuid", str(item)}, {"Content-Location", str(url)}})}}));
        auto changed = phone.take(id, "notification", "currentItemChanged");
        CHECK(strOf(dictGet(changed, "reason")) == "ReasonAddToPlayQueue");
        CHECK(uuid(changed, "itemCurrent") == item);
    };

    auto checkScreen = [&](bool borrow) {
        auto body = phone.take("", "changeModes");
        auto r = arrGet(dictGet(dictGet(body, "params"), "resources"), 0);
        CHECK(uintOf(dictGet(r, "resourceID")) == 1 && strOf(dictGet(r, "borrowID")) == "VideoPlayback");
        CHECK(uintOf(dictGet(r, "transferType")) == (borrow ? 3u : 4u));
    };
    auto offer = [&](const std::string& url) {
        return park.command("", decode(dict({{"type", str("setProxyParameters")}, {"params", dict({
            {"proxyUrl", str(url)}, {"proxyPort", u(49200)}, {"proxyPsk", core::bplist::data(fixture)},
            {"proxyPskIdentity", core::bplist::data({1,0,2})}, {"proxyAuthorization", str("test-only")}
        })}})));
    };
    CHECK(offer("https://[fe80::2]"));
    const auto first = setup(1);
    const auto rate = dict({{"type", str("setRate")}, {"rate", real(1.)}});
    insert(first, "movie", "https://example.invalid/movie.mp4");
    CHECK(video->source()->proxy);
    phone.take(first, "playbackState", "loading");
    command(first, rate);
    phone.status(true, "video");
    checkScreen(true);
    command(first, dict({{"type", str("playbackInfo")}, {"kind", str("request")}, {"messageID", u(42)}}));
    auto response = phone.take(first, "playbackInfo");
    CHECK(strOf(dictGet(response, "kind")) == "response" && uintOf(dictGet(response, "messageID")) == 42);
    auto info = dictGet(response, "info");
    CHECK(uuid(info, "item") == "movie" && strOf(dictGet(info, "playbackState")) == "loading");
    auto requested = dictGet(info, "rate");
    CHECK(requested && requested->type == NodeType::Real && requested->r == 1.);
    auto ready = dictGet(info, "readyToPlay");
    CHECK(ready && ready->type == NodeType::Bool && !ready->b);
    video->firstFrame();
    auto playing = phone.take(first, "playbackState", "playing");
    auto params = dictGet(playing, "params");
    CHECK(uuid(playing, "item") == "movie" && boolOf(dictGet(params, "readyToPlay")));
    CHECK(uintOf(dictGet(dictGet(params, "position"), "value")) == 1500);
    command(first, dict({{"type", str("setProperty")}, {"property", str("muted")}, {"value", boolean(true)}}));
    CHECK(video->state().muted);
    command(first, dict({{"type", str("property")}, {"property", str("muted")},
                         {"kind", str("request")}, {"messageID", u(43)}}));
    CHECK(boolOf(dictGet(phone.take(first, "property"), "value")));
    command(first, dict({{"type", str("removePlayQueueItem")}, {"item", dict({{"uuid", str("movie")}})}}));
    CHECK(uuid(phone.take(first, "notification", "itemRemoved"), "item") == "movie");
    auto removed = phone.take(first, "notification", "currentItemChanged");
    CHECK(uuid(removed, "itemBefore") == "movie" && !dictGet(removed, "itemCurrent"));
    CHECK(strOf(dictGet(removed, "reason")) == "ReasonRemoveFromPlayqueue");
    phone.status(true, "idle");
    checkScreen(false);
    CHECK(!video->state().active);

    // The previous stream can outlive its queue. A late stop must not kill
    // the replacement's fetch or the item now controlled by the second stream.
    CHECK(!offer("https://[fe80::3]"));
    command(first, dict({{"type", str("insertPlayQueueItem")},
        {"item", dict({{"HLS-Content-Location", str("https://example.invalid/variant.m3u8")},
                       {"muted", boolean(true)}, {"Start-Position", real(0.01)}})}}));
    CHECK(video->state().active && video->state().muted && !video->source()->proxy);
    CHECK(park.command("", decode(dict({{"type", str("changeVideoPlaybackToAudioOnly")}}))));
    CHECK(!video->state().active);
    const auto second = setup(2);
    CHECK(second != first);
    const std::string url = "fixture://media/playlist.m3u8";
    insert(first, "old", "https://example.invalid/old.mp4");
    insert(second, "app", url);
    CHECK(strOf(dictGet(phone.take(first, "playbackState", "stopped"), "reason")) == "interrupted");
    command(second, rate);
    phone.status(true, "video");
    checkScreen(true);
    command(first, dict({{"type", str("stop")}}));
    command(second, dict({{"type", str("removePlayQueueItem")}, {"uuid", str("old")}}));
    CHECK(video->state().active && video->state().playWhenReady);
    auto source = video->source();
    CHECK(source && source->fetch);
    auto fetch = [&] {
        return std::async(std::launch::async, [source, url] {
            allplay::ParkResource result;
            bool ok = source->fetch(url, result, [] { return false; });
            return std::make_pair(ok, std::move(result.bytes));
        });
    };
    auto transfer = fetch();
    auto request = phone.take(second, "unhandledURL");
    CHECK(uuid(request, "item") == "app" && strOf(dictGet(request, "kind")) == "request");
    auto fields = dictGet(request, "request");
    const auto id = uintOf(dictGet(fields, "FCUP_Response_RequestID"));
    CHECK(id > 0 && strOf(dictGet(fields, "FCUP_Response_URL")) == url);
    auto keyRequest = dictGet(fields, "FCUP_Response_IsContentKeyRequest");
    CHECK(keyRequest && keyRequest->type == NodeType::Bool && !keyRequest->b);
    const Bytes media{'#', 'E', 'X', 'T', 'M', '3', 'U', '\n'};
    auto answer = [&](uint64_t requestId, const Bytes& payload) {
        command(second, dict({{"type", str("unhandledURL")}, {"kind", str("response")},
            {"item", dict({{"uuid", str("app")}})}, {"response", dict({
                {"FCUP_Response_RequestID", u(requestId)}, {"FCUP_Response_URL", str(url)},
                {"FCUP_Response_StatusCode", u(0)}, {"FCUP_Response_Data", core::bplist::data(payload)}})}}));
    };
    answer(id + 1, {0}); // unrelated reply must leave the pending request intact
    answer(id, media);
    CHECK(transfer.wait_for(2s) == std::future_status::ready);
    CHECK(transfer.get() == std::make_pair(true, media));

    auto redirected = std::async(std::launch::async, [source, url] {
        allplay::ParkResource response;
        CHECK(source->fetch(url, response, [] { return false; }));
        CHECK(response.bytes.empty());
        return response.redirect;
    });
    auto redirectRequest = dictGet(phone.take(second, "unhandledURL"), "request");
    command(second, dict({{"type", str("unhandledURL")}, {"kind", str("response")},
        {"response", dict({{"FCUP_Response_RequestID", u(uintOf(dictGet(redirectRequest, "FCUP_Response_RequestID")))},
                          {"FCUP_Response_StatusCode", u(302)},
                          {"FCUP_Response_Headers", dict({{"Location", str("fixture://redirect")}})}})}}));
    CHECK(redirected.get() == "fixture://redirect");
    auto cancelled = fetch();
    auto next = dictGet(phone.take(second, "unhandledURL"), "request");
    CHECK(uintOf(dictGet(next, "FCUP_Response_RequestID")) != id);
    video->permitted = false;
    phone.status(false, "idle");
    checkScreen(false);
    CHECK(cancelled.wait_for(2s) == std::future_status::ready);
    CHECK(cancelled.get() == std::make_pair(false, Bytes{}));
    CHECK(!video->state().active);
}
