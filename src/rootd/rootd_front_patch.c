// Read-only QCA version probe for the native front TCU and direct UART transports.
// Event and TLV layouts follow Linux drivers/bluetooth/btqca.{c,h}.
#include "rootd_front_patch.h"

#include <bluetooth/bluetooth.h>
#include <bluetooth/hci.h>
#include <bluetooth/hci_lib.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

bool rootd_front_tcu_ready(FrontImage *image) {
    struct stat st;
    return !access("/sys/bus/platform/devices/TCU0001:00", F_OK) &&
           !lstat("/dev/ttyBtTcu", &st) && S_ISLNK(st.st_mode) &&
           !stat("/dev/ttyBtTcu", &st) && S_ISCHR(st.st_mode) &&
           rootd_front_image("/lib/firmware", image);
}

static bool direct_uart(void) {
    struct stat st;
    return !access("/sys/bus/platform/devices/BTQC6595:00", F_OK) &&
           !lstat("/dev/ttyBT", &st) && S_ISLNK(st.st_mode) &&
           !stat("/dev/ttyBT", &st) && S_ISCHR(st.st_mode);
}

bool rootd_front_uart_ready(FrontImage *image) {
    return direct_uart() && rootd_front_uart_image("/lib/firmware", image);
}

bool rootd_front_uart_synergy(void) {
    return direct_uart() && rootd_adapter_stack_is("qca");
}

static bool same_uart(int fd, const AllplayAdapter *a) {
    struct hci_dev_info dev = {.dev_id = a->index};
    if (ioctl(fd, HCIGETDEVINFO, &dev) || dev.type != HCI_UART ||
        !(dev.flags & (1u << HCI_UP))) return false;
    const uint8_t *b = dev.bdaddr.b;
    char mac[18];
    snprintf(mac, sizeof mac, "%02X:%02X:%02X:%02X:%02X:%02X",
             b[5], b[4], b[3], b[2], b[1], b[0]);
    return !strcmp(a->address, mac);
}

// Each read uses the same bound, non-exclusive socket. Keep both the reply
// size and wait bounded, including on busy controllers and unrelated events.
static int version_reply(int fd, bool qca, uint8_t *reply) {
    const uint16_t op = qca ? 0xfc00 : cmd_opcode_pack(OGF_INFO_PARAM, OCF_READ_LOCAL_VERSION);
    const uint8_t command[] = {HCI_COMMAND_PKT, op & 255, op >> 8, qca ? 1 : 0, 0x19};
    const size_t length = qca ? sizeof command : sizeof command - 1;
    struct hci_filter filter = {0};
    hci_filter_set_ptype(HCI_EVENT_PKT, &filter);
    hci_filter_set_event(EVT_CMD_COMPLETE, &filter);
    if (qca) hci_filter_set_event(EVT_VENDOR, &filter);
    hci_filter_set_opcode(htobs(op), &filter);
    if (setsockopt(fd, SOL_HCI, HCI_FILTER, &filter, sizeof filter) ||
        write(fd, command, length) != (ssize_t)length) return -1;
    struct pollfd p = {fd, POLLIN, 0};
    if (poll(&p, 1, 400) != 1 || !(p.revents & POLLIN)) return -1;
    uint8_t packet[HCI_MAX_EVENT_SIZE];
    ssize_t n = read(fd, packet, sizeof packet);
    if (n < 3 || packet[0] != HCI_EVENT_PKT || n != 3 + packet[2]) return -1;
    size_t offset = 3;
    if (packet[1] == EVT_CMD_COMPLETE) {
        if (n < 6 || bt_get_le16(packet + 4) != op) return -1;
        offset = 6;
    } else if (!qca || packet[1] != EVT_VENDOR) {
        return -1;
    }
    size_t size = (size_t)n - offset;
    if (size > 15) return -1;
    memcpy(reply, packet + offset, size);
    return (int)size;
}

static const char *read_chip(int fd, const AllplayAdapter *a, FrontPatch *p) {
    struct sockaddr_hci addr = {.hci_family = AF_BLUETOOTH, .hci_dev = a->index,
                                .hci_channel = HCI_CHANNEL_RAW};
    if (bind(fd, (struct sockaddr *)&addr, sizeof addr)) return "hci-bind-failed";
    if (!same_uart(fd, a)) return "uart-identity-or-power";

    // Verify Qualcomm and the live LMP value before sending the vendor read.
    uint8_t reply[15];
    if (version_reply(fd, false, reply) != READ_LOCAL_VERSION_RP_SIZE || reply[0])
        return "hci-local-version";
    if (bt_get_le16(reply + 5) != 29) return "not-qualcomm";
    if (bt_get_le16(reply + 7) != p->lmp) return "native-lmp-changed";

    int n = version_reply(fd, true, reply);
    const uint8_t *v;
    if (n == 15 && !reply[0] && reply[1] == 0x19 && reply[2] == 12)
        v = reply + 3;
    else if (n == 14 && !reply[0] && reply[1] == 2)
        v = reply + 2;
    else
        return "qca-version-reply";
    p->product = bt_get_le32(v);
    p->patch = bt_get_le16(v + 4);
    p->rom = bt_get_le16(v + 6);
    p->soc = bt_get_le32(v + 8);
    return same_uart(fd, a) ? NULL : "uart-changed";
}

static const char *probe(DBusConnection *bus, const AllplayAdapter *a, FrontPatch *p) {
    if (!a || a->role != ADAPTER_FRONT || a->native_bcm) return "unsupported-controller";
    if (!rootd_adapter_front_marker(a)) return "front-marker-mismatch";
    if (!(a->direct_qca ? rootd_front_uart_ready(&p->expected) : rootd_front_tcu_ready(&p->expected)))
        return "transport-or-firmware-unavailable";
    if (!rootd_adapter_stack_is(a->direct_qca ? "bluez-qca" : "bluez-tcu")) return "stack-changed";
    if (!rootd_adapter_front_info(bus, a, &p->lmp)) return "front-identity-or-power";
    int fd = socket(AF_BLUETOOTH, SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK, BTPROTO_HCI);
    if (fd < 0) return "hci-socket-failed";
    const char *error = read_chip(fd, a, p);
    close(fd);
    if (error) return error;
    if (!rootd_adapter_front_marker(a) || rootd_adapter_live(bus, a) != 1) return "controller-changed";
    if (!p->soc || p->soc == UINT32_MAX || !p->patch || p->patch == UINT16_MAX)
        return "invalid-chip-version";
    if (p->product != p->expected.product || p->rom != p->expected.rom) return "firmware-target-mismatch";
    return NULL;
}

FrontFirmware rootd_front_probe(DBusConnection *bus, const AllplayAdapter *a, FrontPatch *p) {
    *p = (FrontPatch){0};
    p->failure = probe(bus, a, p);
    if (p->failure) return FRONT_FW_UNKNOWN;
    // Only compare the RAM patch with the installed image, never the LMP.
    return p->patch == p->expected.patch ? FRONT_FW_WARM : FRONT_FW_MISMATCH;
}
