#include "rootd_ap_filter.h"
#include "rootd_net.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

// Index order is the installation order. The mock simulates -S output.
static const char *const rules[] = {
    "-N ALLPLAY_AP_IN",
    "-A ALLPLAY_AP_IN -p udp --sport 68 --dport 67 -j ACCEPT",
    "-A ALLPLAY_AP_IN -j DROP",
    "-N ALLPLAY_AP_OUT",
    "-A ALLPLAY_AP_OUT -p udp --sport 67 --dport 68 -j ACCEPT",
    "-A ALLPLAY_AP_OUT -j DROP",
    "-A INPUT -i allplayap0 -j ALLPLAY_AP_IN",
    "-A OUTPUT -o allplayap0 -j ALLPLAY_AP_OUT",
};
static unsigned live, writes, fail_at;
static unsigned inserts;
#define TERMINAL_REJECTS "-A INPUT -p udp -j REJECT --reject-with icmp-port-unreachable\n" \
                         "-A INPUT -p tcp -j REJECT --reject-with tcp-reset\n" \
                         "-A INPUT -j REJECT --reject-with icmp-proto-unreachable\n"
static const char *policy = "DROP", *extra = "";
static bool unreadable;

int firewall_exec(const char *const args[], char *output, size_t cap) {
    if (!strcmp(args[0], "-S")) {
        assert(!args[1] && output);
        if (unreadable) return -1;
        size_t n = snprintf(output, cap, "-P FORWARD %s\n-A INPUT -i wlan0 -j OTHER\n%s",
                            policy, extra);
        for (unsigned i = 0; i < 8; ++i) {
            if (live & (1u << i)) n += snprintf(output + n, cap - n, "%s\n", rules[i]);
            assert(n < cap);
        }
        return 0;
    }
    assert(!output && !cap);
    if (strcmp(args[0], "-C") && ++writes == fail_at) return 1;
    const char *insert[] = {"-A", "INPUT", "-i", "allplayap0", "-j", "ALLPLAY_AP_IN", NULL};
    if (!strcmp(args[0], "-I")) {
        assert(!strcmp(args[1], "INPUT") && !strcmp(args[2], "4"));
        for (unsigned j = 2; insert[j]; ++j) assert(!strcmp(args[j + 1], insert[j]));
        assert(!args[7]);
        ++inserts;
        args = insert;
    }
    char line[128];
    size_t n = 0;
    for (unsigned i = 0; args[i]; ++i) {
        n += snprintf(line + n, sizeof line - n, "%s%s", i ? " " : "", args[i]);
        assert(n < sizeof line);
    }
    char op = line[1];
    if (op == 'D' || op == 'C') line[1] = 'A';
    if (op == 'F' || op == 'X') line[1] = 'N';
    unsigned i = 0;
    while (i < 8 && strcmp(rules[i], line)) ++i;
    assert(i < 8); // No other chain, interface, port or operation.
    unsigned bit = 1u << i;
    if (op == 'C') return !(live & bit);
    if (op == 'D') {
        assert(i >= 6 && (live & bit));
        live &= ~bit;
    } else if (op == 'F' || op == 'X') {
        assert((live & bit) && !(live & (1u << (i ? 7 : 6))));
        if (op == 'F') live &= ~(6u << i);
        else { assert(!(live & (6u << i))); live &= ~bit; }
    } else {
        assert(!(live & bit));
        if (i >= 6) assert((live & 63u) == 63u);
        live |= bit;
    }
    return 0;
}

int main(void) {
    policy = "ACCEPT";
    assert(!rootd_ap_filter_start() && !writes);
    policy = "DROP";
    unreadable = true;
    assert(!rootd_ap_filter_start() && !writes);
    unreadable = false;
    extra = "-A INPUT -i allplayap0 -j OTHER\n";
    assert(!rootd_ap_filter_start() && !writes);
    extra = "";
    live = 1;
    assert(!rootd_ap_filter_start() && rootd_ap_filter_stop() && !writes && live == 1);
    live = 0;
    for (fail_at = 1; fail_at <= 8; ++fail_at) {
        writes = 0;
        assert(!rootd_ap_filter_start() && !live);
    }
    writes = fail_at = 0;
    assert(rootd_ap_filter_start() && live == 255 && writes == 8);
    assert(rootd_ap_filter_start() && writes == 8);
    fail_at = writes + 1; // Failed unlink must keep the attached chain intact.
    assert(!rootd_ap_filter_stop() && live == 184);
    assert(rootd_ap_filter_stop() && !live && rootd_ap_filter_stop());
    live = 255;
    extra = "-A OTHER -j ALLPLAY_AP_OUT\n";
    assert(!rootd_ap_filter_recover() && live == 255);
    live = 253; // Same chain names but missing the expected DHCP rule.
    extra = "";
    assert(!rootd_ap_filter_recover() && live == 253);
    live = 255;
    extra = "-A ALLPLAY_AP_IN -i allplayap0 -p tcp -j ACCEPT\n";
    assert(rootd_ap_filter_recover() && !live);
    extra = "";
    assert(rootd_ap_filter_recover() && !live);
    assert(!inserts);
    extra = "-A INPUT -m conntrack --ctstate INVALID -j DROP\n"
            "-A INPUT -p icmp -m icmp --icmp-type 8 -m conntrack --ctstate NEW -j ACCEPT\n"
            TERMINAL_REJECTS;
    assert(rootd_ap_filter_start() && inserts == 1 && live == 255);
    assert(rootd_ap_filter_stop() && !live);
    fail_at = writes + 8; // Roll back the positioned jump if OUTPUT fails.
    assert(!rootd_ap_filter_start() && inserts == 2 && !live);
    fail_at = 0;
    extra = TERMINAL_REJECTS "-A INPUT -i wlan0 -j OTHER\n";
    assert(rootd_ap_filter_start() && inserts == 2);
    assert(rootd_ap_filter_stop() && !live);
    return 0;
}
