#pragma once

#include <stdbool.h>
#include <dbus/dbus.h>

#ifdef __cplusplus
extern "C" {
#endif

// The caller creates and verifies the dedicated AP netdev before every operation.
bool rootd_ap_supplicant_start(DBusConnection *bus, const char *ssid, const char *password,
                               unsigned frequency);
// 1: our network completed, 0: starting or gone, -1: ownership/status uncertain.
int rootd_ap_supplicant_ready(DBusConnection *bus);
bool rootd_ap_supplicant_stop(DBusConnection *bus);
void rootd_ap_supplicant_forget(void);

#ifdef __cplusplus
}
#endif
