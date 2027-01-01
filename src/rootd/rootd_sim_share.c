// The TCU routes its own clients. Only local APs need host IPv4 forwarding.
// Leave ConnMan's routes, global forwarding and existing rules alone.
#define _GNU_SOURCE
#include "rootd_sim_share.h"
#include "rootd_ap_config.h"
#include "rootd_net.h"
#include "rootd_wifi.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define CELL "eth0.2"
#define CELL_IP "192.168.20.2"
#define GATEWAY "192.168.20.1"
#define PRIORITY "18220"

#ifdef ROOTD_SIM_SHARE_TEST
#define JOURNAL "sim-share.rules"
extern bool cell_up(void);
extern bool forwarding(const char *name);
#else
#define JOURNAL "/run/allplay-rootd.sim-share.rules"
static bool cell_up(void) {
    struct ifaddrs *list;
    if (getifaddrs(&list)) return false;
    bool ready = false;
    for (const struct ifaddrs *p = list; p; p = p->ifa_next) {
        if (!p->ifa_addr || p->ifa_addr->sa_family != AF_INET || strcmp(p->ifa_name, CELL) ||
            !(p->ifa_flags & IFF_UP) || !(p->ifa_flags & IFF_RUNNING)) continue;
        if (((struct sockaddr_in *)p->ifa_addr)->sin_addr.s_addr == inet_addr(CELL_IP)) {
            ready = true;
            break;
        }
    }
    freeifaddrs(list);
    return ready;
}

static bool forwarding(const char *name) {
    // The 200.11 image already enables forwarding. Never enable it globally
    // or change another interface's policy to satisfy a settings request.
    char path[96];
    snprintf(path, sizeof path, "/proc/sys/net/ipv4/conf/%s/forwarding", name);
    FILE *f = fopen(path, "re");
    if (!f) return false;
    int value = fgetc(f);
    fclose(f);
    return value == '1';
}
#endif

// Open outbound forwarding last, and withdraw it first.
enum { ROUTE, NAT, REPLY, OUTBOUND, PARTS };
enum { TETHER = 1u << PARTS, INTERNET = 1u << (PARTS + 1), TCU_MASK = TETHER | INTERNET };
typedef struct {
    Hotspot ap;
    unsigned owned;
} Policy;
static Policy active;
static long long recheck;
static bool initialized, tcu_active;

static bool valid_ap(const Hotspot *ap) {
    if (!hotspot_valid(ap) || !strcmp(ap->ifname, CELL)) return false;
    // Require a private AP subnet disjoint from the modem and vehicle LANs.
    uint32_t addr = ntohl(inet_addr(ap->ip));
    if ((addr >> 24) == 10) return ap->prefix >= 8;
    if ((addr >> 20) == (ntohl(inet_addr("172.16.0.0")) >> 20)) return ap->prefix >= 12;
    if ((addr >> 16) != (ntohl(inet_addr("192.168.0.0")) >> 16) || ap->prefix < 16) return false;
    // Compare against the entire /24 even when the AP has a longer prefix.
    unsigned shift = ap->prefix > 24 ? 8 : 32 - ap->prefix;
    return (addr >> shift) != (ntohl(inet_addr(CELL_IP)) >> shift) &&
           (addr >> shift) != (ntohl(inet_addr("192.168.90.1")) >> shift);
}

// Save the exact scope before adding rules. After an unexpected exit a new
// daemon can withdraw only its predecessor's additions, even if the AP is gone.
static bool save(const Policy *p) {
    char tmp[] = JOURNAL ".XXXXXX";
    int fd = mkostemp(tmp, O_CLOEXEC);
    if (fd < 0) return false;
    const Hotspot *ap = &p->ap;
    bool ok = dprintf(fd, "v%d %u %s %s %u %u\n", (p->owned & TCU_MASK) ? 2 : 1,
                      ap->index, ap->ifname, ap->ip,
                      ap->prefix, p->owned) > 0;
    if (close(fd) || !ok || rename(tmp, JOURNAL)) {
        unlink(tmp);
        return false;
    }
    return true;
}

static bool recover(void) {
    int fd = open(JOURNAL, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) return errno == ENOENT;
    char line[96] = {0}, version, extra;
    struct stat st;
    Policy p = {0};
    bool ok = !fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_uid == geteuid() &&
              (st.st_mode & 07777) == 0600 && st.st_nlink == 1 && st.st_size > 0 &&
              st.st_size < (off_t)sizeof line && read(fd, line, sizeof line) == st.st_size &&
              sscanf(line, "v%c %10u %15s %15s %2u %2u %c", &version, &p.ap.index, p.ap.ifname,
                     p.ap.ip, &p.ap.prefix, &p.owned, &extra) == 6 &&
              p.owned && valid_ap(&p.ap) &&
              ((version == '1' && p.owned < (1u << PARTS)) ||
               (version == '2' && !(p.owned & ~TCU_MASK) && strcmp(p.ap.ifname, ROOTD_AP_NAME)));
    close(fd);
    if (ok) active = p;
    return ok;
}

static int route_present(const char *net, const char *iface) {
    char rules[512], match[128];
    if (route_exec((const char *[]){"rule", "show", "pref", PRIORITY, NULL},
                   rules, sizeof rules)) return -1;
    if (!rules[0]) return 0;
    snprintf(match, sizeof match, PRIORITY ":\tfrom %s iif %s lookup cellular\n", net, iface);
    // Don't share a priority with a different policy or delete its owner.
    return !strcmp(rules, match) ? 1 : -1;
}

static int rule(const Policy *p, unsigned part, const char *op) {
    const Hotspot *ap = &p->ap;
    char net[19], local[32];
    if (!hotspot_network(ap, net)) return -1;
    switch (part) {
    case ROUTE:
        if (!strcmp(op, "-C")) {
            int found = route_present(net, ap->ifname);
            return found < 0 ? -1 : !found;
        }
        return route_exec((const char *[]){"rule", !strcmp(op, "-A") ? "add" : "del",
                          "pref", PRIORITY, "from", net, "iif", ap->ifname, "lookup", "cellular",
                          NULL}, NULL, 0);
    case NAT:
        snprintf(local, sizeof local, "%s-%s", ap->ip, ap->ip);
        return firewall_exec((const char *[]){"-t", "nat", op, "POSTROUTING", "-s", net,
            "-o", CELL, "-m", "iprange", "!", "--src-range", local, "-j", "MASQUERADE",
            NULL}, NULL, 0);
    case REPLY:
        return firewall_exec((const char *[]){op, "FORWARD", "-i", CELL, "-o", ap->ifname,
            "-d", net, "-m", "conntrack", "--ctstate", "ESTABLISHED,RELATED", "-j", "ACCEPT",
            NULL}, NULL, 0);
    default:
        // Append after factory denials. Exclude private, shared, link-local,
        // loopback, multicast and reserved destinations in the same rule.
#define EXCLUDE(range) "-m", "iprange", "!", "--dst-range", range
        return firewall_exec((const char *[]){op, "FORWARD", "-i", ap->ifname, "-o", CELL,
            "-s", net, "-m", "conntrack", "--ctstate", "NEW,ESTABLISHED,RELATED",
            EXCLUDE("0.0.0.0-0.255.255.255"), EXCLUDE("10.0.0.0-10.255.255.255"),
            EXCLUDE("100.64.0.0-100.127.255.255"), EXCLUDE("127.0.0.0-127.255.255.255"),
            EXCLUDE("169.254.0.0-169.254.255.255"), EXCLUDE("172.16.0.0-172.31.255.255"),
            EXCLUDE("192.168.0.0-192.168.255.255"), EXCLUDE("224.0.0.0-255.255.255.255"),
            "-j", "ACCEPT", NULL}, NULL, 0);
#undef EXCLUDE
    }
}

// tcuctl can exit successfully even when the controller returns "error -1".
static bool tcu_set(unsigned part, bool enable) {
    const char *tether[] = {enable ? "start-tether" : "stop-tether", NULL};
    const char *internet[] = {"internet", enable ? "1" : "0", NULL};
    char reply[128];
    return !tcu_hostapd_exec(part == TETHER ? tether : internet, reply, sizeof reply) &&
           (!strcmp(reply, "ok\n") || !strcmp(reply, "ok\r\n") || !strcmp(reply, "ok"));
}

static bool withdraw(void) {
    recheck = 0;
    tcu_active = false;
    if (!active.ap.index) return true;
    if (active.owned & TCU_MASK) {
        if (rootd_wifi_tcu() != 1) return false;
        // Always attempt to stop data even if clearing the indication failed.
        if ((active.owned & INTERNET) && tcu_set(INTERNET, false)) active.owned &= ~INTERNET;
        if ((active.owned & TETHER) && tcu_set(TETHER, false)) active.owned &= ~TETHER;
        if (active.owned) {
            save(&active);
            return false;
        }
    }
    for (int i = PARTS - 1; i >= 0; --i) {
        if (!(active.owned & (1u << i))) continue;
        if (!rule(&active, i, "-D") || rule(&active, i, "-C") == 1)
            active.owned &= ~(1u << i);
    }
    if (active.owned || (unlink(JOURNAL) && errno != ENOENT)) return false;
    active = (Policy){0};
    return true;
}

// VLAN 22's DHCP gateway is the modem (.1), not the CarPlay endpoint (.2).
// The controller has no readback for tethering. Program once per live AP,
// and record each attempted step before sending it in case the reply is lost.
static bool install_tcu(const Hotspot *ap) {
    char usage[512];
    if (tcu_hostapd_exec((const char *[]){"help", NULL}, usage, sizeof usage) ||
        !strstr(usage, "start-tether") || !strstr(usage, "stop-tether") ||
        !strstr(usage, "internet <0|1>")) return false;
    Policy next = {.ap = *ap, .owned = TETHER};
    if (!save(&next)) return false;
    active = next;
    if (!tcu_set(TETHER, true)) return false;
    next.owned |= INTERNET;
    if (!save(&next)) return false;
    active = next;
    tcu_active = tcu_set(INTERNET, true);
    return tcu_active;
}

// The onboard station may be the default uplink. Ask the kernel to resolve
// a forwarded packet from the first lease before opening the AP's outbound
// path. This lookup sends no traffic and never changes the vehicle's route.
static bool onboard_cell_route(const Hotspot *ap) {
    if (strcmp(ap->ifname, ROOTD_AP_NAME)) return true;
    if (ap->prefix != 29) return false;
    struct in_addr host;
    if (inet_pton(AF_INET, ap->ip, &host) != 1 || (ntohl(host.s_addr) & 7) != 1) return false;
    host.s_addr = htonl(ntohl(host.s_addr) + 1);
    char client[INET_ADDRSTRLEN], result[1024];
    if (!inet_ntop(AF_INET, &host, client, sizeof client) ||
        route_exec((const char *[]){"route", "get", ROOTD_AP_DNS1, "from", client,
                                   "iif", ap->ifname, NULL}, result, sizeof result)) return false;
    result[strcspn(result, "\n")] = 0;
    const char expected[] = " via " GATEWAY " dev " CELL;
    const char *match = strstr(result, expected);
    if (!match || strstr(result, "linkdown")) return false;
    char next = match[sizeof expected - 1];
    return !next || next == ' ';
}

static bool install(const Hotspot *ap) {
    active.ap = *ap;
    for (unsigned i = 0; i < PARTS; ++i) {
        if (i == NAT && !onboard_cell_route(ap)) return false;
        int exists = rule(&active, i, "-C");
        if (!exists) continue;
        if (exists != 1) return false;
        if (!(active.owned & (1u << i))) {
            Policy next = active;
            next.owned |= 1u << i;
            if (!save(&next)) return false;
            active = next;
        }
        if (rule(&active, i, "-A")) return false;
    }
    return true;
}

static SimShareState readiness(const Hotspot *ap) {
    if (!ap) return SIM_SHARE_WAIT_AP;
    if (!valid_ap(ap)) return SIM_SHARE_ERROR;
    if (!cell_up()) return SIM_SHARE_WAIT_CELL;
    char routes[512];
    const char expected[] = "default via " GATEWAY " dev " CELL;
    int rc = route_exec((const char *[]){"route", "show", "table", "cellular", "default", NULL},
                        routes, sizeof routes);
    if (rc < 0 || rc == 127) return SIM_SHARE_ERROR;
    if (rc || strncmp(routes, expected, sizeof expected - 1)) return SIM_SHARE_WAIT_CELL;
    const char *rest = routes + sizeof expected - 1;
    if ((*rest != ' ' && *rest != '\n') || strstr(rest, "linkdown") ||
        strchr(rest, '\n') != rest + strlen(rest) - 1) return SIM_SHARE_WAIT_CELL;
    return SIM_SHARE_ACTIVE;
}

SimShareState rootd_sim_share_sync(bool requested, const Hotspot *ap, long long now_ms) {
    if (!initialized) {
        if (!recover() || !withdraw()) return SIM_SHARE_ERROR;
        initialized = true;
    }
    SimShareState state = requested ? readiness(ap) : SIM_SHARE_OFF;
    if (state != SIM_SHARE_ACTIVE) return withdraw() ? state : SIM_SHARE_ERROR;
    // rootd_wifi_probe already verified the TCU AP's VLAN and parent device.
    int tcu = rootd_wifi_tcu();
    if (tcu < 0 || (tcu && !strcmp(ap->ifname, ROOTD_AP_NAME)) ||
        (!tcu && (!forwarding(ap->ifname) || !forwarding(CELL)))) {
        withdraw();
        return SIM_SHARE_ERROR;
    }
    if (!hotspot_equal(ap, &active.ap) && !withdraw()) return SIM_SHARE_ERROR;
    if (tcu) {
        if (tcu_active) return SIM_SHARE_ACTIVE;
        if (active.ap.index && !withdraw()) return SIM_SHARE_ERROR;
        if (install_tcu(ap)) return SIM_SHARE_ACTIVE;
        withdraw();
        return SIM_SHARE_ERROR;
    }
    if ((active.owned & TCU_MASK) && !withdraw()) return SIM_SHARE_ERROR;
    if (now_ms < recheck) return SIM_SHARE_ACTIVE;
    if (!install(ap)) {
        withdraw();
        return SIM_SHARE_ERROR;
    }
    recheck = now_ms + 15000;
    return SIM_SHARE_ACTIVE;
}
