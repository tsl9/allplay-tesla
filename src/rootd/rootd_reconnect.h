#pragma once
#include <stdbool.h>
#include <dbus/dbus.h>
#include "rootd_devices.h"

#define PHONE_IAP_UUID "00000000-deca-fade-deca-deafdecacafe"
#define PHONE_PROFILE "/org/allplay/profile/phone"

#ifdef __cplusplus
extern "C" {
#endif

// Main thread: true only while the actual radio, AP and receiver identity are ready.
void rootd_reconnect_ready(bool ready);
// A live dial or Wi-Fi handoff can outlast BlueZ's Connected flag.
const char *rootd_reconnect_blocker(void);
// A disconnect followed by a block is evidence, not permission to reconnect.
// Main thread must classify the native action and recheck the live bond.
typedef struct {
    char id[DEVICE_ID_SIZE];
    long long wall_ms, mono_ms;
    bool timeout;
} FrontBlock;
bool rootd_reconnect_take_block(const AllplayAdapter *adapter, FrontBlock *out);
void rootd_reconnect_cancel_block(void);
// Main thread. Call after disabling reconnect and clearing the old iAP2
// configuration, before publishing settings for the replacement hotspot.
void rootd_reconnect_hotspot_changed(void);
// Main thread. Commands use a validated BlueZ device id, never a row index.
void rootd_reconnect_status(PairedDevices *list, const AllplayAdapter *adapter);
bool rootd_reconnect_manual(const char *id, const AllplayAdapter *adapter);
bool rootd_reconnect_forget(const char *id, const AllplayAdapter *adapter);
void rootd_reconnect_forgotten(void);
// BlueZ dispatcher lifecycle and callbacks.
void rootd_reconnect_start(DBusConnection *bus, const char *owner, bool client,
                           const AllplayAdapter *adapter);
void rootd_reconnect_stop(void);
void rootd_reconnect_event(DBusMessage *message);
void rootd_reconnect_tick(void);
bool rootd_reconnect_accept(const char *device, bool client);
void rootd_reconnect_link(const char *device);

#ifdef __cplusplus
}
#endif
