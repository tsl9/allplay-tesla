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
#define INTEL_COMBO "\tvalid interface combinations:\n" \
                    "\t\t * #{ AP } <= 2, #{ managed } <= 2, #{ P2P-client, P2P-GO } <= 2, " \
                    "#{ P2P-device } <= 1, #{ IBSS } <= 1,\n" \
                    "\t\t   total <= 4, #channels <= 2\n"
#define UPPER_5GHZ "* 5765 MHz [153] (33.0 dBm)\n* 5785 MHz [157] (33.0 dBm)\n" \
                   "* 5805 MHz [161] (33.0 dBm)\n* 5825 MHz [165] (33.0 dBm)\n"
static const char *listing = ACTIVE, *caps = CHANNELS BOTH;
static const char *expected_phy = "phy78";
#define AP_INFO "Interface " NAME "\n\tifindex 244\n\ttype AP\n\twiphy 78\n"
#define WL_CHANNEL(n) "No scan in progress.\ncurrent mac channel\t" n "\ntarget channel\t" n "\n"
static const char *info_ap = AP_INFO "\tchannel 149 (5745 MHz), width: 20 MHz, center1: 5745 MHz\n";
static const char *wl_channel = WL_CHANNEL("149");
static const char *info_after_wl;
static unsigned wl_queries;
static bool bcm, lose_alias_on_query;
static enum { NO_CLEANUP, LINK_DOWN, AP_TYPE } cleanup;
static HotspotInfo credentials = {"TestAP", "test-pass"};
static DBusConnection *bus;
static int tcu, state = 1;
static unsigned index_ap, marker, adds, deletes, frequency, recovered, queries, route_queries;
static int missing_errno = ENXIO;
#define ASSOCIATED "Connected to 02:00:00:00:00:01 (on wlan0)\n"
#define LINK_6 ASSOCIATED "\tSSID: simulated\n\tfreq: 2437.0\n\tRX: 16 bytes (1 packets)\n"
#define LINK_149 ASSOCIATED "\tfreq: 5745\n"
static const char *station_link = "Not connected.\n";
static unsigned link_checks, profile_starts;
static bool associated_during_setup;
static bool alias, filter, profile, dhcp, overlap;
static char address[20];
static enum { OK, ADD, ALIAS, MARK, RADIO, IPV6, FILTER, UP, ADDR, PROFILE, DHCP, DEL,
              DOWN, RETYPE, REPLACED } fail;

int rootd_wifi_tcu(void) { return tcu; }
bool bcm4359(void) { return bcm; }
unsigned __wrap_if_nametoindex(const char *name) {
    assert(!strcmp(name, NAME));
    if (!index_ap) errno = missing_errno;
    return index_ap;
}
bool radio_matches(const char *phy, const char *name) {
    assert(!strcmp(phy, expected_phy) && !strcmp(name, "wlan0"));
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

int wifi_bcm_channel(char *out, size_t cap) {
    assert(marked(marker));
    ++wl_queries;
    if (!wl_channel) return 1;
    assert(strlen(wl_channel) < cap);
    strcpy(out, wl_channel);
    if (lose_alias_on_query) alias = false;
    if (info_after_wl) info_ap = info_after_wl;
    return 0;
}

int wifi_exec(const char *const a[], char *out, size_t cap) {
    if (out) {
        ++queries;
        bool dev = !strcmp(a[0], "dev");
        if (dev && a[1]) {
            if (!strcmp(a[1], "wlan0")) {
                assert(!strcmp(a[2], "link") && !a[3]);
                ++link_checks;
                if (!station_link) return 1;
                const char *state = associated_during_setup && index_ap ? LINK_149 : station_link;
                assert(strlen(state) < cap);
                strcpy(out, state);
                return 0;
            }
            assert(!strcmp(a[1], NAME) && !strcmp(a[2], "info") && !a[3]);
            if (!info_ap) return 1;
            assert(strlen(info_ap) < cap);
            strcpy(out, info_ap);
            return 0;
        }
        assert(dev ? !a[1] : !strcmp(a[0], "phy") && !strcmp(a[1], expected_phy) && !strcmp(a[2], "info"));
        assert(strlen(dev ? listing : caps) < cap);
        strcpy(out, dev ? listing : caps);
    } else if (!strcmp(a[0], "phy")) {
        assert(!index_ap && !strcmp(a[1], expected_phy) && !strcmp(a[2], "interface") &&
               !strcmp(a[3], "add") && !strcmp(a[4], NAME) && !strcmp(a[5], "type") &&
               !strcmp(a[6], bcm ? "managed" : "__ap") && !a[7]);
        if (fail == ADD) return 1;
        index_ap = 244;
        ++adds;
    } else {
        assert(!strcmp(a[0], "dev") && !strcmp(a[1], NAME));
        assert(index_ap == 244 && !dhcp && !profile);
        if (!strcmp(a[2], "set")) {
            assert(cleanup == LINK_DOWN && !strcmp(a[3], "type") && !strcmp(a[4], "__ap") && !a[5]);
            if (fail == RETYPE) return 1;
            cleanup = AP_TYPE;
            return 0;
        }
        assert(!strcmp(a[2], "del") && !a[3]);
        assert(cleanup == (bcm ? AP_TYPE : NO_CLEANUP));
        if (fail == DEL) return 1;
        cleanup = NO_CLEANUP;
        ++deletes;
        index_ap = 0;
        alias = false;
    }
    return 0;
}
int route_exec(const char *const a[], char *out, size_t cap) {
    if (out) {
        ++route_queries;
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
        } else if (!strcmp(a[4], "down")) {
            assert(bcm && !a[5] && index_ap == 244 && !dhcp && !profile);
            assert(marked(marker) || fail == ALIAS || fail == MARK);
            if (fail == DOWN) return 1;
            cleanup = LINK_DOWN;
            if (fail == REPLACED) index_ap = 245;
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
    ++profile_starts;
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

static void check_plan(void) {
    RootdApPlan plan;
    assert(!rootd_ap_plan(NULL));
    for (tcu = 1; tcu >= -1; tcu -= 2) assert(!rootd_ap_plan(&plan));
    tcu = 0;
    missing_errno = EIO;
    assert(!rootd_ap_plan(&plan) && !queries);
    missing_errno = ENXIO;
    expected_phy = "phy26";
    listing = "phy#26\n\tInterface wlan0\n\t\ttype managed\n";
    caps = CHANNELS UPPER_5GHZ INTEL_COMBO;
    assert(rootd_ap_plan(&plan));
    assert(!strcmp(plan.phy, expected_phy) && !strcmp(plan.station, "wlan0"));
    assert(!plan.station_frequency && plan.frequency == 5745);
    caps = CHANNELS "* 2437 MHz [6] (20.0 dBm)\n" UPPER_5GHZ INTEL_COMBO;
    station_link = LINK_6;
    assert(rootd_ap_plan(&plan) && plan.station_frequency == 2437 && plan.frequency == 2437);
    station_link = LINK_149;
    assert(rootd_ap_plan(&plan) && plan.station_frequency == 5745 && plan.frequency == 5745);
    const char *bad[] = {
        NULL, "", "Not connected.\n\tfreq: 2437\n", "freq: 2437\n",
        "Connected to 02:00:00:00:00:01 (on wlan1)\n\tfreq: 2437.0\n",
        ASSOCIATED "\tSSID: freq: 2437\n", ASSOCIATED "\tfreq: 2437.5\n",
        ASSOCIATED "\tfreq: 2437.A\n", ASSOCIATED "\tfreq: 2437.0 extra\n",
        ASSOCIATED "\tfreq: 2437.0\n\tfreq: 2437\n", LINK_6 LINK_149,
        ASSOCIATED "\tfreq: 2437.0\nNot connected.\n", ASSOCIATED "\tfreq: 2499\n",
    };
    for (size_t i = 0; i < sizeof bad / sizeof *bad; ++i) {
        station_link = bad[i];
        assert(!rootd_ap_plan(&plan) && !plan.frequency && !plan.station_frequency);
    }
    station_link = LINK_6;
    caps = CHANNELS "* 2437 MHz [6] (no IR)\n" INTEL_COMBO;
    assert(!rootd_ap_plan(&plan));
    // Keep an existing station on its working primary channel, even on 2.4 GHz.
    listing = "phy#26\nInterface wlan0\ntype managed\nchannel 1 (2412 MHz), width: 20 MHz\n";
    assert(rootd_ap_plan(&plan) && plan.station_frequency == 2412 && plan.frequency == 2412);
    caps = "* 2412 MHz [1] (no IR)\n" UPPER_5GHZ INTEL_COMBO;
    assert(!rootd_ap_plan(&plan));
    caps = "* 2412 MHz [1] (no IR)\n" UPPER_5GHZ COMBO "1\n";
    assert(!rootd_ap_plan(&plan));
    assert(!plan.phy[0] && !plan.station[0] && !plan.station_frequency && !plan.frequency);
    caps = "* 5745 MHz [153] (33.0 dBm)\n" INTEL_COMBO;
    assert(!rootd_ap_plan(&plan));
    assert(!adds && !deletes && !route_queries);
    clean();
    expected_phy = "phy78";
    listing = ACTIVE;
    station_link = LINK_149;
    caps = CHANNELS BOTH;
}

static void check_associated(void) {
    listing = DEV; // Intel iw dev has no channel even with an active station.
    caps = CHANNELS "* 2437 MHz [6] (20.0 dBm)\n" INTEL_COMBO;
    unsigned previous_adds = adds, previous_starts = profile_starts;
    station_link = ASSOCIATED;
    assert(!rootd_ap_start(bus, &credentials) && adds == previous_adds);
    station_link = LINK_6;
    assert(!rootd_ap_start_24ghz(bus, &credentials) && adds == previous_adds);
    associated_during_setup = true;
    assert(!rootd_ap_start(bus, &credentials));
    assert(adds == previous_adds + 1 && profile_starts == previous_starts);
    clean();
    associated_during_setup = false;
    assert(rootd_ap_start(bus, &credentials) && frequency == 2437);
    assert(rootd_ap_stop(bus));
    clean();
}

static void check_24ghz(void) {
    unsigned previous_checks = link_checks;
    unsigned previous_adds = adds, previous_starts = profile_starts;
    caps = CHANNELS "* 2437 MHz [6] (20.0 dBm)\n* 2462 MHz [11] (20.0 dBm)\n" INTEL_COMBO;
    listing = ACTIVE;
    station_link = "Not connected.\n";
    assert(!rootd_ap_start_24ghz(bus, &credentials));
    listing = DEV "channel 6 (2437 MHz)\n";
    assert(!rootd_ap_start_24ghz(bus, &credentials) && link_checks == previous_checks);
    listing = DEV;
    station_link = NULL;
    assert(!rootd_ap_start_24ghz(bus, &credentials));
    station_link = "Connected\n";
    assert(!rootd_ap_start_24ghz(bus, &credentials) && adds == previous_adds);
    station_link = "Not connected.\n";
    associated_during_setup = true;
    assert(!rootd_ap_start_24ghz(bus, &credentials));
    assert(adds == previous_adds + 1 && profile_starts == previous_starts);
    clean();
    associated_during_setup = false;
    assert(rootd_ap_start_24ghz(bus, &credentials) && frequency == 2437);
    assert(rootd_ap_stop(bus));
    caps = CHANNELS "* 2437 MHz [6] (no IR)\n" INTEL_COMBO;
    assert(rootd_ap_start_24ghz(bus, &credentials) && frequency == 2412);
    assert(rootd_ap_stop(bus));
    caps = UPPER_5GHZ "* 2437 MHz [6] (disabled)\n" INTEL_COMBO;
    assert(!rootd_ap_start_24ghz(bus, &credentials));
    assert(profile_starts == previous_starts + 2);
    clean();
}

static void check_bcm_channel(void) {
    Hotspot link = {NAME, "192.168.245.1", 29, 244};
    uint8_t channel = 0;
    // An explicit iw channel takes precedence. Invalid reports must not fall back.
    info_ap = AP_INFO "channel 6 (2437 MHz)\n";
    assert(rootd_ap_channel(&link, &channel) && channel == 6);
    const char *bad_info[] = {
        NULL, AP_INFO "channel 0 (5745 MHz)\n", AP_INFO "channel 149 (5180 MHz)\n",
        AP_INFO "channel 37 (5185 MHz)\n", AP_INFO "channel 149 (5745garbage\n",
        AP_INFO "channel 149 (5745 MHz\n", AP_INFO "channel 149 (5745 MHz)bad\n",
        AP_INFO "channel invalid\n", AP_INFO "channel 149 (5745 MHz)\nchannel 149 (5745 MHz)\n",
        "Interface wlan0\nifindex 244\ntype AP\n",
        "Interface " NAME "\nifindex 245\ntype AP\n",
        "Interface " NAME "\nifindex 244\ntype managed\n",
    };
    for (size_t i = 0; i < sizeof bad_info / sizeof *bad_info; ++i) {
        info_ap = bad_info[i];
        assert(!rootd_ap_channel(&link, &channel) && channel == 6);
    }
    info_ap = AP_INFO;
    alias = false;
    assert(!rootd_ap_channel(&link, &channel) && channel == 6);
    alias = true;
    assert(!wl_queries);
    assert(rootd_ap_channel(&link, &channel) && channel == 149 && wl_queries == 1);
    wl_channel = WL_CHANNEL("6");
    assert(rootd_ap_channel(&link, &channel) && channel == 6 && wl_queries == 2);
    const char *bad_wl[] = {
        NULL, "", "No scan in progress.\n", "current mac channel\t149\n", "target channel\t149\n",
        "current mac channel\t149\ntarget channel\t153\n",
        WL_CHANNEL("149") "target channel\t149\n", WL_CHANNEL("149") "current mac channel\t149\n",
        WL_CHANNEL("0"), WL_CHANNEL("14"), WL_CHANNEL("37"), WL_CHANNEL("166"),
        WL_CHANNEL("405"), WL_CHANNEL("149x"),
    };
    for (size_t i = 0; i < sizeof bad_wl / sizeof *bad_wl; ++i) {
        wl_channel = bad_wl[i];
        assert(!rootd_ap_channel(&link, &channel) && channel == 6);
    }
    wl_channel = WL_CHANNEL("149");
    lose_alias_on_query = true;
    assert(!rootd_ap_channel(&link, &channel) && channel == 6 && !alias);
    lose_alias_on_query = false;
    alias = true;

    // The driver can change mode and keep both the alias and the ifindex.
    const char *changed[] = {
        "Interface " NAME "\nifindex 244\ntype managed\n",
        "Interface " NAME "\nifindex 245\ntype AP\n",
        AP_INFO "channel 36 (5180 MHz)\n",
    };
    for (size_t i = 0; i < sizeof changed / sizeof *changed; ++i) {
        info_ap = AP_INFO;
        info_after_wl = changed[i];
        assert(!rootd_ap_channel(&link, &channel) && channel == 6);
    }
    info_ap = AP_INFO;
    info_after_wl = AP_INFO "channel 149 (5745 MHz), width: 80 MHz, center1: 5775 MHz\n";
    assert(rootd_ap_channel(&link, &channel) && channel == 149);
    info_after_wl = NULL;
}

static void check_bcm4359(void) {
    bcm = true;
    listing = ACTIVE;
    caps = CHANNELS BOTH;
    station_link = LINK_149;
    assert(rootd_ap_start(bus, &credentials));
    check_bcm_channel();
    assert(rootd_ap_stop(bus));
    clean();

    // A managed virtual interface must also be retired on partial setup.
    const int setup_errors[] = {ALIAS, MARK, PROFILE};
    for (size_t i = 0; i < sizeof setup_errors / sizeof *setup_errors; ++i) {
        fail = setup_errors[i];
        assert(!rootd_ap_start(bus, &credentials));
        clean();
    }
    // Keep the ownership marker and filter until cleanup is confirmed.
    const int stop_errors[] = {DOWN, RETYPE, REPLACED};
    for (size_t i = 0; i < sizeof stop_errors / sizeof *stop_errors; ++i) {
        fail = OK;
        assert(rootd_ap_start(bus, &credentials));
        fail = stop_errors[i];
        assert(!rootd_ap_stop(bus) && rootd_ap_owned() && filter && marker == 244);
        assert(!dhcp && !profile);
        if (fail == REPLACED) {
            assert(index_ap == 245 && cleanup == LINK_DOWN);
            index_ap = 0; // The replacement disappeared independently.
            cleanup = NO_CLEANUP;
            ++deletes;
        } else {
            assert(index_ap == 244 && cleanup == (fail == DOWN ? NO_CLEANUP : LINK_DOWN));
        }
        fail = OK;
        assert(rootd_ap_stop(bus));
        clean();
    }
    unsigned recoveries = recovered;
    index_ap = marker = 244;
    ++adds;
    alias = false;
    assert(!rootd_ap_recover() && cleanup == NO_CLEANUP);
    alias = true;
    assert(rootd_ap_recover() && recovered == recoveries + 1);
    clean();
    bcm = false;
}

int main(void) {
    bus = (DBusConnection *)&state;
    for (tcu = 1; tcu >= -1; tcu -= 2) assert(!rootd_ap_start(bus, &credentials));
    tcu = 0;
    assert(!rootd_ap_start(bus, &(HotspotInfo){"Test", "short"}));
    index_ap = 140;
    assert(!rootd_ap_start(bus, &credentials) && !queries && !deletes);
    index_ap = 0;
    check_plan();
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
    info_ap = AP_INFO "channel 165 (5825 MHz), width: 20 MHz, center1: 5825 MHz\n";
    assert(rootd_ap_channel(&link, &channel) && channel == 165);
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
    // A later hardware probe cannot turn a native AP into a managed one.
    bcm = true;
    info_ap = AP_INFO;
    assert(!rootd_ap_channel(&link, &channel) && !wl_queries);
    bcm = false;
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
    station_link = "Not connected.\n";
    caps = "* 2412 MHz [1] (20.0 dBm)\n* 5745 MHz [149] (no IR)\n" UPPER_5GHZ INTEL_COMBO;
    assert(rootd_ap_start(bus, &credentials) && frequency == 5765);
    assert(rootd_ap_stop(bus));
    clean();
    caps = CHANNELS "* #{ managed, AP } <= 2, total <= 2, #channels <= 1\n";
    assert(rootd_ap_start(bus, &credentials) && frequency == 5745);
    assert(rootd_ap_stop(bus));
    clean();
    listing = ACTIVE;
    caps = "* 5745 MHz [149] (disabled)\n* 5180 MHz [36] (20.0 dBm)\n" BOTH;
    assert(!rootd_ap_start(bus, &credentials));
    listing = DEV;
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
    check_associated();
    check_24ghz();
    check_bcm4359();
}
