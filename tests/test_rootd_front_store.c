#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "rootd_front_store.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#define ACTIVE "bt_devices.xml"
#define BACKUP "bt_devices_bak.xml"
#define PARKED ".allplay-synergy-bt_devices.xml"
#define SYNERGY "<?xml version='1.0'?>\n<!-- test --><bt_devices><device/></bt_devices>"
#define LGIT "<X_CYPRESS_COM_BluetoothAdapter><bt_devices/></X_CYPRESS_COM_BluetoothAdapter>"

static void create(const char *path, const char *data) {
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    assert(fd >= 0);
    assert(write(fd, data, strlen(data)) == (ssize_t)strlen(data));
    assert(close(fd) == 0);
}

static void rejected(FrontStore kind) {
    assert(rootd_front_store_inspect(".") == kind);
    assert(!rootd_front_store_park("."));
    assert(!rootd_front_store_restore("."));
    assert(rootd_front_store_inspect(".") == kind);
}

static void verify_file(const char *path, const struct stat *original) {
    struct stat st;
    assert(lstat(path, &st) == 0 && st.st_ino == original->st_ino);
    assert(st.st_mode == original->st_mode && st.st_size == original->st_size);
    int fd = open(path, O_RDONLY);
    char data[sizeof SYNERGY];
    assert(fd >= 0 && read(fd, data, sizeof data) == sizeof SYNERGY - 1);
    assert(!memcmp(data, SYNERGY, sizeof SYNERGY - 1));
    assert(close(fd) == 0);
}

int main(void) {
    char dir[] = "/tmp/front-store-XXXXXX";
    assert(mkdtemp(dir) && chdir(dir) == 0);
    assert(rootd_front_store_inspect("missing") == FRONT_STORE_ERROR);
    assert(rootd_front_store_inspect(".") == FRONT_STORE_ABSENT);
    assert(rootd_front_store_park(".") && rootd_front_store_restore("."));
    assert(symlink(".", "link") == 0);
    assert(rootd_front_store_inspect("link") == FRONT_STORE_ERROR);
    assert(unlink("link") == 0);

    // A complete root start tag is sufficient. Do not wait for any body.
    create(ACTIVE, "<bt_devices/>");
    assert(rootd_front_store_inspect(".") == FRONT_STORE_SYNERGY);
    assert(unlink(ACTIVE) == 0);
    create(ACTIVE, "<?xml version='1.0'?>\n<bt_devices>");
    assert(rootd_front_store_inspect(".") == FRONT_STORE_SYNERGY);
    assert(unlink(ACTIVE) == 0);
    create(ACTIVE, SYNERGY);
    struct stat original;
    assert(lstat(ACTIVE, &original) == 0);
    assert(rootd_front_store_inspect(".") == FRONT_STORE_SYNERGY);
    FrontStoreWatch watch = {0};
    assert(rootd_front_store_watch(&watch, ".", true, 1000) && !watch.held);
    assert(rootd_front_store_watch(&watch, ".", false, 2000) && watch.held);
    assert(rootd_front_store_watch(&watch, ".", true, 3000) && watch.held);
    assert(rootd_front_store_watch(&watch, ".", false, 12000) && watch.held);
    assert(rootd_front_store_watch(&watch, ".", true, 14000) && watch.held);
    assert(rootd_front_store_watch(&watch, ".", true, 23999) && watch.held);
    verify_file(PARKED, &original);
    assert(rootd_front_store_watch(&watch, ".", true, 24000) && !watch.held);
    verify_file(ACTIVE, &original);
    assert(rootd_front_store_watch(&watch, ".", false, 26000) && watch.held);
    assert(rootd_front_store_park(".")); // Direct handover inherits the park.
    create(ACTIVE, LGIT);
    assert(!rootd_front_store_release(&watch, ".") && watch.held);
    verify_file(PARKED, &original);
    assert(unlink(ACTIVE) == 0);
    assert(rootd_front_store_release(&watch, ".") && !watch.held);
    verify_file(ACTIVE, &original);
    assert(rootd_front_store_park("."));
    assert(rootd_front_store_watch(&watch, ".", false, 27000) && !watch.held);
    assert(access(ACTIVE, F_OK) == -1 && errno == ENOENT);
    verify_file(PARKED, &original);
    // A new invocation must identify a previous park without a process flag.
    assert(rootd_front_store_inspect(".") == FRONT_STORE_PARKED);
    assert(rootd_front_store_park("."));
    create(ACTIVE, LGIT);
    rejected(FRONT_STORE_ERROR);
    verify_file(PARKED, &original);
    assert(unlink(ACTIVE) == 0);
    assert(rootd_front_store_restore(".") && rootd_front_store_restore("."));
    verify_file(ACTIVE, &original);

    assert(link(ACTIVE, "duplicate") == 0);
    rejected(FRONT_STORE_ERROR);
    assert(unlink("duplicate") == 0);
    assert(symlink("missing", BACKUP) == 0);
    rejected(FRONT_STORE_ERROR);
    assert(unlink(BACKUP) == 0);
    int locked = open(".", O_DIRECTORY | O_RDONLY);
    assert(locked >= 0 && flock(locked, LOCK_EX) == 0);
    rejected(FRONT_STORE_ERROR);
    assert(close(locked) == 0);
    verify_file(ACTIVE, &original);
    assert(unlink(ACTIVE) == 0);

    create(ACTIVE, LGIT);
    assert(rootd_front_store_watch(&watch, ".", false, 28000) && !watch.held);
    rejected(FRONT_STORE_LGIT);
    assert(unlink(ACTIVE) == 0);
    create(PARKED, LGIT);
    rejected(FRONT_STORE_ERROR);
    assert(unlink(PARKED) == 0);
    create(BACKUP, SYNERGY);
    rejected(FRONT_STORE_ERROR);
    assert(symlink(BACKUP, ACTIVE) == 0);
    assert(unlink(BACKUP) == 0);
    rejected(FRONT_STORE_ERROR);
    assert(unlink(ACTIVE) == 0);
    assert(mkfifo(ACTIVE, 0600) == 0);
    rejected(FRONT_STORE_ERROR);
    assert(unlink(ACTIVE) == 0);
    const char *bad[] = {"", "<", "<bt_devices", "<bt_devices_other/>",
                         "<unknown><bt_devices/></unknown>", "<bt_devices xmlns='urn:other'/>",
                         "<!DOCTYPE bt_devices><bt_devices/>",
                         "<!DOCTYPE bt_devices [<!ENTITY test 'ok'>]><bt_devices/>"};
    for (size_t i = 0; i < sizeof bad / sizeof *bad; ++i) {
        create(ACTIVE, bad[i]);
        rejected(FRONT_STORE_ERROR);
        assert(unlink(ACTIVE) == 0);
    }
    assert(chdir("/") == 0 && rmdir(dir) == 0);
    return 0;
}
