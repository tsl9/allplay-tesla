#define _GNU_SOURCE
#include "rootd_net.h"
#include "rootd_ap_config.h"
#include <errno.h>
#include <fcntl.h>
#include <stdbool.h>
#include <sys/wait.h>
#include <unistd.h>

enum { MAX_ARGS = 80 };

static int execute(const char *argv[MAX_ARGS], size_t offset, const char *const args[],
                   char *output, size_t cap) {
    for (size_t i = 0; args[i]; ++i) {
        if (offset >= MAX_ARGS - 1) return -1;
        argv[offset++] = args[i];
    }
    int fds[2];
    if (pipe2(fds, O_CLOEXEC)) return -1;
    pid_t pid = fork();
    if (!pid) {
        int nullfd = open("/dev/null", O_RDWR);
        if (nullfd < 0 || dup2(nullfd, STDIN_FILENO) < 0 || dup2(nullfd, STDERR_FILENO) < 0 ||
            dup2(fds[1], STDOUT_FILENO) < 0) _exit(127);
        execv(argv[0], (char *const *)argv);
        _exit(127);
    }
    close(fds[1]);
    size_t used = 0;
    bool ok = pid > 0;
    while (ok && output) {
        ssize_t n = read(fds[0], output + used, cap - used);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) { ok = !n; break; }
        used += (size_t)n;
        if (used == cap) ok = false; // Reject truncated listings.
    }
    close(fds[0]);
    if (pid < 0) return -1;
    int status;
    while (waitpid(pid, &status, 0) < 0)
        if (errno != EINTR) return -1;
    if (!ok || !WIFEXITED(status)) return -1;
    if (output) output[used] = 0;
    return WEXITSTATUS(status);
}

int firewall_exec(const char *const args[], char *output, size_t cap) {
    const char *argv[MAX_ARGS] = {"/usr/sbin/iptables", "--wait", "1"};
    return execute(argv, 3, args, output, cap);
}

int route_exec(const char *const args[], char *output, size_t cap) {
    const char *argv[MAX_ARGS] = {"/sbin/ip", "-4"};
    return execute(argv, 2, args, output, cap);
}

int wifi_exec(const char *const args[], char *output, size_t cap) {
    const char *argv[MAX_ARGS] = {"/usr/bin/timeout", "4", "/usr/sbin/iw"};
    return execute(argv, 3, args, output, cap);
}

int wifi_bcm_channel(char *output, size_t cap) {
    const char *argv[MAX_ARGS] = {"/usr/bin/timeout", "2", "/usr/bin/wl"};
    return execute(argv, 3, (const char *[]){"-i", ROOTD_AP_NAME, "channel", NULL}, output, cap);
}

int tcu_hostapd_exec(const char *const args[], char *output, size_t cap) {
    const char *argv[MAX_ARGS] = {"/usr/bin/timeout", "4", "/usr/bin/env", "TCUCTL_TIMEOUT=2",
                                  "/usr/bin/tcuctl", "hostapd"};
    return execute(argv, 6, args, output, cap);
}
