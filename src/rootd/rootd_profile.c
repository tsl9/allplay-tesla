// BlueZ Profile1 and Agent1 for allplay-rootd. Keep a separate connection
// from the adapter/hotspot commands so callbacks can run during a slow toggle.
#include "rootd_profile.h"
#include "rootd_devices.h"
#include "rootd_iap2.h"
#include "rootd_pairing.h"
#include "rootd_reconnect.h"
#include <dbus/dbus.h>
#include <stdio.h>
#include <string.h>

#define BLUEZ "org.bluez"
#define MANAGER "/org/bluez"
#define PROFILE_MGR BLUEZ ".ProfileManager1"
#define AGENT_MGR BLUEZ ".AgentManager1"
#define AGENT_PATH "/org/allplay/agent"
#define OBJECTS "org.freedesktop.DBus.ObjectManager"
#define ADAPTER_IFACE BLUEZ ".Adapter1"

struct Profile {
    const char *path, *uuid, *name;
    dbus_uint16_t channel;
    bool registered;
};
static struct Profile profiles[] = {
    {"/org/allplay/profile/iap2", WIRELESS_IAP_UUID, "Wireless iAP", 3, false},
    {"/org/allplay/profile/carplay", CARPLAY_UUID, "CarPlay", 4, false},
    {PHONE_PROFILE, PHONE_IAP_UUID, "Wireless iAP phone", 0, false}
};
#define PROFILE_COUNT (sizeof profiles / sizeof profiles[0])

static DBusConnection *connection;
static AllplayAdapter selected;
static bool agent_registered;

static DBusMessage *call(DBusMessage *request, int timeout) {
    DBusError error = DBUS_ERROR_INIT;
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(connection, request, timeout, &error);
    // 200.11 libdbus can return the error message as well as setting error.
    if (reply && dbus_message_get_type(reply) == DBUS_MESSAGE_TYPE_ERROR) {
        dbus_message_unref(reply);
        reply = NULL;
    }
    if (!reply)
        fprintf(stderr, "allplay-rootd: BlueZ %s failed (%s)\n",
                dbus_message_get_member(request), error.name ? error.name : "no reply");
    dbus_error_free(&error);
    dbus_message_unref(request);
    return reply;
}

static bool identify_bluez(void) {
    const char *name = BLUEZ, *id = NULL;
    // Watch the well-known name before resolving it. Discard registrations
    // on replacement instead of forwarding old sessions to a new owner.
    dbus_bus_add_match(connection, "type='signal',sender='org.freedesktop.DBus',"
                       "interface='org.freedesktop.DBus',member='NameOwnerChanged',"
                       "arg0='org.bluez'", NULL);
    // The daemon can keep its bus name across controller replacements.
    dbus_bus_add_match(connection, "type='signal',sender='org.bluez',interface='" OBJECTS "',"
                       "member='InterfacesRemoved'", NULL);
    dbus_bus_add_match(connection, "type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',"
                       "member='PropertiesChanged',arg0='" ADAPTER_IFACE "'", NULL);
    DBusMessage *m = dbus_message_new_method_call(DBUS_SERVICE_DBUS, DBUS_PATH_DBUS,
                                                 DBUS_INTERFACE_DBUS, "GetNameOwner");
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = call(m, 1500);
    if (!reply) return false;
    bool ok = dbus_message_get_args(reply, NULL, DBUS_TYPE_STRING, &id, DBUS_TYPE_INVALID) &&
              id && id[0] == ':' && strlen(id) < sizeof selected.owner &&
              (!selected.owner[0] || !strcmp(id, selected.owner));
    if (ok) strcpy(selected.owner, id);
    dbus_message_unref(reply);
    return ok;
}

static bool option(DBusMessageIter *array, const char *name, const char *sig, const void *data) {
    DBusMessageIter entry, value;
    if (!dbus_message_iter_open_container(array, DBUS_TYPE_DICT_ENTRY, NULL, &entry)) return false;
    if (!dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &name) ||
        !dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, sig, &value)) goto fail;
    if (!dbus_message_iter_append_basic(&value, *sig, data)) {
        dbus_message_iter_abandon_container(&entry, &value);
        goto fail;
    }
    if (!dbus_message_iter_close_container(&entry, &value)) goto fail;
    return dbus_message_iter_close_container(array, &entry);
fail:
    dbus_message_iter_abandon_container(array, &entry);
    return false;
}

static bool register_profile(const struct Profile *p) {
    DBusMessage *m = dbus_message_new_method_call(selected.owner, MANAGER, PROFILE_MGR, "RegisterProfile");
    if (!m) return false;
    DBusMessageIter args, options;
    const bool client = p->channel == 0;
    const char *role = client ? "client" : "server";
    dbus_bool_t auto_connect = !client, authenticate = TRUE;
    dbus_message_iter_init_append(m, &args);
    if (!dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &p->path) ||
        !dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &p->uuid) ||
        !dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &options)) goto fail;
    if (!option(&options, "Name", "s", &p->name) || !option(&options, "Role", "s", &role) ||
        (client ? !option(&options, "RequireAuthentication", "b", &authenticate)
                : !option(&options, "Channel", "q", &p->channel)) ||
        !option(&options, "AutoConnect", "b", &auto_connect)) {
        dbus_message_iter_abandon_container(&args, &options);
        goto fail;
    }
    if (!dbus_message_iter_close_container(&args, &options)) goto fail;
    DBusMessage *reply = call(m, 2000);
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
fail:
    dbus_message_unref(m);
    return false;
}

static bool manager_call(const char *iface, const char *method, const char *path,
                         const char *capability) {
    DBusMessage *m = dbus_message_new_method_call(selected.owner, MANAGER, iface, method);
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_OBJECT_PATH, &path, DBUS_TYPE_INVALID) ||
        (capability && !dbus_message_append_args(m, DBUS_TYPE_STRING, &capability, DBUS_TYPE_INVALID))) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = call(m, !strncmp(method, "Unregister", 10) ? 300 : 2000);
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
}

void rootd_profile_stop(void) {
    if (!connection) return;
    rootd_reconnect_stop();
    rootd_pairing_stop();
    rootd_iap2_disconnect(NULL, NULL);
    const bool online = selected.owner[0] && dbus_connection_get_is_connected(connection);
    if (online && agent_registered)
        manager_call(AGENT_MGR, "UnregisterAgent", AGENT_PATH, NULL);
    agent_registered = false;
    for (size_t i = 0; i < PROFILE_COUNT; ++i) {
        if (online && profiles[i].registered)
            manager_call(PROFILE_MGR, "UnregisterProfile", profiles[i].path, NULL);
        profiles[i].registered = false;
    }
    dbus_connection_close(connection);
    dbus_connection_unref(connection);
    connection = NULL;
    memset(&selected, 0, sizeof selected);
}

bool rootd_profile_start(const AllplayAdapter *adapter) {
    if (!adapter || !adapter->path[0] || !adapter->address[0]) return false;
    if (connection)
        return selected.index == adapter->index && selected.role == adapter->role &&
               selected.native_bcm == adapter->native_bcm && selected.direct_qca == adapter->direct_qca &&
               !strcmp(selected.path, adapter->path) && !strcmp(selected.address, adapter->address) &&
               (!adapter->owner[0] || !strcmp(selected.owner, adapter->owner));
    DBusError error = DBUS_ERROR_INIT;
    connection = dbus_bus_get_private(DBUS_BUS_SYSTEM, &error);
    dbus_error_free(&error);
    if (!connection) return false;
    selected = *adapter;
    dbus_connection_set_exit_on_disconnect(connection, FALSE);
    if (!dbus_connection_can_send_type(connection, DBUS_TYPE_UNIX_FD) || !identify_bluez()) goto fail;
    for (size_t i = 0; i < PROFILE_COUNT; ++i) {
        if (!register_profile(&profiles[i])) {
            if (profiles[i].channel) goto fail;
            fputs("allplay-rootd: phone client unavailable, inbound pairing only\n", stderr);
            continue;
        }
        profiles[i].registered = true;
    }
    // The direct UART front stacks own phone pairing and confirmation.
    // Register the iAP profiles without replacing the vehicle's agent.
    if (!allplay_native_pairing(&selected)) {
        if (!manager_call(AGENT_MGR, "RegisterAgent", AGENT_PATH, "NoInputNoOutput")) goto fail;
        agent_registered = true;
        if (!manager_call(AGENT_MGR, "RequestDefaultAgent", AGENT_PATH, NULL)) goto fail;
    }
    rootd_pairing_start(connection, selected.owner, &selected);
    rootd_reconnect_start(connection, selected.owner, profiles[PROFILE_COUNT - 1].registered, &selected);
    return true;
fail:
    rootd_profile_stop();
    return false;
}

static DBusMessage *agent_reply(DBusMessage *m) {
    const char *pin = "0000";
    const dbus_uint32_t passkey = 0;
    const char *method = dbus_message_get_member(m);
    const struct { const char *name, *signature; } methods[] = {
        {"RequestPinCode", "o"}, {"RequestPasskey", "o"}, {"RequestAuthorization", "o"},
        {"RequestConfirmation", "ou"}, {"DisplayPinCode", "os"}, {"DisplayPasskey", "ouq"},
        {"AuthorizeService", "os"}, {"Cancel", ""}
    };
    for (size_t i = 0; i < sizeof methods / sizeof methods[0]; ++i) {
        if (strcmp(method, methods[i].name)) continue;
        if (!dbus_message_has_signature(m, methods[i].signature))
            return dbus_message_new_error(m, DBUS_ERROR_INVALID_ARGS, "Invalid agent arguments");
        if (methods[i].signature[0] == 'o') {
            DBusMessageIter it;
            const char *device = NULL;
            dbus_message_iter_init(m, &it);
            dbus_message_iter_get_basic(&it, &device);
            if (!device_on_adapter(&selected, device))
                return dbus_message_new_error(m, BLUEZ ".Error.Rejected", "Unexpected adapter");
        }
        DBusMessage *r = dbus_message_new_method_return(m);
        if (!r) return NULL;
        if (!strcmp(method, "RequestPinCode"))
            dbus_message_append_args(r, DBUS_TYPE_STRING, &pin, DBUS_TYPE_INVALID);
        else if (!strcmp(method, "RequestPasskey"))
            dbus_message_append_args(r, DBUS_TYPE_UINT32, &passkey, DBUS_TYPE_INVALID);
        return r;
    }
    return dbus_message_new_error(m, DBUS_ERROR_UNKNOWN_METHOD, "Unknown agent method");
}

static DBusMessage *profile_reply(DBusMessage *m, const char *path) {
    const char *device = NULL;
    if (dbus_message_has_member(m, "NewConnection")) {
        DBusMessageIter it;
        if (!dbus_message_has_signature(m, "oha{sv}") || !dbus_message_iter_init(m, &it))
            return dbus_message_new_error(m, DBUS_ERROR_INVALID_ARGS, "Expected device, fd, properties");
        dbus_message_iter_get_basic(&it, &device);
        if (!device_on_adapter(&selected, device) ||
            !rootd_reconnect_accept(device, !strcmp(path, PHONE_PROFILE)))
            return dbus_message_new_error(m, BLUEZ ".Error.Rejected", "Phone connection unavailable");
        dbus_message_iter_next(&it);
        int fd = -1;
        dbus_message_iter_get_basic(&it, &fd); // libdbus returns an owned duplicate
        if (fd < 0 || !rootd_iap2_connect(path, device, fd))
            return dbus_message_new_error(m, BLUEZ ".Error.Rejected", "iAP2 connection unavailable");
        rootd_reconnect_link(device);
        return dbus_message_new_method_return(m);
    }
    if (dbus_message_has_member(m, "RequestDisconnection") && dbus_message_has_signature(m, "o") &&
        dbus_message_get_args(m, NULL, DBUS_TYPE_OBJECT_PATH, &device, DBUS_TYPE_INVALID)) {
        if (!device_on_adapter(&selected, device))
            return dbus_message_new_error(m, BLUEZ ".Error.Rejected", "Unexpected adapter");
        rootd_iap2_disconnect(path, device);
        return dbus_message_new_method_return(m);
    }
    return dbus_message_new_error(m, DBUS_ERROR_UNKNOWN_METHOD, "Unknown profile method");
}

static DBusMessage *dispatch(DBusMessage *m, bool *alive) {
    if (!dbus_message_has_sender(m, selected.owner))
        return dbus_message_new_error(m, DBUS_ERROR_ACCESS_DENIED, "Only BlueZ may call this object");
    const bool release = dbus_message_has_member(m, "Release") && dbus_message_has_signature(m, "");
    if (dbus_message_has_interface(m, BLUEZ ".Agent1") && dbus_message_has_path(m, AGENT_PATH)) {
        if (!agent_registered)
            return dbus_message_new_error(m, BLUEZ ".Error.Rejected", "Agent not registered");
        if (!release) return agent_reply(m);
        *alive = agent_registered = false;
        return dbus_message_new_method_return(m);
    }
    if (dbus_message_has_interface(m, BLUEZ ".Profile1")) {
        for (size_t i = 0; i < PROFILE_COUNT; ++i) {
            if (!profiles[i].registered || !dbus_message_has_path(m, profiles[i].path)) continue;
            if (!release) return profile_reply(m, profiles[i].path);
            *alive = profiles[i].registered = false;
            return dbus_message_new_method_return(m);
        }
    }
    return dbus_message_new_error(m, DBUS_ERROR_UNKNOWN_OBJECT, "Unknown BlueZ object");
}

static bool contains_name(DBusMessageIter *array, const char *name) {
    DBusMessageIter item;
    dbus_message_iter_recurse(array, &item);
    while (dbus_message_iter_get_arg_type(&item) == DBUS_TYPE_STRING) {
        const char *value;
        dbus_message_iter_get_basic(&item, &value);
        if (!strcmp(value, name)) return true;
        dbus_message_iter_next(&item);
    }
    return false;
}

static bool adapter_lost(DBusMessage *m) {
    if (!dbus_message_has_sender(m, selected.owner)) return false;
    DBusMessageIter args;
    const char *value;
    if (dbus_message_is_signal(m, OBJECTS, "InterfacesRemoved") &&
        dbus_message_has_signature(m, "oas")) {
        dbus_message_iter_init(m, &args);
        dbus_message_iter_get_basic(&args, &value);
        dbus_message_iter_next(&args);
        return !strcmp(value, selected.path) && contains_name(&args, ADAPTER_IFACE);
    }
    if (!dbus_message_is_signal(m, DBUS_INTERFACE_PROPERTIES, "PropertiesChanged") ||
        !dbus_message_has_path(m, selected.path) || !dbus_message_has_signature(m, "sa{sv}as"))
        return false;
    dbus_message_iter_init(m, &args);
    dbus_message_iter_get_basic(&args, &value);
    if (strcmp(value, ADAPTER_IFACE)) return false;
    dbus_message_iter_next(&args);
    DBusMessageIter props;
    dbus_message_iter_recurse(&args, &props);
    while (dbus_message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter entry, variant;
        dbus_message_iter_recurse(&props, &entry);
        dbus_message_iter_get_basic(&entry, &value);
        if (!strcmp(value, "Address")) {
            dbus_message_iter_next(&entry);
            dbus_message_iter_recurse(&entry, &variant);
            if (dbus_message_iter_get_arg_type(&variant) != DBUS_TYPE_STRING) return true;
            dbus_message_iter_get_basic(&variant, &value);
            char address[18];
            if (!allplay_normalize_address(value, address) || strcmp(address, selected.address))
                return true;
        }
        dbus_message_iter_next(&props);
    }
    dbus_message_iter_next(&args);
    return contains_name(&args, "Address");
}

bool rootd_profile_pump(int timeout_ms) {
    if (!connection || !dbus_connection_read_write(connection, timeout_ms)) return false;
    bool alive = true;
    for (int i = 0; alive && i < 32; ++i) {
        DBusMessage *m = dbus_connection_pop_message(connection);
        if (!m) break;
        if (adapter_lost(m)) {
            rootd_pairing_invalidate();
            alive = false;
        } else if (dbus_message_is_signal(m, DBUS_INTERFACE_DBUS, "NameOwnerChanged") &&
            dbus_message_has_sender(m, DBUS_SERVICE_DBUS)) {
            const char *name, *old, *next;
            if (dbus_message_get_args(m, NULL, DBUS_TYPE_STRING, &name, DBUS_TYPE_STRING, &old,
                                      DBUS_TYPE_STRING, &next, DBUS_TYPE_INVALID) &&
                !strcmp(name, BLUEZ) && !strcmp(old, selected.owner)) {
                rootd_pairing_invalidate();
                selected.owner[0] = 0;
                alive = false;
            }
        } else if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_METHOD_CALL) {
            DBusMessage *reply = dispatch(m, &alive);
            if (reply) {
                if (!dbus_message_get_no_reply(m)) dbus_connection_send(connection, reply, NULL);
                dbus_message_unref(reply);
            }
        }
        if (alive) {
            rootd_pairing_event(m);
            rootd_reconnect_event(m);
        }
        dbus_message_unref(m);
    }
    if (alive) {
        rootd_pairing_tick();
        rootd_reconnect_tick();
    }
    return alive && dbus_connection_get_is_connected(connection);
}
