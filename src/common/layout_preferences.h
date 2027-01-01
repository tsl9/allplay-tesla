#pragma once

#include "layout_protocol.h"
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <stdbool.h>
#include <string.h>
#include <time.h>

static inline unsigned long allplay_boot_seconds(void) {
    struct timespec ts;
    return clock_gettime(CLOCK_BOOTTIME, &ts) == 0 ? (unsigned long)ts.tv_sec : 0;
}

// Xlib returns format-32 CARDINALs as native unsigned longs.
static inline bool allplay_read_cardinals(Display *d, Atom atom, unsigned long *out,
                                          unsigned long length) {
    Atom type;
    int format;
    unsigned long count, extra;
    unsigned char *data = NULL;
    bool valid = XGetWindowProperty(d, DefaultRootWindow(d), atom, 0, length, False,
                                    XA_CARDINAL, &type, &format, &count, &extra, &data) == Success &&
                 data && type == XA_CARDINAL && format == 32 && count == length && !extra;
    if (valid) memcpy(out, data, length * sizeof(*out));
    if (data) XFree(data);
    return valid;
}

typedef struct {
    bool enabled;
    unsigned seconds;
} AllPlayRestoreSettings;

static inline AllPlayRestoreSettings allplay_read_restore(Display *d, Atom atom) {
    AllPlayRestoreSettings settings = {true, ALLPLAY_RESTORE_DEFAULT_SECONDS};
    unsigned long values[2];
    if (allplay_read_cardinals(d, atom, values, 2) && values[0] <= 1 &&
        values[1] >= ALLPLAY_RESTORE_MIN_SECONDS && values[1] <= ALLPLAY_RESTORE_MAX_SECONDS) {
        settings.enabled = values[0] != 0;
        settings.seconds = (unsigned)values[1];
    }
    return settings;
}

static inline bool allplay_read_fixed_size(Display *d, Atom atom) {
    unsigned long enabled = 0;
    return allplay_read_cardinals(d, atom, &enabled, 1) && enabled == 1;
}

static inline bool allplay_read_geofence(Display *d, Atom atom) {
    unsigned long enabled = 0;
    return allplay_read_cardinals(d, atom, &enabled, 1) && enabled == 1;
}
