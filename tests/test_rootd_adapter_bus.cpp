// A private BlueZ service exercises the policy read/modify/write sequence.
// No management socket, controller or system bus is used.
#include "rootd_adapter.h"
#include "rootd_bluetooth_log.h"
#include "rootd_reconnect.h"
#include "test_rootd_bluez.h"
extern "C" {
#include "radio_snapshot.h"
#include "usb_bluetooth.h"
}
#include <fcntl.h>
#include <sys/stat.h>
#include <vector>

namespace {
using Services = std::vector<std::string>;
constexpr auto media = "0000110a-0000-1000-8000-00805f9b34fb";
constexpr auto vendor = "12345678-9012-3456-7890-abcdef012345";
constexpr auto upperCarPlay = "EC884348-CD41-40A2-9727-575D50BF1FD3";
constexpr auto nativeStack = "com.tesla.BluetoothStack";
constexpr auto rearStack = "com.tesla.BluetoothStackRear";

struct Dict : DBusMessageIter {
    DBusMessageIter &parent;
    Dict(DBusMessageIter &p, int type, const char *sig = nullptr) : parent(p) {
        CHECK(dbus_message_iter_open_container(&parent, type, sig, this));
    }
    ~Dict() { CHECK(dbus_message_iter_close_container(&parent, this)); }
    void put(int type, const void *value) { CHECK(dbus_message_iter_append_basic(this, type, value)); }
    template<class T> void prop(const char *name, const char *sig, T value) {
        Dict item(*this, DBUS_TYPE_DICT_ENTRY);
        item.put(DBUS_TYPE_STRING, &name);
        Dict variant(item, DBUS_TYPE_VARIANT, sig);
        variant.put(*sig, &value);
    }
    void strings(const char *name, const Services &values) {
        Dict item(*this, DBUS_TYPE_DICT_ENTRY);
        item.put(DBUS_TYPE_STRING, &name);
        Dict variant(item, DBUS_TYPE_VARIANT, "as");
        Dict array(variant, DBUS_TYPE_ARRAY, "s");
        for (const auto &value : values) {
            const char *s = value.c_str();
            array.put(DBUS_TYPE_STRING, &s);
        }
    }
};

template<class Fill> void object(Dict &objects, const char *path, const char *iface, Fill fill) {
    Dict item(objects, DBUS_TYPE_DICT_ENTRY);
    item.put(DBUS_TYPE_OBJECT_PATH, &path);
    Dict interfaces(item, DBUS_TYPE_ARRAY, "{sa{sv}}");
    Dict entry(interfaces, DBUS_TYPE_DICT_ENTRY);
    entry.put(DBUS_TYPE_STRING, &iface);
    Dict props(entry, DBUS_TYPE_ARRAY, "{sv}");
    fill(props);
}

struct AdapterBus : Bluez {
    DBusConnection *caller = connectBus(), *replacement = connectBus();
    AllplayAdapter adapter = testAdapter;
    const char *address = "02:00:00:ab:cd:01";
    const char *addressError = nullptr;
    Services current, written;
    enum class Fault { None, ReadDenied, WrongType, WriteDenied, BadReply, ReplaceOwner };
    Fault fault = Fault::None;
    unsigned reads = 0, writes = 0;
    const char *nativeMac = testAdapter.address, *hw = "4025", *sw = "5.77";
    dbus_bool_t abnormal = false, powered = true, scanning = false;
    dbus_bool_t phone = false, mediaActive = false, connected = false;
    bool missingConnection = false, missingAdapter = false, replaceNative = false;
    struct {
        const char *id = nullptr, *address = "02:00:00:00:00:01", *parent = testAdapter.path;
        Services ids, uuids{media, PHONE_IAP_UUID};
        dbus_bool_t paired = true, bonded = true, trusted = true, blocked = true;
        dbus_bool_t nativePaired = true, nativeTrusted = true;
        std::string missing, deny;
        bool replaceOwner = false, checkedPair = false, checkedTrust = false;
        bool extraDevice = false;
        unsigned modeCalls = 0;
    } peer;

    AdapterBus() { std::strcpy(adapter.owner, dbus_bus_get_unique_name(bus)); }
    ~AdapterBus() { closeBus(replacement); closeBus(caller); }

    void adapterProps(Dict &props) {
        props.prop("Address", "s", address);
        props.prop("Powered", "b", powered);
        props.prop("Discovering", "b", scanning);
    }

    DBusMessage *getAll(DBusMessage *m) {
        const char *iface;
        CHECK(!dbus_message_get_auto_start(m));
        CHECK(dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &iface, DBUS_TYPE_INVALID));
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        DBusMessageIter args;
        dbus_message_iter_init_append(reply, &args);
        Dict props(args, DBUS_TYPE_ARRAY, "{sv}");
        if (!std::strcmp(iface, nativeStack) && dbus_message_has_destination(m, rearStack)) {
            CHECK(dbus_message_has_path(m, "/BluetoothStackRear"));
            props.prop("adapterSoftwareVersion", "s", "Rear 6.02+test");
            props.prop("adapterHardwareVersion", "s", "331");
            props.prop("adapterName", "s", "private-name");
        } else if (!std::strcmp(iface, nativeStack)) {
            CHECK(dbus_message_has_path(m, "/BluetoothStack") && dbus_message_has_destination(m, nativeStack));
            props.prop("adapterAddress", "s", nativeMac);
            if (sw) props.prop("adapterSoftwareVersion", "s", sw);
            if (hw) props.prop("adapterHardwareVersion", "s", hw);
            props.prop("adapterAbnormal", "b", abnormal);
            props.prop("phoneConnected", "b", phone);
            props.prop("mediaplayerConnected", "b", mediaActive);
            if (peer.id && peer.missing != "deviceIds") props.strings("deviceIds", peer.ids);
        } else {
            CHECK(!std::strcmp(iface, "org.bluez.Adapter1") &&
                  dbus_message_has_path(m, adapter.path) && dbus_message_has_destination(m, bluez));
            if (replaceNative) {
                CHECK(dbus_bus_release_name(bus, nativeStack, nullptr) == DBUS_RELEASE_NAME_REPLY_RELEASED);
                CHECK(dbus_bus_request_name(replacement, nativeStack, DBUS_NAME_FLAG_DO_NOT_QUEUE,
                                           nullptr) == DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
            }
            adapterProps(props);
        }
        return reply;
    }

    DBusMessage *inventory(DBusMessage *m) {
        CHECK(dbus_message_has_path(m, "/") && dbus_message_has_destination(m, bluez));
        CHECK(!dbus_message_get_auto_start(m));
        if (fault == Fault::ReadDenied)
            return dbus_message_new_error(m, DBUS_ERROR_ACCESS_DENIED, "mock enumeration denied");
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        if (fault == Fault::BadReply) return reply;
        DBusMessageIter args;
        dbus_message_iter_init_append(reply, &args);
        Dict objects(args, DBUS_TYPE_ARRAY, "{oa{sa{sv}}}");
        if (adapter.role == ADAPTER_FRONT) {
            // A connected device on hci120 does not belong to the monitored hci12.
            object(objects, "/org/bluez/hci120/dev_02_00_00_00_00_02", "org.bluez.Device1", [](Dict &p) {
                p.prop("Adapter", "o", "/org/bluez/hci120");
                p.prop("Connected", "b", dbus_bool_t(true));
            });
            object(objects, device, "org.bluez.Device1", [&](Dict &p) {
                if (peer.missing != "Adapter") p.prop("Adapter", "o", peer.parent);
                if (!missingConnection) p.prop("Connected", "b", connected);
                if (!peer.id) return p.prop("Paired", "b", dbus_bool_t(false));
                if (peer.missing != "Address") p.prop("Address", "s", peer.address);
                if (peer.missing != "Paired") p.prop("Paired", "b", peer.paired);
                if (peer.missing != "Bonded") p.prop("Bonded", "b", peer.bonded);
                if (peer.missing != "Trusted") p.prop("Trusted", "b", peer.trusted);
                if (peer.missing != "Blocked") p.prop("Blocked", "b", peer.blocked);
                if (peer.missing != "Class") p.prop("Class", "u", dbus_uint32_t(0x0200));
                p.strings("UUIDs", peer.uuids);
            });
            if (peer.extraDevice)
                object(objects, "/org/bluez/hci12/dev_02_00_00_00_00_02", "org.bluez.Device1", [&](Dict &p) {
                    p.prop("Adapter", "o", adapter.path);
                    p.prop("Connected", "b", dbus_bool_t(false));
                });
            if (!missingAdapter)
                object(objects, adapter.path, "org.bluez.Adapter1", [&](Dict &p) { adapterProps(p); });
            if (peer.replaceOwner) {
                // The sampled stack stays reachable under its old unique name.
                peer.replaceOwner = false;
                CHECK(dbus_bus_release_name(replacement, nativeStack, nullptr) == DBUS_RELEASE_NAME_REPLY_RELEASED);
                CHECK(dbus_bus_request_name(bus, nativeStack, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
                      DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
            }
        }
        return reply;
    }

    DBusMessage *nativePhone(DBusConnection *service, DBusMessage *m) {
        CHECK(peer.id && service == replacement && dbus_message_has_path(m, "/BluetoothStack"));
        CHECK(!dbus_message_get_auto_start(m) && dbus_message_has_destination(m, dbus_bus_get_unique_name(service)));
        const char *id;
        const std::string method = dbus_message_get_member(m);
        if (method == "setIncomingConnectionMode") {
            dbus_bool_t enable;
            CHECK(dbus_message_has_signature(m, "sb") &&
                  dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &id, DBUS_TYPE_BOOLEAN, &enable,
                                        DBUS_TYPE_INVALID));
            CHECK(!std::strcmp(id, "phone") && enable == peer.blocked);
            CHECK(peer.checkedPair && peer.checkedTrust && ++peer.modeCalls == 1);
        } else {
            CHECK(dbus_message_has_signature(m, "s") &&
                  dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &id, DBUS_TYPE_INVALID));
            CHECK(!std::strcmp(id, peer.id));
            if (method == "devicePaired") peer.checkedPair = true;
            else if (method == "deviceTrusted") peer.checkedTrust = true;
            else CHECK(false);
        }
        if (peer.deny == method) return dbus_message_new_error(m, DBUS_ERROR_ACCESS_DENIED, "mock denied");
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        if (method != "setIncomingConnectionMode") {
            dbus_bool_t value = method == "devicePaired" ? peer.nativePaired : peer.nativeTrusted;
            CHECK(dbus_message_append_args(reply, DBUS_TYPE_BOOLEAN, &value, DBUS_TYPE_INVALID));
        }
        return reply;
    }

    DBusMessage *getProperty(DBusConnection *service, DBusMessage *m) {
        const char *iface, *name;
        CHECK(dbus_message_has_signature(m, "ss") &&
              dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &iface,
                                    DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID));
        const bool policy = !std::strcmp(name, "ServiceAllowList");
        if (policy) {
            CHECK(service == bus && !std::strcmp(iface, "org.bluez.AdminPolicyStatus1"));
            CHECK(dbus_message_has_destination(m, adapter.owner));
            ++reads;
            if (fault == Fault::ReadDenied)
                return dbus_message_new_error(m, DBUS_ERROR_ACCESS_DENIED, "mock read denied");
            if (fault == Fault::ReplaceOwner) {
                // Keep the old service connected. Its policy reply is now stale.
                CHECK(dbus_bus_release_name(bus, bluez, nullptr) == DBUS_RELEASE_NAME_REPLY_RELEASED);
                CHECK(dbus_bus_request_name(replacement, bluez, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
                      DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
            }
        } else {
            CHECK(!std::strcmp(iface, "org.bluez.Adapter1") && !std::strcmp(name, "Address"));
            CHECK(dbus_message_has_destination(m, bluez));
            if (addressError) return dbus_message_new_error(m, addressError, "mock address error");
        }
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        DBusMessageIter args, variant, array;
        dbus_message_iter_init_append(reply, &args);
        if (policy && fault != Fault::WrongType) {
            CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_VARIANT, "as", &variant));
            CHECK(dbus_message_iter_open_container(&variant, DBUS_TYPE_ARRAY, "s", &array));
            for (const auto &uuid : current) {
                const char *s = uuid.c_str();
                CHECK(dbus_message_iter_append_basic(&array, DBUS_TYPE_STRING, &s));
            }
            CHECK(dbus_message_iter_close_container(&variant, &array));
        } else {
            CHECK(dbus_message_iter_open_container(&args, DBUS_TYPE_VARIANT, "s", &variant));
            CHECK(dbus_message_iter_append_basic(&variant, DBUS_TYPE_STRING, &address));
        }
        CHECK(dbus_message_iter_close_container(&args, &variant));
        return reply;
    }

    DBusMessage *setPolicy(DBusConnection *service, DBusMessage *m) {
        CHECK(service == bus && dbus_message_has_destination(m, adapter.owner));
        CHECK(dbus_message_is_method_call(m, "org.bluez.AdminPolicySet1", "SetServiceAllowList"));
        DBusMessageIter args, array;
        CHECK(dbus_message_has_signature(m, "as") && dbus_message_iter_init(m, &args));
        dbus_message_iter_recurse(&args, &array);
        ++writes;
        written.clear();
        while (dbus_message_iter_get_arg_type(&array) == DBUS_TYPE_STRING) {
            written.emplace_back(get<const char *>(array, DBUS_TYPE_STRING));
            dbus_message_iter_next(&array);
        }
        if (fault == Fault::WriteDenied)
            return dbus_message_new_error(m, DBUS_ERROR_ACCESS_DENIED, "mock write denied");
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        if (fault == Fault::BadReply)
            CHECK(dbus_message_append_args(reply, DBUS_TYPE_STRING, &address, DBUS_TYPE_INVALID));
        return reply;
    }

    template<class Run> void serveAdapter(Run operation) {
        std::atomic<bool> done{false};
        std::thread service([&] {
            while (!done) {
                for (auto *c : {bus, replacement}) {
                    CHECK(dbus_connection_read_write(c, 2));
                    while (auto *m = dbus_connection_pop_message(c)) {
                        if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_METHOD_CALL) {
                            CHECK(dbus_message_has_sender(m, dbus_bus_get_unique_name(caller)));
                            const bool query = dbus_message_is_method_call(m,
                                "org.freedesktop.DBus.ObjectManager", "GetManagedObjects");
                            const bool all = dbus_message_is_method_call(m, DBUS_INTERFACE_PROPERTIES, "GetAll");
                            const bool native = dbus_message_has_interface(m, nativeStack);
                            CHECK(query || all || native || dbus_message_has_path(m, adapter.path));
                            auto *reply = query ? inventory(m) : all ? getAll(m) : native ? nativePhone(c, m) :
                                dbus_message_is_method_call(m, DBUS_INTERFACE_PROPERTIES, "Get")
                                    ? getProperty(c, m) : setPolicy(c, m);
                            CHECK(reply && dbus_connection_send(c, reply, nullptr));
                            dbus_message_unref(reply);
                            dbus_connection_flush(c);
                        }
                        dbus_message_unref(m);
                    }
                }
            }
        });
        operation();
        done = true;
        service.join();
    }

    void live(int expected) {
        serveAdapter([&] { CHECK(rootd_adapter_live(caller, &adapter) == expected); });
    }

    void front(uint16_t expected, bool idle, const char *why = nullptr) {
        serveAdapter([&] {
            uint16_t lmp = UINT16_MAX;
            CHECK(rootd_adapter_front_info(caller, &adapter, &lmp) == (expected != 0));
            CHECK(lmp == expected);
            const char *reason = rootd_adapter_repair_blocker(caller, &adapter);
            CHECK(!reason == idle);
            if (why) CHECK(reason && !std::strcmp(why, reason));
        });
    }

    // A temporary rear selection needs its own idle check, independent
    // of the front native phone and media flags.
    void rear(const char *expected) {
        AllplayAdapter active = adapter;
        active.role = ADAPTER_REAR;
        serveAdapter([&] {
            const char *reason = rootd_adapter_repair_blocker(caller, &active);
            CHECK(expected ? reason && !std::strcmp(reason, expected) : !reason);
        });
    }

    void testBluetoothLog() {
        char temp[] = "/tmp/allplay-bt-log-XXXXXX";
        CHECK(mkdtemp(temp));
        const std::string path = std::string(temp) + BLUETOOTH_SNAPSHOT_PATH;
        int dir = open(temp, O_RDONLY | O_DIRECTORY | O_CLOEXEC), held = -1;
        CHECK(dir >= 0 && !mkdirat(dir, "run", 0700));
        FrontGuard guard{};
        guard.observed = adapter;
        guard.last = FRONT_FW_MISMATCH;
        guard.patch = {{0x12, 0x200, 0x4d41}, 0x12, 0x400b0200, 0x200, 0xfb9, 0xfb9, nullptr};
        guard.attempts = 1;
        auto snapshot = [&] {
            serveAdapter([&] {
                CHECK(rootd_bluetooth_log(&held, path.c_str(), caller, &adapter, true, &guard));
            });
            usb_bluetooth(dir, dir);
            int fd = openat(dir, "bluetooth.log", O_RDONLY | O_CLOEXEC);
            char text[2048];
            ssize_t n = read(fd, text, sizeof text);
            CHECK(fd >= 0 && n > 0 && n < sizeof text && !close(fd));
            std::string log(text, n);
            CHECK(log.find(nativeMac) == std::string::npos);
            CHECK(log.find("private-name") == std::string::npos);
            return log;
        };
        std::string log = snapshot();
        CHECK(log.find("selected=front controller=hci12 advertising=yes attempts=1 fallback=no") != std::string::npos);
        CHECK(log.find("front service=available hardware=4025 software=5.77 patch=mismatch") != std::string::npos);
        CHECK(log.find("product=0x00000012 soc=0x400B0200 rom=0x0200 lmp=0x0FB9 running=0x0FB9 expected=0x4D41") != std::string::npos);
        CHECK(log.find("rear service=unavailable hardware=unknown software=unknown") != std::string::npos);
        CHECK(dbus_bus_request_name(bus, rearStack, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
        // Never mix a previous owner's patch with a new HCI registration.
        guard.observed.owner[0] = 0;
        hw = "02-00-00-AB-CD-01";
        sw = "5.78\nphone=private-name";
        log = snapshot();
        CHECK(log.find("front service=available hardware=unknown software=unknown patch=unknown") != std::string::npos);
        CHECK(log.find("running=unknown") != std::string::npos);
        CHECK(log.find("rear service=available hardware=331 software=Rear_6.02+test") != std::string::npos);
        adapter.native_bcm = true;
        hw = "002.002.014";
        sw = "5.77";
        log = snapshot();
        CHECK(log.find("hardware=002.002.014 software=5.77 stack=bluez-bcm pairing=native patch=not_applicable") != std::string::npos);
        CHECK(log.find("running=unknown expected=unknown") != std::string::npos);
        adapter.native_bcm = false;
        adapter.direct_qca = true;
        hw = "SOC_VER_QCA7605_V2";
        sw = "2102";
        log = snapshot();
        CHECK(log.find("hardware=SOC_VER_QCA7605_V2 software=2102 stack=bluez-qca pairing=native patch=unknown") != std::string::npos);
        CHECK(log.find("running=unknown") != std::string::npos);
        adapter.direct_qca = false;
        sw = "5.77";
        hw = "4025";
        CHECK(radio_publish(&held, path.c_str(), nullptr, 0, getegid()));
        CHECK(!unlinkat(dir, "bluetooth.log", 0) && !unlinkat(dir, "run", AT_REMOVEDIR));
        CHECK(!close(dir) && !rmdir(temp));
    }

    void testReconnect() {
        // The front stack has just restarted on a separate bus connection.
        // Only its owner may be asked to reconnect the previously known phone.
        char granted[256] = {};
        auto check = [&](bool expected = false, const char *id = "02_00_00_00_00_01", bool enable = true) {
            peer.checkedPair = peer.checkedTrust = false;
            peer.modeCalls = 0;
            serveAdapter([&] {
                const char *why = rootd_adapter_front_phone_mode(caller, &adapter, id, enable, granted);
                CHECK((why == nullptr) == expected);
                if (peer.deny == "setIncomingConnectionMode") CHECK(!std::strcmp(why, "native-access-denied"));
            });
            CHECK(peer.modeCalls == unsigned(expected || peer.deny == "setIncomingConnectionMode"));
        };
        for (auto id : {"020000000001", "02:00:00:00:00:01"}) {
            peer.id = id;
            peer.ids = {id};
            check(true);
            CHECK(!std::strcmp(granted, dbus_bus_get_unique_name(replacement)));
            peer.blocked = false;
            check(true, "02_00_00_00_00_01", false);
            CHECK(!*granted);
            check(false, "02_00_00_00_00_01", false);
            peer.blocked = true;
        }
        peer.ids = {"020000000002", peer.id};
        check();
        peer.ids = {peer.id};
        peer.extraDevice = true;
        check();
        peer.extraDevice = false;
        for (auto method : {"devicePaired", "deviceTrusted", "setIncomingConnectionMode"}) {
            peer.deny = method;
            check();
        }
        peer.deny.clear();
        for (auto absent : {"deviceIds", "Address", "Adapter", "Class", "Paired", "Bonded", "Trusted", "Blocked"}) {
            peer.missing = absent;
            check();
        }
        peer.missing.clear();
        for (auto *required : {&peer.paired, &peer.bonded, &peer.trusted, &peer.blocked,
                               &peer.nativePaired, &peer.nativeTrusted, &powered}) {
            *required = false;
            check();
            *required = true;
        }
        for (auto *busy : {&phone, &mediaActive, &connected, &scanning, &abnormal}) {
            *busy = true;
            check();
            *busy = false;
        }
        missingConnection = true;
        check();
        missingConnection = false;
        peer.uuids = {media};
        check();
        peer.uuids = {PHONE_IAP_UUID};
        peer.ids = {"020000000002"};
        check();
        peer.ids = {peer.id, "020000000001"}; // Two native IDs normalize to the same address.
        check();
        peer.ids = {peer.id};
        check(false, "02_00_00_00_00_99");
        peer.address = "02:00:00:00:00:02";
        check();
        peer.address = peer.id;
        peer.parent = "/org/bluez/hci120";
        check();
        peer.parent = adapter.path;
        nativeMac = "02:00:00:AB:CD:02";
        check();
        nativeMac = testAdapter.address;
        adapter.role = ADAPTER_REAR;
        check();
        adapter.role = ADAPTER_FRONT;
        for (auto *other : {&adapter.native_bcm, &adapter.direct_qca}) {
            *other = true;
            check();
            *other = false;
        }
        check(true);
        peer.replaceOwner = true;
        check();
        CHECK(!peer.replaceOwner);
        peer.id = nullptr;
    }

    void testFront() {
        front(0, false); // rear
        adapter.role = ADAPTER_FRONT;
        front(0, false); // stack not running
        char owner[256] = ":1.123";
        CHECK(rootd_adapter_front_health(caller, owner) && !*owner);
        CHECK(dbus_bus_request_name(bus, nativeStack, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
        serveAdapter([&] {
            CHECK(!rootd_adapter_front_health(caller, owner));
            CHECK(!std::strcmp(owner, dbus_bus_get_unique_name(bus)));
        });
        abnormal = true;
        serveAdapter([&] {
            const char *reason = rootd_adapter_front_health(caller, owner);
            CHECK(reason && !std::strcmp(reason, "native-abnormal") && !*owner);
        });
        abnormal = false;
        testBluetoothLog();
        front(0x0fb9, true);
        rear(nullptr);
        const char *reasons[] = {"phone-connected", "media-connected", "discovery-active", "device-connected"};
        size_t why = 0;
        for (auto *busy : {&phone, &mediaActive, &scanning, &connected}) {
            *busy = true;
            front(0x0fb9, false, reasons[why]);
            rear(busy == &phone || busy == &mediaActive ? nullptr : reasons[why]);
            ++why;
            *busy = false;
        }
        missingConnection = true;
        front(0x0fb9, false, "connection-unknown");
        rear("connection-unknown");
        missingConnection = false;
        missingAdapter = true;
        front(0x0fb9, false, "adapter-missing");
        rear("adapter-missing");
        missingAdapter = false;
        for (auto invalid : {Fault::ReadDenied, Fault::BadReply}) {
            fault = invalid;
            front(0x0fb9, false);
        }
        fault = Fault::None;
        nativeMac = "02:00:00:AB:CD:03";
        front(0, false);
        nativeMac = testAdapter.address;
        address = "02:00:00:AB:CD:02";
        front(0, false);
        address = testAdapter.address;
        abnormal = true;
        front(0, false);
        abnormal = false;
        powered = false;
        front(0, false);
        powered = true;
        sw = "5.78";
        front(0x0fb9, true);
        sw = nullptr;
        hw = "19776";
        front(0x4d40, true);
        hw = "0x5BAC";
        front(0x5bac, true);
        hw = "0Xfffe";
        front(65534, true);
        hw = "00010";
        front(10, true);
        hw = "1";
        front(1, true);
        hw = nullptr;
        front(0, false);
        for (auto bad : {"", " ", " 4025", "+4025", "-1", "4025x", "4025 ", "4d40", "0x",
                         "0x0", "0x4D4G", "0xFFFF", "0x10000", "0", "65535", "65536",
                         "18446744073709551617"}) {
            hw = bad;
            front(0, false);
        }
        hw = "50000";
        ++adapter.index;
        front(0, false);
        --adapter.index;
        replaceNative = true;
        front(0, true); // Old native sample rejected, fresh idle check uses the new owner.
        replaceNative = false;
        front(50000, true);
        testReconnect();
    }

    void find(int expected, Fault failure = Fault::None) {
        fault = failure;
        AllplayAdapter result = adapter;
        bool tryFront = true;
        serveAdapter([&] {
            CHECK(rootd_adapter_find(caller, ADAPTER_UNKNOWN, nullptr, &result, &tryFront) == expected);
        });
        CHECK(!result.address[0] && !result.path[0] && !tryFront);
    }

    void policy(bool expected, unsigned expectedWrites, Fault failure = Fault::None) {
        fault = failure;
        reads = writes = 0;
        serveAdapter([&] { CHECK(rootd_adapter_services(caller, &adapter) == expected); });
        CHECK(reads == 1 && writes == expectedWrites);
    }
};
} // namespace

int main(int argc, char **argv) {
    if (!usePrivateBus(argc, argv)) return 2;
    AdapterBus b;
    // A Synergy-only system has no seat markers and no org.bluez owner.
    // Let the private bus return the missing-service error itself.
    CHECK(dbus_bus_release_name(b.bus, bluez, nullptr) == DBUS_RELEASE_NAME_REPLY_RELEASED);
    CHECK(!dbus_bus_name_has_owner(b.caller, bluez, nullptr));
    b.find(0);
    CHECK(dbus_bus_request_name(b.bus, bluez, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
          DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
    // An existing owner refusing enumeration must never look like absence.
    b.find(-1, AdapterBus::Fault::ReadDenied);
    b.find(-1, AdapterBus::Fault::BadReply);
    b.find(0);
    b.live(1);
    b.addressError = DBUS_ERROR_UNKNOWN_OBJECT;
    b.live(0);
    b.addressError = DBUS_ERROR_ACCESS_DENIED;
    b.live(-1);
    b.addressError = nullptr;
    b.address = "00:00:00:00:00:00";
    b.live(0);
    b.address = testAdapter.address;
    b.policy(true, 0); // An empty allowlist permits all services.
    b.current = {media, vendor};
    b.policy(true, 1);
    CHECK(b.written == Services({media, vendor, CARPLAY_UUID, WIRELESS_IAP_UUID, PHONE_IAP_UUID}));
    b.current = {vendor, upperCarPlay, media};
    b.policy(true, 1);
    CHECK(b.written == Services({vendor, upperCarPlay, media, WIRELESS_IAP_UUID, PHONE_IAP_UUID}));
    b.current = b.written;
    b.policy(true, 0); // Already complete, including a mixed-case UUID.
    b.current = {media};
    using Fault = AdapterBus::Fault;
    b.policy(false, 0, Fault::ReadDenied);
    b.policy(false, 0, Fault::WrongType);
    b.policy(false, 1, Fault::WriteDenied);
    b.policy(false, 1, Fault::BadReply);
    b.address = "02:00:00:AB:CD:02";
    b.live(0);
    b.policy(false, 0);
    b.address = testAdapter.address;
    b.testFront();
    b.policy(false, 0, Fault::ReplaceOwner);
    b.live(0); // The replacement returns the same address but has a different bus name.
    b.front(0, false);
    std::puts("PASS BlueZ controller identity, service allowlist and native front phone reconnect");
}
