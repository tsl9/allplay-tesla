// While OTA blocking is enabled, replace Odin's cloud Rboot task with a copy
// that exits immediately (exit code 0) and no longer grants the software
// update or R&D principals. The task can no longer reach cid.RebootCid, so
// no /sbin/reboot is requested. The factory file is never modified: only a
// bind mount hides it, and the original is kept at /tmp/PROC_ICE_X_REBOOT.py.orig.
#define _GNU_SOURCE
#include "rootd_rebootguard.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef ROOTD_REBOOTGUARD_TEST
#define TASK_TARGET "PROC_ICE_X_REBOOT.py"
#define TASK_RUNNING "PROC_ICE_X_REBOOT.py.running"
#define TASK_ORIG "PROC_ICE_X_REBOOT.py.orig"
#define XPIN_CONTROL "xpin-control"
#else
#define TASK_TARGET "/opt/odin/odin_bundle/odin_bundle/networks/Common/tasks/PROC_ICE_X_REBOOT.py"
#define TASK_RUNNING "/tmp/PROC_ICE_X_REBOOT.py"
#define TASK_ORIG "/tmp/PROC_ICE_X_REBOOT.py.orig"
#define XPIN_CONTROL "/sys/kernel/security/xpin/control"
#endif

#define TASK_ASSET "PROC_ICE_X_REBOOT.py"
#define XPIN_LIST "rebootguard.xpin"
// XPin resolves list entries in rootd's root namespace. The kernel reports
// the imported exception as "inherit /PROC_ICE_X_REBOOT.py" because /tmp is
// its tmpfs root for this path.
#define XPIN_LINE "inherit /tmp/PROC_ICE_X_REBOOT.py"
#define XPIN_IOC_ADD_EXCEPTIONS _IOW('X', 0x01, unsigned int)

static bool xpin_done;
static bool xpin_error_logged;
static bool restart_pending;

static void rg_log(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    fputs("allplay-rootd: rebootguard: ", stderr);
    vfprintf(stderr, fmt, ap);
    fputc('\n', stderr);
    va_end(ap);
    fflush(stderr);
}

static const char *root_base(void) {
    const char *base = getenv("ALLPLAY_ROOTD_BASE");
    return (base && *base) ? base : "/tmp/allplay-tesla";
}

static bool has_asset(char asset[PATH_MAX]) {
    int n = snprintf(asset, PATH_MAX, "%s/%s", root_base(), TASK_ASSET);
    return n > 0 && n < PATH_MAX;
}

static bool same_file(const char *a, const char *b) {
    struct stat sa, sb;
    return stat(a, &sa) == 0 && stat(b, &sb) == 0 &&
           sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino;
}

static bool same_contents(const char *a, const char *b) {
    int fa = open(a, O_RDONLY | O_CLOEXEC);
    if (fa < 0) return false;
    int fb = open(b, O_RDONLY | O_CLOEXEC);
    if (fb < 0) {
        close(fa);
        return false;
    }
    struct stat sa, sb;
    bool same = fstat(fa, &sa) == 0 && fstat(fb, &sb) == 0 && sa.st_size == sb.st_size;
    char ba[8192], bb[8192];
    while (same) {
        ssize_t na = read(fa, ba, sizeof ba);
        ssize_t nb = read(fb, bb, sizeof bb);
        if (na < 0 || nb < 0 || na != nb) {
            same = false;
            break;
        }
        if (na == 0) break;
        if (memcmp(ba, bb, (size_t)na)) same = false;
    }
    close(fa);
    close(fb);
    return same;
}

static bool copy_file(const char *src, const char *dst, mode_t mode) {
    int in = open(src, O_RDONLY | O_CLOEXEC);
    if (in < 0) {
        rg_log("open %s: %s", src, strerror(errno));
        return false;
    }
    int out = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, mode);
    if (out < 0) {
        rg_log("open %s: %s", dst, strerror(errno));
        close(in);
        return false;
    }
    char buf[8192];
    bool ok = true;
    for (;;) {
        ssize_t n = read(in, buf, sizeof buf);
        if (n == 0) break;
        if (n < 0) {
            if (errno == EINTR) continue;
            rg_log("read %s: %s", src, strerror(errno));
            ok = false;
            break;
        }
        ssize_t done = 0;
        while (done < n) {
            ssize_t put = write(out, buf + done, (size_t)(n - done));
            if (put < 0) {
                if (errno == EINTR) continue;
                rg_log("write %s: %s", dst, strerror(errno));
                ok = false;
                break;
            }
            done += put;
        }
        if (!ok) break;
    }
    if (ok && fchmod(out, mode) != 0) {
        rg_log("chmod %s: %s", dst, strerror(errno));
        ok = false;
    }
    close(in);
    if (close(out) != 0) ok = false;
    return ok;
}

static bool add_xpin_exception(void) {
    if (xpin_done) return true;
    char list[PATH_MAX];
    if (snprintf(list, sizeof list, "%s/%s", root_base(), XPIN_LIST) >= (int)sizeof list)
        return false;
    FILE *file = fopen(list, "w");
    if (!file) {
        rg_log("cannot write XPin list %s: %s", list, strerror(errno));
        return false;
    }
    fputs("## XPin Exceptions List\n" XPIN_LINE "\n", file);
    if (fclose(file) != 0) {
        rg_log("write XPin list %s: %s", list, strerror(errno));
        return false;
    }
    chmod(list, 0600);
    int cfd = open(XPIN_CONTROL, O_RDONLY | O_CLOEXEC);
    if (cfd < 0) {
        if (errno == ENOENT) {
            xpin_done = true; // No XPin on this kernel.
            return true;
        }
        rg_log("open %s: %s", XPIN_CONTROL, strerror(errno));
        return false;
    }
    int lfd = open(list, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (lfd < 0) {
        rg_log("open %s: %s", list, strerror(errno));
        close(cfd);
        return false;
    }
    unsigned int fd = (unsigned int)lfd;
    int rc = ioctl(cfd, XPIN_IOC_ADD_EXCEPTIONS, &fd);
    const int saved = errno;
    if (rc < 0 && saved != EINPROGRESS && saved != EALREADY) {
        if (!xpin_error_logged) rg_log("XPin exception import: %s", strerror(saved));
        xpin_error_logged = true;
    } else {
        xpin_done = true;
        rg_log("XPin exception added: %s", XPIN_LINE);
    }
    close(lfd);
    close(cfd);
    return rc == 0 || saved == EINPROGRESS || saved == EALREADY;
}

#ifdef ROOTD_REBOOTGUARD_TEST
extern bool rebootguard_test_restart(void);
static bool restart_odin(void) {
    return rebootguard_test_restart();
}
#else
static bool restart_odin(void) {
    pid_t child = fork();
    if (child < 0) {
        rg_log("fork sv: %s", strerror(errno));
        return false;
    }
    if (child == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        execl("/sbin/sv", "sv", "-w", "10", "restart", "/etc/sv/odin-engine",
              (char *)NULL);
        _exit(127);
    }
    int status = 0;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) {
            rg_log("waitpid sv: %s", strerror(errno));
            return false;
        }
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        rg_log("sv restart odin-engine failed (status 0x%x)", status);
        return false;
    }
    return true;
}
#endif

static bool task_is_current(void) {
    char asset[PATH_MAX];
    return has_asset(asset) && same_file(TASK_TARGET, TASK_RUNNING) &&
           same_contents(asset, TASK_RUNNING);
}

static bool ensure_enabled(void) {
    char asset[PATH_MAX];
    if (!has_asset(asset)) return false;
    if (!add_xpin_exception()) return false;
    if (access(asset, R_OK) != 0) {
        rg_log("missing packaged replacement %s", asset);
        return false;
    }
    if (access(TASK_ORIG, F_OK) != 0) {
        if (same_file(TASK_TARGET, TASK_RUNNING)) {
            rg_log("original backup is missing while the bind mount is active");
            return false;
        }
        struct stat st;
        mode_t mode = 0644;
        if (stat(TASK_TARGET, &st) == 0) mode = st.st_mode & 07777;
        if (!copy_file(TASK_TARGET, TASK_ORIG, mode)) return false;
        rg_log("saved original task at %s", TASK_ORIG);
    }
    if (!same_contents(asset, TASK_RUNNING)) {
        if (!copy_file(asset, TASK_RUNNING, 0755)) return false;
        rg_log("installed replacement task at %s", TASK_RUNNING);
    }
    if (chmod(TASK_RUNNING, 0755) != 0) {
        rg_log("chmod %s: %s", TASK_RUNNING, strerror(errno));
        return false;
    }
    if (!same_file(TASK_TARGET, TASK_RUNNING)) {
        if (mount(TASK_RUNNING, TASK_TARGET, NULL, MS_BIND, NULL) < 0) {
            rg_log("bind mount %s: %s", TASK_TARGET, strerror(errno));
            return false;
        }
        if (!same_file(TASK_TARGET, TASK_RUNNING)) {
            rg_log("bind mount verification failed");
            umount2(TASK_TARGET, MNT_DETACH);
            return false;
        }
        rg_log("bind mounted %s at %s", TASK_RUNNING, TASK_TARGET);
    }
    return true;
}

bool rootd_rebootguard_set(bool enabled) {
    if (!enabled) {
        if (same_file(TASK_TARGET, TASK_RUNNING)) {
            if (umount2(TASK_TARGET, MNT_DETACH | UMOUNT_NOFOLLOW) < 0) {
                rg_log("umount %s: %s", TASK_TARGET, strerror(errno));
                return false;
            }
            if (same_file(TASK_TARGET, TASK_RUNNING)) {
                rg_log("unmount verification failed");
                return false;
            }
            restart_pending = true;
        }
        if (!restart_pending) return true;
        if (!restart_odin()) return false;
        restart_pending = false;
        rg_log("disabled: restored the original Odin PROC_ICE_X_REBOOT task");
        return true;
    }
    bool current = task_is_current();
    if (!ensure_enabled()) {
        rg_log("interception setup failed");
        return false;
    }
    if (!task_is_current()) {
        rg_log("interception verification failed");
        return false;
    }
    if (!current) restart_pending = true;
    if (!restart_pending) return true;
    if (!restart_odin()) return false;
    restart_pending = false;
    rg_log("enabled: intercepting Odin PROC_ICE_X_REBOOT");
    return true;
}
