#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "rootd_front_store.h"

#include <errno.h>
#include <expat.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#define ACTIVE "bt_devices.xml"
#define BACKUP "bt_devices_bak.xml"
#define PARKED ".allplay-synergy-bt_devices.xml"

static void XMLCALL root(void *ctx, const XML_Char *name, const XML_Char **attrs) {
    (void)attrs;
    FrontStore *kind = ctx;
    if (!strcmp(name, "bt_devices")) *kind = FRONT_STORE_SYNERGY;
    else if (!strcmp(name, "X_CYPRESS_COM_BluetoothAdapter")) *kind = FRONT_STORE_LGIT;
    else *kind = FRONT_STORE_ERROR;
}

static void XMLCALL reject_dtd(void *ctx, const XML_Char *name, const XML_Char *sys,
                               const XML_Char *pub, int internal) {
    (void)name; (void)sys; (void)pub; (void)internal;
    *(FrontStore *)ctx = FRONT_STORE_ERROR;
}

static FrontStore parse_header(const char *header, int length) {
    XML_Parser parser = XML_ParserCreateNS("UTF-8", '\x1f');
    if (!parser) return FRONT_STORE_ERROR;
    FrontStore kind = FRONT_STORE_ABSENT;
    XML_SetUserData(parser, &kind);
    XML_SetStartDoctypeDeclHandler(parser, reject_dtd);
    XML_SetStartElementHandler(parser, root);
    if (XML_Parse(parser, header, length, XML_FALSE) != XML_STATUS_OK) kind = FRONT_STORE_ERROR;
    XML_ParserFree(parser);
    return kind;
}

static FrontStore identify(int fd) {
    // Parse a complete prefix at each possible end of the root start tag.
    // Feeding Expat one byte at a time can defer its callback into a record.
    char header[4096];
    for (size_t i = 0; i < sizeof header; ++i) {
        if (read(fd, &header[i], 1) != 1) break;
        if (header[i] != '>') continue;
        FrontStore kind = parse_header(header, (int)i + 1);
        if (kind != FRONT_STORE_ABSENT) return kind;
    }
    return FRONT_STORE_ERROR;
}

static bool missing(int dir, const char *name) {
    struct stat st;
    return fstatat(dir, name, &st, AT_SYMLINK_NOFOLLOW) < 0 && errno == ENOENT;
}

static bool unchanged(const struct stat *a, const struct stat *b) {
    return a->st_dev == b->st_dev && a->st_ino == b->st_ino &&
           a->st_ctim.tv_sec == b->st_ctim.tv_sec && a->st_ctim.tv_nsec == b->st_ctim.tv_nsec;
}

static FrontStore inspect(int dir, struct stat *source) {
    if (!missing(dir, BACKUP)) return FRONT_STORE_ERROR;
    bool parked = !missing(dir, PARKED);
    if (parked && !missing(dir, ACTIVE)) return FRONT_STORE_ERROR;
    const char *name = parked ? PARKED : ACTIVE;
    if (fstatat(dir, name, source, AT_SYMLINK_NOFOLLOW) < 0)
        return !parked && errno == ENOENT ? FRONT_STORE_ABSENT : FRONT_STORE_ERROR;
    if (!S_ISREG(source->st_mode) || source->st_nlink != 1) return FRONT_STORE_ERROR;
    int fd = openat(dir, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY);
    if (fd < 0) return FRONT_STORE_ERROR;
    struct stat opened;
    FrontStore kind = FRONT_STORE_ERROR;
    if (fstat(fd, &opened) == 0 && unchanged(source, &opened)) kind = identify(fd);
    close(fd);
    if (!parked) return kind;
    return kind == FRONT_STORE_SYNERGY ? FRONT_STORE_PARKED : FRONT_STORE_ERROR;
}

static FrontStore transfer(const char *directory, FrontStore target) {
    if (!directory || !*directory) return FRONT_STORE_ERROR;
    int dir = open(directory, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW);
    if (dir < 0) return FRONT_STORE_ERROR;
    FrontStore kind = FRONT_STORE_ERROR;
    struct stat source, current;
    if (flock(dir, LOCK_EX | LOCK_NB) == 0) kind = inspect(dir, &source);
    if ((target == FRONT_STORE_PARKED && kind == FRONT_STORE_SYNERGY) ||
        (target == FRONT_STORE_SYNERGY && kind == FRONT_STORE_PARKED)) {
        const char *from = kind == FRONT_STORE_SYNERGY ? ACTIVE : PARKED;
        const char *to = kind == FRONT_STORE_SYNERGY ? PARKED : ACTIVE;
        // Never fall back to plain rename, even if the kernel or filesystem
        // does not implement RENAME_NOREPLACE.
        bool ok = missing(dir, BACKUP) &&
                  fstatat(dir, from, &current, AT_SYMLINK_NOFOLLOW) == 0 &&
                  unchanged(&source, &current) &&
                  renameat2(dir, from, dir, to, RENAME_NOREPLACE) == 0 && fsync(dir) == 0;
        kind = ok ? target : FRONT_STORE_ERROR;
    }
    close(dir);
    return kind;
}

FrontStore rootd_front_store_inspect(const char *directory) {
    return transfer(directory, FRONT_STORE_ABSENT);
}

bool rootd_front_store_park(const char *directory) {
    FrontStore state = transfer(directory, FRONT_STORE_PARKED);
    return state == FRONT_STORE_ABSENT || state == FRONT_STORE_PARKED;
}

bool rootd_front_store_restore(const char *directory) {
    FrontStore state = transfer(directory, FRONT_STORE_SYNERGY);
    return state == FRONT_STORE_ABSENT || state == FRONT_STORE_SYNERGY;
}

bool rootd_front_store_release(FrontStoreWatch *w, const char *directory) {
    if (transfer(directory, FRONT_STORE_SYNERGY) != FRONT_STORE_SYNERGY) return false;
    *w = (FrontStoreWatch){0};
    return true;
}

bool rootd_front_store_watch(FrontStoreWatch *w, const char *directory,
                             bool present, long long now) {
    if (!present) {
        w->present_since = 0;
        if (w->held || rootd_front_store_inspect(directory) != FRONT_STORE_SYNERGY) return true;
        w->held = transfer(directory, FRONT_STORE_PARKED) == FRONT_STORE_PARKED;
        return w->held;
    }
    if (!w->held) return true;
    // An early HCI marker can vanish again during native initialization.
    if (!w->present_since) w->present_since = now;
    return now - w->present_since < 10000 || rootd_front_store_release(w, directory);
}
