#pragma once

// X11 root properties on the same display as AllPlayView. All are CARDINAL,
// format 32. The viewer requests an action, QtCar publishes the actual result.
#define ALLPLAY_REQUEST_ATOM "_ALLPLAY_REQUEST_V1"  // pending actions, in order
#define ALLPLAY_LAYOUT_ATOM  "_ALLPLAY_LAYOUT_V1"   // [width, height, flags]
// The viewer relays the confirmed OTA switch, never a pending request.
#define ALLPLAY_OTA_ATOM "_ALLPLAY_OTA_V1"  // [viewer XID, enabled, boot seconds]
#define ALLPLAY_OTA_STATUS_ATOM "_ALLPLAY_OTA_STATUS_V1" // [source, icon, mandatory, button, prompt]
enum { ALLPLAY_OTA_UNKNOWN, ALLPLAY_OTA_OFF, ALLPLAY_OTA_ROOTD, ALLPLAY_OTA_VIEWER };
enum { ALLPLAY_OTA_NATIVE, ALLPLAY_OTA_MISSING, ALLPLAY_OTA_HIDDEN, ALLPLAY_OTA_VISIBLE };
// These preferences survive either process restarting on this display.
#define ALLPLAY_LAST_LAYOUT_ATOM "_ALLPLAY_LAST_LAYOUT_V1" // 1 right, 2 full
#define ALLPLAY_RESTORE_ATOM "_ALLPLAY_RESTORE_V1" // [auto restore on entry, delay in seconds]
#define ALLPLAY_FIXED_SIZE_ATOM "_ALLPLAY_FIXED_SIZE_V1" // [keep manually selected size]
// Viewer-owned preference. One means enable the in-process service-mode
// geofence hook; zero or missing keeps the original QtCar check.
#define ALLPLAY_GEOFENCE_ATOM "_ALLPLAY_GEOFENCE_V1" // [enabled]
enum {
    ALLPLAY_RESTORE_MIN_SECONDS = 1,
    ALLPLAY_RESTORE_MAX_SECONDS = 10,
    ALLPLAY_RESTORE_DEFAULT_SECONDS = 5
};
// The offscreen viewer owns this selection. Only that window receives the
// format-32 ClientMessages [phase | slot bit, local x, local y, width, height].
#define ALLPLAY_TOUCH_ATOM "_ALLPLAY_TOUCH_V1"
enum {
    ALLPLAY_DOWN = 1, ALLPLAY_MOVE, ALLPLAY_UP, ALLPLAY_CANCEL,
    ALLPLAY_SECOND = 0x100,
    // During a temporary popup only accept taps on the expand button.
    ALLPLAY_EXPAND_ONLY = 0x200
};

enum { ALLPLAY_EXPAND = 1, ALLPLAY_SHRINK };
enum {
    ALLPLAY_CONTROLS = 1, ALLPLAY_CAN_EXPAND = 2, ALLPLAY_WIDE = 4,
    ALLPLAY_MULTITOUCH = 8,
    // The minimized AppWindow is narrow, but the next presentation is wide.
    ALLPLAY_KEEP_WIDE_VIDEO = 16,
    // Toggle on each actual return for a parking or driver warning.
    // The viewer can detect a round trip even if X coalesces
    // both layout updates into one property read. Not a permission flag.
    ALLPLAY_ASSIST_RETURN = 32
};
