// Drain heartbeats independently of slow Bluetooth/ConnMan operations. Only
// the main thread applies switch changes or publishes actual switch states.
#define _GNU_SOURCE
#include "rootd_control.h"
#include "rootd_iap2.h"
#include "rootd_reconnect.h"

#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static int input, wake = -1, cancel = -1;
static pthread_t reader;
static uid_t viewer;
static char *receiver_path, *view_path;
static pthread_mutex_t device_lock = PTHREAD_MUTEX_INITIALIZER;
static DeviceCommand device;
static PairCommand pairing;
static time_t device_expires, pair_expires, va_expires, share_expires;
static int va_block = -1, sim_share = -1;
enum { COMMAND_SECONDS = 6 };
static pid_t current;
static time_t last_heartbeat;
static int input_ready;
static InputPeersTick input_tick;
static time_t seconds_now(void);
static atomic_int bluetooth = -1, hotspot = -1;
static atomic_bool stopping;

static bool is_program(pid_t pid, const char *program) {
    char path[64];
    struct stat expected, sender;
    snprintf(path, sizeof path, "/proc/%ld/exe", (long)pid);
    return pid > 0 && !stat(program, &expected) && !stat(path, &sender) &&
           expected.st_ino == sender.st_ino && expected.st_dev == sender.st_dev;
}

int rootd_control_info_listen(const char *path, gid_t group) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    if (!path || path[0] != '/' || group == (gid_t)-1) { errno = EINVAL; return -1; }
    if (strlen(path) >= sizeof addr.sun_path) { errno = ENAMETOOLONG; return -1; }
    strcpy(addr.sun_path, path);

    // The daemon lock excludes a live predecessor. Only replace our own
    // stale socket, never a symlink or unrelated file.
    struct stat st;
    if (!lstat(path, &st)) {
        if (!S_ISSOCK(st.st_mode) || st.st_uid != geteuid()) { errno = EEXIST; return -1; }
        if (unlink(path)) return -1;
    } else if (errno != ENOENT) return -1;

    int fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    // Set permissions before listen without changing the daemon's shared umask.
    bool bound = !bind(fd, (struct sockaddr *)&addr, sizeof addr);
    if (bound && !chown(path, (uid_t)-1, group) && !chmod(path, 0660) && !listen(fd, 4))
        return fd;
    int err = errno;
    close(fd);
    if (bound) unlink(path);
    errno = err;
    return -1;
}

static int accept_program(int listener, const char *path, struct ucred *peer) {
    int fd = accept4(listener, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
    if (fd < 0) return -1;
    socklen_t len = sizeof *peer;
    if (wake >= 0 && viewer != (uid_t)-1 &&
        !getsockopt(fd, SOL_SOCKET, SO_PEERCRED, peer, &len) && len == sizeof *peer &&
        peer->uid == viewer && is_program(peer->pid, path)) return fd;
    close(fd);
    errno = EACCES;
    return -1;
}

int rootd_control_info_accept(int listener) {
    struct ucred peer;
    return accept_program(listener, view_path, &peer);
}

int rootd_control_receiver_accept(int listener, struct ucred *peer) {
    if (!peer) { errno = EINVAL; return -1; }
    return accept_program(listener, receiver_path, peer);
}

static void heartbeat(const char *line, pid_t pid, bool *confirmed) {
    if (pid <= 0) return;
    if (!strcmp(line, "rx stopped")) {
        // The sender may already have exited. Never clear a newer receiver.
        if (current == pid) {
            current = 0;
            input_ready = -1;
            rootd_iap2_receiver(RX_STOPPED);
        }
        return;
    }
    if (!strcmp(line, "rx inputs ready") || !strcmp(line, "rx inputs waiting")) {
        // The link report cannot create a session or extend its lease.
        if (current != pid || seconds_now() - last_heartbeat >= 6 ||
            !is_program(pid, receiver_path)) return;
        int value = !strcmp(line, "rx inputs ready");
        *confirmed = value;
        if (input_ready != value) {
            input_ready = value;
            fprintf(stderr, "allplay-rootd: vehicle inputs %s\n",
                    value ? "two-way link ready" : "waiting for verified round trip");
        }
        return;
    }
    int state = !strcmp(line, "rx active") ? RX_ACTIVE :
                !strcmp(line, "rx connecting") ? RX_CONNECTING :
                !strcmp(line, "rx idle") ? RX_IDLE : RX_STOPPED;
    if (state == RX_STOPPED) return;
    if (!is_program(pid, receiver_path) || atomic_load(&stopping)) return;
    if (current != pid) input_ready = -1;
    current = pid;
    last_heartbeat = seconds_now();
    rootd_iap2_receiver(state);
}

static void notify(int fd) {
    while (eventfd_write(fd, 1) < 0 && errno == EINTR) {}
}

static time_t seconds_now(void) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return now.tv_sec;
}

bool rootd_control_device(DeviceCommand *command) {
    pthread_mutex_lock(&device_lock);
    bool valid = device.id[0] && seconds_now() < device_expires;
    if (valid) *command = device;
    device.id[0] = 0;
    pthread_mutex_unlock(&device_lock);
    return valid;
}

bool rootd_control_pair(PairCommand *out) {
    if (!out) return false;
    pthread_mutex_lock(&device_lock);
    bool valid = pairing.action != PAIR_NONE && seconds_now() < pair_expires;
    *out = valid ? pairing : (PairCommand){0};
    pairing = (PairCommand){0};
    pthread_mutex_unlock(&device_lock);
    return valid;
}

static void request_pair(PairAction action, char *adapter, pid_t pid) {
    PairCommand next = {.action = action};
    if (action == PAIR_SELECT) {
        char *id = strchr(adapter, ' ');
        if (!id) return;
        *id++ = 0;
        if (!device_id_valid(id)) return;
        strcpy(next.id, id);
    }
    if (!device_adapter_valid(adapter) || !is_program(pid, view_path)) return;
    strcpy(next.adapter, adapter);

    pthread_mutex_lock(&device_lock);
    time_t now = seconds_now();
    // A second tap cannot retarget a pending selection. Only the matching
    // controller's cancellation can supersede a live request.
    if (pairing.action == PAIR_NONE || now >= pair_expires ||
        (action == PAIR_CANCEL && pairing.action != PAIR_CANCEL &&
         !strcmp(pairing.adapter, adapter))) {
        pairing = next;
        pair_expires = now + COMMAND_SECONDS;
        notify(wake);
    }
    pthread_mutex_unlock(&device_lock);
}

static void receive_one(bool *confirmed) {
    char line[128];
    union { struct cmsghdr align; char data[CMSG_SPACE(sizeof(struct ucred))]; } control;
    struct iovec iov = {line, sizeof line - 1};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1,
        .msg_control = control.data, .msg_controllen = sizeof control.data};
    ssize_t n = recvmsg(input, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
    if (n <= 0 || (msg.msg_flags & (MSG_TRUNC | MSG_CTRUNC)) || memchr(line, 0, n) ||
        atomic_load(&stopping)) return;
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    if (!c || c->cmsg_level != SOL_SOCKET || c->cmsg_type != SCM_CREDENTIALS ||
        c->cmsg_len != CMSG_LEN(sizeof(struct ucred))) return;
    struct ucred cred;
    memcpy(&cred, CMSG_DATA(c), sizeof cred);
    if (cred.uid != 0 && cred.uid != viewer) return;

    line[n] = 0;
    while (n && strchr(" \t\r\n", line[n-1])) line[--n] = 0;
    char *cmd = line + strspn(line, " \t");
    if (!strncmp(cmd, "rx ", 3)) {
        heartbeat(cmd, cred.pid, confirmed);
        return;
    }
    if (!strncmp(cmd, "connect ", 8) || !strncmp(cmd, "forget ", 7)) {
        bool forget = *cmd == 'f';
        char *adapter = cmd + (forget ? 7 : 8);
        char *id = strchr(adapter, ' ');
        if (!id) return;
        *id++ = 0;
        // A user sharing the viewer's uid must not be able to delete a bond.
        if (!device_adapter_valid(adapter) || !device_id_valid(id) ||
            !is_program(cred.pid, view_path)) return;
        pthread_mutex_lock(&device_lock);
        time_t now = seconds_now();
        if (!device.id[0] || now >= device_expires) {
            strcpy(device.id, id);
            strcpy(device.adapter, adapter);
            device.forget = forget;
            device_expires = now + COMMAND_SECONDS; // discard stale clicks after a slow radio change
            notify(wake);
        }
        pthread_mutex_unlock(&device_lock);
        return;
    }
    if (!strncmp(cmd, "discover ", 9)) {
        request_pair(PAIR_DISCOVER, cmd + 9, cred.pid);
        return;
    }
    if (!strncmp(cmd, "pair ", 5)) {
        request_pair(PAIR_SELECT, cmd + 5, cred.pid);
        return;
    }
    if (!strncmp(cmd, "cancel ", 7)) {
        request_pair(PAIR_CANCEL, cmd + 7, cred.pid);
        return;
    }
    bool share = !strcmp(cmd, "sim-share on") || !strcmp(cmd, "sim-share off");
    if (share || !strcmp(cmd, "va-block on") || !strcmp(cmd, "va-block off")) {
        if (cred.uid != 0 && !is_program(cred.pid, view_path)) return;
        // Do not apply a stale tap after a slow ConnMan operation.
        pthread_mutex_lock(&device_lock);
        if (share) {
            sim_share = !strcmp(cmd, "sim-share on");
            share_expires = seconds_now() + 3;
        } else {
            va_block = !strcmp(cmd, "va-block on");
            va_expires = seconds_now() + 3;
        }
        pthread_mutex_unlock(&device_lock);
        notify(wake);
        return;
    }
    if (!strcmp(cmd, "bluetooth on")) atomic_store(&bluetooth, 1);
    else if (!strcmp(cmd, "bluetooth off")) atomic_store(&bluetooth, 0);
    else if (!strcmp(cmd, "hotspot on")) atomic_store(&hotspot, 1);
    else if (!strcmp(cmd, "hotspot off")) atomic_store(&hotspot, 0);
    else return;
    rootd_reconnect_ready(false);
    notify(wake);
}

static void *read_loop(void *unused) {
    (void)unused;
    struct pollfd fds[] = {{input, POLLIN, 0}, {cancel, POLLIN, 0}};
    time_t last = 0;
    pid_t published = 0;
    while (!atomic_load(&stopping)) {
        int rc = poll(fds, 2, 1000);
        if (rc < 0 && errno == EINTR) continue;
        if (rc < 0 || fds[1].revents || (rc && !(fds[0].revents & POLLIN))) break;
        bool confirmed = false;
        if (rc) receive_one(&confirmed);
        time_t now = seconds_now();
        pid_t live = now - last_heartbeat < 6 ? current : 0;
        if (input_tick && (now != last || published != live || confirmed)) {
            input_tick(receiver_path, viewer, live, live && confirmed);
            last = now;
            published = live;
        }
    }
    return NULL;
}

int rootd_control_start(int fd, uid_t uid, const char *path, const char *view, InputPeersTick tick) {
    if (wake >= 0) { errno = EALREADY; return -1; }
    if (fd < 0 || !path || path[0] != '/' || !view || view[0] != '/') { errno = EINVAL; return -1; }
    viewer = uid;
    input = fd;
    current = 0;
    input_ready = -1;
    last_heartbeat = 0;
    input_tick = tick;
    atomic_store(&stopping, false);
    receiver_path = strdup(path);
    if (!receiver_path) return -1;
    view_path = strdup(view);
    if (!view_path) { free(receiver_path); return -1; }
    wake = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    if (wake >= 0) cancel = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    int err = cancel < 0 ? errno : pthread_create(&reader, NULL, read_loop, NULL);
    if (!err) return wake;
    if (wake >= 0) close(wake);
    if (cancel >= 0) close(cancel);
    wake = cancel = -1;
    free(receiver_path);
    free(view_path);
    errno = err;
    return -1;
}

int rootd_control_take(bool bt) {
    return atomic_exchange(bt ? &bluetooth : &hotspot, -1);
}

int rootd_control_take_va_block(void) {
    pthread_mutex_lock(&device_lock);
    int value = seconds_now() < va_expires ? va_block : -1;
    va_block = -1;
    pthread_mutex_unlock(&device_lock);
    return value;
}

int rootd_control_take_sim_share(void) {
    pthread_mutex_lock(&device_lock);
    // A request to stop using cellular data must survive a busy main loop.
    int value = sim_share == 1 && seconds_now() >= share_expires ? -1 : sim_share;
    sim_share = -1;
    pthread_mutex_unlock(&device_lock);
    return value;
}

unsigned rootd_control_pending(void) {
    return (atomic_load(&bluetooth) >= 0 ? 1u : 0u) |
           (atomic_load(&hotspot) >= 0 ? 2u : 0u);
}

bool rootd_control_phone_pending(void) {
    pthread_mutex_lock(&device_lock);
    time_t now = seconds_now();
    bool pending = (device.id[0] && now < device_expires) ||
                   (pairing.action != PAIR_NONE && now < pair_expires);
    pthread_mutex_unlock(&device_lock);
    return pending;
}

void rootd_control_stop(void) {
    if (wake < 0) return;
    atomic_store(&stopping, true);
    notify(cancel);
    pthread_join(reader, NULL);
    rootd_iap2_receiver(RX_STOPPED);
    close(cancel);
    close(wake);
    wake = cancel = -1;
    free(receiver_path);
    free(view_path);
    device.id[0] = 0;
    pairing = (PairCommand){0};
    atomic_store(&bluetooth, -1);
    atomic_store(&hotspot, -1);
    va_block = -1;
    sim_share = -1;
}
