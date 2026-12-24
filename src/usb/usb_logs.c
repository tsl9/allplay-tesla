#define _GNU_SOURCE
#include "usb_logs.h"
#include "usb_bluetooth.h"
#include "usb_output.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <strings.h>
#include <sys/stat.h>
#include <unistd.h>

// Compare a prefix or copy the rest in bounded chunks. Take the length
// from the opening stat so active writers cannot keep this scan running.
static bool transfer(int src, int dst, off_t start, off_t end, bool compare) {
    char buf[65536], old[sizeof buf];
    while (start < end) {
        size_t size = end - start > (off_t)sizeof buf ? sizeof buf : (size_t)(end - start);
        ssize_t n = pread(src, buf, size, start);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        if (compare) {
            if (pread(dst, old, n, start) != n || memcmp(buf, old, n)) return false;
        } else if (!usb_write_all(dst, buf, n)) return false;
        start += n;
    }
    return true;
}

static void update_log(int dir, const char *name, int src, off_t size) {
    int dst = usb_existing(dir, name, -1);
    if (dst >= 0) {
        struct stat old;
        bool prefix = !fstat(dst, &old) && old.st_size <= size &&
                      transfer(src, dst, 0, old.st_size, true);
        close(dst);
        if (prefix && old.st_size == size) return;
        // Append only to the same single-link log. Replace rotated, truncated
        // or edited logs atomically instead of leaving an old suffix.
        if (prefix && old.st_nlink == 1) {
            dst = openat(dir, name, O_WRONLY | O_APPEND | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC | O_NOCTTY);
            struct stat now;
            if (dst >= 0 && !fstat(dst, &now) && S_ISREG(now.st_mode) && now.st_nlink == 1 &&
                old.st_dev == now.st_dev && old.st_ino == now.st_ino && old.st_size == now.st_size) {
                if (transfer(src, dst, now.st_size, size, false)) fsync(dst);
                close(dst);
                return;
            }
            if (dst >= 0) close(dst);
        }
    }
    dst = usb_stage(dir, name);
    if (dst >= 0) usb_publish(dir, dst, name, transfer(src, dst, 0, size, false), false);
}

static void sync_log(int source, const char *file, int dir, const char *name) {
    struct stat st;
    if (fstatat(source, file, &st, AT_SYMLINK_NOFOLLOW) || !S_ISREG(st.st_mode) ||
        st.st_nlink != 1) return;
    int fd = openat(source, file, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | O_NOCTTY);
    if (fd < 0) return;
    if (fstat(fd, &st) || !S_ISREG(st.st_mode) || st.st_nlink != 1 || st.st_size < 0) {
        close(fd);
        return;
    }
    update_log(dir, name, fd, st.st_size);
    close(fd);
}

void usb_logs(int rootfd, int volume) {
    int debug = usb_directory(volume, "allplay-debug");
    if (debug < 0) return;
    int logs = usb_directory(debug, "logs");
    close(debug);
    if (logs < 0) return;
    // Only top-level, current log files. Never traverse application state,
    // identity, pairing directories or symlinks provided by the mount.
    int base = openat(rootfd, "tmp/allplay-tesla", O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (base >= 0) {
        DIR *dir = fdopendir(base);
        if (dir) {
            struct dirent *entry;
            while ((entry = readdir(dir))) {
                const char *name = entry->d_name;
                size_t n = strlen(name);
                if (*name != '.' && n > 4 && !strcmp(name + n - 4, ".log") &&
                    strcmp(name, "allplay-usb.log") && strcmp(name, "qtcar.log") &&
                    strcasecmp(name, "bluetooth.log"))
                    sync_log(base, name, logs, name);
            }
            closedir(dir);
        } else close(base);
    }
    sync_log(rootfd, "run/allplay-usb.log", logs, "allplay-usb.log");
    usb_bluetooth(rootfd, logs);
    // svlogd keeps the live service log in current, separate from archives.
    sync_log(rootfd, "var/log/qtcar/current", logs, "qtcar.log");
    close(logs);
}
