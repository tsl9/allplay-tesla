#pragma once

#include "rootd_front_patch.h"
#include "rootd_devices.h"

typedef enum { FRONT_WAIT, FRONT_REPAIR, FRONT_FALLBACK } FrontAction;

// Owned by the main thread. The repair budget belongs to the physical
// front seat and survives BlueZ re-registration and HCI index changes.
typedef struct {
    AllplayAdapter observed;
    FrontPatch patch;
    FrontFirmware last;
    long long last_sample, next_probe, warm_since, retry_after;
    unsigned attempts;
    bool fallback;
} FrontGuard;

// A missing direct UART has no adapter to sample. Keep its power-on budget
// separate from the TCU firmware guard and from BlueZ's controller lifetime.
typedef struct {
    long long next_check;
    unsigned attempts;
    bool confirming;
} FrontPowerGuard;

// Survives the expected HCI renumbering during one TCU repair, never a daemon restart.
typedef struct {
    char adapter[18], id[DEVICE_ID_SIZE];
    long long expires;
} FrontPhoneRetry;

void rootd_front_phone_arm(FrontPhoneRetry *retry, const AllplayAdapter *a,
                           const PairedDevices *list, bool explicit_enable, long long now);
bool rootd_front_phone_take(FrontPhoneRetry *retry, const AllplayAdapter *a, long long now,
                            char id[DEVICE_ID_SIZE]);

bool rootd_front_power_due(const FrontPowerGuard *guard, long long now);
bool rootd_front_power_begin(FrontPowerGuard *guard, long long now, bool safe);
bool rootd_front_uart_power_off(void);

bool rootd_front_parked(void);
bool rootd_front_stationary(const char *gear, const char *speed);
bool rootd_front_probe_due(const FrontGuard *guard, const AllplayAdapter *a, long long now);
bool rootd_front_same_patch(const FrontPatch *a, const FrontPatch *b);
FrontAction rootd_front_sample(FrontGuard *guard, const AllplayAdapter *a, long long now,
                               FrontFirmware fw, const FrontPatch *patch);
AdapterRole rootd_front_target(const FrontGuard *guard, AdapterRole requested);
// Commit only after rechecking the front hardware and all idle conditions.
bool rootd_front_begin(FrontGuard *guard, FrontAction action, long long now);
void rootd_front_forget(FrontGuard *guard);
