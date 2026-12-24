#include "test_rootd_bluez.h"

namespace {
unsigned disconnects = 0;
enum class FrontStack { Default, Bcm, DirectQca };

struct ProfileTest : Bluez {
    void start(Failure fault = Failure::None, AdapterRole role = ADAPTER_REAR,
               FrontStack stack = FrontStack::Default) {
        CHECK(profiles.empty() && !registered);
        owner.clear();
        failure = fault;
        attempts = 0;
        auto adapter = testAdapter;
        adapter.role = role;
        adapter.native_bcm = stack == FrontStack::Bcm;
        adapter.direct_qca = stack == FrontStack::DirectQca;
        std::strcpy(adapter.owner, dbus_bus_get_unique_name(bus));
        const bool success = failure == Failure::None || failure == Failure::ClientProfile;
        serve([&] {
            CHECK(rootd_profile_start(&adapter) == success);
            if (success) {
                CHECK(rootd_profile_start(&adapter));
                if (role == ADAPTER_FRONT) {
                    for (auto mode : {FrontStack::Default, FrontStack::Bcm, FrontStack::DirectQca}) {
                        if (mode == stack) continue;
                        auto otherMode = adapter;
                        otherMode.native_bcm = mode == FrontStack::Bcm;
                        otherMode.direct_qca = mode == FrontStack::DirectQca;
                        CHECK(!rootd_profile_start(&otherMode));
                    }
                }
                adapter.address[16] = '2';
                CHECK(!rootd_profile_start(&adapter));
            }
        });
        CHECK(attempts == (fault == Failure::SecondProfile ? 2u : 3u));
        if (success) {
            CHECK(profiles.count(carplay) && profiles.count(wireless));
            const bool needAgent = role != ADAPTER_FRONT || stack == FrontStack::Default;
            CHECK(registered == needAgent && isDefault == needAgent);
        } else CHECK(profiles.empty() && !registered);
    }

    void stop() {
        const auto before = disconnects;
        serve([] { rootd_profile_stop(); rootd_profile_stop(); });
        CHECK(profiles.empty() && !registered && !isDefault);
        CHECK(disconnects == before + unsigned(failure == Failure::None || failure == Failure::ClientProfile));
    }

    void remove(const char *path, const char *iface) {
        auto *m = dbus_message_new_signal("/", "org.freedesktop.DBus.ObjectManager", "InterfacesRemoved");
        const char **names = &iface;
        CHECK(m && dbus_message_append_args(m, DBUS_TYPE_OBJECT_PATH, &path,
              DBUS_TYPE_ARRAY, DBUS_TYPE_STRING, &names, 1, DBUS_TYPE_INVALID));
        CHECK(dbus_connection_send(bus, m, nullptr));
        dbus_message_unref(m);
        dbus_connection_flush(bus);
    }

    void changeAddress(const char *address) {
        auto *m = dbus_message_new_signal(testAdapter.path, DBUS_INTERFACE_PROPERTIES, "PropertiesChanged");
        const char *iface = "org.bluez.Adapter1", *key = "Address";
        DBusMessageIter args, props, entry, value, empty;
        CHECK(m);
        dbus_message_iter_init_append(m, &args);
        CHECK(dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &iface));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &props));
        CHECK(dbus_message_iter_open_container(&props, DBUS_TYPE_DICT_ENTRY, nullptr, &entry));
        CHECK(dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key));
        CHECK(dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &value));
        CHECK(dbus_message_iter_append_basic(&value, DBUS_TYPE_STRING, &address));
        CHECK(dbus_message_iter_close_container(&entry, &value));
        CHECK(dbus_message_iter_close_container(&props, &entry));
        CHECK(dbus_message_iter_close_container(&args, &props));
        CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "s", &empty));
        CHECK(dbus_message_iter_close_container(&args, &empty));
        CHECK(dbus_connection_send(bus, m, nullptr));
        dbus_message_unref(m);
        dbus_connection_flush(bus);
    }
};

void expectRegistrationLost() {
    for (int i = 0; i < 200; ++i) {
        if (!rootd_profile_pump(5)) return;
    }
    CHECK(false);
}

unsigned handedOff = 0;
bool acceptConnection = true;
std::string lastProfile, disconnected;

void exerciseFd(Bluez &b, DBusConnection *from, const char *path, bool malformed = false,
                const char *peer = device) {
    int pair[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    const auto before = handedOff;
    // No outgoing request is pending in this test.
    bool forwarded = from == b.bus && !malformed && std::strcmp(path, client) && !std::strcmp(peer, device);
    b.call(from, path, "NewConnection", forwarded && acceptConnection, pair[0], malformed, peer);
    CHECK(handedOff == before + unsigned(forwarded));
    if (forwarded) CHECK(lastProfile == path);
    // No duplicate of the transferred descriptor should remain open after
    // either the stub or an error path closes the incoming connection.
    pollfd p{pair[1], POLLIN, 0};
    CHECK(poll(&p, 1, 1000) == 1);
    char c;
    if (forwarded && acceptConnection) {
        CHECK(read(pair[1], &c, 1) == 1 && c == 'A');
        CHECK(poll(&p, 1, 1000) == 1);
    }
    CHECK(read(pair[1], &c, 1) == 0);
    close(pair[1]);
}
} // namespace

extern "C" bool rootd_iap2_busy() { return false; }
extern "C" void rootd_iap2_hotspot_changed() {}
extern "C" bool rootd_iap2_keep_current_hotspot(const char *) { return false; }
extern "C" int rootd_iap2_receiver_state() { return RX_STOPPED; }
extern "C" bool rootd_iap2_connect(const char *path, const char *peer, int fd) {
    CHECK(path && peer && !std::strcmp(peer, device) && fd >= 0);
    ++handedOff;
    lastProfile = path;
    if (acceptConnection) CHECK(write(fd, "A", 1) == 1);
    close(fd);
    return acceptConnection;
}

extern "C" void rootd_iap2_disconnect(const char *path, const char *peer) {
    if (!path && !peer) ++disconnects;
    if (path && peer && !std::strcmp(peer, device)) disconnected = path;
}

int main(int argc, char **argv) {
    if (!usePrivateBus(argc, argv)) return 2;
    {
        ProfileTest b;
        auto stale = testAdapter;
        std::strcpy(stale.owner, ":1.999999");
        b.serve([&] { CHECK(!rootd_profile_start(&stale)); });
        CHECK(!b.attempts && !b.registered);
        for (auto fault : {Bluez::Failure::SecondProfile, Bluez::Failure::DefaultAgent}) {
            b.start(fault);
            b.stop();
        }
        b.start(Bluez::Failure::ClientProfile);
        CHECK(!b.profiles.count(client));
        exerciseFd(b, b.bus, wireless);
        b.stop();
        b.start();
        exerciseFd(b, b.bus, client);
        auto *other = connectBus();
        b.call(b.bus, agentPath, "Cancel", true);
        b.call(b.bus, agentPath, "RequestPinCode", true);
        b.call(b.bus, agentPath, "RequestPasskey", true);
        for (auto *peer : {"/org/bluez/hci1/dev_02_00_00_00_00_01",
                           "/org/bluez/hci120/dev_02_00_00_00_00_01"}) {
            b.call(b.bus, agentPath, "RequestPinCode", false, -1, false, peer);
            b.call(b.bus, wireless, "RequestDisconnection", false, -1, false, peer);
            exerciseFd(b, b.bus, wireless, false, peer);
        }
        b.call(other, agentPath, "Cancel", false);
        b.call(other, agentPath, "RequestPasskey", false);
        b.call(other, wireless, "Release", false);
        exerciseFd(b, other, wireless);
        exerciseFd(b, b.bus, wireless, true);
        acceptConnection = false;
        exerciseFd(b, b.bus, carplay);
        acceptConnection = true;
        for (auto *path : {wireless, carplay}) {
            exerciseFd(b, b.bus, path);
            b.call(b.bus, path, "RequestDisconnection", true);
            CHECK(disconnected == path);
        }
        closeBus(other);
        b.stop();
        for (auto *path : {wireless, carplay, client, agentPath}) {
            b.start();
            b.call(b.bus, path, "Release", true);
            b.stop();
        }
        // Native front stacks keep their pairing UI. A stale Agent1 call must
        // neither accept a pairing nor tear down the registered profiles.
        for (auto mode : {FrontStack::Bcm, FrontStack::DirectQca}) {
            b.start(Bluez::Failure::None, ADAPTER_FRONT, mode);
            CHECK(b.profiles.count(client) && !b.registered && !b.isDefault);
            b.call(b.bus, agentPath, "RequestPinCode", false);
            b.call(b.bus, agentPath, "Release", false);
            exerciseFd(b, b.bus, wireless);
            exerciseFd(b, b.bus, carplay);
            b.stop();
        }
        b.start(Bluez::Failure::None, ADAPTER_FRONT);
        b.remove("/org/bluez/hci1", "org.bluez.Adapter1");
        b.remove(testAdapter.path, "org.bluez.AdminPolicySet1");
        b.changeAddress("02:00:00:ab:cd:01");
        exerciseFd(b, b.bus, wireless);
        b.remove(testAdapter.path, "org.bluez.Adapter1");
        expectRegistrationLost();
        b.stop();
        b.start(Bluez::Failure::None, ADAPTER_UNKNOWN);
        b.changeAddress("02:00:00:AB:CD:02");
        expectRegistrationLost();
        b.stop();
        b.start();
        exerciseFd(b, b.bus, carplay);
        // Simulate a BlueZ restart. A new owner cannot inherit old registrations.
    }
    expectRegistrationLost();
    rootd_profile_stop();
    {
        ProfileTest b;
        b.start();
        exerciseFd(b, b.bus, wireless);
        b.stop();
    }
    std::puts("PASS rootd BlueZ profiles, agent, sender checks, FD handoff, disconnect, rollback and restart");
}
