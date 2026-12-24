#pragma once

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct {
    uint16_t product, rom, patch;
} FrontImage;

// Read one unambiguous firmware pair under firmware_dir or qca/. Both
// transports can share a patch but require their own matching NVM alias.
// The installed patch is an expectation, not proof of the running version.
bool rootd_front_image(const char *firmware_dir, FrontImage *out);      // gnnvNN_tcu.bin
bool rootd_front_uart_image(const char *firmware_dir, FrontImage *out); // gnnvNN.bin

#ifdef __cplusplus
}
#endif
