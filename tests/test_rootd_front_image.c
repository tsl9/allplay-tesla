#define _GNU_SOURCE
#include "rootd_front_image.h"

#include <assert.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

// Synthetic GN headers for small, empty payloads. No firmware is needed.
static uint8_t patch[44] = {1, 40, 0, 0, 8, 0, 0, 0, 6, 0, 0, 0, 1, 0, 3, 0,
                            0x12, 0x00, 0x00, 0x02, 0x41, 0x4d};
static const uint8_t nvm[20] = {2, 16};

static void put(const char *path, const uint8_t *data, size_t size) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0600);
    assert(fd >= 0 && write(fd, data, size) == (ssize_t)size);
    assert(close(fd) == 0);
}

static void unknown(void) {
    FrontImage image = {1, 1, 1};
    assert(!rootd_front_image(".", &image));
    assert(!image.product && !image.rom && !image.patch);
}

static void uart_unknown(void) {
    FrontImage image = {1, 1, 1};
    assert(!rootd_front_uart_image(".", &image));
    assert(!image.product && !image.rom && !image.patch);
}

int main(void) {
    char tmp[] = "/tmp/front-image-XXXXXX", absolute[PATH_MAX];
    assert(mkdtemp(tmp) && !chdir(tmp));
    FrontImage image;
    assert(!rootd_front_image(".", NULL) && !rootd_front_image(NULL, &image));
    assert(!rootd_front_uart_image(".", NULL) && !rootd_front_uart_image(NULL, &image));
    assert(!rootd_front_image("missing", &image));
    unknown();
    put("gnbtfw20_v1.tlv", patch, sizeof patch);
    put("gnnv20_tcu_v1.bin", nvm, sizeof nvm);
    put("gnnv20.bin", nvm, sizeof nvm);
    unknown();
    uart_unknown(); // only a versioned patch exists
    assert(realpath("gnbtfw20_v1.tlv", absolute));
    assert(!symlink(absolute, "gnbtfw20.tlv"));
    unknown();
    assert(rootd_front_uart_image(".", &image));
    assert(image.product == 0x12 && image.rom == 0x200 && image.patch == 0x4d41);
    assert(!symlink("gnnv20_tcu_v1.bin", "gnnv20_tcu.bin"));
    assert(rootd_front_image(".", &image));
    assert(image.product == 0x12 && image.rom == 0x200 && image.patch == 0x4d41);
    assert(!rename("gnnv20.bin", "gnnv20_v1.bin"));
    uart_unknown(); // TCU alias and historical UART NVM cannot supply the direct UART
    assert(!symlink("gnnv20_v1.bin", "gnnv20.bin"));
    assert(rootd_front_uart_image(".", &image) && image.patch == 0x4d41);

    assert(!mkdir("qca", 0700));
    put("qca/gnbtfw20.tlv", patch, sizeof patch);
    put("qca/gnnv20_tcu.bin", nvm, sizeof nvm);
    assert(rootd_front_image(".", &image));
    patch[20] = 0x43;
    put("qca/gnbtfw20.tlv", patch, sizeof patch);
    unknown(); // conflicting duplicate
    assert(rootd_front_uart_image(".", &image) && image.patch == 0x4d41);
    put("qca/gnnv20.bin", nvm, sizeof nvm);
    uart_unknown(); // both directories now declare conflicting UART targets
    assert(!unlink("gnnv20.bin"));
    assert(rootd_front_uart_image(".", &image) && image.patch == 0x4d43);
    assert(!unlink("gnbtfw20.tlv") && !unlink("gnnv20_tcu.bin"));
    assert(rootd_front_image(".", &image) && image.patch == 0x4d43);
    put("gnbtfw31.tlv", patch, sizeof patch);
    put("gnnv31_tcu.bin", nvm, sizeof nvm);
    unknown(); // ambiguous generation even with the same header
    assert(rootd_front_uart_image(".", &image) && image.patch == 0x4d43);
    put("gnnv31.bin", nvm, sizeof nvm);
    uart_unknown();
    assert(!unlink("qca/gnnv20.bin"));
    assert(rootd_front_uart_image(".", &image));
    put("gnnv31.bin", nvm, sizeof nvm - 1);
    uart_unknown();
    assert(!unlink("gnnv31.bin"));
    assert(!unlink("qca/gnbtfw20.tlv") && !unlink("qca/gnnv20_tcu.bin") && !rmdir("qca"));
    patch[16] = 0x78;
    patch[17] = 0x56;
    patch[18] = 0x34;
    patch[19] = 0x12;
    put("gnbtfw31.tlv", patch, sizeof patch);
    assert(rootd_front_image(".", &image));
    assert(image.product == 0x5678 && image.rom == 0x1234 && image.patch == 0x4d43);
    assert(!rename("gnnv31_tcu.bin", "gnnv30_tcu.bin"));
    unknown(); // a patch from a different generation cannot supply the TCU
    assert(!rename("gnnv30_tcu.bin", "gnnv31_tcu.bin"));

    const size_t bad_sizes[] = {0, 4, 24, 36, sizeof patch - 1};
    for (size_t i = 0; i < sizeof bad_sizes / sizeof *bad_sizes; ++i) {
        put("gnbtfw31.tlv", patch, bad_sizes[i]);
        unknown();
    }
    const uint8_t offsets[] = {0, 1, 4, 8, 16, 18, 20};
    for (size_t i = 0; i < sizeof offsets; ++i) {
        uint8_t bad[sizeof patch];
        memcpy(bad, patch, sizeof bad);
        memset(bad + offsets[i], 0, 2);
        put("gnbtfw31.tlv", bad, sizeof bad);
        unknown();
    }
    put("gnbtfw31.tlv", patch, sizeof patch);
    put("gnnv31_tcu.bin", nvm, sizeof nvm - 1);
    unknown();
    put("gnnv31_tcu.bin", patch, sizeof patch);
    unknown();
    assert(!unlink("gnnv31_tcu.bin") && !mkfifo("gnnv31_tcu.bin", 0600));
    unknown();
    assert(!unlink("gnnv31_tcu.bin") && !symlink("missing", "gnnv31_tcu.bin"));
    unknown();
    assert(!unlink("gnnv31_tcu.bin") && !unlink("gnbtfw31.tlv"));
    assert(!unlink("gnbtfw20_v1.tlv") && !unlink("gnnv20_tcu_v1.bin") && !unlink("gnnv20_v1.bin"));
    assert(!chdir("/") && !rmdir(tmp));
    return 0;
}
