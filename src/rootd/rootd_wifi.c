#define _GNU_SOURCE
#include "rootd_wifi.h"

#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <linux/genetlink.h>
#include <linux/if_vlan.h>
#include <linux/nl80211.h>
#include <linux/sockios.h>
#include <net/if.h>
#include <netpacket/packet.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <unistd.h>

static int present(const char *path) {
    struct stat st;
    if (!stat(path, &st)) return 1;
    return errno == ENOENT ? 0 : -1;
}

// The 200.11 TCU exports two VLANs on eth0. wifi-power-tcu creates the
// station on 21 and wifi-sap-power creates the hotspot on 22.
static int tcu_ap(int fd, const char *name) {
    struct vlan_ioctl_args v = {.cmd = GET_VLAN_VID_CMD};
    strcpy(v.device1, name);
    if (ioctl(fd, SIOCGIFVLAN, &v)) return errno == EINVAL ? 0 : -1;
    if (v.u.VID != 22) return 0;
    v.cmd = GET_VLAN_REALDEV_NAME_CMD;
    if (ioctl(fd, SIOCGIFVLAN, &v)) return -1;
    return !strcmp(v.u.device2, "eth0");
}

#ifdef ROOTD_WIFI_TEST
extern int local_ap(unsigned index);
#else
// Single-object generic netlink queries, avoiding a dependency on iw or
// legacy wireless extensions. Both requests use one aligned attribute.
static bool query(int fd, uint16_t family, uint8_t command, uint16_t key,
                  const void *data, size_t length, uint16_t want, void *out, size_t size) {
    struct {
        struct nlmsghdr header;
        struct genlmsghdr gen;
        struct nlattr attr;
        char bytes[GENL_NAMSIZ];
    } req = {
        .header = {.nlmsg_len = NLMSG_LENGTH(GENL_HDRLEN + NLA_HDRLEN + length),
                   .nlmsg_type = family, .nlmsg_flags = NLM_F_REQUEST, .nlmsg_seq = command},
        .gen = {.cmd = command, .version = 1},
        .attr = {.nla_type = key, .nla_len = NLA_HDRLEN + length}
    };
    if (length > sizeof req.bytes) return false;
    memcpy(req.bytes, data, length);
    struct sockaddr_nl kernel = {.nl_family = AF_NETLINK};
    if (sendto(fd, &req, req.header.nlmsg_len, 0, (struct sockaddr *)&kernel,
               sizeof kernel) != (ssize_t)req.header.nlmsg_len) return false;
    union { struct nlmsghdr header; char bytes[8192]; } reply;
    socklen_t len = sizeof kernel;
    ssize_t n = recvfrom(fd, &reply, sizeof reply, MSG_TRUNC, (struct sockaddr *)&kernel, &len);
    if (n < 0 || n > (ssize_t)sizeof reply || kernel.nl_pid || !NLMSG_OK(&reply.header, n) ||
        reply.header.nlmsg_type != family || reply.header.nlmsg_seq != command) return false;
    size_t pos = NLMSG_LENGTH(GENL_HDRLEN);
    while (pos + NLA_HDRLEN <= reply.header.nlmsg_len) {
        struct nlattr attr;
        memcpy(&attr, reply.bytes + pos, sizeof attr);
        if (attr.nla_len < NLA_HDRLEN || pos + attr.nla_len > reply.header.nlmsg_len) return false;
        if (attr.nla_type == want && attr.nla_len == NLA_HDRLEN + size) {
            memcpy(out, reply.bytes + pos + NLA_HDRLEN, size);
            return true;
        }
        pos += NLA_ALIGN(attr.nla_len);
    }
    return false;
}

static int local_ap(unsigned index) {
    int fd = socket(AF_NETLINK, SOCK_DGRAM | SOCK_CLOEXEC, NETLINK_GENERIC);
    if (fd < 0) return -1;
    struct timeval timeout = {.tv_usec = 150000};
    uint16_t family;
    uint32_t mode;
    bool ok = !setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof timeout) &&
              query(fd, GENL_ID_CTRL, CTRL_CMD_GETFAMILY, CTRL_ATTR_FAMILY_NAME,
                    "nl80211", sizeof "nl80211", CTRL_ATTR_FAMILY_ID, &family, sizeof family) &&
              query(fd, family, NL80211_CMD_GET_INTERFACE, NL80211_ATTR_IFINDEX,
                    &index, sizeof index, NL80211_ATTR_IFTYPE, &mode, sizeof mode);
    close(fd);
    return ok ? mode == NL80211_IFTYPE_AP : -1;
}
#endif

static bool usable(const struct ifaddrs *p, int family) {
    return p->ifa_addr && p->ifa_addr->sa_family == family && p->ifa_name &&
           strlen(p->ifa_name) < IFNAMSIZ && (p->ifa_flags & IFF_UP) &&
           !(p->ifa_flags & (IFF_LOOPBACK | IFF_POINTOPOINT));
}

static int address_on(const struct ifaddrs *list, const struct ifaddrs *link, Hotspot *out) {
    Hotspot candidate = {.index = ((const struct sockaddr_ll *)link->ifa_addr)->sll_ifindex};
    strcpy(candidate.ifname, link->ifa_name);
    for (const struct ifaddrs *p = list; p; p = p->ifa_next) {
        if (!usable(p, AF_INET) || strcmp(p->ifa_name, link->ifa_name) || !p->ifa_netmask ||
            p->ifa_netmask->sa_family != AF_INET) continue;
        uint32_t mask = ntohl(((const struct sockaddr_in *)p->ifa_netmask)->sin_addr.s_addr);
        if ((~mask & (~mask + 1u)) != 0) continue;
        candidate.prefix = __builtin_popcount(mask);
        const struct in_addr *ip = &((const struct sockaddr_in *)p->ifa_addr)->sin_addr;
        if (!inet_ntop(AF_INET, ip, candidate.ip, sizeof candidate.ip) || !hotspot_valid(&candidate))
            continue;
        if (out->index && !hotspot_equal(out, &candidate)) return -1;
        *out = candidate;
    }
    return out->index != 0;
}

// ConnMan can assign the address to a bridge. Follow only a confirmed AP's
// bridge membership, never a default route, station address or arbitrary bridge.
static int discover(const struct ifaddrs *list, int fd, bool tcu, int *hardware, Hotspot *out) {
    const struct ifaddrs *ap = NULL;
    char path[96];
    for (const struct ifaddrs *p = list; p; p = p->ifa_next) {
        if (!p->ifa_addr || p->ifa_addr->sa_family != AF_PACKET || !p->ifa_name) continue;
        if (!tcu) {
            snprintf(path, sizeof path, "/sys/class/net/%s/phy80211", p->ifa_name);
            int wifi = present(path);
            if (wifi < 0) return -1;
            if (!wifi) continue;
            *hardware = 1;
            if (!out) return 0; // A disabled hotspot only needs a hardware check.
        }
        if (!usable(p, AF_PACKET)) continue;
        int match = tcu ? tcu_ap(fd, p->ifa_name)
                        : local_ap(((const struct sockaddr_ll *)p->ifa_addr)->sll_ifindex);
        if (match < 0 || (match && ap)) return -1;
        if (match) ap = p;
    }
    if (!ap) return 0;
    if (tcu) return address_on(list, ap, out);
    snprintf(path, sizeof path, "/sys/class/net/%s/master", ap->ifa_name);
    int slave = present(path);
    if (slave < 0) return -1;
    if (!slave) return address_on(list, ap, out);
    for (const struct ifaddrs *p = list; p; p = p->ifa_next) {
        if (!usable(p, AF_PACKET)) continue;
        snprintf(path, sizeof path, "/sys/class/net/%s/brif/%s", p->ifa_name, ap->ifa_name);
        int member = present(path);
        if (member < 0) return -1;
        if (member) return address_on(list, p, out);
    }
    return 0;
}

int rootd_wifi_tcu(void) {
    int tcu = present("/sys/bus/platform/devices/TCU0001:00");
    if (!tcu && present("/sys/bus/platform/devices") != 1) return -1;
    return tcu;
}

WifiDevice rootd_wifi_probe(int enabled, long long now_ms, Hotspot *out) {
    static long long deadline;
    *out = (Hotspot){0};
    if (enabled != 1) deadline = 0;
    if (enabled < 0) return WIFI_UNKNOWN;
    int tcu = rootd_wifi_tcu();
    if (tcu < 0) return WIFI_UNKNOWN;
    int hardware = tcu;
    if (!tcu) {
        // The board can unload its Wi-Fi driver when powered off. The power
        // scripts leave the module marker after successfully detecting it.
        int qca = present("/sys/devices/platform/QCA6595:00");
        int module = present("/var/lib/wifi-bt-module-name");
        hardware = qca == 1 || module == 1 ? 1 : (qca || module ? -1 : 0);
    }
    if (!enabled && hardware == 1) return WIFI_STANDBY;
    struct ifaddrs *list;
    if (getifaddrs(&list)) return WIFI_UNKNOWN;
    int fd = tcu ? socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0) : -1;
    Hotspot found = {0};
    int result = tcu && fd < 0 ? -1 : discover(list, fd, tcu, &hardware, enabled ? &found : NULL);
    if (fd >= 0) close(fd);
    freeifaddrs(list);
    if (!enabled)
        return hardware == 1 ? WIFI_STANDBY : (hardware < 0 || result < 0 ? WIFI_UNKNOWN : WIFI_MISSING);
    if (result != 0) {
        deadline = 0;
        if (result < 0) return WIFI_UNKNOWN;
        *out = found;
        return WIFI_READY;
    }
    if (!deadline) deadline = now_ms + 15000;
    if (now_ms < deadline) return WIFI_STARTING;
    return hardware == 1 ? WIFI_NO_LINK : (hardware < 0 ? WIFI_UNKNOWN : WIFI_MISSING);
}
