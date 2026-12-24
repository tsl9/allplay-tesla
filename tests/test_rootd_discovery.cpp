// Exercise the settings page's native phone discovery on an isolated bus.
// Only the direct QCA front stack may pair through the fake BlueZ endpoint.
#include "rootd_discovery.h"
#include "rootd_control.h"
#include "test_rootd_bluez.h"

namespace {
constexpr auto rearName = "com.tesla.BluetoothStackRear";
constexpr auto rearPath = "/BluetoothStackRear";
constexpr auto stack = "com.tesla.BluetoothStack";
constexpr auto frontPath = "/BluetoothStack";
constexpr auto adapterIface = "org.bluez.Adapter1";
constexpr auto deviceIface = "org.bluez.Device1";
constexpr auto objects = "org.freedesktop.DBus.ObjectManager";
constexpr auto otherAddress = "02:00:00:AB:CD:02";

struct Container : DBusMessageIter {
    DBusMessageIter &parent;
    Container(DBusMessageIter &p, int type, const char *sig = nullptr) : parent(p) {
        CHECK(dbus_message_iter_open_container(&parent, type, sig, this));
    }
    ~Container() { CHECK(dbus_message_iter_close_container(&parent, this)); }
    template<class T> void put(int type, T value) {
        CHECK(dbus_message_iter_append_basic(this, type, &value));
    }
    template<class T> void property(const char *key, const char *sig, T value) {
        Container entry(*this, DBUS_TYPE_DICT_ENTRY);
        entry.put(DBUS_TYPE_STRING, key);
        Container var(entry, DBUS_TYPE_VARIANT, sig);
        var.put(*sig, value);
    }
};

struct Phone {
    const char *address, *id, *name;
    const char *nativeId = address;
    bool present = false, blocked = true, paired = false;
    bool nativeCached = false; // The native service may retain an ID without a BlueZ object.
    bool connected = false, resolved = false;
};

struct Discovery : Bluez {
    DBusConnection *front = connectBus(), *rear = connectBus(), *caller = connectBus();
    const AdapterRole expected;
    const char *stackPath;
    AllplayAdapter adapter = testAdapter;
    const char *stackAddress = testAdapter.address;
    const char *addressOverride = nullptr;
    Phone phones[2] = {{"02:00:00:00:00:01", "02_00_00_00_00_01", "Lab phone"},
                       {"02:00:00:00:00:02", "02_00_00_00_00_02", "Second phone"}};
    bool discovering = false, denyStart = false, denyPair = false;
    bool nativePending = false, denyStatus = false, bondPending = false;
    unsigned starts = 0, stops = 0, pairs = 0;
    unsigned bluePairs = 0, unblocks = 0, connects = 0;
    bool holdPair = false, denyUnblock = false, denyConnect = false;
    DBusMessage *pairReply = nullptr;
    std::string selected;
    char directory[48] = "/tmp/allplay-discovery-XXXXXX";
    std::string path;
    long long now = 10000;

    explicit Discovery(AdapterRole role = ADAPTER_REAR)
        : expected(role), stackPath(role == ADAPTER_FRONT ? frontPath : rearPath) {
        CHECK(mkdtemp(directory));
        path = std::string(directory) + "/phones";
        adapter.role = role;
        if (role == ADAPTER_FRONT) {
            stackAddress = "020000abcd01";
            phones[0] = {"02:00:00:00:00:A1", "02_00_00_00_00_A1", "Lab phone", "0200000000a1"};
            phones[1].nativeId = "020000000002";
        }
        std::strcpy(adapter.owner, dbus_bus_get_unique_name(bus));
        CHECK(dbus_bus_request_name(front, stack, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
        CHECK(dbus_bus_request_name(rear, rearName, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
    }

    ~Discovery() {
        tick(PAIR_NONE, nullptr, 1, false);
        if (pairReply) dbus_message_unref(pairReply);
        CHECK(!rootd_discovery_active());
        unlink(path.c_str());
        CHECK(!rmdir(directory));
        closeBus(caller);
        closeBus(front);
        closeBus(rear);
    }

    void inventory(DBusMessageIter &args) {
        Container all(args, DBUS_TYPE_ARRAY, "{oa{sa{sv}}}");
        for (auto &phone : phones) {
            if (!phone.present) continue;
            std::string object = std::string(adapter.path) + "/dev_" + phone.id;
            Container entry(all, DBUS_TYPE_DICT_ENTRY);
            entry.put(DBUS_TYPE_OBJECT_PATH, object.c_str());
            Container interfaces(entry, DBUS_TYPE_ARRAY, "{sa{sv}}");
            Container iface(interfaces, DBUS_TYPE_DICT_ENTRY);
            iface.put(DBUS_TYPE_STRING, "org.bluez.Device1");
            Container props(iface, DBUS_TYPE_ARRAY, "{sv}");
            props.property("Class", "u", dbus_uint32_t(0x7a020c));
            props.property("Blocked", "b", dbus_bool_t(phone.blocked));
            props.property("Paired", "b", dbus_bool_t(phone.paired));
            props.property("Bonded", "b", dbus_bool_t(phone.paired && !bondPending));
            props.property("Connected", "b", dbus_bool_t(phone.connected));
            props.property("ServicesResolved", "b", dbus_bool_t(phone.resolved));
            props.property("Name", "s", phone.name);
            props.property("Adapter", "o", adapter.path);
            props.property("Address", "s", phone.address);
        }
        Container entry(all, DBUS_TYPE_DICT_ENTRY);
        entry.put(DBUS_TYPE_OBJECT_PATH, adapter.path);
        Container interfaces(entry, DBUS_TYPE_ARRAY, "{sa{sv}}");
        Container iface(interfaces, DBUS_TYPE_DICT_ENTRY);
        iface.put(DBUS_TYPE_STRING, adapterIface);
        Container props(iface, DBUS_TYPE_ARRAY, "{sv}");
        props.property("Address", "s", adapter.address);
        props.property("Discovering", "b", dbus_bool_t(discovering));
    }

    void property(bool native, DBusMessage *m, DBusMessageIter &args) {
        const char *iface, *key;
        CHECK(dbus_message_has_path(m, native ? stackPath : adapter.path));
        CHECK(dbus_message_has_signature(m, "ss") && dbus_message_get_args(m, nullptr,
              DBUS_TYPE_STRING, &iface, DBUS_TYPE_STRING, &key, DBUS_TYPE_INVALID));
        CHECK(!std::strcmp(iface, native ? stack : adapterIface));
        if (native && !std::strcmp(key, "deviceIds")) {
            Container value(args, DBUS_TYPE_VARIANT, "as");
            Container ids(value, DBUS_TYPE_ARRAY, "s");
            for (const auto &p : phones)
                if (p.present || p.nativeCached) ids.put(DBUS_TYPE_STRING, p.nativeId);
        } else if (!native && !std::strcmp(key, "Discovering")) {
            Container value(args, DBUS_TYPE_VARIANT, "b");
            value.put(DBUS_TYPE_BOOLEAN, dbus_bool_t(discovering));
        } else {
            CHECK(!std::strcmp(key, native ? "adapterAddress" : "Address"));
            Container value(args, DBUS_TYPE_VARIANT, "s");
            value.put(DBUS_TYPE_STRING, native ? stackAddress : adapter.address);
        }
    }

    bool nativeCall(DBusMessage *m, DBusMessageIter &args) {
        CHECK(dbus_message_has_path(m, stackPath) && dbus_message_has_interface(m, stack));
        if (dbus_message_has_member(m, "startDiscovery")) {
            CHECK(dbus_message_has_signature(m, ""));
            ++starts;
            if (denyStart) return false;
            discovering = true;
        } else if (dbus_message_has_member(m, "stopDiscovery")) {
            CHECK(dbus_message_has_signature(m, ""));
            ++stops;
            discovering = false;
        } else {
            const char *id;
            CHECK(dbus_message_has_signature(m, "s") &&
                  dbus_message_get_args(m, nullptr, DBUS_TYPE_STRING, &id, DBUS_TYPE_INVALID));
            const Phone *phone = nullptr;
            for (const auto &p : phones) if (p.present && !std::strcmp(id, p.nativeId)) phone = &p;
            CHECK(phone);
            if (dbus_message_has_member(m, "pairDevice")) {
                CHECK(!adapter.direct_qca);
                ++pairs;
                selected = id;
                return !denyPair;
            }
            if (dbus_message_has_member(m, "devicePaired")) {
                if (denyStatus) return false;
                dbus_bool_t paired = phone->paired && !nativePending;
                CHECK(dbus_message_iter_append_basic(&args, DBUS_TYPE_BOOLEAN, &paired));
            } else {
                const char *value = nullptr;
                if (dbus_message_has_member(m, "deviceAddress"))
                    value = addressOverride ? addressOverride : phone->nativeId;
                if (dbus_message_has_member(m, "deviceName")) value = phone->name;
                if (dbus_message_has_member(m, "deviceType")) value = "phone";
                CHECK(value && dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &value));
            }
        }
        return true;
    }

    bool deviceCall(DBusMessage *m) {
        auto &phone = phones[0];
        const auto path = std::string(adapter.path) + "/dev_" + phone.id;
        CHECK(expected == ADAPTER_FRONT && adapter.direct_qca && !discovering && stops == 1);
        CHECK(phone.present && dbus_message_has_path(m, path.c_str()));
        CHECK(dbus_message_has_destination(m, adapter.owner));
        if (dbus_message_is_method_call(m, deviceIface, "Pair")) {
            CHECK(dbus_message_has_signature(m, "") && !phone.paired && !bluePairs);
            ++bluePairs;
            return !denyPair;
        }
        CHECK(bluePairs == 1 && phone.paired && !bondPending && !nativePending);
        if (dbus_message_is_method_call(m, deviceIface, "Connect")) {
            CHECK(dbus_message_has_signature(m, "") && !phone.blocked && !phone.connected && !connects);
            ++connects;
            return !denyConnect;
        }
        CHECK(dbus_message_is_method_call(m, DBUS_INTERFACE_PROPERTIES, "Set") &&
              dbus_message_has_signature(m, "ssv") && phone.blocked && !unblocks);
        DBusMessageIter arg, value;
        const char *iface, *key;
        CHECK(dbus_message_iter_init(m, &arg));
        dbus_message_iter_get_basic(&arg, &iface);
        CHECK(dbus_message_iter_next(&arg));
        dbus_message_iter_get_basic(&arg, &key);
        CHECK(!std::strcmp(iface, deviceIface) && !std::strcmp(key, "Blocked"));
        CHECK(dbus_message_iter_next(&arg));
        dbus_message_iter_recurse(&arg, &value);
        CHECK(dbus_message_iter_get_arg_type(&value) == DBUS_TYPE_BOOLEAN);
        dbus_bool_t blocked;
        dbus_message_iter_get_basic(&value, &blocked);
        CHECK(!blocked);
        ++unblocks;
        if (denyUnblock) return false;
        phone.blocked = false;
        return true;
    }

    void releasePair() {
        CHECK(pairReply && dbus_connection_send(bus, pairReply, nullptr));
        dbus_message_unref(pairReply);
        pairReply = nullptr;
        dbus_connection_flush(bus);
    }

    void respond(DBusConnection *service, DBusMessage *m) {
        CHECK(dbus_message_has_sender(m, dbus_bus_get_unique_name(caller)));
        // Both services are live. Even a property read from the wrong seat
        // would mix their native device caches.
        CHECK(service == bus || (expected == ADAPTER_FRONT && service == front) ||
              (expected == ADAPTER_REAR && service == rear));
        auto *reply = dbus_message_new_method_return(m);
        CHECK(reply);
        DBusMessageIter args;
        dbus_message_iter_init_append(reply, &args);
        if (dbus_message_is_method_call(m, DBUS_INTERFACE_PROPERTIES, "Get")) {
            property(service != bus, m, args);
        } else if (service == bus && dbus_message_is_method_call(m, objects, "GetManagedObjects")) {
            CHECK(dbus_message_has_path(m, "/") && dbus_message_has_signature(m, ""));
            inventory(args);
        } else if (!(service == bus ? deviceCall(m) : nativeCall(m, args))) {
            dbus_message_unref(reply);
            reply = dbus_message_new_error(m, DBUS_ERROR_ACCESS_DENIED, "policy refused");
        } else if (holdPair && dbus_message_is_method_call(m, deviceIface, "Pair")) {
            pairReply = reply;
            return;
        }
        CHECK(reply && dbus_connection_send(service, reply, nullptr));
        dbus_message_unref(reply);
        dbus_connection_flush(service);
    }

    void tick(PairAction action = PAIR_NONE, const char *id = nullptr,
              long long delta = 3000, bool enabled = true) {
        PairCommand command{};
        command.action = action;
        std::strcpy(command.adapter, adapter.address);
        if (id) std::strcpy(command.id, id);
        auto serve = [&](DBusConnection *c) {
            CHECK(dbus_connection_read_write(c, 2));
            while (auto *m = dbus_connection_pop_message(c)) {
                if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_METHOD_CALL) respond(c, m);
                dbus_message_unref(m);
            }
        };
        std::atomic<bool> done{false};
        std::thread thread([&] {
            do {
                for (auto *c : {bus, front, rear}) serve(c);
            } while (!done);
        });
        now += delta;
        rootd_discovery_tick(caller, enabled ? &adapter : nullptr, action == PAIR_NONE ? nullptr : &command,
                             path.c_str(), getgid(), now);
        done = true;
        thread.join();
        if (adapter.direct_qca) {
            // Let the next tick dispatch the reply, just like a polling caller.
            dbus_connection_flush(caller);
            serve(bus);
        }
    }

    void snapshot(bool ready, const Phone *phone = nullptr) {
        PairedDevices list{};
        CHECK(devices_read(path.c_str(), &list));
        CHECK(!std::strcmp(adapter.address, list.adapter) && list.ready == ready);
        CHECK(list.count == unsigned(phone != nullptr));
        if (phone) {
            CHECK(!std::strcmp(list.items[0].id, phone->id));
            CHECK(!std::strcmp(list.items[0].name, phone->name));
            CHECK(bool(list.items[0].flags & DEVICE_CONNECTING) == !ready);
        }
    }

    void scan() {
        tick(PAIR_DISCOVER);
        CHECK(rootd_discovery_active() && starts == 1 && !pairs);
        snapshot(true);
        phones[0].present = true;
        tick();
        snapshot(true, &phones[0]);
        CHECK(!pairs);
    }

    void advance(unsigned steps = 1) {
        while (steps-- && rootd_discovery_active()) tick(PAIR_NONE, nullptr, 500);
    }

    void selectFront(bool directQca, bool separated = false) {
        adapter.native_bcm = !directQca;
        adapter.direct_qca = directQca;
        stackAddress = adapter.address;
        auto &phone = phones[0];
        if (separated) phone.nativeId = phone.address;
        scan();
        tick(PAIR_SELECT, phone.id);
        if (directQca) {
            for (int i = 0; i < 5 && !bluePairs; ++i) advance();
            CHECK(!pairs && bluePairs == 1 && stops == 1);
        } else {
            CHECK(pairs == 1 && selected == phone.nativeId);
        }
    }
};

void testNativeDiscovery(bool directQca) {
    {
        Discovery d(ADAPTER_FRONT);
        d.adapter.native_bcm = !directQca;
        d.adapter.direct_qca = directQca;
        d.scan();
        auto &phone = d.phones[0];
        phone.blocked = false; // btd allows this new phone during discovery.
        d.tick();
        d.snapshot(true, &phone);
        phone.blocked = true; // Revocation before the click is final.
        d.tick(PAIR_SELECT, phone.id);
        CHECK(!d.pairs && !rootd_discovery_active());
    }
    for (bool separated : {false, true}) {
        Discovery d(ADAPTER_FRONT);
        d.selectFront(directQca, separated);
        auto &phone = d.phones[0];
        phone.paired = true;
        phone.connected = phone.resolved = directQca; // Already connected by btd.
        d.bondPending = directQca;
        d.tick(PAIR_NONE, nullptr, 500); // Initial block belongs to btd.
        d.snapshot(false, &phone);
        phone.blocked = false;
        d.bondPending = true;
        d.tick(PAIR_NONE, nullptr, 500);
        d.snapshot(false, &phone);
        d.bondPending = false;
        d.nativePending = true;
        d.tick(PAIR_SELECT, phone.id, 1000); // Native state lags BlueZ.
        d.snapshot(false, &phone);
        d.nativePending = false;
        d.tick(PAIR_NONE, nullptr, 500);
        d.tick(PAIR_NONE, nullptr, 1000);
        d.snapshot(false, &phone); // Wait for a second stable observation.
        d.tick(PAIR_NONE, nullptr, 500);
        CHECK(!rootd_discovery_active() && access(d.path.c_str(), F_OK) != 0);
        CHECK(d.stops == 1 && d.pairs + d.bluePairs == 1 && !d.unblocks && !d.connects);
    }
    enum Fault { Removed, Revoked, Blocked, ChangedAddress, ChangedId, Denied, TimedOut };
    for (auto fault : {Removed, Revoked, Blocked, ChangedAddress, ChangedId, Denied, TimedOut}) {
        Discovery d(ADAPTER_FRONT);
        d.selectFront(directQca, true);
        auto &phone = d.phones[0];
        phone.paired = true;
        phone.connected = phone.resolved = directQca;
        phone.blocked = false;
        d.nativePending = fault == TimedOut;
        d.tick(PAIR_NONE, nullptr, 500);
        d.snapshot(false, &phone); // BlueZ reports a bond before btd settles.
        switch (fault) {
            case Removed: phone.present = false; break;
            case Revoked: d.nativePending = true; break;
            case Blocked: phone.blocked = true; break;
            case ChangedAddress: d.addressOverride = d.phones[1].nativeId; break;
            case ChangedId: phone.nativeId = "0200000000a1"; break;
            case Denied: d.denyStatus = true; break;
            case TimedOut: break;
        }
        d.tick(PAIR_NONE, nullptr, fault == TimedOut ? 90000 : 1000);
        CHECK(!rootd_discovery_active() && d.stops == 1 && d.pairs + d.bluePairs == 1);
        d.snapshot(false);
    }
}

void testQcaDiscovery() {
    {
        Discovery d(ADAPTER_FRONT);
        auto &phone = d.phones[0];
        phone.blocked = false;
        d.selectFront(true);
        phone.paired = phone.connected = phone.resolved = true;
        d.advance(2);
        CHECK(!d.connects);
        phone.connected = phone.resolved = false; // Pairing link drops before confirmation.
        d.advance(3);
        CHECK(rootd_discovery_active() && d.connects == 1 && !d.unblocks);
        phone.connected = phone.resolved = true;
        d.advance(5);
        CHECK(!rootd_discovery_active() && d.connects == 1 && access(d.path.c_str(), F_OK) != 0);
    }
    for (bool initiallyBlocked : {true, false}) {
        Discovery d(ADAPTER_FRONT);
        auto &phone = d.phones[0];
        phone.blocked = initiallyBlocked;
        d.holdPair = true;
        d.selectFront(true);
        phone.paired = true;
        d.advance(2); // A bond alone cannot substitute for a successful Pair reply.
        CHECK(!d.unblocks && !d.connects);
        d.releasePair();
        d.bondPending = true;
        d.advance(2);
        d.bondPending = false;
        d.nativePending = true;
        d.advance(2);
        CHECK(!d.unblocks && !d.connects);
        d.nativePending = false;
        d.advance(6);
        CHECK(d.unblocks == unsigned(initiallyBlocked) && d.connects == 1);
        phone.connected = true;
        d.advance(5); // Even a successful Connect can precede service resolution.
        d.snapshot(false, &phone);
        phone.resolved = true;
        d.advance(3);
        d.snapshot(false, &phone);
        d.advance(2);
        CHECK(!rootd_discovery_active() && access(d.path.c_str(), F_OK) != 0);
    }
    enum Fault { Cancel, PairDenied, UnblockDenied, Reblocked, ConnectDenied };
    for (auto fault : {Cancel, PairDenied, UnblockDenied, Reblocked, ConnectDenied}) {
        Discovery d(ADAPTER_FRONT);
        d.holdPair = fault == Cancel;
        d.denyPair = fault == PairDenied;
        d.denyUnblock = fault == UnblockDenied;
        d.denyConnect = fault == ConnectDenied;
        d.selectFront(true);
        auto &phone = d.phones[0];
        phone.paired = true;
        if (fault == Cancel) {
            d.tick(PAIR_CANCEL);
            d.releasePair();
            d.tick(); // Late reply must not mutate the canceled phone.
            CHECK(!d.unblocks && !d.connects && !rootd_discovery_active());
            continue;
        }
        d.advance(6);
        if (fault == Reblocked) {
            CHECK(!phone.blocked && d.connects == 1);
            phone.blocked = true;
            d.advance();
        }
        CHECK(!rootd_discovery_active() && d.unblocks == unsigned(fault != PairDenied));
        CHECK(d.connects == unsigned(fault == Reblocked || fault == ConnectDenied));
        d.snapshot(false);
    }
}
} // namespace

int main(int argc, char **argv) {
    if (!usePrivateBus(argc, argv)) return 2;
    for (auto role : {ADAPTER_FRONT, ADAPTER_REAR}) {
        Discovery d(role);
        d.tick();
        CHECK(!d.starts && !d.pairs && !rootd_discovery_active());
        d.scan();
        d.tick(PAIR_DISCOVER, nullptr, 1);
        d.tick();
        CHECK(d.starts == 1 && !d.pairs);
        auto &phone = d.phones[0];
        d.tick(PAIR_SELECT, phone.id);
        CHECK(d.pairs == 1 && d.selected == phone.nativeId);
        d.snapshot(false, &phone);
        d.tick(PAIR_SELECT, phone.id, 1);
        CHECK(d.pairs == 1);
        phone.paired = true;
        d.tick();
        d.snapshot(false, &phone); // A blocked bond is not a successful pairing.
        phone.blocked = false; // Native service confirms the user's approval.
        d.tick();
        CHECK(!rootd_discovery_active() && access(d.path.c_str(), F_OK) != 0);
        CHECK(d.stops == 1 && d.pairs == 1);
    }
    for (bool directQca : {false, true}) testNativeDiscovery(directQca);
    testQcaDiscovery();
    {
        Discovery d;
        d.phones[1].present = true; // Already known and blocked before discovery.
        d.scan();
        d.tick(PAIR_SELECT, d.phones[1].id);
        CHECK(!d.pairs);
    }
    for (auto role : {ADAPTER_FRONT, ADAPTER_REAR}) {
        Discovery d(role);
        auto &phone = d.phones[1];
        phone.nativeCached = true;
        d.scan(); // Only the other phone first appeared after startDiscovery.
        phone.present = true; // The cached ID now has a BlueZ Device1 too.
        d.tick();
        d.snapshot(true, &d.phones[0]);
        d.tick(PAIR_SELECT, phone.id);
        CHECK(!d.pairs);
        d.tick(PAIR_CANCEL);
        CHECK(d.stops == 1 && !rootd_discovery_active());

        // The native cache and BlueZ object have both expired before a new search.
        phone.present = phone.nativeCached = false;
        d.tick(PAIR_DISCOVER);
        CHECK(d.starts == 2 && rootd_discovery_active());
        d.snapshot(true);
        phone.present = true;
        d.tick();
        d.snapshot(true, &phone);
        CHECK(!d.pairs);
        d.tick(PAIR_SELECT, phone.id);
        CHECK(d.pairs == 1 && d.selected == phone.nativeId);
    }
    {
        Discovery d(ADAPTER_FRONT);
        d.scan();
        d.addressOverride = d.phones[1].nativeId; // Native address changed after display.
        d.tick(PAIR_SELECT, d.phones[0].id);
        CHECK(!d.pairs && !rootd_discovery_active());
        d.snapshot(false);
    }
    {
        Discovery d(ADAPTER_FRONT);
        d.tick(PAIR_DISCOVER);
        auto &phone = d.phones[0];
        phone.present = true;
        for (const char *invalid : {"0200000000ag", "0200000000a1f", "020000000002"}) {
            phone.nativeId = invalid;
            d.tick();
            d.snapshot(true);
        }
        phone.nativeId = "0200000000a1";
        d.tick();
        d.snapshot(true, &phone);
        // Two native IDs now resolve to the same MAC. Revoke the stale click.
        d.phones[1].nativeCached = true;
        d.phones[1].nativeId = phone.address;
        d.tick(PAIR_SELECT, phone.id);
        CHECK(!d.pairs && !rootd_discovery_active());
        d.snapshot(false);
    }
    {
        Discovery d;
        d.scan();
        d.tick(PAIR_SELECT, "02_00_00_00_00_FF");
        CHECK(!d.pairs);
    }
    {
        Discovery d;
        d.phones[0].blocked = false;
        d.scan();
        d.phones[0].blocked = true; // A block after discovery revokes selection.
        d.tick();
        d.snapshot(true);
        d.tick(PAIR_SELECT, d.phones[0].id);
        CHECK(!d.pairs);
    }
    {
        Discovery d;
        d.phones[0].blocked = false;
        d.scan();
        d.phones[0].blocked = true; // Policy changes between display and click.
        d.tick(PAIR_SELECT, d.phones[0].id, 1);
        CHECK(!d.pairs && !rootd_discovery_active());
        d.snapshot(false);
    }
    {
        Discovery d;
        d.scan();
        d.tick(PAIR_CANCEL);
        CHECK(d.stops == 1 && !d.pairs && !rootd_discovery_active());
        CHECK(access(d.path.c_str(), F_OK) != 0);
    }
    {
        Discovery d;
        d.tick(PAIR_DISCOVER);
        d.tick(PAIR_NONE, nullptr, 89999);
        CHECK(rootd_discovery_active());
        d.tick(PAIR_NONE, nullptr, 1);
        CHECK(d.stops == 1 && !d.pairs && !rootd_discovery_active());
        CHECK(access(d.path.c_str(), F_OK) != 0);
    }
    {
        Discovery d;
        d.scan();
        d.tick(PAIR_NONE, nullptr, 1, false);
        CHECK(!rootd_discovery_active() && d.stops == 1 && !d.pairs);
        CHECK(access(d.path.c_str(), F_OK) != 0);
    }
    {
        Discovery d;
        d.scan();
        d.tick(PAIR_SELECT, d.phones[0].id);
        d.tick(PAIR_NONE, nullptr, 35000); // No bond confirmation.
        CHECK(!rootd_discovery_active() && d.stops == 1 && d.pairs == 1);
        d.snapshot(false);
    }
    {
        Discovery d(ADAPTER_UNKNOWN);
        d.tick(PAIR_DISCOVER);
        d.adapter.role = ADAPTER_REAR;
        d.adapter.owner[0] = 0;
        d.tick(PAIR_DISCOVER);
        CHECK(!d.starts && !d.pairs && !rootd_discovery_active());
    }
    {
        Discovery d(ADAPTER_FRONT);
        d.scan();
        // The adapter role changed after the list was drawn. Only the front
        // search may be stopped; the stale click cannot start a rear pairing.
        d.adapter.role = ADAPTER_REAR;
        d.tick(PAIR_SELECT, d.phones[0].id);
        CHECK(!d.pairs && d.stops == 1 && !rootd_discovery_active());
    }
    {
        Discovery d(ADAPTER_FRONT);
        CHECK(dbus_bus_release_name(d.front, stack, nullptr) == DBUS_RELEASE_NAME_REPLY_RELEASED);
        d.tick(PAIR_DISCOVER); // The rear service is not a fallback.
        CHECK(!d.starts && !d.pairs && !rootd_discovery_active());
        d.snapshot(false);
    }
    for (auto role : {ADAPTER_FRONT, ADAPTER_REAR}) {
        Discovery d(role);
        d.scan();
        auto *&service = role == ADAPTER_FRONT ? d.front : d.rear;
        const char *name = role == ADAPTER_FRONT ? stack : rearName;
        CHECK(dbus_bus_release_name(service, name, nullptr) == DBUS_RELEASE_NAME_REPLY_RELEASED);
        closeBus(service);
        service = connectBus();
        CHECK(dbus_bus_request_name(service, name, DBUS_NAME_FLAG_DO_NOT_QUEUE, nullptr) ==
              DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER);
        d.tick(PAIR_SELECT, d.phones[0].id);
        CHECK(!d.stops && !d.pairs && !rootd_discovery_active());
        d.snapshot(false);
    }
    for (auto role : {ADAPTER_FRONT, ADAPTER_REAR}) {
        Discovery d(role);
        d.stackAddress = otherAddress;
        d.tick(PAIR_DISCOVER);
        CHECK(!d.starts && !d.pairs);
        d.snapshot(false);
    }
    for (auto role : {ADAPTER_FRONT, ADAPTER_REAR}) {
        Discovery d(role);
        d.scan();
        d.stackAddress = otherAddress;
        d.tick(PAIR_SELECT, d.phones[0].id);
        CHECK(!d.pairs && !d.stops && !rootd_discovery_active());
        d.snapshot(false);
    }
    {
        Discovery d;
        d.tick(PAIR_DISCOVER);
        d.discovering = false; // The radio has not started scanning yet.
        d.phones[0].present = true;
        d.tick(PAIR_NONE, nullptr, 500);
        d.snapshot(true);
        d.discovering = true;
        d.tick(PAIR_NONE, nullptr, 500);
        d.snapshot(true, &d.phones[0]);
        d.discovering = false;
        d.tick(PAIR_SELECT, d.phones[0].id, 1);
        CHECK(!rootd_discovery_active() && !d.pairs && !d.stops);
        d.snapshot(false);
    }
    {
        Discovery d;
        d.discovering = true; // A scan owned by another client must be left alone.
        d.tick(PAIR_DISCOVER);
        CHECK(!d.starts && !d.stops && d.discovering && !rootd_discovery_active());
    }
    {
        Discovery d;
        d.denyStart = true;
        d.tick(PAIR_DISCOVER);
        d.tick();
        CHECK(d.starts == 1 && !d.pairs && !d.discovering);
        d.snapshot(false);
    }
    {
        Discovery d;
        d.scan();
        d.denyPair = true;
        d.tick(PAIR_SELECT, d.phones[0].id);
        d.tick();
        CHECK(d.pairs == 1 && d.stops == 1);
        d.snapshot(false);
    }
    std::puts("PASS front/rear native discovery, isolation, explicit selection, cancellation and expiry");
}
