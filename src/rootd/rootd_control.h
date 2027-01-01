#pragma once

#include <stdbool.h>
#include <sys/types.h>
#include "rootd_devices.h"

typedef struct {
    char id[DEVICE_ID_SIZE];
    bool forget;
    char adapter[18];
} DeviceCommand;

typedef enum { PAIR_NONE, PAIR_DISCOVER, PAIR_SELECT, PAIR_CANCEL } PairAction;
typedef struct {
    PairAction action;
    char adapter[18], id[DEVICE_ID_SIZE];
} PairCommand;

#ifdef __cplusplus
extern "C" {
#endif

// Invoked only on the reader thread, never from a radio callback.
// confirmed is true only for a fresh ready message from the live receiver.
typedef void (*InputPeersTick)(const char *receiver_path, uid_t user, pid_t live_receiver,
                               bool confirmed);
// Main-thread lifecycle. The caller owns fd and enables SO_PASSCRED before
// binding it. Poll and read the returned eventfd before taking commands.
int rootd_control_start(int fd, uid_t uid, const char *receiver_path, const char *view_path,
                        InputPeersTick tick);
// Main thread only. The caller holds the daemon lock, owns the socket path
// in a trusted directory and closes both listener and accepted descriptors.
int rootd_control_info_listen(const char *path, gid_t group);
// Only the configured viewer UID and executable may receive a reply.
int rootd_control_info_accept(int listener);
// For the private receiver channel, started and joined within control's lifetime.
// Retain the peer to verify the sender of the one permitted follow-up packet.
struct ucred;
int rootd_control_receiver_accept(int listener, struct ucred *peer);
bool rootd_control_device(DeviceCommand *command);
bool rootd_control_pair(PairCommand *out);
// Each switch retains only its latest request. -1 means no new request.
int rootd_control_take(bool bluetooth);
// Advanced switches wake the consumer without pausing radio reconnection.
int rootd_control_take_va_block(void);
int rootd_control_take_sim_share(void);
unsigned rootd_control_pending(void); // bit 0 Bluetooth, bit 1 hotspot
bool rootd_control_phone_pending(void);
void rootd_control_stop(void);

#ifdef __cplusplus
}
#endif
