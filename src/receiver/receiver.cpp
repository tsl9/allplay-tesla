// Native receiver for the CarPlayView dynamic frame protocol.
// AllPlay owns the network/decoder threads. Only the pump writes the video stream.
#define CARPLAY_CONTROLS_CAIRO
#include "carplay_controls.h"
#include "carplay_log.h"
#include "airplay/server.h"
#include "receiver_touch.h"
#include "adapter_address.h"
#include "app_icon.h"
#include "receiver_status.h"
#include "mfi_channel.h"
#include "../rootd/rootd_iap2.h"
#include "vehicle_inputs.h"
#ifdef ALLPLAY_PARK_VIDEO
#include "dlna_service.h"
#include "park_display.h"
#include "park_proxy.h"
#include "park_routes.h"
#endif
#include "audio_output.h"
#include "microphone.h"
#include "native_video.h"
#include "video_pacing.h"
#include "video_metrics.h"
#include "media/ffmpeg_decoder.h"
#include "posix/posix.h"
extern "C" {
#include <libswscale/swscale.h>
}

#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cmath>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#ifdef ALLPLAY_RECEIVER_TOUCH_TEST
#include <filesystem>
#endif
#include <memory>
#include <mutex>
#include <string>
#include <vector>
#include <fcntl.h>
#include <poll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <unistd.h>

namespace allplay::posix {
// The POSIX factory table requires this symbol. Discovery is disabled.
std::unique_ptr<core::IMdnsAdvertiser> makeMdnsAdvertiser() { return {}; }
}

namespace {
using Clock = std::chrono::steady_clock;
using namespace std::chrono_literals;
using Receiver = core::airplay::Receiver;
using Frame = std::shared_ptr<AVFrame>;
volatile sig_atomic_t stopping = 0;
void stop(int) { stopping = 1; }

using Rect = allplay::TouchRect;

// The stream and the HID descriptor share one coordinate system. The
// iPhone can lay out a smaller view inside it without changing the DPI.
constexpr Rect nativeContent{0, 0, CARPLAY_WIDE, CARPLAY_NATIVE_WIDE_HEIGHT};
// The phone lays out an extra eight pixels on the right and bottom. The
// local viewport and its touch range stay at 1180x1020, with no resampling.
constexpr Rect splitContent{0, 0, CARPLAY_SPLIT_WIDTH, CARPLAY_SPLIT_HEIGHT};
static_assert(splitContent.w <= nativeContent.w && splitContent.h <= nativeContent.h);

bool compactFrame(const AVFrame& f) {
    return carplay_split_frame_size(f.width, f.height);
}

struct Picture {
    Frame frame;
    uint64_t number = 0;
    Clock::time_point decoded;
    bool error = false;
    uint64_t source = 0;
    bool split = false;
    CarplayCodec codec = CARPLAY_CODEC_UNKNOWN;
};

class Video final : public core::IVideoOutput {
    using Decoder = allplay::FfmpegVideoDecoder;
    std::mutex decoderMutex, pictureMutex;
    Decoder decoder;
    Picture latest;
    bool splitArea = false; // decoderMutex, applied to the next decoded picture
    unsigned headersLogged = 0;
    bool needKeyFrame = false;

    void notify() {
        // A slow viewer can skip frames but must never block the decoder.
        eventfd_write(ready, 1);
    }
    // A source can be replaced and already have a new frame by the next
    // pump iteration. Do not carry contacts across that boundary.
    void invalidate(bool error = false) {
        latest.frame.reset();
        latest.error = error;
        ++latest.source;
        notify();
    }
public:
    const int ready = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    explicit Video(const NativeVideo& output) {
        decoder.setHardwareDevice(output.device(), output.supportsHevc());
        std::fprintf(stderr, "AllPlay screen HEVC available=%d\n", int(decoder.canDecodeHevc()));
    }
    ~Video() override { if (ready >= 0) close(ready); }
    HevcStatus hevcStatus() const override { return decoder.hevcStatus(); }

    void requestSoftware(uint64_t source) {
        std::lock_guard<std::mutex> lock(decoderMutex);
        std::lock_guard<std::mutex> publish(pictureMutex);
        if (source != latest.source) return; // A new configuration superseded the failed picture.
        decoder.fallbackToSoftware();
        needKeyFrame = true;
        invalidate();
    }
    void viewArea(float codedWidth, float codedHeight, float x, float y,
                  float width, float height) override {
        std::lock_guard<std::mutex> lock(decoderMutex);
        // The phone can round the reported area by a pixel in either direction.
        auto matches = [&](Rect area) {
            return std::abs(x) < .5f && std::abs(y) < .5f &&
                   std::abs(width - area.w) <= 1.f && std::abs(height - area.h) <= 1.f;
        };
        const bool split = matches(splitContent);
        // Keep the last confirmed endpoint through animation (1764x1067),
        // empty geometry and unrelated rectangles.
        if (!split && !matches(nativeContent)) return;
        if (split != splitArea || headersLogged < 4) {
            ++headersLogged;
            std::fprintf(stderr, "AllPlay viewArea header coded=%.6gx%.6g rect=%.6gx%.6g+%.6g+%.6g\n",
                         codedWidth, codedHeight, width, height, x, y);
        }
        splitArea = split;
    }
    void configure(core::VideoCodec codec, int, int, const std::vector<uint8_t>& data) override {
        std::lock_guard<std::mutex> lock(decoderMutex);
        needKeyFrame = false;
        auto action = decoder.configure(codec, data);
        std::lock_guard<std::mutex> publish(pictureMutex);
        if (action == Decoder::Action::Unchanged && !latest.error) return;
        invalidate(action == Decoder::Action::Failed && hevcStatus() != HevcStatus::RetryH264);
    }
    bool feedAnnexB(const uint8_t* bytes, size_t length) override {
        return feedAnnexBTimed(bytes, length, AV_NOPTS_VALUE, 0);
    }
    bool feedAnnexBTimed(const uint8_t* bytes, size_t length, int64_t ptsUs, int64_t arrivalUs) override {
        std::lock_guard<std::mutex> lock(decoderMutex);
        if (needKeyFrame) {
            needKeyFrame = false;
            return false; // Request an IDR for the new decoder's reference chain.
        }
        bool copied = true;
        bool ok = decoder.decode(bytes, length, [&](const AVFrame* input) {
            Frame ref(av_frame_clone(input), [](AVFrame* f) { av_frame_free(&f); });
            if (!ref) { copied = false; return; }
            const bool split = compactFrame(*ref) || (splitArea &&
                int64_t(ref->width) * nativeContent.h == int64_t(ref->height) * nativeContent.w);
            std::lock_guard<std::mutex> publish(pictureMutex);
            if (latest.frame && (latest.frame->width != ref->width ||
                latest.frame->height != ref->height || latest.frame->format != ref->format ||
                latest.split != split))
                ++latest.source;
            // Keep the codec with this picture, even if a new configuration
            // arrives before the presentation thread submits it.
            latest = {std::move(ref), latest.number + 1, Clock::now(), false, latest.source, split,
                      decoder.codec() == core::VideoCodec::HEVC ? CARPLAY_CODEC_HEVC : CARPLAY_CODEC_H264};
            notify();
        }, ptsUs, arrivalUs);
        return ok && copied;
    }
    void reset() override {
        std::lock_guard<std::mutex> lock(decoderMutex);
        decoder.reset(); // Reference-chain recovery may keep the displayed picture.
    }
    void flush() override {
        std::lock_guard<std::mutex> lock(decoderMutex);
        splitArea = false;
        headersLogged = 0;
        needKeyFrame = false;
        decoder.reset();
        std::lock_guard<std::mutex> publish(pictureMutex);
        invalidate();
    }
    Picture snapshot() {
        std::lock_guard<std::mutex> lock(pictureMutex);
        return latest;
    }
};

constexpr int nativeMaxFps = allplay::VideoPacing::hz;

int64_t micros(Clock::time_point time) {
    return std::chrono::duration_cast<std::chrono::microseconds>(time.time_since_epoch()).count();
}

static bool pacingEnabled() {
    const char* mode = std::getenv("ALLPLAY_PACING");
    return !mode || std::strcmp(mode, "off") != 0;
}

static bool pipeFlagEnabled(const char* name) {
    const char* value = std::getenv(name);
    return value && !std::strcmp(value, "1");
}

static int displayDpi() {
    // Reference display (DisplayPort-0): 1920x1200 in 330x206 mm. Tune the physical
    // dimensions independently of the video resolution and touch descriptor.
    const char* value = std::getenv("ALLPLAY_DISPLAY_DPI");
    if (value) {
        char* end = nullptr;
        long dpi = std::strtol(value, &end, 10);
        if (!*end && dpi >= 100 && dpi <= 240) return int(dpi);
        std::fputs("Ignoring invalid ALLPLAY_DISPLAY_DPI (expected 100..240)\n", stderr);
    }
    return 148;
}

static unsigned millimetres(int pixels, int dpi) {
    return (pixels * 254 + 5 * dpi) / (10 * dpi);
}

// A phone that still sends a previous aspect ratio must not be stretched
// across the wide canvas. Use the same bounds for painting and input.
static Rect fitPhoneVideo(const AVFrame& frame) {
    constexpr int width = nativeContent.w, height = nativeContent.h;
    int w = width, h = height;
    if (int64_t(frame.width) * height > int64_t(frame.height) * width)
        h = std::max(1, int((int64_t(frame.height) * width + frame.width / 2) / frame.width));
    else
        w = std::max(1, int((int64_t(frame.width) * height + frame.height / 2) / frame.height));
    return {(width - w) / 2, (height - h) / 2, w, h};
}

enum class Page { Waiting, Connecting, Video, Error };

// The AllPlay launcher icon, centered on a whole pixel to stay sharp.
static void appMark(cairo_t *c, int x, int y) {
    // cairo only reads the pixels of a source surface.
    auto *data = reinterpret_cast<unsigned char*>(const_cast<uint32_t*>(app_icon));
    auto *icon = cairo_image_surface_create_for_data(data, CAIRO_FORMAT_ARGB32,
                                                     APP_ICON_SIZE, APP_ICON_SIZE, APP_ICON_SIZE * 4);
    cairo_set_source_surface(c, icon, x - APP_ICON_SIZE / 2, y - APP_ICON_SIZE / 2);
    cairo_paint(c);
    cairo_surface_destroy(icon);
}

static void statusPage(cairo_t *c, Page page, int x, int y) {
    cairo_set_source_rgb(c, 1, 1, 1);
    cairo_paint(c);
    if (page == Page::Waiting) y -= 65;
    appMark(c, x, y - 106);
    cairo_set_source_rgb(c, .12, .14, .16);
    carplay_label(c, page == Page::Error ? "无法显示 CarPlay 画面" :
                     page == Page::Connecting ? "正在连接 iPhone" : "等待 iPhone 连接",
                  x, y + 54, 64, true);
    cairo_set_source_rgb(c, .35, .39, .43);
    carplay_label(c, page == Page::Error ? "请断开后重新连接" :
                     page == Page::Connecting ? "请保持蓝牙和无线局域网开启" :
                     "已配对的 iPhone 会自动连接", x, y + 137, 36, false);
    if (page != Page::Waiting) return;
    cairo_set_source_rgb(c, .86, .89, .91);
    cairo_rectangle(c, x - 420, y + 206, 840, 2);
    cairo_fill(c);
    cairo_set_source_rgb(c, .02, .47, .35);
    carplay_label(c, "首次配对", x, y + 270, 33, true);
    cairo_set_source_rgb(c, .23, .26, .30);
    carplay_label(c, "先打开 iPhone 的蓝牙设置，再到 AllPlay 设置中选择「配对新手机」",
                  x, y + 334, 34, false);
}

struct Canvas {
    SwsContext* scaler = nullptr;
    std::vector<uint8_t> bytes;
    size_t offset = 0;
    Rect image;
    int sourceWidth = 0, sourceHeight = 0;
    int sourceFormat = AV_PIX_FMT_NONE;
    ~Canvas() { sws_freeContext(scaler); }

    bool render(Page page, const AVFrame* f, bool split, uint32_t flags) {
        constexpr int width = nativeContent.w, height = nativeContent.h;
        bytes.resize(4 + size_t(width)*height*4);
        const unsigned tag = width | (split ? CARPLAY_SPLIT_FRAME : 0) | flags;
        for (int i = 0; i < 4; ++i) bytes[i] = uint8_t(tag >> (8*i));
        offset = 0;
        image = {};
        uint8_t* pixels = bytes.data()+4;
        if (page != Page::Video) {
            auto* surface = cairo_image_surface_create_for_data(pixels, CAIRO_FORMAT_RGB24,
                                                                 width, height, width*4);
            auto* c = cairo_create(surface);
            statusPage(c, page, width/2, height/2);
            bool ok = cairo_status(c) == CAIRO_STATUS_SUCCESS;
            cairo_destroy(c);
            cairo_surface_flush(surface);
            cairo_surface_destroy(surface);
            return ok;
        }
        if (!f || f->width <= 0 || f->height <= 0) return false;
        image = compactFrame(*f) ? Rect{0, 0, f->width, f->height} : fitPhoneVideo(*f);
        if (image.w != width || image.h != height)
            std::memset(pixels, 0, bytes.size() - 4);
        if (!scaler || sourceWidth != f->width || sourceHeight != f->height ||
            sourceFormat != f->format) {
            sourceWidth = f->width;
            sourceHeight = f->height;
            sourceFormat = f->format;
            scaler = sws_getCachedContext(scaler, sourceWidth, sourceHeight, AVPixelFormat(sourceFormat),
                                          image.w, image.h, AV_PIX_FMT_BGR0, SWS_BILINEAR,
                                          nullptr, nullptr, nullptr);
            if (!scaler) return false;
            std::fprintf(stderr, "AllPlay video source=%dx%d content=%dx%d+%d+%d\n",
                         sourceWidth, sourceHeight, image.w, image.h, image.x, image.y);
        }
        uint8_t* out[4] = {pixels + (image.y*width + image.x)*4};
        int stride[4] = {width*4};
        if (sws_scale(scaler, f->data, f->linesize, 0, f->height, out, stride) != image.h)
            return false;
        // The viewer already mapped both touch slots into the full HID space.
        if (split) image = nativeContent;
        return true;
    }
};

struct ViewAreas {
    bool requested = false, sent = false;
    bool active = false, sawSplitGeometry = false, ackSplit = false;
    uint64_t generation = 0, atRequest = 0;
    unsigned attempts = 0;
    Clock::time_point lastRequest{};

    void viewport(int w, int h) {
        // Ignore transient widths while QtCar animates the app window.
        if (w == CARPLAY_NARROW && h == CARPLAY_HEIGHT) requested = true;
        if (w == nativeContent.w) requested = false;
    }

    void sync(Receiver& rx, const Picture& pic, bool video) {
        const auto current = rx.controlsGeneration();
        if (generation != current) {
            generation = current;
            sent = false; // initialViewArea = 0 on every new session
            sawSplitGeometry = ackSplit = false;
            lastRequest = {};
            attempts = 0;
        }
        // A temporary decoder gap must not forget the last request. Only
        // video frames carry an area tag, never a waiting or error page.
        if (video && pic.split) sawSplitGeometry = true;
        active = video && (sawSplitGeometry ? pic.split : ackSplit);
        if (!video || !current) return;
        const auto now = Clock::now();
        if (sent == requested) {
            if (active == requested) {
                attempts = 0;
                return;
            }
            if (attempts) {
                const auto elapsed = now - lastRequest;
                if (elapsed < 60ms || attempts > 2) return;
                // Some senders acknowledge and redraw inside the same coded
                // canvas without reporting a matching VideoConfig rectangle.
                // Wait past the animation and for a post-request picture.
                const int reply = rx.viewAreaReply(current);
                const bool capable = rx.phoneSupportsViewAreas();
                if (!sawSplitGeometry && capable && reply == 1 && pic.number > atRequest &&
                    int64_t(pic.frame->width) * nativeContent.h ==
                    int64_t(pic.frame->height) * nativeContent.w) {
                    active = ackSplit = requested;
                    attempts = 0;
                    std::fprintf(stderr, "AllPlay viewArea confirmed by reply index=%d\n", int(sent));
                    return;
                }
                if (elapsed < 1500ms) return;
                if (attempts == 2 || reply < 0) {
                    std::fprintf(stderr, "AllPlay viewArea unconfirmed index=%d support=%d reply=%d\n",
                                 int(sent), int(capable), reply);
                    attempts = 3;
                    return;
                }
            }
        } else {
            attempts = 0;
        }
        if (!rx.updateViewArea(current, requested ? 1 : 0)) return;
        sent = requested;
        atRequest = pic.number;
        lastRequest = now;
        std::fprintf(stderr, "AllPlay viewArea request index=%d attempt=%u\n", int(sent), ++attempts);
    }
};

// rootd passes a new private stream on stdin for each view generation. The
// descriptor is never named in the filesystem or open to other clients.
int receiveView() {
    char byte = 0;
    iovec io{&byte, 1};
    alignas(cmsghdr) char data[CMSG_SPACE(sizeof(int))];
    msghdr msg{};
    msg.msg_iov = &io;
    msg.msg_iovlen = 1;
    msg.msg_control = data;
    msg.msg_controllen = sizeof data;
    ssize_t n;
    do n = recvmsg(STDIN_FILENO, &msg, MSG_CMSG_CLOEXEC); while (n < 0 && errno == EINTR);
    auto *c = CMSG_FIRSTHDR(&msg);
    if (n != 1 || byte != 'V' || (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) ||
        !c || c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_RIGHTS ||
        c->cmsg_len != CMSG_LEN(sizeof(int))) return -1;
    int fd;
    std::memcpy(&fd, CMSG_DATA(c), sizeof fd);
    return fd;
}

struct Pump {
    Receiver& rx;
    Video& video;
    NativeVideo& output;
    allplay::VehicleInputs &inputs;
#ifdef ALLPLAY_PARK_VIDEO
    allplay::ParkDisplay &park;
#endif
    allplay::TouchInput touch{};
    const bool pacing = pacingEnabled();
    allplay::VideoPacing pacer{};
    allplay::VideoMetrics metrics{};
    const bool nativeTags = pipeFlagEnabled("ALLPLAY_RAW_TIMING");
    const bool decoderTags = nativeTags && pipeFlagEnabled("ALLPLAY_RAW_DECODER");
    const bool codecTags = decoderTags && pipeFlagEnabled("ALLPLAY_RAW_CODEC");
    bool rawTiming = false;
    int64_t arrival = 0, outputStart = 0, pipeStart = 0;
    ViewAreas areas{};
    Canvas canvas{};
    std::string input{};
    unsigned layout = 1, rendering = 0;
    Page rendered = Page::Waiting;
    bool renderedSplit = false;
    uint64_t frame = 0, first = 0, written = 0;
    long long age = 0;
    Clock::time_point refresh{}, decoded{};
    bool measure = false;

    ~Pump() { touch.reset(rx); }

    // Sample only fully submitted, new decoder frames. Static picture refreshes
    // and layout redraws do not count. The compositor can still merge frames.
    Clock::time_point sampleStart{};
    uint64_t sampleFrame = 0, sampleWritten = 0, sampleProduced = 0;
    long long sampleAge = 0;
    void reportFrame(const NativeVideo::Timings* gpu) {
        const auto now = Clock::now();
        metrics.submit(arrival, micros(decoded), outputStart, micros(now), gpu, pipeStart);
        pacer.submitted(micros(now) - outputStart);
        ++written;
        age += std::chrono::duration_cast<std::chrono::microseconds>(now-decoded).count();
        const bool sampling = sampleStart != Clock::time_point{};
        if (sampling && now - sampleStart < 2s) return;
        // Frames may arrive while the pipe is blocked. Count those at decode
        // time and account for skips only once a newer picture is submitted.
        const auto produced = video.snapshot().number;
        if (sampling) {
            const double seconds = std::chrono::duration<double>(now-sampleStart).count();
            const auto sent = written - sampleWritten;
            const auto skipped = frame - sampleFrame - sent;
            const auto& stats = pacer.sample;
            std::fprintf(stderr, "AllPlay rates %.2fs decoded_fps=%.1f submitted_fps=%.1f "
                         "skipped=%llu mean_decode_to_submit_ms=%.2f path=%s "
                         "clock=%s pts_frames=%u paced_frames=%u mean_wait_ms=%.2f "
                         "max_wait_ms=%.2f touch_fast=%u mono_ms=%lld decoder_ahead=%llu\n",
                         seconds, (produced - sampleProduced) / seconds, sent / seconds,
                         (unsigned long long)skipped, (age-sampleAge) / (1000.0 * sent),
                         gpu ? "vaapi-pixmap" : "pipe",
                         !pacing ? "off" : pacer.synced(micros(now)) ? "present" : "software",
                         metrics.ptsFrames, stats.pacedFrames, stats.totalWait / (1000.0 * sent),
                         stats.maxWait / 1000.0, stats.touchFast, (long long)(micros(now) / 1000),
                         (unsigned long long)(produced - frame));
            metrics.finish(seconds, micros(now), stats);
        } else {
            metrics.finish(0, micros(now), pacer.sample);
        }
        pacer.sample = {};
        sampleStart = now;
        sampleProduced = produced;
        sampleFrame = frame;
        sampleWritten = written;
        sampleAge = age;
    }

    void event(const std::string& line) {
        char command[16], tail;
        int a, b;
        if (std::sscanf(line.c_str(), "%15s %d %d %c", command, &a, &b, &tail) != 3) return;
        const std::string_view action(command);
#ifdef ALLPLAY_PARK_VIDEO
        if (park.action(action, a, b)) return;
#endif
#ifdef ALLPLAY_RECEIVER_TOUCH_TEST
        // Simulate the same failed frame as a VA readback error on loopback.
        if (action == "test-fallback") { video.requestSoftware(video.snapshot().source); return; }
#endif
        if (action == "timing") {
            rawTiming = nativeTags && a == 1 && b == 0;
        } else if (action == "vblank") {
            if (pacing && a >= 0 && b >= 0 && b < 1000000)
                pacer.vblank(int64_t(a) * 1000000 + b, micros(Clock::now()));
        } else if (action == "surface" && a > 0 && b > 0) {
            pacer.detach();
            touch.reset(rx);
            ++layout;
            if (output.attach(a, b)) sampleStart = {};
        } else if ((action == "layout" && (a == CARPLAY_NARROW || a == CARPLAY_WIDE) &&
             (b == 0 || b == 1)) || action == "viewport") {
            touch.reset(rx);
            ++layout; // Also refresh immediately when a replacement view announces itself.
            if (action == "layout") {
                pacer.detach();
                output.detach();
            } else areas.viewport(a, b);
        } else {
            const bool pressed = touch.pressed();
            const auto before = micros(Clock::now());
            touch.input(rx, action, a, b);
            if (pressed || touch.pressed()) {
                const auto now = micros(Clock::now());
                metrics.hidSend.add(now - before);
                pacer.touch(now);
            }
        }
    }

    void detachView() {
        touch.reset(rx);
        output.detach();
        pacer.detach();
#ifdef ALLPLAY_PARK_VIDEO
        park.action("parkview", 0, 0);
#endif
        input.clear();
        rawTiming = measure = false;
        canvas.offset = canvas.bytes.size(); // Never resume a partial frame on a new stream.
        ++layout;
    }

    int run(bool service) {
        if (!service && fcntl(1, F_SETFL, fcntl(1, F_GETFL) | O_NONBLOCK) == -1) return 1;
        int peer = -1;
        auto logCheck = Clock::now();
        auto disconnect = [&] {
            if (peer >= 0) close(peer);
            peer = -1;
            detachView();
        };
        allplay::ReceiverStatus status;
        std::fprintf(stderr, "AllPlay video pacing=%s maxFPS=%d keyframes=on-demand\n",
                     pacing ? "on" : "off", nativeMaxFps);
        bool active = false;
        uint64_t source = 0;
        while (!stopping) {
            if (service && Clock::now() >= logCheck) {
                carplay_limit_log(CARPLAY_LOG_LIMIT);
                logCheck = Clock::now() + 1s;
            }
            inputs.poll(rx);
#ifdef ALLPLAY_PARK_VIDEO
            const bool parkedVideo = park.update();
#endif
            const bool connected = rx.sessionActive();
            const bool connecting = !connected && rx.connecting();
            status.update(connected, connecting);
            status.inputs(inputs.ready());
            auto pic = video.snapshot();
            if (active && !connected) {
                std::fprintf(stderr, "video decoded=%llu written=%llu mean_decode_to_submit_us=%lld\n",
                             (unsigned long long)(pic.number-first), (unsigned long long)written,
                             written ? age / (long long)written : 0);
                first = pic.number;
                written = age = 0;
                sampleStart = {};
                measure = false;
                ++layout;
            }
            active = connected;
            Page page = !active ? (connecting ? Page::Connecting : Page::Waiting) :
                        pic.error ? Page::Error : pic.frame ? Page::Video : Page::Connecting;
            const bool previousSplit = areas.active;
            areas.sync(rx, pic, page == Page::Video);
            const bool split = areas.active;
            if (source != pic.source || previousSplit != split) {
                source = pic.source;
                touch.reset(rx);
                ++layout;
            }
            if (page != Page::Video) touch.reset(rx);
            int64_t wake = 0;
            if ((!service || peer >= 0) && canvas.offset == canvas.bytes.size()) {
                const bool fresh = page == Page::Video && frame != pic.number;
                const bool redraw = rendered != page || rendering != layout;
                if (redraw) pacer.reset();
                if (pacing && fresh) {
                    wake = pacer.schedule(pic.number, micros(pic.decoded), pic.frame->pts,
                                          micros(Clock::now()), touch.pressed(), redraw);
                }
                if (!wake && (fresh || redraw || Clock::now() >= refresh)) {
                    if (page == Page::Video && (rendered != page || renderedSplit != split)) {
                        const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(
                            Clock::now() - areas.lastRequest).count();
                        std::fprintf(stderr, "AllPlay viewArea active=%dx%d decoded=%dx%d request_to_frame_ms=%lld\n",
                                     split ? splitContent.w : nativeContent.w,
                                     split ? splitContent.h : nativeContent.h,
                                     pic.frame->width, pic.frame->height,
                                     areas.lastRequest != Clock::time_point{} && areas.sent == split
                                         ? (long long)elapsed : -1LL);
#ifdef ALLPLAY_PARK_VIDEO
                        std::fprintf(stderr, "[ParkVideo] view_area=%s active=%dx%d projection=%dx%d\n",
                                     split ? "split" : "full", split ? splitContent.w : nativeContent.w,
                                     split ? splitContent.h : nativeContent.h, pic.frame->width, pic.frame->height);
#endif
                    }
                    renderedSplit = split;
                    if (fresh) {
                        frame = pic.number;
                        decoded = pic.decoded;
                        arrival = allplay::FfmpegVideoDecoder::arrivalUs(pic.frame.get());
                        if (pic.frame->pts >= 0) ++metrics.ptsFrames;
                        outputStart = micros(Clock::now());
                    }
                    measure = fresh;
                    rendering = layout;
                    rendered = page;
                    refresh = Clock::now() + 2s; // Heartbeat on static video and waiting pages.
                    const bool hardware = page == Page::Video && pic.frame->format == AV_PIX_FMT_VAAPI;
                    NativeVideo::Timings timings{};
                    if (hardware && output.present(pic.frame.get(), fresh, split, arrival, &timings, pic.codec)) {
                        touch.image = nativeContent;
                        if (fresh) reportFrame(&timings);
                        measure = false;
                    } else {
                        if (hardware) pacer.detach();
                        // Use a complete raw frame until the viewer publishes its pixmap.
                        if (hardware) {
                            pic.frame = NativeVideo::download(pic.frame.get());
                            if (!pic.frame) {
                                std::fputs("VAAPI readback failed, requesting software decode\n", stderr);
                                video.requestSoftware(pic.source);
                                measure = false;
                                continue;
                            }
                        }
                        uint32_t flags = nativeTags && page != Page::Video ? CARPLAY_STATUS_FRAME :
                                         rawTiming ? carplay_raw_timing(fresh, arrival) : 0;
                        if (decoderTags && page == Page::Video) {
                            flags |= hardware ? CARPLAY_DECODE_HARDWARE : CARPLAY_DECODE_SOFTWARE;
                            if (codecTags) flags |= pic.codec;
                        }
                        if (!canvas.render(page, pic.frame.get(), split, flags)) {
                            std::fputs("Cannot render AllPlay frame\n", stderr);
                            return 1;
                        }
                        pipeStart = micros(Clock::now());
                    }
                }
            }

            // Never replace a partly written frame. Keep consuming input while the
            // pipe is full, and pick up only the newest AVFrame at the next boundary.
            pollfd fds[] = {{service ? peer : 0, POLLIN, 0}, {video.ready, POLLIN, 0},
                            {service ? peer : 1, short(canvas.offset < canvas.bytes.size() ? POLLOUT : 0), 0},
                            {service ? STDIN_FILENO : -1, POLLIN, 0}};
            // A frame deadline only shortens the existing poll. HID always
            // wakes it, and a new decode replaces the pending picture.
            int64_t wait = wake ? std::max<int64_t>(0, wake - micros(Clock::now())) : 50000;
#ifdef ALLPLAY_PARK_VIDEO
            if (parkedVideo) wait = std::min<int64_t>(wait, 8000);
#endif
            const timespec timeout{0, long(wait * 1000)};
            if (ppoll(fds, 4, &timeout, nullptr) < 0) {
                if (errno == EINTR) continue;
                return 1;
            }
            if (fds[3].revents) {
                disconnect();
                peer = receiveView();
                if (peer < 0) break;
                continue;
            }
            if (service && (fds[0].revents & (POLLERR | POLLHUP | POLLNVAL))) {
                disconnect();
                continue;
            }
            if (fds[0].revents) {
                char buf[1024];
                ssize_t n = read(fds[0].fd, buf, sizeof buf);
                if (n < 0 && errno == EINTR) continue;
                if (service && n <= 0) { disconnect(); continue; }
                if (n <= 0) break;
                input.append(buf, size_t(n));
                size_t end;
                while ((end = input.find('\n')) != std::string::npos) {
                    event(input.substr(0, end));
                    input.erase(0, end+1);
                }
                if (input.size() > 128) return 1;
            }
            if (fds[1].revents) {
                eventfd_t count;
                eventfd_read(video.ready, &count);
            }
            if (fds[2].revents & (POLLERR | POLLHUP | POLLNVAL)) return 1;
            if (!(fds[2].revents & POLLOUT)) continue;
            auto *data = canvas.bytes.data() + canvas.offset;
            size_t left = canvas.bytes.size() - canvas.offset;
            ssize_t n = service ? send(peer, data, left, MSG_DONTWAIT | MSG_NOSIGNAL)
                                : write(STDOUT_FILENO, data, left);
            if (n < 0 && (errno == EAGAIN || errno == EINTR)) continue;
            if (service && n <= 0) { disconnect(); continue; }
            if (n <= 0) return 1;
            canvas.offset += size_t(n);
            if (canvas.offset == canvas.bytes.size()) {
                if (rendering == layout && rendered == page) touch.image = canvas.image;
                if (measure) reportFrame(nullptr);
            }
        }
        if (peer >= 0) close(peer);
        return 0;
    }
};

int receive([[maybe_unused]] const char* state, bool service) {
    NativeVideo output(nativeContent.w, nativeContent.h);
    Video video(output);
    if (!output.device()) std::fputs("AllPlay video: using software decoder\n", stderr);
    allplay::VehicleInputs inputs;
    auto audio = makeAudioOutput("mediaserver", "app_out_announcement", true, &inputs.prompt);
    if (video.ready < 0) { perror("eventfd"); return 1; }
    core::airplay::ReceiverConfig cfg;
    cfg.name = ALLPLAY_RECEIVER_NAME;
#ifdef ALLPLAY_RECEIVER_TOUCH_TEST
    cfg.ifname = "lo";
    cfg.bindAddr = "::ffff:127.0.0.1";
    cfg.port = 0;
    cfg.mfiDir.clear();
    cfg.stateDir = state;
#else
    // An explicit wildcard skips the startup IPv4 lookup. The native listener
    // checks each control connection against rootd's current hotspot instead.
    cfg.bindAddr = "::";
    cfg.port = ALLPLAY_AIRPLAY_PORT;
    // Rootd owns both the chip and the optional file identity. Keep the
    // channel alive for the receiver, including the in-session iAP link.
    auto identity = allplay::connectMfiChannel();
    cfg.mfiDir.clear();
    cfg.mfiIdentity = identity.get();
    if (!identity) std::fputs("AllPlay MFi unavailable, CarPlay cannot authenticate\n", stderr);
    cfg.stateDir = "/tmp/allplay-tesla/phone-state";
    // Read rootd's current selection for each /info, including after a radio reset.
    cfg.readBtMac = [] {
        char address[18];
        return allplay_read_address(ADAPTER_ADDRESS_PATH, address) ? std::string(address) : std::string{};
    };
#endif
    cfg.enableAvahi = false;
    cfg.video = &video;
    cfg.audio = audio.get();
    const char* mic = std::getenv("ALLPLAY_MIC");
    if (!mic || !std::strcmp(mic, "on")) cfg.makeInput = makeMicrophone;
    std::fprintf(stderr, "AllPlay microphone=%s\n", cfg.makeInput ? "on-request" : "off");
    cfg.width = nativeContent.w;
    cfg.height = nativeContent.h;
    cfg.splitWidth = splitContent.w;
    cfg.splitHeight = splitContent.h;
    const int dpi = displayDpi();
    cfg.widthMm = millimetres(cfg.width, dpi);
    cfg.heightMm = millimetres(cfg.height, dpi);
    cfg.fps = nativeMaxFps;
#ifdef ALLPLAY_PARK_VIDEO
    auto player = std::make_shared<allplay::ParkPlayer>(output.device(), video.ready);
    player->createProxy = allplay::ParkProxy::create;
    std::fprintf(stderr, "[ParkVideo] v28.2 enabled=1 park_required=1 dlna=1 vaapi_device=%d diagnostics=1 params_diag=1 caps_diag=1 status_diag=1\n",
                 int(output.device() != nullptr));
    cfg.parkVideo = player;
#endif
    inputs.configure(cfg);
#ifdef ALLPLAY_PARK_VIDEO
    // Vehicle and display controls operate on the active item of either source.
    allplay::ParkRoutes routes(player);
    cfg.parkVideo = routes.airplay;
#endif
    Receiver rx;
    std::string err;
    if (!rx.start(cfg, allplay::posix::makePlatformServices(), &err)) {
        std::fprintf(stderr, "AllPlay startup failed: %s\n", err.c_str());
        return 1;
    }
    // Upstream retries on higher ports. rootd advertises the configured port.
    if (cfg.port && rx.port() != cfg.port) {
        std::fprintf(stderr, "AllPlay RTSP port %u unavailable\n", unsigned(cfg.port));
        return 1;
    }
    std::fprintf(stderr, "AllPlay display=%dx%d maxFPS=%d physical=%ux%umm dpi=%d split=%dx%d visible=%dx%d\n",
                 cfg.width, cfg.height, cfg.fps, cfg.widthMm, cfg.heightMm, dpi,
                 cfg.splitWidth, cfg.splitHeight, CARPLAY_NARROW, CARPLAY_HEIGHT);
#ifndef ALLPLAY_RECEIVER_TOUCH_TEST
    recoverMediaRoute();
#endif
#ifdef ALLPLAY_PARK_VIDEO
    std::fprintf(stderr, "[ParkVideo] discovery=iap2 bonjour=%d port=%u screen=%dx%d maxFPS=%d "
                 "physical_mm=%ux%u split=%dx%d\n", int(cfg.enableAvahi), unsigned(rx.port()),
                 cfg.width, cfg.height, cfg.fps, cfg.widthMm, cfg.heightMm, cfg.splitWidth, cfg.splitHeight);
    allplay::ParkDisplay park(player, inputs, output);
    allplay::DlnaService dlna(rx, *player, *routes.dlna);
    Pump pump{rx, video, output, inputs, park};
#else
    Pump pump{rx, video, output, inputs};
#endif
    return pump.run(service);
}
} // namespace

int main(int argc, char** argv) {
    if (argc == 2 && !std::strcmp(argv[1], "--check-audio")) return checkMediaOutput();
    if (argc == 2 && !std::strcmp(argv[1], "--check")) {
        // No network, display, identity, or audio device access.
        std::printf("avcodec=%u swscale=%u cairo=%s\n", avcodec_version(), swscale_version(),
                    cairo_version_string());
        return avcodec_find_decoder(AV_CODEC_ID_H264) && avcodec_find_decoder(AV_CODEC_ID_AAC) ? 0 : 1;
    }
    bool service = argc == 2 && !std::strcmp(argv[1], "--service");
    if (argc != 1 && !service) return 2;
    std::signal(SIGPIPE, SIG_IGN);
    std::signal(SIGTERM, stop);
    std::signal(SIGINT, stop);
#ifdef ALLPLAY_RECEIVER_TOUCH_TEST
    char dir[] = "/tmp/allplay-lab-XXXXXX";
    if (!mkdtemp(dir)) { perror("mkdtemp"); return 1; }
    int result = receive(dir, service);
    std::error_code error;
    std::filesystem::remove_all(dir, error);
    if (error) std::fprintf(stderr, "Cannot clean test state: %s\n", error.message().c_str());
    return result;
#else
    return receive(nullptr, service);
#endif
}
