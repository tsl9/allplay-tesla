#define _GNU_SOURCE
#include "radio_snapshot.h"

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static bool valid_snapshot(const struct stat *st, uid_t owner) {
    return S_ISREG(st->st_mode) && st->st_uid == owner &&
           (st->st_mode & 07777) == 0640 && st->st_nlink == 1;
}

// The OFD write lock expires on daemon exit, even after a crash. A read-only
// client can verify it but cannot keep a stale snapshot alive accidentally.
bool radio_publish(int *held_fd, const char *path, const char *line, size_t size, gid_t group) {
    if (!path || !*path) return false;
    if (!line) {
        if (*held_fd >= 0) close(*held_fd);
        *held_fd = -1;
        return !unlink(path) || errno == ENOENT;
    }
    if (!size || size > RADIO_SNAPSHOT_MAX) return false;
    struct stat held, current;
    char previous[RADIO_SNAPSHOT_MAX];
    if (*held_fd >= 0 && !fstat(*held_fd, &held) && valid_snapshot(&held, geteuid()) && held.st_size == (off_t)size &&
        held.st_gid == group && !lstat(path, &current) &&
        current.st_dev == held.st_dev && current.st_ino == held.st_ino &&
        pread(*held_fd, previous, size, 0) == (ssize_t)size &&
        !memcmp(previous, line, size)) return true;

    char *tmp = NULL;
    int fd = -1;
    if (asprintf(&tmp, "%s.XXXXXX", path) >= 0) {
        fd = mkostemp(tmp, O_CLOEXEC);
        struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
        if (fd >= 0 && (write(fd, line, size) != (ssize_t)size ||
                       fchown(fd, (uid_t)-1, group) || fchmod(fd, 0640) ||
                       fcntl(fd, F_OFD_SETLK, &lock) || rename(tmp, path))) {
            close(fd);
            unlink(tmp);
            fd = -1;
        }
        free(tmp);
    }
    // On failure release the old lock so a previous radio cannot be advertised.
    if (*held_fd >= 0) close(*held_fd);
    *held_fd = fd;
    return fd >= 0;
}

bool radio_read_at(int dirfd, const char *path, char *line, size_t capacity, uid_t owner) {
    if (!path) return false;
    int fd = openat(dirfd, path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY);
    if (fd < 0) return false;
    struct stat st;
    struct flock lock = {.l_type = F_RDLCK, .l_whence = SEEK_SET};
    bool ok = !fstat(fd, &st) && valid_snapshot(&st, owner) &&
              st.st_size > 1 && st.st_size <= (off_t)capacity &&
              read(fd, line, capacity) == st.st_size && line[st.st_size - 1] == '\n' &&
              !memchr(line, 0, st.st_size) &&
              !fcntl(fd, F_OFD_GETLK, &lock) && lock.l_type == F_WRLCK;
    close(fd);
    if (ok) line[st.st_size - 1] = 0;
    return ok;
}

bool radio_read(const char *path, char *line, size_t capacity, uid_t owner) {
    return radio_read_at(AT_FDCWD, path, line, capacity, owner);
}
