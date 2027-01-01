#pragma once
#include <stddef.h>

// Fixed binaries, no shell. Return the exit status, or -1 for an execution
// error or truncated output. NULL output discards diagnostics.
int firewall_exec(const char *const args[], char *output, size_t cap);
int route_exec(const char *const args[], char *output, size_t cap);
int wifi_exec(const char *const args[], char *output, size_t cap);
// Read the BCM4359 AP's current and target channels. No caller-supplied device.
int wifi_bcm_channel(char *output, size_t cap);
// Run a bounded request against the TCU's hostapd controller.
int tcu_hostapd_exec(const char *const args[], char *output, size_t cap);
