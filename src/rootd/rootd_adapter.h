#pragma once
#include "adapter_address.h"
#include <dbus/dbus.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    char front[9], rear[9];
    char front_address[18], rear_address[18];
    bool front_bcm, front_direct_qca;
} AdapterHints;

bool rootd_adapter_stack_is(const char *expected);

typedef enum { RADIO_UNKNOWN = -1, RADIO_UNUSABLE, RADIO_CLASSIC, RADIO_VIRTUAL } RadioKind;
typedef RadioKind (*AdapterProbe)(const AllplayAdapter *adapter);

// ADAPTER_UNKNOWN prefers the front unless it just failed setup. A required
// seat must also match the native stack address. The optional try_front flag
// allows the caller to consider a guarded handover before using a fallback.
// Return 1 for a selection, 0 for no eligible BR/EDR controller and -1 if
// the inventory or a probe could not be verified.
int rootd_adapter_choose(DBusMessage *objects, const AdapterHints *hints,
                         AdapterProbe probe, AdapterRole required, const char *avoid_address,
                         AllplayAdapter *out, bool *try_front);
int rootd_adapter_find(DBusConnection *bus, AdapterRole required, const char *avoid_address,
                       AllplayAdapter *out, bool *try_front);
// 1 = same controller, 0 = absent/replaced, -1 = temporarily unavailable.
int rootd_adapter_live(DBusConnection *bus, const AllplayAdapter *adapter);
typedef struct {
    char hardware[64], software[64];
    bool available;
} AdapterVersions;
// Only the two version labels are exported. Independent of BlueZ selection.
AdapterVersions rootd_adapter_versions(DBusConnection *bus, AdapterRole role);
typedef enum { FRONT_FW_UNKNOWN, FRONT_FW_MISMATCH, FRONT_FW_WARM } FrontFirmware;
// Return the native LMP subversion only for a live, powered front adapter.
// This value is not the controller's RAM patch ID. Failure clears *lmp.
bool rootd_adapter_front_info(DBusConnection *bus, const AllplayAdapter *adapter, uint16_t *lmp);
// Before BlueZ has an Adapter1, only the native stack can confirm health.
// Returns a diagnostic on failure and clears the unique owner.
const char *rootd_adapter_front_health(DBusConnection *bus, char owner[256]);
bool rootd_adapter_front_marker(const AllplayAdapter *adapter);
// NULL only for an idle, verified controller. Check the native stack on
// front and the live BlueZ inventory on either seat before a TCU repair.
const char *rootd_adapter_repair_blocker(DBusConnection *bus, const AllplayAdapter *adapter);
// Caller confirms bluez-tcu and a warm patch. This operation requires one
// idle, trusted, bonded iAP phone on both stacks. NULL means accepted.
const char *rootd_adapter_front_phone_mode(DBusConnection *bus, const AllplayAdapter *adapter,
                                          const char *id, bool enable, char granted[256]);
typedef enum { ADAPTER_UUID_FAILED, ADAPTER_UUID_OK, ADAPTER_UUID_BUSY } AdapterUuidResult;
// Replace the advertised UUID or ensure it is absent. BUSY leaves the
// controller usable and the caller can retry without re-registering profiles.
AdapterUuidResult rootd_adapter_set_uuid(const AllplayAdapter *adapter, const char *uuid, bool enabled);
bool rootd_adapter_services(DBusConnection *bus, const AllplayAdapter *adapter);

#ifdef __cplusplus
}
#endif
