#include "park_protocol.h"
#include "park_classic.h"
#include "park_resources.h"
#include "airplay/rtsp.h"

#include "airplay/control_cipher.h"
#include "airplay/event_channel.h"
#include "airplay/info.h"
#include "crypto/hkdf.h"
#include <openssl/evp.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <deque>
#include <mutex>
#include <optional>
#include <thread>

namespace allplay {
namespace {
using namespace core::bplist;
using namespace std::chrono_literals;
using Fields = std::vector<std::pair<std::string, Ptr>>;
using Id = std::optional<uint64_t>;
constexpr char settingsUuid[] = "BB493F61-A6B8-4769-8D74-80C23A9F71C4";
constexpr char playerUuid[] = "A6B27562-B43A-4F2D-B75F-82391E250194";
constexpr char overlayUuid[] = "E3DC3EA6-E6C3-4B30-847C-B7ACFEBEA654";
constexpr int incompatible = -12927;

std::string clientId(const NodePtr& stream)
{
    auto uuid = strOf(dictGet(stream, "clientTypeUUID"));
    for (auto& c : uuid)
        if (c >= 'a' && c <= 'f') c -= 'a' - 'A';
    return uuid;
}

const char* parkClient(const std::string& id)
{
    if (id == playerUuid) return "player";
    if (id == overlayUuid) return "overlay";
    if (id == settingsUuid) return "settings";
    return nullptr;
}

// Keep the type identifier even for new commands, never arbitrary plist text.
const char* commandName(const NodePtr& message)
{
    auto type = dictGet(message, "type");
    if (!type) return "-";
    const auto& name = type->str;
    constexpr char alphabet[] = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-";
    if (type->type != NodeType::Str || name.empty() || name.size() > 64 ||
        name.find_first_of("0123456789_.-") == 0 ||
        name.find_first_not_of(alphabet) != std::string::npos) return "invalid";
    return name.c_str();
}

std::string diagnosticUuid(const NodePtr& stream)
{
    const auto field = dictGet(stream, "clientTypeUUID");
    if (!field) return "-";
    if (field->type != NodeType::Str || field->str.size() != 36) return "invalid";
    auto id = clientId(stream);
    for (size_t n = 0; n < id.size(); ++n) {
        const bool separator = n == 8 || n == 13 || n == 18 || n == 23;
        if (separator ? id[n] != '-' : !((id[n] >= '0' && id[n] <= '9') ||
                                         (id[n] >= 'A' && id[n] <= 'F'))) return "invalid";
    }
    return id;
}

bool samePeer(const core::UdpPeer& a, const core::UdpPeer& b)
{
    return a.valid && b.valid && a.address == b.address && a.scope == b.scope;
}

// The settings DataStream is separate from iAP. Use the same authenticated
// transport, but acknowledge sync packages here, never on the iAP link.
class SettingsChannel {
public:
    const uint16_t port;
    const uint64_t seed;
    const Id connection;
    std::atomic<bool> done{false};

    SettingsChannel(std::unique_ptr<core::ITcpListener> listener, const core::UdpPeer& peer,
                    const std::vector<uint8_t>& shared, uint64_t setupSeed, Id scid)
        : port(listener->port()), seed(setupSeed), connection(scid)
    {
        auto salt = "DataStream-Salt" + std::to_string(seed);
        auto read = core::crypto::hkdfSha512(shared, salt, "DataStream-Output-Encryption-Key");
        auto write = core::crypto::hkdfSha512(shared, salt, "DataStream-Input-Encryption-Key");
        if (read.size() != 32 || write.size() != 32) {
            listener->stop();
            done = true;
            return;
        }
        worker = std::thread([this, listener = std::move(listener), peer,
                              read = std::move(read), write = std::move(write)] {
            using Clock = std::chrono::steady_clock;
            const auto deadline = Clock::now() + 15s;
            while (!stopping && Clock::now() < deadline) {
                auto socket = listener->accept(80);
                if (!socket || !samePeer(peer, socket->peerAddress())) continue;
                listener->stop();
                core::airplay::ControlCipher cipher(read.data(), write.data());
                std::fputs("[ParkVideo] settings=connected\n", stderr);
                {
                    std::lock_guard<std::mutex> lock(socketMutex);
                    if (stopping) break;
                    active = socket.get();
                }
                receive(*socket, cipher);
                {
                    std::lock_guard<std::mutex> lock(socketMutex);
                    active = nullptr;
                }
                socket->close();
                break;
            }
            listener->stop();
            done = true;
            std::fputs("[ParkVideo] settings=closed\n", stderr);
        });
    }

    ~SettingsChannel() {
        stopping = true;
        {
            // Wake a blocked sync reply without racing close() or reusing
            // its descriptor. The worker remains the sole socket owner.
            std::lock_guard<std::mutex> lock(socketMutex);
            if (active) active->interruptIo();
        }
        if (worker.joinable()) worker.join();
    }

    Ptr response() const {
        Fields reply{{"type", u(130)}, {"streamID", u(2)}, {"dataPort", u(port)}};
        if (connection) reply.emplace_back("streamConnectionID", u(*connection));
        return dict(std::move(reply));
    }

private:
    void receive(core::ITcpStream& socket, core::airplay::ControlCipher& cipher)
    {
        std::array<uint8_t, 16384> buffer;
        std::vector<uint8_t> packets, frame;
        bool seenSync = false;
        while (!stopping) {
            int n = socket.read(buffer.data(), buffer.size(), 80);
            if (n < 0) return;
            if (!n) continue;
            cipher.feed(buffer.data(), size_t(n));
            while (!stopping && cipher.next(&frame)) {
                packets.insert(packets.end(), frame.begin(), frame.end());
                size_t offset = 0;
                while (!stopping && packets.size() - offset >= 4) {
                    const auto* p = packets.data() + offset;
                    const uint32_t size = uint32_t(p[0]) << 24 | uint32_t(p[1]) << 16 |
                                          uint32_t(p[2]) << 8 | p[3];
                    if (size < 32 || size > 8 * 1024 * 1024) return;
                    if (packets.size() - offset < size) break;
                    if (!std::memcmp(p + 4, "sync", 4) &&
                        std::all_of(p + 8, p + 16, [](uint8_t b) { return b == 0; })) {
                        std::array<uint8_t, 32> ack{};
                        ack[3] = 32;
                        std::memcpy(ack.data() + 4, "rply", 4);
                        std::memcpy(ack.data() + 20, p + 20, 8);
                        const auto wire = cipher.encrypt(ack.data(), ack.size());
                        if (wire.empty() || !socket.writeAll(wire.data(), wire.size())) return;
                        if (!seenSync) std::fputs("[ParkVideo] settings=sync_replied\n", stderr);
                        seenSync = true;
                    }
                    offset += size;
                }
                if (offset) packets.erase(packets.begin(), packets.begin() + offset);
            }
            if (cipher.failed()) return;
        }
    }

    std::atomic<bool> stopping{false};
    std::mutex socketMutex;
    core::ITcpStream* active = nullptr;
    std::thread worker;
};

Ptr identifier(const NodePtr& node)
{
    if (!node) return {};
    if (node->type == NodeType::Str && node->str.size() <= 256) return str(node->str);
    if (node->type == NodeType::Data && node->data.size() <= 256) return core::bplist::data(node->data);
    if (node->type == NodeType::Uint) return u(node->u);
    if (node->type == NodeType::Int) return i(node->i);
    return {};
}

double number(const NodePtr& n, double fallback = 0)
{
    if (!n) return fallback;
    if (n->type == NodeType::Real && std::isfinite(n->r)) return n->r;
    if (n->type == NodeType::Uint) return double(n->u);
    if (n->type == NodeType::Int) return double(n->i);
    return fallback;
}

double seconds(const NodePtr& time)
{
    double scale = number(dictGet(time, "timescale"));
    double value = number(dictGet(time, "value"), -1);
    return scale > 0 && value >= 0 ? value / scale : -1;
}

bool validTime(double value)
{
    return value >= 0 && value <= 2147483.647;
}

Ptr cmTime(double seconds)
{
    auto ms = validTime(seconds) ? uint64_t(std::llround(seconds * 1000)) : 0;
    return dict({{"value", u(ms)}, {"timescale", u(1000)}, {"flags", u(1)}, {"epoch", u(0)}});
}

Ptr ranges(double duration)
{
    return array({dict({{"start", cmTime(0)}, {"duration", cmTime(duration)}})});
}

Ptr itemInfo(const Ptr& uuid)
{
    return uuid ? dict({{"uuid", uuid}}) : dict({});
}

const char* playbackName(const ParkState& s) {
    if (s.playing) return "playing";
    return s.active && (!s.prepared || s.playWhenReady) ? "loading" : "paused";
}

Ptr playbackInfo(const ParkState& s, const Ptr& uuid, bool includeItem = true)
{
    Fields info{{"rate", real(s.playWhenReady || s.playing ? 1. : 0.)},
        {"readyToPlay", boolean(s.prepared)}, {"playbackLikelyToKeepUp", boolean(s.prepared)},
        {"droppedVideoFrames", u(s.dropped)}, {"totalVideoFrames", u(s.shown + s.dropped)}, {"decodedFrameCount", u(s.decoded)},
        {"playbackState", str(playbackName(s))},
        {"interstitialInfo", dict({})}};
    if (includeItem) info.emplace_back("item", itemInfo(uuid));
    if (s.prepared) {
        info.emplace_back("position", cmTime(s.position));
        info.emplace_back("duration", s.duration > 0 ? cmTime(s.duration) :
            dict({{"value", u(0)}, {"timescale", u(0)}, {"flags", u(17)}, {"epoch", u(0)}}));
        info.emplace_back("seekableTimeRanges", ranges(s.duration));
        info.emplace_back("loadedTimeRanges", ranges(s.buffered));
    }
    return dict(std::move(info));
}
} // namespace

using namespace core::bplist;

ParkProtocol::ParkProtocol(std::shared_ptr<ParkVideo> video) : video_(std::move(video)) {}

uint64_t ParkProtocol::additionalFeatures(const ParkVideo* video)
{
    // Video, HLS and AirPlay Video V2. Advertise phone-proxied media only on
    // receivers that have a tunnel transport. Permission remains independent.
    if (!video) return 0;
    return 1ULL | (1ULL << 4) | (1ULL << 49) | (video->createProxy ? 1ULL << 35 : 0);
}

core::airplay::VideoPlaybackOffer ParkProtocol::info(const core::airplay::DeviceInfo& device) const
{
    if (!video_) return {};
    const auto extra = additionalFeatures(video_.get());
    uint8_t bits[9]{};
    const uint64_t features = device.features | extra;
    for (unsigned n = 0; n < 8; ++n) bits[n] = uint8_t(features >> (n * 8));
    bits[8] = 1;
    unsigned char encoded[13]{};
    if (EVP_EncodeBlock(encoded, bits, sizeof bits) != 12) return {};
    const bool allowed = video_->allowed();
    Fields capabilities;
    std::string flags;
    constexpr std::pair<const char*, bool> advertised[] = {
        {"supportsOfflineHLS", false}, {"supportsAirPlayVideoWithSharePlay", false},
        {"supportsInterstitials", false}, {"supportsIntegratedTimeline", false},
        {"supportsAVMetrics", false}, {"supportsUIForAudioOnlyContent", false},
        {"supportsFPSSecureStop", false}
    };
    for (const auto& [key, enabled] : advertised) {
        capabilities.emplace_back(key, boolean(enabled));
        if (!flags.empty()) flags += ',';
        flags += key;
        flags += enabled ? "=1" : "=0";
    }
    const bool split = device.hasSplitViewArea();
    std::fprintf(stderr, "[ParkVideo] info=offered allowed=%d screen=%dx%d maxFPS=%d split=%dx%d "
                 "features=0x%llx featuresEx=%s videoPlaybackInfo.playbackCapabilities={%s} "
                 "root_caps=mirrored initialViewArea=0 width=%d height=%d\n",
                 int(allowed), device.width, device.height, device.fps,
                 split ? device.splitWidth : 0, split ? device.splitHeight : 0,
                 static_cast<unsigned long long>(features), encoded, flags.c_str(), device.width, device.height);
    // Some senders read /info.playbackCapabilities independently of the
    // CarPlay dictionary. Share the same flags, never a second permission.
    const auto caps = dict(std::move(capabilities));
    return {dict({{"videoPlaybackAllowed", boolean(allowed)},
        {"featuresEx", str(reinterpret_cast<const char*>(encoded))},
        {"playbackCapabilities", caps}}), caps, extra};
}

struct ParkProtocol::Session {
    ParkVideo& video;
    core::airplay::EventChannel& events;
    core::UdpPeer peer;
    // Stream registration is serialized by the RTSP thread. No settings
    // packet can create a media item or change the vehicle's permission.
    struct Remote { uint64_t id; std::string uuid; Id connection; };
    std::deque<Remote> remotes;
    uint64_t nextId = 3;
    std::unique_ptr<SettingsChannel> settings;

    std::mutex mutex;
    std::condition_variable wake;
    bool closing = false;
    uint64_t generation = 0, owner = 0;
    Ptr item;
    ParkClassic classic{video};
    std::shared_ptr<const ParkProxy> proxy;
    std::shared_ptr<ParkResourceChannel> loader;
    std::string reported;
    uint64_t deferred = 0;
    int queuedAllowed = -1;
    bool queuedVideo = false, borrowed = false;
    bool retryAvailable = false;
    bool requestedPlay = false;
    std::thread observer;

    Session(ParkVideo& player, core::airplay::EventChannel& channel, const core::UdpPeer& source)
        : video(player), events(channel), peer(source), observer([this] {
            std::unique_lock<std::mutex> lock(mutex);
            while (!closing) {
                update();
                wake.wait_for(lock, std::chrono::milliseconds(80), [this] { return closing; });
            }
        }) {}

    ~Session() {
        {
            std::lock_guard<std::mutex> lock(mutex);
            closing = true;
            stop();
        }
        wake.notify_one();
        observer.join();
    }

    void stop() {
        classic.reset();
        if (loader) loader->close();
        loader.reset();
        if (owner) video.stop();
        item.reset();
        owner = 0;
        reported.clear();
        deferred = 0;
        requestedPlay = false;
    }

    static Ptr envelope(Fields fields) {
        return dict({{"params", dict({{"data", core::bplist::data(serialize(dict(std::move(fields))))}})}});
    }

    bool reply(uint64_t id, Fields fields) {
        return events.sendVideoReply(envelope(std::move(fields)), generation, id);
    }

    void error(uint64_t id, const Ptr& uuid, int code) {
        Fields msg{{"type", str("error")}, {"error", dict({{"domain", str("")}, {"code", i(code)}})}};
        if (uuid) msg.emplace_back("uuid", uuid);
        bool queued = reply(id, std::move(msg));
        std::fprintf(stderr, "[ParkVideo] error=%d queued=%d\n", code, int(queued));
    }

    void notifySelection(uint64_t id, const Ptr& current, const Ptr& before, bool removed) {
        if (removed && before)
            reply(id, {{"type", str("notification")}, {"name", str("itemRemoved")},
                       {"item", itemInfo(before)}});
        if (!current && !before) return;
        Fields fields{{"type", str("notification")}, {"name", str("currentItemChanged")},
            {"reason", str(removed ? "ReasonRemoveFromPlayqueue" : "ReasonAddToPlayQueue")}};
        if (current) fields.emplace_back("itemCurrent", itemInfo(current));
        if (before) fields.emplace_back("itemBefore", itemInfo(before));
        reply(id, std::move(fields));
    }

    void report(const ParkState& state) {
        const auto name = playbackName(state);
        if (reported == name) return;
        Fields event{{"type", str("playbackState")}, {"name", str(name)}};
        if (state.playing) {
            event.emplace_back("item", itemInfo(item));
            event.emplace_back("params", playbackInfo(state, {}, false));
        }
        if (reply(owner, std::move(event))) reported = name;
    }

    // Permission always comes from the vehicle. The status field describes
    // the surface in use; receiving a command never grants permission.
    void publish(bool allowed, bool active) {
        active = active && allowed;
        if (queuedAllowed != int(allowed) || queuedVideo != active) {
            retryAvailable = false;
            if (events.sendVideoAllowed(allowed, generation, active)) {
                queuedAllowed = int(allowed);
                queuedVideo = active;
                retryAvailable = true;
            }
        } else if (owner || classic.active()) {
            retryAvailable = false;
        } else if (retryAvailable && events.videoAllowedReply(generation, allowed) < 0) {
            retryAvailable = false;
            if (video.allowed() == allowed) {
                const bool queued = events.sendVideoAllowed(allowed, generation, active);
                std::fprintf(stderr, "[ParkVideo] permission_sync=retry allowed=%d generation=%llu queued=%d\n",
                             int(allowed), static_cast<unsigned long long>(generation), int(queued));
            }
        }
        if (active != borrowed && queuedVideo == active && generation) {
            Fields resource{{"resourceID", u(1)}, {"borrowID", str("VideoPlayback")},
                            {"transferType", u(active ? 3 : 4)}};
            if (active) {
                resource.emplace_back("transferPriority", u(500));
                resource.emplace_back("unborrowConstraint", u(500));
            }
            auto resources = array({dict(std::move(resource))});
            if (events.sendCommand(dict({{"type", str("changeModes")},
                    {"params", dict({{"resources", resources}})}}), generation))
                borrowed = active;
        }
    }

    // Called under mutex by the observer and before each control command.
    bool update() {
        auto current = events.controlsGeneration();
        if (generation != current) {
            stop();
            if (generation) proxy.reset();
            generation = current;
            borrowed = queuedVideo = false;
            queuedAllowed = -1;
            retryAvailable = false;
        }
        if (!generation) return false;
        const bool allowed = video.allowed();
        if (!allowed) stop();
        else classic.tick();
        bool active = classic.active();
        if (owner) {
            auto state = video.state();
            if (state.error || !state.active) {
                if (state.error) error(owner, item, state.error);
                else report(state);
                stop();
            } else {
                requestedPlay = state.playWhenReady || state.playing;
                report(state);
                active = state.visible || requestedPlay;
            }
        }
        publish(allowed, active);
        return allowed;
    }

    bool configureProxy(const NodePtr& params) {
        std::lock_guard<std::mutex> lock(mutex);
        auto field = [&](const char* key) { return dictGet(params, key); };
        const auto on = field("enabled");
        if (on && on->type == NodeType::Bool && !on->b) {
            if (proxy) stop();
            proxy.reset();
            return true;
        }
        if (!video.createProxy) return false;
        // A replacement, including a malformed one, retires the old offer.
        // A currently playing item already owns its immutable transport.
        proxy.reset();
        const auto port = uintOf(field("proxyPort"));
        auto psk = field("proxyPsk"), identity = field("proxyPskIdentity");
        if (!psk) psk = field("proxyPSK");
        if (!identity) identity = field("proxyPSKIdentity");
        if (port == 0 || port > 65535 || !psk || !identity ||
            psk->type != NodeType::Data || identity->type != NodeType::Data) return false;
        auto next = video.createProxy(peer, strOf(field("proxyUrl")), uint16_t(port),
            psk->data, identity->data, strOf(field("proxyAuthorization")));
        if (!next) return false;
        proxy = std::move(next);
        return true;
    }

    const char* insert(uint64_t id, const NodePtr& queued, bool allowed) {
        auto uuid = identifier(dictGet(queued, "uuid"));
        std::string url;
        const char* location = "none";
        for (auto field : {"Content-Location", "HLS-Content-Location", "Offline-HLS-Content-Location"}) {
            url = strOf(dictGet(queued, field));
            if (!url.empty()) { location = field; break; }
        }
        const auto startValue = dictGet(queued, "Start-Position");
        const auto start = number(dictGet(queued, "Start-Position-Seconds"), number(startValue, seconds(startValue)));
        const auto app = strOf(dictGet(queued, "clientBundleID"));
        const char* source = app.empty() ? "unknown" :
            app == "tv.danmaku.bilianime" || app == "tv.danmaku.bili" || app == "tv.danmaku.bilibilihd"
            ? "bili" : app == "com.apple.mobilesafari" ? "safari" : "other";
        const bool custom = parkAppUrl(url);
        const bool audio = boolOf(dictGet(queued, "audioOnly"));
        std::fprintf(stderr, "[ParkVideo] queue_source=%s location=%s app_url=%d audio_only=%d proxy=%d start_ms=%.0f\n",
                     source, location, int(custom), int(audio), int(bool(proxy)), validTime(start) ? start * 1000 : 0.);
        const char* reason = nullptr;
        if (!allowed) reason = "not_allowed";
        else if (audio) reason = "audio_only";
        else if (url.empty()) reason = "missing_location";
        else if (url.size() > 8192 || url.find_first_of("\r\n\0", 0, 3) != std::string::npos)
            reason = "invalid_location";
        else if (url.compare(0, 7, "http://") && url.compare(0, 8, "https://") && !(custom && uuid))
            reason = "unsupported_scheme";
        if (reason) {
            std::fprintf(stderr, "[ParkVideo] item=rejected allowed=%d\n", int(allowed));
            error(id, uuid, incompatible);
            return reason;
        }

        const auto before = id == owner ? item : Ptr{};
        const bool playing = (owner == id && requestedPlay) || deferred == id;
        if (owner && owner != id)
            reply(owner, {{"type", str("playbackState")}, {"name", str("stopped")}, {"reason", str("interrupted")}});
        stop();
        auto resources = std::make_shared<ParkResources>();
        resources->proxy = proxy;
        if (uuid) {
            // close() synchronizes with this short, nonblocking send before
            // the event channel can be destroyed. The worker never owns Session.
            auto send = [channel = &events, gen = generation, id, uuid](uint64_t request, const std::string& uri) {
                Fields fields{{"type", str("unhandledURL")}, {"kind", str("request")}, {"item", itemInfo(uuid)},
                    {"request", dict({{"FCUP_Response_URL", str(uri)}, {"FCUP_Response_IsContentKeyRequest", boolean(false)},
                                      {"FCUP_Response_RequestID", u(request)}})}};
                return channel->sendVideoReply(envelope(std::move(fields)), gen, id);
            };
            loader = std::make_shared<ParkResourceChannel>(std::move(send));
            resources = loader->resources(proxy);
        }
        if (!video.loadWithResources(url, validTime(start) ? start : 0., std::move(resources))) {
            stop();
            error(id, uuid, incompatible);
            return "load_failed";
        }
        owner = id;
        item = std::move(uuid);
        if (!video.allowed()) { stop(); return "permission_revoked"; }
        video.mute(boolOf(dictGet(queued, "muted")));
        requestedPlay = playing;
        if (playing) video.play(true);
        notifySelection(owner, item, before, false);
        ParkState loading;
        loading.active = true;
        report(loading);
        std::fprintf(stderr, "[ParkVideo] item=accepted autoplay=%d\n", int(playing));
        return nullptr;
    }

    const char* control(uint64_t id, bool overlay, const NodePtr& message) {
        const auto type = strOf(dictGet(message, "type"));
        const bool request = strOf(dictGet(message, "kind")) == "request";
        std::lock_guard<std::mutex> lock(mutex);
        const bool allowed = update();
        if (!generation) return "no_event_channel";
        if (type == "insertPlayQueueItem") return insert(id, dictGet(message, "item"), allowed);
        if (type == "unhandledURL") {
            return allowed && id == owner && loader && loader->answer(dictGet(message, "response"))
                ? nullptr : "stale_resource";
        }
        if (owner && id != owner && !overlay) return "stale_stream";
        auto target = dictGet(dictGet(message, "item"), "uuid");
        if (!target) target = dictGet(message, "uuid");
        if (target && item) {
            auto identifierValue = identifier(target);
            if (!identifierValue || serialize(identifierValue) != serialize(item)) return "stale_item";
        }
        if (type == "setRate") {
            if (!allowed) return "not_allowed";
            const bool playing = number(dictGet(message, "rate")) > 0;
            if (!owner) deferred = playing ? id : 0;
            else {
                requestedPlay = playing;
                video.play(playing);
                publish(video.allowed(), playing || video.state().visible);
            }
            std::fprintf(stderr, "[ParkVideo] play=%d loaded=%d\n", int(playing), int(owner != 0));
        } else if (type == "stop" || type == "removePlayQueueItem") {
            if (!owner) {
                if (deferred == id) deferred = 0;
                return "no_item";
            }
            if (type == "removePlayQueueItem") notifySelection(owner, {}, item, true);
            else reply(owner, {{"type", str("playbackState")}, {"name", str("stopped")}});
            stop();
            publish(video.allowed(), false);
        } else if (type == "seek" || type == "property" || type == "setProperty" || type == "playbackInfo") {
            if (!owner) return "no_item";
            Fields response{{"type", str(type)}, {"kind", str("response")}};
            if (auto mid = identifier(dictGet(message, "messageID"))) response.emplace_back("messageID", mid);
            auto state = video.state();
            const char* skipped = nullptr;
            if (type == "seek") {
                auto time = dictGet(message, "time");
                auto offset = number(time, seconds(time));
                if (!allowed) skipped = "not_allowed";
                else if (!validTime(offset)) skipped = "invalid_time";
                else video.seek(offset);
            } else if (type == "playbackInfo") response.emplace_back("info", playbackInfo(state, item));
            else {
                auto key = strOf(dictGet(message, "property"));
                if (key.empty()) key = strOf(dictGet(message, "key"));
                if (key.size() <= 256) response.emplace_back("key", str(key));
                if (type == "setProperty") {
                    const auto value = dictGet(message, "value");
                    if (key != "muted") skipped = "unknown_property";
                    else if (!value || value->type != NodeType::Bool) skipped = "invalid_property";
                    else { video.mute(value->b); response.emplace_back("value", boolean(value->b)); }
                } else if (key == "hasEnabledAudio") response.emplace_back("value", boolean(true));
                else if (key == "muted") response.emplace_back("value", boolean(state.muted));
                else if (key == "seekableTimeRanges" && state.prepared)
                    response.emplace_back("value", ranges(state.duration));
                else if (key == "loadedTimeRanges" && state.prepared)
                    response.emplace_back("value", ranges(state.buffered));
                else skipped = key == "seekableTimeRanges" || key == "loadedTimeRanges"
                    ? "not_prepared" : "unknown_property";
            }
            if (request && !reply(id, std::move(response))) std::fputs("[ParkVideo] reply=unavailable\n", stderr);
            return skipped;
        } else return type.empty() ? "missing_type" : "unknown_command";
        return nullptr;
    }
};

ParkProtocol::~ParkProtocol() = default;
void ParkProtocol::close() { session_.reset(); }

bool ParkProtocol::begin(const NodePtr& features, core::airplay::EventChannel* events,
                         const core::UdpPeer& peer)
{
    if (!video_ || !peer.valid || !events || !events->port()) return false;
    bool offered = features && features->type == NodeType::Array &&
        std::any_of(features->array.begin(), features->array.end(),
                    [](const auto& f) { return strOf(f) == "videoPlayback"; });
    std::fprintf(stderr, "[ParkVideo] setup=feature negotiated=%d\n", int(offered));
    if (offered) session_ = std::make_unique<Session>(*video_, *events, peer);
    return offered;
}

void ParkProtocol::logSetup(const NodePtr& stream) const
{
    if (!video_) return;
    // Called before dispatch, including type 130 streams with unfamiliar UUIDs.
    const auto id = diagnosticUuid(stream);
    const auto control = dictGet(stream, "controlType");
    const auto type = uintOf(dictGet(stream, "type"));
    const auto client = parkClient(id);
    if (session_ && (type == 102 || (type == 130 && id == playerUuid))) {
        const auto generation = session_->events.controlsGeneration();
        const bool allowed = video_->allowed();
        const int reply = session_->events.videoAllowedReply(generation, allowed);
        std::fprintf(stderr, "[ParkVideo] route=%s local_allowed=%d generation=%llu permission_reply=%s\n",
                     type == 102 ? "audio" : "player", int(allowed), static_cast<unsigned long long>(generation),
                     reply > 0 ? "confirmed" : reply < 0 ? "failed_or_timeout" : "unconfirmed");
    }
    std::fprintf(stderr, "[ParkVideo] setup=stream stream_type=%llu clientTypeUUID=%s "
                 "control_type=%s negotiated=%d park_client=%s\n",
                 (unsigned long long)type, id.c_str(), control ? std::to_string(uintOf(control)).c_str() : "-",
                 int(bool(session_)), type != 130 ? "-" : client ? client : "other");
    if (type == 130 && !session_ && client)
        std::fputs("[ParkVideo] setup=ignored reason=no_session\n", stderr);
}

bool ParkProtocol::handles(const NodePtr& stream) const
{
    return session_ && parkClient(clientId(stream));
}

Ptr ParkProtocol::setup(const NodePtr& stream, const core::PlatformServices* services,
                        const std::vector<uint8_t>& shared, const core::UdpPeer& peer)
{
    auto skip = [](const char* reason) -> Ptr {
        std::fprintf(stderr, "[ParkVideo] setup=ignored reason=%s\n", reason);
        return {};
    };
    if (!session_ || !video_) return skip("no_session");
    if (!samePeer(peer, session_->peer)) return skip("peer_mismatch");
    if (shared.empty()) return skip("no_transport");
    auto& s = *session_;
    auto uuid = clientId(stream);
    Id scid;
    if (auto id = dictGet(stream, "streamConnectionID")) {
        if (id->type != NodeType::Uint) return skip("invalid_connection");
        scid = uintOf(id);
    }
    if (uuid == playerUuid || uuid == overlayUuid) {
        if (uintOf(dictGet(stream, "controlType")) != 1) return skip("unsupported_control");
        if (scid) {
            for (auto& remote : s.remotes)
                if (remote.uuid == uuid && remote.connection == scid) {
                    std::fprintf(stderr, "[ParkVideo] setup=reuse id=%llu\n", (unsigned long long)remote.id);
                    return dict({{"type", u(130)}, {"streamID", u(remote.id)}});
                }
        }
        auto id = s.nextId++;
        if (s.remotes.size() >= 32) {
            std::lock_guard<std::mutex> lock(s.mutex);
            auto old = s.remotes.begin();
            if (old->id == s.owner) ++old;
            s.remotes.erase(old);
        }
        s.remotes.push_back({id, uuid, scid});
        std::fprintf(stderr, "[ParkVideo] setup=%s id=%llu\n",
                     uuid == playerUuid ? "player" : "overlay", (unsigned long long)id);
        return dict({{"type", u(130)}, {"streamID", u(id)}});
    }
    auto seed = dictGet(stream, "seed");
    if (uuid != settingsUuid) return skip("unknown_client");
    if (!seed || seed->type != NodeType::Uint) return skip("invalid_seed");
    if (s.settings && s.settings->seed == uintOf(seed)) {
        if (s.settings->done || s.settings->connection != scid) return skip("stale_settings");
        return s.settings->response();
    }
    if (!services || !services->makeTcpListener) return skip("no_listener");
    auto listener = services->makeTcpListener();
    std::string error;
    if (!listener || !listener->start("", 0, &error) || !listener->port()) return skip("listen_failed");
    s.settings = std::make_unique<SettingsChannel>(std::move(listener), peer, shared, uintOf(seed), scid);
    if (s.settings->done) return skip("settings_closed");
    std::fputs("[ParkVideo] settings=listening\n", stderr);
    return s.settings->response();
}

bool ParkProtocol::teardown(const NodePtr& stream)
{
    if (!session_) return false;
    auto& s = *session_;
    auto sid = dictGet(stream, "streamID"), scid = dictGet(stream, "streamConnectionID");
    auto seed = dictGet(stream, "seed");
    const auto uuid = clientId(stream);
    if ((sid && uintOf(sid) <= 1) || (dictGet(stream, "clientTypeUUID") && !handles(stream))) return false;
    bool identified = sid || !uuid.empty();
    bool all = !identified && !scid && !seed;
    bool found = false;
    {
        std::lock_guard<std::mutex> lock(s.mutex);
        for (auto it = s.remotes.begin(); it != s.remotes.end();) {
            if (seed || (sid && uintOf(sid) != it->id) || (!uuid.empty() && uuid != it->uuid) ||
                (scid && it->connection != uintOf(scid))) {
                ++it;
                continue;
            }
            if (it->id == s.owner) s.stop();
            if (it->id == s.deferred) s.deferred = 0;
            it = s.remotes.erase(it);
            found = true;
        }
        if (s.remotes.empty()) s.requestedPlay = false;
    }
    if (s.settings && (!sid || uintOf(sid) == 2) && (uuid.empty() || uuid == settingsUuid) &&
        (!seed || uintOf(seed) == s.settings->seed) && (!scid || s.settings->connection == uintOf(scid))) {
        s.settings.reset();
        found = true;
    }
    if (found) std::fputs("[ParkVideo] teardown=data_stream\n", stderr);
    // A wildcard is for every type-130 stream, including the original iAP
    // stream. A targeted video teardown must never reach that stream.
    return !all && (identified || found);
}

bool ParkProtocol::classic(const core::airplay::RtspRequest& req, bool active,
                           core::airplay::RtspResponse& response) {
    if (!video_ || !ParkClassic::handles(req)) return false;
    response = {403, "Forbidden", {}, {}};
    if (!active || !session_ || !req.encrypted || !samePeer(req.verifiedPeer, session_->peer)) return true;
    auto& s = *session_;
    std::lock_guard<std::mutex> lock(s.mutex);
    if (!s.update()) return true;
    if (s.owner) response = {409, "Conflict", {}, {}};
    else response = s.classic.handle(req, s.proxy);
    std::fprintf(stderr, "[ParkVideo] route=classic status=%d active=%d\n", response.status, int(s.classic.active()));
    return true;
}

bool ParkProtocol::command(const std::string& streamId, const NodePtr& root)
{
    if (!video_) return false;
    const auto type = strOf(dictGet(root, "type"));
    const bool validId = streamId.size() <= 20 && streamId.find_first_not_of("0123456789") == std::string::npos;
    const auto params = dictGet(root, "params");
    const auto bytes = dictGet(params, "data");
    const size_t size = bytes && bytes->type == NodeType::Data ? bytes->data.size() : 0;

    const auto now = std::chrono::steady_clock::now();
    if (now - logWindow_ >= 1s) {
        logWindow_ = now;
        loggedCommands_ = loggedVideoParameters_ = loggedProxyParameters_ = 0;
    }
    // These envelopes can arrive before the player or without a stream ID.
    // Keep each one's diagnostic budget independent of busy media controls.
    const char* stream = streamId.empty() ? "-" : validId ? streamId.c_str() : "invalid";
    const bool videoParams = type == "setVideoPlaybackParameters";
    const bool proxyParams = type == "setProxyParameters";
    if (videoParams) logParameters(root, stream, loggedVideoParameters_);
    if (proxyParams) logParameters(root, stream, loggedProxyParameters_);

    // Never throttle the command itself. Bound bursts of polling or malformed
    // messages independently of the media log size limit.
    auto finish = [&](bool consumed, const char* reason, const NodePtr& inner = {}) {
        if (loggedCommands_ < 32) {
            const bool pass = !consumed && (type == "iAPSendMessage" || type == "forceKeyFrame");
            // A stream we don't own can still carry a plist. Mark that case
            // without parsing or forwarding the payload as a player command.
            const bool unparsed = !consumed && !pass && size >= 8 &&
                                  !std::memcmp(bytes->data.data(), "bplist00", 8);
            std::fprintf(stderr, "[ParkVideo] command=%s stream_id=%s inner=%s bytes=%zu result=%s reason=%s\n",
                         commandName(root), stream,
                         unparsed ? "unparsed_plist" : commandName(inner), size,
                         pass ? "pass" : reason ? "ignored" : "handled",
                         pass ? "non_video" : reason ? reason : "-");
        } else if (loggedCommands_ == 32) {
            std::fputs("[ParkVideo] command_log=limited max_per_second=32\n", stderr);
        }
        ++loggedCommands_;
        return consumed;
    };
    if (!session_) return finish(false, "no_session");
    auto& s = *session_;
    if (proxyParams && streamId.empty() && s.configureProxy(params)) return finish(true, nullptr);
    if (type == "changeVideoPlaybackToAudioOnly") {
        std::lock_guard<std::mutex> lock(s.mutex);
        if (streamId.empty() || (s.owner && streamId == std::to_string(s.owner))) {
            s.stop();
            s.update();
            return finish(true, nullptr);
        }
        return finish(false, "stale_stream");
    }
    if (type == "requestUI" && strOf(dictGet(params, "url")) == "videoplayback:") {
        // The host shows the surface for the loaded item. A UI request by
        // itself never loads, starts or resumes media.
        std::lock_guard<std::mutex> lock(s.mutex);
        bool allowed = s.update();
        if (allowed && s.owner) {
            s.video.show();
            s.publish(s.video.allowed(), true);
        }
        std::fprintf(stderr, "[ParkVideo] request_ui=video allowed=%d loaded=%d\n", int(allowed), int(s.owner != 0));
        return finish(true, !allowed ? "not_allowed" : !s.owner ? "no_item" : nullptr);
    }
    if (streamId.empty()) {
        if (!root || root->type != NodeType::Dict) return finish(false, "invalid_envelope");
        if (videoParams || proxyParams) return finish(false, "unhandled_parameters");
        return finish(false, type == "requestUI" ? "other_ui" : "missing_stream");
    }
    if (!validId) return finish(false, "invalid_stream");
    auto remote = std::find_if(s.remotes.begin(), s.remotes.end(),
        [&](const auto& r) { return streamId == std::to_string(r.id); });
    if (remote == s.remotes.end()) return finish(false, "unknown_stream");
    if (!root || root->type != NodeType::Dict) return finish(true, "invalid_envelope");
    if (!bytes) return finish(true, "missing_data");
    if (!size) return finish(true, "invalid_data");
    if (size > 8 * 1024 * 1024) return finish(true, "oversized_data");
    const auto inner = parse(bytes->data.data(), size);
    if (!inner || inner->type != NodeType::Dict) return finish(true, "invalid_plist");
    if (size > 1024 * 1024 && strOf(dictGet(inner, "type")) != "unhandledURL")
        return finish(true, "oversized_data");
    return finish(true, s.control(remote->id, remote->uuid == overlayUuid, inner), inner);
}

} // namespace allplay
