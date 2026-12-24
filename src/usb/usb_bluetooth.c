#define _GNU_SOURCE
#include "usb_bluetooth.h"
#include "radio_snapshot.h"
#include "usb_output.h"
#include "usb_source.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define LETTERS "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
#define DIGITS "0123456789"

static bool text(int rootfd, const char *path, char *buf, size_t size) {
    int fd = usb_source(rootfd, path);
    if (fd < 0) return false;
    ssize_t n = read(fd, buf, size);
    close(fd);
    if (n <= 0 || (size_t)n >= size || memchr(buf, 0, n)) return false;
    if (buf[n-1] == '\n') --n;
    buf[n] = 0;
    return n != 0;
}

static const char *marker(int rootfd, const char *path, char buf[10]) {
    if (!text(rootfd, path, buf, 10) || strncmp(buf, "hci", 3) || !buf[3] ||
        (buf[3] == '0' && buf[4]) || strspn(buf + 3, DIGITS) != strlen(buf + 3) ||
        strtoul(buf + 3, NULL, 10) >= 65535) return NULL;
    return buf;
}

// USB interface uevents use unpadded hexadecimal PRODUCT=vendor/product/bcdDevice.
static bool product(const char *p, char ids[3][7]) {
    for (int i = 0; i < 3; ++i) {
        size_t n = strspn(p, DIGITS "abcdefABCDEF");
        if (!n || n > 4 || p[n] != (i == 2 ? 0 : '/')) return false;
        snprintf(ids[i], 7, "0x%04X", (unsigned)strtoul(p, NULL, 16));
        p += n + 1;
    }
    return true;
}

static void controller(FILE *out, int rootfd, const char *seat, const char *hci) {
    char path[96], buf[4097], ids[3][7];
    const char *driver = "unknown";
    bool usb = false;
    if (hci) {
        snprintf(path, sizeof path, "/sys/class/bluetooth/%s/device/uevent", hci);
        if (text(rootfd, path, buf, sizeof buf)) {
            // Never copy the uevent, modalias, device name or serial number.
            char *p = buf, *line;
            while ((line = strsep(&p, "\n"))) {
                if (!strncmp(line, "PRODUCT=", 8)) usb = product(line + 8, ids);
                if (!strncmp(line, "DRIVER=", 7)) {
                    size_t n = strspn(line + 7, LETTERS DIGITS "_-");
                    if (n && n <= 32 && !line[7+n]) driver = line + 7;
                }
            }
        }
    }
    fprintf(out, "sysfs seat=%s hci=%s driver=%s usb_vid=%s usb_pid=%s usb_revision=%s\n",
            seat, hci ? hci : "unknown", driver, usb ? ids[0] : "unknown",
            usb ? ids[1] : "unknown", usb ? ids[2] : "unknown");
}

static bool valid_snapshot(const char *p) {
    static const char *const labels[] = {"allplay ", "front ", "rear "};
    for (size_t i = 0; i < sizeof labels / sizeof *labels; ++i) {
        size_t len = strlen(labels[i]);
        if (strncmp(p, labels[i], len)) return false;
        p += len;
        for (;;) {
            size_t key = strspn(p, LETTERS DIGITS "_");
            if (!key || p[key] != '=') return false;
            p += key + 1;
            size_t value = strspn(p, LETTERS DIGITS "._+()-");
            if (!value) return false;
            p += value;
            if (*p != ' ') break;
            ++p;
        }
        if (*p != (i == 2 ? 0 : '\n')) return false;
        ++p;
    }
    return true;
}

void usb_bluetooth(int rootfd, int logs) {
    char front[10], rear[10], snapshot[RADIO_SNAPSHOT_MAX], buf[RADIO_SNAPSHOT_MAX + 512];
    const char *a = marker(rootfd, "/var/run/btd/bt-front", front);
    const char *b = marker(rootfd, "/var/run/btd-rear/bt-rear", rear);
    if (a && b && !strcmp(a, b)) a = b = NULL;
    FILE *out = fmemopen(buf, sizeof buf, "w");
    if (!out) return;
    controller(out, rootfd, "front", a);
    controller(out, rootfd, "rear", b);
    bool live = radio_read_at(rootfd, BLUETOOTH_SNAPSHOT_PATH + 1, snapshot, sizeof snapshot, geteuid());
    fprintf(out, "%s\n", live && valid_snapshot(snapshot) ? snapshot : "allplay runtime=unavailable");
    if (!fclose(out)) usb_save(logs, "bluetooth.log", buf, strlen(buf));
}
