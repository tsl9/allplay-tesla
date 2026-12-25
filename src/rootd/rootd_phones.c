// Paired phones remain visible with CarPlay advertising off. Only the
// rootd main thread writes the view's read-only snapshot and removes bonds.
#include "rootd_phones.h"
#include "rootd_reconnect.h"

#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static PairedDevices previous;
static bool published;
static DeviceCommand failure;
static time_t error_until;

static time_t seconds_now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec;
}

static DBusMessage *call(DBusConnection *bus, DBusMessage *m, int timeout) {
    if (!m) return NULL;
    dbus_message_set_auto_start(m, FALSE);
    DBusError err = DBUS_ERROR_INIT;
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, m, timeout, &err);
    if (reply && dbus_message_get_type(reply) != DBUS_MESSAGE_TYPE_METHOD_RETURN) {
        dbus_message_unref(reply);
        reply = NULL;
    }
    if (!reply && dbus_message_has_member(m, "RemoveDevice"))
        fprintf(stderr, "allplay-rootd: RemoveDevice failed (%s)\n", err.name ? err.name : "no reply");
    dbus_error_free(&err);
    dbus_message_unref(m);
    return reply;
}

static bool inventory(DBusConnection *bus, PairedDevices *list, char *owner,
                      const AllplayAdapter *adapter) {
    if (!bus || !adapter) return false;
    const char *destination = adapter->owner[0] ? adapter->owner : "org.bluez";
    DBusMessage *reply = call(bus, dbus_message_new_method_call(destination, "/",
        "org.freedesktop.DBus.ObjectManager", "GetManagedObjects"), 1500);
    if (!reply) return false;
    const char *sender = dbus_message_get_sender(reply);
    bool ok = sender && sender[0] == ':' && strlen(sender) <= DBUS_MAXIMUM_NAME_LENGTH &&
              devices_parse(reply, list, adapter);
    if (ok) strcpy(owner, sender);
    dbus_message_unref(reply);
    return ok;
}

static bool remove_phone(DBusConnection *bus, const char *owner, const char *id,
                         const AllplayAdapter *adapter) {
    // Address the exact BlueZ instance that just returned this paired phone.
    char path[DEVICE_PATH_SIZE];
    snprintf(path, sizeof path, "%s/dev_%s", adapter->path, id);
    const char *object = path;
    DBusMessage *m = dbus_message_new_method_call(owner, adapter->path,
            "org.bluez.Adapter1", "RemoveDevice");
    if (!m) return false;
    if (!dbus_message_append_args(m, DBUS_TYPE_OBJECT_PATH, &object, DBUS_TYPE_INVALID)) {
        dbus_message_unref(m);
        return false;
    }
    DBusMessage *reply = call(bus, m, 6000);
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
}

static PairedDevice *lookup(PairedDevices *list, const char *id) {
    for (size_t i = 0; i < list->count; i++)
        if (!strcmp(id, list->items[i].id)) return &list->items[i];
    return NULL;
}

static void publish(const char *path, gid_t group, PairedDevices *list, const AllplayAdapter *adapter) {
    rootd_reconnect_status(list, adapter);
    if (seconds_now() < error_until && !strcmp(failure.adapter, list->adapter)) {
        PairedDevice *row = lookup(list, failure.id);
        if (row) row->flags |= failure.forget ? DEVICE_REMOVE_FAILED : DEVICE_CONNECT_FAILED;
    }
    if (published && !memcmp(&previous, list, sizeof previous) && !access(path, F_OK)) return;
    if (devices_publish(path, list, group)) {
        previous = *list;
        published = true;
    } else {
        unlink(path);
        published = false;
    }
}

const PairedDevices *rootd_phones_previous(void) {
    return published ? &previous : NULL;
}

void rootd_phones_close(const char *path) {
    unlink(path);
    published = false;
    memset(&previous, 0, sizeof previous);
    error_until = 0;
}

void rootd_phones_sync(DBusConnection *bus, const char *path, gid_t group,
                       const DeviceCommand *command, const AllplayAdapter *adapter) {
    PairedDevices list;
    char owner[DBUS_MAXIMUM_NAME_LENGTH + 1];
    if (!inventory(bus, &list, owner, adapter)) {
        rootd_phones_close(path);
        return;
    }
    // Re-check both the snapshot shown to the user and the live paired set.
    // Never submit a guessed object path or a command for a disappeared phone.
    if (command && device_id_valid(command->id) && published &&
        !strcmp(command->adapter, previous.adapter) && !strcmp(command->adapter, list.adapter) &&
        lookup(&previous, command->id)) {
        PairedDevice *row = lookup(&list, command->id);
        error_until = 0;
        bool ok = false;
        if (row && command->forget && rootd_reconnect_forget(row->id, adapter)) {
            publish(path, group, &list, adapter);
            ok = remove_phone(bus, owner, command->id, adapter);
            bool refreshed = inventory(bus, &list, owner, adapter);
            rootd_reconnect_forgotten();
            if (!refreshed) { rootd_phones_close(path); return; }
            if (lookup(&list, command->id)) ok = false;
        } else if (row && !command->forget && (row->flags & DEVICE_IAP) &&
                   !(row->flags & DEVICE_BLOCKED)) {
            ok = rootd_reconnect_manual(row->id, adapter);
        }
        if (!ok) {
            failure = *command;
            error_until = seconds_now() + 9;
        }
    }
    publish(path, group, &list, adapter);
}
