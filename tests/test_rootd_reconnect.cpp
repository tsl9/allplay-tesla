// Private BlueZ bus, no radio or real phone. Deliver the client callback
// before answering ConnectProfile so a blocking dispatcher fails this test.
#include "rootd_bluetooth.h"
#include "rootd_reconnect.h"
#include "rootd_phones.h"
#include "test_rootd_bluez.h"
#include "test_rootd_fixture.h"
#include <cerrno>

namespace {
constexpr auto phoneService = "00000000-deca-fade-deca-deafdecacafe";
constexpr auto deviceInterface = "org.bluez.Device1";
constexpr auto objectManager = "org.freedesktop.DBus.ObjectManager";
constexpr auto otherPhone = "/org/bluez/hci12/dev_02_00_00_00_00_00";
constexpr auto frontPhone = "/org/bluez/hci0/dev_02_00_00_00_00_01";

void property(DBusMessageIter &props, const char *name, const char *signature, const void *data) {
    DBusMessageIter entry, value;
    CHECK(dbus_message_iter_open_container(&props, DBUS_TYPE_DICT_ENTRY, nullptr, &entry));
    CHECK(dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &name));
    CHECK(dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, signature, &value));
    if (!std::strcmp(signature, "as")) {
        DBusMessageIter ids;
        CHECK(dbus_message_iter_open_container(&value, DBUS_TYPE_ARRAY, "s", &ids));
        CHECK(dbus_message_iter_append_basic(&ids, DBUS_TYPE_STRING, data));
        CHECK(dbus_message_iter_close_container(&value, &ids));
    } else {
        CHECK(dbus_message_iter_append_basic(&value, *signature, data));
    }
    CHECK(dbus_message_iter_close_container(&entry, &value));
    CHECK(dbus_message_iter_close_container(&props, &entry));
}

void controller(DBusMessageIter &objects, const char *path, const char *address) {
    DBusMessageIter object, interfaces, iface, props;
    const char *name = "org.bluez.Adapter1";
    CHECK(dbus_message_iter_open_container(&objects, DBUS_TYPE_DICT_ENTRY, nullptr, &object));
    CHECK(dbus_message_iter_append_basic(&object, DBUS_TYPE_OBJECT_PATH, &path));
    CHECK(dbus_message_iter_open_container(&object, DBUS_TYPE_ARRAY, "{sa{sv}}", &interfaces));
    CHECK(dbus_message_iter_open_container(&interfaces, DBUS_TYPE_DICT_ENTRY, nullptr, &iface));
    CHECK(dbus_message_iter_append_basic(&iface, DBUS_TYPE_STRING, &name));
    CHECK(dbus_message_iter_open_container(&iface, DBUS_TYPE_ARRAY, "{sv}", &props));
    property(props, "Address", "s", &address);
    CHECK(dbus_message_iter_close_container(&iface, &props));
    CHECK(dbus_message_iter_close_container(&interfaces, &iface));
    CHECK(dbus_message_iter_close_container(&object, &interfaces));
    CHECK(dbus_message_iter_close_container(&objects, &object));
}

void phone(DBusMessageIter &objects, const char *path, dbus_bool_t paired, dbus_bool_t blocked,
           const char *uuid = phoneService) {
    DBusMessageIter object, interfaces, iface, props;
    CHECK(dbus_message_iter_open_container(&objects, DBUS_TYPE_DICT_ENTRY, nullptr, &object));
    CHECK(dbus_message_iter_append_basic(&object, DBUS_TYPE_OBJECT_PATH, &path));
    CHECK(dbus_message_iter_open_container(&object, DBUS_TYPE_ARRAY, "{sa{sv}}", &interfaces));
    CHECK(dbus_message_iter_open_container(&interfaces, DBUS_TYPE_DICT_ENTRY, nullptr, &iface));
    CHECK(dbus_message_iter_append_basic(&iface, DBUS_TYPE_STRING, &deviceInterface));
    CHECK(dbus_message_iter_open_container(&iface, DBUS_TYPE_ARRAY, "{sv}", &props));
    const std::string full(path);
    const auto parent = full.substr(0, full.rfind('/'));
    const char *adapter = parent.c_str();
    auto mac = full.substr(full.rfind("dev_") + 4);
    for (auto &c : mac) if (c == '_') c = ':';
    const char *address = mac.c_str();
    const dbus_uint32_t cod = 0x0200;
    const dbus_bool_t no = FALSE;
    property(props, "Adapter", "o", &adapter);
    property(props, "Address", "s", &address);
    property(props, "Class", "u", &cod);
    property(props, "Paired", "b", &paired);
    property(props, "Bonded", "b", &paired);
    property(props, "Blocked", "b", &blocked);
    property(props, "Connected", "b", &no);
    property(props, "ServicesResolved", "b", &no);
    property(props, "UUIDs", "as", &uuid);
    CHECK(dbus_message_iter_close_container(&iface, &props));
    CHECK(dbus_message_iter_close_container(&interfaces, &iface));
    CHECK(dbus_message_iter_close_container(&object, &interfaces));
    CHECK(dbus_message_iter_close_container(&objects, &object));
}

struct Reconnect : Bluez {
    const char *rearAddress = testAdapter.address;
    bool eligible = false;
    bool outOfRange = false;
    bool second = false, rejectRemoval = false;
    unsigned removals = 0;
    std::string monitor;
    unsigned queries = 0, attemptsToConnect = 0;
    int peer = -1;

    void inventory(DBusMessage *reply) {
        ++queries;
        DBusMessageIter args, objects;
        dbus_message_iter_init_append(reply, &args);
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{oa{sa{sv}}}", &objects));
        controller(objects, "/org/bluez/hci0", "02:00:00:AB:CD:02");
        phone(objects, frontPhone, TRUE, FALSE);
        phone(objects, "/org/bluez/hci0/dev_02_00_00_00_00_00", TRUE, FALSE);
        controller(objects, testAdapter.path, rearAddress);
        phone(objects, "/org/bluez/hci12/dev_02_00_00_00_00_02", FALSE, FALSE);
        phone(objects, "/org/bluez/hci12/dev_02_00_00_00_00_03", TRUE, TRUE);
        phone(objects, "/org/bluez/hci12/dev_02_00_00_00_00_05", TRUE, FALSE, WIRELESS_IAP_UUID);
        if (eligible) phone(objects, device, TRUE, FALSE);
        if (second) phone(objects, otherPhone, TRUE, FALSE);
        CHECK(dbus_message_iter_close_container(&args, &objects));
    }

    void connectPhone(DBusMessage *request) {
        CHECK(eligible && queries && dbus_message_has_path(request, device));
        CHECK(isDefault && profiles.count(client) && peer < 0);
        ++attemptsToConnect;
        const char *uuid = nullptr;
        CHECK(dbus_message_has_signature(request, "s") &&
              dbus_message_get_args(request, nullptr, DBUS_TYPE_STRING, &uuid, DBUS_TYPE_INVALID));
        CHECK(!std::strcmp(uuid, phoneService));
        int pair[2];
        CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
        call(bus, client, "NewConnection", false, pair[0], false, frontPhone);
        close(pair[1]);
        CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
        call(bus, client, "NewConnection", true, pair[0]);
        peer = pair[1];
        pollfd p{peer, POLLIN, 0};
        CHECK(poll(&p, 1, 1500) == 1);
        unsigned char marker[6];
        CHECK(recv(peer, marker, sizeof marker, MSG_DONTWAIT) == 6);
        CHECK(!std::memcmp(marker, "\xff\x55\x02\x00\xee\x10", sizeof marker));
    }

    void pump() {
        CHECK(dbus_connection_read_write(bus, 10));
        while (auto *m = dbus_connection_pop_message(bus)) {
            if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_METHOD_CALL &&
                !dbus_message_has_path(m, "/org/bluez")) {
                bool query = monitor == dbus_message_get_sender(m);
                CHECK(query || owner == dbus_message_get_sender(m));
                auto *reply = dbus_message_new_method_return(m);
                CHECK(reply);
                if (dbus_message_is_method_call(m, objectManager, "GetManagedObjects")) {
                    CHECK(dbus_message_has_path(m, "/") && dbus_message_has_signature(m, ""));
                    inventory(reply);
                } else if (dbus_message_is_method_call(m, "org.bluez.Adapter1", "RemoveDevice")) {
                    CHECK(query && dbus_message_has_path(m, testAdapter.path) && second);
                    const char *path = nullptr;
                    CHECK(dbus_message_get_args(m, nullptr, DBUS_TYPE_OBJECT_PATH, &path, DBUS_TYPE_INVALID));
                    CHECK(!std::strcmp(path, otherPhone));
                    ++removals;
                    if (rejectRemoval) {
                        dbus_message_unref(reply);
                        reply = dbus_message_new_error(m, "org.bluez.Error.Failed", "mock failure");
                        CHECK(reply);
                    } else second = false;
                } else {
                    CHECK(!query && dbus_message_is_method_call(m, deviceInterface, "ConnectProfile"));
                    if (outOfRange) {
                        ++attemptsToConnect;
                        dbus_message_unref(reply);
                        reply = dbus_message_new_error(m, "org.bluez.Error.Failed", "out of range");
                        CHECK(reply);
                    } else connectPhone(m);
                }
                if (!dbus_message_get_no_reply(m)) {
                    CHECK(dbus_connection_send(bus, reply, nullptr));
                    dbus_connection_flush(bus);
                }
                dbus_message_unref(reply);
            } else handle(m);
            dbus_message_unref(m);
        }
    }

    template<class Operation> void manage(Operation operation) {
        std::atomic<bool> running{true};
        std::thread service([&] { while (running) pump(); });
        operation();
        running = false;
        service.join();
    }

    void wait(std::chrono::milliseconds interval, bool untilConnected = false) {
        const auto deadline = std::chrono::steady_clock::now() + interval;
        while (std::chrono::steady_clock::now() < deadline && !(untilConnected && peer >= 0))
            pump();
    }

    void start(const Fixture &fixture, bool hasPhone) {
        threaded = true;
        eligible = hasPhone;
        fixture.configure();
        manage([] { CHECK(rootd_bluetooth_start(&testAdapter)); });
        CHECK(rootd_bluetooth_running() && isDefault && profiles.count(client));
    }

    void stop() {
        rootd_reconnect_ready(false);
        rootd_iap2_receiver(RX_STOPPED);
        manage([] { rootd_bluetooth_stop(); });
        CHECK(!rootd_bluetooth_running() && !registered && profiles.empty());
        if (peer >= 0) close(peer);
    }
};

void timeoutBlock() {
    Bluez b;
    auto front = testAdapter;
    front.role = ADAPTER_FRONT;
    const char *owner = dbus_bus_get_unique_name(b.bus);
    std::strcpy(front.owner, owner);
    rootd_reconnect_start(b.bus, owner, true, &front);
    auto disconnect = [&](const char *reason, const char *sender) {
        const char *detail = "mock";
        auto *m = dbus_message_new_signal(device, deviceInterface, "Disconnected");
        CHECK(m && dbus_message_set_sender(m, sender));
        CHECK(dbus_message_append_args(m, DBUS_TYPE_STRING, &reason, DBUS_TYPE_STRING, &detail,
                                       DBUS_TYPE_INVALID));
        rootd_reconnect_event(m);
        dbus_message_unref(m);
    };
    auto update = [&](const char *path, const char *key, dbus_bool_t value) {
        auto *m = dbus_message_new_signal(path, DBUS_INTERFACE_PROPERTIES, "PropertiesChanged");
        CHECK(m && dbus_message_set_sender(m, owner));
        DBusMessageIter args, data;
        dbus_message_iter_init_append(m, &args);
        CHECK(dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &deviceInterface));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &data));
        property(data, key, "b", &value);
        CHECK(dbus_message_iter_close_container(&args, &data));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "s", &data));
        CHECK(dbus_message_iter_close_container(&args, &data));
        rootd_reconnect_event(m);
        dbus_message_unref(m);
    };
    FrontBlock event{};
    auto take = [&] { return rootd_reconnect_take_block(&front, &event); };
    const char *timeout = "org.bluez.Reason.Timeout";
    update(device, "Blocked", true);
    CHECK(!take());
    disconnect("org.bluez.Reason.Local", owner);
    update(device, "Blocked", true);
    CHECK(!take()); // wait for the native logs before attempting classification
    rootd_reconnect_cancel_block();
    CHECK(!take());
    disconnect("org.bluez.Reason.Remote", owner);
    update(device, "Blocked", true);
    std::this_thread::sleep_for(1050ms);
    CHECK(take() && !event.timeout && event.wall_ms > 0 && event.mono_ms > 0);
    CHECK(!std::strcmp(event.id, "02_00_00_00_00_01") && !take());
    disconnect("org.bluez.Reason.Unknown", owner);
    update(device, "Blocked", true);
    CHECK(!take());
    disconnect(timeout, ":99.99");
    update(device, "Blocked", true);
    CHECK(!take());
    disconnect(timeout, owner);
    update(otherPhone, "Blocked", true);
    CHECK(!take());
    update(device, "Blocked", true);
    update(device, "Paired", false);
    CHECK(!take());
    disconnect(timeout, owner);
    update(device, "Blocked", true);
    update(device, "Blocked", false);
    CHECK(!take());
    disconnect(timeout, owner);
    update(device, "Blocked", true);
    auto other = front;
    std::strcpy(other.owner, ":1.4096");
    CHECK(!rootd_reconnect_take_block(&other, &event));
    CHECK(!take());
    disconnect(timeout, owner);
    disconnect("org.bluez.Reason.Local", owner);
    update(device, "Blocked", true);
    CHECK(!take());
    disconnect(timeout, owner);
    update(device, "Blocked", true);
    CHECK(rootd_reconnect_forget("02_00_00_00_00_01", &front));
    rootd_reconnect_forgotten();
    CHECK(!take());
    disconnect(timeout, owner);
    update(device, "Connected", false);
    update(device, "Blocked", true);
    CHECK(take() && event.timeout && !std::strcmp(event.id, "02_00_00_00_00_01"));
    CHECK(!take());
    disconnect(timeout, owner);
    update(device, "Blocked", true);
    CHECK(!take());
    rootd_reconnect_stop();
}

// Drive the dispatcher steps separately so a hotspot switch can land in the
// middle of a NewConnection callback without depending on thread scheduling.
void hotspotHandoff(const Fixture &fixture) {
    Bluez b;
    rootd_reconnect_start(b.bus, dbus_bus_get_unique_name(b.bus), true, &testAdapter);
    rootd_iap2_receiver(RX_IDLE);
    fixture.configure();
    rootd_reconnect_ready(true);
    rootd_reconnect_tick();
    auto change = [&] {
        rootd_reconnect_ready(false);
        rootd_iap2_clear_config();
        rootd_reconnect_hotspot_changed();
        fixture.configure("replacement");
        rootd_reconnect_ready(true);
    };
    auto connect = [](const char *path) {
        int pair[2];
        CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
        CHECK(rootd_iap2_connect(path, device, pair[0]));
        pollfd p{pair[1], POLLIN, 0};
        unsigned char marker[6];
        CHECK(poll(&p, 1, 1500) == 1 && recv(pair[1], marker, sizeof marker, MSG_DONTWAIT) == 6);
        return pair[1];
    };
    auto check = [](int fd, bool alive) {
        unsigned char data[256];
        ssize_t n;
        do n = recv(fd, data, sizeof data, MSG_DONTWAIT); while (n > 0);
        if (alive) CHECK(n < 0 && errno == EAGAIN);
        else { CHECK(n == 0); close(fd); }
    };

    CHECK(rootd_reconnect_accept(device, false));
    int old = connect(wireless);
    change(); // Old snapshot copied, link not yet recorded.
    rootd_reconnect_link(device);
    rootd_reconnect_tick();
    check(old, false);
    CHECK(!rootd_reconnect_blocker());
    CHECK(rootd_reconnect_accept(otherPhone, false));

    CHECK(rootd_reconnect_accept(device, false));
    old = connect(wireless);
    rootd_reconnect_link(device);
    CHECK(rootd_reconnect_accept(device, false));
    change(); // Second profile accepted, new snapshot not yet copied.
    int fresh = connect(carplay);
    rootd_reconnect_link(device);
    rootd_reconnect_tick();
    check(old, false);
    check(fresh, true);
    CHECK(rootd_reconnect_blocker() && !std::strcmp(rootd_reconnect_blocker(), "iap2-handoff"));
    CHECK(!rootd_reconnect_accept(otherPhone, false));

    rootd_iap2_receiver(RX_CONNECTING);
    change();
    rootd_reconnect_tick();
    check(fresh, true);
    rootd_iap2_receiver(RX_ACTIVE);
    rootd_reconnect_tick();
    change();
    rootd_reconnect_tick();
    check(fresh, true);
    rootd_iap2_receiver(RX_IDLE);
    // The replacement can connect before the first idle tick.
    CHECK(rootd_reconnect_accept(device, false));
    int replacement = connect(wireless);
    rootd_reconnect_link(device);
    rootd_reconnect_tick();
    check(fresh, false);
    check(replacement, true);
    rootd_reconnect_ready(false);
    rootd_iap2_clear_config();
    rootd_reconnect_hotspot_changed();
    rootd_reconnect_tick();
    check(replacement, false);
    rootd_reconnect_stop();
    rootd_iap2_stop();
    std::puts("PASS hotspot changes retire stale handshakes and preserve fresh and projecting links");
}

void deviceActions(const Fixture &fixture) {
    Reconnect b;
    b.second = true;
    b.start(fixture, true);
    DBusConnection *mainBus = connectBus();
    b.monitor = dbus_bus_get_unique_name(mainBus);
    char dir[] = "/tmp/allplay-phones-XXXXXX";
    CHECK(mkdtemp(dir));
    std::string file = std::string(dir) + "/devices";
    PairedDevices list{};
    auto update = [&](const DeviceCommand *action = nullptr, const AllplayAdapter *adapter = &testAdapter) {
        b.manage([&] { rootd_phones_sync(mainBus, file.c_str(), getegid(), action, adapter); });
        if (!adapter || std::strcmp(adapter->address, b.rearAddress))
            CHECK(access(file.c_str(), F_OK) != 0);
        else CHECK(devices_read(file.c_str(), &list) && !std::strcmp(list.adapter, adapter->address));
    };
    auto command = [](const char *id, bool forget) {
        DeviceCommand result{};
        std::strcpy(result.id, id);
        result.forget = forget;
        std::strcpy(result.adapter, testAdapter.address);
        return result;
    };
    auto connect = command("02_00_00_00_00_01", false), forget = command("02_00_00_00_00_00", true);
    auto blocked = command("02_00_00_00_00_03", false), absent = command("02_00_00_00_00_02", true);
    rootd_iap2_receiver(RX_IDLE);
    rootd_reconnect_ready(false);
    update();
    CHECK(!list.ready && list.count == 4);
    // A reused HCI index alone is insufficient to publish a list or remove a bond.
    b.rearAddress = "02:00:00:AB:CD:03";
    update(&forget);
    CHECK(!b.removals);
    b.rearAddress = testAdapter.address;
    update();
    update(&connect);
    CHECK(list.items[1].flags & DEVICE_CONNECT_FAILED);
    rootd_reconnect_ready(true);
    update(&blocked);
    CHECK(list.ready && (list.items[2].flags & DEVICE_BLOCKED));
    update(&absent);
    CHECK(!b.removals && !b.attemptsToConnect);
    // The first entry is also eligible. Only a manual choice dials #01 first.
    b.outOfRange = true;
    update(&connect);
    b.wait(450ms);
    update();
    CHECK(b.attemptsToConnect == 1 && (list.items[1].flags & DEVICE_CONNECT_FAILED));
    b.outOfRange = false;
    update(&connect);
    b.wait(1200ms, true);
    CHECK(b.peer >= 0 && b.attemptsToConnect == 2);
    update();
    CHECK(!list.ready && (list.items[1].flags & DEVICE_CONNECTING));
    rootd_iap2_receiver(RX_ACTIVE);
    b.wait(200ms);
    update();
    CHECK(list.items[1].flags & DEVICE_ACTIVE);
    DeviceCommand active{connect};
    active.forget = true;
    update(&active);
    CHECK(!b.removals);
    b.rejectRemoval = true;
    update(&forget);
    CHECK(b.removals == 1 && list.count == 4 && (list.items[0].flags & DEVICE_REMOVE_FAILED));
    b.rejectRemoval = false;
    update(&forget);
    CHECK(b.removals == 2 && list.count == 3 && (list.items[0].flags & DEVICE_ACTIVE));
    update(&forget);
    CHECK(b.removals == 2 && b.attemptsToConnect == 2);
    b.stop();
    // A queued command for the old adapter cannot remove the same phone from
    // the new adapter, even after its device list has been published.
    AllplayAdapter next = testAdapter;
    next.address[16] = '3';
    b.rearAddress = next.address;
    b.second = true;
    update(nullptr, &next);
    update(&forget, &next);
    CHECK(!list.ready && b.removals == 2);
    std::strcpy(forget.adapter, next.address);
    update(&forget, &next); // Removing a bond remains available with advertising off.
    CHECK(!list.ready && b.removals == 3 && list.count == 3);
    update(nullptr, nullptr);
    CHECK(access(file.c_str(), F_OK) != 0 && rmdir(dir) == 0);
    closeBus(mainBus);
    std::puts("PASS device list to directed connection, failed retry, active session guard, scoped unpair and removal failure");
}
} // namespace

int main(int argc, char **argv) {
    if (!usePrivateBus(argc, argv)) return 2;
    alarm(45);
    Fixture fixture;
    timeoutBlock();
    hotspotHandoff(fixture);
    deviceActions(fixture);
    {
        Reconnect b;
        b.start(fixture, false);
        rootd_iap2_receiver(RX_IDLE);
        rootd_reconnect_ready(true);
        b.wait(3500ms);
        CHECK(b.queries && !b.attemptsToConnect);
        b.stop();
    }
    {
        Reconnect b;
        b.start(fixture, true);
        rootd_iap2_receiver(RX_IDLE);
        rootd_reconnect_ready(false);
        b.wait(2500ms);
        CHECK(!b.attemptsToConnect);
        rootd_iap2_receiver(RX_ACTIVE);
        rootd_reconnect_ready(true);
        b.wait(2500ms);
        CHECK(!b.attemptsToConnect);
        rootd_iap2_receiver(RX_STOPPED);
        b.wait(2500ms);
        CHECK(!b.attemptsToConnect);
        rootd_iap2_receiver(RX_IDLE);
        b.wait(6s, true);
        CHECK(b.attemptsToConnect == 1 && b.peer >= 0);
        rootd_iap2_receiver(RX_ACTIVE);
        b.wait(2500ms);
        CHECK(b.attemptsToConnect == 1);
        // The projection ends while Bluetooth is still connected. Retire
        // that FD, survive a failed page, then resume without a UI toggle.
        b.outOfRange = true;
        rootd_iap2_receiver(RX_IDLE);
        b.wait(3200ms);
        // The fake phone never replies to DETECT. Drain retransmissions
        // queued before disconnect and still require EOF, never EAGAIN.
        unsigned char buffer[256];
        ssize_t n = recv(b.peer, buffer, sizeof buffer, MSG_DONTWAIT);
        CHECK(n >= 0 && n % 6 == 0);
        for (ssize_t i = 0; i < n; i += 6)
            CHECK(!std::memcmp(buffer + i, "\xff\x55\x02\x00\xee\x10", 6));
        CHECK(recv(b.peer, buffer, sizeof buffer, MSG_DONTWAIT) == 0);
        close(b.peer);
        b.peer = -1;
        CHECK(b.attemptsToConnect == 2);
        b.outOfRange = false;
        rootd_iap2_receiver(RX_IDLE);
        b.wait(5500ms, true);
        CHECK(b.attemptsToConnect == 3 && b.peer >= 0);
        b.stop();
    }
    std::puts("PASS paired phone reconnect, adapter and UUID filtering, receiver gates, out of range, return and iAP2");
}
