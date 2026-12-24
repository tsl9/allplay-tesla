// Synthetic BlueZ inventory and controller capabilities. No system bus or hardware.
#include "rootd_adapter.h"
#include "rootd_profile.h"
#include "rootd_reconnect.h"
#include <bluetooth/bluetooth.h>
#include <bluetooth/hci.h>
#include <cassert>
#include <cstring>
#include <initializer_list>
#include <string>
#include <sys/socket.h>
#include <unistd.h>
#include <vector>

namespace {
constexpr auto owner = ":1.72";
constexpr auto frontMac = "02:00:00:AB:CD:01";
constexpr auto rearMac = "02:00:00:AB:CD:02";
constexpr auto otherMac = "02:00:00:AB:CD:03";
enum Phone { None, Paired, Connected, Blocked, Unpaired, OtherService };
struct Radio {
    const char *name, *mac;
    Phone phone = None;
    bool powered = true;
};

RadioKind probe(const AllplayAdapter *adapter) {
    if (adapter->index == 18) return RADIO_UNKNOWN;  // Management query failed.
    if (adapter->index == 17) return RADIO_UNUSABLE; // LE only.
    if (adapter->index == 7) return RADIO_VIRTUAL;  // TCU transport.
    return RADIO_CLASSIC;
}

struct Container : DBusMessageIter {
    DBusMessageIter &parent;
    Container(DBusMessageIter &p, int type, const char *sig = nullptr) : parent(p) {
        assert(dbus_message_iter_open_container(&parent, type, sig, this));
    }
    ~Container() { assert(dbus_message_iter_close_container(&parent, this)); }
    void put(int type, const void *data) { assert(dbus_message_iter_append_basic(this, type, data)); }
    template<class T> void prop(const char *key, const char *sig, T value) {
        Container entry(*this, DBUS_TYPE_DICT_ENTRY);
        entry.put(DBUS_TYPE_STRING, &key);
        Container variant(entry, DBUS_TYPE_VARIANT, sig);
        if (*sig == DBUS_TYPE_ARRAY) {
            Container ids(variant, DBUS_TYPE_ARRAY, "s");
            ids.put(DBUS_TYPE_STRING, &value);
        } else variant.put(*sig, &value);
    }
};

template<class Fill>
void object(Container &objects, const char *path, const char *iface, Fill fill) {
    Container item(objects, DBUS_TYPE_DICT_ENTRY);
    item.put(DBUS_TYPE_OBJECT_PATH, &path);
    Container interfaces(item, DBUS_TYPE_ARRAY, "{sa{sv}}");
    Container entry(interfaces, DBUS_TYPE_DICT_ENTRY);
    entry.put(DBUS_TYPE_STRING, &iface);
    Container props(entry, DBUS_TYPE_ARRAY, "{sv}");
    fill(props);
}

void add(Container &objects, const Radio &radio) {
    const std::string path = std::string("/org/bluez/") + radio.name;
    // Device objects may precede their parent in GetManagedObjects.
    if (radio.phone != None)
        object(objects, (path + "/dev_02_00_00_00_00_01").c_str(), "org.bluez.Device1", [&](auto &p) {
            p.prop("Adapter", "o", path.c_str());
            p.prop("Address", "s", "02:00:00:00:00:01");
            p.prop("Class", "u", dbus_uint32_t(0x0200));
            p.prop("Paired", "b", dbus_bool_t(radio.phone != Unpaired));
            p.prop("Bonded", "b", dbus_bool_t(radio.phone != Unpaired));
            p.prop("Blocked", "b", dbus_bool_t(radio.phone == Blocked));
            p.prop("Connected", "b", dbus_bool_t(radio.phone != Paired));
            p.prop("UUIDs", "as", radio.phone == OtherService ?
                   "0000110d-0000-1000-8000-00805f9b34fb" : PHONE_IAP_UUID);
        });
    object(objects, path.c_str(), "org.bluez.Adapter1", [&](auto &p) {
        if (radio.mac) p.prop("Address", "s", radio.mac);
        p.prop("Powered", "b", dbus_bool_t(radio.powered));
    });
}

int expect(const AdapterHints &hints, std::initializer_list<Radio> radios,
           const Radio *want = nullptr, AdapterRole role = ADAPTER_UNKNOWN, const char *avoid = nullptr,
           AdapterRole required = ADAPTER_UNKNOWN, bool tryFront = false) {
    DBusMessage *reply = dbus_message_new(DBUS_MESSAGE_TYPE_METHOD_RETURN);
    assert(reply && dbus_message_set_sender(reply, owner));
    DBusMessageIter args;
    dbus_message_iter_init_append(reply, &args);
    {
        Container objects(args, DBUS_TYPE_ARRAY, "{oa{sa{sv}}}");
        for (const auto &radio : radios) add(objects, radio);
    }
    AllplayAdapter out{};
    bool handover = !tryFront;
    int result = rootd_adapter_choose(reply, &hints, probe, required, avoid, &out, &handover);
    dbus_message_unref(reply);
    assert(handover == tryFront);
    assert((result == 1) == (want != nullptr));
    if (!want) {
        assert(!*out.path && !*out.address && !*out.owner);
        return result;
    }
    assert("hci" + std::to_string(out.index) == want->name);
    assert(out.path == std::string("/org/bluez/") + want->name);
    assert(out.native_bcm == (role == ADAPTER_FRONT && hints.front_bcm));
    assert(out.direct_qca == (role == ADAPTER_FRONT && hints.front_direct_qca));
    assert(!std::strcmp(out.address, want->mac) && out.role == role && !std::strcmp(out.owner, owner));
    return result;
}

// Fake only the management endpoint. Production poll/read still consume
// real datagrams, including a completion for another controller.
int control = -1, peer = -1;
constexpr uint8_t readInfo = 0x04, addUuid = 0x10, removeUuid = 0x11;
constexpr uint8_t complete = 0x01, status = 0x02, busy = 0x0a, invalidParams = 0x0d;
enum Kernel { Classic, Replaced, LeOnly, ClassicDisabled };
struct Reply {
    uint8_t op, result = 0, event = complete;
    Kernel controller = Classic;
};
std::vector<Reply> replies;
size_t nextReply;

void exerciseUuid(bool enabled, AdapterUuidResult expected, std::initializer_list<Reply> script) {
    AllplayAdapter adapter{0x1234, "/org/bluez/hci4660", "02:11:22:33:44:55", ADAPTER_FRONT, {}, false, false};
    replies = script;
    nextReply = 0;
    assert(rootd_adapter_set_uuid(&adapter, CARPLAY_UUID, enabled) == expected);
    assert(nextReply == replies.size());
}

void testUuid() {
    constexpr Reply info{readInfo}, remove{removeUuid}, add{addUuid};
    constexpr Reply absent{removeUuid, invalidParams, status};
    constexpr Reply removeBusy{removeUuid, busy, status}, addBusy{addUuid, busy, complete};
    constexpr Reply replaced{readInfo, 0, complete, Replaced};
    constexpr Reply disabled{readInfo, 0, complete, ClassicDisabled};
    exerciseUuid(true, ADAPTER_UUID_OK, {info, remove, info, add});
    exerciseUuid(false, ADAPTER_UUID_OK, {info, remove});
    exerciseUuid(false, ADAPTER_UUID_OK, {disabled, absent});
    exerciseUuid(true, ADAPTER_UUID_OK, {info, absent, info, add});

    // A Command Status rejection is immediate. A late Command Complete
    // failure can come after the kernel already changed its UUID list.
    // In both cases start over at REMOVE with a fresh identity check.
    exerciseUuid(true, ADAPTER_UUID_OK, {info, removeBusy, info, remove, info, addBusy,
                                         info, remove, info, add});
    exerciseUuid(true, ADAPTER_UUID_OK, {info, remove, info, {addUuid, busy, status},
                                         info, absent, info, add});
    exerciseUuid(false, ADAPTER_UUID_OK, {info, {removeUuid, busy, complete}, info, absent});
    exerciseUuid(false, ADAPTER_UUID_BUSY, {info, removeBusy, info, removeBusy,
                                            info, removeBusy, info, removeBusy});
    exerciseUuid(true, ADAPTER_UUID_BUSY, {info, remove, info, addBusy, info, remove, info, addBusy,
                                           info, remove, info, addBusy, info, remove, info, addBusy});

    // Index reuse before a request, between remove and add, or during retry.
    exerciseUuid(true, ADAPTER_UUID_FAILED, {replaced});
    exerciseUuid(false, ADAPTER_UUID_FAILED, {replaced});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {info, remove, replaced});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {info, remove, info, addBusy, replaced});
    exerciseUuid(false, ADAPTER_UUID_FAILED, {info, removeBusy, replaced});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {{readInfo, 0, complete, LeOnly}});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {disabled});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {info, remove, disabled});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {info, {removeUuid, 0x03, status}});
    exerciseUuid(true, ADAPTER_UUID_FAILED, {info, remove, info, {addUuid, invalidParams, status}});
    exerciseUuid(false, ADAPTER_UUID_FAILED, {info, {removeUuid, 0x03, complete}});
}
} // namespace

extern "C" int __real_socket(int, int, int);
extern "C" int __real_bind(int, const sockaddr *, socklen_t);
extern "C" ssize_t __real_write(int, const void *, size_t);

extern "C" int __wrap_socket(int family, int type, int protocol) {
    if (family != AF_BLUETOOTH) return __real_socket(family, type, protocol);
    assert(type == (SOCK_RAW | SOCK_CLOEXEC) && protocol == BTPROTO_HCI && control < 0);
    int pair[2];
    assert(!socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, pair));
    control = pair[0];
    peer = pair[1];
    return control;
}

extern "C" int __wrap_bind(int fd, const sockaddr *address, socklen_t size) {
    if (control < 0 || fd != control) return __real_bind(fd, address, size);
    const auto *addr = reinterpret_cast<const sockaddr_hci *>(address);
    assert(size == sizeof *addr && addr->hci_family == AF_BLUETOOTH &&
           addr->hci_dev == HCI_DEV_NONE && addr->hci_channel == HCI_CHANNEL_CONTROL);
    return 0;
}

extern "C" ssize_t __wrap_write(int fd, const void *data, size_t size) {
    if (control < 0 || fd != control) return __real_write(fd, data, size);
    auto *pkt = static_cast<const uint8_t *>(data);
    assert(size >= 6 && pkt[1] == 0 && pkt[2] == 0x34 && pkt[3] == 0x12);
    assert(pkt[4] == size - 6 && pkt[5] == 0);
    assert(nextReply < replies.size());
    const Reply reply = replies[nextReply++];
    assert(pkt[0] == reply.op);
    // Command Status has no return parameters. Command Complete carries
    // Read Controller Information or the three Class of Device bytes.
    uint8_t event[9 + 280] = {reply.event, 0, 0x34, 0x12, 0, 0, pkt[0], 0, 0};
    const size_t length = reply.event == status ? 9 : (pkt[0] == readInfo ? sizeof event : 9 + 3);
    event[4] = (length - 6) & 0xff;
    event[5] = (length - 6) >> 8;
    if (pkt[0] == readInfo) {
        assert(size == 6);
        const Kernel controller = reply.controller;
        uint8_t *info = event + 9;
        std::memcpy(info, "\x55\x44\x33\x22\x11\x02", 6);
        if (controller == Replaced) info[0] ^= 1;
        if (controller != LeOnly) info[9] = 0x80; // BR/EDR supported.
        if (controller == Classic || controller == Replaced) info[13] = 0x80; // Enabled.
    } else {
        assert(size == (reply.op == addUuid ? 23u : 22u));
        const uint8_t wire[] = {0xd3, 0x1f, 0xbf, 0x50, 0x5d, 0x57, 0x27, 0x97,
                                0xa2, 0x40, 0x41, 0xcd, 0x48, 0x43, 0x88, 0xec, 0};
        assert(!std::memcmp(pkt + 6, wire, size - 6));
    }
    // Same low byte, wrong high byte. A consumer matching just hci52 would
    // see a failed command instead of the success for hci4660.
    event[3] = 0;
    event[8] = 1;
    assert(send(peer, event, length, 0) == ssize_t(length));
    event[3] = 0x12;
    event[8] = reply.result;
    assert(send(peer, event, length, 0) == ssize_t(length));
    assert(!close(peer));
    control = peer = -1;
    return ssize_t(size);
}

int main() {
    testUuid();
    AdapterHints hints{"hci1", "hci12", {}, {}, false, false};
    const Radio front{"hci1", frontMac}, rear{"hci12", rearMac}, other{"hci0", otherMac};
    const Radio rearLive{"hci12", rearMac, Connected};
    // Udev alone can identify the front in auto mode, regardless of HCI numbering.
    expect(hints, {front, rear}, &front, ADAPTER_FRONT);
    expect({"hci12", "hci1", {}, {}, false, false}, {front, rear}, &rear, ADAPTER_FRONT);
    assert(expect({"hci12", "hci12", {}, {}, false, false}, {rear}) == -1); // Conflicting role markers.
    expect(hints, {{"hci0", otherMac, Connected}, front}, &front, ADAPTER_FRONT);
    expect({}, {other}, &other);
    AdapterHints bcm{"hci0", "hci12", {}, {}, true, false};
    std::strcpy(bcm.front_address, frontMac);
    const Radio onboard{"hci0", frontMac};
    expect(bcm, {onboard, rearLive}, &onboard, ADAPTER_FRONT);
    expect(bcm, {onboard}, &onboard, ADAPTER_FRONT, nullptr, ADAPTER_FRONT);
    assert(expect(bcm, {onboard, rear}, nullptr, ADAPTER_UNKNOWN, nullptr, ADAPTER_REAR) == -1);
    std::strcpy(bcm.rear_address, rearMac);
    expect(bcm, {onboard, rear}, &rear, ADAPTER_REAR, nullptr, ADAPTER_REAR);
    assert(expect(bcm, {other}) == -1); // Marker and native identity disagree.
    std::strcpy(bcm.front, "hci1");
    expect(bcm, {front}, &front, ADAPTER_FRONT);
    auto qca = bcm;
    qca.front_direct_qca = true;
    assert(expect(qca, {front}) == -1);
    qca.front_bcm = false;
    expect(qca, {rearLive, front}, &front, ADAPTER_FRONT);
    expect(qca, {front, rear}, &rear, ADAPTER_REAR, nullptr, ADAPTER_REAR);
    AdapterHints byAddress{};
    std::strcpy(byAddress.front_address, frontMac);
    std::strcpy(byAddress.rear_address, rearMac);
    expect(byAddress, {rear, front}, &front, ADAPTER_FRONT);
    expect(byAddress, {front, rear}, &front, ADAPTER_FRONT);
    expect(byAddress, {{"hci1", frontMac, None, false}, rearLive}, &front, ADAPTER_FRONT);
    expect(byAddress, {front, {"hci12", rearMac, Paired}}, &front, ADAPTER_FRONT);
    expect(byAddress, {{"hci1", frontMac, Paired}, {"hci12", rearMac, Paired}}, &front, ADAPTER_FRONT);
    std::strcpy(hints.rear_address, otherMac);
    expect(hints, {rear, front}, &front, ADAPTER_FRONT); // Stale rear marker.
    std::strcpy(hints.rear_address, rearMac);

    // Avoid the last setup failure when another controller is available.
    const Radio live{"hci1", frontMac, Connected};
    expect(hints, {live, rear}, &rear, ADAPTER_REAR, frontMac);
    expect(hints, {live}, &front, ADAPTER_FRONT, frontMac);

    const Radio tcu{"hci7", frontMac, Paired}, le{"hci17", otherMac, Connected};
    const AdapterHints tunnel{"hci7", "hci12", {}, {}, false, false};
    expect(tunnel, {tcu, rearLive, le}, &tcu, ADAPTER_FRONT);
    expect(tunnel, {tcu, le}, &tcu, ADAPTER_FRONT);
    expect(byAddress, {{"hci0", rearMac, Connected}, {"hci7", frontMac, None, false}}, &tcu, ADAPTER_FRONT);

    // Without an eligible front, keep the existing phone and transport preferences.
    expect(byAddress, {{"hci17", frontMac}, rear}, &rear, ADAPTER_REAR);
    expect({}, {tcu, rear}, &rear);
    expect({}, {{"hci7", frontMac, Connected}, rear}, &tcu);
    expect({}, {other, {"hci1", frontMac, Paired}}, &front);
    for (Phone phone : {Blocked, Unpaired, OtherService})
        expect({}, {{"hci1", frontMac, phone}, other}, &other);

    // A native-only front can be tried before committing to the rear. Keep
    // the fallback even when handover is unsupported, deferred or fails.
    expect(byAddress, {rearLive}, &rear, ADAPTER_REAR, "", ADAPTER_UNKNOWN, true);
    expect(byAddress, {rear, other}, &rear, ADAPTER_REAR, nullptr, ADAPTER_UNKNOWN, true);
    expect(byAddress, {rear}, &rear, ADAPTER_REAR, frontMac);
    expect(byAddress, {rear, {"hci18", frontMac}}, &rear, ADAPTER_REAR); // Probe failed.
    expect(byAddress, {rear, {"hci18", otherMac}}, &rear, ADAPTER_REAR); // Incomplete inventory.
    expect(qca, {rear}, &rear, ADAPTER_REAR); // Front marker still present.

    // Pinning never redirects discovery to a rear or unidentified controller.
    expect(byAddress, {rear}, &rear, ADAPTER_REAR, nullptr, ADAPTER_REAR);
    assert(expect(byAddress, {rear, other}, nullptr, ADAPTER_UNKNOWN, nullptr, ADAPTER_FRONT) == 0);
    assert(expect(tunnel, {tcu, rear}, nullptr, ADAPTER_UNKNOWN, nullptr, ADAPTER_FRONT) == -1);
    assert(expect(byAddress, {{"hci17", frontMac}, rear}, nullptr, ADAPTER_UNKNOWN, nullptr, ADAPTER_FRONT) == 0);
    expect(byAddress, {tcu, rear}, &tcu, ADAPTER_FRONT, nullptr, ADAPTER_FRONT);
    expect(byAddress, {live, rear}, &rear, ADAPTER_REAR, nullptr, ADAPTER_REAR);
    expect(byAddress, {front, rear}, &front, ADAPTER_FRONT, frontMac, ADAPTER_FRONT);
    const Radio unknown{"hci18", frontMac};
    assert(expect({}, {}) == 0);
    assert(expect({}, {le}) == 0);
    assert(expect({}, {le, unknown}) == -1);
    expect({}, {unknown, rear}, &rear);
    assert(expect({}, {rear, rear}) == -1); // Duplicate Adapter1 in this snapshot.
    const Radio last{"hci65534", otherMac};
    expect({}, {last}, &last);
    assert(expect({}, {{"hci01", frontMac}, {"hci65535", rearMac}, {"hci3/dev_1", otherMac},
                {"hci", frontMac}, {"hci9x", frontMac}, {"hci4", nullptr},
                {"hci0", "00:00:00:00:00:00"}, {"hci1", "FF:FF:FF:FF:FF:FF"}}) == -1);
    const Radio two{"hci2", frontMac};
    expect({}, {rear, two}, &two); // Numeric index, independent of iteration order.
    expect({}, {two, rear}, &two);
    expect({}, {{"hci2", frontMac, None, false}, rear}, &rear);
}
