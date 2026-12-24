#include "rootd_ap_dhcp.h"

#include <arpa/inet.h>
#include <assert.h>
#include <string.h>

#define AP 0xc0a8f701u

static uint8_t in[576], out[576];
static size_t end;

static uint32_t number(const uint8_t *ptr) {
    uint32_t n;
    memcpy(&n, ptr, sizeof n);
    return ntohl(n);
}

static void address(size_t pos, uint32_t ip) {
    uint32_t n = htonl(ip);
    memcpy(in + pos, &n, 4);
}

static void request(uint8_t type, uint8_t mac, uint32_t requested, uint32_t server) {
    memset(in, 0, sizeof in);
    in[0] = in[1] = 1;
    in[2] = 6;
    in[4] = 8;
    in[7] = 1;
    in[10] = 0x80;
    in[28] = 2;
    in[33] = mac;
    address(236, 0x63825363);
    in[240] = 53;
    in[241] = 1;
    in[242] = type;
    end = 243;
    if (requested) {
        in[end++] = 50;
        in[end++] = 4;
        address(end, requested);
        end += 4;
    }
    if (server) {
        in[end++] = 54;
        in[end++] = 4;
        address(end, server);
        end += 4;
    }
    in[end] = 255;
}

static const uint8_t *field(uint8_t code, uint8_t length) {
    for (size_t pos = 240; pos + 1 < sizeof out && out[pos] != 255; pos += out[pos + 1] + 2) {
        assert(pos + out[pos + 1] + 2 <= sizeof out);
        if (out[pos] == code) {
            assert(out[pos + 1] == length);
            return out + pos + 2;
        }
    }
    return NULL;
}

static void check(unsigned t, int type, uint32_t ip) {
    size_t n = rootd_ap_dhcp_test_packet(in, end + 1, number(in + 12), t, out);
    if (!type) {
        assert(!n);
        return;
    }
    assert(n >= 300 && n <= sizeof out && out[0] == 2 && out[1] == 1 && out[2] == 6);
    assert(!memcmp(in + 4, out + 4, 4) && !memcmp(in + 28, out + 28, 6));
    assert(number(out + 16) == ip && number(out + 236) == 0x63825363);
    assert(*field(53, 1) == type && number(field(54, 4)) == AP);
    if (type == 6) {
        assert(!field(51, 4) && !field(1, 4) && !field(3, 4) && !field(6, 8));
    } else {
        assert(number(field(51, 4)) == 180 && number(field(1, 4)) == 0xfffffff8);
        assert(number(field(58, 4)) == 30);
    }
}

int main(void) {
    rootd_ap_dhcp_test_reset();
    request(1, 1, 0, 0);
    check(1, 0, 0);
    rootd_ap_dhcp_policy(false, true); // Other hotspot / not published yet.
    check(1, 0, 0);
    rootd_ap_dhcp_policy(true, false);
    check(1, 2, AP + 1);
    check(2, 2, AP + 1);
    assert(!field(3, 4) && !field(6, 8));
    request(3, 1, AP + 1, AP);
    check(3, 5, AP + 1);
    assert(!field(3, 4) && !field(6, 8));

    // Sharing only changes announcements. The lease stays on the same IP.
    rootd_ap_dhcp_policy(true, true);
    request(3, 1, 0, 0);
    address(12, AP + 1);
    check(90, 5, AP + 1);
    assert(number(field(3, 4)) == AP);
    assert(number(field(6, 8)) == 0x01010101 && number(field(6, 8) + 4) == 0x08080808);
    rootd_ap_dhcp_policy(true, false);
    check(180, 5, AP + 1);
    assert(!field(3, 4) && !field(6, 8));

    // Ignore another server's selection, refuse collisions and invalid hosts.
    request(3, 2, AP + 1, AP + 10);
    check(181, 0, 0);
    request(3, 2, AP + 1, AP);
    check(182, 6, 0);
    request(3, 2, AP, 0);
    check(183, 6, 0);
    request(3, 2, AP + 6, AP);
    check(184, 6, 0);
    request(3, 2, AP + 10, 0);
    check(185, 6, 0);
    request(7, 2, 0, AP);
    address(12, AP + 1);
    check(186, 0, 0);
    request(3, 2, AP + 1, AP);
    check(187, 6, 0);
    request(7, 1, 0, AP);
    address(12, AP + 1);
    check(188, 0, 0);
    request(3, 2, AP + 1, 0);
    check(189, 5, AP + 1);

    // Decline holds a slot briefly. Offers expire before confirmed leases.
    request(4, 2, AP + 1, AP);
    check(190, 0, 0);
    for (int j = 2; j <= 5; ++j) {
        request(1, j, 0, 0);
        check(191, 2, AP + j);
    }
    request(1, 6, 0, 0);
    check(192, 0, 0);
    check(212, 2, AP + 2);
    request(1, 7, AP + 1, 0);
    check(251, 2, AP + 1);
    request(3, 7, AP + 1, AP);
    check(252, 5, AP + 1);
    request(3, 8, AP + 1, AP);
    check(431, 6, 0);
    check(432, 5, AP + 1);

    // Only well-formed local requests are accepted.
    rootd_ap_dhcp_test_reset();
    rootd_ap_dhcp_policy(true, false);
    request(1, 3, 0, 0);
    for (size_t i = 0; i <= end; ++i)
        assert(!rootd_ap_dhcp_test_packet(in, i, 0, 1, out));
    assert(!rootd_ap_dhcp_test_packet(in, end + 1, AP + 1, 1, out));
    in[3] = 1;
    check(1, 0, 0);
    in[3] = 0;
    address(24, AP + 1);
    check(1, 0, 0);
    address(24, 0);
    in[28] = 1;
    check(1, 0, 0);
    in[28] = 2;
    in[243] = 53;
    in[244] = 1;
    in[245] = 1;
    in[end = 246] = 255;
    check(1, 0, 0);
    in[243] = 82;
    check(1, 0, 0);
    in[243] = 61;
    in[244] = 255;
    check(1, 0, 0);
    memset(in + 245, 42, 255);
    in[end = 500] = 255;
    rootd_ap_dhcp_policy(true, true);
    check(1, 2, AP + 1);
    assert(number(field(3, 4)) == AP && number(field(6, 8)) == 0x01010101);
    assert(!memcmp(field(61, 255), in + 245, 255));
    assert(!rootd_ap_dhcp_running());
    rootd_ap_dhcp_stop();
    return 0;
}
