#pragma once
// Run only under dbus-run-session. No Bluetooth device, credentials or
// system bus are used. Exercise the real libdbus UNIX_FD transfer path.
#include "rootd_profile.h"
#include "adapter_address.h"
#include "rootd_iap2.h"
#include <dbus/dbus.h>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <poll.h>
#include <set>
#include <string>
#include <sys/socket.h>
#include <thread>
#include <unistd.h>

namespace {
using namespace std::chrono_literals;
#define CHECK(test) do { if (!(test)) { \
    std::fprintf(stderr, "rootd profile test failed on line %d: %s\n", __LINE__, #test); \
    std::exit(1); } } while (0)

constexpr auto bluez = "org.bluez";
constexpr auto profileManager = "org.bluez.ProfileManager1";
constexpr auto agentManager = "org.bluez.AgentManager1";
constexpr auto profile = "org.bluez.Profile1";
constexpr auto agent = "org.bluez.Agent1";
constexpr auto wireless = "/org/allplay/profile/iap2";
constexpr auto carplay = "/org/allplay/profile/carplay";
constexpr auto client = "/org/allplay/profile/phone";
constexpr auto agentPath = "/org/allplay/agent";
constexpr AllplayAdapter testAdapter{12, "/org/bluez/hci12", "02:00:00:AB:CD:01", ADAPTER_REAR, {}, false, false};
constexpr auto device = "/org/bluez/hci12/dev_02_00_00_00_00_01";

DBusConnection *connectBus() {
    auto *bus = dbus_bus_get_private(DBUS_BUS_SYSTEM, nullptr);
    CHECK(bus && dbus_connection_can_send_type(bus, DBUS_TYPE_UNIX_FD));
    dbus_connection_set_exit_on_disconnect(bus, false);
    return bus;
}

void closeBus(DBusConnection *bus) {
    dbus_connection_close(bus);
    dbus_connection_unref(bus);
}

template<class T> T get(DBusMessageIter &it, int type) {
    T value{};
    CHECK(dbus_message_iter_get_arg_type(&it) == type);
    dbus_message_iter_get_basic(&it, &value);
    return value;
}

void checkProfile(const std::string &path, DBusMessageIter &it) {
    CHECK(path == wireless || path == carplay || path == client);
    CHECK(dbus_message_iter_next(&it));
    auto uuid = get<const char *>(it, DBUS_TYPE_STRING);
    CHECK(!std::strcmp(uuid, path == client ? "00000000-deca-fade-deca-deafdecacafe" :
                          path == carplay ? "ec884348-cd41-40a2-9727-575d50bf1fd3"
                                            : "00000000-deca-fade-deca-deafdecacaff"));
    CHECK(dbus_message_iter_next(&it));
    DBusMessageIter options;
    dbus_message_iter_recurse(&it, &options);
    unsigned channel = 0;
    bool autoConnect = false, authenticated = false;
    std::string role;
    while (dbus_message_iter_get_arg_type(&options) == DBUS_TYPE_DICT_ENTRY) {
        DBusMessageIter entry, value;
        dbus_message_iter_recurse(&options, &entry);
        const std::string name = get<const char *>(entry, DBUS_TYPE_STRING);
        CHECK(dbus_message_iter_next(&entry));
        dbus_message_iter_recurse(&entry, &value);
        if (name == "Channel") channel = get<dbus_uint16_t>(value, DBUS_TYPE_UINT16);
        if (name == "AutoConnect") autoConnect = get<dbus_bool_t>(value, DBUS_TYPE_BOOLEAN);
        if (name == "RequireAuthentication") authenticated = get<dbus_bool_t>(value, DBUS_TYPE_BOOLEAN);
        if (name == "Role") role = get<const char *>(value, DBUS_TYPE_STRING);
        dbus_message_iter_next(&options);
    }
    if (path == client) CHECK(!channel && !autoConnect && authenticated && role == "client");
    else CHECK(channel == (path == carplay ? 4u : 3u) && autoConnect && role == "server");
}

struct Bluez {
    DBusConnection *bus = connectBus();
    std::set<std::string> profiles;
    std::string owner;
    enum class Failure { None, SecondProfile, ClientProfile, DefaultAgent };
    Failure failure = Failure::None;
    bool registered = false, isDefault = false;
    unsigned attempts = 0;

    Bluez() {
        CHECK(dbus_bus_request_name(bus, bluez, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
    }
    ~Bluez() { closeBus(bus); }

    void handle(DBusMessage *m) {
        if (dbus_message_get_type(m) != DBUS_MESSAGE_TYPE_METHOD_CALL) return;
        CHECK(dbus_message_has_path(m, "/org/bluez"));
        if (owner.empty()) owner = dbus_message_get_sender(m);
        CHECK(owner == dbus_message_get_sender(m));
        DBusMessageIter it;
        CHECK(dbus_message_iter_init(m, &it));
        const std::string path = get<const char *>(it, DBUS_TYPE_OBJECT_PATH);
        bool reject = false;
        if (dbus_message_is_method_call(m, profileManager, "RegisterProfile")) {
            CHECK(dbus_message_has_signature(m, "osa{sv}"));
            checkProfile(path, it);
            ++attempts;
            reject = (failure == Failure::SecondProfile && attempts == 2) ||
                     (failure == Failure::ClientProfile && path == client);
            if (!reject) CHECK(profiles.insert(path).second);
        } else if (dbus_message_is_method_call(m, profileManager, "UnregisterProfile")) {
            CHECK(profiles.erase(path) == 1);
        } else if (dbus_message_is_method_call(m, agentManager, "RegisterAgent")) {
            CHECK(path == agentPath && !registered && dbus_message_iter_next(&it));
            CHECK(!std::strcmp(get<const char *>(it, DBUS_TYPE_STRING), "NoInputNoOutput"));
            registered = true;
        } else if (dbus_message_is_method_call(m, agentManager, "RequestDefaultAgent")) {
            CHECK(path == agentPath && registered && !isDefault);
            reject = failure == Failure::DefaultAgent;
            isDefault = !reject;
        } else if (dbus_message_is_method_call(m, agentManager, "UnregisterAgent")) {
            CHECK(path == agentPath && registered);
            registered = isDefault = false;
        } else {
            CHECK(false);
        }
        if (dbus_message_get_no_reply(m)) return;
        auto *reply = reject ? dbus_message_new_error(m, "org.bluez.Error.Failed", "mock registration failure")
                             : dbus_message_new_method_return(m);
        CHECK(reply && dbus_connection_send(bus, reply, nullptr));
        dbus_connection_flush(bus);
        dbus_message_unref(reply);
    }

    // Serve synchronous manager calls while rootd starts or stops.
    template<class Operation> void serve(Operation operation) {
        std::atomic<bool> finished{false};
        std::thread manager([&] {
            do {
                CHECK(dbus_connection_read_write(bus, 10));
                while (auto *m = dbus_connection_pop_message(bus)) {
                    handle(m);
                    dbus_message_unref(m);
                }
            } while (!finished);
        });
        operation();
        finished = true;
        manager.join();
    }

    bool threaded = false;

    void call(DBusConnection *from, const char *path, const char *member,
              bool success, int fd = -1, bool malformed = false, const char *peer = device) {
        const std::string method(member);
        const bool release = method == "Release" && success;
        const bool pin = method == "RequestPinCode", passkey = method == "RequestPasskey";
        auto *m = dbus_message_new_method_call(owner.c_str(), path,
            !std::strcmp(path, agentPath) ? agent : profile, member);
        CHECK(m);
        if (fd >= 0 || method == "RequestDisconnection" || pin || passkey)
            CHECK(dbus_message_append_args(m, DBUS_TYPE_OBJECT_PATH, &peer, DBUS_TYPE_INVALID));
        if (fd >= 0) {
            CHECK(dbus_message_append_args(m, DBUS_TYPE_UNIX_FD, &fd, DBUS_TYPE_INVALID));
            close(fd);
            if (!malformed) {
                DBusMessageIter args, props;
                dbus_message_iter_init_append(m, &args);
                CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &props));
                CHECK(dbus_message_iter_close_container(&args, &props));
            }
        }
        DBusPendingCall *pending = nullptr;
        CHECK(dbus_connection_send_with_reply(from, m, &pending, 1500) && pending);
        dbus_message_unref(m);
        dbus_connection_flush(from);
        bool active = true;
        while (!dbus_pending_call_get_completed(pending)) {
            if (active && !threaded) active = rootd_profile_pump(0);
            CHECK(dbus_connection_read_write_dispatch(from, 5));
        }
        CHECK(active == !release);
        auto *reply = dbus_pending_call_steal_reply(pending);
        CHECK(reply && !dbus_message_is_error(reply, DBUS_ERROR_NO_REPLY));
        CHECK(dbus_message_get_type(reply) == (success ? DBUS_MESSAGE_TYPE_METHOD_RETURN : DBUS_MESSAGE_TYPE_ERROR));
        if (from != bus) CHECK(dbus_message_is_error(reply, DBUS_ERROR_ACCESS_DENIED));
        else if (malformed) CHECK(dbus_message_is_error(reply, DBUS_ERROR_INVALID_ARGS));
        else if (!success) CHECK(dbus_message_is_error(reply, "org.bluez.Error.Rejected"));
        if (pin && success) {
            const char *value = nullptr;
            CHECK(dbus_message_get_args(reply, nullptr, DBUS_TYPE_STRING, &value, DBUS_TYPE_INVALID));
            CHECK(!std::strcmp(value, "0000"));
        }
        if (passkey && success) {
            dbus_uint32_t value = 1;
            CHECK(dbus_message_get_args(reply, nullptr, DBUS_TYPE_UINT32, &value, DBUS_TYPE_INVALID));
            CHECK(value == 0);
        }
        if (release) {
            // BlueZ has already removed this object; stop must only
            // unregister those still present.
            if (!std::strcmp(path, agentPath)) registered = isDefault = false;
            else CHECK(profiles.erase(path) == 1);
        }
        dbus_message_unref(reply);
        dbus_pending_call_unref(pending);
    }
};


bool usePrivateBus(int argc, char **argv) {
    const char *address = std::getenv("DBUS_SESSION_BUS_ADDRESS");
    if (argc != 2 || std::strcmp(argv[1], "--private-bus") || !address ||
        std::strncmp(address, "unix:", 5) || std::strchr(address, ';')) return false;
    CHECK(!setenv("DBUS_SYSTEM_BUS_ADDRESS", address, 1));
    CHECK(dbus_threads_init_default());
    alarm(20);
    return true;
}
} // namespace
