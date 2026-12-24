#pragma once

#include "rootd_front_guard.h"

#ifdef __cplusplus
extern "C" {
#endif

const char *rootd_patch_label(FrontFirmware status);

// Publish a live, address-free snapshot for the independent USB worker.
// The caller owns the radio_publish lock. No HCI requests are made here.
bool rootd_bluetooth_log(int *held, const char *path, DBusConnection *bus,
                         const AllplayAdapter *a, bool advertising, const FrontGuard *guard);

#ifdef __cplusplus
}
#endif
