#define _GNU_SOURCE
#include "rootd_ap_config.h"
#include "rootd_ap_dhcp.h"

#include <arpa/inet.h>
#include <errno.h>
#include <net/if.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define MASK UINT32_C(0xfffffff8)
#define COOKIE UINT32_C(0x63825363)
enum { DISCOVER = 1, OFFER, REQUEST, DECLINE, ACK, NAK, RELEASE };
enum { LEASE_SECONDS = 180, RENEW_SECONDS = 30, NCLIENTS = 5, OPTIONS = 240, REPLY = 576 };

enum { PENDING, LOCAL, CELLULAR };
static atomic_int policy;

void rootd_ap_dhcp_policy(bool ready, bool sharing) {
    atomic_store(&policy, !ready ? PENDING : sharing ? CELLULAR : LOCAL);
}

// The AP exclusively owns this /29. .1 is rootd, .2 through .6 are clients.
typedef struct {
    uint8_t mac[6];
    uint64_t until;
} Lease;

typedef struct {
    uint32_t gateway;
    Lease client[NCLIENTS];
} Pool;

static uint32_t read32(const uint8_t *p) {
    uint32_t n;
    memcpy(&n, p, sizeof n);
    return ntohl(n);
}

static void write32(uint8_t *p, uint32_t n) {
    n = htonl(n);
    memcpy(p, &n, sizeof n);
}

static uint8_t *option(uint8_t *p, uint8_t code, uint32_t n) {
    *p++ = code;
    *p++ = 4;
    write32(p, n);
    return p + 4;
}

// Only direct Ethernet clients. No relays, BOOTP, overloaded fields or
// ambiguous options. Expiration is relative to boot and includes suspend.
static size_t answer(Pool *pool, const uint8_t *in, size_t len, uint32_t source,
                     uint64_t now, uint8_t out[REPLY]) {
    int mode = atomic_load(&policy);
    if (mode == PENDING) return 0;
    if (len <= OPTIONS || in[0] != 1 || in[1] != 1 || in[2] != 6 || in[3] ||
        read32(in + 12) != source || read32(in + 16) || read32(in + 20) ||
        read32(in + 24) || read32(in + 236) != COOKIE) return 0;
    const uint8_t *mac = in + 28;
    if ((mac[0] & 1) || !memcmp(mac, (uint8_t[6]){0}, 6)) return 0;

    const uint32_t gateway = pool->gateway;
    if (source && (source <= gateway || source > gateway + NCLIENTS)) return 0;
    uint8_t type = 0;
    uint32_t requested = 0, server = 0;
    const uint8_t *client_id = NULL;
    size_t i = OPTIONS;
    while (i < len && in[i] != 255) {
        uint8_t code = in[i++];
        if (!code) continue;
        if (i == len) return 0;
        size_t n = in[i++];
        if (n > len - i) return 0;
        switch (code) {
        case 53:
            if (type || n != 1 || !in[i]) return 0;
            type = in[i];
            break;
        case 50:
            if (requested || n != 4 || source || !(requested = read32(in + i))) return 0;
            break;
        case 54:
            if (server || n != 4 || (server = read32(in + i)) != gateway) return 0;
            break;
        case 61:
            if (client_id || n < 2) return 0;
            client_id = in + i - 2;
            break;
        case 52:
        case 82:
            return 0;
        }
        i += n;
    }
    if (i == len) return 0;

    uint32_t ip = source ? source : requested;
    int mine = -1, vacant = -1;
    for (int j = 0; j < NCLIENTS; ++j) {
        const Lease *slot = &pool->client[j];
        if (slot->until <= now) {
            if (vacant < 0 || ip == gateway + 1 + j) vacant = j;
        } else if (!memcmp(mac, slot->mac, 6)) mine = j;
    }
    int target = ip > gateway && ip <= gateway + NCLIENTS ? (int)(ip - gateway - 1) : -1;
    uint8_t result;
    if (type == DISCOVER) {
        if (source || server) return 0;
        target = mine >= 0 ? mine : vacant;
        if (target < 0) return 0;
        result = OFFER;
    } else if (type == REQUEST) {
        if (!ip || (source && server)) return 0;
        result = target >= 0 && (mine >= 0 ? target == mine : target == vacant) ? ACK : NAK;
    } else {
        if (server && mine >= 0 && target == mine) {
            if (type == RELEASE && source) pool->client[mine] = (Lease){0};
            if (type == DECLINE && requested) pool->client[mine] = (Lease){.until = now + 60};
        }
        return 0;
    }

    memset(out, 0, REPLY);
    out[0] = 2;
    out[1] = 1;
    out[2] = 6;
    memcpy(out + 4, in + 4, 4); // transaction ID
    out[10] = in[10] & 0x80;
    memcpy(out + 28, mac, 6);
    write32(out + 236, COOKIE);
    uint8_t *p = out + OPTIONS;
    *p++ = 53;
    *p++ = 1;
    *p++ = result;
    p = option(p, 54, gateway);
    if (result != NAK) {
        Lease *slot = &pool->client[target];
        memcpy(slot->mac, mac, 6);
        if (result == ACK) slot->until = now + LEASE_SECONDS;
        else if (slot->until < now + 20) slot->until = now + 20;
        write32(out + 16, gateway + 1 + target);
        p = option(p, 51, LEASE_SECONDS);
        p = option(p, 1, MASK);
        // A short T1 refreshes the route without dropping a local CarPlay session.
        p = option(p, 58, RENEW_SECONDS);
        if (mode == CELLULAR) {
            p = option(p, 3, gateway);
            *p++ = 6;
            *p++ = 8;
            write32(p, ntohl(inet_addr(ROOTD_AP_DNS1)));
            write32(p + 4, ntohl(inet_addr(ROOTD_AP_DNS2)));
            p += 8;
        }
    }
    if (client_id) {
        size_t n = 2u + client_id[1];
        memcpy(p, client_id, n);
        p += n;
    }
    *p++ = 255;
    return p < out + 300 ? 300 : (size_t)(p - out);
}

static int fd = -1;
static unsigned index_ap;
static Pool pool;
static pthread_t worker;
static atomic_bool running;

static bool same_ap(void) {
    struct ifreq req = {.ifr_name = ROOTD_AP_NAME};
    if (ioctl(fd, SIOCGIFINDEX, &req) || (unsigned)req.ifr_ifindex != index_ap ||
        ioctl(fd, SIOCGIFFLAGS, &req) || !(req.ifr_flags & IFF_UP)) return false;
    for (int i = 0; i < 2; ++i) {
        if (ioctl(fd, i ? SIOCGIFNETMASK : SIOCGIFADDR, &req)) return false;
        struct sockaddr_in addr;
        memcpy(&addr, &req.ifr_addr, sizeof addr);
        if (addr.sin_family != AF_INET || ntohl(addr.sin_addr.s_addr) != (i ? MASK : pool.gateway))
            return false;
    }
    return true;
}

static bool serve_packet(void) {
    struct sockaddr_in peer = {0};
    uint8_t in[1472], out[REPLY];
    union { struct cmsghdr align; char data[CMSG_SPACE(sizeof(struct in_pktinfo))]; } control;
    struct iovec vec = {in, sizeof in};
    struct msghdr msg = {.msg_name = &peer, .msg_namelen = sizeof peer, .msg_iov = &vec,
                         .msg_iovlen = 1, .msg_control = control.data, .msg_controllen = sizeof control};
    ssize_t n = recvmsg(fd, &msg, 0);
    if (n < 0) return errno == EAGAIN || errno == EINTR;
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    if (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC) || peer.sin_family != AF_INET ||
        peer.sin_port != htons(68) || !c || c->cmsg_level != IPPROTO_IP ||
        c->cmsg_type != IP_PKTINFO || c->cmsg_len != CMSG_LEN(sizeof(struct in_pktinfo))) return true;
    struct in_pktinfo pkt;
    memcpy(&pkt, CMSG_DATA(c), sizeof pkt);
    if ((unsigned)pkt.ipi_ifindex != index_ap || !same_ap()) return false;
    uint32_t dest = ntohl(pkt.ipi_addr.s_addr);
    if (dest != INADDR_BROADCAST && dest != pool.gateway && dest != (pool.gateway | ~MASK)) return true;
    struct timespec now;
    if (clock_gettime(CLOCK_BOOTTIME, &now)) return false;
    size_t bytes = answer(&pool, in, (size_t)n, ntohl(peer.sin_addr.s_addr), now.tv_sec, out);
    if (!bytes) return true;
    // Renewals already have a routable client address. Broadcast initial
    // replies and NAKs, which cannot rely on the client's old lease.
    if (!peer.sin_addr.s_addr || out[OPTIONS + 2] == NAK)
        peer.sin_addr.s_addr = htonl(INADDR_BROADCAST);
    vec = (struct iovec){out, bytes};
    pkt.ipi_spec_dst.s_addr = htonl(pool.gateway);
    pkt.ipi_addr.s_addr = 0;
    memcpy(CMSG_DATA(c), &pkt, sizeof pkt);
    return sendmsg(fd, &msg, MSG_NOSIGNAL) == (ssize_t)bytes ||
           errno == EAGAIN || errno == EINTR || errno == ENOBUFS;
}

static void *serve(void *unused) {
    (void)unused;
    while (atomic_load(&running)) {
        // Leave early DISCOVER packets queued until the first policy sync.
        if (atomic_load(&policy) == PENDING) {
            poll(NULL, 0, 100);
            continue;
        }
        struct pollfd p = {fd, POLLIN, 0};
        int rc = poll(&p, 1, 200);
        if (!rc || (rc < 0 && errno == EINTR)) continue;
        if (rc < 0 || !(p.revents & POLLIN) || !atomic_load(&running) || !serve_packet()) break;
    }
    atomic_store(&running, false);
    return NULL;
}

bool rootd_ap_dhcp_running(void) {
    return atomic_load(&running) && same_ap();
}

void rootd_ap_dhcp_stop(void) {
    rootd_ap_dhcp_policy(false, false);
    if (fd < 0) return;
    atomic_store(&running, false);
    pthread_join(worker, NULL);
    close(fd);
    fd = -1;
    memset(&pool, 0, sizeof pool);
}

bool rootd_ap_dhcp_start(const char *ifname, unsigned ifindex, const char *ip) {
    struct in_addr addr;
    if (!ifname || strcmp(ifname, ROOTD_AP_NAME) || !ifindex || !ip || inet_pton(AF_INET, ip, &addr) != 1)
        return false;
    uint32_t gateway = ntohl(addr.s_addr);
    if ((gateway & 255) != 1 || (gateway >> 24 != 10 && gateway >> 20 != 0xac1 &&
                                gateway >> 16 != 0xc0a8)) return false;
    if (fd >= 0)
        return ifindex == index_ap && gateway == pool.gateway && rootd_ap_dhcp_running();
    rootd_ap_dhcp_policy(false, false);
    fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) return false;
    pool.gateway = gateway;
    index_ap = ifindex;
    struct sockaddr_in local = {.sin_family = AF_INET, .sin_port = htons(67)};
    int one = 1;
    if (!same_ap() || setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, ROOTD_AP_NAME, sizeof ROOTD_AP_NAME) ||
        setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &one, sizeof one) ||
        setsockopt(fd, IPPROTO_IP, IP_PKTINFO, &one, sizeof one) ||
        bind(fd, (struct sockaddr *)&local, sizeof local)) goto fail;
    atomic_store(&running, true);
    if (!pthread_create(&worker, NULL, serve, NULL)) return true;
    atomic_store(&running, false);
fail:
    close(fd);
    fd = -1;
    return false;
}

#ifdef ROOTD_AP_DHCP_TEST
void rootd_ap_dhcp_test_reset(void) {
    rootd_ap_dhcp_policy(false, false);
    pool = (Pool){.gateway = 0xc0a8f701};
}

size_t rootd_ap_dhcp_test_packet(const uint8_t *packet, size_t len, uint32_t source,
                                 uint64_t now, uint8_t reply[REPLY]) {
    return answer(&pool, packet, len, source, now, reply);
}
#endif
