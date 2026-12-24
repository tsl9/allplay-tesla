// No adapter, bus or saved device records. Synthesize GetManagedObjects replies.
#define _GNU_SOURCE
#include "rootd_devices.h"
#include "rootd_reconnect.h"
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { \
    fprintf(stderr, "paired devices test failed at line %d: %s\n", __LINE__, #x); \
    exit(1); } } while (0)
#define FIRST "02_00_00_00_00_01"
#define SECOND "02_00_00_00_00_02"
#define PATH "phones"
#define ADAPTER "/org/bluez/hci12"
#define MAC "02:00:00:AB:CD:01"
#define HEADER "v2 " MAC " "
#define DEVICE_PATH_PREFIX ADAPTER "/dev_"
static const AllplayAdapter selected = {12, ADAPTER, MAC, ADAPTER_REAR, ":1.42", false, false};

static void property(DBusMessageIter *props, const char *name, const char *sig, const void *p) {
    DBusMessageIter entry, value;
    CHECK(dbus_message_iter_open_container(props, DBUS_TYPE_DICT_ENTRY, NULL, &entry));
    CHECK(dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &name));
    CHECK(dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, sig, &value));
    if (!strcmp(sig, "as")) {
        DBusMessageIter ids;
        CHECK(dbus_message_iter_open_container(&value, DBUS_TYPE_ARRAY, "s", &ids));
        CHECK(dbus_message_iter_append_basic(&ids, DBUS_TYPE_STRING, p));
        CHECK(dbus_message_iter_close_container(&value, &ids));
    } else CHECK(dbus_message_iter_append_basic(&value, *sig, p));
    CHECK(dbus_message_iter_close_container(&entry, &value));
    CHECK(dbus_message_iter_close_container(props, &entry));
}

typedef struct {
    const char *path, *alias, *name, *icon, *uuid, *adapter;
    const char *address;
    dbus_uint32_t cod;
    int blocked;
    dbus_bool_t paired, bonded, connected;
} Record;

static DBusMessage *inventory(const Record *records, size_t count) {
    DBusMessage *reply = dbus_message_new(DBUS_MESSAGE_TYPE_METHOD_RETURN);
    CHECK(reply && dbus_message_set_sender(reply, selected.owner));
    DBusMessageIter args, objects;
    dbus_message_iter_init_append(reply, &args);
    CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{oa{sa{sv}}}", &objects));
    for (size_t i = 0; i < count; ++i) {
        Record f = records[i];
        DBusMessageIter entry, interfaces, iface, props;
        const char *device = f.address ? "org.bluez.Adapter1" : "org.bluez.Device1";
        CHECK(dbus_message_iter_open_container(&objects, DBUS_TYPE_DICT_ENTRY, NULL, &entry));
        CHECK(dbus_message_iter_append_basic(&entry, DBUS_TYPE_OBJECT_PATH, &f.path));
        CHECK(dbus_message_iter_open_container(&entry, DBUS_TYPE_ARRAY, "{sa{sv}}", &interfaces));
        CHECK(dbus_message_iter_open_container(&interfaces, DBUS_TYPE_DICT_ENTRY, NULL, &iface));
        CHECK(dbus_message_iter_append_basic(&iface, DBUS_TYPE_STRING, &device));
        CHECK(dbus_message_iter_open_container(&iface, DBUS_TYPE_ARRAY, "{sv}", &props));
        if (f.address) property(&props, "Address", "s", &f.address);
        if (f.alias) property(&props, "Alias", "s", &f.alias);
        if (f.name) property(&props, "Name", "s", &f.name);
        if (f.icon) property(&props, "Icon", "s", &f.icon);
        if (f.uuid) property(&props, "UUIDs", "as", &f.uuid);
        if (f.adapter) property(&props, "Adapter", "o", &f.adapter);
        if (f.cod) property(&props, "Class", "u", &f.cod);
        if (f.blocked >= 0) property(&props, "Blocked", "b", &f.blocked);
        property(&props, "Paired", "b", &f.paired);
        property(&props, "Bonded", "b", &f.bonded);
        property(&props, "Connected", "b", &f.connected);
        CHECK(dbus_message_iter_close_container(&iface, &props));
        CHECK(dbus_message_iter_close_container(&interfaces, &iface));
        CHECK(dbus_message_iter_close_container(&entry, &interfaces));
        CHECK(dbus_message_iter_close_container(&objects, &entry));
    }
    CHECK(dbus_message_iter_close_container(&args, &objects));
    return reply;
}

static void check_inventory(PairedDevices *list) {
    DBusMessage *m = inventory(NULL, 0);
    CHECK(!devices_parse(m, list, &selected));
    dbus_message_unref(m);
    const Record controller = {.path = ADAPTER, .address = "02:00:00:ab:cd:01"};
    m = inventory(&controller, 1);
    CHECK(devices_parse(m, list, &selected) && !list->count && !strcmp(list->adapter, MAC));
    AllplayAdapter changed = selected;
    changed.address[16] = '2';
    CHECK(!devices_parse(m, list, &changed));
    CHECK(dbus_message_set_sender(m, ":1.43") && !devices_parse(m, list, &selected));
    dbus_message_unref(m);

    char long_name[280];
    memset(long_name, 'a', 254);
    strcpy(long_name + 254, "手机");
    const Record fixtures[] = {
        {.path = DEVICE_PATH_PREFIX "02_00_00_00_00_04", .alias = long_name, .paired = 1,
         .bonded = 1, .uuid = "00000000-DECA-FADE-DECA-DEAFDECACAFE"},
        {.path = DEVICE_PATH_PREFIX SECOND, .name = "My iPhone", .alias = "  ", .blocked = 1,
         .paired = 1, .bonded = 1, .cod = 0x0200, .uuid = PHONE_IAP_UUID},
        {.path = DEVICE_PATH_PREFIX FIRST, .name = "iPhone", .alias = "  小明\n手机📱  ",
         .paired = 1, .bonded = 1, .connected = 1, .cod = 0x5a020c, .uuid = PHONE_IAP_UUID},
        {.path = DEVICE_PATH_PREFIX "02_00_00_00_00_03", .icon = "phone", .blocked = -1,
         .paired = 1, .bonded = 1},
        {.path = DEVICE_PATH_PREFIX FIRST, .paired = 1, .cod = 0x0200}, // not bonded
        {.path = DEVICE_PATH_PREFIX FIRST, .bonded = 1, .cod = 0x0200}, // not paired
        {.path = DEVICE_PATH_PREFIX FIRST, .paired = 1, .bonded = 1, .cod = 0x0400,
         .uuid = PHONE_IAP_UUID}, // not a phone
        {.path = DEVICE_PATH_PREFIX FIRST, .paired = 1, .bonded = 1, .cod = 0x0200,
         .adapter = "/org/bluez/hci1"},
        {.path = "/org/bluez/hci1/dev_" FIRST, .paired = 1, .bonded = 1, .cod = 0x0200},
        {.path = DEVICE_PATH_PREFIX FIRST "/child", .paired = 1, .bonded = 1, .cod = 0x0200},
        {.path = "/org/bluez/hci1", .address = "02:00:00:AB:CD:02"},
        controller // Adapter1 may follow its Device1 objects.
    };
    m = inventory(fixtures, sizeof fixtures / sizeof *fixtures);
    CHECK(devices_parse(m, list, &selected) && list->count == 4 && !list->ready);
    dbus_message_unref(m);
    const PairedDevice *rows = list->items;
    CHECK(!strcmp(rows[0].id, FIRST) && !strcmp(rows[0].name, "小明 手机📱"));
    CHECK(rows[0].flags == (DEVICE_CONNECTED | DEVICE_IAP));
    CHECK(!strcmp(rows[1].id, SECOND) && !strcmp(rows[1].name, "My iPhone"));
    CHECK(rows[1].flags == (DEVICE_BLOCKED | DEVICE_IAP));
    CHECK(!strcmp(rows[2].name, "02:00:00:00:00:03") && rows[2].flags == DEVICE_BLOCKED);
    CHECK(strlen(rows[3].name) == 254 && rows[3].flags == DEVICE_IAP);
}

int main(void) {
    CHECK(device_on_adapter(&selected, DEVICE_PATH_PREFIX FIRST));
    CHECK(!device_on_adapter(NULL, DEVICE_PATH_PREFIX FIRST) && !device_on_adapter(&selected, NULL));
    CHECK(!device_on_adapter(&selected, "/org/bluez/hci120/dev_" FIRST));
    CHECK(!device_on_adapter(&selected, DEVICE_PATH_PREFIX FIRST "/child"));
    CHECK(!device_on_adapter(&selected, DEVICE_PATH_PREFIX "02_00_00_00_00_GH"));
    CHECK(device_id_valid("AA_BB_01_CC_DD_02"));
    CHECK(!device_id_valid(NULL) && !device_id_valid("AA_bb_01_CC_DD_02"));
    CHECK(!device_id_valid("02:00:00:00:00:00") && !device_id_valid("02_00_00_00_00_00/"));
    PairedDevices list, copy;
    check_inventory(&list);
    char dir[] = "/tmp/allplay-phones-XXXXXX";
    CHECK(mkdtemp(dir) && !chdir(dir));
    umask(0077);
    CHECK(devices_publish(PATH, &list, getegid()));
    struct stat st;
    CHECK(!stat(PATH, &st) && (st.st_mode & 0777) == 0640 && st.st_gid == getegid());
    CHECK(devices_read(PATH, &copy) && !strcmp(copy.adapter, MAC) && copy.count == list.count && !copy.ready);
    CHECK(!memcmp(copy.items, list.items, sizeof copy.items));
    int old = open(PATH, O_RDONLY);
    CHECK(old >= 0);
    list.ready = true;
    list.items[0].flags |= DEVICE_ACTIVE;
    list.items[1].flags |= DEVICE_REMOVE_FAILED;
    CHECK(devices_publish(PATH, &list, getegid()));
    CHECK(devices_read(PATH, &copy) && copy.ready);
    CHECK(!memcmp(copy.items, list.items, sizeof copy.items));
    char first[sizeof HEADER "0 4\n" - 1];
    CHECK(read(old, first, sizeof first) == sizeof first && !memcmp(first, HEADER "0 4\n", sizeof first));
    CHECK(!close(old));
    list.items[1] = list.items[0];
    CHECK(!devices_publish(PATH, &list, getegid()));
    CHECK(devices_read(PATH, &copy) && !strcmp(copy.items[1].id, SECOND));
    CHECK(!symlink(PATH, "alias") && !devices_read("alias", &copy) && !unlink("alias"));
    CHECK(!unlink(PATH));
    const char *bad[] = {
        "v1 0 0\n", "v2 0 0\n", "v2 00:00:00:00:00:00 0 0\n", "v2 " FIRST " 0 0\n",
        HEADER "0 1\n", HEADER "0 0\nextra", HEADER "0 65\n", HEADER "2 0\n",
        HEADER "0 1\n" FIRST " 256 phone\n", HEADER "0 1\n" FIRST " 1 \n",
        HEADER "0 1\n" FIRST " 2 X\tY\n", HEADER "1 1\n" FIRST " 0 bad\xf0\x9f\n",
        HEADER "1 1\n" FIRST " 0 bad\xed\xa0\x80\n", HEADER "0 1\n" FIRST " 1 name",
        HEADER "0 2\n" SECOND " 1 p\n" FIRST " 0 q\n"
    };
    for (size_t i = 0; i < sizeof bad / sizeof *bad; ++i) {
        FILE *f = fopen(PATH, "w");
        CHECK(f && fputs(bad[i], f) >= 0 && !fclose(f));
        CHECK(!devices_read(PATH, &copy) && copy.ready && copy.count == 4);
    }
    CHECK(!unlink(PATH) && !chdir("/") && !rmdir(dir));
    puts("PASS paired phone inventory, names, policy, stable IDs and atomic snapshots");
}
