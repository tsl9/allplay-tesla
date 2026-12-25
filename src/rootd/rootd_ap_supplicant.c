// Manage one transient AP profile, leaving the station and saved profiles alone.
#include "rootd_ap_config.h"
#include "rootd_ap_supplicant.h"

#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define WPA "fi.w1.wpa_supplicant1"
#define ROOT "/fi/w1/wpa_supplicant1"
#define IFACE WPA ".Interface"
#define LOG "allplay-rootd: onboard AP: supplicant "

// A service may put arbitrary data in an error message or even its name.
// Only report explicitly recognized names, never the remote strings.
static const char *error_label(const DBusError *error) {
    static const char *const known[] = {
        DBUS_ERROR_ACCESS_DENIED, DBUS_ERROR_NO_REPLY, DBUS_ERROR_TIMEOUT,
        DBUS_ERROR_DISCONNECTED, DBUS_ERROR_FAILED, DBUS_ERROR_NO_MEMORY,
        DBUS_ERROR_INVALID_ARGS, DBUS_ERROR_UNKNOWN_METHOD, DBUS_ERROR_UNKNOWN_INTERFACE,
        DBUS_ERROR_UNKNOWN_OBJECT, DBUS_ERROR_UNKNOWN_PROPERTY,
        DBUS_ERROR_NAME_HAS_NO_OWNER, DBUS_ERROR_SERVICE_UNKNOWN,
        WPA ".InvalidArgs", WPA ".UnknownError", WPA ".NetworkUnknown",
        WPA ".InterfaceUnknown", WPA ".InterfaceExists",
    };
    for (size_t i = 0; i < sizeof known / sizeof *known; ++i)
        if (dbus_error_has_name(error, known[i])) return known[i];
    return "unclassified";
}

static bool step(bool ok, const char *name) {
    if (!ok) fprintf(stderr, LOG "failed stage=%s\n", name);
    return ok;
}

static struct {
    char owner[DBUS_MAXIMUM_NAME_LENGTH + 1], iface[128], network[160];
    bool created;
} ap;

void rootd_ap_supplicant_forget(void) {
    memset(&ap, 0, sizeof ap);
}

// Always address the original unique owner, even during rollback. Never
// activate a service or include profile data in logs or command arguments.
static DBusMessage *send_call(DBusConnection *bus, DBusMessage *m, const char *signature,
                              DBusError *error, const char *stage) {
    if (!m) return NULL;
    DBusError local = DBUS_ERROR_INIT;
    if (!error) error = &local;
    dbus_message_set_auto_start(m, FALSE);
    DBusMessage *reply = bus ? dbus_connection_send_with_reply_and_block(bus, m, 1200, error) : NULL;
    if (!reply && !(dbus_message_has_member(m, "GetInterface") &&
                    dbus_error_has_name(error, WPA ".InterfaceUnknown")) &&
                  !(dbus_message_has_member(m, "CreateInterface") &&
                    dbus_error_has_name(error, WPA ".InterfaceExists")))
        fprintf(stderr, LOG "failed stage=%s error=%s\n", stage, error_label(error));
    dbus_error_free(&local);
    if (reply && (dbus_message_get_type(reply) != DBUS_MESSAGE_TYPE_METHOD_RETURN ||
                  !dbus_message_has_sender(reply, dbus_message_get_destination(m)) ||
                  !dbus_message_has_signature(reply, signature))) {
        fprintf(stderr, LOG "failed stage=%s invalid-reply\n", stage);
        dbus_message_unref(reply);
        reply = NULL;
    }
    dbus_message_unref(m);
    return reply;
}

static bool read_name(DBusMessage *reply, int type, char *out, size_t cap) {
    if (!reply) return false;
    const char *name;
    bool ok = dbus_message_get_args(reply, NULL, type, &name, DBUS_TYPE_INVALID) &&
              strlen(name) < cap;
    if (ok) strcpy(out, name);
    dbus_message_unref(reply);
    return ok;
}

static bool service_owner(DBusConnection *bus, char *out) {
    const char *name = WPA;
    DBusMessage *m = dbus_message_new_method_call(DBUS_SERVICE_DBUS, DBUS_PATH_DBUS,
        DBUS_INTERFACE_DBUS, "GetNameOwner");
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    return read_name(send_call(bus, m, "s", NULL, "GetNameOwner"), DBUS_TYPE_STRING, out, sizeof ap.owner)
        && out[0] == ':';
}

static bool path_action(DBusConnection *bus, const char *method, const char *path) {
    bool root = !strcmp(method, "RemoveInterface");
    DBusMessage *m = dbus_message_new_method_call(ap.owner, root ? ROOT : ap.iface,
                                                  root ? WPA : IFACE, method);
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_OBJECT_PATH, &path, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = send_call(bus, m, "", NULL, method);
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
}

static bool setting(DBusMessageIter *dict, const char *key, const char *s, int32_t number) {
    DBusMessageIter entry, value;
    return dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry) &&
           dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key) &&
           dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, s ? "s" : "i", &value) &&
           (s ? dbus_message_iter_append_basic(&value, DBUS_TYPE_STRING, &s)
              : dbus_message_iter_append_basic(&value, DBUS_TYPE_INT32, &number)) &&
           dbus_message_iter_close_container(&entry, &value) &&
           dbus_message_iter_close_container(dict, &entry);
}

// Only a definite InterfaceUnknown permits CreateInterface. ConnMan can
// register the new netdev first, in which case we do not own that object.
static int lookup(DBusConnection *bus, char *path) {
    const char *name = ROOTD_AP_NAME;
    DBusMessage *m = dbus_message_new_method_call(ap.owner, ROOT, WPA, "GetInterface");
    if (!m) return -1;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return -1;
    }
    DBusError error = DBUS_ERROR_INIT;
    DBusMessage *reply = send_call(bus, m, "o", &error, "GetInterface");
    bool missing = dbus_error_has_name(&error, WPA ".InterfaceUnknown");
    dbus_error_free(&error);
    return read_name(reply, DBUS_TYPE_OBJECT_PATH, path, sizeof ap.iface) ? 1 : missing ? 0 : -1;
}

static bool create(DBusConnection *bus, const char *ssid, const char *password, int32_t frequency) {
    DBusMessage *m = dbus_message_new_method_call(ap.owner, ssid ? ap.iface : ROOT,
        ssid ? IFACE : WPA, ssid ? "AddNetwork" : "CreateInterface");
    if (!m) return false;
    DBusMessageIter args, dict;
    dbus_message_iter_init_append(m, &args);
    if (!dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict)) goto failure;
    if (ssid) {
        if (!setting(&dict, "ssid", ssid, 0) || !setting(&dict, "mode", NULL, 2) ||
            !setting(&dict, "frequency", NULL, frequency) ||
            !setting(&dict, "proto", "RSN", 0) || !setting(&dict, "pairwise", "CCMP", 0) ||
            !setting(&dict, "group", "CCMP", 0) || !setting(&dict, "key_mgmt", "WPA-PSK", 0) ||
            !setting(&dict, "psk", password, 0)) goto failure;
    } else if (!setting(&dict, "Ifname", ROOTD_AP_NAME, 0) || !setting(&dict, "Driver", "nl80211", 0)) {
        goto failure;
    }
    if (!dbus_message_iter_close_container(&args, &dict)) goto failure;
    DBusError error = DBUS_ERROR_INIT;
    DBusMessage *reply = send_call(bus, m, "o", &error, ssid ? "AddNetwork" : "CreateInterface");
    bool exists = dbus_error_has_name(&error, WPA ".InterfaceExists");
    dbus_error_free(&error);
    if (!ssid) {
        if (exists) return lookup(bus, ap.iface) == 1;
        ap.created = read_name(reply, DBUS_TYPE_OBJECT_PATH, ap.iface, sizeof ap.iface);
        return ap.created;
    }
    if (!read_name(reply, DBUS_TYPE_OBJECT_PATH, ap.network, sizeof ap.network)) return false;
    size_t n = strlen(ap.iface);
    if (!strncmp(ap.network, ap.iface, n) && !strncmp(ap.network + n, "/Networks/", 10)) return true;
    ap.network[0] = 0;
    return false;
failure:
    dbus_message_unref(m);
    return false;
}

static DBusMessage *property(DBusConnection *bus, const char *key, DBusMessageIter *value) {
    const char *iface = IFACE;
    DBusMessage *m = dbus_message_new_method_call(ap.owner, ap.iface, DBUS_INTERFACE_PROPERTIES, "Get");
    if (!m) return NULL;
    if (!dbus_message_append_args(m, DBUS_TYPE_STRING, &iface, DBUS_TYPE_STRING, &key, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return NULL;
    }
    DBusMessage *reply = send_call(bus, m, "v", NULL, key);
    if (reply) {
        DBusMessageIter args;
        dbus_message_iter_init(reply, &args);
        dbus_message_iter_recurse(&args, value);
    }
    return reply;
}

static int matches(DBusConnection *bus, const char *key, int type, const char *expected) {
    DBusMessageIter value;
    DBusMessage *reply = property(bus, key, &value);
    if (!reply) return -1;
    int match = -1;
    if (dbus_message_iter_get_arg_type(&value) == type) {
        const char *s;
        dbus_message_iter_get_basic(&value, &s);
        match = !strcmp(s, expected);
    }
    dbus_message_unref(reply);
    return match;
}

enum { EMPTY = 0, OWN = 1, OTHER = 2 };
static int networks(DBusConnection *bus) {
    DBusMessageIter value, paths;
    DBusMessage *reply = property(bus, "Networks", &value);
    if (!reply) return -1;
    int flags = -1;
    if (dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_ARRAY &&
        dbus_message_iter_get_element_type(&value) == DBUS_TYPE_OBJECT_PATH) {
        flags = EMPTY;
        dbus_message_iter_recurse(&value, &paths);
        while (dbus_message_iter_get_arg_type(&paths) == DBUS_TYPE_OBJECT_PATH) {
            const char *s;
            dbus_message_iter_get_basic(&paths, &s);
            flags |= !strcmp(s, ap.network) ? OWN : OTHER;
            dbus_message_iter_next(&paths);
        }
    }
    dbus_message_unref(reply);
    return flags;
}

static int current(DBusConnection *bus) {
    char owner[sizeof ap.owner], path[sizeof ap.iface];
    if (!service_owner(bus, owner)) return -1;
    if (strcmp(ap.owner, owner)) return 0;
    int result = lookup(bus, path);
    if (result != 1) return result;
    if (strcmp(path, ap.iface)) return 0;
    return matches(bus, "Ifname", DBUS_TYPE_STRING, ROOTD_AP_NAME);
}

bool rootd_ap_supplicant_stop(DBusConnection *bus) {
    int same = ap.iface[0] ? current(bus) : 0;
    if (!step(same >= 0, "stop-identity")) return false;
    if (same) {
        int flags = networks(bus);
        if (!step(flags >= 0, "stop-profiles")) return false;
        if ((flags & OWN) && !path_action(bus, "RemoveNetwork", ap.network)) return false;
        ap.network[0] = 0;
        if (ap.created && !(flags & OTHER)) {
            if (!step(current(bus) == 1, "remove-identity") || !step(networks(bus) == EMPTY, "remove-empty") ||
                !path_action(bus, "RemoveInterface", ap.iface)) return false;
        }
    }
    rootd_ap_supplicant_forget();
    return true;
}

bool rootd_ap_supplicant_start(DBusConnection *bus, const char *ssid, const char *password,
                               unsigned frequency) {
    if (!bus || ap.iface[0] || !ssid || !*ssid || strlen(ssid) > 32 ||
        !password || strlen(password) < 8 || strlen(password) > 63 ||
        !dbus_validate_utf8(ssid, NULL) || !dbus_validate_utf8(password, NULL) ||
        !frequency || frequency > INT32_MAX) return step(false, "preflight");
    if (!step(service_owner(bus, ap.owner), "owner")) return false;
    int found = lookup(bus, ap.iface);
    if (!step(found >= 0, "lookup") || (!found && !step(create(bus, NULL, NULL, 0), "create")) ||
        !step(current(bus) == 1, "before-add-identity") || !step(networks(bus) == EMPTY, "before-add-empty") ||
        !step(create(bus, ssid, password, (int32_t)frequency), "add") ||
        !step(current(bus) == 1, "after-add-identity") || !step(networks(bus) == OWN, "after-add-only-own") ||
        !step(path_action(bus, "SelectNetwork", ap.network), "select")) {
        rootd_ap_supplicant_stop(bus);
        return false;
    }
    return true;
}

int rootd_ap_supplicant_ready(DBusConnection *bus) {
    if (!ap.network[0]) return -1;
    // A confirmed service restart or missing interface means our AP is
    // gone. Let the normal radio recovery path recreate it. A D-Bus read
    // failure remains unknown and must not trigger a restart.
    int same = current(bus);
    if (same != 1) return same;
    int complete = matches(bus, "State", DBUS_TYPE_STRING, "completed");
    if (complete != 1) return complete;
    return matches(bus, "CurrentNetwork", DBUS_TYPE_OBJECT_PATH, ap.network) == 1 ? 1 : -1;
}
