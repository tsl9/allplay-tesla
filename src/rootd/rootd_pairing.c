// The rear and direct UART front stacks manage which device classes may
// initiate a connection. Request the stock phone mode only for the selected
// controller. Never write Device1.Blocked or edit a pairing database.
#include "rootd_pairing.h"
#include "rootd_devices.h"

#include <stdbool.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

#define STACK "com.tesla.BluetoothStack"
#define DEVICE "org.bluez.Device1"
#define OBJECTS "org.freedesktop.DBus.ObjectManager"
#define LOG_PREFIX "allplay-rootd: "

// Service names can be reassigned. Keep the unique owner that answered the
// adapter query so a stale shutdown never changes a replacement service.
static DBusConnection *bus;
static AllplayAdapter selected;
static const char *stack_name, *stack_path;
static char stack_owner[DBUS_MAXIMUM_NAME_LENGTH + 1];
// An earlier successful request still needs cleanup if a refresh is denied.
static bool requested;
static enum { MODE_PENDING, MODE_READY, MODE_DENIED } mode_state;
static atomic_bool resume_requested;
static time_t retry_at;
static unsigned retries;

static DBusMessage *query(DBusMessage *m, bool *denied) {
    if (!m) return NULL;
    dbus_message_set_auto_start(m, FALSE);
    DBusError error = DBUS_ERROR_INIT;
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, 500, &error);
    if (reply && dbus_message_get_type(reply) != DBUS_MESSAGE_TYPE_METHOD_RETURN) {
        dbus_message_unref(reply);
        reply = NULL;
    }
    if (!reply && !dbus_error_has_name(&error, DBUS_ERROR_NAME_HAS_NO_OWNER))
        fprintf(stderr, LOG_PREFIX "pairing %s failed (%s)\n",
                dbus_message_get_member(m), error.name ? error.name : "no reply");
    if (denied) *denied = dbus_error_has_name(&error, DBUS_ERROR_ACCESS_DENIED);
    dbus_error_free(&error);
    dbus_message_unref(m);
    return reply;
}

static bool read_address(const char *owner, const char *path, const char *iface,
                         const char *prop, char result[18]) {
    DBusMessage *m = dbus_message_new_method_call(owner, path, DBUS_INTERFACE_PROPERTIES, "Get");
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &iface, DBUS_TYPE_STRING, &prop,
                                  DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = query(m, NULL);
    if (!reply) return false;
    bool valid = false;
    DBusMessageIter it, value;
    if (dbus_message_has_sender(reply, owner) && dbus_message_has_signature(reply, "v") &&
        dbus_message_iter_init(reply, &it)) {
        dbus_message_iter_recurse(&it, &value);
        if (dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_STRING) {
            const char *s;
            dbus_message_iter_get_basic(&value, &s);
            valid = allplay_normalize_address(s, result);
        }
    }
    dbus_message_unref(reply);
    return valid;
}

static void incoming(bool enabled) {
    // A firmware reset can reuse both the HCI index and the service owner.
    // Recheck the selected address before every write, including cleanup.
    char local[18], remote[18];
    if (!read_address(selected.owner, selected.path, "org.bluez.Adapter1", "Address", local) ||
        !read_address(stack_owner, stack_path, STACK, "adapterAddress", remote)) {
        mode_state = MODE_PENDING;
        fputs(LOG_PREFIX "native stack address unavailable, waiting for device discovery\n", stderr);
        return;
    }
    if (strcmp(local, selected.address) || strcmp(remote, selected.address)) {
        requested = false;
        mode_state = MODE_READY;
        fputs(LOG_PREFIX "native adapter mismatch, leaving it unchanged\n", stderr);
        return;
    }
    const char *type = "phone";
    dbus_bool_t on = enabled;
    DBusMessage *m = dbus_message_new_method_call(stack_owner, stack_path, STACK, "setIncomingConnectionMode");
    if (!m) return;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &type, DBUS_TYPE_BOOLEAN, &on,
                                  DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return;
    }
    bool denied = false;
    DBusMessage *reply = query(m, &denied);
    if (!reply) {
        if (enabled && denied) {
            // Respect this owner's refusal across discovery and radio wakeups.
            mode_state = MODE_DENIED;
            retry_at = 0;
        }
        return;
    }
    bool ok = dbus_message_has_signature(reply, "");
    dbus_message_unref(reply);
    if (ok) {
        requested = enabled;
        mode_state = MODE_READY;
        fprintf(stderr, LOG_PREFIX "hci%u %s incoming phone mode %s\n",
                selected.index, selected.role == ADAPTER_FRONT ? "front" : "rear", enabled ? "on" : "off");
    }
}

static void attach_stack(void) {
    const char *name = stack_name, *id = NULL;
    DBusMessage *m = dbus_message_new_method_call(DBUS_SERVICE_DBUS, DBUS_PATH_DBUS,
                                                  DBUS_INTERFACE_DBUS, "GetNameOwner");
    if (!m) return;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return;
    }
    DBusMessage *reply = query(m, NULL);
    if (!reply) {
        fputs(LOG_PREFIX "native stack unavailable, waiting for service\n", stderr);
        return;
    }
    if (dbus_message_get_args(reply, NULL, DBUS_TYPE_STRING, &id, DBUS_TYPE_INVALID) &&
        id[0] == ':' && strlen(id) < sizeof stack_owner) {
        if (strcmp(id, stack_owner)) {
            requested = false;
            mode_state = MODE_PENDING;
            strcpy(stack_owner, id);
        }
        if (mode_state == MODE_PENDING) incoming(true);
    }
    dbus_message_unref(reply);
}

void rootd_pairing_resume(void) {
    atomic_store(&resume_requested, true);
}

// The native service can retain its bus name while its controller resets.
// Revalidate both addresses before requesting phone mode. The adapter
// sometimes appears several seconds after BlueZ publishes the controller.
void rootd_pairing_tick(void) {
    bool resume = atomic_exchange(&resume_requested, false);
    if (!bus || mode_state == MODE_DENIED || (!resume && !retry_at)) return;
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    if (resume) {
        retries = 0;
        mode_state = MODE_PENDING;
    } else if (now.tv_sec < retry_at) return;
    retry_at = 0;
    if (mode_state == MODE_PENDING) attach_stack();
    if (mode_state == MODE_PENDING && retries < 5)
        retry_at = now.tv_sec + (2u << retries++);
}

// A new BtBluezDevice starts with its own acceptIncoming flag. Reapply the
// class once when the phone is classified, before its first ACL disconnect.
// Class may arrive later than InterfacesAdded. Blocked changes alone must
// never cause a write, and an explicit block ends tracking for this object.
struct Candidate {
    char path[DEVICE_PATH_SIZE];
    bool allowed, handled;
};
static struct Candidate candidates[8];
static unsigned cursor;

static struct Candidate *candidate(const char *path, bool create) {
    if (!device_on_adapter(&selected, path)) return NULL;
    for (size_t i = 0; i < sizeof candidates / sizeof candidates[0]; ++i)
        if (!strcmp(path, candidates[i].path)) return &candidates[i];
    if (!create) return NULL;
    struct Candidate *c = &candidates[cursor++ % (sizeof candidates / sizeof candidates[0])];
    memset(c, 0, sizeof *c);
    strcpy(c->path, path);
    return c;
}

static void device_event(const char *path, DBusMessageIter *props, bool added) {
    struct Candidate *c = candidate(path, added);
    if (!c) return;
    bool phone = false;
    while (dbus_message_iter_get_arg_type(props) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter item, value;
        const char *name;
        dbus_message_iter_recurse(props, &item);
        dbus_message_iter_get_basic(&item, &name);
        dbus_message_iter_next(&item);
        dbus_message_iter_recurse(&item, &value);
        int type = dbus_message_iter_get_arg_type(&value);
        if (!strcmp(name, "Blocked") && type == DBUS_TYPE_BOOLEAN) {
            dbus_bool_t blocked;
            dbus_message_iter_get_basic(&value, &blocked);
            if (blocked) {
                fputs(LOG_PREFIX "Device1.Blocked=true, no automatic override\n", stderr);
                c->handled = true;
            }
            c->allowed = !blocked;
        } else if (!strcmp(name, "Class") && type == DBUS_TYPE_UINT32) {
            dbus_uint32_t cod;
            dbus_message_iter_get_basic(&value, &cod);
            phone = (cod & 0x1f00) == 0x0200;
        }
        dbus_message_iter_next(props);
    }
    if (phone && c->allowed && !c->handled) {
        c->handled = true;
        if (stack_owner[0] && (mode_state == MODE_PENDING || (requested && mode_state == MODE_READY)))
            incoming(true);
    }
}

void rootd_pairing_event(DBusMessage *m) {
    if (!bus || dbus_message_get_type(m) != DBUS_MESSAGE_TYPE_SIGNAL) return;
    if (dbus_message_is_signal(m, DBUS_INTERFACE_DBUS, "NameOwnerChanged") &&
        dbus_message_has_sender(m, DBUS_SERVICE_DBUS)) {
        const char *name, *old, *next;
        if (dbus_message_get_args(m, NULL, DBUS_TYPE_STRING, &name, DBUS_TYPE_STRING, &old,
                                  DBUS_TYPE_STRING, &next, DBUS_TYPE_INVALID) && !strcmp(name, stack_name)) {
            if (!strcmp(old, stack_owner)) {
                stack_owner[0] = 0;
                requested = false;
                mode_state = MODE_PENDING;
            }
            if (*next && strcmp(next, stack_owner)) attach_stack();
        }
        return;
    }
    if (!dbus_message_has_sender(m, selected.owner)) return;
    DBusMessageIter args, array, entry, props;
    if (!dbus_message_iter_init(m, &args)) return;
    const char *path, *iface;
    if (dbus_message_is_signal(m, OBJECTS, "InterfacesAdded") &&
        dbus_message_has_signature(m, "oa{sa{sv}}")) {
        dbus_message_iter_get_basic(&args, &path);
        dbus_message_iter_next(&args);
        dbus_message_iter_recurse(&args, &array);
        while (dbus_message_iter_get_arg_type(&array) == DBUS_TYPE_DICT_ENTRY) {
            dbus_message_iter_recurse(&array, &entry);
            dbus_message_iter_get_basic(&entry, &iface);
            if (!strcmp(iface, DEVICE)) {
                dbus_message_iter_next(&entry);
                dbus_message_iter_recurse(&entry, &props);
                device_event(path, &props, true);
            }
            dbus_message_iter_next(&array);
        }
    } else if (dbus_message_is_signal(m, OBJECTS, "InterfacesRemoved") &&
               dbus_message_has_signature(m, "oas")) {
        dbus_message_iter_get_basic(&args, &path);
        dbus_message_iter_next(&args);
        dbus_message_iter_recurse(&args, &array);
        while (dbus_message_iter_get_arg_type(&array) == DBUS_TYPE_STRING) {
            dbus_message_iter_get_basic(&array, &iface);
            if (!strcmp(iface, DEVICE)) {
                struct Candidate *c = candidate(path, false);
                if (c) memset(c, 0, sizeof *c);
            }
            dbus_message_iter_next(&array);
        }
    } else if (dbus_message_is_signal(m, DBUS_INTERFACE_PROPERTIES, "PropertiesChanged") &&
               dbus_message_has_signature(m, "sa{sv}as")) {
        path = dbus_message_get_path(m);
        dbus_message_iter_get_basic(&args, &iface);
        if (strcmp(iface, DEVICE)) return;
        dbus_message_iter_next(&args);
        dbus_message_iter_recurse(&args, &props);
        device_event(path, &props, false);
    }
}

void rootd_pairing_start(DBusConnection *connection, const char *owner, const AllplayAdapter *adapter) {
    if (bus || !connection || !owner || *owner != ':' || strlen(owner) >= sizeof selected.owner || !adapter ||
        (adapter->owner[0] && strcmp(adapter->owner, owner))) return;
    // The reconnect dispatcher also needs Device1 changes on other radios.
    char match[256];
    snprintf(match, sizeof match, "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',"
             "member='PropertiesChanged',path_namespace='%s',arg0='" DEVICE "'", adapter->path);
    dbus_bus_add_match(connection, match, NULL);
    if (adapter->role == ADAPTER_FRONT && !allplay_native_pairing(adapter)) {
        snprintf(match, sizeof match, "type='signal',sender='org.bluez',interface='" DEVICE "',"
                 "member='Disconnected',path_namespace='%s'", adapter->path);
        dbus_bus_add_match(connection, match, NULL);
        dbus_bus_add_match(connection, "type='signal',sender='org.bluez',interface='" OBJECTS "',"
                           "member='InterfacesRemoved'", NULL);
    }
    if (allplay_native_pairing(adapter)) {
        stack_name = STACK;
        stack_path = "/BluetoothStack";
    } else if (adapter->role == ADAPTER_REAR) {
        stack_name = STACK "Rear";
        stack_path = "/BluetoothStackRear";
    } else return;
    bus = connection;
    selected = *adapter;
    strcpy(selected.owner, owner);
    // These matches live only as long as the private profile connection.
    snprintf(match, sizeof match, "type='signal',sender='org.freedesktop.DBus',"
                       "interface='org.freedesktop.DBus',member='NameOwnerChanged',"
                       "arg0='%s'", stack_name);
    dbus_bus_add_match(bus, match, NULL);
    dbus_bus_add_match(bus, "type='signal',sender='org.bluez',interface='" OBJECTS "'", NULL);
    attach_stack();
}

void rootd_pairing_invalidate(void) {
    requested = false;
    bus = NULL;
}

void rootd_pairing_stop(void) {
    atomic_store(&resume_requested, false);
    retry_at = 0;
    if (bus && requested && stack_owner[0] && dbus_connection_get_is_connected(bus)) incoming(false);
    bus = NULL;
    requested = false;
    mode_state = MODE_PENDING;
    stack_owner[0] = 0;
    stack_name = stack_path = NULL;
    memset(&selected, 0, sizeof selected);
    cursor = 0;
    memset(candidates, 0, sizeof candidates);
}
