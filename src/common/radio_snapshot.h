#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <sys/types.h>

#define BLUETOOTH_SNAPSHOT_PATH "/run/allplay-rootd.bluetooth"
// QtCar reads its own volatile app directory under the factory profile.
#define WIFI_RESUME_PATH "/usr/tesla/UI/apps/AllPlayView/wifi.resume"
enum { RADIO_SNAPSHOT_MAX = 1024 };

#ifdef __cplusplus
extern "C" {
#endif
// One live writer per file. A NULL line releases the lock and removes the file.
bool radio_publish(int *held_fd, const char *path, const char *line, size_t size, gid_t group);
bool radio_read_at(int dirfd, const char *path, char *line, size_t capacity, uid_t owner);
bool radio_read(const char *path, char *line, size_t capacity, uid_t owner);
#ifdef __cplusplus
}
#endif
