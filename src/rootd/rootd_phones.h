#pragma once
#include "rootd_control.h"
#include <dbus/dbus.h>

#ifdef __cplusplus
extern "C" {
#endif
// Main thread, using its own bus connection. No blocking calls on the
// Profile1 dispatcher, which must continue to accept callbacks from BlueZ.
void rootd_phones_sync(DBusConnection *bus, const char *path, gid_t group,
                       const DeviceCommand *command, const AllplayAdapter *adapter);
void rootd_phones_close(const char *path);
// Valid until the next sync or close on the main thread.
const PairedDevices *rootd_phones_previous(void);
#ifdef __cplusplus
}
#endif
