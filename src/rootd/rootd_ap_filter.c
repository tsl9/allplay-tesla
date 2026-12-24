// Private filter chains for the temporary onboard AP. The existing media
// policy inserts its rules immediately before each chain's terminal DROP.
#define _GNU_SOURCE
#include "rootd_ap_config.h"
#include "rootd_ap_filter.h"
#include "rootd_net.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char *const chain[] = {"ALLPLAY_AP_IN", "ALLPLAY_AP_OUT"};
static const char *const base[] = {"INPUT", "OUTPUT"};
static const char *const dir[] = {"-i", "-o"};

typedef struct {
    unsigned chains, jumps, nonempty;
    unsigned input_before_reject;
    bool forward_drop;
} Filter;

static Filter owned;
static bool ready;

// Check the table before claiming names or removing private chains. Refuse
// duplicate hooks and references to our chains from any other interface.
static bool parse(Filter *f, char *rules) {
    *f = (Filter){0};
    // Some builds end INPUT with explicit per-protocol default rejects.
    // Only insert before this exact terminal block, preserving every
    // interface-specific restriction and the INVALID drop ahead of it.
    static const char *const rejects[] = {
        "-A INPUT -p udp -j REJECT --reject-with icmp-port-unreachable",
        "-A INPUT -p tcp -j REJECT --reject-with tcp-reset",
        "-A INPUT -j REJECT --reject-with icmp-proto-unreachable",
    };
    unsigned inputs = 0, tail = 0;
    char *save;
    char jump[2][80], prefix[2][32];
    for (unsigned i = 0; i < 2; ++i) {
        snprintf(jump[i], sizeof jump[i], "-A %s %s " ROOTD_AP_NAME " -j %s", base[i], dir[i], chain[i]);
        snprintf(prefix[i], sizeof prefix[i], "-A %s ", chain[i]);
    }
    for (char *line = strtok_r(rules, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        if (!strcmp(line, "-P FORWARD DROP")) f->forward_drop = true;
        if (!strncmp(line, "-A INPUT ", 9)) {
            ++inputs;
            if (!strcmp(line, rejects[0])) tail = 1;
            else if (tail && tail < 3 && !strcmp(line, rejects[tail])) ++tail;
            else tail = 0;
        }
        for (unsigned i = 0; i < 2; ++i) {
            unsigned bit = 1u << i;
            if (!strncmp(line, "-N ", 3) && !strcmp(line + 3, chain[i])) f->chains |= bit;
            if (!strncmp(line, prefix[i], strlen(prefix[i]))) f->nonempty |= bit;
            if (!strcmp(line, jump[i])) {
                if (f->jumps & bit) return false;
                f->jumps |= bit;
                continue;
            }
            const char *target = strstr(line, " -j ");
            if (!target) target = strstr(line, " -g ");
            if (target && !strcmp(target + 4, chain[i])) return false;
            if (!strncmp(line, jump[i], strlen(jump[i]) - strlen(chain[i]))) return false;
        }
    }
    if (tail == 3) f->input_before_reject = inputs - 2;
    return !((f->jumps | f->nonempty) & ~f->chains);
}

static bool inspect(Filter *f) {
    const size_t cap = 512 * 1024;
    char *rules = malloc(cap);
    if (!rules) return false;
    bool ok = !firewall_exec((const char *[]){"-S", NULL}, rules, cap) && parse(f, rules);
    free(rules);
    return ok;
}

#define RUN(...) (firewall_exec((const char *[]){__VA_ARGS__, NULL}, NULL, 0) == 0)

static bool dhcp(unsigned i, const char *op) {
    return RUN(op, chain[i], "-p", "udp", "--sport", i ? "67" : "68",
               "--dport", i ? "68" : "67", "-j", "ACCEPT");
}

static bool release(Filter live) {
    ready = false;
    owned.chains &= live.chains;
    owned.jumps &= live.jumps;
    for (int i = 1; i >= 0; --i) {
        unsigned bit = 1u << i;
        if (!(owned.chains & bit)) continue;
        if (live.jumps & bit) {
            if (!(owned.jumps & bit) ||
                !RUN("-D", base[i], dir[i], ROOTD_AP_NAME, "-j", chain[i])) continue;
            owned.jumps &= ~bit;
        }
        if (RUN("-F", chain[i]) && RUN("-X", chain[i])) owned.chains &= ~bit;
    }
    return !owned.chains;
}

bool rootd_ap_filter_stop(void) {
    Filter live;
    return !owned.chains || (inspect(&live) && release(live));
}

bool rootd_ap_filter_recover(void) {
    Filter live;
    if (!inspect(&live)) return false;
    // A crash can leave an empty chain between creation and the first
    // append (or between flush and deletion). Otherwise insist on our rule.
    for (unsigned i = 0; i < 2; ++i)
        if ((live.nonempty & (1u << i)) && !dhcp(i, "-C")) return false;
    owned = live;
    return release(live);
}

bool rootd_ap_filter_start(void) {
    Filter live;
    if (!inspect(&live) || !live.forward_drop) return false;
    if (ready) return live.chains == owned.chains && live.jumps == owned.jumps;
    if (live.chains || owned.chains) return false;

    // No FORWARD or NAT changes here. Only the optional SIM sharing policy
    // can enable forwarding. Keep the AP behind existing specific restrictions.
    for (unsigned i = 0; i < 2; ++i) {
        if (!RUN("-N", chain[i])) goto rollback;
        owned.chains |= 1u << i;
        if (!dhcp(i, "-A") || !RUN("-A", chain[i], "-j", "DROP")) goto rollback;
    }
    for (unsigned i = 0; i < 2; ++i) {
        if (!i && live.input_before_reject) {
            char pos[16];
            snprintf(pos, sizeof pos, "%u", live.input_before_reject);
            if (!RUN("-I", base[i], pos, dir[i], ROOTD_AP_NAME, "-j", chain[i])) goto rollback;
        } else if (!RUN("-A", base[i], dir[i], ROOTD_AP_NAME, "-j", chain[i])) goto rollback;
        owned.jumps |= 1u << i;
    }
    ready = true;
    return true;

rollback:
    rootd_ap_filter_stop();
    return false;
}
