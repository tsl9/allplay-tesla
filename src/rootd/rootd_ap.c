#define _GNU_SOURCE
#include "rootd_ap_config.h"
#include "rootd_ap.h"
#include "rootd_ap_dhcp.h"
#include "rootd_ap_filter.h"
#include "rootd_ap_supplicant.h"
#include "rootd_net.h"
#include "rootd_wifi.h"

#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define AP_ALIAS "allplay-rootd-board-ap"
#define AP_MARKER "/run/allplay-rootd.board-ap"
#define AP_LOG "allplay-rootd: onboard AP: "

static struct {
    Hotspot link;
    HotspotInfo credentials;
    bool configured;
} ap;

typedef struct {
    char phy[24], station[IFNAMSIZ];
    unsigned frequency;
} Radio;

// Consider just managed interfaces. A P2P device on the same wiphy is
// normal. Refuse a second AP, multiple active stations or ambiguous radios.
static bool select_radio(char *listing, Radio *out) {
    char phy[24] = {0}, name[IFNAMSIZ] = {0};
    unsigned number, frequency;
    bool station = false;
    char *save;
    for (char *line = strtok_r(listing, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        line += strspn(line, " \t");
        if (sscanf(line, "phy#%u", &number) == 1) {
            snprintf(phy, sizeof phy, "phy%u", number);
            name[0] = 0;
            station = false;
        } else if (!strncmp(line, "Interface ", 10)) {
            if (strlen(line + 10) >= sizeof name || strchr(line + 10, '/')) return false;
            strcpy(name, line + 10);
            station = false;
        } else if (!strncmp(line, "type ", 5)) {
            if (!strcmp(line, "type AP")) return false;
            station = !strcmp(line, "type managed");
            if (!station) continue;
            if (!phy[0] || !name[0] || out->phy[0]) return false;
            strcpy(out->phy, phy);
            strcpy(out->station, name);
        } else if (station && !strncmp(line, "channel ", 8)) {
            if (sscanf(line, "channel %*u (%u MHz)", &frequency) != 1 ||
                (out->frequency && out->frequency != frequency)) return false;
            out->frequency = frequency;
        }
    }
    return out->phy[0] != 0;
}

// A driver may advertise separate groups or share one limit between modes.
// In the latter case a single slot cannot host both a station and an AP.
static void modes(const char *line, bool *managed, bool *master) {
    for (const char *p = line; (p = strstr(p, "#{")); ) {
        const char *end = strchr(p + 2, '}');
        if (!end) return;
        unsigned limit;
        if (sscanf(end, "} <= %u", &limit) != 1 || !limit) return;
        bool sta = false, ap_mode = false;
        p += 2;
        while (p < end) {
            p += strspn(p, " ,\t");
            size_t n = strcspn(p, " ,\t}");
            if (!n) break;
            if (n == 7 && !memcmp(p, "managed", 7)) sta = true;
            if (n == 2 && !memcmp(p, "AP", 2)) ap_mode = true;
            p += n;
        }
        if (!sta || !ap_mode || limit >= 2) {
            *managed |= sta;
            *master |= ap_mode;
        }
        p = end + 1;
    }
}

// Keep the station's channel whenever AP operation is allowed there.
// Only use alternative channels advertised as available by the live phy.
static unsigned select_frequency(char *caps, unsigned station) {
    bool managed = false, master = false;
    unsigned channels = 0;
    unsigned best = 0, rank = 0;
    char *save;
    for (char *line = strtok_r(caps, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        line += strspn(line, " \t");
        if (!strncmp(line, "* #{", 4)) managed = master = false;
        modes(line, &managed, &master);
        const char *limits = strstr(line, "total <=");
        unsigned total, count;
        if (limits && managed && master &&
            sscanf(limits, "total <= %u, #channels <= %u", &total, &count) == 2 &&
            total >= 2 && count > channels) channels = count;
        unsigned f, channel;
        if (sscanf(line, "* %u MHz [%u]", &f, &channel) != 2 || strstr(line, "disabled") ||
            strstr(line, "no IR") || strstr(line, "radar") || strstr(line, "passive scan")) continue;
        if (!((f >= 2412 && f <= 2472) || (f >= 5180 && f <= 5825))) continue;
        unsigned priority = f == station ? 5 : f == 5745 ? 4 : f == 5180 ? 3 :
                            (f == 2412 || f == 2437 || f == 2462) ? 2 : 1;
        if (priority > rank) {
            rank = priority;
            best = f;
        }
    }
    if (!channels || (station && station != best && channels < 2)) return 0;
    return best;
}

static bool choose_radio(Radio *r) {
    char *buf = malloc(131072);
    if (!buf) return false;
    bool ok = !wifi_exec((const char *[]){"dev", NULL}, buf, 131072) && select_radio(buf, r) &&
              !wifi_exec((const char *[]){"phy", r->phy, "info", NULL}, buf, 131072);
    if (ok) r->frequency = select_frequency(buf, r->frequency);
    free(buf);
    return ok && r->frequency;
}

// Check both covering routes and subnets contained in each candidate.
// Do not replace an existing route or borrow the station's address.
static bool choose_ip(char ip[16]) {
    for (unsigned n = 247; n >= 240; --n) {
        char subnet[20], routes[8192];
        snprintf(subnet, sizeof subnet, "192.168.%u.0/29", n);
        if (route_exec((const char *[]){"route","list","table","all","root",subnet,NULL},
                       routes, sizeof routes)) return false;
        if (*routes) continue;
        if (route_exec((const char *[]){"route","list","table","all","match",subnet,NULL},
                       routes, sizeof routes)) return false;
        bool conflict = false;
        char *save;
        for (char *line = strtok_r(routes, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
            if (strncmp(line, "default ", 8) && !strstr(line, " default ")) conflict = true;
        }
        if (conflict) continue;
        snprintf(ip, 16, "192.168.%u.1", n);
        return true;
    }
    return false;
}

#ifndef ROOTD_AP_TEST
static bool radio_matches(const char *phy, const char *station) {
    const char *names[] = {station, ROOTD_AP_NAME};
    char mac[2][20];
    for (unsigned i = 0; i < 2; ++i) {
        char path[80], target[256];
        snprintf(path, sizeof path, "/sys/class/net/%s/phy80211", names[i]);
        ssize_t n = readlink(path, target, sizeof target);
        if (n <= 0 || (size_t)n >= sizeof target) return false;
        target[n] = 0;
        const char *leaf = strrchr(target, '/');
        if (!leaf || strcmp(leaf + 1, phy)) return false;
        snprintf(path, sizeof path, "/sys/class/net/%s/address", names[i]);
        FILE *f = fopen(path, "re");
        if (!f) return false;
        bool ok = fgets(mac[i], sizeof mac[i], f) && strlen(mac[i]) == 18;
        fclose(f);
        if (!ok) return false;
    }
    return strcmp(mac[0], mac[1]) != 0;
}

static bool marked(unsigned index) {
    char alias[64] = {0};
    FILE *f = fopen("/sys/class/net/" ROOTD_AP_NAME "/ifalias", "re");
    if (!f) return false;
    bool ok = fgets(alias, sizeof alias, f) && !strcmp(alias, AP_ALIAS "\n");
    fclose(f);
    return ok && index && if_nametoindex(ROOTD_AP_NAME) == index;
}

static int read_marker(unsigned *index) {
    int fd = open(AP_MARKER, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK);
    if (fd < 0) return errno == ENOENT ? 0 : -1;
    struct stat st;
    char buf[32] = {0}, extra;
    bool ok = !fstat(fd, &st) && S_ISREG(st.st_mode) && !st.st_uid && !(st.st_mode & 0077) &&
              st.st_size > 0 && st.st_size < (off_t)sizeof buf &&
              read(fd, buf, sizeof buf) == st.st_size && sscanf(buf, "%10u %c", index, &extra) == 1 && *index;
    close(fd);
    return ok ? 1 : -1;
}

static bool write_marker(unsigned index) {
    int fd = open(AP_MARKER, O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC | O_WRONLY, 0600);
    if (fd < 0) return false;
    bool ok = dprintf(fd, "%u\n", index) > 0;
    if (close(fd)) ok = false;
    if (!ok) unlink(AP_MARKER);
    return ok;
}

static bool clear_marker(void) {
    return !unlink(AP_MARKER) || errno == ENOENT;
}

static bool local_ipv4_only(void) {
    int fd = open("/proc/sys/net/ipv6/conf/" ROOTD_AP_NAME "/disable_ipv6", O_WRONLY | O_CLOEXEC);
    if (fd < 0) return errno == ENOENT;
    bool ok = write(fd, "1\n", 2) == 2;
    close(fd);
    return ok;
}
#else
extern bool radio_matches(const char *phy, const char *station);
extern bool marked(unsigned index);
extern int read_marker(unsigned *index);
extern bool write_marker(unsigned index);
extern bool clear_marker(void);
extern bool local_ipv4_only(void);
#endif

static bool remove_link(unsigned index) {
    if (!if_nametoindex(ROOTD_AP_NAME)) return errno == ENXIO || errno == ENODEV;
    if (!marked(index)) return false;
    return !wifi_exec((const char *[]){"dev", ROOTD_AP_NAME, "del", NULL}, NULL, 0);
}

bool rootd_ap_recover(void) {
    if (rootd_ap_owned()) return false;
    unsigned index;
    int found = read_marker(&index);
    if (found != 1) return found == 0;
    if (!remove_link(index) || !rootd_ap_filter_recover()) return false;
    return clear_marker();
}

bool rootd_ap_owned(void) {
    return ap.link.index != 0;
}

bool rootd_ap_matches(const Hotspot *link) {
    return ap.configured && hotspot_equal(link, &ap.link);
}

bool rootd_ap_channel(const Hotspot *link, uint8_t *out) {
    if (!out || !rootd_ap_matches(link) || !marked(link->index)) return false;
    char info[4096];
    if (wifi_exec((const char *[]){"dev", ROOTD_AP_NAME, "info", NULL}, info, sizeof info))
        return false;
    bool named = false, master = false;
    unsigned index = 0, channel = 0, mhz = 0;
    char *save;
    for (char *line = strtok_r(info, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        line += strspn(line, " \t");
        if (!strncmp(line, "Interface ", 10)) {
            if (named || strcmp(line + 10, ROOTD_AP_NAME)) return false;
            named = true;
        } else if (!strncmp(line, "ifindex ", 8)) {
            if (index || sscanf(line, "ifindex %u", &index) != 1) return false;
        } else if (!strncmp(line, "type ", 5)) {
            if (strcmp(line, "type AP")) return false;
            master = true;
        } else if (!strncmp(line, "channel ", 8)) {
            if (channel || sscanf(line, "channel %u (%u MHz)", &channel, &mhz) != 2) return false;
        }
    }
    // On a wide channel center1 is not the primary channel. Never advertise
    // the index from a replaced device or an inconsistent channel/frequency.
    if (!named || !master || index != link->index || !marked(index)) return false;
    if (!((channel >= 1 && channel <= 13 && mhz == 2407 + 5 * channel) ||
          (channel >= 36 && channel <= 165 && mhz == 5000 + 5 * channel))) return false;
    *out = (uint8_t)channel;
    return true;
}

bool rootd_ap_info(HotspotInfo *out) {
    if (!ap.configured || !marked(ap.link.index)) return false;
    *out = ap.credentials;
    return true;
}

int rootd_ap_enabled(DBusConnection *bus) {
    if (!ap.configured || !marked(ap.link.index) || !rootd_ap_dhcp_running()) return 0;
    return bus ? rootd_ap_supplicant_ready(bus) : -1;
}

bool rootd_ap_stop(DBusConnection *bus) {
    if (!rootd_ap_owned()) return true;
    ap.configured = false;
    explicit_bzero(&ap.credentials, sizeof ap.credentials);
    rootd_ap_dhcp_stop();
    if (marked(ap.link.index) && bus && !rootd_ap_supplicant_stop(bus))
        fputs(AP_LOG "could not confirm supplicant profile removal\n", stderr);
    if (!remove_link(ap.link.index)) return false;
    rootd_ap_supplicant_forget();
    if (!rootd_ap_filter_stop() || !clear_marker()) return false;
    memset(&ap, 0, sizeof ap);
    return true;
}

bool rootd_ap_start(DBusConnection *bus, const HotspotInfo *info) {
    if (!bus || !info || !info->ssid[0] || strnlen(info->ssid, sizeof info->ssid) > 32 ||
        strnlen(info->password, sizeof info->password) < 8 ||
        strnlen(info->password, sizeof info->password) > 63 ||
        rootd_wifi_tcu() != 0 || rootd_ap_owned() || !rootd_ap_recover()) return false;
    Radio radio = {0};
    Hotspot link = {.prefix = 29, .ifname = ROOTD_AP_NAME};
    if (if_nametoindex(ROOTD_AP_NAME) || !choose_radio(&radio) || !choose_ip(link.ip)) {
        fputs(AP_LOG "no suitable concurrent radio, interface or subnet\n", stderr);
        return false;
    }
    if (wifi_exec((const char *[]){"phy", radio.phy, "interface", "add", ROOTD_AP_NAME, "type", "__ap", NULL},
                  NULL, 0)) return false;
    link.index = if_nametoindex(ROOTD_AP_NAME);
    if (!link.index) return false;
    if (route_exec((const char *[]){"link","set","dev",ROOTD_AP_NAME,"alias",AP_ALIAS,NULL}, NULL, 0) ||
        !marked(link.index) || !write_marker(link.index)) {
        if (if_nametoindex(ROOTD_AP_NAME) == link.index)
            wifi_exec((const char *[]){"dev", ROOTD_AP_NAME, "del", NULL}, NULL, 0);
        return false;
    }
    ap.link = link;
    char cidr[20];
    snprintf(cidr, sizeof cidr, "%s/29", link.ip);
    if (!radio_matches(radio.phy, radio.station) ||
        !local_ipv4_only() || !rootd_ap_filter_start() ||
        route_exec((const char *[]){"link","set","dev",ROOTD_AP_NAME,"up",NULL}, NULL, 0) ||
        route_exec((const char *[]){"addr","add",cidr,"dev",ROOTD_AP_NAME,NULL}, NULL, 0) ||
        !marked(link.index) ||
        !rootd_ap_supplicant_start(bus, info->ssid, info->password, radio.frequency) ||
        !rootd_ap_dhcp_start(ROOTD_AP_NAME, link.index, link.ip)) {
        if (!rootd_ap_stop(bus)) fputs(AP_LOG "cleanup incomplete\n", stderr);
        return false;
    }
    ap.credentials = *info;
    ap.configured = true;
    fprintf(stderr, AP_LOG "%s on %s at %u MHz, %s/29\n", ROOTD_AP_NAME, radio.phy, radio.frequency, link.ip);
    return true;
}
