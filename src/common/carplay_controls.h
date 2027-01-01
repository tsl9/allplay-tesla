// Geometry is in source pixels, before the X11 viewport crops or scales.
// Define CARPLAY_CONTROLS_CAIRO to include the Cairo drawing helpers.
#pragma once
#include <stdbool.h>
#include <stdint.h>

enum {
    CARPLAY_NARROW = 1180, CARPLAY_WIDE = 1920,
    CARPLAY_HEIGHT = 1020, CARPLAY_WIDE_HEIGHT = 1180,
    CARPLAY_SYSTEM_BAR = 100, CARPLAY_SYSTEM_EDGE = 100,
    CARPLAY_NATIVE_WIDE_HEIGHT = CARPLAY_WIDE_HEIGHT - CARPLAY_SYSTEM_BAR,
    // In native mode the phone draws its right and bottom margins outside the
    // 1180x1020 window. Both areas start at the origin of the HD buffer.
    CARPLAY_SPLIT_MARGIN = 8,
    CARPLAY_SPLIT_WIDTH = CARPLAY_NARROW + CARPLAY_SPLIT_MARGIN,
    CARPLAY_SPLIT_HEIGHT = CARPLAY_HEIGHT + CARPLAY_SPLIT_MARGIN,
    CARPLAY_SPLIT_FRAME = 1 << 16
};
typedef enum { CARPLAY_NO_CONTROL, CARPLAY_HANDLE, CARPLAY_LOCK } CarplayControl;

// Native pipe frames carry the codec and decoder in spare width bits. A VAAPI
// frame read back to the CPU is still hardware decoded. Legacy frames and
// status pages leave unsupported fields clear. Keep split and timing intact.
typedef enum {
    CARPLAY_CODEC_UNKNOWN = 0,
    CARPLAY_CODEC_H264 = 1 << 12,
    CARPLAY_CODEC_HEVC = 1 << 13
} CarplayCodec;

// Direct pixmaps carry the same codec bits alongside the existing clock
// support flag in _ALLPLAY_FRAME_V1 field 3.
enum { CARPLAY_DIRECT_CLOCK = 1 };

static inline CarplayCodec carplay_frame_codec(uint32_t tag) {
    switch (tag & (CARPLAY_CODEC_H264 | CARPLAY_CODEC_HEVC)) {
    case CARPLAY_CODEC_H264: return CARPLAY_CODEC_H264;
    case CARPLAY_CODEC_HEVC: return CARPLAY_CODEC_HEVC;
    default: return CARPLAY_CODEC_UNKNOWN; // Conflicting bits fail width validation.
    }
}

typedef enum {
    CARPLAY_DECODE_UNKNOWN = 0,
    CARPLAY_DECODE_SOFTWARE = 1 << 14,
    CARPLAY_DECODE_HARDWARE = 1 << 15
} CarplayDecoder;

static inline CarplayDecoder carplay_raw_decoder(uint32_t tag) {
    switch (tag & (CARPLAY_DECODE_SOFTWARE | CARPLAY_DECODE_HARDWARE)) {
    case CARPLAY_DECODE_SOFTWARE: return CARPLAY_DECODE_SOFTWARE;
    case CARPLAY_DECODE_HARDWARE: return CARPLAY_DECODE_HARDWARE;
    default: return CARPLAY_DECODE_UNKNOWN; // Conflicting bits fail width validation.
    }
}

// Optional native pipe timing, negotiated by the viewer and receiver.
#define CARPLAY_TIMED_FRAME (1u << 31)
#define CARPLAY_FRESH_FRAME (1u << 30)
// Static pages have no arrival timestamp. Reserve one otherwise unused
// value in non-fresh frames so even the first page can fill the viewport.
#define CARPLAY_STATUS_FRAME (CARPLAY_TIMED_FRAME | (1u << 17))
static inline uint32_t carplay_raw_timing(bool fresh, int64_t arrival_us) {
    if (!fresh) return CARPLAY_TIMED_FRAME;
    if (arrival_us <= 0) return 0;
    return CARPLAY_TIMED_FRAME | CARPLAY_FRESH_FRAME |
           (((uint32_t)(arrival_us / 1000) & 0x1fffu) << 17);
}

static inline int64_t carplay_raw_received_us(uint32_t tag, int64_t now_us) {
    if (!(tag & CARPLAY_TIMED_FRAME) || !(tag & CARPLAY_FRESH_FRAME)) return 0;
    const int64_t now_ms = now_us / 1000;
    const uint32_t age = ((uint32_t)now_ms - (tag >> 17)) & 0x1fffu;
    return age <= 2000 ? (now_ms - age) * 1000 : 0;
}

static inline int carplay_content_height(int width) {
    return width == CARPLAY_WIDE ? CARPLAY_NATIVE_WIDE_HEIGHT : CARPLAY_HEIGHT;
}

// Some senders also resize the coded frame. Preserve its original pixels.
static inline bool carplay_split_frame_size(int width, int height) {
    return (width == CARPLAY_NARROW && height == CARPLAY_HEIGHT) ||
           (width >= CARPLAY_SPLIT_WIDTH - 1 && width <= CARPLAY_SPLIT_WIDTH + 1 &&
            height >= CARPLAY_SPLIT_HEIGHT - 1 && height <= CARPLAY_SPLIT_HEIGHT + 1);
}

// The 6.5 demo sends a padded frame. Native QtCar sends only the phone pixels.
static inline int carplay_frame_height(int width, bool qtcar_native) {
    if (width == CARPLAY_WIDE && !qtcar_native) return CARPLAY_WIDE_HEIGHT;
    return carplay_content_height(width);
}

static inline int carplay_content_offset(int width) {
    return (carplay_content_height(width) - CARPLAY_HEIGHT) / 2;
}

static inline int carplay_handle_x(int width) {
    return width == CARPLAY_WIDE ? 150 : 68;
}

static inline int carplay_control_right(int width) {
    return carplay_handle_x(width) + (width == CARPLAY_WIDE ? 50 : 48);
}

static inline int carplay_lock_x(int width) {
    return width - 141;
}

static inline int carplay_lock_bottom(int width) {
    return carplay_content_offset(width) + 85 + 50;
}

static inline CarplayControl carplay_control_at(int width, long x, long y) {
    const int lock_x = carplay_lock_x(width), bottom = carplay_lock_bottom(width);
    const int handle_y = carplay_content_height(width) / 2;
    if (x >= lock_x - 101 && x < lock_x + 101 && y >= bottom - 100 && y < bottom)
        return CARPLAY_LOCK;
    // The narrow handle also accepts touches between the pill and the left edge.
    if (x >= (width == CARPLAY_WIDE ? CARPLAY_SYSTEM_EDGE : 0) &&
        x < carplay_control_right(width) && y >= handle_y - 120 && y < handle_y + 120)
        return CARPLAY_HANDLE;
    return CARPLAY_NO_CONTROL;
}

#ifdef CARPLAY_CONTROLS_CAIRO
#include <cairo.h>

static inline void carplay_label(cairo_t *c, const char *text, double x, double y, double size, bool bold) {
    cairo_select_font_face(c, "Noto Sans CJK SC", CAIRO_FONT_SLANT_NORMAL,
                           bold ? CAIRO_FONT_WEIGHT_BOLD : CAIRO_FONT_WEIGHT_NORMAL);
    cairo_set_font_size(c, size);
    cairo_text_extents_t ext;
    cairo_text_extents(c, text, &ext);
    cairo_move_to(c, x - ext.width / 2 - ext.x_bearing, y - ext.height / 2 - ext.y_bearing);
    cairo_show_text(c, text);
    cairo_new_path(c);
}

static inline void carplay_rounded(cairo_t *c, double x, double y, double w, double h, double r) {
    const double tau = 6.283185307179586;
    double dx = w/2 - r, dy = h/2 - r;
    cairo_new_sub_path(c);
    cairo_arc(c, x + dx, y - dy, r, -tau/4, 0);
    cairo_arc(c, x + dx, y + dy, r, 0, tau/4);
    cairo_arc(c, x - dx, y + dy, r, tau/4, tau/2);
    cairo_arc(c, x - dx, y - dy, r, tau/2, tau*.75);
    cairo_close_path(c);
}

static inline void carplay_lock_icon(cairo_t *c, double x, double y, bool locked) {
    const double tau = 6.283185307179586;
    cairo_set_line_width(c, 3.5);
    double shift = locked ? 0 : 16;
    cairo_move_to(c, x - 8 + shift, y + 1);
    cairo_arc(c, x + shift, y - 8, 8, tau/2, tau);
    cairo_line_to(c, x + 8 + shift, y - (locked ? 1 : 6));
    cairo_stroke(c);
    carplay_rounded(c, x, y + 7, 26, 20, 5);
    cairo_stroke(c);
    cairo_move_to(c, x, y + 5);
    cairo_line_to(c, x, y + 9);
    cairo_stroke(c);
}

static inline void carplay_draw_controls(cairo_t *c, int width, bool locked) {
    const int x = carplay_lock_x(width), y = carplay_lock_bottom(width) - 50;
    const int hx = carplay_handle_x(width), hy = carplay_content_height(width) / 2;
    cairo_save(c);
    cairo_set_line_cap(c, CAIRO_LINE_CAP_ROUND);
    cairo_set_line_join(c, CAIRO_LINE_JOIN_ROUND);
    carplay_rounded(c, x, y, 202, 84, 42);
    carplay_rounded(c, hx, hy, 80, 218, 40);
    cairo_set_source_rgba(c, .24, .77, .94, locked ? .09 : .17);
    cairo_fill_preserve(c);
    cairo_set_source_rgba(c, .48, .84, 1, locked ? .22 : .52);
    cairo_set_line_width(c, 1.5);
    cairo_stroke(c);
    if (locked) cairo_set_source_rgb(c, .32, .92, .85);
    else cairo_set_source_rgb(c, .88, .96, 1);
    carplay_lock_icon(c, x - 60, y, locked);
    carplay_label(c, locked ? "已锁定" : "未锁定", x + 22, y, 28, true);
    // Indicate which direction still has room to move at either width limit.
    cairo_set_source_rgb(c, .38, .94, .87);
    cairo_set_line_width(c, 5);
    for (int dir = -1; dir <= 1; dir += 2) {
        if ((dir < 0 && width == CARPLAY_WIDE) || (dir > 0 && width == CARPLAY_NARROW)) continue;
        int base = hx + dir * ((width == CARPLAY_WIDE || width == CARPLAY_NARROW) ? -7 : 8);
        cairo_move_to(c, base, hy - 35);
        cairo_line_to(c, base + dir * 12, hy - 22);
        cairo_line_to(c, base, hy - 9);
        cairo_stroke(c);
    }
    carplay_label(c, "拖动", hx, hy + 35, 24, true);
    cairo_restore(c);
}
#endif
