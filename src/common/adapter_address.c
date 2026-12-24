#define _GNU_SOURCE
#include "adapter_address.h"
#include "radio_snapshot.h"

#include <string.h>
#include <unistd.h>

bool allplay_normalize_address(const char *value, char out[18]) {
    if (!out) return false;
    size_t n = value ? strnlen(value, 18) : 0;
    char mac[18];
    if (n != 12 && n != 17) goto invalid;
    if (n == 17 && value[2] != ':' && value[2] != '-') goto invalid;
    for (size_t i = 0, j = 0; i < 17; ++i) {
        if (i % 3 == 2) {
            if (n == 17 && value[j++] != value[2]) goto invalid;
            mac[i] = ':';
        } else {
            char c = value[j++];
            if (c >= 'a' && c <= 'f') c -= 'a' - 'A';
            if (!strchr("0123456789ABCDEF", c)) goto invalid;
            mac[i] = c;
        }
    }
    mac[17] = 0;
    if (!strcmp(mac, "00:00:00:00:00:00") || !strcmp(mac, "FF:FF:FF:FF:FF:FF")) goto invalid;
    memcpy(out, mac, sizeof mac);
    return true;
invalid:
    out[0] = 0;
    return false;
}

bool allplay_same_adapter(const AllplayAdapter *a, const AllplayAdapter *b) {
    return a && b && a->index == b->index && a->role == b->role &&
           a->native_bcm == b->native_bcm && a->direct_qca == b->direct_qca &&
           !strcmp(a->path, b->path) && !strcmp(a->address, b->address) &&
           !strcmp(a->owner, b->owner);
}

bool allplay_publish_address(const char *path, const char *address, gid_t group) {
    static int published = -1;
    char line[18];
    if (!allplay_normalize_address(address, line))
        return radio_publish(&published, path, NULL, 0, group) && !address;
    line[17] = '\n';
    return radio_publish(&published, path, line, sizeof line, group);
}

bool allplay_read_address(const char *path, char out[18]) {
    if (!out) return false;
    out[0] = 0;
#ifdef ALLPLAY_ADAPTER_TEST
    const uid_t owner = geteuid();
#else
    const uid_t owner = 0;
#endif
    char line[18], mac[18];
    if (!radio_read(path, line, sizeof line, owner) || strlen(line) != 17 ||
        !allplay_normalize_address(line, mac) || strcmp(line, mac)) return false;
    memcpy(out, mac, sizeof mac);
    return true;
}
