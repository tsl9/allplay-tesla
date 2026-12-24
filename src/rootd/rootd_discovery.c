// Only a new phone explicitly selected in this search can enter pairing.
// Direct QCA uses BlueZ Pair with the vehicle's existing confirmation agent.
#include "rootd_discovery.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define STACK "com.tesla.BluetoothStack"
#define BLUEZ "org.bluez"
#define ADAPTER BLUEZ ".Adapter1"
#define DEVICE BLUEZ ".Device1"
#define OBJECTS "org.freedesktop.DBus.ObjectManager"
#define LOG "allplay-rootd: new phone: "

typedef struct {
    char id[DEVICE_ID_SIZE];  // Device1 path suffix, uppercase with underscores
    bool excluded, blocked;
} Seen;

typedef enum { QCA_PAIR, QCA_UNBLOCK, QCA_CONNECT } QcaAction;

static struct {
    AllplayAdapter adapter;
    const char *stack_name, *stack_path;
    char stack_owner[DBUS_MAXIMUM_NAME_LENGTH+1];
    bool searching;
    long long deadline, start_until, stop_due, next_poll;
    Seen seen[DEVICE_LIMIT];
    size_t count;
    PairedDevices shown;  // Separate from the connect/forget snapshot.
    char selected[DEVICE_ID_SIZE];
    char selected_native[DEVICE_ID_SIZE]; // Original btd ID on a native front stack.
    long long confirm_after;
    DBusPendingCall *pending;
    QcaAction last_action;
    bool bond_confirmed;
} scan;

static bool direct_qca(void) {
    return scan.adapter.role == ADAPTER_FRONT && scan.adapter.direct_qca;
}

bool rootd_discovery_active(void) {
    return scan.deadline != 0;
}

static DBusMessage *request(DBusConnection *bus, const char *owner, const char *path,
                            const char *iface, const char *member, const char *arg,
                            const char *property, const char *signature) {
    DBusMessage *m = dbus_message_new_method_call(owner, path, iface, member);
    if (!m) return NULL;
    dbus_message_set_auto_start(m, FALSE);
    bool ok = !arg || (property ?
        dbus_message_append_args(m, DBUS_TYPE_STRING, &arg, DBUS_TYPE_STRING, &property, DBUS_TYPE_INVALID) :
        dbus_message_append_args(m, DBUS_TYPE_STRING, &arg, DBUS_TYPE_INVALID));
    DBusError err = DBUS_ERROR_INIT;
    DBusMessage *reply = ok ? dbus_connection_send_with_reply_and_block(bus, m, 600, &err) : NULL;
    dbus_message_unref(m);
    if (!reply || dbus_message_get_type(reply) != DBUS_MESSAGE_TYPE_METHOD_RETURN ||
        !dbus_message_has_sender(reply, owner) || !dbus_message_has_signature(reply, signature)) {
        fprintf(stderr, LOG "%s failed (%s)\n", member, err.name ? err.name : "invalid reply");
        if (reply) dbus_message_unref(reply);
        reply = NULL;
    }
    dbus_error_free(&err);
    return reply;
}

static bool owner_of(DBusConnection *bus, const char *service, char *out) {
    DBusMessage *reply = request(bus, DBUS_SERVICE_DBUS, DBUS_PATH_DBUS, DBUS_INTERFACE_DBUS,
                                 "GetNameOwner", service, NULL, "s");
    if (!reply) return false;
    const char *value;
    bool ok = dbus_message_get_args(reply, NULL, DBUS_TYPE_STRING, &value, DBUS_TYPE_INVALID) &&
              value[0] == ':' && strlen(value) <= DBUS_MAXIMUM_NAME_LENGTH;
    if (ok) strcpy(out, value);
    dbus_message_unref(reply);
    return ok;
}

static DBusMessage *get(DBusConnection *bus, bool stack, const char *key, DBusMessageIter *value) {
    DBusMessage *reply = request(bus, stack ? scan.stack_owner : scan.adapter.owner,
        stack ? scan.stack_path : scan.adapter.path, DBUS_INTERFACE_PROPERTIES, "Get",
        stack ? STACK : ADAPTER, key, "v");
    if (reply) {
        DBusMessageIter it;
        dbus_message_iter_init(reply, &it);
        dbus_message_iter_recurse(&it, value);
    }
    return reply;
}

static int discovering(DBusConnection *bus) {
    DBusMessageIter value;
    DBusMessage *reply = get(bus, false, "Discovering", &value);
    if (!reply) return -1;
    int result = -1;
    if (dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_BOOLEAN) {
        dbus_bool_t enabled;
        dbus_message_iter_get_basic(&value, &enabled);
        result = !!enabled;
    }
    dbus_message_unref(reply);
    return result;
}

// A new bus owner can take over the same controller, or the same owner can
// see a different controller at this index. Check both before every action.
static bool current(DBusConnection *bus) {
    char owner[DBUS_MAXIMUM_NAME_LENGTH+1];
    if (!bus || !owner_of(bus, BLUEZ, owner) || strcmp(owner, scan.adapter.owner) ||
        !owner_of(bus, scan.stack_name, owner) || strcmp(owner, scan.stack_owner)) return false;
    for (int stack = 0; stack < 2; ++stack) {
        DBusMessageIter value;
        DBusMessage *reply = get(bus, stack, stack ? "adapterAddress" : "Address", &value);
        if (!reply) return false;
        const char *s = NULL;
        char address[18];
        if (dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_STRING)
            dbus_message_iter_get_basic(&value, &s);
        bool ok = allplay_normalize_address(s, address) && !strcmp(address, scan.adapter.address);
        dbus_message_unref(reply);
        if (!ok) return false;
    }
    return true;
}

static DBusMessage *native(DBusConnection *bus, const char *method, const char *id, const char *sig) {
    return request(bus, scan.stack_owner, scan.stack_path, STACK, method, id, NULL, sig);
}

static bool action(DBusConnection *bus, const char *method, const char *id) {
    DBusMessage *reply = native(bus, method, id, "");
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
}

static bool stop_search(DBusConnection *bus) {
    if (!scan.searching) return true;
    scan.searching = false;
    if (!current(bus)) return false;
    int state = discovering(bus);
    return state == 0 || (state == 1 && action(bus, "stopDiscovery", NULL));
}

static void finish(DBusConnection *bus, const char *path, gid_t group, bool failed) {
    stop_search(bus);
    if (scan.pending) {
        dbus_pending_call_cancel(scan.pending);
        dbus_pending_call_unref(scan.pending);
    }
    PairedDevices error = {0};
    strcpy(error.adapter, scan.adapter.address);
    memset(&scan, 0, sizeof scan);
    if (!failed || !devices_publish(path, &error, group)) unlink(path);
    fputs(failed ? LOG "request failed\n" : LOG "session ended\n", stderr);
}

// The native IDs on this firmware are controller-local Device1 addresses.
// Retain the exact native ID for cross-checking both pairing workflows.
typedef struct {
    char native[DEVICE_ID_SIZE];
    PairedDevice device;
    bool eligible, bonded, blocked, connected, resolved;
} Phone;

typedef struct {
    Phone phones[DEVICE_LIMIT];
    size_t count;
} Inventory;

static Seen *remember(const char *id, bool first, bool blocked) {
    for (size_t i = 0; i < scan.count; ++i)
        if (!strcmp(scan.seen[i].id, id)) return &scan.seen[i];
    if (scan.count == DEVICE_LIMIT) return NULL;
    Seen *s = &scan.seen[scan.count++];
    strcpy(s->id, id);
    s->excluded = first;
    s->blocked = blocked;
    return s;
}

static void observe(DBusMessageIter props, const char *id, bool first, Inventory *list) {
    int paired = -1, bonded = -1, connected = -1, blocked = -1, resolved = -1;
    const char *parent = NULL, *address = NULL, *name = NULL;
    dbus_uint32_t cod = 0;
    for (; dbus_message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY; dbus_message_iter_next(&props)) {
        DBusMessageIter entry, value;
        const char *key;
        dbus_message_iter_recurse(&props, &entry);
        dbus_message_iter_get_basic(&entry, &key);
        dbus_message_iter_next(&entry);
        dbus_message_iter_recurse(&entry, &value);
        int type = dbus_message_iter_get_arg_type(&value);
        if (type == DBUS_TYPE_BOOLEAN) {
            dbus_bool_t b;
            dbus_message_iter_get_basic(&value, &b);
            if (!strcmp(key, "Paired")) paired = !!b;
            else if (!strcmp(key, "Bonded")) bonded = !!b;
            else if (!strcmp(key, "Connected")) connected = !!b;
            else if (!strcmp(key, "Blocked")) blocked = !!b;
            else if (!strcmp(key, "ServicesResolved")) resolved = !!b;
        } else if (type == DBUS_TYPE_UINT32 && !strcmp(key, "Class")) {
            dbus_message_iter_get_basic(&value, &cod);
        } else if (type == DBUS_TYPE_OBJECT_PATH && !strcmp(key, "Adapter")) {
            dbus_message_iter_get_basic(&value, &parent);
        } else if (type == DBUS_TYPE_STRING && !strcmp(key, "Address")) {
            dbus_message_iter_get_basic(&value, &address);
        } else if (type == DBUS_TYPE_STRING && !strcmp(key, "Name")) {
            dbus_message_iter_get_basic(&value, &name);
        }
    }
    Seen *seen = remember(id, first, blocked == 1);
    if (!seen || seen->excluded) return;
    char mac[18];
    if (!parent || strcmp(parent, scan.adapter.path) || !allplay_normalize_address(address, mac)) return;
    for (int i = 2; i < 17; i += 3) mac[i] = '_';
    if (strcmp(id, mac)) return;
    // BlueZ 200.11 creates even a freshly discovered phone with Blocked=true.
    // Never offer an existing object, a later explicit block, an incoming
    // connection or an existing bond.
    // btd may approve a newly discovered phone before the user selects
    // it. Never restore an excluded row or reverse a subsequent block.
    if (allplay_native_pairing(&scan.adapter) && blocked == 0) seen->blocked = false;
    if (strcmp(id, scan.selected)) {
        if (blocked < 0 || blocked != seen->blocked || paired != 0 || bonded != 0 || connected != 0)
            seen->excluded = true;
    } else if (scan.selected_native[0] && blocked == 1 && !seen->blocked) {
        seen->excluded = true;
    } else if (direct_qca() && (blocked < 0 || paired < 0 || bonded < 0 || connected < 0)) {
        seen->excluded = true;
    }
    if (seen->excluded || list->count == DEVICE_LIMIT) return;
    Phone *row = &list->phones[list->count++];
    strcpy(row->device.id, id);
    row->bonded = paired == 1 && bonded == 1;
    row->blocked = blocked != 0;
    row->connected = connected == 1;
    row->resolved = resolved == 1;
    row->eligible = (cod & 0x1f00) == 0x0200;
    if (!device_copy_name(row->device.name, sizeof row->device.name, name))
        strcpy(row->device.name, "手机");
}

static bool inventory(DBusConnection *bus, bool first, Inventory *list) {
    DBusMessage *reply = request(bus, scan.adapter.owner, "/", OBJECTS, "GetManagedObjects",
                                 NULL, NULL, "a{oa{sa{sv}}}");
    if (!reply) return false;
    DBusMessageIter args, objects;
    dbus_message_iter_init(reply, &args);
    dbus_message_iter_recurse(&args, &objects);
    for (; dbus_message_iter_get_arg_type(&objects) == DBUS_TYPE_DICT_ENTRY; dbus_message_iter_next(&objects)) {
        DBusMessageIter obj, ifaces;
        const char *path;
        dbus_message_iter_recurse(&objects, &obj);
        dbus_message_iter_get_basic(&obj, &path);
        if (!device_on_adapter(&scan.adapter, path)) continue;
        dbus_message_iter_next(&obj);
        dbus_message_iter_recurse(&obj, &ifaces);
        for (; dbus_message_iter_get_arg_type(&ifaces) == DBUS_TYPE_DICT_ENTRY; dbus_message_iter_next(&ifaces)) {
            DBusMessageIter entry, props;
            const char *iface;
            dbus_message_iter_recurse(&ifaces, &entry);
            dbus_message_iter_get_basic(&entry, &iface);
            if (strcmp(iface, DEVICE)) continue;
            dbus_message_iter_next(&entry);
            dbus_message_iter_recurse(&entry, &props);
            observe(props, path + strlen(scan.adapter.path) + 5, first, list);
        }
    }
    dbus_message_unref(reply);
    if (scan.selected[0] && !scan.selected_native[0]) return true;
    DBusMessageIter ids, id;
    reply = get(bus, true, "deviceIds", &ids);
    if (!reply) return false;
    bool ok = dbus_message_iter_get_arg_type(&ids) == DBUS_TYPE_ARRAY &&
              dbus_message_iter_get_element_type(&ids) == DBUS_TYPE_STRING;
    if (ok) {
        dbus_message_iter_recurse(&ids, &id);
        for (; dbus_message_iter_get_arg_type(&id) == DBUS_TYPE_STRING; dbus_message_iter_next(&id)) {
            const char *native_id;
            char mac[18];
            dbus_message_iter_get_basic(&id, &native_id);
            // Front IDs can be 12 hex digits, rear IDs often include separators.
            if (!allplay_normalize_address(native_id, mac)) continue;
            for (int i = 2; i < 17; i += 3) mac[i] = '_';
            // A device can still be cached by the native service after
            // BlueZ has dropped the object. It predates this search too.
            if (first) {
                remember(mac, true, false);
                continue;
            }
            for (size_t i = 0; i < list->count; ++i) {
                Phone *phone = &list->phones[i];
                if (strcmp(mac, phone->device.id)) continue;
                // Never choose between two native IDs for the same BlueZ phone.
                if (phone->native[0] && strcmp(phone->native, native_id)) phone->eligible = false;
                else strcpy(phone->native, native_id);
            }
        }
    }
    dbus_message_unref(reply);
    return ok;
}

static bool native_address_matches(DBusConnection *bus, const char *id) {
    const char *s;
    DBusMessage *reply = native(bus, "deviceAddress", id, "s");
    if (!reply) return false;
    char address[18], expected[18];
    bool ok = dbus_message_get_args(reply, NULL, DBUS_TYPE_STRING, &s, DBUS_TYPE_INVALID) &&
              allplay_normalize_address(s, address) && allplay_normalize_address(id, expected) &&
              !strcmp(address, expected);
    dbus_message_unref(reply);
    return ok;
}

// Distinguish an explicit "not paired yet" from a rejected or invalid query.
static int native_paired(DBusConnection *bus, const char *id) {
    DBusMessage *reply = native(bus, "devicePaired", id, "b");
    if (!reply) return -1;
    dbus_bool_t paired;
    bool ok = dbus_message_get_args(reply, NULL, DBUS_TYPE_BOOLEAN, &paired, DBUS_TYPE_INVALID);
    dbus_message_unref(reply);
    return ok ? !!paired : -1;
}

static bool append_unblock(DBusMessage *m) {
    DBusMessageIter args, value;
    const char *iface = DEVICE, *key = "Blocked";
    dbus_bool_t blocked = FALSE;
    dbus_message_iter_init_append(m, &args);
    return dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &iface) &&
           dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &key) &&
           dbus_message_iter_open_container(&args, DBUS_TYPE_VARIANT, "b", &value) &&
           dbus_message_iter_append_basic(&value, DBUS_TYPE_BOOLEAN, &blocked) &&
           dbus_message_iter_close_container(&args, &value);
}

// Pair can wait for a user prompt. Never hold up the main loop or retry a
// request on a different owner. The target comes from the validated inventory.
static bool qca_request(DBusConnection *bus, QcaAction op) {
    if (!direct_qca() || scan.pending || !scan.selected_native[0] || !current(bus)) return false;
    char path[sizeof scan.adapter.path + sizeof "/dev_" + sizeof scan.selected];
    snprintf(path, sizeof path, "%s/dev_%s", scan.adapter.path, scan.selected);
    const char *method = op == QCA_PAIR ? "Pair" : op == QCA_CONNECT ? "Connect" : "Set";
    DBusMessage *m = dbus_message_new_method_call(scan.adapter.owner, path,
        op == QCA_UNBLOCK ? DBUS_INTERFACE_PROPERTIES : DEVICE, method);
    if (!m) return false;
    dbus_message_set_auto_start(m, FALSE);
    bool sent = (op != QCA_UNBLOCK || append_unblock(m)) &&
                dbus_connection_send_with_reply(bus, m, &scan.pending, 35000) && scan.pending;
    dbus_message_unref(m);
    if (sent) scan.last_action = op;
    return sent;
}

// -1 failed, 0 pending, 1 confirmed. A timeout is never approval to unblock.
static int qca_reply(DBusConnection *bus) {
    if (!scan.pending) return 1;
    // A reply may be queued behind unrelated signals on the shared bus.
    for (int i = 0; i < 8 && !dbus_pending_call_get_completed(scan.pending); ++i) {
        if (!dbus_connection_read_write_dispatch(bus, 0)) return -1;
        if (dbus_connection_get_dispatch_status(bus) != DBUS_DISPATCH_DATA_REMAINS) break;
    }
    if (!dbus_pending_call_get_completed(scan.pending)) return 0;
    DBusMessage *reply = dbus_pending_call_steal_reply(scan.pending);
    dbus_pending_call_unref(scan.pending);
    scan.pending = NULL;
    if (!reply) return -1;
    bool ok = dbus_message_get_type(reply) == DBUS_MESSAGE_TYPE_METHOD_RETURN &&
              dbus_message_has_sender(reply, scan.adapter.owner) && dbus_message_has_signature(reply, "");
    const char *error = dbus_message_get_error_name(reply);
    fprintf(stderr, LOG "bluez-qca %s: %s\n",
            scan.last_action == QCA_PAIR ? "Pair" : scan.last_action == QCA_CONNECT ? "Connect" : "unblock",
            ok ? "ok" : error ? error : "invalid reply");
    dbus_message_unref(reply);
    return ok ? 1 : -1;
}

static int qca_progress(DBusConnection *bus, const Phone *phone, long long now) {
    int reply = qca_reply(bus);
    if (reply != 1) return reply;
    int paired = phone->bonded ? native_paired(bus, scan.selected_native) : 0;
    if (paired < 0 || (!paired && scan.bond_confirmed)) return -1;
    if (!paired) return 0;
    if (!scan.bond_confirmed) {
        scan.bond_confirmed = true;
        scan.deadline = now + 25000; // Connection has its own budget after user confirmation.
    }
    // observe() excludes any subsequent block. Clear only the initial flag
    // once, then require a fresh inventory before attempting a connection.
    if (phone->blocked) {
        if (scan.last_action != QCA_PAIR || !qca_request(bus, QCA_UNBLOCK)) return -1;
        return 0;
    }
    if (!phone->connected && scan.last_action != QCA_CONNECT) {
        // The initial pairing link can close during the stability check.
        // Start that check over once the explicit connection is ready.
        scan.confirm_after = 0;
        if (!qca_request(bus, QCA_CONNECT)) return -1;
        return 0;
    }
    return phone->connected && phone->resolved;
}

static bool verify_phone(DBusConnection *bus, const Phone *phone) {
    // No method arguments are taken directly from an untrusted display name.
    const char *id = phone->native, *s;
    if (!native_address_matches(bus, id)) return false;
    DBusMessage *reply = native(bus, "deviceType", id, "s");
    if (!reply) return false;
    bool ok = dbus_message_get_args(reply, NULL, DBUS_TYPE_STRING, &s, DBUS_TYPE_INVALID) && !strcmp(s, "phone");
    dbus_message_unref(reply);
    return ok && native_paired(bus, id) == 0;
}

static bool displayed(const char *id) {
    for (size_t i = 0; i < scan.shown.count; ++i)
        if (!strcmp(scan.shown.items[i].id, id)) return true;
    return false;
}

static int by_id(const void *a, const void *b) {
    return strcmp(((const PairedDevice *)a)->id, ((const PairedDevice *)b)->id);
}

void rootd_discovery_tick(DBusConnection *bus, const AllplayAdapter *adapter,
                          const PairCommand *command, const char *path, gid_t group, long long now) {
    bool active = rootd_discovery_active();
    if (active && (!adapter || !allplay_same_adapter(adapter, &scan.adapter) ||
                   now >= scan.deadline || !bus)) {
        finish(bus, path, group, scan.selected[0] && now >= scan.deadline);
        return;
    }
    PairAction cmd = command && adapter && !strcmp(command->adapter, adapter->address) ?
                     command->action : PAIR_NONE;
    if (cmd == PAIR_CANCEL) {
        if (active) finish(bus, path, group, false);
        else unlink(path);
        return;
    }
    Inventory list = {0};
    if (!active) {
        if (cmd != PAIR_DISCOVER || !adapter || adapter->owner[0] != ':' || !bus) return;
        // Bind the native endpoint to this session. A front stack may exist
        // without a BlueZ controller, so current() must match both addresses.
        if (adapter->role == ADAPTER_FRONT) {
            scan.stack_name = STACK;
            scan.stack_path = "/BluetoothStack";
        } else if (adapter->role == ADAPTER_REAR) {
            scan.stack_name = STACK "Rear";
            scan.stack_path = "/BluetoothStackRear";
        } else return;
        scan.adapter = *adapter;
        strcpy(scan.shown.adapter, adapter->address);
        if (!owner_of(bus, scan.stack_name, scan.stack_owner) || !current(bus) || discovering(bus) != 0 ||
            !inventory(bus, true, &list) || !action(bus, "startDiscovery", NULL)) goto failed;
        scan.searching = true;
        scan.start_until = now + 3000;
        scan.deadline = now + 90000;
        scan.next_poll = now + 500;
        scan.shown.ready = true;
        if (!devices_publish(path, &scan.shown, group)) goto failed;
        fputs(LOG "native search started\n", stderr);
        return;
    }

    if (cmd != PAIR_SELECT && now < scan.next_poll) return;
    scan.next_poll = now + 500;
    if (!current(bus)) goto failed;
    if (scan.selected[0] && now >= scan.stop_due) stop_search(bus);
    if (!scan.selected[0]) {
        // The native method may return before BlueZ enters discovery.
        // Once observed, a stopped search must immediately revoke the list.
        int state = discovering(bus);
        if (state == 0 && now < scan.start_until) return;
        if (state != 1) goto failed;
        scan.start_until = 0;
    }
    if (!inventory(bus, false, &list)) goto failed;

    if (scan.selected[0]) {
        for (size_t i = 0; i < list.count; ++i) {
            const Phone *phone = &list.phones[i];
            if (strcmp(scan.selected, phone->device.id)) continue;
            bool paired = phone->bonded && !phone->blocked;
            if (scan.selected_native[0]) {
                // A BlueZ bond can be transient while btd reconciles its own
                // phone list. Recheck both after discovery has stopped.
                if (!phone->eligible || strcmp(scan.selected_native, phone->native) ||
                    !native_address_matches(bus, scan.selected_native)) goto failed;
                int ready = direct_qca() ? qca_progress(bus, phone, now) :
                            paired ? native_paired(bus, scan.selected_native) : 0;
                if (ready < 0 || (!ready && scan.confirm_after)) goto failed;
                if (!ready) return;
                if (!scan.confirm_after) scan.confirm_after = now + 1500;
                if (scan.searching || now < scan.confirm_after) return;
                if (!current(bus)) goto failed;
            }
            if (paired) {
                fputs(LOG "confirmed bond on selected phone\n", stderr);
                finish(bus, path, group, false);
            }
            return;
        }
        goto failed;
    }

    PairedDevices next = {.ready = true};
    strcpy(next.adapter, scan.adapter.address);
    const Phone *choice = NULL;
    for (size_t i = 0; i < list.count; ++i) {
        const Phone *phone = &list.phones[i];
        if (!phone->eligible || !phone->native[0]) continue;
        if (cmd == PAIR_SELECT && !strcmp(command->id, phone->device.id)) choice = phone;
        next.items[next.count++] = phone->device;
    }
    if (cmd == PAIR_SELECT && displayed(command->id)) {
        // A stale click cannot select a different row. Never retry a rejection.
        if (!choice || !verify_phone(bus, choice) || !current(bus)) goto failed;
        strcpy(scan.selected, choice->device.id);
        if (allplay_native_pairing(&scan.adapter))
            strcpy(scan.selected_native, choice->native);
        if (direct_qca()) {
            if (!stop_search(bus) || !qca_request(bus, QCA_PAIR)) goto failed;
        } else if (!action(bus, "pairDevice", choice->native)) goto failed;
        scan.stop_due = now + 2000;
        if (scan.stop_due > scan.deadline) scan.stop_due = scan.deadline;
        scan.deadline = now + 35000;
        next.ready = false;
        next.count = 1;
        next.items[0] = choice->device;
        next.items[0].flags = DEVICE_CONNECTING;
        fprintf(stderr, LOG "%s pairing requested, waiting for phone confirmation\n",
                direct_qca() ? "BlueZ" : "native");
    }
    qsort(next.items, next.count, sizeof next.items[0], by_id);
    if (memcmp(&scan.shown, &next, sizeof next)) {
        if (!devices_publish(path, &next, group)) goto failed;
        scan.shown = next;
    }
    return;
failed:
    finish(bus, path, group, true);
}
