// Exercise the controller without a real radio, network namespace or system bus.
#include "rootd_ap.h"
#include "rootd_ap_dhcp.h"
#include "rootd_ap_filter.h"
#include "rootd_ap_supplicant.h"
#include "rootd_net.h"
#include "rootd_wifi.h"
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>

#define NAME "allplayap0"
#define DEV "phy#78\n\tInterface wlan0\n\t\ttype managed\n"
#define ACTIVE "phy#78\n\tInterface p2p0\n\t\ttype P2P-device\n\tInterface wlan0\n\t\ttype managed\n" \
               "\t\tchannel 149 (5745 MHz), width: 80 MHz, center1: 5775 MHz\n"
#define COMBO "\t* #{ managed } <= 2, #{ AP } <= 2,\n\t  total <= 4, #channels <= "
#define BOTH COMBO "2, STA/AP BI must match\n"
#define CHANNELS "* 2412 MHz [1] (20.0 dBm)\n* 5745 MHz [149] (33.0 dBm)\n"
static const char *listing = ACTIVE, *caps = CHANNELS BOTH;
#define AP_INFO "Interface " NAME "\n\tifindex 244\n\ttype AP\n\twiphy 78\n"
static const char *info_ap = AP_INFO "\tchannel 149 (5745 MHz), width: 20 MHz, center1: 5745 MHz\n";
static HotspotInfo credentials = {"TestAP", "test-pass"};
static DBusConnection *bus;
static int tcu, state = 1;
static unsigned index_ap, marker, adds, deletes, frequency, recovered, queries;
static bool alias, filter, profile, dhcp, overlap;
static char address[20];
static enum { OK, ADD, ALIAS, MARK, RADIO, IPV6, FILTER, UP, ADDR, PROFILE, DHCP, DEL } fail;

int rootd_wifi_tcu(void) { return tcu; }
unsigned __wrap_if_nametoindex(const char *name) {
    assert(!strcmp(name, NAME));
    if (!index_ap) errno = ENXIO;
    return index_ap;
}
bool radio_matches(const char *phy, const char *name) {
    assert(!strcmp(phy, "phy78") && !strcmp(name, "wlan0"));
    return fail != RADIO;
}
bool marked(unsigned index) { return index && index == index_ap && alias; }
int read_marker(unsigned *index) { *index = marker; return marker != 0; }
bool write_marker(unsigned index) {
    assert(!marker && marked(index));
    if (fail == MARK) return false;
    marker = index;
    return true;
}
bool clear_marker(void) { assert(!index_ap && !filter); marker = 0; return true; }
bool local_ipv4_only(void) { assert(marked(marker)); return fail != IPV6; }

int wifi_exec(const char *const a[], char *out, size_t cap) {
    if (out) {
        ++queries;
        bool dev = !strcmp(a[0], "dev");
        if (dev && a[1]) {
            assert(!strcmp(a[1], NAME) && !strcmp(a[2], "info") && !a[3]);
            if (!info_ap) return 1;
            assert(strlen(info_ap) < cap);
            strcpy(out, info_ap);
            return 0;
        }
        assert(dev ? !a[1] : !strcmp(a[0], "phy") && !strcmp(a[1], "phy78") && !strcmp(a[2], "info"));
        assert(strlen(dev ? listing : caps) < cap);
        strcpy(out, dev ? listing : caps);
    } else if (!strcmp(a[0], "phy")) {
        assert(!index_ap && !strcmp(a[1], "phy78") && !strcmp(a[2], "interface") &&
               !strcmp(a[3], "add") && !strcmp(a[4], NAME) && !strcmp(a[5], "type") &&
               !strcmp(a[6], "__ap") && !a[7]);
        if (fail == ADD) return 1;
        index_ap = 244;
        ++adds;
    } else {
        assert(!strcmp(a[0], "dev") && !strcmp(a[1], NAME) && !strcmp(a[2], "del") && !a[3]);
        assert(index_ap == 244 && !dhcp && !profile);
        if (fail == DEL) return 1;
        ++deletes;
        index_ap = 0;
        alias = false;
    }
    return 0;
}
int route_exec(const char *const a[], char *out, size_t cap) {
    if (out) {
        assert(!strcmp(a[0], "route") && !strcmp(a[2], "table") && !strcmp(a[3], "all"));
        bool root = !strcmp(a[4], "root");
        assert(root || !strcmp(a[4], "match"));
        const char *routes = root ? "" : "default via 192.168.20.1 dev eth0.2\n";
        if (overlap || (root && !strcmp(a[5], "192.168.247.0/29")) ||
            (!root && !strcmp(a[5], "192.168.246.0/29"))) routes = "192.168.246.0/24 dev wlan0\n";
        assert(strlen(routes) < cap);
        strcpy(out, routes);
    } else if (!strcmp(a[0], "link")) {
        assert(index_ap && !strcmp(a[1], "set") && !strcmp(a[2], "dev") && !strcmp(a[3], NAME));
        if (!strcmp(a[4], "alias")) {
            if (fail == ALIAS) return 1;
            alias = true;
        } else {
            assert(filter && !strcmp(a[4], "up"));
            if (fail == UP) return 1;
        }
    } else {
        assert(filter && !strcmp(a[0], "addr") && !strcmp(a[1], "add") &&
               !strcmp(a[3], "dev") && !strcmp(a[4], NAME));
        if (fail == ADDR) return 1;
        assert(strlen(a[2]) < sizeof address);
        strcpy(address, a[2]);
    }
    return 0;
}
bool rootd_ap_filter_start(void) { assert(marked(marker)); return filter = fail != FILTER; }
bool rootd_ap_filter_stop(void) { assert(!index_ap); filter = false; return true; }
bool rootd_ap_filter_recover(void) { assert(marker && !index_ap); ++recovered; filter = false; return true; }
bool rootd_ap_supplicant_start(DBusConnection *b, const char *ssid, const char *pw, unsigned mhz) {
    assert(b == bus && filter && marked(marker) && !strcmp(ssid, credentials.ssid) &&
           !strcmp(pw, credentials.password));
    frequency = mhz;
    return profile = fail != PROFILE;
}
int rootd_ap_supplicant_ready(DBusConnection *b) { assert(b == bus && profile); return state; }
bool rootd_ap_supplicant_stop(DBusConnection *b) {
    assert(b == bus && !dhcp && marked(marker));
    profile = false;
    return true;
}
void rootd_ap_supplicant_forget(void) { profile = false; }
bool rootd_ap_dhcp_start(const char *name, unsigned index, const char *ip) {
    assert(!strcmp(name, NAME) && marked(index) && profile && !strcmp(ip, "192.168.245.1"));
    return dhcp = fail != DHCP;
}
bool rootd_ap_dhcp_running(void) { return dhcp; }
void rootd_ap_dhcp_stop(void) { dhcp = false; }

static void clean(void) {
    assert(!rootd_ap_owned() && !index_ap && !marker && !filter && !profile && !dhcp);
    assert(adds == deletes);
}

int main(void) {
    bus = (DBusConnection *)&state;
    for (tcu = 1; tcu >= -1; tcu -= 2) assert(!rootd_ap_start(bus, &credentials));
    tcu = 0;
    assert(!rootd_ap_start(bus, &(HotspotInfo){"Test", "short"}));
    index_ap = 140;
    assert(!rootd_ap_start(bus, &credentials) && !queries && !deletes);
    index_ap = 0;
    listing = "phy#78\n\tInterface p2p0\n\t\ttype P2P-device\n";
    assert(!rootd_ap_start(bus, &credentials));
    listing = ACTIVE "Interface hotspot0\ntype AP\n";
    assert(!rootd_ap_start(bus, &credentials));
    listing = ACTIVE "phy#80\nInterface wlan2\ntype managed\n";
    assert(!rootd_ap_start(bus, &credentials));
    listing = ACTIVE;
    caps = CHANNELS "* #{ managed } <= 2, total <= 2, #channels <= 1\n"
                    "* #{ AP } <= 2, total <= 2, #channels <= 1\n";
    assert(!rootd_ap_start(bus, &credentials));
    caps = "* 5745 MHz [149] (no IR)\n* 5260 MHz [52] (radar detection)\n* 2412 MHz [1] (disabled)\n" BOTH;
    assert(!rootd_ap_start(bus, &credentials));
    caps = "* 2412 MHz [1] (20.0 dBm)\n" COMBO "1\n";
    assert(!rootd_ap_start(bus, &credentials));
    caps = CHANNELS "* #{ managed, AP } <= 1, total <= 2, #channels <= 1\n";
    assert(!rootd_ap_start(bus, &credentials));
    caps = CHANNELS BOTH;
    overlap = true;
    assert(!rootd_ap_start(bus, &credentials) && !adds);
    overlap = false;
    for (fail = ADD; fail <= DHCP; ++fail) {
        assert(!rootd_ap_start(bus, &credentials));
        clean();
    }
    fail = OK;
    assert(rootd_ap_start(bus, &credentials));
    assert(!rootd_ap_start(bus, &credentials) && rootd_ap_owned() && !rootd_ap_recover());
    assert(!strcmp(address, "192.168.245.1/29") && frequency == 5745);
    Hotspot link = {NAME, "192.168.245.1", 29, 244};
    assert(rootd_ap_matches(&link));
    uint8_t channel = 0;
    assert(rootd_ap_channel(&link, &channel) && channel == 149);
    info_ap = AP_INFO "channel 36 (5180 MHz), width: 80 MHz, center1: 5210 MHz\n";
    assert(rootd_ap_channel(&link, &channel) && channel == 36);
    info_ap = AP_INFO "channel 6 (2437 MHz), width: 20 MHz\n";
    assert(rootd_ap_channel(&link, &channel) && channel == 6);
    const char *bad[] = {NULL, AP_INFO, AP_INFO "channel 0 (5745 MHz)\n",
        AP_INFO "channel 149 (5180 MHz)\n", AP_INFO "channel 405 (5745 MHz)\n",
        "Interface wlan0\nifindex 244\ntype AP\nchannel 149 (5745 MHz)\n",
        "Interface " NAME "\nifindex 245\ntype AP\nchannel 149 (5745 MHz)\n",
        "Interface " NAME "\nifindex 244\ntype managed\nchannel 149 (5745 MHz)\n"};
    for (size_t i = 0; i < sizeof bad / sizeof *bad; ++i) {
        info_ap = bad[i];
        assert(!rootd_ap_channel(&link, &channel) && channel == 6);
    }
    info_ap = AP_INFO "channel 149 (5745 MHz)\n";
    ++link.index;
    assert(!rootd_ap_matches(&link));
    assert(!rootd_ap_channel(&link, &channel));
    HotspotInfo info;
    assert(rootd_ap_info(&info) && !strcmp(info.password, credentials.password));
    for (state = -1; state <= 1; ++state) assert(rootd_ap_enabled(bus) == state);
    assert(rootd_ap_enabled(NULL) == -1);
    fail = DEL;
    assert(!rootd_ap_stop(bus) && rootd_ap_owned() && filter && marker && !dhcp && !rootd_ap_info(&info));
    fail = OK;
    assert(rootd_ap_stop(bus) && rootd_ap_stop(bus));
    clean();
    listing = DEV; // Radio powered, no active station channel.
    caps = CHANNELS "* #{ managed, AP } <= 2, total <= 2, #channels <= 1\n";
    assert(rootd_ap_start(bus, &credentials) && frequency == 5745);
    assert(rootd_ap_stop(bus));
    clean();
    listing = ACTIVE;
    caps = "* 5745 MHz [149] (disabled)\n* 5180 MHz [36] (20.0 dBm)\n" BOTH;
    assert(rootd_ap_start(bus, &credentials) && frequency == 5180);
    index_ap = 245; // The driver replaced the interface. Never delete the replacement.
    assert(!rootd_ap_enabled(bus) && !rootd_ap_stop(bus) && index_ap == 245);
    index_ap = 0;
    ++deletes;
    assert(rootd_ap_stop(bus));
    clean();
    index_ap = 244;
    ++adds;
    marker = 100;
    assert(!rootd_ap_recover() && !recovered);
    marker = 244;
    alias = false;
    assert(!rootd_ap_recover() && !recovered);
    alias = true;
    assert(rootd_ap_recover() && recovered == 1);
    clean();
}
