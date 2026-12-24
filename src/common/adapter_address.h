#pragma once
#include <stdbool.h>
#include <stdint.h>
#include <sys/types.h>

#define ADAPTER_ADDRESS_PATH "/run/allplay-rootd.adapter"

typedef enum { ADAPTER_UNKNOWN, ADAPTER_FRONT, ADAPTER_REAR } AdapterRole;

// Immutable for a BlueZ registration. An HCI index alone can be reused.
typedef struct {
    uint16_t index;
    char path[sizeof "/org/bluez/hci65534"];
    char address[18];
    AdapterRole role;
    char owner[256];
    bool native_bcm;
    bool direct_qca; // bluez-qca on a local UART, distinct from bluez-tcu.
} AllplayAdapter;

static inline bool allplay_native_pairing(const AllplayAdapter *a) {
    return a && a->role == ADAPTER_FRONT && (a->native_bcm || a->direct_qca);
}

#ifdef __cplusplus
extern "C" {
#endif

bool allplay_normalize_address(const char *value, char out[18]);
bool allplay_same_adapter(const AllplayAdapter *a, const AllplayAdapter *b);
// Single rootd writer. A NULL address withdraws the current snapshot.
bool allplay_publish_address(const char *path, const char *address, gid_t group);
bool allplay_read_address(const char *path, char out[18]);

#ifdef __cplusplus
}
#endif
