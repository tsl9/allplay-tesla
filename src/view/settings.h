#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <cairo.h>
#include "hotspot.h"
#include "hotspot_info.h"
#include "layout_protocol.h"
#include "rootd_devices.h"
#include "rootd_state.h"

typedef struct {
    int x, y, w, h;
    enum { SETTINGS_CORNER, SETTINGS_RAIL, SETTINGS_BELOW } position;
} SettingsBar;
enum { SETTINGS_ROWS = 3 };
typedef enum {
    SETTINGS_NONE, SETTINGS_OPEN, SETTINGS_BACK, SETTINGS_STATS, SETTINGS_BLUETOOTH,
    SETTINGS_HOTSPOT, SETTINGS_PREVIOUS, SETTINGS_NEXT,
    SETTINGS_EXPAND, SETTINGS_SHRINK, SETTINGS_DISABLED,
    SETTINGS_KEEP, SETTINGS_CONFIRM, SETTINGS_VA_BLOCK_ON, SETTINGS_VA_BLOCK_OFF,
    SETTINGS_SIM_SHARE_ON, SETTINGS_SIM_SHARE_OFF,
    SETTINGS_FIXED_SIZE,
    SETTINGS_AUTO_RESTORE, SETTINGS_GEOFENCE, SETTINGS_DELAY_DECREASE, SETTINGS_DELAY_INCREASE,
    SETTINGS_SCROLL,
    // Each row has its own press/release target.
    SETTINGS_CONNECT, SETTINGS_FORGET = SETTINGS_CONNECT + SETTINGS_ROWS,
    SETTINGS_DISCOVER = SETTINGS_FORGET + SETTINGS_ROWS, SETTINGS_CANCEL_SEARCH, SETTINGS_PAIR
} SettingsAction;

typedef struct {
    bool on, pending, unknown, starting;
    long long wait_until;
} SettingsSwitch;

typedef struct {
    int state; // Last rootd report. Negative unavailable, zero off, positive on.
    long long wait_until;
    const char *error;
} ConfirmedSwitch;

typedef struct {
    bool open, native, show_stats, status_page;
    bool fixed_size, auto_restore, geofence;
    unsigned restore_seconds;
    int scroll_y;
    SettingsSwitch bluetooth, hotspot;
    ConfirmedSwitch va_block, sim_share;
    bool mfi_missing;
    RootdRadios radios;
    Hotspot network;
    struct {
        HotspotInfo value;
        int fd;
        long long deadline, next_request;
    } hotspot_info;
    long long next_refresh;
    unsigned layout_flags;
    SettingsBar bar;
    PairedDevices devices;
    bool devices_available;
    size_t page;
    struct {
        PairedDevices phones; // A nonempty adapter identifies the active search.
        int hci;
        size_t previous_page;
        long long wait_until;
        char requested[DEVICE_ID_SIZE];
    } search;
    char confirm_id[DEVICE_ID_SIZE];
    const char *notice;
    long long notice_until;
} AllPlaySettings;

void settings_place(AllPlaySettings *s, bool native, int w, int h, int video_x, int video_y, int video_h);
bool settings_scroll(AllPlaySettings *s, int w, int h, int delta_pixels);
SettingsAction settings_hit(const AllPlaySettings *s, int w, int h, long x, long y);
void settings_activate(AllPlaySettings *s, SettingsAction action);
bool settings_refresh(AllPlaySettings *s);
void settings_clear_hotspot_info(AllPlaySettings *s);
void settings_draw(cairo_t *c, const AllPlaySettings *s, int w, int h);
