#pragma once
#include <stddef.h>

// Fixed binaries, no shell. Return the exit status, or -1 for an execution
// error or truncated output. NULL output discards diagnostics.
int firewall_exec(const char *const args[], char *output, size_t cap);
int route_exec(const char *const args[], char *output, size_t cap);
int wifi_exec(const char *const args[], char *output, size_t cap);
