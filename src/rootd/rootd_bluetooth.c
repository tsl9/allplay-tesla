// Keep BlueZ responsive while the main thread waits for hotspot changes.
// Only this dispatcher touches the profile connection or session list.
#include "rootd_bluetooth.h"
#include "rootd_profile.h"
#include "rootd_iap2.h"

#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>

static atomic_bool active;
static bool joinable;
static pthread_t dispatcher;
static AllplayAdapter registered; // read and written only by the main thread

static void *dispatch(void *unused) {
    (void)unused;
    while (atomic_load(&active) && rootd_profile_pump(100))
        rootd_iap2_reap();
    if (atomic_exchange(&active, false))
        fputs("allplay-rootd: BlueZ registration lost\n", stderr);
    rootd_profile_stop();
    return NULL;
}

static void join_dispatcher(void) {
    if (joinable) {
        pthread_join(dispatcher, NULL);
        joinable = false;
    }
}

bool rootd_bluetooth_running(void) {
    return atomic_load(&active);
}

bool rootd_bluetooth_start(const AllplayAdapter *adapter) {
    if (rootd_bluetooth_running()) return allplay_same_adapter(&registered, adapter);
    join_dispatcher();
    if (!rootd_profile_start(adapter)) return false;
    atomic_store(&active, true);
    if (pthread_create(&dispatcher, NULL, dispatch, NULL)) {
        atomic_store(&active, false);
        rootd_profile_stop();
        return false;
    }
    joinable = true;
    registered = *adapter;
    if (allplay_native_pairing(adapter))
        fputs("allplay-rootd: Bluetooth profiles ready, leaving pairing to the native front stack\n", stderr);
    else
        fputs("allplay-rootd: Bluetooth profiles and agent ready (in-process)\n", stderr);
    return true;
}

void rootd_bluetooth_stop(void) {
    atomic_store(&active, false);
    join_dispatcher();
    rootd_iap2_stop();
}
