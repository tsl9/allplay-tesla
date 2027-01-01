// The HCI index belongs to the current kernel registration, not the seat.
// Only the daemon opens the management channel or queries the system bus.
#include "rootd_adapter.h"
#include "rootd_profile.h"
#include "rootd_reconnect.h"

#include <bluetooth/bluetooth.h>
#include <bluetooth/hci.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#define BLUEZ "org.bluez"
#define ADAPTER BLUEZ ".Adapter1"
#define STACK "com.tesla.BluetoothStack"
#define HCI_PREFIX "/org/bluez/hci"

static DBusMessage *call(DBusConnection *bus, DBusMessage *m, int timeout, DBusError *error) {
    if (!m) return NULL;
    dbus_message_set_auto_start(m, FALSE);
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, timeout, error);
    dbus_message_unref(m);
    if (reply && dbus_message_get_type(reply) != DBUS_MESSAGE_TYPE_METHOD_RETURN) {
        dbus_message_unref(reply);
        return NULL;
    }
    return reply;
}

static DBusMessage *property(const char *dest, const char *path, const char *iface, const char *name) {
    DBusMessage *m = dbus_message_new_method_call(dest, path, DBUS_INTERFACE_PROPERTIES, "Get");
    if (m && !dbus_message_append_args(m, DBUS_TYPE_STRING, &iface, DBUS_TYPE_STRING, &name,
                                      DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return NULL;
    }
    return m;
}

static bool address_value(DBusMessage *reply, char out[18]) {
    DBusMessageIter it, value;
    if (!dbus_message_has_signature(reply, "v") || !dbus_message_iter_init(reply, &it)) return false;
    dbus_message_iter_recurse(&it, &value);
    if (dbus_message_iter_get_arg_type(&value) != DBUS_TYPE_STRING) return false;
    const char *address;
    dbus_message_iter_get_basic(&value, &address);
    return allplay_normalize_address(address, out);
}

int rootd_adapter_live(DBusConnection *bus, const AllplayAdapter *a) {
    if (!a || !a->path[0]) return 0;
    if (!bus) return -1;
    DBusError err = DBUS_ERROR_INIT;
    DBusMessage *reply = call(bus, property(BLUEZ, a->path, ADAPTER, "Address"), 700, &err);
    int result = -1;
    if (reply) {
        char mac[18];
        result = dbus_message_has_sender(reply, a->owner) &&
                 address_value(reply, mac) && !strcmp(mac, a->address);
        dbus_message_unref(reply);
    } else if (dbus_error_has_name(&err, DBUS_ERROR_UNKNOWN_OBJECT) ||
               dbus_error_has_name(&err, DBUS_ERROR_UNKNOWN_PROPERTY) ||
               dbus_error_has_name(&err, DBUS_ERROR_UNKNOWN_INTERFACE) ||
               dbus_error_has_name(&err, DBUS_ERROR_UNKNOWN_METHOD) ||
               dbus_error_has_name(&err, DBUS_ERROR_SERVICE_UNKNOWN) ||
               dbus_error_has_name(&err, DBUS_ERROR_NAME_HAS_NO_OWNER)) {
        result = 0;
    }
    dbus_error_free(&err);
    return result;
}

static void stack_address(DBusConnection *bus, const char *name, const char *path, char out[18]) {
    DBusMessage *m = property(name, path, STACK, "adapterAddress");
    DBusMessage *reply = call(bus, m, 500, NULL);
    if (!reply) return;
    address_value(reply, out);
    dbus_message_unref(reply);
}

static bool hci_index(const char *name, uint16_t *index) {
    if (strncmp(name, "hci", 3) || !name[3] || (name[3] == '0' && name[4])) return false;
    unsigned value = 0;
    for (const char *digit = name + 3; *digit; ++digit) {
        if (*digit < '0' || *digit > '9') return false;
        value = value * 10 + (*digit - '0');
        if (value >= HCI_DEV_NONE) return false;
    }
    *index = value;
    return true;
}

// Read one consistent property set per owner without activating stopped stacks.
static DBusMessage *get_all(DBusConnection *bus, const char *dest, const char *path,
                            const char *iface, DBusMessageIter *props, int timeout) {
    DBusMessage *m = dbus_message_new_method_call(dest, path, DBUS_INTERFACE_PROPERTIES, "GetAll");
    if (!m) return NULL;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &iface, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return NULL;
    }
    DBusMessage *reply = call(bus, m, timeout, NULL);
    if (!reply) return NULL;
    DBusMessageIter args;
    if (!dbus_message_has_signature(reply, "a{sv}") || !dbus_message_iter_init(reply, &args)) {
        dbus_message_unref(reply);
        return NULL;
    }
    dbus_message_iter_recurse(&args, props);
    return reply;
}

// Signature a{sv} was checked by the caller. Reject duplicate keys as ambiguous.
static bool field(DBusMessageIter props, const char *key, int type, void *out) {
    bool found = false;
    for (; dbus_message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY;
         dbus_message_iter_next(&props)) {
        DBusMessageIter pair, value;
        const char *name;
        dbus_message_iter_recurse(&props, &pair);
        dbus_message_iter_get_basic(&pair, &name);
        if (strcmp(name, key)) continue;
        dbus_message_iter_next(&pair);
        dbus_message_iter_recurse(&pair, &value);
        if (found || dbus_message_iter_get_arg_type(&value) != type) return false;
        if (type == DBUS_TYPE_ARRAY) *(DBusMessageIter *)out = value;
        else dbus_message_iter_get_basic(&value, out);
        found = true;
    }
    return found;
}

static bool flag_is(DBusMessageIter props, const char *key, bool expected) {
    dbus_bool_t value;
    return field(props, key, DBUS_TYPE_BOOLEAN, &value) && !!value == expected;
}

// Keep each version on a single line. Drop invalid, oversized and address-
// shaped values instead of printing arbitrary service data in a USB log.
static void version_label(DBusMessageIter props, const char *key, char *out, size_t capacity) {
    const char *value;
    if (!field(props, key, DBUS_TYPE_STRING, &value) || !*value) return;
    size_t n = strnlen(value, capacity);
    char address[18];
    if (n >= capacity || allplay_normalize_address(value, address) ||
        strspn(value, "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789 ._+()-") != n ||
        strspn(value, " ") == n) return;
    for (size_t i = 0; i < n; ++i) out[i] = value[i] == ' ' ? '_' : value[i];
    out[n] = 0;
}

AdapterVersions rootd_adapter_versions(DBusConnection *bus, AdapterRole role) {
    AdapterVersions result = {0};
    if (!bus || (role != ADAPTER_FRONT && role != ADAPTER_REAR)) return result;
    bool rear = role == ADAPTER_REAR;
    DBusMessageIter props;
    DBusMessage *reply = get_all(bus, rear ? STACK "Rear" : STACK,
                                 rear ? "/BluetoothStackRear" : "/BluetoothStack", STACK, &props, 150);
    if (reply) {
        result.available = true;
        version_label(props, "adapterHardwareVersion", result.hardware, sizeof result.hardware);
        version_label(props, "adapterSoftwareVersion", result.software, sizeof result.software);
        dbus_message_unref(reply);
    }
    return result;
}

static bool same_address(DBusMessageIter props, const char *key, const AllplayAdapter *a) {
    const char *raw;
    char mac[18];
    return field(props, key, DBUS_TYPE_STRING, &raw) &&
           allplay_normalize_address(raw, mac) && !strcmp(mac, a->address);
}

static int nibble(char c);

// A leading zero is decimal unless followed by x or X. Reject signs,
// whitespace, trailing data, overflow and the two sentinel values.
static bool parse_lmp(const char *text, uint16_t *lmp) {
    unsigned value = 0, base = 10;
    if (text[0] == '0' && (text[1] == 'x' || text[1] == 'X')) {
        text += 2;
        base = 16;
    }
    for (; *text; ++text) {
        int digit = nibble(*text);
        if (digit < 0 || (unsigned)digit >= base) return false;
        value = value * base + digit;
        if (value >= UINT16_MAX) return false;
    }
    if (!value) return false;
    *lmp = (uint16_t)value;
    return true;
}

static DBusMessage *native_front(DBusConnection *bus, const AllplayAdapter *a, uint16_t *lmp) {
    uint16_t index;
    if (!bus || !a || a->role != ADAPTER_FRONT || a->owner[0] != ':' ||
        strncmp(a->path, HCI_PREFIX, sizeof HCI_PREFIX - 1) ||
        !hci_index(a->path + strlen("/org/bluez/"), &index) || index != a->index)
        return NULL;
    DBusMessageIter props;
    DBusMessage *reply = get_all(bus, STACK, "/BluetoothStack", STACK, &props, 500);
    if (!reply) return NULL;
    const char *hw;
    if (same_address(props, "adapterAddress", a) &&
        flag_is(props, "adapterAbnormal", false) &&
        field(props, "adapterHardwareVersion", DBUS_TYPE_STRING, &hw) && parse_lmp(hw, lmp))
        return reply;
    dbus_message_unref(reply);
    return NULL;
}

static const char *native_idle_blocker(DBusMessage *native) {
    DBusMessageIter args, props;
    dbus_message_iter_init(native, &args);
    dbus_message_iter_recurse(&args, &props);
    if (!flag_is(props, "phoneConnected", false))
        return flag_is(props, "phoneConnected", true) ? "phone-connected" : "phone-state-unknown";
    if (!flag_is(props, "mediaplayerConnected", false))
        return flag_is(props, "mediaplayerConnected", true) ? "media-connected" : "media-state-unknown";
    return NULL;
}

// Reject a stale native reply if the front stack changed during the BlueZ read.
static bool same_front_owner(DBusConnection *bus, DBusMessage *native) {
    const char *name = STACK, *owner;
    DBusMessage *m = dbus_message_new_method_call(DBUS_SERVICE_DBUS, DBUS_PATH_DBUS,
                                                  DBUS_INTERFACE_DBUS, "GetNameOwner");
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = call(bus, m, 500, NULL);
    if (!reply) return false;
    bool same = dbus_message_has_sender(reply, DBUS_SERVICE_DBUS) &&
                dbus_message_get_args(reply, NULL, DBUS_TYPE_STRING, &owner, DBUS_TYPE_INVALID) &&
                owner[0] == ':' && dbus_message_has_sender(native, owner);
    dbus_message_unref(reply);
    return same;
}

const char *rootd_adapter_front_health(DBusConnection *bus, char owner[256]) {
    owner[0] = 0;
    DBusMessageIter props;
    DBusMessage *native = bus ? get_all(bus, STACK, "/BluetoothStack", STACK, &props, 500) : NULL;
    if (!native) return "native-service-unavailable";
    const char *sender = dbus_message_get_sender(native);
    const char *reason = NULL;
    if (!flag_is(props, "adapterAbnormal", false))
        reason = flag_is(props, "adapterAbnormal", true) ? "native-abnormal" : "native-health-unknown";
    else if (!sender || sender[0] != ':' || strlen(sender) >= 256 || !same_front_owner(bus, native))
        reason = "native-owner-changed";
    else strcpy(owner, sender);
    dbus_message_unref(native);
    return reason;
}

bool rootd_adapter_front_info(DBusConnection *bus, const AllplayAdapter *a, uint16_t *lmp) {
    if (!lmp) return false;
    *lmp = 0;
    uint16_t value;
    DBusMessage *native = native_front(bus, a, &value);
    if (!native) return false;
    DBusMessageIter props;
    DBusMessage *reply = get_all(bus, BLUEZ, a->path, ADAPTER, &props, 500);
    bool live = reply && dbus_message_has_sender(reply, a->owner) &&
                same_address(props, "Address", a) && flag_is(props, "Powered", true) &&
                same_front_owner(bus, native);
    if (reply) dbus_message_unref(reply);
    dbus_message_unref(native);
    if (live) *lmp = value;
    return live;
}

// Do not filter by pairing, UUID or phone class here. Even a transient device
// can have a live connection that would be lost during front recovery.
static const char *inventory_blocker(DBusMessage *reply, const AllplayAdapter *a, const char *phone,
                                     bool blocked) {
    if (!dbus_message_has_sender(reply, a->owner) ||
        !dbus_message_has_signature(reply, "a{oa{sa{sv}}}")) return "bluez-owner-or-reply";
    bool found = false, verified = false;
    size_t len = strlen(a->path);
    DBusMessageIter args, objects;
    dbus_message_iter_init(reply, &args);
    dbus_message_iter_recurse(&args, &objects);
    for (; dbus_message_iter_get_arg_type(&objects) == DBUS_TYPE_DICT_ENTRY;
         dbus_message_iter_next(&objects)) {
        DBusMessageIter item, interfaces;
        const char *path;
        dbus_message_iter_recurse(&objects, &item);
        dbus_message_iter_get_basic(&item, &path);
        dbus_message_iter_next(&item);
        dbus_message_iter_recurse(&item, &interfaces);
        for (; dbus_message_iter_get_arg_type(&interfaces) == DBUS_TYPE_DICT_ENTRY;
             dbus_message_iter_next(&interfaces)) {
            DBusMessageIter iface, props;
            const char *name;
            dbus_message_iter_recurse(&interfaces, &iface);
            dbus_message_iter_get_basic(&iface, &name);
            dbus_message_iter_next(&iface);
            dbus_message_iter_recurse(&iface, &props);
            if (!strcmp(name, ADAPTER) && !strcmp(path, a->path)) {
                if (found || !same_address(props, "Address", a)) return "adapter-identity-changed";
                if (!flag_is(props, "Powered", true)) return "adapter-power-unconfirmed";
                if (!flag_is(props, "Discovering", false))
                    return flag_is(props, "Discovering", true) ? "discovery-active" : "discovery-unknown";
                found = true;
            } else if (!strcmp(name, BLUEZ ".Device1")) {
                const char *parent;
                bool child = !strncmp(path, a->path, len) && path[len] == '/';
                if (!field(props, "Adapter", DBUS_TYPE_OBJECT_PATH, &parent) ||
                    child != (!strcmp(parent, a->path))) return "device-parent-unknown";
                if (child && !flag_is(props, "Connected", false))
                    return flag_is(props, "Connected", true) ? "device-connected" : "connection-unknown";
                // Incoming mode is class-wide, not a per-device command. Do
                // not affect another phone, even an unpaired discovery result.
                if (phone && child) {
                    if (!device_on_adapter(a, path) || strcmp(path + len + 5, phone))
                        return "other-front-device";
                    const char *address;
                    char mac[18];
                    dbus_uint32_t cod;
                    if (!field(props, "Class", DBUS_TYPE_UINT32, &cod) ||
                        (cod & 0x1f00) != 0x0200) return "phone-class-unverified";
                    if (verified || !field(props, "Address", DBUS_TYPE_STRING, &address) ||
                        !allplay_normalize_address(address, mac) || !flag_is(props, "Paired", true) ||
                        !flag_is(props, "Bonded", true) || !flag_is(props, "Trusted", true) ||
                        !flag_is(props, "Blocked", blocked)) return "bond-changed";
                    for (int i = 2; i < 17; i += 3) mac[i] = '_';
                    if (strcmp(mac, phone)) return "phone-identity-changed";
                    verified = true;
                }
            }
        }
    }
    if (!found) return "adapter-missing";
    return phone && !verified ? "phone-missing" : NULL;
}

static const char *idle_blocker(DBusConnection *bus, const AllplayAdapter *a, DBusMessage *native,
                                const char *id, bool blocked) {
    DBusMessage *request = dbus_message_new_method_call(BLUEZ, "/",
        "org.freedesktop.DBus.ObjectManager", "GetManagedObjects");
    DBusMessage *reply = call(bus, request, 800, NULL);
    if (!reply) return "bluez-inventory-unavailable";
    const char *reason = inventory_blocker(reply, a, id, blocked);
    if (!reason && native && !same_front_owner(bus, native)) reason = "native-owner-changed";
    if (!reason && id) {
        PairedDevices list;
        if (!devices_parse(reply, &list, a) || list.count != 1 ||
            strcmp(list.items[0].id, id) || list.items[0].flags != (unsigned)(DEVICE_IAP | (blocked ? DEVICE_BLOCKED : 0)))
            reason = "phone-list-changed";
    }
    dbus_message_unref(reply);
    return reason;
}

const char *rootd_adapter_repair_blocker(DBusConnection *bus, const AllplayAdapter *a) {
    if (!bus || !a || !a->path[0] || a->owner[0] != ':') return "invalid-controller";
    if (a->role == ADAPTER_REAR) return idle_blocker(bus, a, NULL, NULL, false);
    uint16_t lmp;
    DBusMessage *native = native_front(bus, a, &lmp);
    if (!native) return "native-front-unverified";
    const char *reason = native_idle_blocker(native);
    if (!reason) reason = idle_blocker(bus, a, native, NULL, false);
    dbus_message_unref(native);
    return reason;
}

// The stack can expose compact or separated IDs. Send its original spelling,
// and never choose between two IDs that normalize to the same phone.
static const char *native_phone_id(DBusMessage *native, const char *id) {
    DBusMessageIter args, props, value, ids;
    dbus_message_iter_init(native, &args);
    dbus_message_iter_recurse(&args, &props);
    if (!field(props, "deviceIds", DBUS_TYPE_ARRAY, &value) ||
        dbus_message_iter_get_element_type(&value) != DBUS_TYPE_STRING) return NULL;
    dbus_message_iter_recurse(&value, &ids);
    const char *match = NULL;
    for (; dbus_message_iter_get_arg_type(&ids) == DBUS_TYPE_STRING; dbus_message_iter_next(&ids)) {
        const char *raw;
        char mac[18];
        dbus_message_iter_get_basic(&ids, &raw);
        if (!allplay_normalize_address(raw, mac)) return NULL;
        for (int i = 2; i < 17; i += 3) mac[i] = '_';
        if (strcmp(mac, id) || match) return NULL;
        match = raw;
    }
    return match;
}

static bool native_phone_call(DBusConnection *bus, const char *owner, const char *method,
                              const char *id) {
    DBusMessage *m = dbus_message_new_method_call(owner, "/BluetoothStack", STACK, method);
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &id, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = call(bus, m, 600, NULL);
    if (!reply) return false;
    dbus_bool_t yes;
    bool ok = dbus_message_has_sender(reply, owner) && dbus_message_has_signature(reply, "b") &&
              dbus_message_get_args(reply, NULL, DBUS_TYPE_BOOLEAN, &yes, DBUS_TYPE_INVALID) && yes;
    dbus_message_unref(reply);
    return ok;
}

// A direct connectDevice starts the full audio stack and can immediately
// trigger a native disconnect. Ask the OEM to accept phone traffic instead.
// The owner recorded on success binds cleanup to this exact native instance.
const char *rootd_adapter_front_phone_mode(DBusConnection *bus, const AllplayAdapter *a,
                                          const char *id, bool enable, char granted[256]) {
    if (!bus || !a || !granted || allplay_native_pairing(a) || !device_id_valid(id))
        return "invalid-controller";
    uint16_t lmp;
    DBusMessage *native = native_front(bus, a, &lmp);
    if (!native) return "native-front-unverified";
    const char *owner = dbus_message_get_sender(native);
    const char *raw = native_phone_id(native, id);
    const char *why = native_idle_blocker(native);
    if (!why && (!owner || owner[0] != ':' || strlen(owner) >= 256 ||
                 (!enable && strcmp(owner, granted)))) why = "native-owner-changed";
    if (!why && !raw) why = "native-phone-not-unique";
    if (!why && !native_phone_call(bus, owner, "devicePaired", raw)) why = "native-pair-unconfirmed";
    if (!why && !native_phone_call(bus, owner, "deviceTrusted", raw)) why = "native-trust-unconfirmed";
    if (!why) why = idle_blocker(bus, a, native, id, enable);
    if (!why) {
        DBusMessage *m = dbus_message_new_method_call(owner, "/BluetoothStack", STACK,
                                                      "setIncomingConnectionMode");
        const char *type = "phone";
        dbus_bool_t on = enable;
        if (!m || !dbus_message_append_args(m, DBUS_TYPE_STRING, &type, DBUS_TYPE_BOOLEAN, &on,
                                             DBUS_TYPE_INVALID)) {
            if (m) dbus_message_unref(m);
            why = "mode-request-invalid";
        } else {
            DBusError error = DBUS_ERROR_INIT;
            DBusMessage *reply = call(bus, m, 800, &error);
            if (!reply || !dbus_message_has_sender(reply, owner) || !dbus_message_has_signature(reply, ""))
                why = dbus_error_has_name(&error, DBUS_ERROR_ACCESS_DENIED) ?
                      "native-access-denied" : "mode-unconfirmed";
            else strcpy(granted, enable ? owner : "");
            if (reply) dbus_message_unref(reply);
            dbus_error_free(&error);
        }
    }
    dbus_message_unref(native);
    return why;
}

// 99-infoz-bluez-tty.rules writes a kernel name on add and truncates it on remove.
static void role_marker(const char *path, char name[9]) {
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) return;
    char data[10];
    ssize_t n = read(fd, data, sizeof data);
    close(fd);
    if (n <= 0 || n >= (ssize_t)sizeof data || memchr(data, 0, n)) return;
    if (data[n-1] == '\n') --n;
    data[n] = 0;
    uint16_t index;
    if (n < 9 && hci_index(data, &index)) strcpy(name, data);
}

bool rootd_adapter_front_marker(const AllplayAdapter *a) {
    if (!a || a->role != ADAPTER_FRONT) return false;
    char front[9] = {0}, rear[9] = {0};
    role_marker("/var/run/btd/bt-front", front);
    role_marker("/var/run/btd-rear/bt-rear", rear);
    uint16_t index;
    return hci_index(front, &index) && index == a->index && strcmp(front, rear);
}

static bool identify_role(const AdapterHints *hints, AllplayAdapter *a) {
    const char *name = strrchr(a->path, '/') + 1;
    bool rear = !strcmp(name, hints->rear) || !strcmp(a->address, hints->rear_address);
    bool front = !strcmp(name, hints->front) || !strcmp(a->address, hints->front_address);
    if (rear && front) return false;
    if (rear || front) {
        const char *marker = rear ? hints->rear : hints->front;
        const char *address = rear ? hints->rear_address : hints->front_address;
        if ((*marker && strcmp(marker, name)) || (*address && strcmp(address, a->address)))
            return false;
        a->role = rear ? ADAPTER_REAR : ADAPTER_FRONT;
        if (front && hints->front_bcm && hints->front_direct_qca) return false;
        a->native_bcm = front && hints->front_bcm;
        a->direct_qca = front && hints->front_direct_qca;
    }
    return true;
}

// Ignore other managed objects, but distinguish a malformed Adapter1 from none.
static int adapter_properties(DBusMessageIter interfaces, AllplayAdapter *a, bool *powered) {
    for (; dbus_message_iter_get_arg_type(&interfaces) == DBUS_TYPE_DICT_ENTRY;
         dbus_message_iter_next(&interfaces)) {
        DBusMessageIter iface, props;
        const char *name;
        dbus_message_iter_recurse(&interfaces, &iface);
        dbus_message_iter_get_basic(&iface, &name);
        if (strcmp(name, ADAPTER)) continue;
        dbus_message_iter_next(&iface);
        dbus_message_iter_recurse(&iface, &props);
        for (; dbus_message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY;
             dbus_message_iter_next(&props)) {
            DBusMessageIter pair, value;
            dbus_message_iter_recurse(&props, &pair);
            dbus_message_iter_get_basic(&pair, &name);
            dbus_message_iter_next(&pair);
            dbus_message_iter_recurse(&pair, &value);
            int type = dbus_message_iter_get_arg_type(&value);
            if (!strcmp(name, "Address")) {
                const char *address;
                if (type != DBUS_TYPE_STRING || a->address[0]) return -1;
                dbus_message_iter_get_basic(&value, &address);
                if (!allplay_normalize_address(address, a->address)) return -1;
            } else if (!strcmp(name, "Powered")) {
                dbus_bool_t on;
                if (type != DBUS_TYPE_BOOLEAN) return -1;
                dbus_message_iter_get_basic(&value, &on);
                *powered = on;
            }
        }
        return a->address[0] ? 1 : -1;
    }
    return 0;
}

int rootd_adapter_choose(DBusMessage *objects, const AdapterHints *hints, AdapterProbe probe,
                         AdapterRole required, const char *avoid_address, AllplayAdapter *out,
                         bool *try_front) {
    *out = (AllplayAdapter){0};
    if (try_front) *try_front = false;
    if (!objects || dbus_message_get_type(objects) != DBUS_MESSAGE_TYPE_METHOD_RETURN ||
        !dbus_message_has_signature(objects, "a{oa{sa{sv}}}")) return -1;
    const char *owner = dbus_message_get_sender(objects);
    if (!owner || owner[0] != ':' || strlen(owner) >= sizeof out->owner) return -1;
    int best = -1;
    bool uncertain = false, front_listed = false;
    DBusMessageIter args, array;
    dbus_message_iter_init(objects, &args);
    dbus_message_iter_recurse(&args, &array);
    for (; dbus_message_iter_get_arg_type(&array) == DBUS_TYPE_DICT_ENTRY;
         dbus_message_iter_next(&array)) {
        DBusMessageIter entry, interfaces;
        const char *path;
        dbus_message_iter_recurse(&array, &entry);
        dbus_message_iter_get_basic(&entry, &path);
        AllplayAdapter a = {0};
        dbus_message_iter_next(&entry);
        dbus_message_iter_recurse(&entry, &interfaces);
        bool powered = false;
        int status = adapter_properties(interfaces, &a, &powered);
        if (!status) continue;
        if (status < 0 || strncmp(path, HCI_PREFIX, sizeof HCI_PREFIX - 1) ||
            !hci_index(path + strlen("/org/bluez/"), &a.index)) {
            uncertain = true;
            continue;
        }
        strcpy(a.path, path);
        strcpy(a.owner, owner);
        if (!identify_role(hints, &a)) { uncertain = true; continue; }
        if (a.role == ADAPTER_FRONT) front_listed = true;
        if (required != ADAPTER_UNKNOWN) {
            if (a.role != required) continue;
            // A stale udev marker alone must not direct a manual selection.
            const char *address = required == ADAPTER_FRONT ? hints->front_address : hints->rear_address;
            if (!*address) { uncertain = true; continue; }
        }
        RadioKind kind = probe(&a);
        if (kind == RADIO_UNUSABLE) continue;
        PairedDevices phones;
        if (kind == RADIO_UNKNOWN || !devices_parse(objects, &phones, &a)) {
            uncertain = true;
            continue;
        }
        bool paired = false, connected = false;
        for (size_t i = 0; i < phones.count; ++i) {
            unsigned flags = phones.items[i].flags;
            if ((flags & (DEVICE_IAP | DEVICE_BLOCKED)) != DEVICE_IAP) continue;
            paired = true;
            if (flags & DEVICE_CONNECTED) connected = true;
        }
        // Only a recent setup failure outranks the front, including a virtual
        // TCU. Phone history and transport still order the fallback candidates.
        int rank = 64 * (!avoid_address || strcmp(avoid_address, a.address) != 0) +
                   32 * (a.role == ADAPTER_FRONT) + 16 * connected + 8 * (kind == RADIO_CLASSIC) +
                   4 * paired + 2 * (a.role == ADAPTER_REAR) + powered;
        if (rank > best || (rank == best && a.index < out->index)) {
            *out = a;
            best = rank;
        }
    }
    if (best >= 0 && !uncertain && hints->front_address[0] && !front_listed) {
        fputs("allplay-rootd: native front Bluetooth address has no matching BlueZ Adapter1\n", stderr);
        if (try_front && required == ADAPTER_UNKNOWN && !hints->front[0] &&
            (!avoid_address || strcmp(avoid_address, hints->front_address)))
            *try_front = true;
    }
    return best >= 0 ? 1 : uncertain ? -1 : 0;
}

// Linux Bluetooth management protocol. Read Controller Information and
// Add/Remove UUID share the little-endian command and completion headers.
enum { READ_INFO = 0x0004, ADD_UUID = 0x0010, REMOVE_UUID = 0x0011, BREDR = 0x80 };
enum { MGMT_BUSY = 0x0a, MGMT_INVALID_PARAMS = 0x0d };

static unsigned le16(const uint8_t *bytes) {
    return bytes[0] | (bytes[1] << 8);
}

// Zero on completion, a positive kernel status, or -1 on transport failure.
static int mgmt(uint16_t index, uint16_t op, const uint8_t *payload, size_t length,
                uint8_t *result, size_t needed) {
    int fd = socket(AF_BLUETOOTH, SOCK_RAW | SOCK_CLOEXEC, BTPROTO_HCI);
    if (fd < 0) return -1;
    int status = -1;
    struct sockaddr_hci address = {AF_BLUETOOTH, HCI_DEV_NONE, HCI_CHANNEL_CONTROL};
    uint8_t packet[6 + 17] = {op, op >> 8, index, index >> 8, length, 0};
    if (length) memcpy(packet + 6, payload, length);
    if (bind(fd, (struct sockaddr *)&address, sizeof address) ||
        write(fd, packet, 6 + length) != (ssize_t)(6 + length)) goto done;
    for (int i = 0; i < (op == READ_INFO ? 8 : 50); ++i) {
        struct pollfd p = {fd, POLLIN, 0};
        if (poll(&p, 1, 100) <= 0) continue;
        uint8_t event[512];
        ssize_t n = read(fd, event, sizeof event);
        if (n < 0) break;
        if (n < 9 || le16(event + 2) != index || le16(event + 4) != (unsigned)n - 6 ||
            le16(event + 6) != op || (le16(event) != 1 && le16(event) != 2)) continue;
        if (event[8]) {
            status = event[8];
            if (status != MGMT_BUSY && !(op == REMOVE_UUID && status == MGMT_INVALID_PARAMS))
                fprintf(stderr, "allplay-rootd: hci%u mgmt op=0x%04x status=0x%02x\n",
                        index, op, status);
            break;
        }
        if (le16(event) != 1 || (size_t)n < 9 + needed) continue;
        if (needed) memcpy(result, event + 9, needed);
        status = 0;
        break;
    }
done:
    close(fd);
    return status;
}

static int kernel_matches(const AllplayAdapter *a, bool require_classic) {
    // bdaddr[6], version, manufacturer[2], supported[4], current[4].
    uint8_t info[17];
    if (mgmt(a->index, READ_INFO, NULL, 0, info, sizeof info) != 0) return -1;
    char address[18];
    snprintf(address, sizeof address, "%02X:%02X:%02X:%02X:%02X:%02X",
             info[5], info[4], info[3], info[2], info[1], info[0]);
    if (strcmp(a->address, address)) return -1; // The HCI index has been reused.
    return !require_classic || (info[9] & info[13] & BREDR);
}

static RadioKind probe_controller(const AllplayAdapter *a) {
    int match = kernel_matches(a, true);
    if (match <= 0) return match < 0 ? RADIO_UNKNOWN : RADIO_UNUSABLE;
    char path[64], target[PATH_MAX];
    snprintf(path, sizeof path, "/sys/class/bluetooth/hci%u", a->index);
    if (realpath(path, target) && strstr(target, "/virtual/")) return RADIO_VIRTUAL;
    return RADIO_CLASSIC;
}

static bool current_stack(char line[32]) {
    FILE *f = popen("/usr/bin/bt-type 2>/dev/null", "r");
    if (!f) return false;
    size_t n = fread(line, 1, 32, f);
    bool complete = feof(f) && !ferror(f);
    int status = pclose(f);
    if (!complete || n == 32 || status == -1 || !WIFEXITED(status) || WEXITSTATUS(status))
        return false;
    if (n && line[n - 1] == '\n') --n;
    if (n && line[n - 1] == '\r') --n;
    line[n] = 0;
    return n && strspn(line, "abcdefghijklmnopqrstuvwxyz0123456789-") == n;
}

bool rootd_adapter_stack_is(const char *expected) {
    char line[32];
    return current_stack(line) && !strcmp(line, expected);
}

int rootd_adapter_find(DBusConnection *bus, AdapterRole required, const char *avoid_address,
                       AllplayAdapter *out, bool *try_front) {
    *out = (AllplayAdapter){0};
    if (try_front) *try_front = false;
    if (!bus) return -1;
    AdapterHints hints = {0};
    role_marker("/var/run/btd/bt-front", hints.front);
    role_marker("/var/run/btd-rear/bt-rear", hints.rear);
    stack_address(bus, STACK, "/BluetoothStack", hints.front_address);
    stack_address(bus, STACK "Rear", "/BluetoothStackRear", hints.rear_address);
    // Use the vehicle's active stack and seat identity, never an HCI number,
    // dotted hardware revision, board name or software release.
    char type[32] = {0};
    if (required != ADAPTER_REAR && (hints.front[0] || hints.front_address[0]) && current_stack(type)) {
        hints.front_bcm = !strcmp(type, "bluez-bcm");
        hints.front_direct_qca = !strcmp(type, "bluez-qca");
    }
    DBusMessage *request = dbus_message_new_method_call(BLUEZ, "/",
        "org.freedesktop.DBus.ObjectManager", "GetManagedObjects");
    // A single Synergy adapter can be running with no BlueZ daemon. Only
    // an explicit missing owner is absence. A timeout or denial is unknown.
    DBusError error = DBUS_ERROR_INIT;
    DBusMessage *objects = call(bus, request, 1500, &error);
    bool absent = dbus_error_has_name(&error, DBUS_ERROR_SERVICE_UNKNOWN) ||
                  dbus_error_has_name(&error, DBUS_ERROR_NAME_HAS_NO_OWNER);
    dbus_error_free(&error);
    if (!objects) return absent && !hints.front[0] && !hints.rear[0] ? 0 : -1;
    int result = rootd_adapter_choose(objects, &hints, probe_controller, required, avoid_address,
                                      out, try_front);
    dbus_message_unref(objects);
    return result;
}

static int nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

// BlueZ mgmt UUIDs are in EIR wire order (reverse of the printed 128-bit UUID).
static bool parse_uuid(const char *s, unsigned char out[16]) {
    unsigned char be[16];
    int n = 0;
    while (*s && n < 16) {
        while (*s == '-') ++s;
        if (!*s) break;
        int hi = nibble(*s++);
        if (hi < 0) return false;
        int lo = nibble(*s++);
        if (lo < 0) return false;
        be[n++] = (unsigned char)((hi << 4) | lo);
    }
    if (n != 16) return false;
    for (int i = 0; i < 16; ++i) out[i] = be[15 - i];
    return true;
}

AdapterUuidResult rootd_adapter_set_uuid(const AllplayAdapter *a, const char *text, bool enabled) {
    uint8_t payload[17] = {0};
    if (!parse_uuid(text, payload)) return ADAPTER_UUID_FAILED;
    // RegisterProfile / UnregisterProfile return before BlueZ finishes its
    // own EIR updates. Retry just this UUID, without restarting the profiles.
    // Always remove first, even after a busy ADD completion: the kernel may
    // already have inserted the UUID. Recheck identity before every write.
    for (unsigned attempt = 0; attempt < 4; ++attempt) {
        if (attempt) usleep(25000u << (attempt - 1));
        if (kernel_matches(a, enabled) != 1) return ADAPTER_UUID_FAILED;
        int status = mgmt(a->index, REMOVE_UUID, payload, 16, NULL, 0);
        if (status == MGMT_BUSY) continue;
        // For a valid, fixed-size REMOVE, invalid params means already absent.
        if (status != 0 && status != MGMT_INVALID_PARAMS) return ADAPTER_UUID_FAILED;
        if (!enabled) return ADAPTER_UUID_OK;
        if (kernel_matches(a, true) != 1) return ADAPTER_UUID_FAILED;
        status = mgmt(a->index, ADD_UUID, payload, 17, NULL, 0);
        if (status != MGMT_BUSY) return status == 0 ? ADAPTER_UUID_OK : ADAPTER_UUID_FAILED;
    }
    return ADAPTER_UUID_BUSY;
}

// SetServiceAllowList replaces the entire list. Never copy a different
// controller's policy here or narrow an unrestricted (empty) list.
bool rootd_adapter_services(DBusConnection *bus, const AllplayAdapter *a) {
    const char *needed[] = {CARPLAY_UUID, WIRELESS_IAP_UUID, PHONE_IAP_UUID};
    DBusMessage *reply = call(bus, property(a->owner, a->path, BLUEZ ".AdminPolicyStatus1",
                                           "ServiceAllowList"), 800, NULL);
    if (!reply) return false;
    DBusMessage *m = NULL;
    bool ok = false;
    DBusMessageIter args, value, list, it, array;
    if (!dbus_message_has_signature(reply, "v") || !dbus_message_iter_init(reply, &args)) goto done;
    dbus_message_iter_recurse(&args, &value);
    if (dbus_message_iter_get_arg_type(&value) != DBUS_TYPE_ARRAY ||
        dbus_message_iter_get_element_type(&value) != DBUS_TYPE_STRING) goto done;
    dbus_message_iter_recurse(&value, &list);
    if (dbus_message_iter_get_arg_type(&list) == DBUS_TYPE_INVALID) { ok = true; goto done; }
    m = dbus_message_new_method_call(a->owner, a->path, BLUEZ ".AdminPolicySet1", "SetServiceAllowList");
    if (!m) goto done;
    dbus_message_iter_init_append(m, &it);
    if (!dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "s", &array)) goto done;
    for (; dbus_message_iter_get_arg_type(&list) == DBUS_TYPE_STRING; dbus_message_iter_next(&list)) {
        const char *uuid;
        dbus_message_iter_get_basic(&list, &uuid);
        if (!dbus_message_iter_append_basic(&array, DBUS_TYPE_STRING, &uuid)) goto done;
        for (size_t i = 0; i < sizeof needed / sizeof *needed; ++i)
            if (needed[i] && !strcasecmp(needed[i], uuid)) needed[i] = NULL;
    }
    bool changed = false;
    for (size_t i = 0; i < sizeof needed / sizeof *needed; ++i) {
        if (!needed[i]) continue;
        if (!dbus_message_iter_append_basic(&array, DBUS_TYPE_STRING, &needed[i])) goto done;
        changed = true;
    }
    if (!dbus_message_iter_close_container(&it, &array)) goto done;
    if (!changed) { ok = true; goto done; }
    if (rootd_adapter_live(bus, a) != 1) goto done;
    DBusMessage *set = call(bus, m, 1500, NULL);
    m = NULL;
    if (set) {
        ok = dbus_message_has_signature(set, "");
        dbus_message_unref(set);
    }
done:
    if (m) dbus_message_unref(m);
    dbus_message_unref(reply);
    return ok;
}
