// Private fixture only. A hard link stands in for the visible inode of a bind
// mount. The real Odin task, mount table and odin-engine service are untouched.
#ifndef ROOTD_REBOOTGUARD_TEST
#error "Use the test-only relative paths and wrapped mount calls"
#endif
#define _GNU_SOURCE
#include "rootd_rebootguard.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

#define TASK_TARGET "PROC_ICE_X_REBOOT.py"
#define TASK_RUNNING "PROC_ICE_X_REBOOT.py.running"
#define TASK_ORIG "PROC_ICE_X_REBOOT.py.orig"
#define TASK_ASSET "base/PROC_ICE_X_REBOOT.py"
#define XPIN_CONTROL "xpin-control"

static const char original[] = "factory task contents\n";
static const char replacement[] = "replacement task contents\n";
static const char replacement2[] = "second replacement task contents\n";
static const char replacement3[] = "third replacement task contents\n";
static const char xpin_list[] =
    "## XPin Exceptions List\n"
    "inherit /tmp/PROC_ICE_X_REBOOT.py\n";

static int mounts, unmounts, xpin_imports, restarts;
static bool fail_mount, fail_umount, fail_restart;
static int xpin_error;

bool rebootguard_test_restart(void) {
    if (fail_restart) {
        errno = EIO;
        return false;
    }
    ++restarts;
    return true;
}

int __wrap_ioctl(int fd, unsigned long request, ...) {
    va_list args;
    va_start(args, request);
    unsigned int *count = va_arg(args, unsigned int *);
    va_end(args);
    assert(fd >= 0 && count && *count);
    assert(request == _IOW('X', 0x01, unsigned int));
    ++xpin_imports;
    if (xpin_error) {
        errno = xpin_error;
        return -1;
    }
    return 0;
}

int __wrap_mount(const char *from, const char *to, const char *type,
                 unsigned long flags, const void *data) {
    assert(!strcmp(from, TASK_RUNNING) && !strcmp(to, TASK_TARGET));
    assert(!type && flags == MS_BIND && !data);
    if (fail_mount) {
        errno = EPERM;
        return -1;
    }
    assert(!rename(to, "hidden"));
    assert(!link(from, to));
    ++mounts;
    return 0;
}

int __wrap_umount2(const char *path, int flags) {
    assert(!strcmp(path, TASK_TARGET));
    assert(flags == (MNT_DETACH | UMOUNT_NOFOLLOW));
    if (fail_umount) {
        errno = EBUSY;
        return -1;
    }
    assert(!unlink(path));
    assert(!rename("hidden", path));
    ++unmounts;
    return 0;
}

static void put(const char *path, const char *text, mode_t mode) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, mode);
    assert(fd >= 0);
    assert(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
    assert(!fchmod(fd, mode));
    assert(!close(fd));
}

static void check_text(const char *path, const char *text) {
    char buf[256] = {0};
    FILE *f = fopen(path, "r");
    assert(f && fread(buf, 1, sizeof buf, f) == strlen(text) && !fclose(f));
    assert(!strcmp(buf, text));
}

static mode_t mode_of(const char *path) {
    struct stat st;
    assert(!stat(path, &st));
    return st.st_mode & 07777;
}

static bool same_inode(const char *a, const char *b) {
    struct stat sa, sb;
    return !stat(a, &sa) && !stat(b, &sb) &&
           sa.st_dev == sb.st_dev && sa.st_ino == sb.st_ino;
}

int main(void) {
    char dir[] = "/tmp/allplay-rebootguard-XXXXXX";
    assert(mkdtemp(dir) && !chdir(dir));
    assert(!mkdir("base", 0700));
    assert(!setenv("ALLPLAY_ROOTD_BASE", "base", 1));
    put(TASK_ASSET, replacement, 0644);
    put(TASK_TARGET, original, 0644);
    put(XPIN_CONTROL, "", 0644);

    // Off while never installed must not touch the task or restart Odin.
    assert(rootd_rebootguard_set(false));
    assert(!mounts && !unmounts && !xpin_imports && !restarts);

    // EALREADY means this process's inode still has the imported exception.
    xpin_error = EALREADY;
    assert(rootd_rebootguard_set(true));
    assert(mounts == 1 && !unmounts && xpin_imports == 1 && restarts == 1);
    check_text(TASK_ORIG, original);
    check_text(TASK_RUNNING, replacement);
    check_text(TASK_TARGET, replacement);
    check_text("base/rebootguard.xpin", xpin_list);
    assert(mode_of(TASK_RUNNING) == 0755);
    assert(same_inode(TASK_TARGET, TASK_RUNNING));

    // Reapplying the current replacement is a no-op.
    assert(rootd_rebootguard_set(true));
    assert(mounts == 1 && xpin_imports == 1 && restarts == 1);

    // Switching off restores the factory bytes and restarts Odin once.
    assert(rootd_rebootguard_set(false));
    assert(mounts == 1 && unmounts == 1 && restarts == 2);
    check_text(TASK_TARGET, original);
    check_text(TASK_RUNNING, replacement);
    check_text(TASK_ORIG, original);
    assert(mode_of(TASK_TARGET) == 0644);
    assert(!same_inode(TASK_TARGET, TASK_RUNNING));
    assert(rootd_rebootguard_set(false));
    assert(restarts == 2);

    // A failed mount applies nothing and leaves no pending restart.
    fail_mount = true;
    assert(!rootd_rebootguard_set(true));
    assert(mounts == 1 && restarts == 2);
    check_text(TASK_TARGET, original);
    fail_mount = false;
    assert(rootd_rebootguard_set(true));
    assert(mounts == 2 && restarts == 3);
    assert(same_inode(TASK_TARGET, TASK_RUNNING));

    // A failed unmount keeps the interception visible.
    fail_umount = true;
    assert(!rootd_rebootguard_set(false));
    assert(unmounts == 1 && restarts == 3);
    assert(same_inode(TASK_TARGET, TASK_RUNNING));
    fail_umount = false;
    assert(rootd_rebootguard_set(false));
    assert(unmounts == 2 && restarts == 4);
    check_text(TASK_TARGET, original);

    // Changed packaged bytes replace the running copy and restart Odin.
    assert(rootd_rebootguard_set(true));
    assert(mounts == 3 && restarts == 5);
    put(TASK_ASSET, replacement2, 0644);
    assert(rootd_rebootguard_set(true));
    assert(mounts == 3 && restarts == 6);
    check_text(TASK_RUNNING, replacement2);
    check_text(TASK_TARGET, replacement2);
    check_text(TASK_ORIG, original);

    // A failed Odin restart is retried by the next apply even though the
    // replacement is already mounted and current.
    fail_restart = true;
    put(TASK_ASSET, replacement3, 0644);
    assert(!rootd_rebootguard_set(true));
    assert(mounts == 3 && restarts == 6);
    fail_restart = false;
    assert(rootd_rebootguard_set(true));
    assert(mounts == 3 && restarts == 7);
    check_text(TASK_RUNNING, replacement3);
    assert(rootd_rebootguard_set(true));
    assert(restarts == 7);

    // A lost backup is recreated from the visible factory file, not from the
    // mounted replacement.
    assert(rootd_rebootguard_set(false));
    assert(unmounts == 3 && restarts == 8);
    assert(!unlink(TASK_ORIG));
    assert(rootd_rebootguard_set(true));
    assert(mounts == 4 && restarts == 9);
    check_text(TASK_ORIG, original);
    assert(rootd_rebootguard_set(false));
    assert(unmounts == 4 && restarts == 10);

    // Without a backup, an active mount is ambiguous and must not be used to
    // overwrite the only surviving original.
    assert(rootd_rebootguard_set(true));
    assert(mounts == 5 && restarts == 11);
    assert(!unlink(TASK_ORIG));
    assert(!rootd_rebootguard_set(true));
    assert(mounts == 5 && restarts == 11);
    put(TASK_ORIG, original, 0644);
    assert(rootd_rebootguard_set(false));
    assert(unmounts == 5 && restarts == 12);

    assert(!chdir("/"));
    return 0;
}
