// GN QCA7605 v2 on the TCU H4 tunnel. The wire format follows Linux
// drivers/bluetooth/btqca.c. This path never writes a firmware file, changes
// the kernel UART module parameters or opens the live tunnel as a second reader.
#define _GNU_SOURCE
#include "rootd_front_load.h"
#include "rootd_front_guard.h"

#include <bluetooth/bluetooth.h>
#include <bluetooth/hci.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <openssl/sha.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <termios.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

enum { PATCH_SIZE = 138108, NVM_SIZE = 3972, SEGMENT = 243, QCA = 0xfc00,
       SET_BAUD = 0xfc48, BAUD_3M = 0x0e };
struct TcuFiles {
    unsigned char patch[PATCH_SIZE], nvm[NVM_SIZE];
};

// The TCU and local UART have different RF settings despite the same TLV
// sizes. Restrict downloads to the exact stock pair tested on this transport.
static bool stock_file(const char *alias, unsigned char *buf, size_t size, const char *digest) {
    char path[PATH_MAX];
    struct stat st;
    if (!realpath(alias, path) || strncmp(path, "/lib/firmware/qca/", 18)) return false;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY);
    if (fd < 0) return false;
    bool ok = fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && !st.st_uid &&
              !(st.st_mode & 022) && st.st_size == (off_t)size &&
              read(fd, buf, size) == (ssize_t)size;
    close(fd);
    unsigned char hash[SHA256_DIGEST_LENGTH];
    if (!ok || !SHA256(buf, size, hash)) return false;
    char hex[2 * sizeof hash + 1];
    for (size_t i = 0; i < sizeof hash; ++i) snprintf(hex + 2*i, 3, "%02x", hash[i]);
    return !strcmp(hex, digest);
}

static bool stock_pair(TcuFiles *files) {
    return stock_file("/lib/firmware/qca/gnbtfw20.tlv", files->patch, PATCH_SIZE,
                      "3ad0bb6e6029f9c58e5f822b4953b0e2b8756aaa7eb765310cf8ecf4e5d42ccb") &&
           stock_file("/lib/firmware/qca/gnnv20_tcu.bin", files->nvm, NVM_SIZE,
                      "4fe718342458d5e71e9d7942329104a9655be581f4d407c1f71dfee2f0b0dbf4");
}

static long long millis(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

// The tunnel is a byte stream. A single read can contain a fragment of
// an event or multiple events. Bound the whole packet by one deadline.
static bool move_bytes(int fd, uint8_t *bytes, size_t count, bool tx, long long until) {
    struct pollfd p = {fd, tx ? POLLOUT : POLLIN, 0};
    while (count) {
        long long left = until - millis();
        if (left <= 0) return false;
        int result = poll(&p, 1, (int)left);
        if (result < 0 && errno == EINTR) continue;
        if (result != 1 || !(p.revents & p.events) ||
            (p.revents & (POLLHUP | POLLERR | POLLNVAL))) return false;
        ssize_t n = tx ? write(fd, bytes, count) : read(fd, bytes, count);
        if (n < 0 && (errno == EAGAIN || errno == EINTR)) continue;
        if (n <= 0) return false;
        count -= n;
        bytes += n;
    }
    return true;
}

static int exchange(int fd, uint16_t op, const uint8_t *data, size_t size,
                    uint8_t reply[16], long long deadline) {
    uint8_t cmd[4 + SEGMENT + 2] = {HCI_COMMAND_PKT, op & 255, op >> 8, size};
    if (size > sizeof cmd - 4) return -1;
    if (size) memcpy(cmd + 4, data, size);
    long long until = millis() + (op == QCA && size > 1 && reply ? 3000 : 1200);
    if (deadline < until) until = deadline;
    if (!move_bytes(fd, cmd, size + 4, true, until)) return -1;
    if (!reply) return 0;
    if (op == SET_BAUD) {
        // TCU forwards the QCA speed command to the physical UART. A PTY
        // baud setting alone does not switch the ROM out of 115200 baud.
        struct termios tty;
        if (tcgetattr(fd, &tty) || cfsetspeed(&tty, B3000000) ||
            tcsetattr(fd, TCSANOW, &tty)) return -1;
        usleep(50000);
    }
    int vendor = 0;
    for (;;) {
        uint8_t pkt[3 + UINT8_MAX];
        if (!move_bytes(fd, pkt, 3, false, until) || pkt[0] != HCI_EVENT_PKT ||
            !move_bytes(fd, pkt + 3, pkt[2], false, until)) {
            fprintf(stderr, "allplay-rootd: front Bluetooth: direct incomplete H4 reply "
                    "op=%04x vendor_len=%d\n", op, vendor);
            return -1;
        }
        int n = 3 + pkt[2];
        if (pkt[1] == EVT_VENDOR && op == SET_BAUD && !vendor && n == 5 &&
            pkt[3] == 0x92 && pkt[4] == 1) {
            vendor = 1;
            reply[0] = 0;
            continue;
        }
        if (pkt[1] == EVT_VENDOR && op == QCA && !vendor && n >= 5 && n <= 19) {
            vendor = n - 3;
            memcpy(reply, pkt + 3, vendor);
            continue;
        }
        if (pkt[1] != EVT_CMD_COMPLETE || n < 7 || n > 22 || bt_get_le16(pkt + 4) != op) {
            fprintf(stderr, "allplay-rootd: front Bluetooth: direct unexpected H4 response "
                    "op=%04x event=%02x len=%d\n", op, pkt[1], pkt[2]);
            return -1;
        }
        if (vendor) return n == 7 && !pkt[6] ? vendor : -1;
        if (op == SET_BAUD)
            fprintf(stderr, "allplay-rootd: front Bluetooth: direct baud reply len=%d "
                    "status=%02x mode=%02x\n", n - 6, pkt[6], n > 7 ? pkt[7] : 0);
        memcpy(reply, pkt + 6, n - 6);
        return n - 6;
    }
}

static bool address_matches(int fd, const AllplayAdapter *a, uint8_t addr[6], long long until) {
    uint8_t reply[16];
    if (exchange(fd, 0x1009, NULL, 0, reply, until) != 7 || reply[0]) return false;
    const uint8_t *b = reply + 1;
    char text[18];
    snprintf(text, sizeof text, "%02X:%02X:%02X:%02X:%02X:%02X", b[5], b[4], b[3], b[2], b[1], b[0]);
    if (strcmp(text, a->address)) return false;
    memcpy(addr, b, 6);
    return true;
}

static bool version_matches(int fd, uint16_t patch, long long until) {
    uint8_t r[16], request = 0x19;
    int n = exchange(fd, QCA, &request, 1, r, until);
    const uint8_t *v;
    if (n == 15 && !r[0] && r[1] == 0x19 && r[2] == 12) v = r + 3;
    else if (n == 14 && !r[0] && r[1] == 2) v = r + 2;
    else return false;
    return bt_get_le32(v) == 0x12 && bt_get_le16(v + 4) == patch &&
           bt_get_le16(v + 6) == 0x0200 && bt_get_le32(v + 8) == 0x400b0200;
}

static bool transfer(int fd, const uint8_t *tlv, size_t total, bool patch, long long deadline) {
    for (size_t offset = 0; offset < total; offset += SEGMENT) {
        size_t size = total - offset;
        if (size > SEGMENT) size = SEGMENT;
        bool ack = !patch || offset + size == total;
        uint8_t data[SEGMENT + 2] = {0x1e, size}, r[16] = {0};
        memcpy(data + 2, tlv + offset, size);
        int n = exchange(fd, QCA, data, size + 2, ack ? r : NULL, deadline);
        if (n < 0 || (ack && !((n == 2 && !r[0] && r[1] == 0x1e) ||
            (n == 3 && !r[0] && (r[1] == 4 || r[1] == 0x1e) && !r[2]) ||
            (n == 4 && !r[0] && r[1] == 0x1e && r[2] == 1 && !r[3])))) {
            fprintf(stderr, "allplay-rootd: front Bluetooth: direct %s offset=%zu reply_len=%d "
                    "status=%02x type=%02x result=%02x\n",
                    patch ? "patch" : "nvm", offset, n, r[0], r[1], r[2]);
            return false;
        }
        // The patch header requests no intermediate events. Pace H4 at
        // less than the native 3 Mbaud and wait for the final result.
        if (!ack) usleep(1200);
    }
    return true;
}

static const char *load_pair(int fd, const AllplayAdapter *a, TcuFiles *files) {
    long long until = millis() + 9000;
    uint8_t r[16], addr[6];
    if (!address_matches(fd, a, addr, until)) return "address-check";
    if (exchange(fd, 0x1001, NULL, 0, r, until) != 9 || r[0] ||
        bt_get_le16(r + 5) != 29 || bt_get_le16(r + 7) != 0x0fb9) return "local-version";
    if (!version_matches(fd, 0x0fb9, until)) return "rom-version";

    // In this pinned pair the first NVM tag is the factory address field.
    // Keep the controller's own address in this in-memory copy only.
    if (files->patch[14] != 3 || bt_get_le16(files->nvm + 4) != 2 ||
        bt_get_le16(files->nvm + 6) != 6) return "image-layout";
    uint8_t speed = BAUD_3M;
    int n = exchange(fd, SET_BAUD, &speed, 1, r, until);
    // This TCU can complete 0xfc48 with a single 01. It is not proof of
    // a rate change. Require a fresh chip-specific reply on the new link.
    if (!((n == 1 && (r[0] == 0 || r[0] == 1)) ||
          (n == 2 && !r[0] && r[1] == 1))) return "baud-rate";
    if (!version_matches(fd, 0x0fb9, until)) return "baud-confirm";
    memcpy(files->nvm + 16, addr, sizeof addr);
    if (!transfer(fd, files->patch, PATCH_SIZE, true, until)) return "patch-transfer";
    if (!transfer(fd, files->nvm, NVM_SIZE, false, until)) return "nvm-transfer";
    if (exchange(fd, 0x0c03, NULL, 0, r, until) != 1 || r[0]) return "reset";
    if (!version_matches(fd, 0x4d41, until)) return "patch-readback";
    if (!address_matches(fd, a, addr, until)) return "address-readback";
    return NULL;
}

static bool eligible(const AllplayAdapter *a, const FrontPatch *p) {
    return a->role == ADAPTER_FRONT && !allplay_native_pairing(a) &&
           p->product == 0x12 && p->soc == 0x400b0200 && p->rom == 0x0200 &&
           p->patch == 0x0fb9 && p->lmp == 0x0fb9 &&
           p->expected.product == p->product && p->expected.rom == p->rom &&
           p->expected.patch == 0x4d41;
}

const char *rootd_front_prepare(const AllplayAdapter *front, const FrontPatch *cold,
                                TcuFiles **files) {
    *files = NULL;
    if (!eligible(front, cold)) return "unsupported-controller-or-version";
    TcuFiles *pair = malloc(sizeof *pair);
    if (!pair) return "no-memory";
    if (!stock_pair(pair)) {
        free(pair);
        return "unrecognized-stock-pair";
    }
    *files = pair;
    return NULL;
}

static bool tunnel_path(char path[PATH_MAX]) {
    if (!realpath("/dev/ttyBtTcu", path) || strncmp(path, "/dev/pts/", 9)) return false;
    return path[9] && !path[9 + strspn(path + 9, "0123456789")];
}

static const char *load_tty(int fd, const AllplayAdapter *front, TcuFiles *files) {
    struct stat held, link;
    struct termios saved, raw;
    int line;
    if (fstat(fd, &held) || !S_ISCHR(held.st_mode) || stat("/dev/ttyBtTcu", &link) ||
        held.st_dev != link.st_dev || held.st_ino != link.st_ino) return "tunnel-changed";
    if (ioctl(fd, TIOCGETD, &line) || line != N_TTY || tcgetattr(fd, &saved))
        return "tunnel-in-use";
    const char *reason = rootd_front_tcu_blocker();
    if (reason) return reason;
    if (!rootd_adapter_stack_is("qca-tcu")) return "stack-changed";
    raw = saved;
    cfmakeraw(&raw);
    if (tcsetattr(fd, TCSANOW, &raw)) return "tunnel-raw-mode";
    reason = load_pair(fd, front, files);
    if (tcsetattr(fd, TCSANOW, &saved) && !reason) reason = "tunnel-restore";
    return reason;
}

const char *rootd_front_load(const AllplayAdapter *front, TcuFiles *files) {
    char path[PATH_MAX];
    // bt-power on may return just before socat creates the PTY link.
    long long until = millis() + 1500;
    while (!tunnel_path(path)) {
        if (millis() >= until) return "tunnel-unavailable";
        usleep(50000);
    }
    const char *reason = rootd_front_tcu_blocker();
    if (reason) return reason;
    int fd = open(path, O_RDWR | O_NONBLOCK | O_CLOEXEC | O_NOCTTY | O_NOFOLLOW);
    if (fd < 0) return "tunnel-open";
    if (ioctl(fd, TIOCEXCL)) reason = "tunnel-exclusive";
    else {
        reason = load_tty(fd, front, files);
        if (ioctl(fd, TIOCNXCL) && !reason) reason = "tunnel-release";
    }
    close(fd);
    return reason;
}
