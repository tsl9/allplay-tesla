#include "airplay/session.h"
#include "iap_projection.h"

#include "bplist/bplist.h"
#include "common/log.h"
#include "crypto/aes_ctr.h"
#include "crypto/chacha20poly1305.h"
#include "crypto/ed25519.h"
#include "crypto/hkdf.h"
#include "crypto/tlv8.h"
#include "crypto/x25519.h"

#include <algorithm>
#include <cctype>
#include <chrono>
#include <cstring>
#include <ctime>
#include <thread>

namespace core::airplay {

namespace {

// TLV types (per the AirPlay pair-setup/pair-verify protocol)
enum : uint8_t {
    T_METHOD = 0x00, T_IDENTIFIER = 0x01, T_SALT = 0x02, T_PUBLIC_KEY = 0x03,
    T_PROOF = 0x04, T_ENCRYPTED_DATA = 0x05, T_STATE = 0x06, T_ERROR = 0x07,
    T_SIGNATURE = 0x0a,
};
constexpr uint8_t kErrAuth = 2;

std::string lower(std::string s)
{
    std::transform(s.begin(), s.end(), s.begin(),
                   [](unsigned char c) { return std::tolower(c); });
    return s;
}

bool pathIs(const std::string& path, const char* suffix)
{
    const std::string p = lower(path);
    const std::string s = lower(suffix);
    return p.size() >= s.size() && p.compare(p.size() - s.size(), s.size(), s) == 0;
}

std::vector<uint8_t> bytesOf(const std::string& s)
{
    return std::vector<uint8_t>(s.begin(), s.end());
}

uint64_t ntpTime(std::chrono::system_clock::time_point time)
{
    using namespace std::chrono;
    const auto ns = duration_cast<nanoseconds>(time.time_since_epoch()).count();
    const uint64_t sec = ns / 1000000000 + 2208988800ULL;
    const uint64_t frac = (uint64_t(ns % 1000000000) << 32) / 1000000000;
    return (sec << 32) | frac;
}

// Audio format bits -> codec/sample rate/channels (per the protocol's audio format bit definitions)
struct AudioFmt { AudioCodec codec = AudioCodec::LPCM; int rate = 44100; int channels = 2; };

AudioFmt parseAudioFormat(uint64_t bits)
{
    constexpr uint64_t kOpus = 0x10000000ULL | 0x20000000ULL | 0x40000000ULL;
    constexpr uint64_t kAac48 = 0x800000ULL;
    constexpr uint64_t kAac44 = 0x400000ULL;

    if (bits & kOpus)  return {AudioCodec::OPUS,   48000, 1};
    if (bits & kAac48) return {AudioCodec::AAC_LC, 48000, 2};
    if (bits & kAac44) return {AudioCodec::AAC_LC, 44100, 2};

    // LPCM: mapping in the low 16 bits (8k/16k/24k/32k/44.1k/48k x mono/stereo)
    const struct { uint64_t bit; int rate; int ch; } pcm[] = {
        {0x8000, 48000, 2}, {0x4000, 48000, 1}, {0x800, 44100, 2}, {0x400, 44100, 1},
        {0x200, 32000, 2},  {0x100, 32000, 1},  {0x80, 24000, 2},  {0x40, 24000, 1},
        {0x20, 16000, 2},   {0x10, 16000, 1},   {0x8,  8000,  2},  {0x4,  8000,  1},
    };
    for (const auto& p : pcm)
        if (bits & p.bit) return {AudioCodec::LPCM, p.rate, p.ch};
    return {AudioCodec::LPCM, 44100, 2};
}

}  // namespace

Session::Session(const SessionConfig& cfg)
    : identity_(cfg.identity), info_(cfg.info), stateDir_(cfg.stateDir),
      services_(cfg.services), video_(cfg.video), audio_(cfg.audio), makeInput_(cfg.makeInput),
      width_(cfg.width), height_(cfg.height), locationFix_(cfg.locationFix), vehicleStatus_(cfg.vehicleStatus),
      projectionServices_(cfg.projectionServices), park_(cfg.parkVideo)
{
    // Identity sources: external injection (HarmonyOS HAP rawfile) > mfiDir (identity/ directory) > none.
    if (cfg.mfiIdentity != nullptr) {
        mfi_ = cfg.mfiIdentity;
        LOG_INFO("MFi identity comes from external injection (%zu-byte certificate)", mfi_->certificate().size());
    } else if (!cfg.mfiDir.empty()) {
        std::string err;
        ownedMfi_ = mfi::CertificateMfiIdentity::load(cfg.mfiDir, &err);
        if (!ownedMfi_) LOG_WARN("Failed to load MFi identity (/auth-setup will return 400)");
        mfi_ = ownedMfi_.get();
    }
    pairings_.load(stateDir_);
}

Session::~Session()
{
    park_.close();
    closeLocation();
    for (auto& a : audioStreams_) a.receiver->stopInput();
    stopNtp_.store(true);
    if (ntpSock_) ntpSock_->close();
    if (ntpThread_.joinable()) ntpThread_.join();

    stopKeepAlive_.store(true);
    if (keepAliveSock_) keepAliveSock_->close();
    if (keepAliveThread_.joinable()) keepAliveThread_.join();

    // Join screen callbacks before the event channel and throttle are destroyed.
    streams_.clear();
}

RtspResponse Session::handle(const RtspRequest& req)
{
    const std::string path = req.uri;
    park_.logRequest(req, false);
    // A keepalive can still arrive after session TEARDOWN.
    if (req.method == "TEARDOWN") return handleTeardown(req);
    if (req.method == "POST" && pathIs(path, "/feedback")) return handleFeedback(req);
    if (!sessionActive_) connecting_ = true;

    if (req.method == "OPTIONS") {
        RtspResponse r = RtspResponse::ok();
        r.setHeader("Public",
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, "
                    "GET_PARAMETER, SET_PARAMETER, POST, GET");
        return r;
    }
    if (req.method == "GET" && pathIs(path, "/info")) return handleInfo();
    if (req.method == "POST" && pathIs(path, "/auth-setup")) return handleAuthSetup(req);
    if (req.method == "POST" && pathIs(path, "/pair-setup")) return handlePairSetup(req);
    if (req.method == "POST" && pathIs(path, "/pair-verify")) return handlePairVerify(req);
    if (req.method == "SETUP") return handleSetup(req);
    if (req.method == "RECORD") {
        sessionActive_ = true;
        connecting_ = false;
        recording_ = true;
        for (auto& a : audioStreams_) a.receiver->startInput();
        return RtspResponse::ok();
    }
    if (req.method == "PAUSE") {
        recording_ = false;
        for (auto& a : audioStreams_) a.receiver->pauseInput();
        return RtspResponse::ok();
    }
    if (req.method == "POST" && pathIs(path, "/command")) return handleCommand(req);

    RtspResponse media;
    if (park_.classic(req, sessionActive_ && recording_, media)) return media;
    park_.logRequest(req, true);
    return RtspResponse::ok();   // unrecognized routes such as ANNOUNCE
}

RtspResponse Session::handleInfo()
{
    RtspResponse r = RtspResponse::ok();
    r.setHeader("Content-Type", "application/x-apple-binary-plist");
    // Some phones end projection at RECORD if /info adds unnegotiated video capabilities.
    const auto offer = advertiseParkVideo_ ? park_.info(*info_) : VideoPlaybackOffer{};
    const bool hevc = screenHevc_.value_or(video_ &&
        video_->hevcStatus() == core::IVideoOutput::HevcStatus::Available);
    r.body = buildInfoPlist(*info_, offer, hevc);
    park_.logProfile(r.body);
    const std::string s(r.body.begin(), r.body.end());
    LOG_INFO("/info %zu bytes features=0x%llx audioFormats=%s audioLatencies=%s bluetoothIDs=%s",
             r.body.size(), (unsigned long long)(info_->features | offer.additionalFeatures),
             s.find("audioFormats") != std::string::npos ? "yes" : "no",
             s.find("audioLatencies") != std::string::npos ? "yes" : "no",
             s.find("bluetoothIDs") != std::string::npos ? "yes" : "no");
    return r;
}

RtspResponse Session::handleAuthSetup(const RtspRequest& req)
{
    // Request: [1B ver=1][32B peer X25519 public key]
    if (req.body.size() != 33 || req.body[0] != 1 || !mfi_) return RtspResponse::badRequest();
    const uint8_t* phonePub = req.body.data() + 1;

    auto eph = crypto::x25519Generate();
    auto shared = crypto::x25519Shared(eph.priv.data(), phonePub);
    if (shared.empty()) return RtspResponse::badRequest();

    auto mkey = [&](const char* label) {
        std::vector<uint8_t> in(label, label + std::strlen(label));
        in.insert(in.end(), shared.begin(), shared.end());
        auto h = crypto::sha1(in);
        h.resize(16);
        return h;
    };
    const auto aesKey = mkey("AES-KEY");
    const auto aesIv  = mkey("AES-IV");

    // digest = SHA256(our ephemeral X25519 public key || phone public key) (LocalMfi protocolMajor=3 -> SHA256 branch)
    std::vector<uint8_t> di(eph.pub.begin(), eph.pub.end());
    di.insert(di.end(), phonePub, phonePub + 32);
    auto digest = crypto::sha256(di);

    bool ok = false;
    auto sig = mfi_->signDigest(digest.data(), digest.size(), &ok);
    if (!ok) return RtspResponse::badRequest();
    auto encSig = crypto::aes128Ctr(aesKey.data(), aesIv.data(), sig.data(), sig.size());

    // Response: pub(32) || BE32(certLen) || cert || BE32(sigLen) || AES-CTR(sig)
    std::vector<uint8_t> out(eph.pub.begin(), eph.pub.end());
    auto putU32 = [&](uint32_t v) {
        out.push_back(uint8_t(v >> 24)); out.push_back(uint8_t(v >> 16));
        out.push_back(uint8_t(v >> 8));  out.push_back(uint8_t(v));
    };
    const auto& cert = mfi_->certificate();
    putU32(uint32_t(cert.size()));
    out.insert(out.end(), cert.begin(), cert.end());
    putU32(uint32_t(encSig.size()));
    out.insert(out.end(), encSig.begin(), encSig.end());

    RtspResponse r = RtspResponse::ok();
    r.setHeader("Content-Type", "application/octet-stream");
    r.body = std::move(out);
    return r;
}

RtspResponse Session::handlePairSetup(const RtspRequest& req)
{
    auto items = crypto::tlv8Decode(req.body.data(), req.body.size());
    const auto* sv = crypto::tlv8Get(items, T_STATE);
    const int state = (sv && !sv->empty()) ? sv->front() : 0;

    switch (state) {
    case 1: {
        srp_ = std::make_unique<crypto::Srp6aServer>();
        std::vector<crypto::Tlv> out = {
            {T_STATE, {2}},
            {T_PUBLIC_KEY, srp_->publicKey()},
            {T_SALT, srp_->salt()},
        };
        return tlv8Response(crypto::tlv8Encode(out));
    }
    case 3: {
        const auto* A = crypto::tlv8Get(items, T_PUBLIC_KEY);
        const auto* M1 = crypto::tlv8Get(items, T_PROOF);
        std::vector<uint8_t> K, M2;
        if (!srp_ || !A || !M1 ||
            !srp_->verify(A->data(), A->size(), M1->data(), M1->size(), &K, &M2))
            return pairErr(4);
        sessionKey_ = std::move(K);
        return tlv8Response(crypto::tlv8Encode({{T_STATE, {4}}, {T_PROOF, std::move(M2)}}));
    }
    case 5: {
        const auto* enc = crypto::tlv8Get(items, T_ENCRYPTED_DATA);
        if (!enc || sessionKey_.empty() || !identity_) return pairErr(6);

        auto encKey = crypto::hkdfSha512(sessionKey_, "Pair-Setup-Encrypt-Salt",
                                         "Pair-Setup-Encrypt-Info", 32);
        std::vector<uint8_t> subBytes;
        if (!crypto::chachaOpen(encKey.data(), crypto::nonceLabel("PS-Msg05"),
                                nullptr, 0, enc->data(), enc->size(), &subBytes))
            return pairErr(6);
        auto sub = crypto::tlv8Decode(subBytes.data(), subBytes.size());
        const auto* cid  = crypto::tlv8Get(sub, T_IDENTIFIER);
        const auto* ltpk = crypto::tlv8Get(sub, T_PUBLIC_KEY);
        const auto* csig = crypto::tlv8Get(sub, T_SIGNATURE);
        if (!cid || !ltpk || ltpk->size() != 32 || !csig || csig->size() != 64) return pairErr(6);

        auto cSignKey = crypto::hkdfSha512(sessionKey_, "Pair-Setup-Controller-Sign-Salt",
                                           "Pair-Setup-Controller-Sign-Info", 32);
        std::vector<uint8_t> signData = cSignKey;
        signData.insert(signData.end(), cid->begin(), cid->end());
        signData.insert(signData.end(), ltpk->begin(), ltpk->end());
        if (!crypto::ed25519Verify(ltpk->data(), signData.data(), signData.size(), csig->data()))
            return pairErr(6);

        const std::string controllerId(cid->begin(), cid->end());
        pairings_.save(stateDir_, controllerId, *ltpk);

        // accessory sends the signature back
        const std::string accId = identity_->pi;
        auto aSignKey = crypto::hkdfSha512(sessionKey_, "Pair-Setup-Accessory-Sign-Salt",
                                           "Pair-Setup-Accessory-Sign-Info", 32);
        std::vector<uint8_t> aData = aSignKey;
        aData.insert(aData.end(), accId.begin(), accId.end());
        aData.insert(aData.end(), identity_->pub.begin(), identity_->pub.end());
        auto aSig = crypto::ed25519Sign(identity_->priv, aData.data(), aData.size());
        if (aSig.size() != 64) return pairErr(6);

        std::vector<crypto::Tlv> subOut = {
            {T_IDENTIFIER, bytesOf(accId)},
            {T_PUBLIC_KEY, identity_->pub},
            {T_SIGNATURE, aSig},
        };
        auto subEnc = crypto::tlv8Encode(subOut);
        auto sealed = crypto::chachaSeal(encKey.data(), crypto::nonceLabel("PS-Msg06"),
                                         nullptr, 0, subEnc.data(), subEnc.size());
        return tlv8Response(crypto::tlv8Encode({{T_STATE, {6}}, {T_ENCRYPTED_DATA, sealed}}));
    }
    default:
        return pairErr(state);
    }
}

RtspResponse Session::handlePairVerify(const RtspRequest& req)
{
    auto items = crypto::tlv8Decode(req.body.data(), req.body.size());
    const auto* sv = crypto::tlv8Get(items, T_STATE);
    const int state = (sv && !sv->empty()) ? sv->front() : 0;

    switch (state) {
    case 1: {
        const auto* cp = crypto::tlv8Get(items, T_PUBLIC_KEY);
        if (!cp || cp->size() != 32 || !identity_) return pairErr(2);
        clientEphPub_ = *cp;
        eph_ = crypto::x25519Generate();
        shared_ = crypto::x25519Shared(eph_.priv.data(), clientEphPub_.data());
        if (shared_.empty()) return pairErr(2);
        encKey_ = crypto::hkdfSha512(shared_, "Pair-Verify-Encrypt-Salt",
                                     "Pair-Verify-Encrypt-Info", 32);

        const std::string accId = identity_->pi;
        std::vector<uint8_t> sigData(eph_.pub.begin(), eph_.pub.end());
        sigData.insert(sigData.end(), accId.begin(), accId.end());
        sigData.insert(sigData.end(), clientEphPub_.begin(), clientEphPub_.end());
        auto sig = crypto::ed25519Sign(identity_->priv, sigData.data(), sigData.size());

        std::vector<crypto::Tlv> sub = {
            {T_IDENTIFIER, bytesOf(accId)},
            {T_SIGNATURE, sig},
        };
        auto subEnc = crypto::tlv8Encode(sub);
        auto sealed = crypto::chachaSeal(encKey_.data(), crypto::nonceLabel("PV-Msg02"),
                                         nullptr, 0, subEnc.data(), subEnc.size());
        std::vector<crypto::Tlv> out = {
            {T_STATE, {2}},
            {T_PUBLIC_KEY, std::vector<uint8_t>(eph_.pub.begin(), eph_.pub.end())},
            {T_ENCRYPTED_DATA, sealed},
        };
        return tlv8Response(crypto::tlv8Encode(out));
    }
    case 3: {
        const auto* enc = crypto::tlv8Get(items, T_ENCRYPTED_DATA);
        if (!enc || encKey_.empty() || !pairings_.hasPairing()) return pairErr(4);

        std::vector<uint8_t> subBytes;
        if (!crypto::chachaOpen(encKey_.data(), crypto::nonceLabel("PV-Msg03"),
                                nullptr, 0, enc->data(), enc->size(), &subBytes))
            return pairErr(4);
        auto sub = crypto::tlv8Decode(subBytes.data(), subBytes.size());
        const auto* cid  = crypto::tlv8Get(sub, T_IDENTIFIER);
        const auto* csig = crypto::tlv8Get(sub, T_SIGNATURE);
        if (!cid || !csig || csig->size() != 64) return pairErr(4);

        if (std::string(cid->begin(), cid->end()) != pairings_.controllerId()) return pairErr(4);

        std::vector<uint8_t> sigData(clientEphPub_.begin(), clientEphPub_.end());
        sigData.insert(sigData.end(), cid->begin(), cid->end());
        sigData.insert(sigData.end(), eph_.pub.begin(), eph_.pub.end());
        const auto& ltpk = pairings_.controllerLtpk();
        if (!crypto::ed25519Verify(ltpk.data(), sigData.data(), sigData.size(), csig->data()))
            return pairErr(4);

        // Control keys: labels are reversed (accessory read = phone write)
        auto readKey  = crypto::hkdfSha512(shared_, "Control-Salt", "Control-Write-Encryption-Key", 32);
        auto writeKey = crypto::hkdfSha512(shared_, "Control-Salt", "Control-Read-Encryption-Key", 32);
        std::copy(readKey.begin(),  readKey.end(),  controlKeys_.readKey.begin());
        std::copy(writeKey.begin(), writeKey.end(), controlKeys_.writeKey.begin());
        controlKeysReady_ = true;

        return tlv8Response(crypto::tlv8Encode({{T_STATE, {4}}}));
    }
    default:
        return pairErr(state);
    }
}

RtspResponse Session::handleSetup(const RtspRequest& req)
{
    auto root = bplist::parse(req.body.data(), req.body.size());
    if (!root) return RtspResponse::badRequest();

    auto streams = bplist::dictGet(root, "streams");
    RtspResponse r = RtspResponse::ok();
    r.setHeader("Content-Type", "application/x-apple-binary-plist");

    LOG_INFO("SETUP fields=%zu streams=%zu", root->dict.size(), streams ? streams->array.size() : size_t{0});

    if (streams) {
        // Batch 2: streams[]. 110/111 create screen streams; 100/101/102 create audio streams (UDP RTP); 130 carries iAP2 data.
        std::vector<bplist::Ptr> outStreams;
        for (size_t i = 0; i < streams->array.size(); ++i) {
            auto s = bplist::arrGet(streams, i);
            const uint64_t type = bplist::uintOf(bplist::dictGet(s, "type"));
            const uint64_t scid = bplist::uintOf(bplist::dictGet(s, "streamConnectionID"));
            park_.logSetup(s);
            if (type == 130) {
                if (park_.handles(s)) {
                    if (auto reply = park_.setup(s, services_, shared_, req.verifiedPeer))
                        outStreams.push_back(std::move(reply));
                } else if (locationLink_) {
                    if (auto reply = locationLink_->setup(s, services_, shared_, req.verifiedPeer))
                        outStreams.push_back(std::move(reply));
                } else {
                    LOG_INFO("[iAP2] link=projection setup=skip type=130 reason=no_session");
                }
                continue;
            }
            LOG_INFO("SETUP stream type=%llu audioFormat=0x%llx",
                     (unsigned long long)type,
                     (unsigned long long)bplist::uintOf(bplist::dictGet(s, "audioFormat")));

            if (type == 110 || type == 111) {
                // screen stream (TCP dataPort)
                // Do not skip silently in either case: without a dataPort the phone just waits over ten seconds and then disconnects,
                // leaving only "disconnects right after SETUP" in the log, which is very hard to diagnose (hit once on a real device).
                if (!video_) {
                    LOG_WARN("SETUP requested a screen stream, but this process has no IVideoOutput - not creating the screen stream; "
                             "without a dataPort the phone will time out and disconnect");
                    continue;
                }
                if (!services_ || !services_->makeTcpListener || shared_.empty()) continue;
                auto listener = services_->makeTcpListener();
                std::string lerr;
                if (!listener || !listener->start("", 0, &lerr)) {
                    LOG_WARN("Failed to start screen stream listener: %s", lerr.c_str());
                    continue;
                }
                const uint16_t port = listener->port();
                streams_.push_back({type, scid, std::make_unique<ScreenStream>(
                    std::move(listener), shared_, std::to_string(scid), width_, height_, video_,
                    [this] { requestKeyFrame(); })});
                outStreams.push_back(bplist::dict({
                    {"type", bplist::u(type)},
                    {"dataPort", bplist::u(port)},
                }));
            } else if (type == 100 || type == 101 || type == 102) {
                // audio stream (UDP RTP dataPort + RTCP controlPort)
                if (!services_ || !services_->makeUdpSocket || !audio_ || shared_.empty()) continue;
                const AudioFmt fmt = parseAudioFormat(bplist::uintOf(bplist::dictGet(s, "audioFormat")));
                using Role = core::IAudioOutput::Role;
                const auto role = type == 101 ? Role::Alternate : Role::Main;
                auto stream = std::make_unique<AudioStream>(role,
                    services_->makeUdpSocket, shared_, std::to_string(scid),
                    fmt.codec, fmt.rate, fmt.channels, audio_);
                if (type == 100 && makeInput_) {
                    // Replacing MainAudio also revokes the previous input turn.
                    for (auto& a : audioStreams_) a.receiver->stopInput();
                    if (stream->dataPort()) {
                        stream->prepareInput(makeInput_, req.verifiedPeer, s, shared_);
                        if (recording_) stream->startInput();
                    }
                }
                if (!stream->dataPort()) continue;
                outStreams.push_back(bplist::dict({
                    {"type", bplist::u(type)},
                    {"dataPort", bplist::u(stream->dataPort())},
                    {"controlPort", bplist::u(stream->controlPort())},
                    {"streamConnectionID", bplist::u(scid)},
                }));
                audioStreams_.push_back({type, scid, std::move(stream)});
            }
        }
        r.body = bplist::serialize(bplist::dict({{"streams", bplist::array(outStreams)}}));
        return r;
    }

    // Batch 1: parameter negotiation. eventPort/timingPort/keepAlivePort must be real ports
    park_.close();
    {
        std::lock_guard<std::mutex> guard(peerMutex_);
        pairedPhone_ = req.encrypted && req.verifiedPeer.valid && !shared_.empty()
            ? req.verifiedPeer : core::UdpPeer{};
    }
    closeLocation();
    openEventChannel();   // if the channel exists, only swap in this session's keys (see the comment in the function)
    const auto features = bplist::dictGet(root, "features");
    const auto offered = [&](const char* name) {
        return features && features->type == bplist::NodeType::Array &&
            std::any_of(features->array.begin(), features->array.end(),
                        [name](const auto& f) { return bplist::strOf(f) == name; });
    };
    std::vector<bplist::Ptr> enabled{bplist::str("iAPChannel"), bplist::str("viewAreas")};
    const bool phoneHevc = offered("hevc");
    screenHevc_ = phoneHevc && video_ &&
                  video_->hevcStatus() == core::IVideoOutput::HevcStatus::Available;
    if (*screenHevc_) enabled.push_back(bplist::str("hevc"));
    LOG_INFO("Screen HEVC offered=%d enabled=%d", int(phoneHevc), int(*screenHevc_));
    advertiseParkVideo_ = !shared_.empty() && park_.begin(features, eventChannel_.get(), req.verifiedPeer);
    if (advertiseParkVideo_) enabled.push_back(bplist::str("videoPlayback"));
    phoneSupportsViewAreas_ = offered("viewAreas");
    if ((locationFix_ || vehicleStatus_) && req.verifiedPeer.valid && mfi_ && eventChannel_) {
        // Older phones can initiate iAP over /command without a features
        // array. Only actively probe when the controller offered the channel.
        core::iap2::WirelessTriggerConfig config;
        config.name = info_->name;
        config.timeoutMs = 10000;
        config.mfiIdentity = mfi_;
        config.locationFix = locationFix_;
        config.vehicleStatus = vehicleStatus_;
        config.projectionServices = projectionServices_;
        locationLink_ = std::make_unique<::allplay::IapProjection>(
            std::move(config), [this] { return controlsGeneration(); },
            [this](const auto& bytes, uint64_t generation) {
                return sessionActive() && eventChannel_ &&
                       eventChannel_->sendIapMessage(bytes, generation);
            }, offered("iAPChannel"));
        eventChannel_->setIapReceiver([this](const auto& bytes) { locationLink_->feed(bytes); });
    }
    if (!ntpSock_) openNtp();
    const bool wantKeepAlive = bplist::boolOf(bplist::dictGet(root, "keepAliveLowPower"));
    if (wantKeepAlive && !keepAliveSock_) openKeepAlive();
    const uint16_t eventPort    = eventChannel_ ? eventChannel_->port() : 0;
    const uint16_t timingPort   = ntpSock_ ? ntpSock_->port() : 0;
    const uint16_t keepAlivePort = keepAliveSock_ ? keepAliveSock_->port() : 0;

    std::vector<std::pair<std::string, bplist::Ptr>> d = {
        {"timingPort", bplist::u(timingPort)},
        {"eventPort",  bplist::u(eventPort)},
        {"enabledFeatures", bplist::array(std::move(enabled))},
    };
    if (keepAlivePort) d.push_back({"keepAlivePort", bplist::u(keepAlivePort)});
    r.body = bplist::serialize(bplist::dict(d));
    return r;
}

RtspResponse Session::handleTeardown(const RtspRequest& req)
{
    using namespace bplist;
    NodePtr list;
    if (!req.body.empty()) {
        auto root = parse(req.body.data(), req.body.size());
        if (!root || root->type != NodeType::Dict) {
            LOG_WARN("TEARDOWN invalid plist (%zu bytes)", req.body.size());
            return RtspResponse::badRequest();
        }
        list = dictGet(root, "streams");
    }
    if (!list) {
        LOG_INFO("TEARDOWN session (%zu bytes)", req.body.size());
        markDisconnected();
        return RtspResponse::ok();
    }

    // Validate the entire list before stopping any workers. A stale or repeated
    // stream request must never stop a replacement stream or the RTSP session.
    if (list->type != NodeType::Array) return RtspResponse::badRequest();
    for (const auto& s : list->array) {
        auto type = dictGet(s, "type");
        auto id = dictGet(s, "streamConnectionID");
        if (!type || type->type != NodeType::Uint || (id && id->type != NodeType::Uint))
            return RtspResponse::badRequest();
    }
    const auto screens = streams_.size(), audio = audioStreams_.size();
    for (const auto& s : list->array) {
        const auto type = uintOf(dictGet(s, "type"));
        const auto id = dictGet(s, "streamConnectionID");
        if (type == 130) {
            if (!park_.teardown(s) && locationLink_) locationLink_->teardown(s);
            continue;
        }
        const auto matches = [&](const auto& stream) {
            return stream.type == type && (!id || stream.scid == uintOf(id));
        };
        const auto remove = [&](auto& streams) {
            streams.erase(std::remove_if(streams.begin(), streams.end(), matches), streams.end());
        };
        remove(audioStreams_);
        remove(streams_);
        LOG_INFO("TEARDOWN stream type=%llu scope=%s remaining audio=%zu screen=%zu",
                 (unsigned long long)type, id ? "single" : "all",
                 audioStreams_.size(), streams_.size());
    }
    // The lab has one shared output of each kind. Reset only after its last worker has joined.
    if (audio && audioStreams_.empty() && audio_) audio_->reset();
    if (screens && streams_.empty() && video_) video_->flush();
    return RtspResponse::ok();
}

RtspResponse Session::handleCommand(const RtspRequest& req)
{
    auto root = bplist::parse(req.body.data(), req.body.size());
    if (park_.command(req.header("X-Apple-StreamID"), root)) return RtspResponse::ok();
    if (bplist::strOf(bplist::dictGet(root, "type")) == "iAPSendMessage") {
        if (locationLink_) {
            const auto params = bplist::dictGet(root, "params");
            locationLink_->feed(bplist::dataOf(bplist::dictGet(params, "data")));
        }
        return RtspResponse::ok();
    }
    const std::string type = root ? bplist::strOf(bplist::dictGet(root, "type")) : "";
    if (type == "forceKeyFrame") {
        for (auto& s : streams_) s.receiver->requestKeyFrame();
        LOG_INFO("/command forceKeyFrame: requested a keyframe (%zu screen streams)", streams_.size());
    }
    return RtspResponse::ok();
}

RtspResponse Session::handleFeedback(const RtspRequest& req)
{
    // The phone sends this every ~2s. A proper receiver replies with a timing plist reflecting its actual buffer depth,
    // and the phone adjusts bitrate/frame rate accordingly; an empty reply makes it blindly send at maximum quality.
    static int n = 0;
    if (++n <= 3 || n % 30 == 0)
        LOG_INFO("/feedback #%d body=%zu", n, req.body.size());
    RtspResponse r = RtspResponse::ok();
    // A keyframe request cannot change codecs. Finish this round trip, then
    // let the phone repeat /info and SETUP without HEVC. This is one-shot:
    // the output keeps HEVC disabled through the reconnect.
    if (screenHevc_.value_or(false) &&
        video_->hevcStatus() == core::IVideoOutput::HevcStatus::RetryH264) {
        LOG_WARN("Screen HEVC failed, closing session to renegotiate H.264 software");
        screenHevc_ = false;
        r.setHeader("Connection", "close");
    }
    if (!audioStreams_.empty()) {
        std::vector<bplist::Ptr> out;
        for (const auto& s : audioStreams_) {
            std::vector<std::pair<std::string, bplist::Ptr>> entry = {
                {"type", bplist::u(s.type)},
                {"streamConnectionID", bplist::u(s.scid)},
                {"sr", bplist::u(s.receiver->sampleRate())},
            };
            const auto timing = s.receiver->timing();
            if (timing.delivered != std::chrono::system_clock::time_point{}) {
                entry.emplace_back("sampleTime", bplist::u(timing.sample));
                entry.emplace_back("timestamp", bplist::u(ntpTime(timing.delivered)));
            }
            out.push_back(bplist::dict(std::move(entry)));
        }
        r.setHeader("Content-Type", "application/x-apple-binary-plist");
        r.body = bplist::serialize(bplist::dict({{"streams", bplist::array(out)}}));
    }
    return r;
}

void Session::openEventChannel()
{
    if (!services_ || !services_->makeTcpListener || shared_.empty()) return;

    if (eventChannel_) {
        // The channel object is reused across sessions (the port stays the same), but the keys are **per session**: the write key comes from this
        // session's pair-verify shared_ via HKDF. Without swapping, the periodic forceKeyFrame the host sends
        // cannot be decrypted by the phone, and iOS kills the entire CarPlay session — measured: after the phone reconnects,
        // the session always drops exactly on the next tick of the 5-second timer (16:11:01, 16:13:01).
        eventChannel_->rekey(shared_);
        return;
    }

    auto l = services_->makeTcpListener();
    std::string lerr;
    if (!l || !l->start("", 0, &lerr)) {
        LOG_WARN("Event channel listen failed: %s", lerr.c_str());
        return;
    }
    eventChannel_.reset(new EventChannel(std::move(l), shared_, width_, height_));

}

void Session::openNtp()
{
    if (!services_ || !services_->makeUdpSocket) return;
    auto sock = services_->makeUdpSocket();
    std::string err;
    if (!sock || !sock->bind(0, &err)) {
        LOG_WARN("NTP UDP bind failed: %s", err.c_str());
        return;
    }
    ntpSock_ = std::move(sock);
    stopNtp_.store(false);
    ntpThread_ = std::thread([this] {
        uint8_t buf[128];
        while (!stopNtp_.load()) {
            const int n = ntpSock_->recv(buf, sizeof buf, 500);
            if (n < 48) continue;
            // Minimal NTP response (48B): originate = request transmit; receive/transmit = now
            std::array<uint8_t, 48> resp{};
            resp[0] = 0x1C;                                  // LI=0 VN=3 Mode=4(server)
            std::memcpy(resp.data() + 24, buf + 40, 8);      // originate
            const uint64_t now = ntpTime(std::chrono::system_clock::now());
            auto put = [&](size_t off, uint64_t v) {
                for (int i = 7; i >= 0; --i) { resp[off + i] = uint8_t(v & 0xff); v >>= 8; }
            };
            put(32, now);   // receive
            put(40, now);   // transmit
            ntpSock_->send(resp.data(), resp.size());
        }
    });
    LOG_INFO("NTP timing port ready :%u", ntpSock_->port());
}

void Session::openKeepAlive()
{
    if (!services_ || !services_->makeUdpSocket) return;
    auto sock = services_->makeUdpSocket();
    std::string err;
    if (!sock || !sock->bind(0, &err)) {
        LOG_WARN("keep-alive UDP bind failed: %s", err.c_str());
        return;
    }
    keepAliveSock_ = std::move(sock);
    stopKeepAlive_.store(false);
    keepAliveThread_ = std::thread([this] {
        uint8_t buf[512];
        while (!stopKeepAlive_.load())
            keepAliveSock_->recv(buf, sizeof buf, 1000);   // receive only, no response
    });
    LOG_INFO("keep-alive port ready :%u", keepAliveSock_->port());
}

bool Session::sendTouch(const std::vector<TouchPoint>& contacts)
{
    return eventChannel_ && eventChannel_->sendTouch(contacts);
}

uint64_t Session::controlsGeneration() const
{
    return sessionActive() && eventChannel_ ? eventChannel_->controlsGeneration() : 0;
}

bool Session::sendControl(const std::shared_ptr<core::bplist::Value>& command, uint64_t generation,
                          bool trackViewArea)
{
    if (!command || !sessionActive() || !eventChannel_) return false;
    return eventChannel_->sendCommand(command, generation, trackViewArea);
}

void Session::requestKeyFrame()
{
    if (!eventChannel_) return;
    std::lock_guard<std::mutex> lock(keyframeMutex_);
    const auto now = std::chrono::steady_clock::now();
    if (now - lastKeyframeRequest_ < std::chrono::seconds(1)) return;
    lastKeyframeRequest_ = now;
    const auto cmd = bplist::dict({{"type", bplist::str("forceKeyFrame")}});
    const bool sent = eventChannel_->sendCommand(cmd);
    LOG_INFO("Screen keyframe request=recovery sent=%d mono_ms=%lld", int(sent),
             (long long)std::chrono::duration_cast<std::chrono::milliseconds>(
                 lastKeyframeRequest_.time_since_epoch()).count());
}

void Session::requestKeyFrameNow()
{
    if (!eventChannel_) return;
    std::lock_guard<std::mutex> lock(keyframeMutex_);
    lastKeyframeRequest_ = std::chrono::steady_clock::now();
    const auto cmd = bplist::dict({{"type", bplist::str("forceKeyFrame")}});
    const bool sent = eventChannel_->sendCommand(cmd);
    LOG_INFO("Screen keyframe request=explicit sent=%d mono_ms=%lld", int(sent),
             (long long)std::chrono::duration_cast<std::chrono::milliseconds>(
                 lastKeyframeRequest_.time_since_epoch()).count());
}

void Session::closeLocation()
{
    if (!locationLink_) return;
    eventChannel_->setIapReceiver({});
    locationLink_.reset();
}

void Session::markDisconnected()
{
    sessionActive_ = false;
    screenHevc_.reset();
    advertiseParkVideo_ = true;
    {
        std::lock_guard<std::mutex> guard(peerMutex_);
        pairedPhone_ = {};
    }
    phoneSupportsViewAreas_ = false;
    park_.close();
    closeLocation();
    connecting_ = false;
    recording_ = false;
    for (auto& a : audioStreams_) a.receiver->stopInput();
    // Finish media callbacks before the next simulated phone can connect.
    streams_.clear();
    audioStreams_.clear();
    if (video_) video_->flush();
    if (audio_) audio_->reset();
}

RtspResponse Session::tlv8Response(const std::vector<uint8_t>& body)
{
    RtspResponse r = RtspResponse::ok();
    r.setHeader("Content-Type", "application/pairing+tlv8");
    r.body = body;
    return r;
}

RtspResponse Session::pairErr(int state)
{
    std::vector<crypto::Tlv> out = {{T_STATE, {uint8_t(state)}}, {T_ERROR, {kErrAuth}}};
    return tlv8Response(crypto::tlv8Encode(out));
}

}  // namespace core::airplay
