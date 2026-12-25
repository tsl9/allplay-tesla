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

// Only local, fixed labels. Never print command output or network details.
static bool step(bool ok, const char *name) {
    if (!ok) fprintf(stderr, AP_LOG "failed stage=%s\n", name);
    return ok;
}

static struct {
    Hotspot link;
    HotspotInfo credentials;
    bool managed; // Created as a station, then switched to AP by the supplicant.
    bool configured;
} ap;

static bool channel_matches(unsigned channel, unsigned mhz) {
    return (channel >= 1 && channel <= 13 && mhz == 2407 + 5 * channel) ||
           (channel >= 36 && channel <= 165 && mhz == 5000 + 5 * channel);
}

// Consider just managed interfaces. A P2P device on the same wiphy is
// normal. Refuse a second AP, multiple active stations or ambiguous radios.
static bool select_radio(char *listing, RootdApPlan *out) {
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
            unsigned channel;
            if (out->station_frequency ||
                sscanf(line, "channel %u (%u MHz)", &channel, &frequency) != 2 ||
                !channel_matches(channel, frequency)) return false;
            out->station_frequency = frequency;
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

// Some Broadcom drivers omit the station channel even when associated.
// Only a positive disconnect report permits an independent AP frequency.
static bool parse_link(char *text, const char *station, unsigned *out) {
    if (!strcmp(text, "Not connected.\n") || !strcmp(text, "Not connected.")) {
        *out = 0;
        return true;
    }
    char *save, *line = strtok_r(text, "\n", &save);
    char suffix[IF_NAMESIZE + sizeof " (on )"];
    snprintf(suffix, sizeof suffix, " (on %s)", station);
    static const char connected[] = "Connected to ";
    if (!line || strncmp(line, connected, sizeof connected - 1)) return false;
    const char *peer = line + sizeof connected - 1;
    if (strspn(peer, "0123456789abcdefABCDEF:") != 17 || strcmp(peer + 17, suffix)) return false;
    unsigned mhz = 0;
    while ((line = strtok_r(NULL, "\n", &save))) {
        line += strspn(line, " \t");
        if (!strncmp(line, connected, sizeof connected - 1) || !strncmp(line, "Not connected.", 14))
            return false;
        if (strncmp(line, "freq:", 5)) continue;
        const char *value = line + 5;
        value += strspn(value, " \t");
        if (mhz || strspn(value, "0123456789") != 4) return false;
        // iw can render whole MHz with a zero fractional part, e.g. 2437.0.
        const char *tail = value + 4;
        if (*tail == '.') {
            ++tail;
            if (*tail != '0') return false;
            tail += strspn(tail, "0");
        }
        if (tail[strspn(tail, " \t")]) return false;
        mhz = (unsigned)strtoul(value, NULL, 10);
        if (mhz < 2412 || mhz > 5825) return false;
    }
    if (!mhz) return false;
    *out = mhz;
    return true;
}

static bool link_frequency(const char *station, unsigned *out) {
    char state[8192];
    bool ok = !wifi_exec((const char *[]){"dev", station, "link", NULL}, state, sizeof state) &&
              parse_link(state, station, out);
    explicit_bzero(state, sizeof state);
    return ok;
}

static bool station_unchanged(const RootdApPlan *radio) {
    unsigned mhz;
    return link_frequency(radio->station, &mhz) && mhz == radio->station_frequency;
}

// Keep an eligible station channel. Otherwise prefer the available 5 GHz
// channels, including radios that only have the upper band (149 through 165).
static unsigned select_frequency(char *caps, unsigned station, bool only_24ghz) {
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
        if (!channel_matches(channel, f) || (station && f != station) || (only_24ghz && f > 2472)) continue;
        unsigned priority = f == 5745 ? 5 : f == 5180 ? 4 : f >= 5180 ? 3 :
                            (f == 2412 || f == 2437 || f == 2462) ? 2 : 1;
        if (only_24ghz && f == 2437) priority = 3;
        if (priority > rank) {
            rank = priority;
            best = f;
        }
    }
    return channels ? best : 0;
}

static bool plan_radio(RootdApPlan *out, bool only_24ghz) {
    if (!out) return false;
    *out = (RootdApPlan){0};
    if (rootd_wifi_tcu() != 0 || rootd_ap_owned() || if_nametoindex(ROOTD_AP_NAME) ||
        (errno != ENXIO && errno != ENODEV)) return false;
    RootdApPlan radio = {0};
    char *buf = malloc(131072);
    if (!buf) return false;
    bool ok = !wifi_exec((const char *[]){"dev", NULL}, buf, 131072) && select_radio(buf, &radio) &&
              (radio.station_frequency || step(link_frequency(radio.station, &radio.station_frequency),
                                               "station-link")) &&
              !wifi_exec((const char *[]){"phy", radio.phy, "info", NULL}, buf, 131072);
    if (ok && !(only_24ghz && radio.station_frequency))
        radio.frequency = select_frequency(buf, radio.station_frequency, only_24ghz);
    free(buf);
    if (!radio.frequency) return false;
    *out = radio;
    return true;
}

bool rootd_ap_plan(RootdApPlan *out) {
    return plan_radio(out, false);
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
static bool bcm4359(void) {
    struct stat st;
    if (stat("/sys/module/bcmdhd", &st) || !S_ISDIR(st.st_mode)) return false;
    FILE *f = fopen("/var/lib/wifi-bt-module-name", "re");
    if (!f) return false;
    static const char model[] = "BCM4359";
    char data[sizeof model + 1];
    size_t n = fread(data, 1, sizeof data, f);
    bool ok = !ferror(f) && (n == sizeof model - 1 || (n == sizeof model && data[n - 1] == '\n')) &&
              !memcmp(data, model, sizeof model - 1);
    fclose(f);
    return ok;
}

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
extern bool bcm4359(void);
extern bool radio_matches(const char *phy, const char *station);
extern bool marked(unsigned index);
extern int read_marker(unsigned *index);
extern bool write_marker(unsigned index);
extern bool clear_marker(void);
extern bool local_ipv4_only(void);
#endif

// Only a failed alias assignment on a just-created link can lack the alias.
// In that case also verify the original radio and a MAC distinct from the STA.
static bool same_link(unsigned index, const RootdApPlan *fresh) {
    if (!fresh) return marked(index);
    return index && radio_matches(fresh->phy, fresh->station) && if_nametoindex(ROOTD_AP_NAME) == index;
}

static bool remove_link(unsigned index, bool managed, const RootdApPlan *fresh) {
    if (!if_nametoindex(ROOTD_AP_NAME)) return step(errno == ENXIO || errno == ENODEV, "remove-lookup");
    if (!step(same_link(index, fresh), "remove-ownership")) return false;
    // bcmdhd rejects deletion of the virtual link in managed mode after
    // RemoveNetwork. Change only our downed link, rechecking after each call.
    if (managed &&
        (!step(!route_exec((const char *[]){"link","set","dev",ROOTD_AP_NAME,"down",NULL}, NULL, 0),
               "remove-down") ||
         !step(same_link(index, fresh), "remove-down-ownership") ||
         !step(!wifi_exec((const char *[]){"dev", ROOTD_AP_NAME, "set", "type", "__ap", NULL}, NULL, 0),
               "remove-type") ||
         !step(same_link(index, fresh), "remove-type-ownership"))) return false;
    if (!wifi_exec((const char *[]){"dev", ROOTD_AP_NAME, "del", NULL}, NULL, 0)) return true;
    return step(!if_nametoindex(ROOTD_AP_NAME) && (errno == ENXIO || errno == ENODEV), "remove-link");
}

bool rootd_ap_recover(void) {
    if (rootd_ap_owned()) return false;
    unsigned index;
    int found = read_marker(&index);
    if (found != 1) return found == 0;
    if (!remove_link(index, bcm4359(), NULL) || !rootd_ap_filter_recover()) return false;
    return clear_marker();
}

bool rootd_ap_owned(void) {
    return ap.link.index != 0;
}

bool rootd_ap_matches(const Hotspot *link) {
    return ap.configured && hotspot_equal(link, &ap.link);
}

static bool valid_primary_channel(unsigned channel) {
    return (channel >= 1 && channel <= 13) ||
           (channel >= 36 && channel <= 64 && channel % 4 == 0) ||
           (channel >= 100 && channel <= 144 && channel % 4 == 0) ||
           (channel >= 149 && channel <= 165 && channel % 4 == 1);
}

// On BCM4359 iw can omit the channel even when the AP is up. Query the
// running AP itself, never the station or the originally requested frequency.
static bool bcm_primary_channel(unsigned *out) {
    char text[256], *save;
    if (wifi_bcm_channel(text, sizeof text)) return false;
    unsigned current = 0, target = 0;
    for (char *line = strtok_r(text, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
        if (!strcmp(line, "No scan in progress.")) continue;
        const char *v;
        unsigned *field;
        if (!strncmp(line, "current mac channel", 19)) {
            v = line + 19;
            field = &current;
        } else if (!strncmp(line, "target channel", 14)) {
            v = line + 14;
            field = &target;
        } else return false;
        if (*field || (*v != ' ' && *v != '\t')) return false;
        v += strspn(v, " \t");
        size_t digits = strspn(v, "0123456789");
        if (!digits || digits > 3 || v[digits] || v[0] == '0') return false;
        *field = (unsigned)strtoul(v, NULL, 10);
    }
    if (current != target || !valid_primary_channel(current)) return false;
    *out = current;
    return true;
}

// Zero is reserved for a verified AP with no channel line at all.
static bool iw_ap_channel(unsigned expected_index, unsigned *out) {
    if (!marked(expected_index)) return false;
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
        } else if (!strncmp(line, "channel", 7)) {
            int end = 0;
            if (channel || (line[7] != ' ' && line[7] != '\t') ||
                sscanf(line, "channel %3u (%4u MHz)%n", &channel, &mhz, &end) != 2 || !end ||
                (line[end] && line[end] != ',') || !valid_primary_channel(channel) ||
                !channel_matches(channel, mhz)) return false;
        }
    }
    // On a wide channel center1 is not the primary channel. Never advertise
    // the index from a replaced device or an inconsistent channel/frequency.
    if (!named || !master || index != expected_index || !marked(index)) return false;
    *out = channel;
    return true;
}

bool rootd_ap_channel(const Hotspot *link, uint8_t *out) {
    unsigned channel;
    if (!out || !rootd_ap_matches(link) || !iw_ap_channel(link->index, &channel)) return false;
    if (!channel) {
        // Supplicant can return the link to managed mode while wl is running
        // without changing its alias or ifindex. Reconfirm the AP before handoff.
        unsigned confirmed;
        if (!ap.managed || !bcm_primary_channel(&channel) ||
            !iw_ap_channel(link->index, &confirmed) || (confirmed && confirmed != channel)) return false;
    }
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
    if (!remove_link(ap.link.index, ap.managed, NULL)) return false;
    rootd_ap_supplicant_forget();
    if (!step(rootd_ap_filter_stop(), "remove-filter") || !step(clear_marker(), "remove-marker")) return false;
    memset(&ap, 0, sizeof ap);
    return true;
}

static bool start(DBusConnection *bus, const HotspotInfo *info, bool only_24ghz) {
    if (!bus || !info || !info->ssid[0] || strnlen(info->ssid, sizeof info->ssid) > 32 ||
        strnlen(info->password, sizeof info->password) < 8 ||
        strnlen(info->password, sizeof info->password) > 63 ||
        rootd_wifi_tcu() != 0 || rootd_ap_owned() || !rootd_ap_recover()) return step(false, "preflight");
    RootdApPlan radio;
    Hotspot link = {.prefix = 29, .ifname = ROOTD_AP_NAME};
    if (!step(plan_radio(&radio, only_24ghz), "radio-plan") || !step(choose_ip(link.ip), "subnet") ||
        !step(station_unchanged(&radio), "station-unchanged")) return false;
    // On BCM4359 a link created directly as __ap can fail to start beaconing.
    // Let the supplicant perform the transition on the dedicated link instead.
    bool managed = bcm4359();
    if (wifi_exec((const char *[]){"phy", radio.phy, "interface", "add", ROOTD_AP_NAME, "type",
                                   managed ? "managed" : "__ap", NULL}, NULL, 0)) return step(false, "add-link");
    link.index = if_nametoindex(ROOTD_AP_NAME);
    if (!step(link.index != 0, "link-index")) return false;
    bool aliased = !route_exec((const char *[]){"link","set","dev",ROOTD_AP_NAME,"alias",AP_ALIAS,NULL}, NULL, 0);
    if (!step(aliased, "link-alias") || !step(marked(link.index), "link-ownership") ||
        !step(write_marker(link.index), "marker")) {
        if (!remove_link(link.index, managed, aliased ? NULL : &radio))
            fputs(AP_LOG "cleanup incomplete before marker publication\n", stderr);
        return false;
    }
    ap.link = link;
    ap.managed = managed;
    char cidr[20];
    snprintf(cidr, sizeof cidr, "%s/29", link.ip);
    if (!step(radio_matches(radio.phy, radio.station), "radio-match") ||
        !step(local_ipv4_only(), "ipv4-only") || !step(rootd_ap_filter_start(), "filter") ||
        !step(!route_exec((const char *[]){"link","set","dev",ROOTD_AP_NAME,"up",NULL}, NULL, 0), "link-up") ||
        !step(!route_exec((const char *[]){"addr","add",cidr,"dev",ROOTD_AP_NAME,NULL}, NULL, 0), "address") ||
        !step(marked(link.index), "recheck-ownership") ||
        !step(station_unchanged(&radio), "recheck-station-unchanged") ||
        !step(rootd_ap_supplicant_start(bus, info->ssid, info->password, radio.frequency), "supplicant") ||
        !step(rootd_ap_dhcp_start(ROOTD_AP_NAME, link.index, link.ip), "dhcp")) {
        if (!rootd_ap_stop(bus)) fputs(AP_LOG "cleanup incomplete\n", stderr);
        return false;
    }
    ap.credentials = *info;
    ap.configured = true;
    fputs(AP_LOG "configured\n", stderr);
    return true;
}

bool rootd_ap_start(DBusConnection *bus, const HotspotInfo *info) {
    return start(bus, info, false);
}

bool rootd_ap_start_24ghz(DBusConnection *bus, const HotspotInfo *info) {
    return start(bus, info, true);
}
