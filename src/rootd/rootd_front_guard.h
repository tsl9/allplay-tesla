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

// The native service may be replaced during initialization. Never combine
// healthy observations from two different owners or across a long pause.
typedef struct {
    char owner[256];
    long long since, last;
} FrontStability;

typedef struct {
    FrontStability stable;
    long long started, next_check;
    bool active, client_started;
} FrontHandover;

enum { FRONT_HANDOVER_LIMIT_MS = 105000 };
typedef enum {
    HANDOVER_WAIT, HANDOVER_START_CLIENT, HANDOVER_READY, HANDOVER_TIMEOUT
} FrontHandoverStep;

bool rootd_front_oem_ready(FrontStability *s, long long now, const char *healthy_owner);
FrontHandoverStep rootd_front_handover_step(FrontHandover *h, long long now, bool marker,
                                            const char *healthy_owner);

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
const char *rootd_front_tcu_blocker(void);

bool rootd_front_parked(void);
// NULL on success. Log only the failed check, never raw signal values.
const char *rootd_front_park_blocker(void);
bool rootd_front_stationary(const char *gear, const char *speed);
bool rootd_front_watch_rear(const FrontGuard *guard, AdapterRole requested, AdapterRole active);
bool rootd_front_probe_due(const FrontGuard *guard, const AllplayAdapter *a, long long now);
bool rootd_front_same_patch(const FrontPatch *a, const FrontPatch *b);
FrontAction rootd_front_sample(FrontGuard *guard, const AllplayAdapter *a, long long now,
                               FrontFirmware fw, const FrontPatch *patch);
AdapterRole rootd_front_target(const FrontGuard *guard, AdapterRole requested);
// Commit only after rechecking the front hardware and all idle conditions.
bool rootd_front_begin(FrontGuard *guard, FrontAction action, long long now);
void rootd_front_forget(FrontGuard *guard);
