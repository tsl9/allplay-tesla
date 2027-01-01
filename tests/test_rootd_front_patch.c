// The probe uses its real poll/read/write/close path on a packet socket pair.
// Never open a Bluetooth socket or interact with the vehicle or system bus.
#include "rootd_front_patch.h"
#include <assert.h>
#include <bluetooth/bluetooth.h>
#include <bluetooth/hci.h>
#include <stdarg.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static AllplayAdapter adapter = {
    .role = ADAPTER_FRONT, .index = 3, .path = "/org/bluez/hci3",
    .address = "02:00:00:AB:CD:01", .owner = ":1.11"
};
static struct {
    FrontImage image;
    uint16_t lmp;
    uint8_t local[15], version[21];
    unsigned length, uart_reads, change_address_at;
    bool no_tcu, no_uart, no_image, no_owner, no_marker, change_marker, usb;
    const char *stack;
    int peer;
} mock;

static void reset(void) {
    memset(&mock, 0, sizeof mock);
    mock.peer = -1;
    mock.stack = adapter.direct_qca ? "bluez-qca" : "bluez-tcu";
    mock.image = (FrontImage){.product = 0x12, .rom = 0x0200, .patch = 0x4d41};
    mock.lmp = 0x0fb9;
    const uint8_t local[] = {4, 0x0e, 12, 1, 1, 0x10, 0, 9, 0, 0, 9, 29, 0, 0xb9, 0x0f};
    const uint8_t cold[] = {4, 0xff, 15, 0, 0x19, 12, 0x12, 0, 0, 0,
                            0xb9, 0x0f, 0, 2, 0, 2, 0x0b, 0x40};
    memcpy(mock.local, local, sizeof local);
    memcpy(mock.version, cold, sizeof cold);
    mock.length = sizeof cold;
}

bool rootd_adapter_stack_is(const char *expected) {
    return mock.stack && !strcmp(mock.stack, expected);
}

int __wrap_access(const char *path, int mode) {
    assert(!strcmp(path, adapter.direct_qca ? "/sys/bus/platform/devices/BTQC6595:00" : "/sys/bus/platform/devices/TCU0001:00") && mode == F_OK);
    return mock.no_tcu ? -1 : 0;
}

int __wrap_lstat(const char *path, struct stat *s) {
    assert(!strcmp(path, adapter.direct_qca ? "/dev/ttyBT" : "/dev/ttyBtTcu"));
    s->st_mode = S_IFLNK;
    return 0;
}

int __wrap_stat(const char *path, struct stat *s) {
    assert(!strcmp(path, adapter.direct_qca ? "/dev/ttyBT" : "/dev/ttyBtTcu"));
    s->st_mode = mock.no_uart ? S_IFREG : S_IFCHR;
    return 0;
}

bool rootd_front_uart_image(const char *dir, FrontImage *out) {
    assert(adapter.direct_qca && !strcmp(dir, "/lib/firmware"));
    *out = mock.image;
    return !mock.no_image;
}

bool rootd_front_image(const char *dir, FrontImage *out) {
    assert(!adapter.direct_qca);
    assert(!strcmp(dir, "/lib/firmware"));
    *out = mock.image;
    return !mock.no_image;
}

bool rootd_adapter_front_marker(const AllplayAdapter *a) {
    return a->index == adapter.index && !mock.no_marker && !(mock.change_marker && mock.uart_reads);
}

bool rootd_adapter_front_info(DBusConnection *bus, const AllplayAdapter *a, uint16_t *lmp) {
    assert(bus && a->role == ADAPTER_FRONT);
    *lmp = mock.lmp;
    return *lmp != 0;
}

int rootd_adapter_live(DBusConnection *bus, const AllplayAdapter *a) {
    assert(bus && a->role == ADAPTER_FRONT);
    return !mock.no_owner;
}

int __wrap_socket(int family, int type, int protocol) {
    assert(family == AF_BLUETOOTH && protocol == BTPROTO_HCI && mock.peer == -1);
    assert(type == (SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK));
    int pair[2];
    assert(!socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK, 0, pair));
    mock.peer = pair[0];
    return pair[1];
}

int __wrap_bind(int fd, const struct sockaddr *address, socklen_t size) {
    const struct sockaddr_hci *hci = (const struct sockaddr_hci *)address;
    assert(fd >= 0 && size == sizeof *hci && hci->hci_family == AF_BLUETOOTH);
    assert(hci->hci_dev == adapter.index && hci->hci_channel == HCI_CHANNEL_RAW);
    return 0;
}

int __wrap_ioctl(int fd, unsigned long op, ...) {
    assert(fd >= 0 && op == HCIGETDEVINFO);
    va_list args;
    va_start(args, op);
    struct hci_dev_info *info = va_arg(args, struct hci_dev_info *);
    va_end(args);
    assert(info->dev_id == adapter.index);
    info->type = mock.usb ? HCI_USB : HCI_UART;
    info->flags = 1u << HCI_UP;
    info->bdaddr = (bdaddr_t){{1, 0xcd, 0xab, 0, 0, 2}};
    if (++mock.uart_reads == mock.change_address_at) ++info->bdaddr.b[0];
    return 0;
}

int __wrap_setsockopt(int fd, int level, int op, const void *data, socklen_t size) {
    assert(fd >= 0 && level == SOL_HCI && op == HCI_FILTER);
    assert(data && size == sizeof(struct hci_filter));
    const struct hci_filter *filter = data;
    if (btohs(filter->opcode) == 0x1001)
        assert(write(mock.peer, mock.local, sizeof mock.local) == sizeof mock.local);
    else {
        assert(btohs(filter->opcode) == 0xfc00);
        assert(write(mock.peer, mock.version, mock.length) == mock.length);
    }
    return 0;
}

static void expect(FrontFirmware expected, unsigned commands) {
    FrontPatch report;
    assert(rootd_front_probe((DBusConnection *)&mock, &adapter, &report) == expected);
    assert((report.failure != NULL) == (expected == FRONT_FW_UNKNOWN));
    if (mock.no_marker) assert(!strcmp(report.failure, "front-marker-mismatch"));
    if (mock.no_owner || mock.change_marker) assert(!strcmp(report.failure, "controller-changed"));
    if (mock.peer < 0) {
        assert(!commands);
        return;
    }
    uint8_t packet[32];
    const uint8_t local[] = {1, 1, 0x10, 0}, qca[] = {1, 0, 0xfc, 1, 0x19};
    if (commands) {
        assert(read(mock.peer, packet, sizeof packet) == sizeof local);
        assert(!memcmp(packet, local, sizeof local));
    }
    if (commands == 2) {
        assert(read(mock.peer, packet, sizeof packet) == sizeof qca);
        assert(!memcmp(packet, qca, sizeof qca));
    }
    assert(read(mock.peer, packet, sizeof packet) == 0); // closed, no extra commands
    close(mock.peer);
    mock.peer = -1;
    if (expected != FRONT_FW_UNKNOWN) {
        assert(report.lmp == mock.lmp && report.expected.patch == mock.image.patch);
        assert(report.product == mock.image.product && report.rom == mock.image.rom);
        assert((report.patch == mock.image.patch) == (expected == FRONT_FW_WARM));
    }
}

int main(void) {
    reset();
    expect(FRONT_FW_MISMATCH, 2);
    mock.lmp = 0x4d40;
    bt_put_le16(mock.lmp, mock.local + 13);
    bt_put_le16(0x4d41, mock.version + 10);
    expect(FRONT_FW_WARM, 2);
    mock.lmp = 0x6287;
    mock.image = (FrontImage){.product = 0x15, .rom = 0x0400, .patch = 0x6456};
    bt_put_le16(mock.lmp, mock.local + 13);
    // An unfamiliar chip and RAM version on either side of the target.
    bt_put_le32(0x420b0400, mock.version + 14);
    bt_put_le32(mock.image.product, mock.version + 6);
    bt_put_le16(mock.image.rom, mock.version + 12);
    bt_put_le16(0x6455, mock.version + 10);
    expect(FRONT_FW_MISMATCH, 2);
    bt_put_le16(0x6457, mock.version + 10);
    expect(FRONT_FW_MISMATCH, 2);
    bt_put_le16(mock.image.patch, mock.version + 10);
    expect(FRONT_FW_WARM, 2);
    // Old 0x02 header, followed by the same product/patch/ROM/SoC fields.
    memmove(mock.version + 5, mock.version + 6, 12);
    mock.version[4] = 2;
    mock.version[2] = 14;
    --mock.length;
    expect(FRONT_FW_WARM, 2);
    // Command Complete response in place of a vendor event.
    memmove(mock.version + 6, mock.version + 3, 14);
    memcpy(mock.version, (uint8_t[]){4, 0x0e, 17, 1, 0, 0xfc}, 6);
    mock.length += 3;
    expect(FRONT_FW_WARM, 2);

    reset(); adapter.role = ADAPTER_REAR; expect(FRONT_FW_UNKNOWN, 0);
    adapter.role = ADAPTER_FRONT;
    reset(); adapter.native_bcm = true; expect(FRONT_FW_UNKNOWN, 0);
    adapter.native_bcm = false;
    adapter.direct_qca = true;
    reset(); expect(FRONT_FW_MISMATCH, 2);
    assert(!rootd_front_uart_synergy());
    reset(); mock.stack = "qca"; assert(rootd_front_uart_synergy());
    expect(FRONT_FW_UNKNOWN, 0);
    mock.no_image = true; assert(rootd_front_uart_synergy());
    mock.no_uart = true; assert(!rootd_front_uart_synergy());
    reset(); mock.stack = "bluez-tcu"; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.stack = NULL; expect(FRONT_FW_UNKNOWN, 0);
    reset(); bt_put_le16(mock.image.patch, mock.version + 10); expect(FRONT_FW_WARM, 2);
    reset(); mock.no_image = true; expect(FRONT_FW_UNKNOWN, 0);
    adapter.direct_qca = false;
    reset(); mock.stack = "bluez-qca"; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.no_tcu = true; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.no_uart = true; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.no_image = true; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.no_marker = true; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.change_marker = true; expect(FRONT_FW_UNKNOWN, 2);
    reset(); mock.lmp = 0; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.usb = true; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.change_address_at = 1; expect(FRONT_FW_UNKNOWN, 0);
    reset(); mock.change_address_at = 2; expect(FRONT_FW_UNKNOWN, 2);
    reset(); mock.no_owner = true; expect(FRONT_FW_UNKNOWN, 2);
    reset(); ++mock.local[11]; expect(FRONT_FW_UNKNOWN, 1); // other manufacturer
    reset(); ++mock.local[13]; expect(FRONT_FW_UNKNOWN, 1); // stale D-Bus version
    reset(); ++mock.local[4]; expect(FRONT_FW_UNKNOWN, 1);  // wrong opcode
    reset(); ++mock.version[6]; expect(FRONT_FW_UNKNOWN, 2); // product
    reset(); ++mock.version[12]; expect(FRONT_FW_UNKNOWN, 2); // ROM
    reset(); ++mock.version[14]; expect(FRONT_FW_MISMATCH, 2); // unfamiliar SoC
    reset(); ++mock.version[10]; expect(FRONT_FW_MISMATCH, 2); // other patch
    reset(); bt_put_le32(0, mock.version + 14); expect(FRONT_FW_UNKNOWN, 2);
    reset(); bt_put_le32(UINT32_MAX, mock.version + 14); expect(FRONT_FW_UNKNOWN, 2);
    reset(); bt_put_le16(0, mock.version + 10); expect(FRONT_FW_UNKNOWN, 2);
    reset(); bt_put_le16(UINT16_MAX, mock.version + 10); expect(FRONT_FW_UNKNOWN, 2);
    reset(); ++mock.version[3]; expect(FRONT_FW_UNKNOWN, 2); // error status
    reset(); --mock.version[5]; expect(FRONT_FW_UNKNOWN, 2); // payload length
    reset(); --mock.length; expect(FRONT_FW_UNKNOWN, 2);
    return 0;
}
