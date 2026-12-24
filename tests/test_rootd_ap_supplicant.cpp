// Exercise the real libdbus client against a private, in-memory mock service.
#include "rootd_ap_supplicant.h"

#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <string>
#include <thread>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { std::fprintf(stderr, "%d: %s\n", __LINE__, #x); std::abort(); } } while (0)

namespace {
constexpr auto service = "fi.w1.wpa_supplicant1";
constexpr auto root = "/fi/w1/wpa_supplicant1";
constexpr auto iface = "/fi/w1/wpa_supplicant1/Interfaces/3";
constexpr auto network = "/fi/w1/wpa_supplicant1/Interfaces/3/Networks/7";
constexpr auto foreign = "/fi/w1/wpa_supplicant1/Interfaces/3/Networks/8";
constexpr auto dev = "allplayap0";
constexpr auto ssid = "AP 'test'";
constexpr auto secret = "temporary sample";

DBusConnection *connect() {
    auto *c = dbus_bus_get_private(DBUS_BUS_SESSION, nullptr);
    CHECK(c);
    dbus_connection_set_exit_on_disconnect(c, false);
    return c;
}

void close_bus(DBusConnection *c) {
    dbus_connection_close(c);
    dbus_connection_unref(c);
}

void verify_settings(DBusMessage *m, bool profile) {
    CHECK(dbus_message_has_signature(m, "a{sv}"));
    std::map<std::string, std::string> expected = {{"Ifname", dev}, {"Driver", "nl80211"}};
    if (profile) expected = {{"ssid", ssid}, {"psk", secret}, {"mode", "2"}, {"frequency", "5745"},
                              {"proto", "RSN"}, {"key_mgmt", "WPA-PSK"}, {"group", "CCMP"}, {"pairwise", "CCMP"}};
    DBusMessageIter args, dict, entry, value;
    dbus_message_iter_init(m, &args);
    dbus_message_iter_recurse(&args, &dict);
    while (dbus_message_iter_get_arg_type(&dict) == DBUS_TYPE_DICT_ENTRY) {
        dbus_message_iter_recurse(&dict, &entry);
        const char *k;
        dbus_message_iter_get_basic(&entry, &k);
        CHECK(expected.count(k) && dbus_message_iter_next(&entry));
        dbus_message_iter_recurse(&entry, &value);
        if (!std::strcmp(k, "frequency") || !std::strcmp(k, "mode")) {
            dbus_int32_t n;
            CHECK(dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_INT32);
            dbus_message_iter_get_basic(&value, &n);
            CHECK(std::to_string(n) == expected.at(k));
        } else {
            const char *s;
            CHECK(dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_STRING);
            dbus_message_iter_get_basic(&value, &s);
            CHECK(expected.at(k) == s);
        }
        expected.erase(k);
        dbus_message_iter_next(&dict);
    }
    CHECK(expected.empty());
}

enum Case { Normal, Registered, Race, Busy, Denied, SelectFailure, OtherNetwork, OtherDevice, OtherOwner };

struct Mock {
    DBusConnection *bus = connect();
    const Case scenario;
    bool exists, added = false, selected = false;
    int creations = 0, adds = 0, removals = 0, deletes = 0;
    std::atomic<bool> done{false}, complete{false};
    std::thread worker;

    explicit Mock(Case c) : scenario(c), exists(c == Registered || c == Busy || c == OtherDevice) {
        CHECK(dbus_bus_request_name(bus, service, DBUS_NAME_FLAG_DO_NOT_QUEUE | DBUS_NAME_FLAG_ALLOW_REPLACEMENT, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
        worker = std::thread([this] {
            while (!done) {
                CHECK(dbus_connection_read_write(bus, 5));
                while (auto *m = dbus_connection_pop_message(bus)) {
                    if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_METHOD_CALL) answer(m);
                    dbus_message_unref(m);
                }
            }
        });
    }
    ~Mock() {
        done = true;
        worker.join();
        close_bus(bus);
        bool start = scenario != Busy && scenario != Denied && scenario != OtherDevice;
        CHECK(adds == int(start));
        CHECK(creations == int(scenario != Registered && scenario != Busy && scenario != Denied &&
                                scenario != OtherDevice));
        CHECK(removals == int(start && scenario != OtherOwner));
        CHECK(deletes == int(start && scenario != Registered && scenario != Race && scenario != OtherOwner));
    }

    void property(DBusMessage *m, DBusMessage *reply) {
        const char *name, *key;
        CHECK(dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &name, DBUS_TYPE_STRING, &key, DBUS_TYPE_INVALID));
        CHECK(!std::strcmp(name, "fi.w1.wpa_supplicant1.Interface"));
        DBusMessageIter args, value, array;
        dbus_message_iter_init_append(reply, &args);
        if (!std::strcmp(key, "Networks")) {
            CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_VARIANT, "ao", &value));
            CHECK(dbus_message_iter_open_container(&value, DBUS_TYPE_ARRAY, "o", &array));
            if (added || scenario == Busy) {
                const char *path = added ? network : foreign;
                CHECK(dbus_message_iter_append_basic(&array, DBUS_TYPE_OBJECT_PATH, &path));
            }
            CHECK(dbus_message_iter_close_container(&value, &array));
        } else {
            bool object = !std::strcmp(key, "CurrentNetwork");
            const char *s;
            if (object) s = scenario == OtherNetwork ? foreign : network;
            else if (!std::strcmp(key, "State")) s = complete && selected ? "completed" : "disconnected";
            else {
                CHECK(!std::strcmp(key, "Ifname"));
                s = scenario == OtherDevice ? "wlan0" : dev;
            }
            CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_VARIANT, object ? "o" : "s", &value));
            CHECK(dbus_message_iter_append_basic(&value, object ? DBUS_TYPE_OBJECT_PATH : DBUS_TYPE_STRING, &s));
        }
        CHECK(dbus_message_iter_close_container(&args, &value));
    }

    void answer(DBusMessage *m) {
        CHECK(dbus_message_has_destination(m, dbus_bus_get_unique_name(bus)));
        CHECK(!dbus_message_get_auto_start(m));
        const std::string method = dbus_message_get_member(m);
        bool global = method == "GetInterface" || method == "CreateInterface" || method == "RemoveInterface";
        CHECK(dbus_message_has_path(m, global ? root : iface));
        auto *reply = dbus_message_new_method_return(m);
        auto error = [&](const char *code) {
            dbus_message_unref(reply);
            reply = dbus_message_new_error(m, code, "test");
        };
        if (method == "GetInterface") {
            const char *s;
            CHECK(dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &s, DBUS_TYPE_INVALID) && !std::strcmp(s, dev));
            if (scenario == Denied) error(DBUS_ERROR_ACCESS_DENIED);
            else if (!exists) error("fi.w1.wpa_supplicant1.InterfaceUnknown");
            else CHECK(dbus_message_append_args(reply, DBUS_TYPE_OBJECT_PATH, &iface, DBUS_TYPE_INVALID));
        } else if (method == "Get") {
            CHECK(exists);
            property(m, reply);
        } else if (method == "CreateInterface") {
            CHECK(!exists);
            verify_settings(m, false);
            exists = true;
            ++creations;
            if (scenario == Race) error("fi.w1.wpa_supplicant1.InterfaceExists");
            else CHECK(dbus_message_append_args(reply, DBUS_TYPE_OBJECT_PATH, &iface, DBUS_TYPE_INVALID));
        } else if (method == "AddNetwork") {
            CHECK(exists && !added);
            verify_settings(m, true);
            ++adds;
            added = true;
            CHECK(dbus_message_append_args(reply, DBUS_TYPE_OBJECT_PATH, &network, DBUS_TYPE_INVALID));
        } else {
            const char *s;
            CHECK(dbus_message_get_args(m, nullptr, DBUS_TYPE_OBJECT_PATH, &s, DBUS_TYPE_INVALID));
            CHECK(!std::strcmp(s, global ? iface : network));
            if (method == "SelectNetwork") {
                CHECK(added && !selected);
                if (scenario == SelectFailure) error(DBUS_ERROR_ACCESS_DENIED);
                else selected = true;
            } else if (method == "RemoveNetwork") {
                CHECK(added);
                added = false;
                ++removals;
            } else {
                CHECK(method == "RemoveInterface" && exists && !added);
                exists = false;
                ++deletes;
            }
        }
        CHECK(dbus_connection_send(bus, reply, nullptr));
        dbus_message_unref(reply);
        dbus_connection_flush(bus);
    }
};
} // namespace

int main(int argc, char **argv) {
    if (argc == 1) {
        execlp("dbus-run-session", "dbus-run-session", "--", argv[0], "--private-bus", (char *)nullptr);
        return 2;
    }
    const char *address = std::getenv("DBUS_SESSION_BUS_ADDRESS");
    CHECK(argc == 2 && !std::strcmp(argv[1], "--private-bus") && address &&
          !std::strncmp(address, "unix:", 5) && !std::strchr(address, ';'));
    alarm(20);
    CHECK(dbus_threads_init_default());
    auto *client = connect();
    CHECK(!rootd_ap_supplicant_start(client, ssid, "short", 5745));
    CHECK(!rootd_ap_supplicant_start(client, ssid, secret, 0));
    for (auto c : {Normal, Registered, Race, Busy, Denied, SelectFailure, OtherNetwork, OtherDevice, OtherOwner}) {
        Mock mock(c);
        bool ok = c != Busy && c != Denied && c != SelectFailure && c != OtherDevice;
        CHECK(rootd_ap_supplicant_start(client, ssid, secret, 5745) == ok);
        if (ok) {
            CHECK(rootd_ap_supplicant_ready(client) == 0);
            CHECK(!rootd_ap_supplicant_start(client, ssid, secret, 5745));
            mock.complete = true;
            if (c == OtherOwner) {
                CHECK(dbus_bus_request_name(client, service, DBUS_NAME_FLAG_DO_NOT_QUEUE | DBUS_NAME_FLAG_REPLACE_EXISTING, nullptr) ==
                      DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
            }
            CHECK(rootd_ap_supplicant_ready(client) == (c == OtherOwner ? 0 : c == OtherNetwork ? -1 : 1));
        }
        CHECK(rootd_ap_supplicant_stop(client));
        CHECK(rootd_ap_supplicant_stop(client));
    }
    close_bus(client);
}
