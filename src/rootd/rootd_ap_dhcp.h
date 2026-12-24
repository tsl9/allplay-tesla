#pragma once

#include <stdbool.h>

// Single owner in rootd. Start only after the dedicated AP has its /29.
bool rootd_ap_dhcp_start(const char *ifname, unsigned ifindex, const char *ip);
bool rootd_ap_dhcp_running(void);
// Hold the first offer until the AP and its forwarding policy are known.
// Sharing changes take effect on subsequent offers and renewals.
void rootd_ap_dhcp_policy(bool ready, bool sharing);
void rootd_ap_dhcp_stop(void);

#ifdef ROOTD_AP_DHCP_TEST
#include <stddef.h>
#include <stdint.h>

// In-memory packet fixture. All addresses except wire bytes are host order.
void rootd_ap_dhcp_test_reset(void);
size_t rootd_ap_dhcp_test_packet(const uint8_t *packet, size_t len, uint32_t source,
                                 uint64_t now, uint8_t reply[576]);
#endif
