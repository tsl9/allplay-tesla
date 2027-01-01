#pragma once
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum {
    FRONT_STORE_ERROR = -1,
    FRONT_STORE_ABSENT,
    FRONT_STORE_SYNERGY,
    FRONT_STORE_LGIT,
    FRONT_STORE_PARKED,
} FrontStore;

// Only the XML root is identified. A backup, conflicting files or an
// unrecognized root is an error. PARKED survives a daemon restart.
FrontStore rootd_front_store_inspect(const char *directory);

// Use a trusted directory with the native writers stopped. Both operations
// are idempotent. On failure, inspect again before restarting a writer.
bool rootd_front_store_park(const char *directory);
bool rootd_front_store_restore(const char *directory);

// Protect the inactive Synergy file across an externally triggered TCU
// reset. A pre-existing park is not ours and still blocks a new repair.
typedef struct {
    bool held;
    long long present_since;
} FrontStoreWatch;
bool rootd_front_store_watch(FrontStoreWatch *watch, const char *directory,
                             bool present, long long now);
bool rootd_front_store_release(FrontStoreWatch *watch, const char *directory);

#ifdef __cplusplus
}
#endif
