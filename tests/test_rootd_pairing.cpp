// Exercise the native incoming phone mode on a private bus. No radio, real
// adapter, user settings or system bus are involved.
#include "rootd_pairing.h"
#include "rootd_bluetooth.h"
#include "test_rootd_bluez.h"

namespace {
constexpr auto rearName = "com.tesla.BluetoothStackRear";
constexpr auto rearPath = "/BluetoothStackRear";
constexpr auto stack = "com.tesla.BluetoothStack";
constexpr auto objects = "org.freedesktop.DBus.ObjectManager";
constexpr auto address = "02:00:00:AB:CD:01";
constexpr auto otherAddress = "02:00:00:AB:CD:02";

void variant(DBusMessageIter &it, const char *type, const void *data) {
    DBusMessageIter v;
    CHECK(dbus_message_iter_open_container(&it, DBUS_TYPE_VARIANT, type, &v));
    CHECK(dbus_message_iter_append_basic(&v, *type, data));
    CHECK(dbus_message_iter_close_container(&it, &v));
}

void property(DBusMessageIter &it, const char *name, const char *type, const void *data) {
    DBusMessageIter entry;
    CHECK(dbus_message_iter_open_container(&it, DBUS_TYPE_DICT_ENTRY, nullptr, &entry));
    CHECK(dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &name));
    variant(entry, type, data);
    CHECK(dbus_message_iter_close_container(&it, &entry));
}

struct PairingTest : Bluez {
    DBusConnection *client = connectBus(), *native = nullptr;
    bool front = false;
    const char *nativeAddress = address, *bluezAddress = address;
    const char *incomingError = nullptr;
    std::string changes;
    unsigned additions = 0, addressReads = 0;

    ~PairingTest() {
        if (native) closeBus(native);
        closeBus(client);
    }

    void installStack(const char *mac = address, bool isFront = false) {
        front = isFront;
        CHECK(!native);
        nativeAddress = mac;
        native = connectBus();
        CHECK(dbus_bus_request_name(native, front ? stack : rearName, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
    }

    void handleCall(DBusConnection *service, DBusMessage *m) {
        if (service == bus && dbus_message_has_path(m, "/org/bluez")) {
            handle(m);
            return;
        }
        if (owner.empty()) CHECK(dbus_message_has_sender(m, dbus_bus_get_unique_name(client)));
        else {
            CHECK(isDefault == !front && registered == !front);
            CHECK(profiles.size() == 3 && dbus_message_has_sender(m, owner.c_str()));
        }
        CHECK(dbus_message_has_path(m, service == native ? (front ? "/BluetoothStack" : rearPath) : testAdapter.path));
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        if (dbus_message_is_method_call(m, DBUS_INTERFACE_PROPERTIES, "Get")) {
            const char *iface = nullptr, *name = nullptr;
            CHECK(dbus_message_has_signature(m, "ss") &&
                  dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &iface,
                                        DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID));
            CHECK(!std::strcmp(iface, service == native ? stack : "org.bluez.Adapter1"));
            CHECK(!std::strcmp(name, service == native ? "adapterAddress" : "Address"));
            ++addressReads;
            const char *value = service == native ? nativeAddress : bluezAddress;
            DBusMessageIter args;
            dbus_message_iter_init_append(reply, &args);
            variant(args, "s", &value);
        } else {
            // Fail on any direct Device1 write or unrelated category change.
            CHECK(service == native && dbus_message_is_method_call(m, stack, "setIncomingConnectionMode"));
            const char *type = nullptr;
            dbus_bool_t enabled = FALSE;
            CHECK(dbus_message_has_signature(m, "sb") &&
                  dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &type,
                                        DBUS_TYPE_BOOLEAN, &enabled, DBUS_TYPE_INVALID));
            CHECK(!std::strcmp(type, "phone"));
            changes += enabled ? '+' : '-';
            if (incomingError) {
                dbus_message_unref(reply);
                reply = dbus_message_new_error(m, incomingError, "simulated failure");
                CHECK(reply);
            }
        }
        if (!dbus_message_get_no_reply(m)) {
            CHECK(dbus_connection_send(service, reply, nullptr));
            dbus_connection_flush(service);
        }
        dbus_message_unref(reply);
    }

    template<class Op> void drive(Op operation) {
        std::atomic<bool> done{false};
        std::thread services([&] {
            do {
                for (auto *c : {bus, native}) {
                    if (!c) continue;
                    CHECK(dbus_connection_read_write(c, 2));
                    while (auto *m = dbus_connection_pop_message(c)) {
                        if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_METHOD_CALL)
                            handleCall(c, m);
                        dbus_message_unref(m);
                    }
                }
            } while (!done);
        });
        operation();
        const auto end = std::chrono::steady_clock::now() + 100ms;
        do {
            CHECK(dbus_connection_read_write(client, 5));
            while (auto *m = dbus_connection_pop_message(client)) {
                if (dbus_message_is_signal(m, objects, "InterfacesAdded")) ++additions;
                rootd_pairing_event(m);
                dbus_message_unref(m);
            }
        } while (std::chrono::steady_clock::now() < end);
        done = true;
        services.join();
    }

    void start(const AllplayAdapter &adapter = testAdapter) {
        drive([&] { rootd_pairing_start(client, dbus_bus_get_unique_name(bus), &adapter); });
    }

    void stop() { drive([] { rootd_pairing_stop(); }); }

    void update(const char *path, const char *name, const char *type, const void *value) {
        auto *m = dbus_message_new_signal(path, DBUS_INTERFACE_PROPERTIES, "PropertiesChanged");
        CHECK(m);
        DBusMessageIter args, props, empty;
        const char *iface = "org.bluez.Device1";
        dbus_message_iter_init_append(m, &args);
        CHECK(dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &iface));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &props));
        property(props, name, type, value);
        CHECK(dbus_message_iter_close_container(&args, &props));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "s", &empty));
        CHECK(dbus_message_iter_close_container(&args, &empty));
        CHECK(dbus_connection_send(bus, m, nullptr));
        dbus_message_unref(m);
        dbus_connection_flush(bus);
    }

    void removeDevice(const char *path) {
        auto *m = dbus_message_new_signal("/", objects, "InterfacesRemoved");
        const char *iface = "org.bluez.Device1";
        const char **ifaces = &iface;
        CHECK(m && dbus_message_append_args(m, DBUS_TYPE_OBJECT_PATH, &path,
            DBUS_TYPE_ARRAY, DBUS_TYPE_STRING, &ifaces, 1, DBUS_TYPE_INVALID));
        CHECK(dbus_connection_send(bus, m, nullptr));
        dbus_message_unref(m);
        dbus_connection_flush(bus);
    }

    void addDevice(DBusConnection *from, const char *path, dbus_uint32_t cod, dbus_bool_t blocked) {
        auto *m = dbus_message_new_signal("/", objects, "InterfacesAdded");
        CHECK(m);
        // Force delivery of the impersonation attempt even with sender match rules.
        if (from != bus) CHECK(dbus_message_set_destination(m, dbus_bus_get_unique_name(client)));
        DBusMessageIter args, interfaces, entry, props;
        dbus_message_iter_init_append(m, &args);
        CHECK(dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &path));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sa{sv}}", &interfaces));
        CHECK(dbus_message_iter_open_container(&interfaces, DBUS_TYPE_DICT_ENTRY, nullptr, &entry));
        const char *iface = "org.bluez.Device1";
        CHECK(dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &iface));
        CHECK(dbus_message_iter_open_container(&entry, DBUS_TYPE_ARRAY, "{sv}", &props));
        const dbus_bool_t paired = FALSE;
        if (cod) property(props, "Class", "u", &cod);
        property(props, "Paired", "b", &paired);
        property(props, "Blocked", "b", &blocked);
        CHECK(dbus_message_iter_close_container(&entry, &props));
        CHECK(dbus_message_iter_close_container(&interfaces, &entry));
        CHECK(dbus_message_iter_close_container(&args, &interfaces));
        CHECK(dbus_connection_send(from, m, nullptr));
        dbus_connection_flush(from);
        dbus_message_unref(m);
    }
};

void testNativePairing(bool directQca) {
    auto adapter = testAdapter;
    adapter.role = ADAPTER_FRONT;
    adapter.native_bcm = !directQca;
    adapter.direct_qca = directQca;
    {
        // The native front uses the stock phone mode and the vehicle's agent together.
        PairingTest b;
        b.installStack(address, true);
        b.drive([&] { CHECK(rootd_bluetooth_start(&adapter)); });
        CHECK(b.changes == "+" && b.addressReads == 2 && !b.registered && !b.isDefault);
        b.addDevice(b.bus, device, 0x200, TRUE);
        b.drive([] {});
        CHECK(b.changes == "+"); // Explicitly blocked. Never override.
        b.drive([] { rootd_bluetooth_stop(); });
        CHECK(b.changes == "+-" && b.profiles.empty());
    }
    {
        PairingTest b;
        b.installStack(otherAddress, true);
        b.start(adapter);
        b.stop();
        CHECK(b.addressReads == 2 && b.changes.empty());
    }
    {
        PairingTest b;
        b.installStack(address, true);
        b.incomingError = DBUS_ERROR_ACCESS_DENIED;
        b.start(adapter);
        b.drive([] { rootd_pairing_resume(); rootd_pairing_tick(); });
        b.stop();
        CHECK(b.changes == "+"); // No retry or cleanup for a denied request.
    }
    {
        PairingTest b;
        b.start(adapter);
        b.installStack(address, true);
        b.drive([] {});
        CHECK(b.changes == "+");
        b.drive([] { rootd_pairing_resume(); rootd_pairing_tick(); });
        b.stop();
        CHECK(b.changes == "++-");
    }
}
} // namespace

int main(int argc, char **argv) {
    if (!usePrivateBus(argc, argv)) return 2;
    {
        // Exercise the production registration order and dispatcher as well
        // as the isolated signal parser. A failed agent must not open access.
        PairingTest b;
        b.installStack();
        b.failure = Bluez::Failure::DefaultAgent;
        b.drive([] { CHECK(!rootd_bluetooth_start(&testAdapter)); });
        CHECK(b.changes.empty() && b.profiles.empty() && !b.registered);
        b.owner.clear();
        b.failure = Bluez::Failure::None;
        b.drive([] { CHECK(rootd_bluetooth_start(&testAdapter)); });
        CHECK(b.changes == "+");
        b.addDevice(b.bus, device, 0x200, FALSE);
        for (int i = 0; i < 10 && b.changes == "+"; ++i) b.drive([] {});
        CHECK(b.changes == "++");
        b.drive([] { rootd_bluetooth_stop(); });
        CHECK(b.changes == "++-" && !b.registered && b.profiles.empty());
    }
    {
        PairingTest b;
        b.start();
        b.stop();
        CHECK(b.changes.empty());
    }
    for (bool directQca : {false, true}) testNativePairing(directQca);
    for (auto role : {ADAPTER_FRONT, ADAPTER_UNKNOWN}) {
        PairingTest b;
        b.installStack();
        auto adapter = testAdapter;
        adapter.role = role;
        b.start(adapter);
        b.drive([] { rootd_pairing_resume(); rootd_pairing_tick(); });
        b.stop();
        CHECK(!b.addressReads && b.changes.empty());
    }
    {
        PairingTest b;
        b.installStack();
        auto adapter = testAdapter;
        std::strcpy(adapter.owner, dbus_bus_get_unique_name(b.native));
        b.start(adapter);
        b.stop();
        CHECK(!b.addressReads && b.changes.empty());
    }
    {
        // The same kernel name and native service can now identify a different
        // controller. Even matching live addresses must not change its mode.
        PairingTest b;
        b.installStack();
        b.start();
        CHECK(b.changes == "+");
        b.bluezAddress = b.nativeAddress = otherAddress;
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        b.stop();
        CHECK(b.changes == "+");
    }
    {
        PairingTest b;
        b.installStack();
        b.start();
        b.nativeAddress = otherAddress;
        b.stop();
        CHECK(b.changes == "+"); // Never disable a replacement on shutdown.
    }
    {
        PairingTest b;
        b.installStack("02:00:00:ab:cd:01");
        b.start();
        const dbus_uint32_t phone = 0x5a020c;
        const dbus_bool_t blocked = TRUE;
        b.addDevice(b.bus, device, 0, FALSE);
        b.update(device, "Blocked", "b", &blocked);
        b.update(device, "Class", "u", &phone);
        b.drive([] {});
        CHECK(b.changes == "+");
        b.removeDevice(device);
        b.addDevice(b.bus, device, 0, FALSE);
        b.update(device, "Class", "u", &phone);
        b.update(device, "Class", "u", &phone);
        b.drive([] {});
        CHECK(b.changes == "++");
        b.stop();
        CHECK(b.changes == "++-");
    }
    {
        PairingTest b;
        b.installStack("00:00:00:00:00:00");
        b.start();
        CHECK(b.changes.empty());
        b.nativeAddress = "020000ABCD01";
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        b.stop();
        CHECK(b.changes == "+-");
    }
    {
        PairingTest b;
        b.installStack();
        b.incomingError = DBUS_ERROR_ACCESS_DENIED;
        b.start();
        CHECK(b.changes == "+");
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        CHECK(b.additions == 1 && b.changes == "+");
        b.drive([] { rootd_pairing_resume(); rootd_pairing_tick(); });
        b.stop();
        CHECK(b.changes == "+"); // No retry or disable after refusal.
        b.incomingError = nullptr;
        b.start();
        b.stop();
        CHECK(b.changes == "++-"); // A new pairing session may request again.
    }
    {
        PairingTest b;
        b.installStack();
        b.incomingError = DBUS_ERROR_FAILED;
        b.start();
        CHECK(b.changes == "+");
        b.incomingError = nullptr;
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        b.stop();
        CHECK(b.changes == "++-"); // Temporary failure can recover on discovery.
    }
    {
        PairingTest b;
        b.installStack();
        b.start();
        b.incomingError = DBUS_ERROR_ACCESS_DENIED;
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        CHECK(b.changes == "++");
        b.incomingError = nullptr;
        b.addDevice(b.bus, "/org/bluez/hci12/dev_02_00_00_00_00_02", 0x200, FALSE);
        b.drive([] {});
        CHECK(b.additions == 2 && b.changes == "++");
        b.stop();
        CHECK(b.changes == "++-"); // Still undo the successful initial request.
    }
    {
        PairingTest b;
        b.installStack();
        b.incomingError = DBUS_ERROR_ACCESS_DENIED;
        b.start();
        closeBus(b.native);
        b.native = nullptr;
        b.drive([] {});
        CHECK(b.changes == "+");
        b.incomingError = nullptr;
        b.installStack();
        b.drive([] {});
        b.stop();
        CHECK(b.changes == "++-"); // A replacement owner has its own policy.
    }
    {
        PairingTest b;
        b.installStack(otherAddress);
        b.start();
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        b.stop();
        CHECK(b.changes.empty());
    }
    {
        PairingTest b;
        b.installStack();
        b.start();
        CHECK(b.changes == "+");
        auto *other = connectBus();
        b.addDevice(other, device, 0x200, FALSE);
        b.addDevice(b.bus, "/org/bluez/hci1/dev_02_00_00_00_00_02", 0x200, FALSE);
        b.addDevice(b.bus, "/org/bluez/hci12/dev_02_00_00_00_00_03", 0x400, FALSE);
        b.addDevice(b.bus, "/org/bluez/hci12/dev_02_00_00_00_00_04", 0x200, TRUE);
        b.drive([] {});
        CHECK(b.additions && b.changes == "+");
        closeBus(other);

        const auto before = b.additions;
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.addDevice(b.bus, device, 0x200, FALSE);
        b.drive([] {});
        CHECK(b.additions == before + 2 && b.changes == "++");
        b.stop();
        CHECK(b.changes == "++-");
    }
    {
        PairingTest b;
        b.installStack();
        b.start();
        CHECK(b.changes == "+");
        closeBus(b.native);
        b.native = nullptr;
        b.drive([] {});
        CHECK(b.changes == "+");
        b.installStack();
        b.drive([] {});
        CHECK(b.changes == "++");
        b.stop();
        CHECK(b.changes == "++-");
    }
    std::puts("PASS native phone mode, adapter matching, sender, explicit block, duplicate and stack restart");
}
