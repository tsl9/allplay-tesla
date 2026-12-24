#pragma once
#include <stdbool.h>
#include <stdint.h>
#include "rootd_mfi.h"

// Keep the iAP2 handoff and the receiver's /info endpoint in sync.
#define ALLPLAY_RECEIVER_NAME "AllPlay"
enum { ALLPLAY_AIRPLAY_PORT = 7000 };

#ifdef __cplusplus
extern "C" {
#endif

// Configuration may be updated concurrently by the rootd main thread.
// All strings are copied. Active connections keep their original snapshot.
typedef struct {
    const char *bt_mac, *ip, *ssid, *passphrase, *device_id, *public_key_hex;
    uint16_t port;
    const RootdMfiIdentity *identity; // daemon-owned, survives all workers
    uint8_t channel; // active AP primary channel, 0 when managed by the TCU
} RootdIap2Config;

bool rootd_iap2_configure(const RootdIap2Config *config);
// Refuse new connections until fresh settings are available.
void rootd_iap2_clear_config(void);
// Main thread, between clearing the old configuration and publishing a new one.
void rootd_iap2_hotspot_changed(void);
// Dispatcher only. Drop obsolete workers and report whether a fresh one remains.
bool rootd_iap2_keep_current_hotspot(const char *device);
// Receiver heartbeat from the separate carplay-allplay process.
enum { RX_STALE = -2, RX_STOPPED, RX_IDLE, RX_CONNECTING, RX_ACTIVE };
void rootd_iap2_receiver(int state);
int rootd_iap2_receiver_state(void);
bool rootd_iap2_busy(void); // dispatcher only
// The profile dispatcher serializes connect, disconnect and reap.
// Takes ownership of fd on both success and failure.
bool rootd_iap2_connect(const char *profile, const char *device, int fd);
// NULL matches every profile or device. Disconnect keeps the configuration.
void rootd_iap2_disconnect(const char *profile, const char *device);
void rootd_iap2_reap(void);
// After the dispatcher exits, join workers and discard the configuration.
void rootd_iap2_stop(void);

#ifdef __cplusplus
}
#endif
