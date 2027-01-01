// Only BlueZ's cached, bonded phone objects are eligible. A directed
// ConnectProfile asks BlueZ to page the peer and do its own SDP lookup.
// Do not start discovery, pair, change trust, unblock, or connect audio.
#include "rootd_reconnect.h"
#include "rootd_iap2.h"

#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <strings.h>
#include <time.h>

#define OBJECTS "org.freedesktop.DBus.ObjectManager"
#define DEVICE "org.bluez.Device1"
#define LOG "allplay-rootd: reconnect "
#define HANDOFF_MS 90000 // allow the full initial iAP2 timeout plus Wi-Fi setup
typedef char DevicePath[DEVICE_PATH_SIZE];

// The dispatcher alone touches the D-Bus connection and iAP2 sessions.
// Under this lock the main thread can snapshot status and submit an intent.
// No blocking bus call runs while the mutex is held.
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static atomic_bool enabled;
static DBusConnection *bus;
static struct {
    AllplayAdapter adapter;
    enum { WAIT, LIST, DIAL } phase;
    dbus_uint32_t serial;
    long long due, deadline, handoff;
    unsigned failures;
    int receiver;
    bool was_enabled, refused, client, hotspot_changed;
    DevicePath manual, removing, error;
    long long error_until;
    DevicePath target, last_attempt, link, preferred;
    DevicePath disconnected;
    FrontBlock block;
    long long retry_after;
    bool blocked;
} state;

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

static bool same_adapter(const AllplayAdapter *adapter) {
    return bus && !strcmp(state.adapter.path, adapter->path) &&
           !strcmp(state.adapter.address, adapter->address) &&
           (!adapter->owner[0] || !strcmp(state.adapter.owner, adapter->owner));
}

void rootd_reconnect_ready(bool ready) {
    atomic_store(&enabled, ready);
}

static void cancel_block(void) {
    state.disconnected[0] = 0;
    state.blocked = false;
}

void rootd_reconnect_cancel_block(void) {
    pthread_mutex_lock(&lock);
    cancel_block();
    pthread_mutex_unlock(&lock);
}

bool rootd_reconnect_take_block(const AllplayAdapter *adapter, FrontBlock *out) {
    pthread_mutex_lock(&lock);
    long long now = now_ms();
    // The projection may stay active until its Wi-Fi read timeout. Let the
    // receiver finish first and allow the native log writers to catch up.
    long long age = now - state.block.mono_ms;
    bool take = state.blocked && allplay_same_adapter(&state.adapter, adapter) && !state.refused &&
                !state.manual[0] && !state.removing[0] && !state.link[0] &&
                age < (state.block.timeout ? 30000 : 60000) && now >= state.retry_after;
    if (take && !state.block.timeout && age < 1000) {
        pthread_mutex_unlock(&lock);
        return false;
    }
    if (take) {
        *out = state.block;
        strcpy(out->id, state.disconnected + strlen(adapter->path) + 5);
        if (out->timeout) state.retry_after = now + 60000;
    }
    if (state.blocked) cancel_block();
    pthread_mutex_unlock(&lock);
    return take;
}

const char *rootd_reconnect_blocker(void) {
    pthread_mutex_lock(&lock);
    const char *reason = state.removing[0] ? "forget-in-progress" :
                         state.link[0] || state.handoff ? "iap2-handoff" :
                         state.manual[0] || state.phase == DIAL ? "phone-connecting" : NULL;
    pthread_mutex_unlock(&lock);
    return reason;
}

void rootd_reconnect_hotspot_changed(void) {
    pthread_mutex_lock(&lock);
    rootd_iap2_hotspot_changed();
    state.hotspot_changed = true;
    pthread_mutex_unlock(&lock);
}

void rootd_reconnect_start(DBusConnection *connection, const char *owner, bool client,
                           const AllplayAdapter *adapter) {
    pthread_mutex_lock(&lock);
    bus = connection;
    memset(&state, 0, sizeof state);
    state.adapter = *adapter;
    snprintf(state.adapter.owner, sizeof state.adapter.owner, "%s", owner);
    state.receiver = RX_STOPPED;
    state.client = client;
    pthread_mutex_unlock(&lock);
}

void rootd_reconnect_stop(void) {
    pthread_mutex_lock(&lock);
    bus = NULL;
    atomic_store(&enabled, false);
    memset(&state, 0, sizeof state);
    pthread_mutex_unlock(&lock);
}

static void wait_ms(long long delay) {
    state.phase = WAIT;
    state.serial = 0;
    state.target[0] = 0;
    state.due = now_ms() + delay;
}

static void manual_failed(void) {
    if (!state.manual[0]) return;
    strcpy(state.error, state.manual);
    state.error_until = now_ms() + 9000;
    state.manual[0] = 0;
}

static void failed(void) {
    manual_failed();
    static const int backoff[] = {4000, 8000, 16000, 30000};
    wait_ms(backoff[state.failures]);
    if (state.failures < 3) ++state.failures;
}

// A successful ConnectProfile normally returns *after* Profile1.NewConnection.
// Never wait for a synchronous reply on the thread serving that callback.
static void request(const char *path) {
    bool dial = path != NULL;
    DBusMessage *m = dbus_message_new_method_call(state.adapter.owner, dial ? path : "/",
            dial ? DEVICE : OBJECTS, dial ? "ConnectProfile" : "GetManagedObjects");
    if (!m) { failed(); return; }
    const char *uuid = PHONE_IAP_UUID;
    dbus_message_set_auto_start(m, FALSE);
    if ((!dial || dbus_message_append_args(m, DBUS_TYPE_STRING, &uuid, DBUS_TYPE_INVALID)) &&
        dbus_connection_send(bus, m, &state.serial)) {
        state.phase = dial ? DIAL : LIST;
        state.deadline = now_ms() + (dial ? 25000 : 4000);
        if (dial) {
            strcpy(state.target, path);
            strcpy(state.last_attempt, path);
            fputs(LOG "requesting paired phone iAP2 service\n", stderr);
        }
    } else failed();
    dbus_message_unref(m);
}

struct Properties {
    int paired, bonded, blocked, connected;
    bool iap;
};

static struct Properties properties(DBusMessageIter it) {
    struct Properties info = {-1, -1, -1, -1, false};
    for (; dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_DICT_ENTRY; dbus_message_iter_next(&it)) {
        DBusMessageIter pair, v;
        const char *name;
        dbus_message_iter_recurse(&it, &pair);
        dbus_message_iter_get_basic(&pair, &name);
        dbus_message_iter_next(&pair);
        dbus_message_iter_recurse(&pair, &v);
        int type = dbus_message_iter_get_arg_type(&v);
        if (type == DBUS_TYPE_BOOLEAN) {
            dbus_bool_t b;
            dbus_message_iter_get_basic(&v, &b);
            if (!strcmp(name, "Paired")) info.paired = b;
            else if (!strcmp(name, "Bonded")) info.bonded = b;
            else if (!strcmp(name, "Blocked")) info.blocked = b;
            else if (!strcmp(name, "Connected")) info.connected = b;
        } else if (!strcmp(name, "UUIDs") && type == DBUS_TYPE_ARRAY &&
                   dbus_message_iter_get_element_type(&v) == DBUS_TYPE_STRING) {
            DBusMessageIter uuids;
            dbus_message_iter_recurse(&v, &uuids);
            while (dbus_message_iter_get_arg_type(&uuids) == DBUS_TYPE_STRING) {
                const char *uuid;
                dbus_message_iter_get_basic(&uuids, &uuid);
                if (!strcasecmp(uuid, PHONE_IAP_UUID)) info.iap = true;
                dbus_message_iter_next(&uuids);
            }
        }
    }
    return info;
}

static void path_for(DevicePath path, const AllplayAdapter *adapter, const char *id) {
    snprintf(path, sizeof(DevicePath), "%s/dev_%s", adapter->path, id);
}

static void choose(DBusMessage *m) {
    PairedDevices phones;
    if (!devices_parse(m, &phones, &state.adapter)) { failed(); return; }
    DevicePath best = {0};
    int score = -1;
    for (size_t i = 0; i < phones.count; i++) {
        const PairedDevice *phone = &phones.items[i];
        if ((phone->flags & (DEVICE_BLOCKED | DEVICE_IAP)) != DEVICE_IAP) continue;
        DevicePath path;
        path_for(path, &state.adapter, phone->id);
        if (!strcmp(path, state.removing)) continue;
        if (state.manual[0] && strcmp(state.manual, path)) continue;
        // First prefer a live ACL and the last successful phone. After
        // an unanswered page walk all candidates in stable path order.
        int rank = state.last_attempt[0] ? (strcmp(path, state.last_attempt) > 0) :
            2 * !!(phone->flags & DEVICE_CONNECTED) + !strcmp(path, state.preferred);
        if (rank > score) {
            strcpy(best, path);
            score = rank;
        }
    }
    if (best[0]) request(best);
    else if (state.manual[0]) failed();
    else wait_ms(30000);
}

static bool idle(void) {
    return atomic_load(&enabled) && rootd_iap2_receiver_state() == RX_IDLE &&
           !rootd_iap2_busy() && !state.handoff;
}

static bool can_dial(void) {
    return bus && state.client && atomic_load(&enabled) && !state.handoff &&
           !state.link[0] && !state.removing[0] && rootd_iap2_receiver_state() == RX_IDLE;
}

void rootd_reconnect_status(PairedDevices *list, const AllplayAdapter *adapter) {
    pthread_mutex_lock(&lock);
    if (bus && !same_adapter(adapter)) {
        list->ready = false;
        pthread_mutex_unlock(&lock);
        return;
    }
    list->ready = can_dial() && !state.manual[0];
    int rx = rootd_iap2_receiver_state();
    for (size_t i = 0; i < list->count; ++i) {
        PairedDevice *row = &list->items[i];
        DevicePath path;
        path_for(path, adapter, row->id);
        if (!strcmp(state.removing, path)) row->flags |= DEVICE_REMOVING;
        else if (!strcmp(state.link, path))
            row->flags |= rx == RX_ACTIVE ? DEVICE_ACTIVE : DEVICE_CONNECTING;
        else if (!strcmp(state.manual, path) || !strcmp(state.target, path))
            row->flags |= DEVICE_CONNECTING;
        else if (!strcmp(state.error, path) && now_ms() < state.error_until)
            row->flags |= DEVICE_CONNECT_FAILED;
    }
    pthread_mutex_unlock(&lock);
}

bool rootd_reconnect_manual(const char *id, const AllplayAdapter *adapter) {
    if (!adapter || !device_id_valid(id)) return false;
    pthread_mutex_lock(&lock);
    bool ok = same_adapter(adapter) && can_dial() && !state.manual[0];
    if (ok) {
        cancel_block();
        path_for(state.manual, adapter, id);
        state.error[0] = 0;
        // An explicit selection overrides a scheduled automatic attempt.
        // Keep an existing page to that same phone, discard other replies.
        if (strcmp(state.target, state.manual)) wait_ms(0);
    }
    pthread_mutex_unlock(&lock);
    return ok;
}

bool rootd_reconnect_forget(const char *id, const AllplayAdapter *adapter) {
    if (!adapter || !device_id_valid(id)) return false;
    DevicePath path;
    path_for(path, adapter, id);
    pthread_mutex_lock(&lock);
    // When the active session cannot be attributed to a phone, fail closed.
    int rx = rootd_iap2_receiver_state();
    bool projecting = rx == RX_ACTIVE || rx == RX_CONNECTING ||
                      (rx == RX_STALE && state.receiver == RX_ACTIVE);
    // With advertising disabled, the main thread can still remove an idle bond.
    bool ok = (!bus || same_adapter(adapter)) && !state.removing[0] && (!projecting ||
              (state.link[0] && strcmp(state.link, path)));
    if (ok) {
        strcpy(state.removing, path);
        cancel_block();
        if (!strcmp(path, state.manual)) state.manual[0] = 0;
        if (!strcmp(path, state.target) || state.phase == LIST) wait_ms(2000);
    }
    pthread_mutex_unlock(&lock);
    return ok;
}

void rootd_reconnect_forgotten(void) {
    pthread_mutex_lock(&lock);
    state.removing[0] = 0;
    pthread_mutex_unlock(&lock);
}

static void retire_old_handoff(int rx) {
    // Let an RTSP negotiation finish. An established session owns its
    // Bluetooth link until the receiver reports that projection has ended.
    if (!state.hotspot_changed || rx == RX_CONNECTING ||
        (rx == RX_STALE && state.receiver >= RX_CONNECTING)) return;
    state.hotspot_changed = false;
    if (rx == RX_ACTIVE || !state.link[0]) return;
    if (rootd_iap2_keep_current_hotspot(state.link)) {
        // A fresh NewConnection raced the notification. The previous
        // projection's transition to idle must not close this new handoff.
        if (state.receiver == RX_ACTIVE) state.receiver = rx;
        return;
    }
    state.link[0] = state.last_attempt[0] = 0;
    state.handoff = 0;
    state.failures = 0;
    wait_ms(2000);
}

// A new inbound profile may arrive after projection ends but before the
// next tick. Finish the previous link before recording a replacement.
static void sync_receiver(int rx) {
    retire_old_handoff(rx);
    if (rx == RX_STALE || rx == state.receiver) return;
    if (rx == RX_ACTIVE && state.link[0]) {
        if (state.manual[0]) state.refused = false;
        state.manual[0] = 0;
        state.error[0] = 0;
        strcpy(state.preferred, state.link);
        state.handoff = 0;
        state.last_attempt[0] = 0;
        state.failures = 0;
    } else if (state.receiver == RX_ACTIVE && state.link[0]) {
        rootd_iap2_disconnect(NULL, state.link);
        state.link[0] = 0;
        state.handoff = 0;
    }
    state.receiver = rx;
    wait_ms(2000);
}

static bool accept_connection(const char *device, bool client) {
    if (!device_on_adapter(&state.adapter, device) || !strcmp(state.removing, device)) return false;
    if (state.manual[0] && strcmp(device, state.manual)) return false;
    if (!client) {
        // Both inbound profiles may belong to one handoff. Never attribute a
        // second phone to an existing AirPlay session.
        if (state.link[0]) return !strcmp(device, state.link);
        return rootd_iap2_receiver_state() != RX_ACTIVE;
    }
    return bus && (!state.refused || state.manual[0]) && state.phase == DIAL && now_ms() < state.deadline &&
           !strcmp(device, state.target) && idle();
}

bool rootd_reconnect_accept(const char *device, bool client) {
    pthread_mutex_lock(&lock);
    sync_receiver(rootd_iap2_receiver_state());
    bool ok = accept_connection(device, client);
    pthread_mutex_unlock(&lock);
    return ok;
}

void rootd_reconnect_link(const char *device) {
    pthread_mutex_lock(&lock);
    if (!device_on_adapter(&state.adapter, device)) {
        pthread_mutex_unlock(&lock);
        return;
    }
    if (state.manual[0] && strcmp(state.manual, device)) manual_failed();
    wait_ms(0);
    strcpy(state.link, device);
    cancel_block();
    state.handoff = now_ms() + HANDOFF_MS;
    pthread_mutex_unlock(&lock);
}

static void invalidate(const char *path) {
    if (!strcmp(path, state.manual)) manual_failed();
    if (!strcmp(path, state.preferred)) state.preferred[0] = 0;
    if (!strcmp(path, state.link)) {
        rootd_iap2_disconnect(NULL, path);
        state.link[0] = 0;
        state.handoff = 0;
    }
    if (!strcmp(path, state.target) || state.phase == LIST) wait_ms(3000);
}

static void handle_event(DBusMessage *m) {
    if (!bus) return;
    int type = dbus_message_get_type(m);
    if (!dbus_message_has_sender(m, state.adapter.owner) &&
        !(type == DBUS_MESSAGE_TYPE_ERROR && dbus_message_has_sender(m, DBUS_SERVICE_DBUS))) return;
    if (type == DBUS_MESSAGE_TYPE_METHOD_RETURN || type == DBUS_MESSAGE_TYPE_ERROR) {
        if (!state.serial || dbus_message_get_reply_serial(m) != state.serial) return;
        state.serial = 0;
        if (!idle()) { wait_ms(2000); return; }
        if (type == DBUS_MESSAGE_TYPE_ERROR) {
            if (dbus_message_is_error(m, "org.bluez.Error.NotAuthorized") ||
                dbus_message_is_error(m, "org.bluez.Error.AuthenticationRejected") ||
                dbus_message_is_error(m, DBUS_ERROR_ACCESS_DENIED)) {
                fputs(LOG "authorization refused, waiting for a new pairing or switch cycle\n", stderr);
                manual_failed();
                cancel_block();
                state.refused = true;
                wait_ms(0);
            } else failed();
        } else if (state.phase == LIST) choose(m);
        // If BlueZ returns early, still require the matching FD before timeout.
        return;
    }
    if (type != DBUS_MESSAGE_TYPE_SIGNAL) return;
    const char *path, *iface;
    DBusMessageIter args, data;
    if (!dbus_message_iter_init(m, &args)) return;
    if (dbus_message_is_signal(m, DEVICE, "Disconnected") &&
        dbus_message_has_signature(m, "ss")) {
        path = dbus_message_get_path(m);
        if (state.adapter.role != ADAPTER_FRONT || allplay_native_pairing(&state.adapter) ||
            !device_on_adapter(&state.adapter, path)) return;
        const char *reason;
        dbus_message_iter_get_basic(&args, &reason);
        cancel_block();
        bool timeout = !strcmp(reason, "org.bluez.Reason.Timeout");
        // The phone can close its ACL in response to a local goIdle. BlueZ
        // then says Remote. Neither Remote nor Local proves who initiated it.
        if (!timeout && strcmp(reason, "org.bluez.Reason.Local") &&
            strcmp(reason, "org.bluez.Reason.Remote")) return;
        struct timespec ts;
        if (!state.refused && !state.manual[0] && !state.removing[0] &&
            !clock_gettime(CLOCK_REALTIME, &ts)) {
            strcpy(state.disconnected, path);
            state.block = (FrontBlock){.timeout = timeout, .mono_ms = now_ms(),
                .wall_ms = (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000};
        }
    } else if (dbus_message_is_signal(m, OBJECTS, "InterfacesRemoved") &&
        dbus_message_has_signature(m, "oas")) {
        dbus_message_iter_get_basic(&args, &path);
        if (!device_on_adapter(&state.adapter, path)) return;
        dbus_message_iter_next(&args);
        dbus_message_iter_recurse(&args, &data);
        while (dbus_message_iter_get_arg_type(&data) == DBUS_TYPE_STRING) {
            dbus_message_iter_get_basic(&data, &iface);
            if (!strcmp(iface, DEVICE)) {
                if (!strcmp(path, state.disconnected)) cancel_block();
                invalidate(path);
            }
            dbus_message_iter_next(&data);
        }
    } else if (dbus_message_is_signal(m, DBUS_INTERFACE_PROPERTIES, "PropertiesChanged") &&
               dbus_message_has_signature(m, "sa{sv}as")) {
        path = dbus_message_get_path(m);
        if (!device_on_adapter(&state.adapter, path)) return;
        dbus_message_iter_get_basic(&args, &iface);
        if (strcmp(iface, DEVICE)) return;
        dbus_message_iter_next(&args);
        dbus_message_iter_recurse(&args, &data);
        struct Properties p = properties(data);
        if (!strcmp(path, state.disconnected)) {
            if (p.paired != -1 || p.bonded != -1 || p.connected == 1 || p.blocked == 0) {
                cancel_block();
            } else if (p.blocked == 1 && now_ms() - state.block.mono_ms <= 2000) {
                state.blocked = true;
                fputs(state.block.timeout ? LOG "front phone blocked after link timeout\n" :
                                           LOG "front phone blocked, checking native origin\n", stderr);
            }
        }
        if (p.blocked == 1 || p.paired == 0 || p.bonded == 0) {
            invalidate(path);
            return;
        }
        if (p.paired == 1) state.refused = false;
        if (state.phase == WAIT && idle() &&
            (p.paired == 1 || p.connected == 1 || p.iap || p.bonded == 1 || p.blocked == 0)) {
            state.failures = 0;
            state.last_attempt[0] = 0;
            wait_ms(2000);
        }
    }
}

static void tick(void) {
    if (!bus) return;
    const int rx = rootd_iap2_receiver_state();
    long long t = now_ms();
    const bool on = atomic_load(&enabled);
    if (on != state.was_enabled) {
        state.was_enabled = on;
        state.failures = 0;
        state.last_attempt[0] = 0;
        wait_ms(2000);
    }
    if (state.removing[0] && !strcmp(state.removing, state.link)) invalidate(state.removing);
    sync_receiver(rx);
    if (state.handoff && t >= state.handoff && rx != RX_ACTIVE) {
        rootd_iap2_disconnect(NULL, state.link);
        state.link[0] = 0;
        state.handoff = 0;
        failed();
    }
    if (!on || rx != RX_IDLE) {
        if (!state.link[0]) manual_failed();
        if (state.phase != WAIT) wait_ms(2000);
        return;
    }
    if (state.handoff) {
        if (!rootd_iap2_busy() && state.handoff - t < HANDOFF_MS - 10000) {
            // Keep a short grace period for an incoming RTSP connection
            // after the phone releases Bluetooth during Wi-Fi handoff.
            state.link[0] = 0;
            state.handoff = 0;
            failed();
        }
        return;
    }
    if (!state.client || (state.refused && !state.manual[0])) return;
    if (state.phase != WAIT) {
        if (t >= state.deadline) failed();
    } else if ((state.manual[0] || (state.due && t >= state.due)) && idle()) request(NULL);
}

void rootd_reconnect_event(DBusMessage *m) {
    pthread_mutex_lock(&lock);
    handle_event(m);
    pthread_mutex_unlock(&lock);
}

void rootd_reconnect_tick(void) {
    pthread_mutex_lock(&lock);
    tick();
    pthread_mutex_unlock(&lock);
}
