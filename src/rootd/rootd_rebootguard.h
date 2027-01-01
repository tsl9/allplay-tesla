#pragma once

#include <stdbool.h>

// Apply the OTA-blocking interception for Odin's cloud Rboot task. Enabling
// bind-mounts the replacement task and imports its XPin exception; changing
// the installed task restarts odin-engine so it reloads the task graph.
// Disabling unmounts the replacement and restarts odin-engine.
// Main thread only, under rootd's single-instance lock.
bool rootd_rebootguard_set(bool enabled);
