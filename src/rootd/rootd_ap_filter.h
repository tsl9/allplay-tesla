#pragma once

#include <stdbool.h>

// Main thread, under the rootd singleton lock. Start before enabling the AP.
bool rootd_ap_filter_start(void);
bool rootd_ap_filter_stop(void);

// Requires a verified ownership record and the previous AP interface gone.
bool rootd_ap_filter_recover(void);
