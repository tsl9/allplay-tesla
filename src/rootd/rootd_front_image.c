#define _GNU_SOURCE
#include "rootd_front_image.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static uint16_t le16(const uint8_t *b) {
    return b[0] | ((uint16_t)b[1] << 8);
}

static uint32_t le32(const uint8_t *b) {
    return le16(b) | ((uint32_t)le16(b + 2) << 16);
}

// Stock aliases are often absolute symlinks. Only read regular files inside
// the firmware tree, and only the metadata prefix of each little-endian TLV.
static bool header(const char *root, const char *dir, const char *name,
                   uint8_t type, uint8_t *data, size_t length) {
    char path[PATH_MAX], target[PATH_MAX];
    int n = snprintf(path, sizeof path, "%s/%s", dir, name);
    size_t base = strlen(root);
    struct stat st;
    if (n < 0 || (size_t)n >= sizeof path || !realpath(path, target) ||
        strncmp(root, target, base) || target[base] != '/' ||
        lstat(target, &st) || !S_ISREG(st.st_mode)) return false;
    int fd = open(target, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY);
    if (fd < 0) return false;
    bool ok = !fstat(fd, &st) && S_ISREG(st.st_mode) && st.st_size > (off_t)length &&
              read(fd, data, length) == (ssize_t)length &&
              data[0] == type && (le32(data) >> 8) == st.st_size - 4;
    close(fd);
    return ok;
}

typedef struct {
    char generation[2];
    uint8_t patch[36], nvm[4];
} Candidate;

static bool valid_id(uint16_t value) {
    return value != 0 && value != UINT16_MAX;
}

static bool scan(const char *root, const char *dir, const char *nvm_suffix, Candidate *chosen) {
    DIR *d = opendir(dir);
    if (!d) return false;
    bool ok = false;
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(d);
        if (!entry) {
            ok = errno == 0;
            break;
        }
        // Require the transport's unversioned alias. Files for other boards and
        // historical _v* images can coexist in the same directory.
        const char *name = entry->d_name;
        if (strncmp(name, "gnnv", 4) || strspn(name + 4, "0123456789") != 2 ||
            strcmp(name + 6, nvm_suffix)) continue;
        Candidate next;
        memcpy(next.generation, name + 4, 2);
        char patch[] = "gnbtfw00.tlv";
        memcpy(patch + 6, next.generation, 2);
        if (!header(root, dir, name, 2, next.nvm, sizeof next.nvm) ||
            !header(root, dir, patch, 1, next.patch, sizeof next.patch)) break;
        // The GN type-1 body starts with 32 bytes of patch metadata.
        uint32_t size = le32(next.patch + 4), payload = le32(next.patch + 8);
        if (size != (le32(next.patch) >> 8) - 32 || !payload || payload > size) break;
        if (chosen->generation[0] && memcmp(chosen, &next, sizeof next)) break;
        *chosen = next;
    }
    closedir(d);
    return ok;
}

static bool read_image(const char *firmware_dir, const char *nvm_suffix, FrontImage *out) {
    if (!out) return false;
    *out = (FrontImage){0};
    Candidate chosen = {0};
    char root[PATH_MAX], qca[PATH_MAX];
    if (!firmware_dir || !*firmware_dir || !realpath(firmware_dir, root) ||
        !scan(root, root, nvm_suffix, &chosen)) return false;
    int n = snprintf(qca, sizeof qca, "%s/qca", root);
    if (n < 0 || (size_t)n >= sizeof qca) return false;
    struct stat st;
    if (lstat(qca, &st) == 0) {
        if (!S_ISDIR(st.st_mode) || !scan(root, qca, nvm_suffix, &chosen)) return false;
    } else if (errno != ENOENT) return false;
    if (!chosen.generation[0]) return false;
    FrontImage image = {le16(chosen.patch + 16), le16(chosen.patch + 18), le16(chosen.patch + 20)};
    if (!valid_id(image.product) || !valid_id(image.rom) || !valid_id(image.patch)) return false;
    *out = image;
    return true;
}

bool rootd_front_image(const char *firmware_dir, FrontImage *out) {
    return read_image(firmware_dir, "_tcu.bin", out);
}

bool rootd_front_uart_image(const char *firmware_dir, FrontImage *out) {
    return read_image(firmware_dir, ".bin", out);
}
