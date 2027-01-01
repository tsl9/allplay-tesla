// Simulate the firmware's policy routing and iptables. No network privileges.
#ifndef ROOTD_SIM_SHARE_TEST
#error "Use only with the simulated network commands"
#endif
#define _GNU_SOURCE
#include "rootd_sim_share.h"
#include "rootd_net.h"
#include "rootd_wifi.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define JOURNAL "sim-share.rules"
static const Hotspot ap = {"wlan1", "192.168.22.2", 24, 11};
static const Hotspot bridge = {"br-ap", "10.9.8.33", 27, 42};
static const Hotspot board = {"allplayap0", "192.168.245.1", 29, 244};
static const char cellular_path[] = "1.1.1.1 from 192.168.245.2 via 192.168.20.1 dev eth0.2 table cellular\n"
                                    "    cache iif allplayap0\n";
static const char *path;
static unsigned lookups;
static const char good_route[] = "default via 192.168.20.1 dev eth0.2 \n";
static const char *route = good_route;
static bool cell, forward_enabled = true;
static unsigned queries, writes;
static int fail_add = -1, fail_del = -1;
enum { LOOKUP, MASQ, IN, OUT, COUNT };
static char rules[COUNT][1024];

static int platform;
static const char usage[] =
    "usage:\n\t hostapd <cli <cmd>|start|stop|start-tether|stop-tether|is-beaconing|internet <0|1>>\nerror -1\n";
static const char *help = usage;
static char calls[64], fail_cmd, timeout_cmd;
static size_t call_count;

int rootd_wifi_tcu(void) { return platform; }

int tcu_hostapd_exec(const char *const args[], char *output, size_t cap) {
    assert(platform == 1 && output);
    char cmd;
    if (!strcmp(args[0], "help") && !args[1]) cmd = '?';
    else if (!strcmp(args[0], "start-tether") && !args[1]) cmd = 'S';
    else if (!strcmp(args[0], "stop-tether") && !args[1]) cmd = 'X';
    else {
        assert(!strcmp(args[0], "internet") && args[1] && !args[2]);
        assert(!strcmp(args[1], "1") || !strcmp(args[1], "0"));
        cmd = args[1][0];
    }
    if (cmd != '?') assert(!access(JOURNAL, F_OK));
    assert(call_count + 1 < sizeof calls);
    calls[call_count++] = cmd;
    calls[call_count] = 0;
    if (cmd == timeout_cmd) return 124;
    const char *reply = cmd == '?' ? help : cmd == fail_cmd ? "error -1\n" : "ok\n";
    assert(strlen(reply) < cap);
    strcpy(output, reply);
    return 0;
}

static void expect_calls(const char *expected) {
    assert(!strcmp(calls, expected));
    call_count = 0;
    calls[0] = 0;
}

bool cell_up(void) { return cell; }
bool forwarding(const char *dev) {
    assert(!strcmp(dev, "eth0.2") || !strcmp(dev, "wlan1") || !strcmp(dev, "br-ap") ||
           !strcmp(dev, board.ifname));
    return forward_enabled;
}

static unsigned mask(void) {
    unsigned m = 0;
    for (unsigned i = 0; i < COUNT; ++i)
        if (rules[i][0]) m |= 1u << i;
    return m;
}

static int change(int part, const char *op, const char *text) {
    bool found = !strcmp(rules[part], text);
    if (!strcmp(op, "-C")) return !found;
    ++writes;
    if (!strcmp(op, "-A")) {
        assert(!rules[part][0] && !access(JOURNAL, F_OK));
        if (fail_add == part) return 2;
        assert(strlen(text) < sizeof rules[part]);
        strcpy(rules[part], text);
        return 0;
    }
    assert(!strcmp(op, "-D"));
    if (fail_del == part) return 2;
    if (!found) return 1;
    rules[part][0] = 0;
    return 0;
}

int route_exec(const char *const a[], char *out, size_t cap) {
    ++queries;
    if (!strcmp(a[0], "route")) {
        if (!strcmp(a[1], "get")) {
            assert(!strcmp(a[2], "1.1.1.1") && !strcmp(a[3], "from") &&
                   !strcmp(a[4], "192.168.245.2") && !strcmp(a[5], "iif") &&
                   !strcmp(a[6], board.ifname) && !a[7]);
            assert(strstr(rules[LOOKUP], "from 192.168.245.0/29 iif allplayap0 lookup cellular"));
            ++lookups;
            if (!path) return 2;
            assert(strlen(path) < cap);
            strcpy(out, path);
            return 0;
        }
        assert(!strcmp(a[1], "show") && !strcmp(a[2], "table") && !strcmp(a[3], "cellular") &&
               !strcmp(a[4], "default") && !a[5]);
        if (!route) return 2;
        assert(strlen(route) < cap);
        strcpy(out, route);
        return 0;
    }
    assert(!strcmp(a[0], "rule") && !strcmp(a[2], "pref") && !strcmp(a[3], "18220"));
    if (!strcmp(a[1], "show")) {
        assert(!a[4] && strlen(rules[LOOKUP]) < cap);
        strcpy(out, rules[LOOKUP]);
        return 0;
    }
    assert(!strcmp(a[4], "from") && !strcmp(a[6], "iif") && !strcmp(a[8], "lookup") &&
           !strcmp(a[9], "cellular") && !a[10]);
    char line[128];
    snprintf(line, sizeof line, "18220:\tfrom %s iif %s lookup cellular\n", a[5], a[7]);
    assert(!strcmp(a[1], "add") || !strcmp(a[1], "del"));
    return change(LOOKUP, !strcmp(a[1], "add") ? "-A" : "-D", line);
}

int firewall_exec(const char *const a[], char *output, size_t cap) {
    ++queries;
    assert(!output && !cap);
    bool nat = !strcmp(a[0], "-t");
    if (nat) {
        assert(!strcmp(a[1], "nat"));
        a += 2;
    }
    assert(!strcmp(a[1], nat ? "POSTROUTING" : "FORWARD"));
    char line[1024] = {0};
    for (size_t i = 1; a[i]; ++i) {
        assert(strlen(line) + 2 + strlen(a[i]) <= sizeof line);
        strcat(line, " ");
        strcat(line, a[i]);
    }
    int part = nat ? MASQ : strstr(line, " -i eth0.2 ") ? IN : OUT;
    return change(part, a[0], line);
}

static void check_active(void) {
    assert(mask() == 15);
    assert(strstr(rules[LOOKUP], "from 192.168.22.0/24 iif wlan1 lookup cellular"));
    assert(strstr(rules[MASQ], "-s 192.168.22.0/24 -o eth0.2") &&
           strstr(rules[MASQ], "! --src-range 192.168.22.2-192.168.22.2 -j MASQUERADE"));
    assert(strstr(rules[IN], "-i eth0.2 -o wlan1 -d 192.168.22.0/24") &&
           strstr(rules[IN], "--ctstate ESTABLISHED,RELATED -j ACCEPT"));
    assert(strstr(rules[OUT], "-i wlan1 -o eth0.2 -s 192.168.22.0/24") &&
           strstr(rules[OUT], "! --dst-range 192.168.0.0-192.168.255.255") &&
           strstr(rules[OUT], "! --dst-range 10.0.0.0-10.255.255.255") &&
           strstr(rules[OUT], "! --dst-range 172.16.0.0-172.31.255.255") &&
           strstr(rules[OUT], "-j ACCEPT"));
}

static void check_tcu_recovery(void) {
    // A daemon exits after both commands. Its successor starts with sharing off.
    pid_t pid = fork();
    assert(pid >= 0);
    if (!pid) {
        platform = 1;
        cell = true;
        assert(rootd_sim_share_sync(true, &ap, 1) == SIM_SHARE_ACTIVE);
        expect_calls("?S1");
        _exit(0);
    }
    int status;
    assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && !WEXITSTATUS(status));
    pid = fork();
    assert(pid >= 0);
    if (!pid) {
        platform = 1;
        assert(rootd_sim_share_sync(false, NULL, 2) == SIM_SHARE_OFF);
        expect_calls("0X");
        assert(access(JOURNAL, F_OK) && !queries && !writes);
        _exit(0);
    }
    assert(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && !WEXITSTATUS(status));
}

static void check_tcu(long long t) {
    unsigned before = writes;
    platform = -1;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
    platform = 1;
    forward_enabled = false; // The TCU never forwards through the MCU.
    assert(rootd_sim_share_sync(false, &ap, ++t) == SIM_SHARE_OFF);
    assert(rootd_sim_share_sync(true, &board, ++t) == SIM_SHARE_ERROR);
    cell = false;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_WAIT_CELL);
    expect_calls("");
    cell = true;
    help = "usage: hostapd <start|stop>\nerror -1\n";
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
    expect_calls("?");
    assert(access(JOURNAL, F_OK));
    help = usage;
    timeout_cmd = 'S';
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
    expect_calls("?SX");
    timeout_cmd = 0;
    fail_cmd = '1';
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
    expect_calls("?S10X");
    assert(access(JOURNAL, F_OK));
    fail_cmd = 0;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE);
    assert(rootd_sim_share_sync(true, &ap, t += 30000) == SIM_SHARE_ACTIVE);
    expect_calls("?S1");
    Hotspot replacement = ap;
    ++replacement.index;
    assert(rootd_sim_share_sync(true, &replacement, ++t) == SIM_SHARE_ACTIVE);
    expect_calls("0X?S1");
    cell = false;
    assert(rootd_sim_share_sync(true, &replacement, ++t) == SIM_SHARE_WAIT_CELL);
    expect_calls("0X");
    cell = true;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE);
    fail_cmd = '0';
    assert(rootd_sim_share_sync(true, NULL, ++t) == SIM_SHARE_ERROR);
    expect_calls("?S10X");
    assert(!access(JOURNAL, F_OK));
    fail_cmd = 0;
    assert(rootd_sim_share_sync(true, NULL, ++t) == SIM_SHARE_WAIT_AP);
    expect_calls("0");
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE);
    timeout_cmd = 'X';
    assert(rootd_sim_share_sync(false, &ap, ++t) == SIM_SHARE_ERROR);
    expect_calls("?S10X");
    assert(!access(JOURNAL, F_OK));
    timeout_cmd = 0;
    assert(rootd_sim_share_sync(false, NULL, ++t) == SIM_SHARE_OFF);
    expect_calls("X");
    assert(writes == before && !mask() && access(JOURNAL, F_OK));
}

int main(void) {
    char dir[] = "/tmp/sim-share-XXXXXX";
    assert(mkdtemp(dir) && !chdir(dir));
    check_tcu_recovery();
    long long t = 0;
    // A previous daemon left its rule behind. Don't touch a foreign route.
    strcpy(rules[LOOKUP], "unrelated rule\n");
    FILE *f = fopen(JOURNAL, "we");
    assert(f && !fchmod(fileno(f), 0600));
    assert(fputs("v1 11 wlan1 192.168.22.2 24 2\n", f) >= 0 && !fclose(f));
    strcpy(rules[MASQ], " POSTROUTING -s 192.168.22.0/24 -o eth0.2 -m iprange ! --src-range "
                        "192.168.22.2-192.168.22.2 -j MASQUERADE");
    assert(rootd_sim_share_sync(false, NULL, ++t) == SIM_SHARE_OFF);
    assert(mask() == 1 && writes == 1 && access(JOURNAL, F_OK));
    queries = writes = 0;
    assert(rootd_sim_share_sync(false, &ap, ++t) == SIM_SHARE_OFF);
    assert(rootd_sim_share_sync(true, NULL, ++t) == SIM_SHARE_WAIT_AP);
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_WAIT_CELL);
    assert(!queries && !writes);
    cell = true;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
    assert(mask() == 1 && !writes);
    rules[LOOKUP][0] = 0;
    const char *bad_routes[] = {NULL, "", "default via 192.168.20.1 dev wlan0\n",
        "default via 192.168.20.1 dev eth0.20\n", "default via 192.168.20.1 dev eth0.2 linkdown\n",
        "default via 192.168.20.1 dev eth0.2\ndefault dev wlan0\n"};
    for (size_t i = 0; i < sizeof bad_routes / sizeof *bad_routes; ++i) {
        route = bad_routes[i];
        assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_WAIT_CELL);
    }
    route = good_route;
    forward_enabled = false;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
    forward_enabled = true;
    Hotspot invalid[] = {{"eth0.2", "192.168.22.2", 24, 11}, {"wlan1", "192.168.20.3", 24, 11},
        {"bad;name", "192.168.22.2", 24, 11}, {"wlan1", "192.168.90.42", 24, 11},
        {"wlan1", "192.168.20.130", 25, 11}, {"wlan1", "192.168.90.250", 28, 11},
        {"wlan1", "192.168.22.2", 16, 11}, {"wlan1", "1.2.3.4", 24, 11}};
    for (size_t i = 0; i < sizeof invalid / sizeof *invalid; ++i)
        assert(rootd_sim_share_sync(true, &invalid[i], ++t) == SIM_SHARE_ERROR);
    assert(!writes);
    for (fail_add = LOOKUP; fail_add < COUNT; ++fail_add) {
        assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ERROR);
        assert(!mask() && access(JOURNAL, F_OK));
    }
    fail_add = -1;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE);
    check_active();
    unsigned prior = writes;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE && writes == prior);
    rules[OUT][0] = 0;
    assert(rootd_sim_share_sync(true, &ap, t += 20000) == SIM_SHARE_ACTIVE);
    assert(writes == prior + 1);
    check_active();
    char existing[1024];
    strcpy(existing, rules[IN]);
    assert(rootd_sim_share_sync(true, &bridge, ++t) == SIM_SHARE_ACTIVE);
    assert(strstr(rules[LOOKUP], "from 10.9.8.32/27 iif br-ap lookup cellular"));
    assert(strstr(rules[OUT], "-i br-ap -o eth0.2 -s 10.9.8.32/27"));
    cell = false;
    assert(rootd_sim_share_sync(true, &bridge, ++t) == SIM_SHARE_WAIT_CELL && !mask());
    cell = true;
    strcpy(rules[IN], existing);
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE);
    check_active();
    assert(rootd_sim_share_sync(true, NULL, ++t) == SIM_SHARE_WAIT_AP);
    assert(mask() == 4 && !strcmp(rules[IN], existing));
    rules[IN][0] = 0;
    assert(rootd_sim_share_sync(true, &ap, ++t) == SIM_SHARE_ACTIVE);
    fail_del = MASQ;
    assert(rootd_sim_share_sync(false, &ap, ++t) == SIM_SHARE_ERROR);
    assert(mask() == 2 && !access(JOURNAL, F_OK));
    fail_del = -1;
    assert(rootd_sim_share_sync(false, NULL, ++t) == SIM_SHARE_OFF && !mask());
    // Only the independent AP needs an additional forwarded route check.
    assert(!lookups);
    const char *wrong_paths[] = {NULL, "1.1.1.1 via 172.20.10.1 dev wlan0\n",
        "1.1.1.1 via 192.168.20.1 dev eth0.20\n", "1.1.1.1 via 192.168.20.1 dev eth0.2 linkdown\n"};
    for (size_t i = 0; i < sizeof wrong_paths / sizeof *wrong_paths; ++i) {
        path = wrong_paths[i];
        prior = writes;
        assert(rootd_sim_share_sync(true, &board, ++t) == SIM_SHARE_ERROR);
        assert(!mask() && writes == prior + 2 && access(JOURNAL, F_OK)); // add/delete rule only
    }
    path = cellular_path;
    assert(rootd_sim_share_sync(true, &board, ++t) == SIM_SHARE_ACTIVE && mask() == 15);
    assert(strstr(rules[MASQ], "-s 192.168.245.0/29 -o eth0.2") &&
           strstr(rules[MASQ], "! --src-range 192.168.245.1-192.168.245.1"));
    assert(strstr(rules[IN], "-i eth0.2 -o allplayap0 -d 192.168.245.0/29"));
    assert(strstr(rules[OUT], "-i allplayap0 -o eth0.2 -s 192.168.245.0/29"));
    path = wrong_paths[1];
    assert(rootd_sim_share_sync(true, &board, t += 16000) == SIM_SHARE_ERROR && !mask());
    path = cellular_path;
    assert(rootd_sim_share_sync(true, &board, ++t) == SIM_SHARE_ACTIVE);
    cell = false;
    assert(rootd_sim_share_sync(true, &board, ++t) == SIM_SHARE_WAIT_CELL && !mask());
    cell = true;
    assert(rootd_sim_share_sync(true, &board, ++t) == SIM_SHARE_ACTIVE);
    assert(rootd_sim_share_sync(false, &board, ++t) == SIM_SHARE_OFF && !mask());
    check_tcu(t);
    assert(!chdir("/") && !rmdir(dir));
    puts("PASS SIM sharing scope, rollback, replacement, recovery and loss of uplink");
    return 0;
}
