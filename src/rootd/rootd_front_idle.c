// QtCar uses different service requests for display sleep and a user
// disconnect, but both can produce the same AutoConnectSM reason string.
// Correlate only a fresh BlueZ event. Never replay a block at daemon startup.
#define _GNU_SOURCE
#include "rootd_front_idle.h"
#include <fcntl.h>
#include <pwd.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum Source { GUI, CLIENT, STACK };
typedef struct {
    long long display, idle, manager, disconnect, hid, native;
    bool manual, ambiguous;
} Evidence;

// Use svlogd's common wall clock (including its zone), not the inner
// timestamps: the GUI and the Bluetooth service can use different zones.
static long long timestamp(const char *line) {
    struct tm tm = {0};
    char *end = strptime(line, "%Y-%m-%d_%H:%M:%S", &tm);
    if (end != line + 19 || *end != '.' || strspn(end + 1, "0123456789") != 5 ||
        (line[25] != '-' && line[25] != '+') || strptime(line + 25, "%z", &tm) != line + 30)
        return -1;
    long offset = tm.tm_gmtoff;
    return ((long long)timegm(&tm) - offset) * 1000 +
           (line[20] - '0') * 100 + (line[21] - '0') * 10 + line[22] - '0';
}

static void record(Evidence *e, long long *slot, long long when) {
    if (*slot) e->ambiguous = true;
    *slot = when;
}

static bool starts(const char *s, const char *prefix) {
    return !strncmp(s, prefix, strlen(prefix));
}

static void observe(Evidence *e, const FrontBlock *block, enum Source source, char *line) {
    size_t n = strlen(line);
    if (n < 32 || line[30] != ' ') return;
    char *msg = line + 31;
    if (source != STACK) {
        if (n < 45 || msg[12] != '\t') return;
        msg += 13;
    }
    if (!starts(msg, "[Bluetooth") && !starts(msg, "[BtBluezStack]")) return;
    long long t = timestamp(line);
    if (t < block->wall_ms - 6000) return;
    while (n && (line[n-1] == ' ' || line[n-1] == '\r')) line[--n] = 0;
    if (source == GUI) {
        if (!strcmp(msg, "[BluetoothManager] INFO Going to Idle for DisplayOff"))
            record(e, &e->display, t);
    } else if (source == CLIENT) {
        const char *rpc = "[BluetoothImpl] INFO virtual void BluetoothImpl::";
        if (starts(msg, rpc)) {
            const char *call = msg + strlen(rpc);
            if (!strcmp(call, "goIdle(ServiceCallContext*)")) record(e, &e->idle, t);
            else if (!strcmp(call, "disconnectAllHidDevices(ServiceCallContext*)")) record(e, &e->hid, t);
            else if (starts(call, "disconnect(") || starts(call, "disconnectByAddr(") ||
                     starts(call, "forgetDevice") || starts(call, "connectByAddr(") ||
                     starts(call, "connectDevice(") || starts(call, "startInquiryScan("))
                e->manual = true;
        } else if (!strcmp(msg, "[BluetoothManager] INFO smGoIdle")) record(e, &e->manager, t);
        else if (!strcmp(msg, "[BluetoothManager] INFO disconnectDevice")) record(e, &e->disconnect, t);
        else if (starts(msg, "[BluetoothManager] INFO smDisconnectDevice") ||
                 starts(msg, "[BluetoothManager] INFO smForgetDevice")) e->manual = true;
    } else {
        const char *prefix = "[BtBluezStack]: INFO disconnectDevice \"";
        if (!starts(msg, prefix)) return;
        char *raw = msg + strlen(prefix), mac[18];
        size_t len = strlen(raw);
        if (!len || raw[len-1] != '"') { e->ambiguous = true; return; }
        raw[len-1] = 0;
        if (!allplay_normalize_address(raw, mac)) { e->ambiguous = true; return; }
        for (int i = 2; i < 17; i += 3) mac[i] = '_';
        if (strcmp(mac, block->id)) e->ambiguous = true;
        record(e, &e->native, t);
    }
}

// Read a bounded tail only after the selected controller reports a block.
// Never follow a link, read an archive, or propagate log text to rootd.log.
static bool inspect(int base, uid_t writer, enum Source source, const FrontBlock *block,
                    Evidence *e, char *buf, size_t limit) {
    const char *dir[] = {"qtcar", "qtcar-bluetooth", "btd"};
    int fd = -1, parent = openat(base, dir[source], O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (parent < 0) return false;
    struct stat st;
    if (!fstat(parent, &st) && st.st_uid == writer && !(st.st_mode & 022))
        fd = openat(parent, "current", O_RDONLY | O_CLOEXEC | O_NONBLOCK | O_NOFOLLOW);
    close(parent);
    if (fd < 0) return false;
    bool ok = !fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_uid == writer &&
              st.st_nlink == 1 && !(st.st_mode & 022) && st.st_size > 0;
    size_t size = ok && st.st_size > (off_t)limit ? limit : ok ? (size_t)st.st_size : 0;
    ok = size && pread(fd, buf, size, st.st_size - size) == (ssize_t)size;
    close(fd);
    if (!ok || memchr(buf, 0, size) || buf[size-1] != '\n') return false;
    buf[size] = 0;
    char *p = buf, *line;
    if (st.st_size > (off_t)size) strsep(&p, "\n");
    while ((line = strsep(&p, "\n"))) observe(e, block, source, line);
    return true;
}

const char *rootd_front_block_logs(const FrontBlock *block, int logdir, uid_t writer) {
    enum { LIMIT = 256 * 1024 };
    char *buf = malloc(LIMIT + 1);
    if (!buf) return "native-log-memory";
    Evidence e = {0};
    bool client = inspect(logdir, writer, CLIENT, block, &e, buf, LIMIT);
    bool stack = inspect(logdir, writer, STACK, block, &e, buf, LIMIT);
    // A genuine timeout with no native disconnect keeps its existing path.
    bool idle = !block->timeout || e.idle || e.manager || e.disconnect || e.native;
    bool gui = !idle || inspect(logdir, writer, GUI, block, &e, buf, LIMIT);
    free(buf);
    if (e.manual) return "manual-or-device-request";
    if (e.ambiguous) return "ambiguous-disconnect";
    if (!client || !stack || !gui) return "native-log-unavailable";
    if (!idle) return NULL;
    if (!e.display || !e.idle || !e.manager || !e.disconnect || !e.hid || !e.native)
        return "display-off-not-confirmed";
    if (llabs(e.display - e.idle) > 250 || e.manager < e.idle || e.disconnect < e.manager ||
        e.disconnect - e.idle > 500 || e.hid < e.idle || e.hid - e.idle > 1000 ||
        llabs(e.native - e.disconnect) > 250 || e.native > block->wall_ms + 100 ||
        block->wall_ms - e.native > 5000) return "disconnect-timing-mismatch";
    return NULL;
}

const char *rootd_front_block_reason(const FrontBlock *block, long long monotonic_ms) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts) ||
        llabs((long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000 - block->wall_ms -
              (monotonic_ms - block->mono_ms)) > 1000) return "disconnect-clock-changed";
    struct passwd entry, *user = NULL;
    char buf[4096];
    if (getpwnam_r("log", &entry, buf, sizeof buf, &user) || !user) return "log-owner-unknown";
    int dir = open("/var/log", O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    if (dir < 0) return "native-log-unavailable";
    const char *reason = rootd_front_block_logs(block, dir, user->pw_uid);
    close(dir);
    return reason;
}
