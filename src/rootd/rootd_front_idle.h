#pragma once
#include "rootd_reconnect.h"

// Main thread only. NULL permits one native incoming-mode request. A
// disconnect reason on its own cannot identify the initiating client.
const char *rootd_front_block_reason(const FrontBlock *block, long long monotonic_ms);
const char *rootd_front_block_logs(const FrontBlock *block, int logdir, uid_t writer);
