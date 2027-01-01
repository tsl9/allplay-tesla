// Native X11 video surface for a separate receiver. No QtCar or phone protocol dependency.
#define _POSIX_C_SOURCE 200809L
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <X11/Xutil.h>
#include <X11/extensions/Xrender.h>
#include <X11/keysym.h>
#include <cairo-xlib.h>
#include <cairo-xlib-xrender.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#define CARPLAY_CONTROLS_CAIRO
#include "carplay_controls.h"
#include "layout_preferences.h"
#include "park_channel.h"
#include "settings.h"
#include "view_stats.h"
#ifdef ALLPLAY_PRESENT_CLOCK
#include "present_clock.h"
#endif

enum { DOWN = ALLPLAY_DOWN, MOVE = ALLPLAY_MOVE, UP = ALLPLAY_UP, CANCEL = ALLPLAY_CANCEL };
enum { NARROW = CARPLAY_NARROW, WIDE = CARPLAY_WIDE, BESIDE_PANEL = 1816,
       VIDEO_H = CARPLAY_HEIGHT, WIDE_H = CARPLAY_WIDE_HEIGHT,
       SYSTEM_BAR = CARPLAY_SYSTEM_BAR, VIEWPORT_H = 1040,
       LEGACY_CROP = 40, LEGACY_CONTENT_H = VIDEO_H - 2 * LEGACY_CROP,
       PRESS_WAIT_MS = 1500, AREA_WAIT_MS = 650, HOST_WAIT_MS = 200 };
enum { EXPAND = 1, SHRINK, TOGGLE_LOCK, VIEWER_READY, SHOW_SIDE_PANEL };
typedef struct { int w, h; } Size;
typedef struct { int x, y, w, h; } Rect;
typedef struct { bool pressed; int x, y; } Finger;
typedef struct {
    Picture picture, underlay;
    int64_t next;
    HudSeries series;
    CarplayDecoder decoder;
    CarplayCodec codec;
} StatsHud;

typedef struct {
    Pixmap frame;
    Atom atom;
    int64_t deadline, next, controls_until;
    int mode, pressed, position, duration;
} ParkOverlay;

typedef struct {
    Display *d;
    Window win;
    Pixmap frame;
    Picture source, target, back;
    XImage *image;
    GC gc;
    Size video, window;
    Rect fit, host;
    double inverse_y;
    bool demo, ready, mapped, trace;
    Finger fingers[2];
    int preview_x, preview_y;
    bool tagged, dynamic, locked, qtcar_native, allplay, compact;
    bool saw_compact, direct_video, await_remap_frame;
    enum { SWAP_IDLE, SWAP_PRESSED, SWAP_WAIT_VIDEO, SWAP_WAIT_HOST } swap;
    int64_t area_deadline;
    int64_t restore_row_at, layer_since;
    unsigned long row_request;
    int source_crop;
    AllPlaySettings settings;
    SettingsAction settings_action;
    bool settings_scrolled;
    Picture overlay;
    ViewStats stats;
    CarplayDecoder decoder;
    CarplayCodec codec;
    StatsHud hud;
    ParkOverlay park;
    bool pacing_off;
    Atom layout_atom, request_atom, touch_atom, restore_atom, fixed_size_atom, geofence_atom;
    Atom ota_atom, ota_status_atom;
    int64_t next_ota_read;
    unsigned long ota_report[3];
    enum { NO_CONTROL, HANDLE, LOCK, EDGE } control;
    int start_x, start_y;
    int heartbeat;
    time_t last_report;
#ifdef ALLPLAY_PRESENT_CLOCK
    PresentClock clock;
#endif
} View;

// In --layout mode the four-byte width tag also determines the native height.
static int frame_width(int viewport_width) {
    return viewport_width == BESIDE_PANEL ? WIDE : viewport_width;
}

static size_t frame_bytes(const View *v, int width) {
    return (size_t)width * carplay_frame_height(width, v->qtcar_native) * 4;
}

// Display the top-left 1180x1020 of the phone's larger split area at 1:1.
// Its extra right and bottom margins stay outside the window.
static Rect source_area(const View *v) {
    if (v->compact) return (Rect){0, 0, NARROW, VIDEO_H};
    return (Rect){0, v->source_crop, v->video.w, v->video.h - 2 * v->source_crop};
}

static bool parse_size(const char *s, Size *out) {
    char tail;
    return sscanf(s, "%4dx%4d%c", &out->w, &out->h, &tail) == 2 &&
           out->w >= 1 && out->w <= 4096 && out->h >= 1 && out->h <= 4096;
}

static bool parse_rect(const char *s, Rect *out) {
    char tail;
    return sscanf(s, "%4dx%4d+%5d+%5d%c", &out->w, &out->h, &out->x, &out->y, &tail) == 4 &&
           out->w > 0 && out->h > 0 && out->x >= 0 && out->y >= 0 &&
           out->x + out->w <= 32768 && out->y + out->h <= 32768;
}

static bool parse_parent(const char *s, Window *out) {
    char *end;
    errno = 0;
    unsigned long id = strtoul(s, &end, 0);
    if (errno || *end || !id || id > 0xffffffffUL) return false;
    *out = id;
    return true;
}

// Use one rectangle for both presentation and the inverse input transform.
static Rect fit_rect(Size src, Size dst) {
    int w = dst.w, h = dst.h;
    if (w * src.h <= h * src.w)
        h = (w * src.h + src.w / 2) / src.w;
    else
        w = (h * src.w + src.h / 2) / src.h;
    if (!w) w = 1;
    if (!h) h = 1;
    return (Rect){(dst.w - w) / 2, (dst.h - h) / 2, w, h};
}

// Native QtCar maximizes the window behind the system bar. Keep the X11 surface at
// the host size, but fit video and controls above the overlaid 100 rows.
static int content_height(const View *v) {
    if (v->qtcar_native && v->window.w == WIDE && v->window.h == WIDE_H)
        return WIDE_H - SYSTEM_BAR;
    if (v->dynamic && v->video.w == WIDE && v->window.h != VIEWPORT_H)
        return v->window.h * (WIDE_H - SYSTEM_BAR) / WIDE_H;
    return v->window.h;
}

// Cache the toolbar or page on the X server. Never paint onto the shared VAAPI
// pixmap, which continues to receive frames while settings are open.
static void update_overlay(View *v) {
    if (!v->allplay) return;
    if (v->overlay) XRenderFreePicture(v->d, v->overlay);
    settings_place(&v->settings, v->qtcar_native, v->window.w, content_height(v),
                   v->fit.x, v->fit.y, v->fit.h);
    int w = v->settings.open ? v->window.w : v->settings.bar.w;
    int h = v->settings.open ? content_height(v) : v->settings.bar.h;
    Display *d = v->d;
    XRenderPictFormat *fmt = XRenderFindStandardFormat(d, PictStandardARGB32);
    if (!fmt) {
        fputs("AllPlay settings require XRender ARGB32\n", stderr);
        settings_clear_hotspot_info(&v->settings);
        v->allplay = v->settings.open = false;
        v->overlay = None;
        return;
    }
    Pixmap pix = XCreatePixmap(d, v->win, w, h, fmt->depth);
    cairo_surface_t *surface = cairo_xlib_surface_create_with_xrender_format(
        d, pix, DefaultScreenOfDisplay(d), fmt, w, h);
    cairo_t *c = cairo_create(surface);
    settings_draw(c, &v->settings, w, h);
    cairo_status_t status = cairo_status(c);
    cairo_destroy(c);
    cairo_surface_destroy(surface);
    if (status == CAIRO_STATUS_SUCCESS) {
        v->overlay = XRenderCreatePicture(d, pix, fmt, 0, NULL);
    } else {
        fprintf(stderr, "AllPlay settings unavailable: %s\n", cairo_status_to_string(status));
        settings_clear_hotspot_info(&v->settings);
        v->allplay = v->settings.open = false;
        v->overlay = None;
    }
    XFreePixmap(d, pix);
}

// When magnifying, align the outer pixel centers. Otherwise bilinear
// sampling blends in padding above and below, and black outside the pixmap.
static void fit_native_axis(XTransform *t, int axis, int src, int dst) {
    if (dst <= src) return;
    XFixed step = XDoubleToFixed((double)(src - 1) / (dst - 1));
    t->matrix[axis][axis] = step;
    t->matrix[axis][2] += (XDoubleToFixed(1) - step + 1) / 2;
}

static Picture rgb_picture(const View *v, int w, int h) {
    Display *d = v->d;
    XRenderPictFormat *fmt = XRenderFindVisualFormat(d, DefaultVisual(d, DefaultScreen(d)));
    Pixmap pix = XCreatePixmap(d, v->win, w, h, fmt->depth);
    Picture picture = XRenderCreatePicture(d, pix, fmt, 0, NULL);
    XFreePixmap(d, pix);
    return picture;
}

static void layout(View *v, Size size, bool resize) {
    if (v->allplay && (!v->back || size.w != v->window.w || size.h != v->window.h)) {
        if (v->back) XRenderFreePicture(v->d, v->back);
        v->back = rgb_picture(v, size.w, size.h);
    }
    v->window = size;
    Rect src = source_area(v);
    Size content = {src.w, src.h};
    Rect r = v->dynamic ? (Rect){0, 0, size.w, size.h}
                        : fit_rect(content, (Size){size.w, content_height(v)});
    if (v->source_crop && size.w == NARROW && size.h == VIDEO_H)
        r = (Rect){0, 0, size.w, size.h}; // Legacy stream in a headerless window.
    // Preserve the entire phone image between the native status bar and
    // dock. Only the vertical axis needs scaling. A split frame awaiting
    // replacement must still use its own fit and inverse touch transform.
    if (v->qtcar_native && size.w == WIDE && size.h == VIEWPORT_H &&
        content.w == WIDE && content.h == CARPLAY_NATIVE_WIDE_HEIGHT)
        r = (Rect){0, 0, size.w, size.h};
    // Only the 6.5 demo sends a padded 1180-row frame.
    bool wide = v->dynamic && v->video.w == WIDE && size.h == VIEWPORT_H;
    bool panel = wide && size.w == BESIDE_PANEL;
    if (panel) {
        // Fit only the usable rows. Round the destination bounds to whole
        // pixels but use the exact horizontal scale on both axes.
        r = fit_rect((Size){WIDE, WIDE_H - SYSTEM_BAR}, size);
    } else if (wide && size.w == WIDE) {
        // XRender clips the unscaled frame to the destination window. Keep
        // source rows 20..1059, centered above the temporary system bar.
        r.y = -(WIDE_H - SYSTEM_BAR - VIEWPORT_H) / 2;
        r.h = WIDE_H;
    }
    v->fit = r;
    const double inverse_x = (double)content.w / r.w;
    v->inverse_y = panel ? inverse_x : (double)content.h / r.h;
    XTransform t = {{{XDoubleToFixed(inverse_x), 0, 0},
                     {0, XDoubleToFixed(v->inverse_y), 0},
                     {0, 0, XDoubleToFixed(1)}}};
    if (v->qtcar_native) {
        t.matrix[0][2] = XDoubleToFixed(src.x);
        t.matrix[1][2] = XDoubleToFixed(src.y);
        fit_native_axis(&t, 0, content.w, r.w);
        fit_native_axis(&t, 1, content.h, r.h);
    }
    XRenderSetPictureTransform(v->d, v->source, &t);
    update_overlay(v);
    // Keep the old window intact while preparing the overlay and transform.
    if (resize) XResizeWindow(v->d, v->win, size.w, size.h);
    if (!v->allplay || v->settings.open || v->park.mode) XClearWindow(v->d, v->win);
}

// Change the exposed margins and the toolbar together, only at a complete
// frame boundary. Leave the shared video pixmap and its transform untouched.
static void status_page(View *v, bool active) {
    if (v->settings.status_page == active) return;
    v->settings.status_page = active;
    XSetWindowBackground(v->d, v->win, active ? 0xffffff : 0);
    if (!v->settings.open) update_overlay(v);
    if (!v->allplay) XClearWindow(v->d, v->win);
}

// QtCar can sample the redirected window after any damage notification.
// Only publish a region once its video, background and overlays are complete.
static void submit_region(const View *v, int x, int y, int w, int h) {
    XRenderComposite(v->d, PictOpSrc, v->back, None, v->target, x, y, 0, 0, x, y, w, h);
}

static void fill_background(const View *v, int x, int y, int w, int h) {
    if (w <= 0 || h <= 0) return;
    unsigned short level = v->settings.status_page ? 0xffff : 0;
    XRenderColor color = {level, level, level, 0xffff};
    XRenderFillRectangle(v->d, PictOpSrc, v->back, &color, x, y, w, h);
}

static void compose_toolbar(const View *v) {
    const SettingsBar bar = v->settings.bar;
    XRenderComposite(v->d, PictOpOver, v->overlay, None, v->back,
                     0, 0, 0, 0, bar.x, bar.y, bar.w, bar.h);
}

enum { HUD_DECODER, HUD_CODEC, HUD_ROW_COUNT };
enum { HUD_WIDTH = 272, HUD_MARGIN = 14, HUD_CHART_HEIGHT = 104, HUD_ROW_HEIGHT = 30,
       HUD_HEIGHT = HUD_CHART_HEIGHT + HUD_ROW_COUNT * HUD_ROW_HEIGHT };

static bool hud_visible(const View *v) {
    return !v->park.mode && v->settings.show_stats && v->allplay && v->mapped && v->ready &&
           !v->area_deadline && !v->swap && !v->settings.open && !v->await_remap_frame &&
           v->window.w >= HUD_WIDTH + 2 * HUD_MARGIN && content_height(v) >= HUD_HEIGHT + 2 * HUD_MARGIN;
}

static void hud_label(cairo_t *c, int x, int y, const char *text, int size, bool right) {
    cairo_select_font_face(c, "Noto Sans CJK SC", CAIRO_FONT_SLANT_NORMAL,
                           size > 18 ? CAIRO_FONT_WEIGHT_BOLD : CAIRO_FONT_WEIGHT_NORMAL);
    cairo_set_font_size(c, size);
    if (right) {
        cairo_text_extents_t ext;
        cairo_text_extents(c, text, &ext);
        x -= (int)(ext.x_advance + 0.5);
    }
    cairo_move_to(c, x, y);
    cairo_set_source_rgb(c, 1, 1, 1);
    cairo_show_text(c, text);
    cairo_new_path(c);
}

// Keep the cached surface at its maximum size. The visible panel grows by
// one row for each available detail below the two charts.
static void hud_panel(cairo_t *c, CarplayDecoder decoder, CarplayCodec codec) {
    const struct { const char *label, *value; } rows[HUD_ROW_COUNT] = {
        [HUD_DECODER] = {"解码方式", decoder == CARPLAY_DECODE_HARDWARE ? "硬件解码" :
                                   decoder == CARPLAY_DECODE_SOFTWARE ? "软件解码" : NULL},
        [HUD_CODEC] = {"视频编码", codec == CARPLAY_CODEC_H264 ? "H.264" :
                                  codec == CARPLAY_CODEC_HEVC ? "H.265" : NULL},
    };
    int height = HUD_CHART_HEIGHT;
    for (int i = 0; i < HUD_ROW_COUNT; ++i)
        if (rows[i].value) height += HUD_ROW_HEIGHT;
    carplay_rounded(c, HUD_WIDTH / 2., height / 2., HUD_WIDTH - 1, height - 1, 16);
    cairo_set_source_rgba(c, 0, 0, 0, .56);
    cairo_fill_preserve(c);
    cairo_set_line_width(c, 1);
    cairo_set_source_rgba(c, 1, 1, 1, .3);
    cairo_stroke(c);

    int y = HUD_CHART_HEIGHT;
    for (int i = 0; i < HUD_ROW_COUNT; ++i) {
        if (!rows[i].value) continue;
        cairo_move_to(c, 16, y - 3.5);
        cairo_line_to(c, HUD_WIDTH - 16, y - 3.5);
        cairo_set_source_rgba(c, 1, 1, 1, .24);
        cairo_stroke(c);
        hud_label(c, 16, y + 18, rows[i].label, 16, false);
        hud_label(c, HUD_WIDTH - 16, y + 18, rows[i].value, 17, true);
        y += HUD_ROW_HEIGHT;
    }
}

static void hud_stroke(cairo_t *c, double width, double opacity) {
    cairo_set_line_width(c, width);
    cairo_set_source_rgba(c, 1, 1, 1, opacity);
    cairo_stroke(c);
}

// Both plots use the same 20 half-second buckets. Leave gaps for missing
// latency samples.
static void hud_plot(cairo_t *c, int left, const int *values, bool delay) {
    const int x0 = left + 28, x1 = left + 123, top = 46, bottom = 76;
    int maximum = delay ? 200 : 60;
    for (int i = 0; i < HUD_BINS; ++i) {
        if (delay) {
            while (values[i] > maximum) maximum *= 2;
        } else if (values[i] > maximum) maximum = (values[i] + 9) / 10 * 10;
    }
    char label[16];
    snprintf(label, sizeof label, "%d", delay ? maximum / 10 : maximum);
    hud_label(c, x0 - 5, top + 4, label, 12, true);
    hud_label(c, x0 - 5, bottom + 4, "0", 12, true);
    hud_label(c, x0 - 2, 94, "−10s", 12, false);
    hud_label(c, x1 + 1, 94, "0s", 12, true);
    cairo_set_line_cap(c, CAIRO_LINE_CAP_ROUND);
    for (int y = top; y <= bottom; y += bottom - top) {
        cairo_move_to(c, x0, y);
        cairo_line_to(c, x1, y);
    }
    hud_stroke(c, 1, .45);
    for (int i = 0; i < HUD_BINS; ++i) {
        if (values[i] < 0) continue;
        const double x = x0 + (x1 - x0) * i / (double)(HUD_BINS - 1);
        const double y = bottom - (bottom - top) * (double)values[i] / maximum;
        if (!i || values[i-1] < 0) cairo_move_to(c, x, y);
        cairo_line_to(c, x, y); // A single point uses the round line cap.
    }
    hud_stroke(c, 2, 1);
}

// Cache a small server-side picture like the toolbar. This never changes
// the phone's shared pixmap or creates a window that can intercept input.
static bool update_hud(View *v, int64_t now) {
    StatsHud *h = &v->hud;
    h->next = now + HUD_BUCKET_US;
    HudSeries series;
    view_stats_read(&v->stats, now, &series);
    if (h->picture && h->decoder == v->decoder && h->codec == v->codec &&
        !memcmp(&h->series, &series, sizeof series))
        return false;
    const int fps = series.fps, tenths = series.tenths;
    XRenderPictFormat *fmt = XRenderFindStandardFormat(v->d, PictStandardARGB32);
    if (!fmt) return false;
    Pixmap pix = XCreatePixmap(v->d, v->win, HUD_WIDTH, HUD_HEIGHT, fmt->depth);
    cairo_surface_t *surface = cairo_xlib_surface_create_with_xrender_format(
        v->d, pix, DefaultScreenOfDisplay(v->d), fmt, HUD_WIDTH, HUD_HEIGHT);
    cairo_t *c = cairo_create(surface);
    cairo_set_operator(c, CAIRO_OPERATOR_CLEAR);
    cairo_paint(c);
    cairo_set_operator(c, CAIRO_OPERATOR_OVER);
    hud_panel(c, v->decoder, v->codec);
    char rate[16] = "—", delay[16] = "—";
    if (fps >= 0) snprintf(rate, sizeof rate, "%d", fps);
    if (tenths >= 1000) snprintf(delay, sizeof delay, "%d", (tenths + 5) / 10);
    else if (tenths >= 0) snprintf(delay, sizeof delay, "%d.%d", tenths / 10, tenths % 10);
    hud_label(c, 63, 29, rate, 21, true);
    hud_label(c, 70, 29, "FPS", 16, false);
    hud_label(c, 212, 29, delay, 21, true);
    hud_label(c, 219, 29, "ms", 16, false);
    hud_plot(c, 3, series.rates, false);
    hud_plot(c, 141, series.delays, true);
    cairo_status_t status = cairo_status(c);
    cairo_destroy(c);
    cairo_surface_destroy(surface);
    if (status == CAIRO_STATUS_SUCCESS) {
        if (h->picture) XRenderFreePicture(v->d, h->picture);
        h->picture = XRenderCreatePicture(v->d, pix, fmt, 0, NULL);
        h->series = series;
        h->decoder = v->decoder;
        h->codec = v->codec;
    }
    XFreePixmap(v->d, pix);
    return status == CAIRO_STATUS_SUCCESS;
}

static void present_hud(View *v, bool full) {
    if (!hud_visible(v)) return;
    int64_t now = view_time_us();
    bool changed = (v->hud.decoder != v->decoder || v->hud.codec != v->codec ||
                    now >= v->hud.next) && update_hud(v, now);
    if (!v->hud.picture || (!changed && !full)) return;
    // Keep a small clean crop on the X server. Timer updates must erase the
    // previous glyphs without reading the VA pixmap while it is being reused.
    const int x = v->window.w - HUD_WIDTH - HUD_MARGIN;
    if (!v->hud.underlay) {
        if (!full) return;
        v->hud.underlay = rgb_picture(v, HUD_WIDTH, HUD_HEIGHT);
    }
    if (full)
        XRenderComposite(v->d, PictOpSrc, v->back, None, v->hud.underlay,
                         x, HUD_MARGIN, 0, 0, 0, 0, HUD_WIDTH, HUD_HEIGHT);
    else
        XRenderComposite(v->d, PictOpSrc, v->hud.underlay, None, v->back,
                         0, 0, 0, 0, x, HUD_MARGIN, HUD_WIDTH, HUD_HEIGHT);
    XRenderComposite(v->d, PictOpOver, v->hud.picture, None, v->back,
                     0, 0, 0, 0, x, HUD_MARGIN, HUD_WIDTH, HUD_HEIGHT);
    if (!full) submit_region(v, x, HUD_MARGIN, HUD_WIDTH, HUD_HEIGHT);
}

static bool park_is_visible(const View *v);
static void park_present(View *v);

static void present(View *v) {
    // The receiver may already be writing the next area into its shared
    // pixmap. Preserve the composited window, even on Expose, until notified.
    if (!v->ready || !v->mapped || v->area_deadline || v->swap) return;
    if (v->settings.open) {
        XRenderComposite(v->d, PictOpSrc, v->overlay, None, v->target,
                         0, 0, 0, 0, 0, 0, v->window.w, content_height(v));
        return;
    }
    if (park_is_visible(v)) { park_present(v); return; }
    if (v->await_remap_frame) return;
    Rect r = v->fit;
    XRenderComposite(v->d, PictOpSrc, v->source, None, v->allplay ? v->back : v->target,
                     0, 0, 0, 0, r.x, r.y, r.w, r.h);
    if (v->allplay) {
        // Reset only the margins. The video already replaced everything inside r.
        const int w = v->window.w, h = v->window.h;
        fill_background(v, 0, 0, w, r.y);
        fill_background(v, 0, r.y + r.h, w, h - r.y - r.h);
        fill_background(v, 0, r.y, r.x, r.h);
        fill_background(v, r.x + r.w, r.y, w - r.x - r.w, r.h);
        compose_toolbar(v);
        present_hud(v, true);
        submit_region(v, 0, 0, w, h);
    }
    if (v->layer_since && !v->restore_row_at) {
        XFlush(v->d);
        fprintf(stderr, "[AllPlayLayer] viewer=submit xid=%lu size=%dx%d compact=%d "
                "direct=%d elapsed_ms=%lld\n", v->win, v->window.w, v->window.h,
                v->compact, v->direct_video, (long long)(view_time_us()/1000 - v->layer_since));
        v->layer_since = 0;
    }
}

// Calibration chart in source coordinates. A press adds a crosshair.
static void chart(View *v) {
    const unsigned long colors[] = {0x3196ff, 0x36d6b2, 0xf9c65a, 0xff6d68};
    Display *d = v->d;
    int w = v->video.w, h = v->video.h;
    XSetForeground(d, v->gc, 0x101a27);
    XFillRectangle(d, v->frame, v->gc, 0, 0, w, h);
    XSetForeground(d, v->gc, 0x25394b);
    for (int x = 0; x < w; x += 80) XDrawLine(d, v->frame, v->gc, x, 0, x, h);
    for (int y = 0; y < h; y += 80) XDrawLine(d, v->frame, v->gc, 0, y, w, y);
    for (int i = 0; i < 4; ++i) {
        int x = (i & 1) ? w - 60 : 60, y = (i & 2) ? h - 60 : 60;
        XSetForeground(d, v->gc, colors[i]);
        XFillArc(d, v->frame, v->gc, x - 28, y - 28, 56, 56, 0, 360 * 64);
    }
    XSetForeground(d, v->gc, 0xe5f0ff);
    XDrawArc(d, v->frame, v->gc, w/2 - 100, h/2 - 100, 200, 200, 0, 360 * 64);
    if (v->fingers[0].pressed) {
        XDrawLine(d, v->frame, v->gc, 0, v->fingers[0].y, w, v->fingers[0].y);
        XDrawLine(d, v->frame, v->gc, v->fingers[0].x, 0, v->fingers[0].x, h);
    }
    v->ready = true;
    present(v);
}

static int64_t monotonic_ms(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

// The settings process and the host UI can have different views of /run.
// Keep this independent of whether the advanced settings page is visible.
static void publish_ota_switch(View *v, int *timeout) {
    if (!v->ota_atom) return;
    int64_t now = monotonic_ms();
    if (now >= v->next_ota_read) {
        v->next_ota_read = now + 400;
        RootdState s;
        bool enabled = rootd_state_read(getenv("ALLPLAY_ROOTD_STATE"), &s) && s.va_block == 1;
        unsigned long report[] = {v->win, enabled, enabled ? allplay_boot_seconds() : 0};
        if (memcmp(report, v->ota_report, sizeof report)) {
            memcpy(v->ota_report, report, sizeof report);
            XChangeProperty(v->d, DefaultRootWindow(v->d), v->ota_atom, XA_CARDINAL, 32,
                            PropModeReplace, (unsigned char *)report, 3);
        }
    }
    int wait = (int)(v->next_ota_read - now);
    if (*timeout < 0 || wait < *timeout) *timeout = wait;
}

static void log_ota_status(View *v) {
    unsigned long status[5];
    static const char *const sources[] = {"unknown", "off", "rootd", "viewer"};
    static const char *const buttons[] = {"native", "missing", "hidden", "visible"};
    if (!allplay_read_cardinals(v->d, v->ota_status_atom, status, 5) ||
        status[0] >= sizeof sources / sizeof *sources ||
        status[3] >= sizeof buttons / sizeof *buttons) return;
    fprintf(stderr, "[AllPlayOTA] source=%s icon=%d mandatory=%d button=%s prompt=%lu\n",
            sources[status[0]], (int)status[1], (int)status[2], buttons[status[3]], status[4]);
}

// A toolbar press can prepare the phone before QtCar moves the view. If
// the gesture is cancelled or QtCar refuses, restore the actual host area.
static void cancel_swap(View *v) {
    if (!v->swap) return;
    v->swap = SWAP_IDLE;
    printf("viewport %d %d\n", v->host.w, v->host.h);
    v->area_deadline = v->compact != (v->host.w == NARROW)
        ? monotonic_ms() + AREA_WAIT_MS : 0;
}

static void cancel_touch(View *v) {
    if (v->swap == SWAP_PRESSED || v->swap == SWAP_WAIT_VIDEO) cancel_swap(v);
    v->control = NO_CONTROL;
    v->settings_action = SETTINGS_NONE;
    if (!v->fingers[0].pressed && !v->fingers[1].pressed) return;
    v->fingers[0].pressed = v->fingers[1].pressed = false;
    printf("cancel %d %d\n", v->fingers[0].x, v->fingers[0].y);
    if (v->demo) chart(v);
}

#include "park_view.h"

static void leave_image(View *v, int slot) {
    Finger *finger = &v->fingers[slot];
    if (!v->fingers[1 - slot].pressed) {
        cancel_touch(v);
    } else if (finger->pressed) {
        // The other contact can continue dragging from its own position.
        finger->pressed = false;
        printf("%s %d %d\n", slot ? "cancel2" : "up", finger->x, finger->y);
    }
}

static void request(View *v, unsigned long code) {
    XChangeProperty(v->d, DefaultRootWindow(v->d), v->request_atom, XA_CARDINAL,
                    32, v->qtcar_native ? PropModeAppend : PropModeReplace,
                    (unsigned char *)&code, 1);
    XFlush(v->d);
}

static void request_prepared_size(View *v) {
    v->swap = SWAP_WAIT_HOST;
    v->area_deadline = monotonic_ms() + HOST_WAIT_MS;
    request(v, v->host.w == NARROW ? ALLPLAY_EXPAND : ALLPLAY_SHRINK);
}

static void commit_native_size(View *v) {
    v->area_deadline = 0;
    layout(v, (Size){v->host.w, v->host.h}, true);
}

// QtCar reattaches the external window after a real resize. If proximity
// assistance interrupts a pending expansion, the X window can still be
// narrow, even though QtCar has already changed the content parent twice.
// Refresh its redirected backing for one display tick. Keep the logical
// viewport, video pixmap, touch mapping and all overlay geometry unchanged.
static void refresh_right_layer(View *v) {
    v->area_deadline = 0;
    layout(v, (Size){NARROW, VIDEO_H}, false);
    v->row_request = NextRequest(v->d);
    XResizeWindow(v->d, v->win, NARROW, VIDEO_H - 1);
    XFlush(v->d);
    v->restore_row_at = monotonic_ms() + 17;
    fprintf(stderr, "[AllPlayLayer] viewer=rebind xid=%lu cause=assist_return "
            "serial=%lu intermediate=%dx%d\n", v->win, v->row_request, NARROW, VIDEO_H - 1);
}

static void finish_right_layer(View *v) {
    v->restore_row_at = 0;
    // A subsequent host transaction owns its own size.
    if (v->window.w != NARROW || v->window.h != VIDEO_H) return;
    XResizeWindow(v->d, v->win, NARROW, VIDEO_H);
    present(v);
    XWindowAttributes a;
    if (XGetWindowAttributes(v->d, v->win, &a))
        fprintf(stderr, "[AllPlayLayer] viewer=rebind_done xid=%lu actual=%dx%d "
                "map_state=%d match=%d\n", v->win, a.width, a.height, a.map_state,
                a.width == NARROW && a.height == VIDEO_H);
}

static void report_native_viewport(const View *v) {
    if (v->settings.layout_flags & ALLPLAY_KEEP_WIDE_VIDEO)
        printf("viewport %d %d\n", WIDE, VIEWPORT_H);
    else
        printf("viewport %d %d\n", v->host.w, v->host.h);
}

// Native QtCar reports the visible content area in local coordinates.
// Before the adapter binds, use the initial window size.
static void read_native_layout(View *v, bool initial) {
    Atom type;
    int format;
    unsigned long count, extra;
    unsigned char *data = NULL;
    int rc = XGetWindowProperty(v->d, DefaultRootWindow(v->d), v->layout_atom,
                                0, 3, False, XA_CARDINAL, &type, &format, &count, &extra, &data);
    Rect host = {0, 0, NARROW, VIDEO_H - 2 * v->source_crop};
    unsigned flags = 0;
    bool valid = rc == Success && type == None;
    if (rc == Success && type == XA_CARDINAL && format == 32 && count == 3 && !extra) {
        const unsigned long *values = (const unsigned long *)data;
        if (values[0] >= NARROW && values[0] <= WIDE &&
            values[1] >= 840 && values[1] <= 1200) {
            host.w = (int)values[0];
            host.h = (int)values[1];
            flags = values[2] & (ALLPLAY_CONTROLS | ALLPLAY_CAN_EXPAND | ALLPLAY_WIDE |
                                 ALLPLAY_MULTITOUCH | ALLPLAY_KEEP_WIDE_VIDEO | ALLPLAY_ASSIST_RETURN);
            valid = true;
        }
    }
    if (data) XFree(data);
    if (!valid && !initial) return;
    bool resized = host.w != v->host.w || host.h != v->host.h;
    bool retained = flags & ALLPLAY_KEEP_WIDE_VIDEO;
    bool was_retained = v->settings.layout_flags & ALLPLAY_KEEP_WIDE_VIDEO;
    bool assist_return = !initial && type == XA_CARDINAL &&
        ((flags ^ v->settings.layout_flags) & ALLPLAY_ASSIST_RETURN);
    bool refresh_layer = assist_return && v->ready && v->mapped &&
        !retained && host.w == NARROW && host.h == VIDEO_H &&
        v->window.w == host.w && v->window.h == host.h;
    if (initial || resized || assist_return) {
        v->layer_since = monotonic_ms();
        fprintf(stderr, "[AllPlayLayer] viewer=layout version=26 xid=%lu host=%dx%d "
                "previous=%dx%d window=%dx%d flags=%u assist_return=%d pending=%d "
                "swap=%d mapped=%d compact=%d mono_ms=%lld\n", v->win, host.w, host.h,
                v->host.w, v->host.h, v->window.w, v->window.h, flags, assist_return,
                v->area_deadline != 0, v->swap, v->mapped, v->compact, (long long)v->layer_since);
    }
    // QtCar retains authority over gear, popups and the actual window.
    // An automatic change supersedes any pending toolbar gesture.
    bool prepared = !retained && v->swap && ((v->host.w == NARROW && host.w == WIDE && host.h == VIEWPORT_H) ||
                               (v->host.w == WIDE && host.w == NARROW && host.h == VIDEO_H));
    bool granted = prepared && v->swap == SWAP_WAIT_HOST;
    if (resized || refresh_layer) {
        v->swap = SWAP_IDLE;
        v->area_deadline = 0;
    } else if (flags != v->settings.layout_flags) {
        cancel_swap(v);
        v->settings_action = SETTINGS_NONE;
    }
    if (resized || refresh_layer || ((flags ^ v->settings.layout_flags) & ALLPLAY_MULTITOUCH)) cancel_touch(v);
    if (!initial && !resized && flags == v->settings.layout_flags) return;
    v->settings.layout_flags = flags;
    v->host = host;
    if (initial || refresh_layer || (resized && !prepared) || retained != was_retained)
        report_native_viewport(v);
    if (refresh_layer) {
        refresh_right_layer(v);
        present(v);
    } else if (resized) {
        bool expanding = v->window.w == NARROW && v->window.h == VIDEO_H &&
                         host.w == WIDE && host.h == VIEWPORT_H;
        bool shrinking = v->window.w == WIDE && v->window.h == VIEWPORT_H &&
                         host.w == NARROW && host.h == VIDEO_H;
        if (!retained && !granted && v->mapped && v->saw_compact && v->video.w == WIDE && !v->settings.open &&
            ((expanding && v->compact) || (shrinking && !v->compact))) {
            v->area_deadline = monotonic_ms() + AREA_WAIT_MS;
            return;
        }
        commit_native_size(v);
        present(v);
    } else if (!v->area_deadline) {
        // A gear change can enable or disable expansion without resizing.
        // Invalidate a local press but leave an active phone drag alone.
        v->settings_action = SETTINGS_NONE;
        SettingsBar old = v->settings.bar;
        // A foreground/permission change is not a video fence. The direct
        // producer could already be writing another area into the pixmap.
        // The toolbar below a letterboxed video can update independently.
        update_overlay(v);
        if (!v->direct_video || v->settings.open) present(v);
        else if (old.position == SETTINGS_BELOW && v->allplay && v->mapped &&
                 !v->await_remap_frame && !v->park.mode) {
            // Both strips are centered below the video. Erase the wider one
            // so dropping a button leaves no old glyphs behind.
            SettingsBar area = old.w > v->settings.bar.w ? old : v->settings.bar;
            fill_background(v, area.x, area.y, area.w, area.h);
            compose_toolbar(v);
            submit_region(v, area.x, area.y, area.w, area.h);
        }
    }
}

// The property describes the destination, never the length of a pending frame.
static void read_layout(View *v, bool initial) {
    Atom type;
    int format;
    unsigned long count, extra;
    unsigned char *data = NULL;
    Rect host = {0, 0, NARROW, VIDEO_H};
    bool locked = false;
    int rc = XGetWindowProperty(v->d, DefaultRootWindow(v->d), v->layout_atom,
                                0, 3, False, XA_CARDINAL, &type, &format, &count, &extra, &data);
    if (rc == Success && type == XA_CARDINAL && format == 32 && count == 3 && !extra) {
        const unsigned long *values = (const unsigned long *)data;
        if ((values[0] == NARROW || values[0] == WIDE ||
             (values[0] == BESIDE_PANEL && values[1] == VIEWPORT_H)) &&
            values[1] >= 900 && values[1] <= 1200 && values[2] <= 1) {
            host.w = (int)values[0];
            host.h = (int)values[1];
            locked = values[2];
        }
    }
    if (data) XFree(data);
    if (host.w != v->host.w || host.h != v->host.h) cancel_touch(v);
    int source_w = frame_width(host.w);
    if (initial || source_w != frame_width(v->host.w) || v->locked != locked)
        printf("layout %d %d\n", source_w, locked);
    // The width tag still selects a 1920x1180 frame while cropped or scaled.
    if (source_w == WIDE && (initial || host.w != v->host.w || host.h != v->host.h) &&
        (host.h == VIEWPORT_H || v->host.h == VIEWPORT_H))
        printf("viewport %d %d\n", host.w, host.h);
    v->host = host;
    v->locked = locked;
}

// Capture control gestures before clipping. A leftward drag can exit the
// application, and must still be recognized without generating a second tap.
static bool control_touch(View *v, int phase, long x, long y) {
    CarplayControl hit = carplay_control_at(v->video.w, x, y);
    if (phase == DOWN) {
        // Beside the native panel, the local left edge is already 104 pixels
        // from the display edge. Only a full-width view can reveal the panel.
        if (v->host.w == WIDE && x < CARPLAY_SYSTEM_EDGE) {
            if (x < 0 || x >= 50) return true;
            v->control = EDGE;
        } else if (hit == CARPLAY_LOCK) v->control = LOCK;
        else if (hit == CARPLAY_HANDLE) v->control = HANDLE;
        else return false;
        v->start_x = (int)x;
        v->start_y = (int)y;
    }
    if (v->control == NO_CONTROL) return false;
    long dx = x - v->start_x;
    bool tap = phase == UP && labs(dx) < 40 && labs(y - v->start_y) < 40;
    if (v->control == EDGE) {
        // Only request that QtCar reveal its own panel. Never translate a
        // gesture into a gear. A separate touch must operate the native UI.
        long dy = labs(y - v->start_y);
        if (phase == UP && dx >= 80 && dx > 2 * dy)
            request(v, SHOW_SIDE_PANEL);
        if (dy > 75 || dx < -15) v->control = NO_CONTROL;
    } else if (v->control == HANDLE) {
        bool expand = v->video.w == NARROW;
        if (tap || (expand ? dx <= -40 : dx >= 40)) {
            request(v, expand ? EXPAND : SHRINK);
            v->control = NO_CONTROL;
        }
    } else if (tap && hit == CARPLAY_LOCK) {
        request(v, TOGGLE_LOCK);
    }
    if (phase == UP) v->control = NO_CONTROL;
    return true;
}

static void scroll_settings(View *v, int pixels) {
    // X11 may deliver several moves before the next paint.
    if (settings_scroll(&v->settings, v->window.w, content_height(v), pixels))
        v->settings_scrolled = true;
}

static bool settings_touch(View *v, int phase, long x, long y) {
    // A drag that began on the phone or on QtCar's edge stays with its owner.
    if (phase != DOWN && !v->settings_action) return false;
    if (phase == DOWN && v->dynamic && v->host.w == WIDE && x < CARPLAY_SYSTEM_EDGE)
        return false;
    SettingsAction hit = settings_hit(&v->settings, v->window.w, content_height(v), x, y);
    const bool page = v->settings.open;
    if (phase == DOWN) {
        // Blank space between rows can start a scroll, too.
        v->settings_action = page && hit == SETTINGS_NONE ? SETTINGS_DISABLED : hit;
        v->start_x = (int)x;
        v->start_y = (int)y;
        // Start the phone work on press. Keep both the visible window and
        // toolbar at the old size until release AND the first matching frame.
        if (v->qtcar_native && v->saw_compact && v->video.w == WIDE &&
            v->window.w == v->host.w && v->window.h == v->host.h &&
            ((hit == SETTINGS_EXPAND && v->compact && v->host.w == NARROW && v->host.h == VIDEO_H) ||
             (hit == SETTINGS_SHRINK && !v->compact && v->host.w == WIDE && v->host.h == VIEWPORT_H))) {
            v->swap = SWAP_PRESSED;
            // A lost release must not leave the last frame pinned forever.
            v->area_deadline = monotonic_ms() + PRESS_WAIT_MS;
            printf("viewport %d %d\n", v->compact ? WIDE : NARROW, v->compact ? VIEWPORT_H : VIDEO_H);
        }
        return hit != SETTINGS_NONE || v->settings.open;
    }
    // Once a drag starts, never turn the release into a tap, even if the
    // finger returns to its starting point or the page reaches the end.
    if (page && (v->settings_action == SETTINGS_SCROLL || labs(y - v->start_y) >= 12)) {
        scroll_settings(v, v->start_y - (int)y);
        v->start_y = (int)y;
        v->settings_action = phase == UP ? SETTINGS_NONE : SETTINGS_SCROLL;
        return true;
    }
    if (hit != v->settings_action || labs(x - v->start_x) >= 40 || labs(y - v->start_y) >= 40) {
        cancel_swap(v);
        v->settings_action = page && phase != UP ? SETTINGS_DISABLED : SETTINGS_NONE;
    } else if (phase == UP) {
        v->settings_action = SETTINGS_NONE;
        if (hit == SETTINGS_DISABLED) return true;
        if (hit == SETTINGS_EXPAND || hit == SETTINGS_SHRINK) {
            if (v->swap == SWAP_PRESSED) {
                if (v->compact == (hit == SETTINGS_SHRINK)) request_prepared_size(v);
                else {
                    v->swap = SWAP_WAIT_VIDEO;
                    v->area_deadline = monotonic_ms() + AREA_WAIT_MS;
                }
            } else request(v, hit == SETTINGS_EXPAND ? ALLPLAY_EXPAND : ALLPLAY_SHRINK);
            return true;
        }
        const bool fixed_size = v->settings.fixed_size;
        const bool auto_restore = v->settings.auto_restore;
        const unsigned seconds = v->settings.restore_seconds;
        const bool geofence = v->settings.geofence;
        settings_activate(&v->settings, hit);
        if (v->fixed_size_atom && fixed_size != v->settings.fixed_size) {
            const unsigned long value = v->settings.fixed_size;
            XChangeProperty(v->d, DefaultRootWindow(v->d), v->fixed_size_atom, XA_CARDINAL,
                            32, PropModeReplace, (const unsigned char *)&value, 1);
            XFlush(v->d);
        }
        if (v->restore_atom && (auto_restore != v->settings.auto_restore ||
                                seconds != v->settings.restore_seconds)) {
            const unsigned long values[] = {v->settings.auto_restore, v->settings.restore_seconds};
            XChangeProperty(v->d, DefaultRootWindow(v->d), v->restore_atom, XA_CARDINAL,
                            32, PropModeReplace, (const unsigned char *)values, 2);
            XFlush(v->d);
        }
        if (v->geofence_atom && geofence != v->settings.geofence) {
            const unsigned long value = v->settings.geofence;
            XChangeProperty(v->d, DefaultRootWindow(v->d), v->geofence_atom, XA_CARDINAL,
                            32, PropModeReplace, (const unsigned char *)&value, 1);
            XFlush(v->d);
        }
        update_overlay(v);
        if (!v->settings.open && (v->await_remap_frame || !v->allplay)) XClearWindow(v->d, v->win);
        present(v);
    }
    return true;
}

static void touch(View *v, int slot, long phase, long x, long y, long width, long height) {
    if (!v->ready || phase < DOWN || phase > CANCEL) return;
    if (v->park.mode) {
        if (slot) return;
        if (phase == CANCEL || width <= 0 || height <= 0 || x < 0 || y < 0 ||
            x >= width || y >= height || !park_is_visible(v)) v->park.pressed = 0;
        else park_touch(v, phase, x * v->window.w / width, y * v->window.h / height);
        return;
    }
    if (phase == CANCEL || width <= 0 || height <= 0) {
        cancel_touch(v);
        return;
    }
    if ((v->area_deadline && v->swap != SWAP_PRESSED) ||
        (v->await_remap_frame && !v->settings.open)) return;
    Finger *finger = &v->fingers[slot];
    if (phase == DOWN) {
        if (!slot && !v->fingers[1].pressed) cancel_touch(v);
        else if (finger->pressed) return;
        if (slot && !v->fingers[0].pressed) {
            cancel_swap(v);
            v->settings_action = SETTINGS_NONE;
            return;
        }
        if (v->area_deadline) return; // The last press was rolled back.
    }
    if (v->dynamic && (frame_width(v->host.w) != v->video.w ||
                       v->host.w != v->window.w || v->host.h != v->window.h)) return;
    Rect r = v->fit;
    // The host may scale the entire X11 surface during layout transitions.
    bool outside = x < 0 || x >= width || y < 0 || y >= height;
    x = x * v->window.w / width;
    y = y * v->window.h / height;
    if ((outside && v->swap) || (v->qtcar_native && y >= content_height(v))) {
        leave_image(v, slot);
        return;
    }
    if (v->allplay && !outside) {
        // Only the first contact of a new gesture can operate local UI.
        if (!slot && !v->fingers[1].pressed) {
            if (settings_touch(v, phase, x, y)) return;
        } else if (phase == DOWN && (v->settings.open ||
                   settings_hit(&v->settings, v->window.w, content_height(v), x, y) != SETTINGS_NONE))
            return;
    }
    x -= r.x;
    y -= r.y;
    // Only an already captured control gesture may continue outside the image.
    if (v->control == NO_CONTROL && (outside || x < 0 || x >= r.w || y < 0 || y >= r.h)) {
        leave_image(v, slot);
        return;
    }
    if (v->qtcar_native) {
        // Keep the final phone row and column reachable when downsampling.
        Rect src = source_area(v);
        x = src.x + (x == r.w - 1 ? src.w - 1 : x * src.w / r.w);
        y = src.y + (y == r.h - 1 ? src.h - 1 : y * src.h / r.h);
    } else {
        x = x * v->video.w / r.w;
        y = (long)(y * v->inverse_y);
    }
    if (v->dynamic && control_touch(v, phase, x, y)) return;
    if (phase != DOWN && !finger->pressed) return;
    *finger = (Finger){phase != UP, (int)x, (int)y};
    printf("%s%s %d %d\n", phase == DOWN ? "down" : phase == MOVE ? "move" : "up",
           slot ? "2" : "", finger->x, finger->y);
    if (v->demo) chart(v);
}

// ExternalInteractiveView translates from X root to window coordinates. For a
// redirected, off-screen window the actual content is in a separate host rect.
static void handle_pointer(View *v, int phase, Bool synthetic, int x, int y, int rx, int ry) {
    // QtCar also generates a mouse event for each native contact.
    if (synthetic && (v->settings.layout_flags & ALLPLAY_MULTITOUCH)) return;
    Rect h = v->host;
    if (v->trace)
        fprintf(stderr, "pointer phase=%d sent=%d window=(%d,%d) root=(%d,%d)\n",
                phase, synthetic, x, y, rx, ry);
    if (synthetic && h.w)
        touch(v, 0, phase, rx - h.x, ry - h.y, h.w, h.h);
    else
        touch(v, 0, phase, x, y, v->window.w, v->window.h);
}

// Rebind the CPU image and server pixmap as a unit, only after a full frame.
// The backing store is sized for the larger of the two layouts at startup.
static bool apply_layout(View *v, int w) {
    Display *d = v->d;
    bool changed = w != v->video.w;
    if (changed) {
        // Even a request already sent to QtCar belonged to the old surface.
        cancel_swap(v);
        cancel_touch(v);
        v->saw_compact = false;
        int source_h = carplay_frame_height(w, v->qtcar_native);
        Visual *visual = DefaultVisual(d, DefaultScreen(d));
        XImage *next = XCreateImage(d, visual, 24, ZPixmap, 0, v->image->data,
                                    w, source_h, 32, 4 * w);
        if (!next) return false;
        v->image->data = NULL;
        XDestroyImage(v->image);
        v->image = next;
        v->video = (Size){w, source_h};
        XRenderFreePicture(d, v->source);
        XFreePixmap(d, v->frame);
        v->frame = XCreatePixmap(d, v->win, w, source_h, 24);
        v->source = XRenderCreatePicture(d, v->frame, XRenderFindVisualFormat(d, visual), 0, NULL);
        XRenderSetPictureFilter(d, v->source, FilterBilinear, NULL, 0);
    }
    if (!v->qtcar_native && (changed || v->host.w != v->window.w || v->host.h != v->window.h)) {
        layout(v, (Size){v->host.w, v->host.h}, true);
        if (v->settings.open) present(v);
    }
    return true;
}

// Called only after a complete upload or the receiver's direct-frame fence.
// A pending transition ends on the first opposite area or a new source.
static void native_area(View *v, bool compact) {
    v->compact = compact;
    if (compact) v->saw_compact = true;
    if (v->swap && v->video.w == WIDE) {
        if (v->swap == SWAP_WAIT_VIDEO && compact == (v->host.w == WIDE))
            request_prepared_size(v);
        return;
    }
    cancel_touch(v);
    if (v->area_deadline) commit_native_size(v);
    else layout(v, v->window, false);
}

static void report_frame(View *v) {
    if (v->heartbeat < 0) return;
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) < 0 || ts.tv_sec == v->last_report) return;
    if (write(v->heartbeat, ".", 1) == 1) v->last_report = ts.tv_sec;
}

static const char *hidden_reason(const View *v) {
    if (v->park.mode) return "park_video";
    if (!v->mapped) return "unmapped";
    if (v->settings.open) return "settings";
    if (v->area_deadline || v->swap) return "resizing";
    if (v->await_remap_frame) return "remapping";
    return NULL;
}

// Measure the XRender submission, without waiting for an X11 round trip or
// claiming to time QtCar composition, panel scanout, or the iPhone encoder.
static bool report_present(View *v, bool timed, bool fresh, int64_t arrival) {
    bool known = v->direct_video || timed;
    if (v->stats.direct != v->direct_video || v->stats.known != known) {
        v->stats = (ViewStats){.direct = v->direct_video, .known = known};
        v->hud.next = 0;
    }
    const char *hidden = hidden_reason(v);
    if (!known) return false; // Legacy raw pipes have no new-frame indicator.
    if (!hidden && fresh) XFlush(v->d);
    int64_t now = view_time_us();
    const char *clock = !timed ? "unknown" : v->pacing_off ? "off" : "software";
#ifdef ALLPLAY_PRESENT_CLOCK
    if (v->direct_video && timed && v->clock.last_valid &&
        (uint64_t)now - v->clock.last_valid < 1000000) clock = "xpresent";
#endif
    view_stats_record(&v->stats, !hidden, fresh, arrival, now, hidden ? hidden : "video", clock);
    return !hidden;
}

static int run(View *v, Atom close_atom, Atom protocols, Atom input) {
    Display *d = v->d;
    Atom direct = v->qtcar_native ? XInternAtom(d, "_ALLPLAY_FRAME_V1", False) : None;
    unsigned char header[4];
    int incoming_width = 0;
    CarplayDecoder incoming_decoder = CARPLAY_DECODE_UNKNOWN;
    CarplayCodec incoming_codec = CARPLAY_CODEC_UNKNOWN;
    bool incoming_compact = false, incoming_status = false;
    // The receiver can send a tagged status frame before the first surface.
    const char *mode = getenv("ALLPLAY_RAW_TIMING");
    bool raw_timing = v->qtcar_native && mode && !strcmp(mode, "1");
    bool timed = false, fresh = false;
    int64_t received = 0;
    size_t used = 0, frame_size = v->tagged ? 0 : (size_t)v->video.w * v->video.h * 4;
    struct pollfd fds[] = {{ConnectionNumber(d), POLLIN, 0},
                           {v->demo ? -1 : STDIN_FILENO, POLLIN, 0},
                           {-1, POLLIN, 0}};
    for (;;) {
        while (XPending(d)) {
            XEvent ev;
            XNextEvent(d, &ev);
            switch (ev.type) {
            case PropertyNotify:
                if (v->dynamic && ev.xproperty.atom == v->layout_atom) read_layout(v, false);
                if (v->qtcar_native && ev.xproperty.atom == v->layout_atom) read_native_layout(v, false);
                if (v->ota_status_atom && ev.xproperty.atom == v->ota_status_atom) log_ota_status(v);
                break;
            case Expose:
                if (ev.xexpose.count == 0) present(v);
                break;
            case ConfigureNotify:
                if (v->qtcar_native) {
                    bool intermediate = v->row_request && ev.xconfigure.width == NARROW &&
                        ev.xconfigure.height == VIDEO_H - 1 && v->host.h != VIDEO_H - 1;
                    fprintf(stderr, "[AllPlayLayer] viewer=configure xid=%lu serial=%lu "
                            "actual=%dx%d host=%dx%d temporary=%d\n",
                            ev.xconfigure.window, ev.xconfigure.serial, ev.xconfigure.width,
                            ev.xconfigure.height, v->host.w, v->host.h, intermediate);
                    if (intermediate) break;
                }
                if (v->window.w != ev.xconfigure.width || v->window.h != ev.xconfigure.height) {
                    cancel_touch(v);
                    if (v->qtcar_native && !v->area_deadline)
                        printf("viewport %d %d\n", ev.xconfigure.width, ev.xconfigure.height);
                    layout(v, (Size){ev.xconfigure.width, ev.xconfigure.height}, false);
                    present(v);
                }
                break;
            case MapNotify:
                if (v->qtcar_native) fprintf(stderr, "[AllPlayLayer] viewer=map xid=%lu\n", v->win);
                if (!v->mapped && v->direct_video) {
                    // Map/Expose can precede the first completed VA write.
                    // Request a fresh submission even for a paused phone.
                    v->await_remap_frame = true;
                    if (!v->swap) report_native_viewport(v);
                }
                v->mapped = true;
                present(v);
                break;
            case VisibilityNotify:
                fprintf(stderr, "AllPlayLab visibility=%s\n",
                        ev.xvisibility.state == VisibilityUnobscured ? "unobscured" :
                        ev.xvisibility.state == VisibilityPartiallyObscured ? "partial" : "obscured");
                break;
            case UnmapNotify:
                if (v->qtcar_native) fprintf(stderr, "[AllPlayLayer] viewer=unmap xid=%lu\n", v->win);
                v->mapped = false;
                if (v->settings.open) {
                    settings_clear_hotspot_info(&v->settings);
                    update_overlay(v);
                }
                if (v->park.next) {
                    printf("parkview 0 0\n");
                    v->park.next = 0;
                    park_hide(v);
                }
                cancel_touch(v);
                break;
            case FocusOut:
                cancel_touch(v);
                break;
            case DestroyNotify:
                // X also destroys our child when the embedding host exits.
                v->mapped = false;
                v->win = None;
                return 0;
            case ButtonPress:
            case ButtonRelease:
                if (ev.xbutton.button == Button1)
                    handle_pointer(v, ev.type == ButtonPress ? DOWN : UP, ev.xbutton.send_event,
                                   ev.xbutton.x, ev.xbutton.y, ev.xbutton.x_root, ev.xbutton.y_root);
                else if (v->settings.open && ev.type == ButtonPress &&
                         (ev.xbutton.button == Button4 || ev.xbutton.button == Button5)) {
                    v->settings_action = SETTINGS_NONE;
                    scroll_settings(v, ev.xbutton.button == Button4 ? -80 : 80);
                }
                break;
            case MotionNotify:
                if ((ev.xmotion.state & Button1Mask) || v->control != NO_CONTROL || v->settings_action)
                    handle_pointer(v, MOVE, ev.xmotion.send_event, ev.xmotion.x, ev.xmotion.y,
                                   ev.xmotion.x_root, ev.xmotion.y_root);
                break;
            case ClientMessage: {
                long *m = ev.xclient.data.l;
                if (ev.xclient.format != 32 || ev.xclient.window != v->win) break;
                if (v->park.atom && ev.xclient.message_type == v->park.atom) {
                    park_message(v, m);
                    break;
                }
                if (ev.xclient.message_type == protocols && (Atom)m[0] == close_atom) return 0;
                if (ev.xclient.message_type == input) touch(v, 0, m[0], m[1], m[2], m[3], m[4]);
                if (ev.xclient.message_type == v->touch_atom &&
                    (v->settings.layout_flags & ALLPLAY_MULTITOUCH)) {
                    long phase = m[0] & ~(ALLPLAY_SECOND | ALLPLAY_EXPAND_ONLY);
                    if ((m[0] & ALLPLAY_EXPAND_ONLY) && phase != CANCEL) {
                        // Only the viewer knows the current toolbar geometry.
                        // Keep handling moves/releases so dragging off cancels.
                        if ((m[0] & ALLPLAY_SECOND) || !v->allplay || v->park.mode || v->settings.open ||
                            v->fingers[1].pressed) break;
                        if (phase == DOWN) {
                            if (settings_hit(&v->settings, v->window.w, content_height(v), m[1], m[2])
                                != SETTINGS_EXPAND) break;
                        } else if (v->settings_action != SETTINGS_EXPAND) break;
                    }
                    if (phase == CANCEL || (m[3] == v->window.w && m[4] == v->window.h))
                        touch(v, !!(m[0] & ALLPLAY_SECOND), phase, m[1], m[2], m[3], m[4]);
                }
                if (direct && v->ready && ev.xclient.message_type == direct &&
                    (uint32_t)m[0] == v->frame) {
                    if (m[2] != 0 && !(m[2] == 1 && v->video.w == WIDE)) break;
                    status_page(v, false);
                    v->direct_video = true;
                    v->decoder = CARPLAY_DECODE_HARDWARE; // Direct pixmaps require a VAAPI frame.
                    v->codec = carplay_frame_codec(m[3]);
                    v->await_remap_frame = false;
                    bool compact = m[2] == 1;
                    bool area_changed = compact != v->compact;
                    if (area_changed) native_area(v, compact);
                    // The receiver has synchronized its writes to this pixmap.
                    if (!v->park.mode && (!v->settings.open || area_changed)) present(v);
                    int64_t now = view_time_us();
                    uint32_t age = (uint32_t)now - (uint32_t)m[4];
                    bool clock = m[3] & CARPLAY_DIRECT_CLOCK;
                    int64_t arrival = clock && m[4] && age <= 2000000 ? now - age : 0;
                    bool visible = report_present(v, clock, m[1] != 0, arrival);
                    report_frame(v);
#ifdef ALLPLAY_PRESENT_CLOCK
                    // Only receivers advertising clock support accept the
                    // vblank message. Older versions leave field 3 at zero.
                    if (!visible || !clock) v->clock.pending = false;
                    else if (m[1]) present_clock_sample(&v->clock);
#else
                    (void)visible;
#endif
                }
                break;
            }
            case KeyPress:
                if (XLookupKeysym(&ev.xkey, 0) == XK_Escape) return 0;
                break;
            }
        }
        const bool refreshed = v->mapped && v->settings.open && settings_refresh(&v->settings);
        if (refreshed || (v->settings.open && v->settings_scrolled)) {
            // A refreshed list may place a different phone under the finger.
            if (refreshed && v->settings_action >= SETTINGS_CONNECT) v->settings_action = SETTINGS_NONE;
            update_overlay(v);
            present(v);
        }
        v->settings_scrolled = false;
        int timeout = v->settings.open ? 250 : -1;
        if (v->restore_row_at) {
            const int64_t remaining = v->restore_row_at - monotonic_ms();
            if (remaining <= 0) {
                finish_right_layer(v);
                continue;
            }
            timeout = (int)remaining;
        }
        if (v->area_deadline) {
            int64_t remaining = v->area_deadline - monotonic_ms();
            if (remaining > 0) {
                if (timeout < 0 || remaining < timeout) timeout = (int)remaining;
            }
            else if (v->swap == SWAP_PRESSED) {
                cancel_touch(v);
                present(v);
                continue;
            } else if (v->swap == SWAP_WAIT_VIDEO) {
                request_prepared_size(v);
                continue;
            } else if (v->swap == SWAP_WAIT_HOST) {
                cancel_swap(v);
                continue;
            } else {
                commit_native_size(v);
                present(v);
            }
        }
        if (hidden_reason(v)) {
            view_stats_pause(&v->stats);
            v->hud.next = 0;
        } else if (hud_visible(v)) {
            present_hud(v, false);
            // Stop waking once the entire history has expired.
            if (v->stats.used) {
                int64_t us = v->hud.next - view_time_us();
                int ms = us <= 0 ? 0 : (int)((us + 999) / 1000);
                if (timeout < 0 || timeout > ms) timeout = ms;
            }
        }
        park_tick(v, &timeout);
        publish_ota_switch(v, &timeout);
        XFlush(d);
#ifdef ALLPLAY_PRESENT_CLOCK
        fds[2].fd = v->clock.connection ? xcb_get_file_descriptor(v->clock.connection) : -1;
#endif
        if (poll(fds, sizeof fds / sizeof *fds, timeout) < 0) {
            if (errno == EINTR) continue;
            perror("poll");
            return 1;
        }
        if (fds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) return 1;
#ifdef ALLPLAY_PRESENT_CLOCK
        present_clock_drain(&v->clock, fds[2].revents);
#endif
        if (!fds[1].revents) continue;
        size_t needed = frame_size ? frame_size : sizeof header;
        unsigned char *buffer = frame_size ? (unsigned char *)v->image->data : header;
        ssize_t n = read(STDIN_FILENO, buffer + used, needed - used);
        if (n < 0) {
            if (errno == EINTR || errno == EAGAIN) continue;
            perror("video input");
            return 1;
        }
        if (n == 0) {
            if (used || !v->ready || (v->tagged && frame_size)) {
                fprintf(stderr, "Incomplete video frame (%zu of %zu bytes)\n", used, needed);
                return 1;
            }
            return 0;
        }
        used += (size_t)n;
        if (used != needed) continue;
        used = 0;
        bool source_changed = false, area_changed = false;
        if (v->tagged) {
            if (!frame_size) {
                uint32_t w = header[0] | ((uint32_t)header[1] << 8) |
                             ((uint32_t)header[2] << 16) | ((uint32_t)header[3] << 24);
                incoming_decoder = raw_timing ? carplay_raw_decoder(w) : CARPLAY_DECODE_UNKNOWN;
                incoming_codec = raw_timing ? carplay_frame_codec(w) : CARPLAY_CODEC_UNKNOWN;
                w &= ~(incoming_decoder | incoming_codec);
                timed = raw_timing && (w & CARPLAY_TIMED_FRAME);
                incoming_status = raw_timing && w == (WIDE | CARPLAY_STATUS_FRAME);
                fresh = timed && (w & CARPLAY_FRESH_FRAME);
                received = timed ? carplay_raw_received_us(w, view_time_us()) : 0;
                if (timed) w &= 0x1ffffu;
                incoming_compact = v->qtcar_native && w == (WIDE | CARPLAY_SPLIT_FRAME);
                if (incoming_compact) w = WIDE;
                if (w != NARROW && (w != WIDE || v->source_crop)) {
                    fprintf(stderr, "Invalid layout frame width %u\n", w);
                    return 1;
                }
                incoming_width = (int)w;
                frame_size = frame_bytes(v, incoming_width);
                continue;
            }
            frame_size = 0;
            // Drain old frames without resizing back to a superseded layout.
            if (!v->qtcar_native && incoming_width != (v->dynamic ? frame_width(v->host.w) : NARROW))
                continue;
            source_changed = incoming_width != v->video.w;
            area_changed = incoming_compact != v->compact;
            if (v->area_deadline && v->swap != SWAP_PRESSED && !source_changed && !area_changed) continue;
            if ((v->dynamic || source_changed) && !apply_layout(v, incoming_width)) {
                fprintf(stderr, "Cannot resize video surface\n");
                return 1;
            }
        }
        XPutImage(d, v->frame, v->gc, v->image, 0, 0, 0, 0, v->video.w, v->video.h);
        status_page(v, incoming_status);
        v->direct_video = v->await_remap_frame = false;
        v->decoder = incoming_status ? CARPLAY_DECODE_UNKNOWN : incoming_decoder;
        v->codec = incoming_status ? CARPLAY_CODEC_UNKNOWN : incoming_codec;
#ifdef ALLPLAY_PRESENT_CLOCK
        v->clock.pending = false;
#endif
        if (v->qtcar_native && (source_changed || area_changed))
            native_area(v, incoming_compact);
        // Some window managers park a new top-level window before its
        // first frame. Request normal placement once, without raising it.
        bool first = !v->ready;
        if (first && (v->preview_x || v->preview_y))
            XMoveWindow(d, v->win, v->preview_x, v->preview_y);
        v->ready = true;
        if (!v->park.mode && (!v->settings.open || source_changed || area_changed)) present(v);
        if (v->qtcar_native) report_present(v, timed, fresh, received);
        report_frame(v);
        if ((first || source_changed) && direct) {
            // Publish each new pixmap only after the initial upload completes.
            // Older receivers ignore this line and continue sending raw frames.
            XSync(d, False);
            printf("surface %lu %lu\n", v->win, v->frame);
            if (first && raw_timing) puts("timing 1 0");
        }
    }
}

int main(int argc, char **argv) {
    View v = {.video = {1280, 720}, .window = {1180, 980}, .demo = true, .heartbeat = -1};
    Window parent = None;
    bool offscreen = false, standalone = false;
    for (int i = 1; i < argc; ++i) {
        if (!strcmp(argv[i], "--offscreen")) offscreen = true;
        else if (!strcmp(argv[i], "--allplay")) v.allplay = true;
        else if (!strcmp(argv[i], "--standalone")) standalone = true;
        else if (!strcmp(argv[i], "--qtcar-native")) v.qtcar_native = true;
        else if (!strcmp(argv[i], "--layout")) v.tagged = true;
        else if (!strcmp(argv[i], "--heartbeat-fd") && i + 1 < argc) {
            char *end;
            long fd = strtol(argv[++i], &end, 10);
            if (*end || fd < 3 || fd > INT_MAX) return 2;
            v.heartbeat = (int)fd;
            int flags = fcntl(v.heartbeat, F_GETFL);
            if (flags < 0 || fcntl(v.heartbeat, F_SETFL, flags | O_NONBLOCK) < 0) {
                perror("heartbeat pipe");
                return 2;
            }
        }
        else if (!strcmp(argv[i], "--trace-touch")) v.trace = true;
        else if (!strcmp(argv[i], "--parent") && i + 1 < argc && parse_parent(argv[i+1], &parent))
            ++i;
        else if (!strcmp(argv[i], "--raw") && i + 1 < argc && parse_size(argv[i+1], &v.video)) {
            v.demo = false;
            ++i;
        } else if (!strcmp(argv[i], "--size") && i + 1 < argc && parse_size(argv[i+1], &v.window))
            ++i;
        else if (!strcmp(argv[i], "--host-rect") && i + 1 < argc && parse_rect(argv[i+1], &v.host))
            ++i;
        else {
            fprintf(stderr, "Usage: %s [--raw WIDTHxHEIGHT] [--size WIDTHxHEIGHT] [--offscreen | --parent XID]\n"
                            "          [--host-rect WIDTHxHEIGHT+X+Y] [--trace-touch] [--layout] [--allplay | --standalone | --qtcar-native] [--heartbeat-fd FD]\n"
                            "--allplay enables AllPlay settings in the QEMU layout.\n"
                            "--standalone uses a private test window without QtCar root properties.\n"
                            "--qtcar-native requires --offscreen --layout and starts AllPlayView at 1180x1020.\n"
                            "--parent requires a rectangle in the parent window's coordinates.\n"
                            "--layout accepts width-tagged frames. A visible preview stays at 1180x1020.\n"
                            "Default: calibration chart. --raw reads packed BGR0 on stdin.\n", argv[0]);
            return strcmp(argv[i], "--help") ? 2 : 0;
        }
    }
    if (parent && (offscreen || !v.host.w)) {
        fprintf(stderr, "--parent requires --host-rect and cannot be used with --offscreen\n");
        return 2;
    }
    // Only QEMU changes the source frame size. QtCar resizes the destination.
    if (v.qtcar_native && (!offscreen || standalone || !v.tagged)) {
        fputs("--qtcar-native requires --layout --offscreen and excludes --standalone\n", stderr);
        return 2;
    }
    if ((standalone || v.allplay) && (!v.tagged || parent)) return 2;
    v.allplay = v.allplay || standalone || v.qtcar_native;
    v.dynamic = v.tagged && offscreen && !standalone && !v.qtcar_native;
    // The legacy supervisor supplies --size 1180x940 for its padded stream.
    // Never infer padding from a subsequent QtCar resize.
    if (v.qtcar_native && v.window.h == LEGACY_CONTENT_H) v.source_crop = LEGACY_CROP;
    int view_height = VIDEO_H - 2 * v.source_crop;
    if (v.tagged && (parent || v.demo || v.video.w != NARROW || v.video.h != VIDEO_H ||
                     v.window.w != NARROW || v.window.h != view_height ||
                     v.host.w != NARROW || v.host.h != view_height ||
                     (offscreen && (v.host.x || v.host.y)))) {
        fprintf(stderr, "--layout requires --raw 1180x1020 --size 1180x%d "
                        "--host-rect 1180x%d+X+Y (use +0+0 with --offscreen)\n",
                        view_height, view_height);
        return 2;
    }
    setvbuf(stdout, NULL, _IOLBF, 0);
    Display *d = v.d = XOpenDisplay(NULL);
    if (!d) { fprintf(stderr, "Cannot open X11 display\n"); return 1; }
    int screen = DefaultScreen(d), event, error;
    Visual *visual = DefaultVisual(d, screen);
    if (!XRenderQueryExtension(d, &event, &error) || DefaultDepth(d, screen) != 24 ||
        visual->class != TrueColor || visual->red_mask != 0xff0000 ||
        visual->green_mask != 0xff00 || visual->blue_mask != 0xff) {
        fprintf(stderr, "Requires XRender and a 24-bit RGB TrueColor visual\n");
        return 1;
    }
    XImage *image = XCreateImage(d, visual, 24, ZPixmap, 0, NULL,
                                 v.video.w, v.video.h, 32, 0);
    if (!image || image->bits_per_pixel != 32 || image->byte_order != LSBFirst ||
        image->bytes_per_line != 4 * v.video.w) {
        fprintf(stderr, "X11 does not support packed BGR0 image data\n");
        return 1;
    }
    v.image = image;
    size_t capacity = v.tagged ? frame_bytes(&v, WIDE) :
                      (size_t)image->bytes_per_line * image->height;
    if (!v.demo && !(image->data = malloc(capacity))) {
        perror("frame buffer");
        return 1;
    }
    // In desktop preview mode request a normal window at the desired rectangle.
    // Only the off-screen mode needs to translate coordinates from a separate host.
    bool preview = !offscreen && v.host.w;
    int x = offscreen ? DisplayWidth(d, screen) + 32 : v.host.x;
    int y = offscreen ? 0 : v.host.y;
    if (preview) {
        v.window = (Size){v.host.w, v.host.h};
        v.host = (Rect){0};
    }
    if (parent) {
        XWindowAttributes a;
        if (!XGetWindowAttributes(d, parent, &a) || a.class != InputOutput ||
            a.visual != visual || a.root != RootWindow(d, screen) ||
            x + v.window.w > a.width || y + v.window.h > a.height) {
            fprintf(stderr, "Incompatible X11 parent or rectangle outside parent\n");
            return 1;
        }
    }
    v.settings.status_page = v.qtcar_native;
    v.win = XCreateSimpleWindow(d, parent ? parent : RootWindow(d, screen),
                                x, y, v.window.w, v.window.h, 0, 0,
                                v.settings.status_page ? 0xffffff : 0);
    if (offscreen) {
        XSetWindowAttributes attrs = {.override_redirect = True};
        XChangeWindowAttributes(d, v.win, CWOverrideRedirect, &attrs);
    } else if (preview && !parent) {
        XSizeHints hints = {.flags = USPosition | USSize, .x = x, .y = y,
                            .width = v.window.w, .height = v.window.h};
        XSetWMNormalHints(d, v.win, &hints);
    }
    char *name = v.qtcar_native ? "AllPlayView" : standalone ? "AllPlayLab" : "CarPlayView";
    XStoreName(d, v.win, name);
    if (v.qtcar_native) {
        XClassHint cls = {.res_name = name, .res_class = name};
        XWMHints hints = {.flags = InputHint, .input = False};
        XSetClassHint(d, v.win, &cls);
        XSetWMHints(d, v.win, &hints);
    }
    Atom close_atom = XInternAtom(d, "WM_DELETE_WINDOW", False);
    Atom protocols = XInternAtom(d, "WM_PROTOCOLS", False);
    Atom input = XInternAtom(d, "_CARPLAY_VIEW_TOUCH", False);
    XSetWMProtocols(d, v.win, &close_atom, 1);
    XSelectInput(d, v.win, ExposureMask | StructureNotifyMask | (v.qtcar_native ? 0 : KeyPressMask) |
                 ButtonPressMask | ButtonReleaseMask | PointerMotionMask | FocusChangeMask |
                 (standalone ? VisibilityChangeMask : 0));
    v.frame = XCreatePixmap(d, v.win, v.video.w, v.video.h, 24);
    v.gc = XCreateGC(d, v.frame, 0, NULL);
    XRenderPictFormat *fmt = XRenderFindVisualFormat(d, visual);
    if (!fmt) { fprintf(stderr, "No XRender format for this visual\n"); return 1; }
    v.source = XRenderCreatePicture(d, v.frame, fmt, 0, NULL);
    v.target = XRenderCreatePicture(d, v.win, fmt, 0, NULL);
    XRenderSetPictureFilter(d, v.source, FilterBilinear, NULL, 0);
    if (v.qtcar_native && v.allplay) {
        v.park.atom = XInternAtom(d, PARK_FRAME_ATOM, False);
        v.fixed_size_atom = XInternAtom(d, ALLPLAY_FIXED_SIZE_ATOM, False);
        v.settings.fixed_size = allplay_read_fixed_size(d, v.fixed_size_atom);
        v.restore_atom = XInternAtom(d, ALLPLAY_RESTORE_ATOM, False);
        const AllPlayRestoreSettings restore = allplay_read_restore(d, v.restore_atom);
        v.settings.auto_restore = restore.enabled;
        v.settings.restore_seconds = restore.seconds;
        v.geofence_atom = XInternAtom(d, ALLPLAY_GEOFENCE_ATOM, False);
        v.settings.geofence = allplay_read_geofence(d, v.geofence_atom);
    }
    XMapWindow(d, v.win);
    if (standalone || v.qtcar_native) {
        fprintf(stderr, "%s xid=%lu origin=%d,%d\n", name, v.win, x, y);
        if (preview) {
            v.preview_x = x;
            v.preview_y = y;
        }
    }
    layout(&v, v.window, false);
    if (v.dynamic) {
        v.layout_atom = XInternAtom(d, "_QEMU_CARPLAY_LAYOUT", False);
        v.request_atom = XInternAtom(d, "_QEMU_CARPLAY_REQUEST", False);
        XSelectInput(d, RootWindow(d, screen), PropertyChangeMask);
        read_layout(&v, true);
        request(&v, VIEWER_READY);
    } else if (v.tagged) {
        printf("layout %d 0\n", NARROW);
        if (v.qtcar_native) {
            v.touch_atom = XInternAtom(d, ALLPLAY_TOUCH_ATOM, False);
            XSetSelectionOwner(d, v.touch_atom, v.win, CurrentTime);
            v.ota_atom = XInternAtom(d, ALLPLAY_OTA_ATOM, False);
            v.ota_status_atom = XInternAtom(d, ALLPLAY_OTA_STATUS_ATOM, False);
            fputs("[AllPlayOTA] viewer ready, awaiting status bar\n", stderr);
            v.layout_atom = XInternAtom(d, ALLPLAY_LAYOUT_ATOM, False);
            v.request_atom = XInternAtom(d, ALLPLAY_REQUEST_ATOM, False);
            XSelectInput(d, RootWindow(d, screen), PropertyChangeMask);
            XDeleteProperty(d, RootWindow(d, screen), v.ota_status_atom);
            read_native_layout(&v, true);
        }
    }
    if (v.demo) chart(&v);
    const char *pacing = getenv("ALLPLAY_PACING");
    v.pacing_off = pacing && !strcmp(pacing, "off");
#ifdef ALLPLAY_PRESENT_CLOCK
    if (v.qtcar_native)
        present_clock_open(&v.clock, DisplayString(d), DefaultRootWindow(d));
#endif
    int status = run(&v, close_atom, protocols, input);
    settings_clear_hotspot_info(&v.settings);
#ifdef ALLPLAY_PRESENT_CLOCK
    present_clock_close(&v.clock);
#endif
    cancel_touch(&v);
    XDestroyImage(v.image);
    if (v.hud.picture) XRenderFreePicture(d, v.hud.picture);
    if (v.hud.underlay) XRenderFreePicture(d, v.hud.underlay);
    if (v.back) XRenderFreePicture(d, v.back);
    if (v.park.frame) XFreePixmap(d, v.park.frame);
    if (v.overlay) XRenderFreePicture(d, v.overlay);
    XRenderFreePicture(d, v.source);
    // Pictures associated with a window are freed when that window is destroyed.
    if (v.win) XRenderFreePicture(d, v.target);
    XFreePixmap(d, v.frame);
    XFreeGC(d, v.gc);
    if (v.win) XDestroyWindow(d, v.win);
    XCloseDisplay(d);
    return status;
}
