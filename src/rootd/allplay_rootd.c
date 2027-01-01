// allplay-rootd: privileged backend for the AllPlay settings page.
//
// carplay-view runs as the unprivileged tesla user.  It sends one datagram per
// switch change to /run/allplay-rootd.sock; this daemon (started as root by
// restart_media.sh) manages Bluetooth advertising, Wi-Fi SoftAP, optional
// cellular sharing and a single-host resolution override.
//
// CarPlay Bluetooth advertising is the sequence verified on 200.11:
//   1. select and power a BR/EDR controller and clear BlueZ's 180-second discoverable timeout
//   2. register profiles, pairing agent and native incoming phone mode
//   3. add the two CarPlay/iAP2 UUIDs through the kernel mgmt control channel
//      (this is what puts them in the classic Bluetooth EIR)
//   4. make the adapter discoverable and pairable
// Off removes the two UUIDs and restores the scan settings we changed.
//
// The TCU uses ToggleSap and SapEnabled. Onboard Wi-Fi gets a separate
// AP on its existing radio so the station can stay connected.
#define _GNU_SOURCE
#include "carplay_log.h"
#include "radio_snapshot.h"
#include "rootd_adapter.h"
#include "rootd_bluetooth_log.h"
#include "rootd_front_guard.h"
#include "rootd_front_idle.h"
#include "rootd_front_load.h"
#include "rootd_front_patch.h"
#include "rootd_front_store.h"
#include "rootd_bluetooth.h"
#include "rootd_iap2.h"
#include "rootd_receiver_id.h"
#include "rootd_pairing.h"
#include "rootd_profile.h"
#include "rootd_reconnect.h"
#include "rootd_state.h"
#include "rootd_service.h"
#include "rootd_wifi.h"
#include "rootd_ap.h"
#include "rootd_ap_dhcp.h"
#include "rootd_firewall.h"
#include "rootd_sim_share.h"
#include "hotspot_info.h"
#include "rootd_control.h"
#include "rootd_discovery.h"
#include "rootd_domain.h"
#include "rootd_rebootguard.h"
#include "rootd_input_peers.h"
#include "rootd_restore.h"
#include "rootd_phones.h"
#include <sys/eventfd.h>
#include <dbus/dbus.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pwd.h>
#include <signal.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CONTROL_PATH "/run/allplay-rootd.sock"
#define LOCK_PATH "/run/allplay-rootd.lock"
#define ADAPTER_IFACE "org.bluez.Adapter1"
#define CONNMAN_DEST "com.tesla.ConnmanDbus"
#define CONNMAN_PATH "/ConnmanDbus"
#define CONNMAN_IFACE "com.tesla.ConnmanDbus"
#define ALLPLAY_UI "/usr/tesla/UI/apps"
#define ALLPLAY_UI_APP "/usr/tesla/UI/apps/AllPlayView"
#define ALLPLAY_SCHED_SO "/usr/tesla/UI/apps/AllPlayView/allplay_sched4.so"
#define ALLPLAY_VIEW_SO "/usr/tesla/UI/apps/AllPlayView/libAllPlayView.so"
#define QTCAR_PIDFILE "/run/service/qtcar/qtcar.pid"
#define XPIN_CONTROL "/sys/kernel/security/xpin/control"
#define XPIN_IOC_ADD_EXCEPTIONS _IOW('X', 0x01, unsigned int)

// Main-thread selection. The dispatcher takes its own immutable copy.
static AllplayAdapter adapter;
static FrontGuard front_guard;
static FrontPowerGuard front_power;
#ifndef ALLPLAY_HOSTED
static FrontPhoneRetry front_phone;
static long long front_enable_until;
static struct {
    char owner[256], id[DEVICE_ID_SIZE];
    AllplayAdapter adapter;
    long long verify_at;
} front_mode;
#endif
static int bluetooth_log_fd = -1;
static int wifi_resume_fd = -1;
static long long next_bluetooth_log;
static AdapterRole required_adapter;
static RootdRadios radios = {.hci = HCI_UNKNOWN};
static gid_t viewer_group;
static uid_t viewer_uid;
static Hotspot hotspot;
static bool share_requested;
static SimShareState share_state = SIM_SHARE_OFF;
static int info_listener = -1;
static bool handoff_ready;
static char failed_adapter[18];
// A radio may already be in use by the vehicle when CarPlay starts.
static struct {
    bool uuids, pairable, discoverable;
    dbus_uint32_t timeout;
} changed;

static volatile sig_atomic_t running = 1;
static DBusConnection *bus;
static enum { BT_OFF, BT_STARTING, BT_PREPARED, BT_ADVERTISING } bt_state;
static long long last_bt_tick;
static long long next_iap2_refresh;
static long long next_switch_check;
static int actual_bt = -1, actual_hotspot = -1;

static void publish_switches(int bluetooth, unsigned pending) {
    rootd_state_publish(bluetooth, actual_hotspot, pending, radios, rootd_domain_status(), share_state,
                        rootd_mfi_missing());
}

// Main thread only. Keep the pre-suspend intent separate from the live
// values published to the UI while the two services are coming back.
enum { WAKE_BT = 1u, WAKE_AP = 2u };
static struct {
    unsigned wanted, repair, watch;
    bool ap_off_requested, ap_cycled, ap_restart, ap_link_repair;
    unsigned ap_attempts;
    long long freeze_until, watch_until, bt_due, ap_due, ap_bad_since;
} radio;

static void on_signal(int sig) {
    (void)sig;
    running = 0;
}

static void logmsg(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    fputs("allplay-rootd: ", stderr);
    vfprintf(stderr, fmt, ap);
    fputc('\n', stderr);
    va_end(ap);
    fflush(stderr);
}

static long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000 + ts.tv_nsec / 1000000;
}

#ifndef ALLPLAY_HOSTED
static void qtcar_tick(void);
#else
static void qtcar_tick(void) {}
#endif
static void bt_tick(void);
static const char *root_base(void);
static void base_path(char *out, size_t cap, const char *rel);
static void refresh_iap2_config(void);
static int sap_enabled(void);
static void clear_handoff(void) {
    rootd_reconnect_ready(false);
    rootd_iap2_clear_config();
    handoff_ready = false;
    next_iap2_refresh = 0;
}

static void sync_sharing(const Hotspot *ap) {
    if (share_requested && ap) {
        if (info_listener < 0) {
            info_listener = rootd_control_info_listen(HOTSPOT_INFO_PATH, viewer_group);
            if (info_listener < 0) logmsg("hotspot info listener: %s", strerror(errno));
        }
    } else if (info_listener >= 0) {
        close(info_listener);
        info_listener = -1;
        unlink(HOTSPOT_INFO_PATH);
    }
    SimShareState next = rootd_sim_share_sync(share_requested, ap, now_ms());
    rootd_ap_dhcp_policy(ap && rootd_ap_matches(ap), next == SIM_SHARE_ACTIVE);
    if (next != share_state) {
        const char *status = next == SIM_SHARE_OFF ? "off" :
                             next == SIM_SHARE_WAIT_AP ? "waiting for hotspot" :
                             next == SIM_SHARE_WAIT_CELL ? "waiting for cellular" :
                             next == SIM_SHARE_ACTIVE ? "routing active" : "rule update failed";
        logmsg("sim-share: %s", status);
        share_state = next;
    }
}

static void withdraw_hotspot(void) {
    sync_sharing(NULL);
    clear_handoff();
    if (hotspot.index) rootd_reconnect_hotspot_changed();
    hotspot = (Hotspot){0};
    hotspot_publish(HOTSPOT_PATH, NULL, viewer_group);
    rootd_firewall_sync(NULL, viewer_uid, now_ms());
}

static bool bluetooth_disable(void);
static int read_boolean(const char *dest, const char *path, const char *iface, const char *name);
static bool read_property(const char *dest, const char *path, const char *iface,
                          const char *name, int type, void *out);

// Arm the GUI before the first ToggleSap. The station preference belongs to
// QtCar. Never issue a station power command here, including on timeout.
static void wifi_resume_window(bool active) {
    if (!active) {
        if (wifi_resume_fd >= 0)
            radio_publish(&wifi_resume_fd, WIFI_RESUME_PATH, NULL, 0, viewer_group);
        return;
    }
    if (rootd_wifi_tcu() != 1) return;
    struct timespec boot;
    if (clock_gettime(CLOCK_BOOTTIME, &boot)) return;
    char line[48];
    int n = snprintf(line, sizeof line, "v1 %lld\n", (long long)boot.tv_sec);
    if (!radio_publish(&wifi_resume_fd, WIFI_RESUME_PATH, line, n, viewer_group))
        logmsg("resume: cannot publish Wi-Fi recovery window");
}

static void radio_request(unsigned bit, bool on) {
    // A new switch command supersedes only that switch's automatic work.
    radio.repair &= ~bit;
    radio.watch &= ~bit;
    if (on) radio.wanted |= bit;
    else radio.wanted &= ~bit;
    if (bit == WAKE_AP) {
        wifi_resume_window(false);
        radio.ap_off_requested = !on;
        radio.ap_restart = radio.ap_cycled = radio.ap_link_repair = false;
        radio.ap_bad_since = radio.ap_due = 0;
        radio.ap_attempts = 0;
    }
    if (bit == WAKE_BT && !on) front_power = (FrontPowerGuard){0};
}

static void observe_suspend(void) {
    // pm-suspend touches this marker BEFORE turning peripherals off. Freeze
    // the snapshot through the hooks, even if ConnMan reports false early.
    // An aborted suspend must not trigger any radio writes.
    static bool initialized;
    static struct timespec marker;
    static long long last_sleep;
    struct stat st;
    long long t = now_ms();
    if (stat("/var/.last_failed_pm_suspend_devs", &st) == 0 &&
        (marker.tv_sec != st.st_mtim.tv_sec || marker.tv_nsec != st.st_mtim.tv_nsec)) {
        marker = st.st_mtim;
        if (initialized) radio.freeze_until = t + 90000;
    }
    // Only BOOTTIME counts time spent asleep. Neither a clock correction
    // nor waiting for a D-Bus reply should look like a wake.
    struct timespec boot;
    t = now_ms();
    if (clock_gettime(CLOCK_BOOTTIME, &boot) || now_ms() - t > 50) return;
    long long slept = (long long)boot.tv_sec * 1000 + boot.tv_nsec / 1000000 - t;
    long long delta = slept - last_sleep;
    last_sleep = slept;
    if (!initialized) { initialized = true; return; }
    if (delta < 500) return;
    radio.freeze_until = 0;
    radio.watch = radio.repair = radio.wanted;
    radio.watch_until = t + 30000;
    wifi_resume_window((radio.wanted & WAKE_AP) != 0);
    radio.bt_due = t + 2000;
    radio.ap_due = t + 5000;
    radio.ap_bad_since = 0;
    radio.ap_cycled = radio.ap_restart = radio.ap_link_repair = false;
    radio.ap_attempts = 0;
    logmsg("resume after %lld ms, restore bluetooth=%d hotspot=%d", delta,
           !!(radio.wanted & WAKE_BT), !!(radio.wanted & WAKE_AP));
    if (!radio.repair) return;
    rootd_reconnect_ready(false);
    if (radio.repair & WAKE_AP) withdraw_hotspot();
    next_switch_check = 0;
}

static bool ensure_bus(void) {
    if (bus && dbus_connection_get_is_connected(bus)) return true;
    if (bus) {
        dbus_connection_close(bus);
        dbus_connection_unref(bus);
        bus = NULL;
    }
    DBusError err;
    dbus_error_init(&err);
    bus = dbus_bus_get_private(DBUS_BUS_SYSTEM, &err);
    if (!bus) {
        logmsg("system bus connect failed: %s", err.message ? err.message : "?");
        dbus_error_free(&err);
        return false;
    }
    dbus_connection_set_exit_on_disconnect(bus, FALSE);
    return true;
}

// Takes ownership of msg.  Returns the reply (caller unrefs) or NULL.
static DBusMessage *bus_call(DBusMessage *msg, int timeout_ms) {
    if (!ensure_bus()) {
        dbus_message_unref(msg);
        return NULL;
    }
    const char *member = dbus_message_get_member(msg);
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(
        bus, msg, timeout_ms, &err);
    if (reply && dbus_message_get_type(reply) == DBUS_MESSAGE_TYPE_ERROR) {
        dbus_message_unref(reply);
        reply = NULL;
    }
    if (!reply) {
        logmsg("D-Bus %s failed: %s", member ? member : "?",
               err.message ? err.message : "?");
    }
    dbus_error_free(&err);
    dbus_message_unref(msg);
    return reply;
}

static bool set_adapter_variant(const char *property, char type,
                                const void *value) {
    if (!ensure_bus() || rootd_adapter_live(bus, &adapter) != 1) return false;
    DBusMessage *msg = dbus_message_new_method_call(
        adapter.owner, adapter.path, DBUS_INTERFACE_PROPERTIES, "Set");
    if (!msg) return false;
    DBusMessageIter it, var;
    const char *iface = ADAPTER_IFACE;
    dbus_message_iter_init_append(msg, &it);
    if (!dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &iface) ||
        !dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &property)) {
        dbus_message_unref(msg);
        return false;
    }
    char sig[2] = { type, '\0' };
    if (!dbus_message_iter_open_container(&it, DBUS_TYPE_VARIANT, sig, &var)) {
        dbus_message_unref(msg);
        return false;
    }
    if (type == DBUS_TYPE_BOOLEAN) {
        dbus_bool_t v = *(const dbus_bool_t *)value;
        dbus_message_iter_append_basic(&var, DBUS_TYPE_BOOLEAN, &v);
    } else if (type == DBUS_TYPE_UINT32) {
        dbus_uint32_t v = *(const dbus_uint32_t *)value;
        dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v);
    } else {
        dbus_message_iter_abandon_container(&it, &var);
        dbus_message_unref(msg);
        return false;
    }
    dbus_message_iter_close_container(&it, &var);
    DBusMessage *reply = bus_call(msg, 5000);
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
}

static bool adapter_bool(const char *property, bool value) {
    dbus_bool_t v = value ? TRUE : FALSE;
    return set_adapter_variant(property, DBUS_TYPE_BOOLEAN, &v);
}

static void adapter_timeout_zero(void) {
    dbus_uint32_t timeout, zero = 0;
    if (read_property(adapter.owner, adapter.path, ADAPTER_IFACE, "DiscoverableTimeout",
                      DBUS_TYPE_UINT32, &timeout) && timeout &&
        set_adapter_variant("DiscoverableTimeout", DBUS_TYPE_UINT32, &zero))
        changed.timeout = timeout;
}

static bool enable_scan_flag(const char *name, bool *modified) {
    dbus_bool_t enabled;
    if (!read_property(adapter.owner, adapter.path, ADAPTER_IFACE, name,
                       DBUS_TYPE_BOOLEAN, &enabled)) return false;
    if (enabled) return true;
    if (!adapter_bool(name, true)) return false;
    *modified = true;
    return true;
}

static bool enable_scan(void) {
    adapter_timeout_zero();
    return enable_scan_flag("Pairable", &changed.pairable) &&
           enable_scan_flag("Discoverable", &changed.discoverable);
}

static AdapterUuidResult publish_carplay_uuids(void) {
    // Off and hard failure must clean up even a partially installed pair.
    changed.uuids = true;
    AdapterUuidResult result = rootd_adapter_set_uuid(&adapter, CARPLAY_UUID, true);
    if (result == ADAPTER_UUID_OK)
        result = rootd_adapter_set_uuid(&adapter, WIRELESS_IAP_UUID, true);
    if (result == ADAPTER_UUID_BUSY)
        logmsg("hci%u UUID update still busy, keeping profiles for retry", adapter.index);
    return result;
}

static int adapter_live(void) {
    return rootd_adapter_live(ensure_bus() ? bus : NULL, &adapter);
}

static void forget_adapter(void) {
    next_bluetooth_log = 0;
    rootd_front_forget(&front_guard);
    clear_handoff();
    allplay_publish_address(ADAPTER_ADDRESS_PATH, NULL, viewer_group);
    rootd_phones_close(DEVICES_PATH);
    adapter = (AllplayAdapter){0};
    radios.hci = HCI_UNKNOWN;
    radios.role = ADAPTER_UNKNOWN;
    memset(&changed, 0, sizeof changed);
}

static const char *adapter_label(AdapterRole role) {
    return role == ADAPTER_REAR ? "rear" : role == ADAPTER_FRONT ? "front" : "unassigned";
}

// One-shot check alongside a running daemon. Never publish snapshots, power
// a controller, register an agent, or start the USB helper from this path.
static const char *native_stack_label(const AllplayAdapter *a) {
    if (!allplay_native_pairing(a)) return "";
    return a->direct_qca ? " stack=bluez-qca pairing=native" : " stack=bluez-bcm pairing=native";
}

static int check_bluetooth(bool check_patch) {
    if (!dbus_threads_init_default() || !ensure_bus()) return check_patch ? 2 : 3;
    AllplayAdapter candidate;
    int result = rootd_adapter_find(bus, check_patch ? ADAPTER_FRONT : required_adapter,
                                    NULL, &candidate, NULL);
    if (result == 1 && rootd_adapter_live(bus, &candidate) != 1) result = -1;
    FrontPatch patch = {0};
    FrontFirmware status = FRONT_FW_UNKNOWN;
    if (check_patch && result == 1) status = rootd_front_probe(bus, &candidate, &patch);
    bool synergy = result == 0 && (check_patch || required_adapter != ADAPTER_REAR) &&
                   rootd_front_uart_synergy();
    if (synergy) {
        AdapterVersions v = rootd_adapter_versions(bus, ADAPTER_FRONT);
        printf("front=unknown stack=qca transport=uart service=%s hardware=%s software=%s "
               "reason=no-front-bluez",
               v.available ? "available" : "unavailable",
               *v.hardware ? v.hardware : "unknown", *v.software ? v.software : "unknown");
        if (rootd_front_uart_ready(&patch.expected))
            printf(" expected=0x%04X", patch.expected.patch);
        puts(" running=unknown");
    }
    dbus_connection_close(bus);
    dbus_connection_unref(bus);
    bus = NULL;
    if (check_patch) {
        if (result != 1) {
            if (!synergy) puts("front=unknown reason=no-confirmed-front-controller");
            return 2;
        }
        char selected[18];
        bool known = allplay_read_address(ADAPTER_ADDRESS_PATH, selected);
        printf("controller=hci%u role=front allplay_selected=%s\n", candidate.index,
               !known ? "unknown" : !strcmp(selected, candidate.address) ? "yes" : "no");
        if (candidate.native_bcm) {
            puts("front=not_applicable stack=bluez-bcm reason=not-qca-tcu");
            return 2;
        }
        printf("front=%s", rootd_patch_label(status));
        if (candidate.direct_qca) printf(" stack=bluez-qca transport=uart");
        if (patch.expected.patch) printf(" expected=0x%04X", patch.expected.patch);
        if (patch.lmp) printf(" lmp_subversion=0x%04X", patch.lmp);
        if (patch.product)
            printf(" product=0x%08X rom=0x%04X running=0x%04X",
                   patch.product, patch.rom, patch.patch);
        putchar('\n');
        return status == FRONT_FW_WARM ? 0 : status == FRONT_FW_MISMATCH ? 1 : 2;
    }
    if (result == 1) {
        printf("hci%u (%s, BR/EDR)%s\n", candidate.index, adapter_label(candidate.role),
               native_stack_label(&candidate));
        return 0;
    }
    logmsg("%s", result == 0 ? "no matching BlueZ BR/EDR adapter" : "Bluetooth inventory unavailable");
    return result == 0 ? 1 : 3;
}

#ifndef ALLPLAY_HOSTED
// ---------------------------------------------------------------------------
// Front QCA Bluetooth bootstrap
//
// A QCA TCU or direct UART can boot the Synergy stack. Its firmware may also
// contain a bluez-tcu or bluez-qca branch, but /usr/bin/bt-type never selects
// one. Switching avoids changing the system image:
//   * bind-mount a small bt-type override which reports the BlueZ stack
//   * give that file an XPin exception (or temporarily disable XPin)
//   * for the TCU, put only the helpers that read bt-type or open its serial
//     port in AppArmor complain mode. The direct UART already has usable
//     AppArmor profiles, so those must stay in force.
//   * restart the front btd, keeping the TCU's running QtCar client
//   * the direct UART's qca2 driver downloads the patch and NVM itself, so
//     its radio must be power-cycled instead of reusing Synergy's firmware
//
// Do not replace the AppArmor profiles of btd, bluetoothd, btd-helper or
// obexd: an empty complain profile removes their D-Bus permissions, and btd
// then fails its system-bus connection. The change is runtime-only; a reboot
// restores Synergy (and rootd applies the switch again when needed).
// ---------------------------------------------------------------------------
#define FRONT_BT_TYPE "/run/allplay/bt-type"
#define FRONT_BT_TYPE_TARGET "/usr/bin/bt-type"
#define FRONT_BT_XPIN_LIST "/run/allplay/front-bt.xpin"
#define FRONT_BT_PROFILE "/run/allplay/front-bt.complain.profile"
#define FRONT_BT_ENFORCE "/sys/kernel/security/xpin/enforce"
#define FRONT_BT_MARKER "/var/run/btd/bt-front"
#define FRONT_BT_STORE "/var/lib/btd"

static const char *const front_bt_apparmor_profiles[] = {
    "/usr/bin/btattach",
    "/usr/bin/bt-power-tcu",
    "/usr/bin/bttcuctl",
    "/usr/bin/bt-reset",
};

static bool front_bt_ready;
static unsigned front_bt_handover_failures;
static long long front_bt_switched_at;
static long long front_bt_retry_at;
static FrontStability front_oem;
static FrontHandover front_handover;
static FrontStoreWatch front_store_watch;

static bool front_bt_write(const char *path, const char *text, mode_t mode) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_NOFOLLOW, mode);
    if (fd < 0) return false;
    bool ok = true;
    for (const char *p = text; *p;) {
        ssize_t n = write(fd, p, strlen(p));
        if (n > 0) {
            p += n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            ok = false;
            break;
        }
    }
    if (fchmod(fd, mode) < 0) ok = false;
    if (close(fd) < 0) ok = false;
    return ok;
}

static bool front_bt_supported(const char *target) {
    static const char *const paths[] = {
        "/usr/bin/bt-type", "/usr/bin/btattach", "/etc/sv/btd/run", "/etc/sv/btattach/run",
        "/usr/bin/bt-power", "/etc/sv/qtcar-bluetooth/run",
    };
    for (size_t i = 0; i < sizeof paths / sizeof *paths; ++i)
        if (access(paths[i], F_OK)) return false;
    if (!strcmp(target, "bluez-tcu")) {
        static const char *const tcu[] = {
            "/sys/bus/platform/devices/TCU0001:00", "/usr/bin/bt-power-tcu",
            "/etc/sv/bt-tunnel/run", "/etc/sandbox.d/vars/btd.bluez.tcu.vars",
            "/etc/sandbox.d/vars/btattach.tcu.vars",
        };
        for (size_t i = 0; i < sizeof tcu / sizeof *tcu; ++i)
            if (access(tcu[i], F_OK)) return false;
        return true;
    }
    if (!strcmp(target, "bluez-qca")) {
        static const char *const qca[] = {
            "/sys/bus/platform/devices/BTQC6595:00", "/dev/ttyBT", "/usr/bin/bt-power-mcu",
            "/etc/sv/bluetoothd/run", "/etc/sv/btd-helper/run",
            "/etc/sv/dbus-session-btd/run", "/etc/sv/obexd/run", "/etc/sv/dbus/run",
            "/etc/kafel/btd.kafel", "/etc/kafel/btattach.kafel",
            "/etc/sandbox.d/vars/btd.bluez.vars", "/etc/sandbox.d/vars/btattach.vars",
        };
        for (size_t i = 0; i < sizeof qca / sizeof *qca; ++i)
            if (access(qca[i], F_OK)) return false;
        return true;
    }
    return false;
}

static bool front_bt_marker_present(void) {
    struct stat st;
    return stat(FRONT_BT_MARKER, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 0;
}

static bool front_bt_xpin_allow(void) {
    int cfd = open(XPIN_CONTROL, O_RDONLY | O_CLOEXEC);
    if (cfd < 0) {
        if (errno == ENOENT) return true; // No XPin on this kernel.
        logmsg("front Bluetooth: open %s: %s", XPIN_CONTROL, strerror(errno));
        return false;
    }
    if (!front_bt_write(FRONT_BT_XPIN_LIST,
                        "## XPin Exceptions List\n" FRONT_BT_TYPE "\n", 0600)) {
        logmsg("front Bluetooth: write %s: %s", FRONT_BT_XPIN_LIST, strerror(errno));
        close(cfd);
        return false;
    }
    int lfd = open(FRONT_BT_XPIN_LIST, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (lfd < 0) {
        logmsg("front Bluetooth: open %s: %s", FRONT_BT_XPIN_LIST, strerror(errno));
        close(cfd);
        return false;
    }
    unsigned int fd = (unsigned int)lfd;
    int rc = ioctl(cfd, XPIN_IOC_ADD_EXCEPTIONS, &fd);
    if (rc < 0 && errno != EINPROGRESS && errno != EALREADY)
        logmsg("front Bluetooth XPin exception import: %s", strerror(errno));
    else if (rc < 0)
        rc = 0; // The exception was already imported by an earlier attempt.
    close(lfd);
    close(cfd);
    return rc == 0;
}

static bool front_bt_xpin_disable(void) {
    int fd = open(FRONT_BT_ENFORCE, O_WRONLY | O_CLOEXEC);
    if (fd < 0) {
        if (errno != ENOENT)
            logmsg("front Bluetooth: open %s: %s", FRONT_BT_ENFORCE, strerror(errno));
        return false;
    }
    ssize_t n = write(fd, "0\n", 2);
    if (n < 0) logmsg("front Bluetooth: disable XPin: %s", strerror(errno));
    close(fd);
    if (n == 2) logmsg("front Bluetooth: XPin enforcement disabled temporarily");
    return n == 2;
}

static bool front_bt_complain(const char *name) {
    FILE *out = fopen(FRONT_BT_PROFILE, "w");
    if (!out) {
        logmsg("front Bluetooth: write %s: %s", FRONT_BT_PROFILE, strerror(errno));
        return false;
    }
    int written = fprintf(out, "profile %s flags=(complain) {\n}\n", name);
    int closed = fclose(out);
    if (written <= 0 || closed != 0) return false;
    pid_t child = fork();
    if (child < 0) {
        logmsg("front Bluetooth: fork apparmor_parser: %s", strerror(errno));
        return false;
    }
    if (child == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        execl("/sbin/apparmor_parser", "apparmor_parser", "-r", "-T", "-K",
              FRONT_BT_PROFILE, (char *)NULL);
        _exit(127);
    }
    int status = 0;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) {
            logmsg("front Bluetooth: waitpid apparmor_parser: %s", strerror(errno));
            return false;
        }
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        logmsg("front Bluetooth: apparmor_parser failed for %s (status 0x%x)", name, status);
        return false;
    }
    return true;
}

static bool front_bt_apparmor(void) {
    if (access("/sys/kernel/security/apparmor", F_OK) != 0) return true;
    for (size_t i = 0; i < sizeof front_bt_apparmor_profiles / sizeof *front_bt_apparmor_profiles; ++i)
        if (!front_bt_complain(front_bt_apparmor_profiles[i])) return false;
    logmsg("front Bluetooth: helper AppArmor profiles set to complain");
    return true;
}

static bool front_bt_mounted(void) {
    struct stat source, target;
    return stat(FRONT_BT_TYPE, &source) == 0 && stat(FRONT_BT_TYPE_TARGET, &target) == 0 &&
           source.st_dev == target.st_dev && source.st_ino == target.st_ino;
}

static bool front_bt_mount(void) {
    if (front_bt_mounted()) return true;
    if (mount(FRONT_BT_TYPE, FRONT_BT_TYPE_TARGET, NULL, MS_BIND, NULL) < 0) {
        logmsg("front Bluetooth: bind mount %s: %s", FRONT_BT_TYPE_TARGET, strerror(errno));
        return false;
    }
    if (!front_bt_mounted()) {
        logmsg("front Bluetooth: bind mount verification failed");
        umount2(FRONT_BT_TYPE_TARGET, MNT_DETACH);
        return false;
    }
    return true;
}

static void front_bt_unmount(void) {
    if (front_bt_mounted() && umount2(FRONT_BT_TYPE_TARGET, MNT_DETACH) < 0)
        logmsg("front Bluetooth: unmount %s: %s", FRONT_BT_TYPE_TARGET, strerror(errno));
}

static int front_bt_service(const char *verb, const char *service) {
    pid_t child = fork();
    if (child < 0) {
        logmsg("front Bluetooth: fork sv: %s", strerror(errno));
        return -1;
    }
    if (child == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        if (service)
            execl("/sbin/sv", "sv", "-w", "10", verb, service, (char *)NULL);
        else
            execl("/usr/bin/timeout", "timeout", "25", "/usr/bin/bt-power", verb, (char *)NULL);
        _exit(127);
    }
    int status = 0;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) return -1;
    }
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static bool front_bt_wait(long long until) {
    while (now_ms() < until) {
        if (!running) return false;
        if (front_bt_marker_present()) return true;
        usleep(100000);
    }
    return front_bt_marker_present();
}

static bool front_native_flag_clear(const char *name) {
    static const char stack[] = "com.tesla.BluetoothStack";
    return read_boolean(stack, "/BluetoothStack", stack, name) == 0;
}

static bool front_bt_settled(void) {
    // sv can report success before QtCar connects to btd.
    unsigned stable = 0;
    long long until = now_ms() + 10000;
    while (running && now_ms() < until) {
        usleep(500000);
        if (front_bt_marker_present() && front_native_flag_clear("adapterAbnormal")) {
            if (++stable == 8) return true;
        } else {
            stable = 0;
        }
    }
    return false;
}

static const char *front_bt_target(FrontImage *image) {
    // Choose by the active selector first, so a board that exposes both
    // platform devices can never take the other transport's handover path.
    if (rootd_adapter_stack_is("qca-tcu") || rootd_adapter_stack_is("bluez-tcu"))
        return rootd_front_tcu_ready(image) ? "bluez-tcu" : NULL;
    if (rootd_adapter_stack_is("qca"))
        return rootd_front_uart_ready(image) ? "bluez-qca" : NULL;
    return NULL;
}

static bool front_bt_target_attached(const char *target) {
    if (!strcmp(target, "bluez-qca"))
        return rootd_adapter_stack_is("qca");
    if (!strcmp(target, "bluez-tcu"))
        return rootd_adapter_stack_is("qca-tcu") || rootd_adapter_stack_is("bluez-tcu");
    return false;
}

// An external TCU reset can start bt-migrate before the first cold sample.
// Only our BlueZ selector guarantees there is no native Synergy writer.
static void front_bt_watch_store(void) {
    if (front_handover.active) return;
    bool present = front_bt_marker_present();
    bool held = front_store_watch.held;
    if (!held && (present || required_adapter == ADAPTER_REAR || front_guard.fallback ||
                  !front_bt_mounted() || rootd_front_store_inspect(FRONT_BT_STORE) != FRONT_STORE_SYNERGY ||
                  !rootd_adapter_stack_is("bluez-tcu"))) return;
    if (!rootd_front_store_watch(&front_store_watch, FRONT_BT_STORE, present, now_ms()))
        logmsg("front Bluetooth: pairing store protection failed, preserving files");
    else if (held != front_store_watch.held)
        logmsg("front Bluetooth: pairing store %s after controller loss",
               held ? "restored" : "parked");
}

static bool front_bt_restore_store(void) {
    if (!front_store_watch.held) return rootd_front_store_restore(FRONT_BT_STORE);
    if (!rootd_front_store_release(&front_store_watch, FRONT_BT_STORE)) return false;
    logmsg("front Bluetooth: pairing store restored after controller loss");
    return true;
}

static void front_bt_rollback(void) {
    front_handover = (FrontHandover){0};
    front_oem = (FrontStability){0};
    logmsg("front Bluetooth: controller handover failed, restoring Synergy");
    front_bt_unmount();
    if (!front_bt_restore_store())
        logmsg("front Bluetooth: check pairing store before retrying, no file overwritten");
    int btd = front_bt_service("restart", "btd");
    int client = front_bt_service("restart", "qtcar-bluetooth");
    if (btd || client)
        logmsg("front Bluetooth: rollback incomplete btd_status=%d client_status=%d", btd, client);
}

static void front_bt_attached(const char *target) {
    front_handover = (FrontHandover){0};
    if (!front_bt_restore_store())
        logmsg("front Bluetooth: pairing store conflict, preserving both files");
    logmsg("front Bluetooth: firmware %s attached a controller", target);
    front_bt_handover_failures = 0;
    front_bt_ready = true;
    front_bt_switched_at = now_ms();
}

static bool front_bt_activate(const char *target) {
    char script[64];
    if (mkdir("/run/allplay", 0755) < 0 && errno != EEXIST) {
        logmsg("front Bluetooth: create /run/allplay: %s", strerror(errno));
        return false;
    }
    if (snprintf(script, sizeof script, "#!/bin/sh\necho %s\n", target) >= (int)sizeof script ||
        !front_bt_write(FRONT_BT_TYPE, script, 0755)) {
        logmsg("front Bluetooth: write %s: %s", FRONT_BT_TYPE, strerror(errno));
        return false;
    }
    if (!front_bt_xpin_allow())
        logmsg("front Bluetooth: XPin exception unavailable, retrying after verification");
    // The direct UART uses the stock bluez-qca helpers, whose profiles are
    // already sufficient. Only the TCU helpers need temporary complain mode.
    if (!strcmp(target, "bluez-tcu") && !front_bt_apparmor()) return false;
    if (!front_bt_mount()) return false;
    if (!rootd_adapter_stack_is(target)) {
        front_bt_xpin_disable();
        if (!rootd_adapter_stack_is(target)) {
            logmsg("front Bluetooth: bt-type still reports the Synergy stack");
            front_bt_unmount();
            return false;
        }
    }

    logmsg("front Bluetooth: switching front to firmware %s", target);
    // Stop the XML writer before deciding which format is on disk. The
    // native LGIT migration removes Synergy records even when it imports
    // zero devices. Keep the original inode out of that migration only
    // during this handover, including the QtCar client restart.
    int stop_status = front_bt_service("stop", "btd");
    if (stop_status || !running || !rootd_front_store_park(FRONT_BT_STORE)) {
        logmsg("front Bluetooth: handover failed reason=%s",
               stop_status ? "btd-stop-failed" : !running ? "shutting-down" : "store-park-failed");
        goto rollback;
    }
    if (!strcmp(target, "bluez-qca") && front_bt_service("cycle", NULL) != 0) {
        logmsg("front Bluetooth: direct QCA power cycle failed");
        goto rollback;
    }
    bool recovering = front_guard.attempts && !strcmp(target, "bluez-tcu");
    long long started = now_ms();
    int status = front_bt_service("start", "btd");
    // sv -w 10 may time out with the supervisor still starting btd. Only
    // a real controller and a healthy native service can complete the switch.
    bool slow = recovering && status == 1 && now_ms() - started >= 9500;
    if (status && !slow) {
        logmsg("front Bluetooth: handover failed reason=btd-start-failed status=%d", status);
        goto rollback;
    }
    if (recovering) {
        front_handover = (FrontHandover){.active = true, .started = started, .next_check = started + 5000};
        logmsg("front Bluetooth: handover pending stage=btd status=%d timeout_ms=%d",
               status, FRONT_HANDOVER_LIMIT_MS);
        return true;
    }
    // Allow the new btd and bluetoothd to publish their D-Bus objects.
    for (int i = 0; i < 50 && running; ++i) usleep(100000);
    if (!running || !front_bt_wait(now_ms() + 10000)) {
        logmsg("front Bluetooth: handover failed reason=%s", running ? "marker-timeout" : "shutting-down");
        goto rollback;
    }
    // On TCU the running client follows btd's owner change and can already
    // have reconnected. A second client initialization disconnects that phone.
    const char *verb = !strcmp(target, "bluez-tcu") ? "start" : "restart";
    if (front_bt_service(verb, "qtcar-bluetooth") != 0) {
        logmsg("front Bluetooth: sv %s qtcar-bluetooth returned non-zero", verb);
        goto rollback;
    }
    if (!front_bt_settled()) {
        logmsg("front Bluetooth: handover failed reason=front-not-stable");
        goto rollback;
    }
    front_bt_attached(target);
    return true;

rollback:
    front_bt_rollback();
    return false;
}

static const char *front_handover_blocker(void) {
    FrontStore store = rootd_front_store_inspect(FRONT_BT_STORE);
    if (store == FRONT_STORE_ERROR) return "pairing-store-unsafe";
    if (store == FRONT_STORE_LGIT) return "pairing-store-lgit";
    if (!front_native_flag_clear("adapterAbnormal")) return "native-health-unconfirmed";
    if (!front_native_flag_clear("phoneConnected")) return "native-phone-not-idle";
    if (!front_native_flag_clear("mediaplayerConnected")) return "native-media-not-idle";
    const char *reason = rootd_front_park_blocker();
    if (reason) return reason;
    if (!running) return "shutting-down";
    return (rootd_control_pending() & WAKE_BT) ? "bluetooth-request" : NULL;
}

// A killed daemon may leave the original inode parked. Resume the
// transaction only if there is no second database at the active name.
static void front_bt_recover_store(void) {
    if (required_adapter == ADAPTER_REAR ||
        (access("/sys/bus/platform/devices/TCU0001:00", F_OK) &&
         access("/sys/bus/platform/devices/BTQC6595:00", F_OK)) ||
        !(rootd_adapter_stack_is("qca-tcu") || rootd_adapter_stack_is("bluez-tcu") ||
          rootd_adapter_stack_is("qca") || rootd_adapter_stack_is("bluez-qca")) ||
        rootd_front_store_inspect(FRONT_BT_STORE) != FRONT_STORE_PARKED) return;
    if (front_bt_marker_present() && !front_bt_settled()) {
        logmsg("front Bluetooth: pairing store recovery waiting for a stable controller");
        return;
    }
    if (!rootd_front_store_restore(FRONT_BT_STORE))
        logmsg("front Bluetooth: interrupted pairing store restore conflicted, preserving files");
}

static bool front_bt_failed(void) {
    if (++front_bt_handover_failures >= 2 || front_guard.attempts >= 2) {
        logmsg("front Bluetooth: handover retries exhausted, checking for a rear controller");
        front_guard.fallback = true;
        return true;
    }
    front_bt_retry_at = now_ms() + 120000;
    logmsg("front Bluetooth: handover failed attempt=%u/2 retry_ms=120000", front_bt_handover_failures);
    return false;
}

static const char *front_bt_lookup(AllplayAdapter *front) {
    if (!front_bt_marker_present()) return "front-marker-missing";
    if (!ensure_bus()) return "system-bus-unavailable";
    int found = rootd_adapter_find(bus, ADAPTER_FRONT, NULL, front, NULL);
    if (found < 0) return "inventory-unavailable";
    if (!found) return "front-missing";
    if (allplay_native_pairing(front)) return "not-tcu";
    return rootd_adapter_front_marker(front) ? NULL : "front-marker-mismatch";
}

// Poll from the main loop while the store is parked. Do not register
// profiles on a transient HCI, re-enter activation or sleep through a toggle.
static void front_bt_handover_tick(void) {
    FrontHandover *h = &front_handover;
    long long t = now_ms();
    if (t < h->next_check && t - h->started < FRONT_HANDOVER_LIMIT_MS) return;
    bool marker = front_bt_marker_present();
    char owner[256] = {0};
    const char *reason = marker ? "client-not-started" : "front-marker-missing";
    if (marker && h->client_started) {
        reason = rootd_adapter_front_health(ensure_bus() ? bus : NULL, owner);
        if (!reason) reason = "front-not-stable";
    }
    t = now_ms();
    FrontHandoverStep step = rootd_front_handover_step(h, t, marker, owner);
    if (step == HANDOVER_WAIT) return;
    if (step == HANDOVER_READY) {
        // A stale marker and a healthy native owner can precede Adapter1.
        // Keep the store parked until the actual front is selectable.
        AllplayAdapter front;
        reason = front_bt_lookup(&front);
        t = now_ms();
        if (t - h->started >= FRONT_HANDOVER_LIMIT_MS) {
            step = HANDOVER_TIMEOUT;
            if (!reason) reason = "inventory-late";
        } else if (reason) {
            logmsg("front Bluetooth: handover pending stage=inventory reason=%s elapsed_ms=%lld",
                   reason, t - h->started);
            h->stable = (FrontStability){0};
            return;
        } else {
            logmsg("front Bluetooth: handover ready elapsed_ms=%lld", t - h->started);
            front_bt_attached("bluez-tcu");
            last_bt_tick = next_switch_check = 0;
            return;
        }
    }
    if (step == HANDOVER_START_CLIENT) {
        int status = front_bt_service("start", "qtcar-bluetooth");
        if (!status) {
            h->client_started = true;
            logmsg("front Bluetooth: handover pending stage=client elapsed_ms=%lld", now_ms() - h->started);
            return;
        }
        logmsg("front Bluetooth: handover failed reason=client-start-failed status=%d", status);
    } else if (step == HANDOVER_TIMEOUT) {
        logmsg("front Bluetooth: handover timeout stage=%s reason=%s elapsed_ms=%lld",
               h->client_started ? "client" : "btd", reason, t - h->started);
    }
    front_bt_rollback();
    front_bt_failed();
    last_bt_tick = next_switch_check = 0;
}

static const char *front_bt_oem_blocker(void) {
    char owner[256];
    const char *reason = rootd_adapter_front_health(ensure_bus() ? bus : NULL, owner);
    if (rootd_front_oem_ready(&front_oem, now_ms(), owner)) return NULL;
    return reason ? reason : "native-initializing";
}

// Called only while enabling Bluetooth. Return true to refresh the inventory.
// Keep Synergy in charge once the front recovery budget is exhausted.
static bool front_bt_maybe_switch(void) {
    if (front_guard.fallback || required_adapter == ADAPTER_REAR) return false;
    long long t = now_ms();
    if (front_bt_marker_present()) {
        front_bt_ready = true;
        return true;
    }
    if (front_bt_ready) {
        if (t - front_bt_switched_at < 30000) return false;
        logmsg("front Bluetooth: no controller after switch, retrying");
        front_bt_ready = false;
    }
    if (t < front_bt_retry_at) return false;
    // A powered-off btd cannot report idle. The power guard
    // handles an already selected UART stack without repeating handover.
    if (rootd_adapter_stack_is("bluez-qca")) {
        front_bt_retry_at = t + 30000;
        return false;
    }
    FrontImage image;
    const char *target = front_bt_target(&image);
    const char *reason = !target ? "transport-or-firmware-unavailable" :
                         !front_bt_supported(target) ? "missing-helpers" :
                         !front_bt_target_attached(target) ? "stack-changed" : NULL;
    if (!reason && front_guard.attempts && !strcmp(target, "bluez-tcu") && !front_bt_mounted())
        reason = front_bt_oem_blocker();
    if (!reason) reason = front_handover_blocker();
    if (reason) {
        int delay = front_guard.attempts ? 5000 : 30000;
        logmsg("front Bluetooth: handover deferred reason=%s retry_ms=%d", reason, delay);
        front_bt_retry_at = now_ms() + delay;
        return false;
    }
    if (!front_bt_activate(target)) return front_bt_failed();
    return !front_handover.active;
}
#endif

static int find_adapter(AllplayAdapter *next, bool *try_front) {
    AdapterRole target = rootd_front_target(&front_guard, required_adapter);
    return rootd_adapter_find(ensure_bus() ? bus : NULL, target, failed_adapter, next, try_front);
}

static bool select_adapter(void) {
    AllplayAdapter next;
    bool try_front;
    int result = find_adapter(&next, &try_front);
#ifndef ALLPLAY_HOSTED
    // A rear BlueZ controller can coexist with a native-only front stack.
    // Keep the fallback if handover is unavailable. Never switch while off.
    if (bt_state == BT_STARTING && (result == 0 || try_front) && front_bt_maybe_switch())
        result = find_adapter(&next, NULL);
#endif
    if (result != 1) {
        if (adapter.path[0]) forget_adapter();
        radios.hci = result == 0 ? HCI_MISSING : HCI_UNKNOWN;
        radios.role = ADAPTER_UNKNOWN;
        return false;
    }
    if (!allplay_same_adapter(&next, &adapter)) {
        forget_adapter();
        adapter = next;
        logmsg("selected hci%u (%s, BR/EDR)%s", adapter.index, adapter_label(adapter.role),
               native_stack_label(&adapter));
    }
    radios.hci = adapter.index;
    radios.role = adapter.role;
    return true;
}

static void pause_bluetooth(void) {
    logmsg("front Bluetooth: no usable rear controller, CarPlay Bluetooth paused until enabled");
    radio_request(WAKE_BT, false);
    bt_state = BT_OFF;
}

static void retry_adapter(void) {
    if (front_guard.fallback) {
        bluetooth_disable();
        pause_bluetooth();
        return;
    }
    logmsg("hci%u setup failed, will retry %s", adapter.index, required_adapter == ADAPTER_UNKNOWN ?
           "with another controller if available" : "on the requested controller");
    strcpy(failed_adapter, adapter.address);
    bluetooth_disable();
    bt_state = BT_STARTING;
    last_bt_tick = now_ms();
}

static bool bluetooth_enable(void) {
    if (bt_state == BT_ADVERTISING) {
        if (rootd_bluetooth_running() && actual_bt == 1 && adapter_live() == 1) return true;
        bluetooth_disable();
    }
    last_bt_tick = now_ms();
    if (bt_state == BT_PREPARED && adapter_live() != 1) {
        // A busy UUID update can leave a live dispatcher on the old adapter.
        bluetooth_disable();
        bt_state = BT_STARTING;
    }
    if (bt_state != BT_PREPARED) {
        bt_state = BT_STARTING;
#ifndef ALLPLAY_HOSTED
        if (front_handover.active) return false;
#endif
        if (!select_adapter()) {
#ifndef ALLPLAY_HOSTED
            if (front_handover.active) return false;
#endif
            if (front_guard.fallback && radios.hci == HCI_MISSING) {
                pause_bluetooth();
                return false;
            }
            logmsg("%s, will retry", radios.hci == HCI_MISSING ?
                   "no matching BlueZ BR/EDR adapter" : "Bluetooth inventory unavailable");
            return false;
        }
        if (!adapter_bool("Powered", true)) goto failed;
        if (!rootd_adapter_services(bus, &adapter))
            logmsg("hci%u service policy unavailable, leaving it unchanged", adapter.index);
        bt_state = BT_PREPARED;
        publish_switches(0, rootd_control_pending() | 1u);
    }
    // BlueZ profiles are global. A registration failure is not evidence
    // against this controller. Retry on the same one while it is present.
    if (!rootd_bluetooth_start(&adapter)) return false;
    if (adapter_live() != 1) goto failed;
    AdapterUuidResult result = publish_carplay_uuids();
    if (result == ADAPTER_UUID_BUSY) return false; // Keep BT_PREPARED and the selected HCI.
    if (result != ADAPTER_UUID_OK) goto failed;
    if (!allplay_publish_address(ADAPTER_ADDRESS_PATH, adapter.address, viewer_group)) {
        logmsg("cannot publish Bluetooth address for the receiver");
        goto failed;
    }
    // The following switch reconciliation binds iAP2 to the current AP.
    if (!rootd_bluetooth_running() || !enable_scan() || adapter_live() != 1) goto failed;
    bt_state = BT_ADVERTISING;
    next_bluetooth_log = 0;
    failed_adapter[0] = 0;
    last_bt_tick = now_ms();
    if (adapter.direct_qca) front_power = (FrontPowerGuard){0};
    logmsg("CarPlay Bluetooth advertising enabled on hci%u", adapter.index);
    return true;

failed:
    retry_adapter();
    return false;
}

static bool bluetooth_disable(void) {
    logmsg("disable CarPlay Bluetooth advertising");
#ifndef ALLPLAY_HOSTED
    if (front_mode.owner[0]) {
        const char *why = "controller-or-session-changed";
        if (allplay_same_adapter(&front_mode.adapter, &adapter) &&
            front_bt_mounted() && rootd_adapter_stack_is("bluez-tcu") &&
            rootd_adapter_front_marker(&adapter) && !rootd_reconnect_blocker() &&
            !rootd_discovery_active() && adapter_live() == 1)
            why = rootd_adapter_front_phone_mode(bus, &adapter, front_mode.id, false, front_mode.owner);
        logmsg("front Bluetooth: release incoming phone mode result=%s", why ? why : "accepted");
        memset(&front_mode, 0, sizeof front_mode);
    }
    if (front_handover.active) {
        logmsg("front Bluetooth: handover cancelled reason=%s",
               running ? "bluetooth-disabled" : "shutting-down");
        front_bt_rollback();
    }
    front_oem = (FrontStability){0};
#endif
    if (rootd_discovery_active())
        rootd_discovery_tick(bus, NULL, NULL, PAIRING_PATH, viewer_group, now_ms());
    unlink(PAIRING_PATH);
    clear_handoff();
    allplay_publish_address(ADAPTER_ADDRESS_PATH, NULL, viewer_group);
    bool prepared = bt_state == BT_ADVERTISING || bt_state == BT_PREPARED;
    bt_state = BT_OFF;
    next_iap2_refresh = 0;
    rootd_bluetooth_stop();
    bool ok = true;
    if (prepared) {
        // A recycled index must not receive the old controller's shutdown.
        if (adapter_live() == 1) {
            if (changed.discoverable && !adapter_bool("Discoverable", false)) ok = false;
            if (changed.pairable && !adapter_bool("Pairable", false)) ok = false;
            dbus_uint32_t timeout;
            if (changed.timeout &&
                read_property(adapter.owner, adapter.path, ADAPTER_IFACE, "DiscoverableTimeout",
                              DBUS_TYPE_UINT32, &timeout) && !timeout &&
                !set_adapter_variant("DiscoverableTimeout", DBUS_TYPE_UINT32, &changed.timeout)) ok = false;
            if (changed.uuids) {
                if (rootd_adapter_set_uuid(&adapter, CARPLAY_UUID, false) != ADAPTER_UUID_OK) ok = false;
                if (rootd_adapter_set_uuid(&adapter, WIRELESS_IAP_UUID, false) != ADAPTER_UUID_OK) ok = false;
                if (!ok) logmsg("hci%u Bluetooth cleanup incomplete", adapter.index);
            }
        }
        rootd_firewall_sync(NULL, viewer_uid, now_ms());
    }
    forget_adapter();
    logmsg("CarPlay Bluetooth advertising disabled");
    return ok;
}

static bool read_property(const char *dest, const char *path, const char *iface,
                          const char *name, int type, void *out) {
    DBusMessage *msg = dbus_message_new_method_call(
        dest, path, DBUS_INTERFACE_PROPERTIES, "Get");
    if (!msg) return false;
    if (!dbus_message_append_args(msg, DBUS_TYPE_STRING, &iface,
                                  DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(msg);
        return false;
    }
    DBusMessage *reply = bus_call(msg, 800);
    if (!reply) return false;
    DBusMessageIter it, var;
    bool result = false;
    if (dbus_message_iter_init(reply, &it) &&
        dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_VARIANT) {
        dbus_message_iter_recurse(&it, &var);
        if (dbus_message_iter_get_arg_type(&var) == type) {
            dbus_message_iter_get_basic(&var, out);
            result = true;
        }
    }
    dbus_message_unref(reply);
    return result;
}

static int read_boolean(const char *dest, const char *path, const char *iface, const char *name) {
    dbus_bool_t b;
    return read_property(dest, path, iface, name, DBUS_TYPE_BOOLEAN, &b) ? !!b : -1;
}

static int sap_enabled(void) {
    if (rootd_ap_owned()) return rootd_ap_enabled(ensure_bus() ? bus : NULL);
    int tcu = rootd_wifi_tcu();
    if (tcu != 1) return tcu; // idle onboard AP, or unknown platform
    return read_boolean(CONNMAN_DEST, CONNMAN_PATH, CONNMAN_IFACE, "SapEnabled");
}

static int bluetooth_active(void) {
    if (bt_state != BT_ADVERTISING || !rootd_bluetooth_running()) return 0;
    // A known peer can reconnect even after discovery/pairing has ended.
    return read_boolean(adapter.owner, adapter.path, ADAPTER_IFACE, "Powered");
}

static unsigned pending_switches(void) {
    return rootd_control_pending() |
        ((bt_state == BT_STARTING || bt_state == BT_PREPARED) ? 1u : 0u);
}

static void resume_radios(void);

// Keep toggles independent. ConnMan can also change the AP outside AllPlay.
// Do not turn a previously disabled hotspot on just because a phone is nearby.
static void sync_switches(void) {
    if (bt_state == BT_OFF) {
        // Keep paired phones available for management without powering a radio.
        if (adapter_live() != 1) select_adapter();
    } else if (bt_state == BT_ADVERTISING) {
        int live = adapter_live();
        if (live == 0) {
            bluetooth_disable();
            bt_state = BT_STARTING;
        } else {
            radios.hci = live == 1 ? adapter.index : HCI_UNKNOWN;
            radios.role = live == 1 ? adapter.role : ADAPTER_UNKNOWN;
        }
    }
    actual_bt = bluetooth_active();
    actual_hotspot = sap_enabled();
    Hotspot next;
    radios.wifi = rootd_wifi_probe(actual_hotspot, now_ms(), &next);
    if (rootd_ap_owned() && radios.wifi == WIFI_READY && !rootd_ap_matches(&next)) {
        next = (Hotspot){0};
        radios.wifi = WIFI_NO_LINK;
    }
    // SapEnabled can stay true through a rename, DHCP change or AP restart.
    // Retire the old handoff before publishing a different identity.
    if (hotspot.index && !hotspot_equal(&hotspot, &next)) withdraw_hotspot();
    observe_suspend();
    // The board can lose its virtual interface during a driver restart.
    // Reuse the bounded wake path, without adopting another application's AP.
    if (rootd_ap_owned() && (radio.wanted & WAKE_AP) && !radio.ap_off_requested &&
        now_ms() >= radio.freeze_until && (actual_hotspot == 0 || radios.wifi == WIFI_NO_LINK))
        radio.repair |= WAKE_AP;
    resume_radios();
    if (radio.repair & WAKE_AP) {
        if (hotspot.index) withdraw_hotspot();
        if (radios.wifi == WIFI_READY) radios.wifi = WIFI_STARTING;
    } else if (radios.wifi == WIFI_READY) {
        if (hotspot_publish(HOTSPOT_PATH, &next, viewer_group)) {
            if (!hotspot.index) logmsg("selected hotspot %s (index %u, /%u)",
                                       next.ifname, next.index, next.prefix);
            hotspot = next;
        } else {
            withdraw_hotspot();
            radios.wifi = WIFI_UNKNOWN;
        }
    }
    const bool ap_ready = actual_hotspot == 1 && hotspot.index && radios.wifi == WIFI_READY &&
                          !(radio.repair & WAKE_AP);
    sync_sharing(ap_ready && running && !(rootd_control_pending() & WAKE_AP) ? &hotspot : NULL);
    const bool usable = actual_bt == 1 && ap_ready;
    // Keep the firmware's policy if it does not use interface-specific chains.
    // Never add a broad fallback to the host's INPUT or OUTPUT chain.
    static bool policy_warned;
    bool policy = rootd_firewall_sync(usable ? &hotspot : NULL, viewer_uid, now_ms());
    if (!policy && !policy_warned)
        logmsg("cannot synchronize dedicated hotspot firewall rules, check existing policy");
    policy_warned = !policy;
    if (!usable) clear_handoff();
    else if (!handoff_ready && now_ms() >= next_iap2_refresh) refresh_iap2_config();
    unsigned pending = pending_switches();
    publish_switches(actual_bt, pending);
    rootd_reconnect_ready(running && !pending && !radio.repair && usable && handoff_ready &&
                          !rootd_discovery_active());
    // An incoming toggle may have paused attempts while we published.
    if (rootd_control_pending()) rootd_reconnect_ready(false);
    next_switch_check = now_ms() + 3000;
}

static bool connman_get_string(const char *property, char *out, size_t cap, int timeout_ms) {
    if (cap) out[0] = '\0';
    DBusMessage *msg = dbus_message_new_method_call(
        CONNMAN_DEST, CONNMAN_PATH, "org.freedesktop.DBus.Properties", "Get");
    if (!msg) return false;
    const char *iface = CONNMAN_IFACE;
    if (!dbus_message_append_args(msg, DBUS_TYPE_STRING, &iface,
                                  DBUS_TYPE_STRING, &property, DBUS_TYPE_INVALID)) {
        dbus_message_unref(msg);
        return false;
    }
    DBusMessage *reply = bus_call(msg, timeout_ms);
    if (!reply) return false;
    bool ok = false;
    DBusMessageIter it, var;
    if (dbus_message_iter_init(reply, &it) &&
        dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_VARIANT) {
        dbus_message_iter_recurse(&it, &var);
        if (dbus_message_iter_get_arg_type(&var) == DBUS_TYPE_STRING) {
            const char *s = NULL;
            dbus_message_iter_get_basic(&var, &s);
            if (s && *s && strlen(s) < cap) {
                strcpy(out, s);
                ok = true;
            }
        }
    }
    dbus_message_unref(reply);
    return ok;
}

static bool hotspot_credentials(HotspotInfo *info, int timeout_ms) {
    // A ConnMan change while this AP is running must not change the
    // credentials handed to a phone until the new network is actually up.
    if (rootd_ap_owned()) return rootd_ap_info(info);
    return connman_get_string("SapSsid", info->ssid, sizeof info->ssid, timeout_ms) &&
           connman_get_string("SapPwd", info->password, sizeof info->password, timeout_ms);
}

// Never put AP credentials in the public state or on the command socket.
// The accepted peer is the verified settings executable, even without BT.
static void reply_hotspot_info(void) {
    int fd = rootd_control_info_accept(info_listener);
    if (fd < 0) return;
    HotspotInfo info = {0};
    if (share_requested && hotspot.index && actual_hotspot == 1 &&
        !(rootd_control_pending() & WAKE_AP) && sap_enabled() == 1 &&
        hotspot_credentials(&info, 600) && running)
        send(fd, &info, sizeof info, MSG_NOSIGNAL | MSG_DONTWAIT);
    explicit_bzero(&info, sizeof info);
    close(fd);
}

static void refresh_iap2_config(void) {
    if (!hotspot.index || (radio.repair & WAKE_AP) || rootd_mfi_missing()) return;
    char dev[64], pk[65];
    HotspotInfo info = {0};
    bool ok = false;
    if (!rootd_bluetooth_running() || adapter_live() != 1 ||
        !allplay_publish_address(ADAPTER_ADDRESS_PATH, adapter.address, viewer_group)) goto done;
    uint8_t channel = 0;
    if (rootd_ap_owned() && !rootd_ap_channel(&hotspot, &channel)) {
        if (!next_iap2_refresh) logmsg("onboard AP channel unavailable, deferring iAP2");
        goto done;
    }
    if (!hotspot_credentials(&info, 5000)) goto done;
    if (!rootd_receiver_id(root_base(), dev, pk)) goto done;
    const RootdIap2Config config = {
        .bt_mac = adapter.address, .ip = hotspot.ip, .port = ALLPLAY_AIRPLAY_PORT,
        .ssid = info.ssid, .passphrase = info.password, .identity = rootd_mfi_identity(),
        .channel = channel,
        .device_id = dev, .public_key_hex = pk,
    };
    ok = rootd_iap2_configure(&config);
done:
    explicit_bzero(&info, sizeof info);
    if (!ok) {
        rootd_iap2_clear_config();
        if (!next_iap2_refresh) logmsg("iAP2 configuration unavailable, will retry");
    }
    handoff_ready = ok;
    next_iap2_refresh = ok ? 0 : now_ms() + 5000;
}

static void bt_tick(void) {
#ifndef ALLPLAY_HOSTED
    front_bt_watch_store();
#endif
    if (radio.repair & WAKE_BT) return;
    if (bt_state == BT_OFF) return;
    long long t = now_ms();
    if (t - last_bt_tick < (bt_state == BT_ADVERTISING ? 1000 : 5000)) return;
    last_bt_tick = t;
    // Registration recovery is independent of directed phone reconnection.
    if (bt_state != BT_ADVERTISING || !rootd_bluetooth_running()) {
        bluetooth_enable();
        next_switch_check = 0;
        return;
    }
    // Reprobe the AP before retrying a failed configuration.
    if (next_iap2_refresh && t >= next_iap2_refresh) next_switch_check = 0;
}

#ifndef ALLPLAY_HOSTED
// Only checked from the outer loop. bt_tick() can also run in the middle
// of a hotspot request or resume, where no service work should be started.
static bool front_receiver_idle(void) {
    int rx = rootd_iap2_receiver_state();
    return rx == RX_IDLE || rx == RX_STOPPED;
}

static bool front_stack_stopped(void) {
    const char *name = "com.tesla.BluetoothStack";
    DBusMessage *msg = dbus_message_new_method_call(DBUS_SERVICE_DBUS, DBUS_PATH_DBUS,
                                                    DBUS_INTERFACE_DBUS, "NameHasOwner");
    if (!msg) return false;
    if (!dbus_message_append_args(msg, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID)) {
        dbus_message_unref(msg);
        return false;
    }
    DBusMessage *reply = bus_call(msg, 1000);
    if (!reply) return false;
    dbus_bool_t owned;
    bool stopped = dbus_message_get_args(reply, NULL, DBUS_TYPE_BOOLEAN, &owned, DBUS_TYPE_INVALID)
                   && !owned;
    dbus_message_unref(reply);
    return stopped;
}

static bool front_power_wanted(void) {
    // A resume can itself be waiting for the missing controller (WAKE_BT).
    return running && (radio.wanted & WAKE_BT) && !front_guard.fallback &&
           required_adapter != ADAPTER_REAR && bt_state == BT_STARTING &&
           radios.hci == HCI_MISSING && !adapter.path[0] && !front_bt_marker_present() &&
           now_ms() >= radio.freeze_until && !rootd_control_pending() &&
           !rootd_discovery_active();
}

static void front_power_tick(long long t) {
    if (!front_power_wanted()) {
        front_power.confirming = false;
        return;
    }
    if (!rootd_front_power_due(&front_power, t)) return;
    FrontImage image;
    bool safe = front_bt_supported("bluez-qca") && rootd_adapter_stack_is("bluez-qca") &&
                rootd_front_uart_ready(&image) && front_receiver_idle() &&
                rootd_front_parked() && rootd_front_uart_power_off() &&
                front_stack_stopped() && front_receiver_idle() &&
                rootd_adapter_stack_is("bluez-qca") && front_power_wanted();
    if (!rootd_front_power_begin(&front_power, now_ms(), safe)) return;

    // Use the same positive-only operation as the vehicle on service-mode exit.
    // Normal selection will verify the controller and restore advertising.
    logmsg("front Bluetooth: direct QCA powered off, requesting btdon (attempt %u/2)",
           front_power.attempts);
    int status = front_bt_service("btdon", NULL);
    if (status) logmsg("front Bluetooth: btdon failed (status %d)", status);
    last_bt_tick = now_ms();
    next_bluetooth_log = next_switch_check = 0;
}

static void front_deferred(AdapterRole active, const char *stage, const char *reason, long long delay) {
    long long cooldown = front_guard.retry_after - now_ms();
    logmsg("front Bluetooth: recovery deferred stage=%s reason=%s selected=%s attempts=%u/2 "
           "retry_ms=%lld cooldown_ms=%lld", stage, reason, adapter_label(active), front_guard.attempts,
           delay, front_guard.attempts < 2 && cooldown > 0 ? cooldown : 0LL);
}

static const char *front_radio_blocker(bool probe_only) {
    if (!running) return "shutting-down";
    if (!(radio.wanted & WAKE_BT)) return "bluetooth-disabled";
    if (radio.repair & WAKE_BT) return "bluetooth-resuming";
    if (radio.repair & WAKE_AP) return "hotspot-resuming";
    if (now_ms() < radio.freeze_until) return "suspend-freeze";
    unsigned pending = rootd_control_pending();
    if (pending & WAKE_BT) return "bluetooth-request";
    if (pending & WAKE_AP) return "hotspot-request";
    if (rootd_discovery_active()) return "allplay-discovery";
    if (rootd_control_phone_pending()) return "phone-request";
    int rx = rootd_iap2_receiver_state();
    if (rx == RX_CONNECTING) return "receiver-connecting";
    if (rx == RX_ACTIVE) return "receiver-active";
    // Stale heartbeats and pending reconnects must block a restart, but
    // should not prevent read-only detection of a cold patch indefinitely.
    if (probe_only) return NULL;
    if (rx != RX_IDLE && rx != RX_STOPPED) return "receiver-heartbeat-stale";
    return rootd_reconnect_blocker();
}

static const char *front_repair_blocker(bool stopped) {
    const char *reason = front_radio_blocker(false);
    if (reason) return reason;
    if (!stopped && (bt_state != BT_ADVERTISING || !rootd_bluetooth_running()))
        return "advertising-lost";
    if (!front_bt_mounted()) return "selector-not-owned";
    if (!front_bt_marker_present()) return "front-marker-missing";
    if (!front_bt_supported("bluez-tcu")) return "tcu-helpers-missing";
    return NULL;
}

// Recheck after stopping our profiles too. The active adapter can be the
// temporary rear controller, so retain both identities across forget_adapter.
static const char *front_preflight(const AllplayAdapter *front, const AllplayAdapter *active,
                                   const FrontPatch *previous, bool stopped, const char **stage) {
    const char *reason = front_repair_blocker(stopped);
    if (reason) return reason;
    FrontStore store = rootd_front_store_inspect(FRONT_BT_STORE);
    if (store == FRONT_STORE_LGIT) return "pairing-store-lgit";
    if (front_store_watch.held) {
        if (store != FRONT_STORE_PARKED) return "pairing-store-changed";
    } else {
        if (store == FRONT_STORE_PARKED) return "pairing-store-parked";
        if (store != FRONT_STORE_ABSENT && store != FRONT_STORE_SYNERGY) return "pairing-store-unsafe";
    }
    reason = rootd_front_park_blocker();
    if (reason) return reason;
    FrontPatch live = {.failure = "system-bus-unavailable"};
    FrontFirmware fw = ensure_bus() ? rootd_front_probe(bus, front, &live) : FRONT_FW_UNKNOWN;
    if (fw != FRONT_FW_MISMATCH || !rootd_front_same_patch(&live, previous)) {
        // Never reuse the old mismatch after a contradictory or failed read.
        rootd_front_forget(&front_guard);
        next_bluetooth_log = 0;
        if (fw == FRONT_FW_UNKNOWN) return live.failure ? live.failure : "probe-unavailable";
        return fw == FRONT_FW_WARM ? "patch-already-warm" : "patch-sample-changed";
    }
    if (active->role == ADAPTER_REAR) {
        reason = rootd_adapter_repair_blocker(bus, active);
        if (reason) {
            *stage = stopped ? "rear-after-stop" : "rear";
            return reason;
        }
    }
    reason = rootd_adapter_repair_blocker(bus, front);
    if (reason) return reason;
    if (stopped && !rootd_adapter_stack_is("bluez-tcu")) return "stack-changed";
    return front_repair_blocker(stopped);
}

// With the original TCU selector, "on" brings up the tunnel only. Running
// this with the BlueZ selector would let btattach consume our H4 responses.
static const char *front_direct_load(const AllplayAdapter *front, const FrontPatch *cold) {
    const char *reason = front_radio_blocker(false);
    if (!reason) reason = rootd_front_tcu_blocker();
    if (reason) return reason;
    if (front_bt_mounted() || !rootd_adapter_stack_is("qca-tcu")) return "stack-changed";
    TcuFiles *files = NULL;
    reason = rootd_front_prepare(front, cold, &files);
    if (reason) return reason;
    int status = front_bt_service("on", NULL);
    if (status) {
        logmsg("front Bluetooth: direct tunnel power on status=%d", status);
        reason = "tunnel-power-on";
    } else {
        reason = front_radio_blocker(false);
        if (!reason) reason = rootd_front_load(front, files);
    }
    free(files);
    // Never let the OEM initializer inherit a partial patch or NVM.
    if (reason && !rootd_front_tcu_blocker() && rootd_adapter_stack_is("qca-tcu")) {
        status = front_bt_service("off", NULL);
        if (status) logmsg("front Bluetooth: direct power cleanup status=%d", status);
    }
    return reason;
}

// An explicit enable can precede the first valid inventory. A daemon restart
// alone is not authorization to undo an existing block of unknown origin.
static void front_phone_initial(void) {
    if (now_ms() >= front_enable_until || bt_state != BT_ADVERTISING || actual_bt != 1 ||
        !rootd_phones_previous()) return;
    front_enable_until = 0;
    if (!front_phone.id[0])
        rootd_front_phone_arm(&front_phone, &adapter, rootd_phones_previous(), true, now_ms());
    if (front_phone.id[0]) front_guard.next_probe = 0;
}

static void front_phone_tick(void) {
    static long long idle_retry_after;
    char id[DEVICE_ID_SIZE];
    FrontBlock event;
    bool blocked = rootd_reconnect_take_block(&adapter, &event);
    const char *trigger = "restore";
    if (blocked) {
        const char *reason = rootd_front_block_reason(&event, now_ms());
        if (!reason && !event.timeout && now_ms() < idle_retry_after) reason = "display-off-cooldown";
        if (reason) {
            front_phone = (FrontPhoneRetry){0};
            logmsg("front Bluetooth: keeping phone blocked reason=%s", reason);
            return;
        }
        strcpy(id, event.id);
        trigger = event.timeout ? "link-timeout" : "display-off";
        if (!event.timeout) idle_retry_after = now_ms() + 60000;
    } else if (!rootd_front_phone_take(&front_phone, &adapter, now_ms(), id)) return;
    front_phone = (FrontPhoneRetry){0};
    const char *why = front_repair_blocker(false);
    if (!why && !rootd_adapter_stack_is("bluez-tcu")) why = "stack-changed";
    if (!why) why = rootd_adapter_front_phone_mode(bus, &adapter, id, true, front_mode.owner);
    logmsg("front Bluetooth: incoming phone mode trigger=%s result=%s",
           trigger, why ? why : "accepted");
    if (!why) {
        front_mode.adapter = adapter;
        strcpy(front_mode.id, id);
        front_mode.verify_at = now_ms() + 1000;
    }
}

static void front_phone_verify(void) {
    if (!front_mode.verify_at || now_ms() < front_mode.verify_at) return;
    const PairedDevices *list = rootd_phones_previous();
    const char *result = "unverified";
    if (list && list->count == 1 && !strcmp(list->adapter, front_mode.adapter.address) &&
        !strcmp(list->items[0].id, front_mode.id))
        result = (list->items[0].flags & DEVICE_BLOCKED) ? "yes" : "no";
    logmsg("front Bluetooth: incoming phone mode blocked=%s", result);
    front_mode.verify_at = 0;
}

static void front_guard_tick(bool requested) {
    long long t = now_ms();
    if (bt_state == BT_STARTING) {
        if (front_handover.active) {
            front_bt_handover_tick();
            return;
        }
        if (front_guard.attempts && !front_guard.fallback && !front_bt_mounted() &&
            t + 10000 >= front_bt_retry_at && t - front_oem.last >= 1000)
            front_bt_oem_blocker();
        if (!requested && !rootd_discovery_active()) front_power_tick(t);
        return;
    }
    if (bt_state != BT_ADVERTISING || front_guard.fallback) return;
    bool rear = rootd_front_watch_rear(&front_guard, required_adapter, adapter.role);
    if (rear) {
        if (t < front_guard.next_probe || !front_bt_mounted()) return;
    } else if (!rootd_front_probe_due(&front_guard, &adapter, t)) return;

    // Do not probe during a search or active session. Report blocked work
    // at a bounded cadence, but retry on the first idle main-loop tick.
    static long long next_notice;
    const char *busy = requested ? "pairing-request" : front_radio_blocker(true);
    if (busy) {
        if (t >= next_notice && (front_guard.last == FRONT_FW_MISMATCH ||
            (!front_guard.observed.path[0] && !allplay_native_pairing(&adapter) && front_bt_mounted()))) {
            front_deferred(adapter.role, "probe", busy, 1000);
            next_notice = t + 10000;
        }
        return;
    }
    next_notice = 0;
    AllplayAdapter current = adapter;
    if (rear) {
        // A TCU reboot can leave the rear advertising indefinitely. Only
        // observe the managed front. A warm result never moves an active link.
        if (!rootd_adapter_stack_is("bluez-tcu")) {
            rootd_front_forget(&front_guard);
            front_guard.next_probe = t + 10000;
            return;
        }
        const char *reason = front_bt_lookup(&current);
        if (reason) {
            rootd_front_forget(&front_guard);
            front_guard.next_probe = now_ms() + 3000;
            front_deferred(adapter.role, "lookup", reason, 3000);
            return;
        }
    }
    FrontPatch patch = {0};
    FrontFirmware fw = FRONT_FW_UNKNOWN;
    if (ensure_bus()) fw = rootd_front_probe(bus, &current, &patch);
    else patch.failure = "system-bus-unavailable";
    if (!allplay_same_adapter(&front_guard.observed, &current) || fw != front_guard.last ||
        !rootd_front_same_patch(&front_guard.patch, &patch)) {
        next_bluetooth_log = 0;
        logmsg("front Bluetooth: hci%u firmware %s (LMP 0x%04X, RAM 0x%04X, expected 0x%04X)",
               current.index, rootd_patch_label(fw), patch.lmp, patch.patch, patch.expected.patch);
        if (front_guard.attempts && !allplay_native_pairing(&current) && fw != FRONT_FW_UNKNOWN)
            logmsg("front Bluetooth: recovery verification attempt=%u/2 result=%s",
                   front_guard.attempts, rootd_patch_label(fw));
    }
    t = now_ms();
    FrontAction action = rootd_front_sample(&front_guard, &current, t, fw, &patch);
    if (!rear && fw == FRONT_FW_WARM && !allplay_native_pairing(&adapter)) front_phone_tick();
    if (fw == FRONT_FW_WARM || allplay_native_pairing(&current)) return;
    if (action == FRONT_WAIT) {
        const char *why = fw == FRONT_FW_UNKNOWN ? patch.failure :
                          t < front_guard.retry_after && front_guard.attempts < 2 ?
                          "retry-cooldown" : "confirm-mismatch";
        front_deferred(adapter.role, "sample", why, front_guard.next_probe - t);
        return;
    }

    AllplayAdapter active = adapter;
    const char *stage = "preflight";
    const char *reason = front_preflight(&current, &active, &patch, false, &stage);
    if (reason) {
        int delay = front_guard.observed.path[0] ? 3000 : 1000;
        front_guard.next_probe = now_ms() + delay;
        front_deferred(active.role, stage, reason, delay);
        return;
    }
    FrontPhoneRetry retry = front_phone;
    if (!rear && action == FRONT_REPAIR && !retry.id[0])
        rootd_front_phone_arm(&retry, &adapter, rootd_phones_previous(), false, now_ms());
    rootd_reconnect_ready(false);
    if (!bluetooth_disable())
        logmsg("front Bluetooth: advertising cleanup incomplete, rechecking both controllers");
    bt_state = BT_STARTING;
    actual_bt = 0;
    publish_switches(0, pending_switches());
    stage = "after-stop";
    reason = front_preflight(&current, &active, &patch, true, &stage);
    if (!reason && !rootd_front_begin(&front_guard, action, now_ms())) reason = "retry-budget";
    if (reason) {
        front_deferred(active.role, stage, reason, 5000);
        last_bt_tick = now_ms();
        next_switch_check = 0;
        return;
    }
    front_phone = action == FRONT_REPAIR ? retry : (FrontPhoneRetry){0};
    // Removing a registered HCI triggers the native client's reset watchdog.
    // Use the same coordinated sleep as OEM recovery and load before attach.
    bool direct = action == FRONT_REPAIR && front_guard.attempts == 1;
    long long started = now_ms();
    if (direct)
        logmsg("front Bluetooth: direct start hci%u RAM=0x%04X target=0x%04X",
               current.index, patch.patch, patch.expected.patch);
    if (action == FRONT_FALLBACK)
        logmsg("front Bluetooth: patch still mismatched after two attempts, restoring Synergy");

    int sleep_status = front_bt_service("sleep", NULL);
    if (!sleep_status) {
        front_bt_unmount();
        if (front_bt_mounted())
            logmsg("front Bluetooth: could not return to OEM stack");
    } else {
        logmsg("front Bluetooth: OEM sleep incomplete (status %d), leaving stack selection alone",
               sleep_status);
    }
    if (direct) {
        reason = sleep_status ? "sleep-failed" : front_direct_load(&current, &patch);
        if (!reason) {
            logmsg("front Bluetooth: direct verified RAM=0x%04X nvm=ack elapsed_ms=%lld",
                   patch.expected.patch, now_ms() - started);
            front_bt_ready = false;
            if (running && front_bt_activate("bluez-tcu")) {
                // The existing handover wakes the client after btd attaches.
                last_bt_tick = next_switch_check = 0;
                return;
            }
            reason = running ? "bluez-attach" : "shutting-down";
        }
        logmsg("front Bluetooth: direct failed reason=%s elapsed_ms=%lld", reason, now_ms() - started);
    }
    // A rejected direct attempt and the OEM wake share one budget slot.
    if (front_store_watch.held && !front_bt_mounted() && !front_bt_restore_store())
        logmsg("front Bluetooth: OEM pairing store restore conflicted, preserving files");
    if (action == FRONT_REPAIR)
        logmsg("front Bluetooth: requesting OEM QCA initialization (attempt %u/2)",
               front_guard.attempts);
    int wake_status = front_bt_service("wake", NULL);
    if (wake_status) {
        int client_status = front_bt_service("start", "qtcar-bluetooth");
        logmsg("front Bluetooth: OEM wake failed (status %d), client start status %d",
               wake_status, client_status);
    }
    if (front_guard.fallback) {
        if (wake_status || front_bt_mounted() || !rootd_adapter_stack_is("qca-tcu"))
            logmsg("front Bluetooth: Synergy restoration unconfirmed, leaving front alone");
        logmsg("front Bluetooth: restricting CarPlay to the rear controller");
    }
    // Only a repair is handed back to BlueZ for a fresh RAM patch read.
    front_bt_ready = false;
    front_bt_retry_at = now_ms() + 10000;
    if (!front_guard.fallback && !front_bt_mounted()) front_bt_oem_blocker();
    last_bt_tick = now_ms();
    next_switch_check = 0;
}
#endif

static bool sap_toggle(bool enabled) {
    if (rootd_ap_owned()) {
        withdraw_hotspot();
        if (!rootd_ap_stop(ensure_bus() ? bus : NULL)) return false;
        if (!enabled) return true;
    }
    int tcu = rootd_wifi_tcu();
    if (tcu < 0) return false;
    if (!tcu) {
        if (!enabled) return true;
        HotspotInfo info = {0};
        bool ok = hotspot_credentials(&info, 1500) && running &&
                  !(rootd_control_pending() & WAKE_AP) && ensure_bus() &&
                  rootd_ap_start(bus, &info);
        explicit_bzero(&info, sizeof info);
        if (!ok) logmsg("onboard AP unavailable, leaving the Wi-Fi station unchanged");
        return ok;
    }
    DBusMessage *msg = dbus_message_new_method_call(
        CONNMAN_DEST, CONNMAN_PATH, CONNMAN_IFACE, "ToggleSap");
    if (!msg) return false;
    dbus_bool_t v = enabled ? TRUE : FALSE;
    if (!dbus_message_append_args(msg, DBUS_TYPE_BOOLEAN, &v, DBUS_TYPE_INVALID)) {
        dbus_message_unref(msg);
        return false;
    }
    DBusMessage *reply = bus_call(msg, 10000);
    if (!reply) return false;
    dbus_message_unref(reply);
    return true;
}

static bool wait_sap(int wanted, int ms) {
    for (int elapsed = 0; elapsed < ms; elapsed += 500) {
        if (!running || (rootd_control_pending() & 2u)) return false;
        usleep(500000);
        qtcar_tick();
        bt_tick();
        if (sap_enabled() == wanted) return true;
    }
    return sap_enabled() == wanted;
}

static bool hotspot_enable(void) {
    logmsg("enable Wi-Fi hotspot");
    int was = sap_enabled();
    if (was == 1) {
        logmsg("hotspot already enabled");
        clear_handoff();
        return true;
    }
    if (running && sap_toggle(true) && wait_sap(1, 15000)) {
        logmsg("Wi-Fi hotspot enabled");
        return true;
    }
    if (rootd_ap_owned() || rootd_wifi_tcu() != 1) {
        if (rootd_ap_owned() && !sap_toggle(false))
            logmsg("onboard AP cleanup incomplete");
        return false;
    }
    // BlueZ/Connman can leave SapEnabled stuck after an earlier failure.
    // The manual recovery sequence was ToggleSap(false) then ToggleSap(true).
    if (!running || (rootd_control_pending() & 2u)) return false;
    logmsg("retrying hotspot with ToggleSap(false) then true");
    sap_toggle(false);
    for (int i = 0; i < 4; ++i) {
        if (!running || (rootd_control_pending() & 2u)) return false;
        usleep(500000);
        qtcar_tick();
        bt_tick();
    }
    if (running && sap_toggle(true) && wait_sap(1, 15000)) {
        logmsg("Wi-Fi hotspot enabled after retry");
        return true;
    }
    logmsg("Wi-Fi hotspot did not become enabled");
    return false;
}

static bool hotspot_disable(void) {
    logmsg("disable Wi-Fi hotspot");
    withdraw_hotspot();
    if (!sap_toggle(false)) return false;
    if (!wait_sap(0, 5000)) return false;
    logmsg("Wi-Fi hotspot disabled");
    return true;
}

// A live dispatcher and Powered=true do not mean that the controller retained its
// advertising state across a firmware reload.
static int advertising_ready(void) {
    if (bt_state != BT_ADVERTISING || !rootd_bluetooth_running()) return 0;
    int powered = read_boolean(adapter.owner, adapter.path, ADAPTER_IFACE, "Powered");
    if (powered != 1) return powered;
    int pairable = read_boolean(adapter.owner, adapter.path, ADAPTER_IFACE, "Pairable");
    if (pairable != 1) return pairable;
    return read_boolean(adapter.owner, adapter.path, ADAPTER_IFACE, "Discoverable");
}

static void resume_bluetooth(long long t) {
    if (t < radio.bt_due || (rootd_control_pending() & WAKE_BT)) return;
    int ready = advertising_ready();
    if (ready < 0 || (ready && !(radio.repair & WAKE_BT))) return;
    radio.repair |= WAKE_BT;
    rootd_reconnect_ready(false);
    radio.bt_due = t + 5000;
    if (!running || (rootd_control_pending() & WAKE_BT)) return;
    if (bt_state != BT_ADVERTISING || !rootd_bluetooth_running()) {
        // Lost BlueZ owner or profiles. Previous controller preparation is stale.
        if (bt_state == BT_PREPARED && !rootd_bluetooth_running()) bt_state = BT_STARTING;
        if (!bluetooth_enable()) return;
    } else if (!ready || rootd_iap2_receiver_state() < RX_CONNECTING) {
        // Keep the live profiles, agent, device choices and sessions intact.
        // The controller may have lost EIR UUIDs even if both flags are set.
        if (!adapter_bool("Powered", true)) {
            retry_adapter();
            return;
        }
        rootd_adapter_services(bus, &adapter);
        if (!running || (rootd_control_pending() & WAKE_BT)) return;
        AdapterUuidResult result = publish_carplay_uuids();
        if (result == ADAPTER_UUID_BUSY) return;
        if (result != ADAPTER_UUID_OK || !enable_scan()) {
            retry_adapter();
            return;
        }
    }
    if (advertising_ready() != 1) return;
    actual_bt = 1;
    rootd_pairing_resume();
    radio.repair &= ~WAKE_BT;
    logmsg("resume: hci%u powered, pairable and discoverable", adapter.index);
}

static int tcu_beaconing(void) {
    FILE *f = popen("TCUCTL_TIMEOUT=2 /usr/bin/timeout 4 /usr/bin/tcuctl hostapd is-beaconing 2>/dev/null", "re");
    if (!f) return -1;
    char line[96] = {0};
    bool reply = fgets(line, sizeof line, f) != NULL;
    int status = pclose(f);
    line[strcspn(line, ", \r\n")] = 0;
    if (!reply || status != 0) return -1;
    return !strcmp(line, "no") ? 0 : !strcmp(line, "yes") ? 1 : -1;
}

static int hotspot_link(void) {
    if (radios.wifi == WIFI_UNKNOWN || radios.wifi == WIFI_STARTING) return -1;
    if (radios.wifi != WIFI_READY) return 0;
    if (rootd_wifi_tcu() != 1) return 1;
    // A failed modem query does not invalidate a confirmed live address.
    int beacon = tcu_beaconing();
    if (beacon < 0 && (radio.repair & WAKE_AP))
        logmsg("resume: beacon query unavailable, using live hotspot address");
    return beacon != 0;
}

static void restart_hotspot(bool link_repair) {
    if (sap_enabled() != 1 || !running || (rootd_control_pending() & WAKE_AP)) return;
    logmsg("resume: hotspot enabled without usable link, restarting once");
    radio.repair |= WAKE_AP;
    radio.ap_cycled = radio.ap_restart = true;
    radio.ap_link_repair = link_repair;
    rootd_reconnect_ready(false);
    sap_toggle(false);
    radio.ap_due = now_ms() + 2000;
}

static void resume_hotspot(long long t) {
    if (rootd_control_pending() & WAKE_AP) return;
    int link = actual_hotspot == 1 ? hotspot_link() : actual_hotspot;
    if (link < 0) {
        radio.ap_bad_since = 0;
        return; // unavailable is not off
    }
    if (link == 1) {
        radio.ap_bad_since = 0;
        radio.ap_restart = false;
        radio.ap_link_repair = false;
        radio.ap_attempts = 0;
        if (radio.repair & WAKE_AP) {
            radio.repair &= ~WAKE_AP;
            logmsg("resume: Wi-Fi hotspot and interface ready");
        }
        return;
    }
    radio.repair |= WAKE_AP;
    rootd_reconnect_ready(false);
    if (!radio.ap_bad_since) radio.ap_bad_since = t;
    if (t < radio.ap_due || !running || (rootd_control_pending() & WAKE_AP)) return;
    if (actual_hotspot == 0 || radio.ap_restart) {
        if (sap_enabled() != actual_hotspot || (rootd_control_pending() & WAKE_AP)) return;
        // A slow TCU can outlive the initial watch. Renew for each actual
        // wake retry, never for a standalone modem repair or a manual toggle.
        if (!radio.ap_link_repair && !rootd_ap_owned()) wifi_resume_window(true);
        logmsg("resume: request Wi-Fi hotspot on");
        bool ok = sap_toggle(true);
        radio.ap_restart = false;
        // Outside a system resume, never keep forcing a native switch on.
        if (radio.ap_link_repair) {
            radio.ap_link_repair = false;
            radio.repair &= ~WAKE_AP;
            logmsg("TCU hotspot: one-time restart request %s", ok ? "accepted" : "failed");
            return;
        }
        // Normal SapEnabled delay is up to 13 s. Back off if the modem
        // is still starting, without holding up the other switch.
        radio.ap_due = now_ms() + (16000LL << radio.ap_attempts);
        if (radio.ap_attempts < 2) ++radio.ap_attempts;
        radio.ap_bad_since = 0;
    } else if (!radio.ap_cycled && t - radio.ap_bad_since >= 15000 &&
               rootd_iap2_receiver_state() < RX_CONNECTING) {
        // One off/on cycle only for a persistently stale true. Complete it
        // on a later poll even if ConnMan's enabled flag stays stuck.
        restart_hotspot(false);
    }
}

static void resume_radios(void) {
    long long t = now_ms();
    if (t >= radio.watch_until) radio.watch = 0;
    unsigned check = radio.repair | radio.watch;
    if (check & WAKE_BT) resume_bluetooth(t);
    if (running && (check & WAKE_AP)) resume_hotspot(now_ms());
    if (!(check & WAKE_AP)) wifi_resume_window(false);
    if (actual_hotspot == 0) radio.ap_off_requested = false;
    // Outside a resume, follow native hotspot changes as before. Never
    // adopt a transient off from a suspend hook or a failed D-Bus read.
    if (!(check & WAKE_AP) && t >= radio.freeze_until && !radio.ap_off_requested) {
        if (actual_hotspot == 1) radio.wanted |= WAKE_AP;
        if (actual_hotspot == 0) radio.wanted &= ~WAKE_AP;
#ifndef ALLPLAY_HOSTED
        // A TCU-only reset has no system resume event. WIFI_NO_LINK has
        // already waited 15 s for the interface. Require a second, independent
        // negative report and re-check intent after the modem call.
        if (radios.wifi == WIFI_READY) radio.ap_cycled = false;
        if (actual_bt == 1 && actual_hotspot == 1 && radios.wifi == WIFI_NO_LINK &&
            !radio.ap_cycled && t >= radio.ap_due && !radio.repair && !rootd_ap_owned() &&
            rootd_wifi_tcu() == 1 && !front_radio_blocker(false)) {
            radio.ap_due = t + 15000;
            if (tcu_beaconing() == 0 && !front_radio_blocker(false)) restart_hotspot(true);
        }
#endif
    }
}

// ---------------------------------------------------------------------------
// QtCar AppBox launcher injection
//
// A new QtCar process starts with an empty AppManager: it does not scan
// /usr/tesla/UI/apps on its own.  The previous, manually-verified flow is:
//   * expose an app tree containing AllPlayView through a bind mount
//   * give the new plugin/helper inodes XPin exceptions
//   * ptrace-attach to QtCar and dlopen allplay_sched4.so
//   * call allplay_schedule(); its QTimer calls discoverApps and
//     CenterDisplay::addLauncherToBars in normal Qt event-loop context.
// This daemon repeats that flow whenever the PID in qtcar.pid changes.
// ---------------------------------------------------------------------------

static const char *root_base(void) {
    const char *b = getenv("ALLPLAY_ROOTD_BASE");
    return (b && *b) ? b : "/tmp/allplay-tesla";
}

static void base_path(char *out, size_t cap, const char *rel) {
    snprintf(out, cap, "%s/%s", root_base(), rel);
}

#ifndef ALLPLAY_HOSTED
static bool copy_file_atomic_mode(const char *src, const char *dst, mode_t mode) {
    int in = open(src, O_RDONLY | O_CLOEXEC);
    if (in < 0) return false;
    // O_TRUNC keeps the old inode, so an existing XPin exception stays valid.
    int out = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode);
    if (out < 0) {
        close(in);
        return false;
    }
    char buf[65536];
    bool ok = true;
    for (;;) {
        ssize_t n = read(in, buf, sizeof buf);
        if (n == 0) break;
        if (n < 0) {
            if (errno == EINTR) continue;
            ok = false;
            break;
        }
        ssize_t off = 0;
        while (off < n) {
            ssize_t w = write(out, buf + off, (size_t)(n - off));
            if (w < 0) {
                if (errno == EINTR) continue;
                ok = false;
                break;
            }
            off += w;
        }
        if (!ok) break;
    }
    if (fchmod(out, mode) < 0) ok = false;
    close(in);
    if (close(out) < 0) ok = false;
    return ok;
}

static bool same_file_contents(const char *a, const char *b) {
    int fa = open(a, O_RDONLY | O_CLOEXEC);
    if (fa < 0) return false;
    int fb = open(b, O_RDONLY | O_CLOEXEC);
    if (fb < 0) {
        close(fa);
        return false;
    }
    struct stat sa, sb;
    if (fstat(fa, &sa) != 0 || fstat(fb, &sb) != 0 || sa.st_size != sb.st_size) {
        close(fa);
        close(fb);
        return false;
    }
    char ba[65536], bb[65536];
    bool same = true;
    off_t left = sa.st_size;
    while (left > 0) {
        size_t want = left < (off_t)sizeof ba ? (size_t)left : sizeof ba;
        ssize_t na;
        do {
            na = read(fa, ba, want);
        } while (na < 0 && errno == EINTR);
        if (na <= 0) {
            same = false;
            break;
        }
        size_t got = 0;
        while (got < (size_t)na) {
            ssize_t nb = read(fb, bb + got, (size_t)na - got);
            if (nb < 0 && errno == EINTR) continue;
            if (nb <= 0) {
                same = false;
                break;
            }
            got += (size_t)nb;
        }
        if (!same || memcmp(ba, bb, (size_t)na) != 0) {
            same = false;
            break;
        }
        left -= na;
    }
    close(fa);
    close(fb);
    return same;
}

// libAllPlayView.so is mapped by the running QtCar, so it must never be
// truncated in place.  Write a sibling temp file and rename it over the old
// inode; QtCar keeps its existing mapping until the restart requested by
// restart_media.sh, while the next process sees the new library.
static bool refresh_appbox_file(const char *src, const char *dst) {
    if (same_file_contents(src, dst)) return true;
    struct stat st;
    if (stat(src, &st) != 0) return false;
    if (st.st_size > 100 * 1024 * 1024) return false;
    char tmp[PATH_MAX];
    if (snprintf(tmp, sizeof tmp, "%s.allplay-new.%ld", dst, (long)getpid()) >=
        (int)sizeof tmp)
        return false;
    if (!copy_file_atomic_mode(src, tmp, st.st_mode & 07777)) {
        unlink(tmp);
        return false;
    }
    if (rename(tmp, dst) != 0) {
        unlink(tmp);
        return false;
    }
    logmsg("refreshed %s", dst);
    return true;
}

static bool xpin_allow_launcher_files(void) {
    char list[1024];
    base_path(list, sizeof list, "allplay-appbox.xpin");
    FILE *f = fopen(list, "w");
    if (!f) {
        logmsg("cannot write xpin list %s: %s", list, strerror(errno));
        return false;
    }
    fprintf(f, "## XPin Exceptions List\n%s\n%s\n",
            ALLPLAY_VIEW_SO, ALLPLAY_SCHED_SO);
    if (fclose(f) != 0) return false;
    int lfd = open(list, O_RDONLY | O_CLOEXEC);
    if (lfd < 0) return false;
    int cfd = open(XPIN_CONTROL, O_RDONLY | O_CLOEXEC);
    if (cfd < 0) {
        logmsg("open %s: %s", XPIN_CONTROL, strerror(errno));
        close(lfd);
        return false;
    }
    unsigned int fd = (unsigned int)lfd;
    int rc = ioctl(cfd, XPIN_IOC_ADD_EXCEPTIONS, &fd);
    if (rc < 0)
        logmsg("XPin exception import: %s", strerror(errno));
    close(cfd);
    close(lfd);
    return rc == 0;
}

static bool appbox_ready;
static bool appbox_warned;
static bool xpin_ready;

static bool prepare_appbox(void) {
    char src[1024], overlay[1024];
    base_path(src, sizeof src, "apps/AllPlayView");
    base_path(overlay, sizeof overlay, "ui-apps");

    if (access(ALLPLAY_UI_APP "/app.conf", F_OK) != 0) {
        if (access(src, R_OK) != 0) {
            if (!appbox_warned)
                logmsg("AppBox source %s is missing; launcher injection disabled", src);
            appbox_warned = true;
            return false;
        }
        char cmd[8192];
        snprintf(cmd, sizeof cmd,
                 "rm -rf '%s' && cp -a '%s' '%s' && cp -a '%s' '%s/AllPlayView' "
                 "&& mount --bind '%s' '%s'",
                 overlay, ALLPLAY_UI, overlay, src, overlay, overlay, ALLPLAY_UI);
        int rc = system(cmd);
        if (rc == -1 || !WIFEXITED(rc) || WEXITSTATUS(rc) != 0) {
            if (!appbox_warned)
                logmsg("preparing %s failed (status 0x%x)", overlay, rc);
            appbox_warned = true;
            return false;
        }
        logmsg("mounted AllPlayView overlay at %s", ALLPLAY_UI);
    }
    // The overlay is persistent across upgrades.  app.conf existing only
    // proves it was mounted once; refresh the packaged files explicitly or
    // every later upgrade keeps the old libAllPlayView.so until a reboot.
    static const char *const view_files[] = {
        "libAllPlayView.so", "app.conf", "allplay.png",
    };
    for (size_t i = 0; i < sizeof view_files / sizeof view_files[0]; ++i) {
        char from[PATH_MAX], to[PATH_MAX];
        snprintf(from, sizeof from, "%s/%s", src, view_files[i]);
        snprintf(to, sizeof to, "%s/%s", ALLPLAY_UI_APP, view_files[i]);
        if (!refresh_appbox_file(from, to)) {
            logmsg("cannot refresh %s from %s: %s", to, from, strerror(errno));
            return false;
        }
    }

    // Find the helper .so in the documented deploy directory or nearby
    // alternatives (the rest of the AllPlay deployment already uses one of
    // this layout).
    const char *env_sched = getenv("ALLPLAY_SCHED_SO");
    char c1[1024], c2[1024], c3[1024], c4[1024];
    base_path(c1, sizeof c1, "inject/allplay_sched4.so");
    base_path(c2, sizeof c2, "appbox/allplay_sched4.so");
    base_path(c3, sizeof c3, "appbox-inject/allplay_sched4.so");
    base_path(c4, sizeof c4, "bin/allplay_sched4.so");
    const char *candidates[] = { env_sched, c1, c2, c3, c4 };
    const char *found = NULL;
    for (size_t i = 0; i < sizeof candidates / sizeof candidates[0]; ++i)
        if (candidates[i] && *candidates[i] && access(candidates[i], R_OK) == 0) {
            found = candidates[i];
            break;
        }
    if (found) {
        if (!copy_file_atomic_mode(found, ALLPLAY_SCHED_SO, 0755)) {
            logmsg("cannot install %s: %s", ALLPLAY_SCHED_SO, strerror(errno));
            return false;
        }
    } else if (access(ALLPLAY_SCHED_SO, F_OK) != 0) {
        logmsg("allplay_sched4.so not found (put it in %s/inject/)", root_base());
        return false;
    }

    xpin_ready = xpin_allow_launcher_files();
    if (!xpin_ready)
        logmsg("XPin exceptions not confirmed; will retry before injection");
    appbox_warned = false;
    logmsg("AppBox launcher payload ready (%s)", ALLPLAY_SCHED_SO);
    return true;
}

static bool run_ptrace_call(pid_t pid) {
    const char *env_call = getenv("ALLPLAY_PTRACE_CALL");
    char c1[1024], c2[1024];
    base_path(c1, sizeof c1, "inject/ptrace_call");
    base_path(c2, sizeof c2, "bin/ptrace_call");
    const char *tool = NULL;
    if (env_call && *env_call && access(env_call, X_OK) == 0) tool = env_call;
    else if (access(c1, X_OK) == 0) tool = c1;
    else if (access(c2, X_OK) == 0) tool = c2;
    if (!tool) {
        logmsg("ptrace_call not found (put it in %s/inject/)", root_base());
        return false;
    }

    char logpath[1024];
    base_path(logpath, sizeof logpath, "rootd-inject.log");
    pid_t child = fork();
    if (child < 0) {
        logmsg("fork ptrace_call: %s", strerror(errno));
        return false;
    }
    if (child == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        int fd = open(logpath, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0644);
        if (fd >= 0) {
            dup2(fd, STDOUT_FILENO);
            dup2(fd, STDERR_FILENO);
            if (fd > STDERR_FILENO) close(fd);
        }
        char pids[32];
        snprintf(pids, sizeof pids, "%ld", (long)pid);
        // These 200.11 offsets are compile-time definitions from
        // cmake/AppBoxOffsets.cmake, not literals in this source file.
#if !defined(ALLPLAY_LIBC_DLOPEN_OFFSET) || \
    !defined(ALLPLAY_LIBC_DLERROR_OFFSET) || !defined(ALLPLAY_SCHEDULE_OFFSET)
#error "missing ALLPLAY_* AppBox offsets (see cmake/AppBoxOffsets.cmake)"
#endif
        char dlopen_offset[24], schedule_offset[24], dlerror_offset[24];
        snprintf(dlopen_offset, sizeof dlopen_offset, "0x%llx",
                 (unsigned long long)ALLPLAY_LIBC_DLOPEN_OFFSET);
        snprintf(schedule_offset, sizeof schedule_offset, "0x%llx",
                 (unsigned long long)ALLPLAY_SCHEDULE_OFFSET);
        snprintf(dlerror_offset, sizeof dlerror_offset, "0x%llx",
                 (unsigned long long)ALLPLAY_LIBC_DLERROR_OFFSET);
        execl(tool, "ptrace_call", pids, dlopen_offset, ALLPLAY_SCHED_SO,
              schedule_offset, dlerror_offset, "allplay_sched4.so", (char *)NULL);
        _exit(127);
    }
    int st = 0;
    while (waitpid(child, &st, 0) < 0) {
        if (errno != EINTR) {
            logmsg("waitpid ptrace_call: %s", strerror(errno));
            return false;
        }
    }
    if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        logmsg("ptrace_call failed for QtCar pid %ld (status 0x%x)",
               (long)pid, st);
        return false;
    }
    return true;
}
#endif

static pid_t read_qtcar_pid(void) {
    FILE *f = fopen(QTCAR_PIDFILE, "r");
    if (!f) return 0;
    long value = 0;
    int n = fscanf(f, "%ld", &value);
    fclose(f);
    if (n != 1 || value <= 0) return 0;
    pid_t pid = (pid_t)value;
    if (pid != value) return 0;
    if (kill(pid, 0) < 0 && errno == ESRCH) return 0;
    return pid;
}

#ifndef ALLPLAY_HOSTED
// A rootd restart (for example restart_media.sh) does not restart QtCar.
// The launcher library is already mapped in that process, so treating the
// same pid as newly started and injecting again fails in ptrace_call and can
// crash QtCar.  Treat the mapped library as the persisted injected marker.
static bool qtcar_launcher_loaded(pid_t pid) {
    char path[64];
    snprintf(path, sizeof path, "/proc/%ld/maps", (long)pid);
    FILE *file = fopen(path, "re");
    if (!file) return false;
    char line[512];
    bool loaded = false;
    while (fgets(line, sizeof line, file))
        if (strstr(line, "allplay_sched4.so")) {
            loaded = true;
            break;
        }
    fclose(file);
    return loaded;
}

static bool relax_qtcar_apparmor(pid_t pid) {
    char path[96], label[256] = {0};
    snprintf(path, sizeof path, "/proc/%ld/attr/apparmor/current", (long)pid);
    FILE *label_file = fopen(path, "re");
    if (!label_file) {
        snprintf(path, sizeof path, "/proc/%ld/attr/current", (long)pid);
        label_file = fopen(path, "re");
    }
    if (!label_file) {
        logmsg("cannot read QtCar AppArmor label for pid=%ld", (long)pid);
        return false;
    }
    size_t n = fread(label, 1, sizeof label - 1, label_file);
    fclose(label_file);
    if (!n) return false;
    if (strstr(label, "(complain)") || !strncmp(label, "unconfined", 10))
        return true;
    if (!strstr(label, "(enforce)")) return false;

    char profile[1024];
    base_path(profile, sizeof profile, "QtCar.complain.profile");
    FILE *out = fopen(profile, "w");
    if (!out) {
        logmsg("cannot write AppArmor profile %s: %s", profile, strerror(errno));
        return false;
    }
    fputs("profile /usr/tesla/UI/bin/QtCar flags=(complain) {\n}\n", out);
    if (fclose(out) != 0) {
        logmsg("cannot close AppArmor profile %s: %s", profile, strerror(errno));
        return false;
    }
    pid_t child = fork();
    if (child < 0) {
        logmsg("fork apparmor_parser: %s", strerror(errno));
        return false;
    }
    if (child == 0) {
        signal(SIGHUP, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGINT, SIG_DFL);
        execl("/sbin/apparmor_parser", "apparmor_parser",
              "-r", "-T", "-K", profile, (char *)NULL);
        _exit(127);
    }
    int status = 0;
    while (waitpid(child, &status, 0) < 0) {
        if (errno != EINTR) {
            logmsg("waitpid apparmor_parser: %s", strerror(errno));
            return false;
        }
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        logmsg("apparmor_parser failed for QtCar pid=%ld (status 0x%x)",
               (long)pid, status);
        return false;
    }
    logmsg("QtCar AppArmor enforce -> complain (pid=%ld)", (long)pid);
    return true;
}
#endif

// No request from the view can change privileges. Check for a leftover
// legacy profile at the end of a verified handshake or when a peer exits.
static void update_input_peers(const char *receiver, uid_t uid, pid_t rx, bool confirmed) {
    pid_t qtcar = read_qtcar_pid();
    bool valid = rootd_input_peers_update(ALLPLAY_UI_APP, "/usr/tesla/UI/bin/QtCar",
                                          receiver, uid, qtcar, rx);
#ifndef ALLPLAY_HOSTED
    rootd_restore_tick(valid ? qtcar : 0, valid ? rx : 0, now_ms(), confirmed);
    // The new restore state machine must first record this (qtcar, receiver)
    // pair; only then switch to the old complain profile while waiting for
    // the D-Bus input handshake. Otherwise its "new pair" recovery would
    // load the factory policy immediately and undo the relaxation.
    if (valid && qtcar > 0 && rx > 0 && !rootd_restore_linked())
        relax_qtcar_apparmor(qtcar);
#else
    (void)valid;
    (void)confirmed;
#endif
}

#ifndef ALLPLAY_HOSTED
static long long last_qtcar_tick;
static pid_t tracked_qtcar_pid;
static long long tracked_qtcar_since;
static bool qtcar_injected;
static int inject_fail_count;

static void qtcar_tick(void) {
    long long t = now_ms();
    if (t - last_qtcar_tick < 1000) return;
    last_qtcar_tick = t;

    if (!appbox_ready) {
        appbox_ready = prepare_appbox();
        if (!appbox_ready) return;
    }

    pid_t pid = read_qtcar_pid();
    if (pid <= 0) {
        if (tracked_qtcar_pid) logmsg("QtCar stopped (was pid %ld)", (long)tracked_qtcar_pid);
        tracked_qtcar_pid = 0;
        qtcar_injected = false;
        return;
    }
    if (pid != tracked_qtcar_pid) {
        tracked_qtcar_pid = pid;
        tracked_qtcar_since = t;
        qtcar_injected = qtcar_launcher_loaded(pid);
        inject_fail_count = 0;
        if (qtcar_injected)
            logmsg("QtCar pid=%ld already has the AllPlay launcher; skipping reinjection",
                   (long)pid);
        else
            logmsg("QtCar pid=%ld detected; will inject launcher after startup", (long)pid);
        return;
    }
    if (qtcar_injected) return;
    // QtCar needs several seconds to construct CenterDisplay/theAppManager.
    // Qt's singleShot in the helper also retries, but do not attach during
    // the first few seconds of dynamic-linker startup.
    if (t - tracked_qtcar_since < 8000) return;
    if (!xpin_ready) xpin_ready = xpin_allow_launcher_files();
    if (run_ptrace_call(pid)) {
        qtcar_injected = true;
        inject_fail_count = 0;
        logmsg("launcher injected into QtCar pid=%ld", (long)pid);
    } else {
        ++inject_fail_count;
        if (inject_fail_count <= 3 || inject_fail_count % 30 == 0)
            logmsg("launcher inject retry %d for pid=%ld", inject_fail_count, (long)pid);
    }
}
#endif

static void set_va_block(bool enabled) {
    if (!rootd_domain_set(enabled))
        logmsg("va-block %s failed: %s", enabled ? "on" : "off", strerror(errno));
    else
        logmsg("va-block %s", enabled ? "on" : "off");
    if (!rootd_rebootguard_set(enabled))
        logmsg("va-block reboot guard %s failed", enabled ? "on" : "off");
    publish_switches(actual_bt, pending_switches());
}

// The reader keeps consuming receiver heartbeats while ConnMan is busy.
// Only this thread changes radio state or publishes a confirmed switch value.
static void apply_switches(void) {
    int share = rootd_control_take_sim_share();
    if (share >= 0) {
        share_requested = share != 0;
        if (!share_requested) {
            sync_sharing(NULL);
            publish_switches(actual_bt, pending_switches());
        }
        // Reprobe the live AP before enabling, even if the last poll was recent.
        next_switch_check = 0;
    }
    int block = rootd_control_take_va_block();
    if (block >= 0) set_va_block(block != 0);
    int bt = rootd_control_take(true);
    if (bt >= 0) {
#ifndef ALLPLAY_HOSTED
        front_enable_until = 0;
        if (!bt) front_phone = (FrontPhoneRetry){0};
        else if (!rootd_phones_previous()) front_enable_until = now_ms() + 60000;
        else {
            rootd_front_phone_arm(&front_phone, &adapter, rootd_phones_previous(), true, now_ms());
            if (front_phone.id[0]) front_guard.next_probe = 0;
        }
#endif
        if (bt && front_guard.fallback) {
            front_guard = (FrontGuard){0};
#ifndef ALLPLAY_HOSTED
            front_bt_handover_failures = 0;
            front_bt_retry_at = 0;
#endif
        }
        failed_adapter[0] = 0;
        radio_request(WAKE_BT, bt != 0);
        publish_switches(actual_bt, pending_switches() | 1u);
        if (bt) bluetooth_enable();
        else bluetooth_disable();
        if (!running) return;
        sync_switches();
    }
    int hotspot = rootd_control_take(false);
    if (hotspot >= 0) {
        radio_request(WAKE_AP, hotspot != 0);
        publish_switches(actual_bt, pending_switches() | 2u);
        if (hotspot) hotspot_enable();
        else hotspot_disable();
        if (running) sync_switches();
    }
}

static int send_request(int argc, char **argv) {
    // allplay-rootd --request bluetooth on
    if (argc != 4 || (strcmp(argv[2], "bluetooth") && strcmp(argv[2], "hotspot") &&
                      strcmp(argv[2], "va-block") && strcmp(argv[2], "sim-share")) ||
        (strcmp(argv[3], "on") && strcmp(argv[3], "off"))) {
        fputs("usage: allplay-rootd --request <bluetooth|hotspot|va-block|sim-share> <on|off>\n", stderr);
        return 2;
    }
    if ((!strcmp(argv[2], "va-block") || !strcmp(argv[2], "sim-share")) && getuid() != 0) {
        fprintf(stderr, "allplay-rootd: %s requires root\n", argv[2]);
        return 1;
    }
    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        perror("socket");
        return 1;
    }
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    if (strlen(CONTROL_PATH) >= sizeof a.sun_path) {
        close(fd);
        return 1;
    }
    strcpy(a.sun_path, CONTROL_PATH);
    char line[128];
    int n = snprintf(line, sizeof line, "%s %s\n", argv[2], argv[3]);
    if (n <= 0 || (size_t)n >= sizeof line) { close(fd); return 2; }
    ssize_t sent = sendto(fd, line, (size_t)n, 0, (struct sockaddr *)&a, sizeof a);
    int rc = (sent == n) ? 0 : 1;
    if (rc) perror("sendto");
    close(fd);
    return rc;
}

static int serve(bool service, bool *started) {
    int lock = open(LOCK_PATH, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (lock < 0) {
        logmsg("open lock %s: %s", LOCK_PATH, strerror(errno));
        return 1;
    }
    if (flock(lock, LOCK_EX | LOCK_NB) < 0) {
        logmsg("another allplay-rootd is already running");
        close(lock);
        return 1;
    }
    if (service) {
        if (!rootd_service_start()) {
            logmsg("cannot start service children");
            close(lock);
            return 1;
        }
        *started = true;
    }
    carplay_limit_log(CARPLAY_LOG_LIMIT);
    sync_sharing(NULL); // Recover only our rules after an unclean exit.

    // Clean up a mount left by a crash even if startup later fails.
    if (!rootd_domain_set(false))
        logmsg("va-block startup cleanup: %s", strerror(errno));

    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        logmsg("control socket: %s", strerror(errno));
        return 1;
    }
    const struct passwd *viewer = getpwnam("tesla");
    viewer_uid = viewer ? viewer->pw_uid : (uid_t)-1;
    int passcred = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &passcred, sizeof passcred)) {
        logmsg("control credentials: %s", strerror(errno));
        close(fd);
        return 1;
    }
    char identity_dir[1024];
    base_path(identity_dir, sizeof identity_dir, "identity");
    rootd_mfi_select(identity_dir);
    unlink(CONTROL_PATH);
    struct sockaddr_un a;
    memset(&a, 0, sizeof a);
    a.sun_family = AF_UNIX;
    if (strlen(CONTROL_PATH) >= sizeof a.sun_path) {
        logmsg("control path too long");
        close(fd);
        return 1;
    }
    strcpy(a.sun_path, CONTROL_PATH);
    if (bind(fd, (struct sockaddr *)&a, sizeof a) < 0) {
        logmsg("bind %s: %s", CONTROL_PATH, strerror(errno));
        close(fd);
        return 1;
    }
    viewer_group = viewer ? viewer->pw_gid : getegid();
    char receiver_path[1024], view_path[1024];
    base_path(receiver_path, sizeof receiver_path, "bin/carplay-allplay");
    base_path(view_path, sizeof view_path, "bin/carplay-view");
#ifndef ALLPLAY_HOSTED
    rootd_restore_start();
#endif
    int wake = rootd_control_start(fd, viewer_uid, receiver_path, view_path, update_input_peers);
    if (wake < 0) {
        logmsg("control reader startup failed");
        unlink(CONTROL_PATH);
        close(fd);
        return 1;
    }
    if (!rootd_mfi_start(viewer_group)) {
        logmsg("cannot start private MFi channel");
        rootd_control_stop();
        unlink(CONTROL_PATH);
        close(fd);
        return 1;
    }
    chmod(CONTROL_PATH, 0666);  // local clients: root and the tesla carplay-view
    logmsg("ready: %s", CONTROL_PATH);
    if (service) rootd_service_ready();
    rootd_state_open();
#ifndef ALLPLAY_HOSTED
    front_bt_recover_store();
#endif
    unlink(PAIRING_PATH);
    withdraw_hotspot();
    forget_adapter();
    rootd_state_previous(&actual_bt, &actual_hotspot);
    // Apply the default once, after startup can no longer fail early.
    // An explicit off request lasts for the rest of this session.
    set_va_block(true);
    if (rootd_wifi_tcu() == 0 && !rootd_ap_recover())
        logmsg("onboard AP ownership or cleanup uncertain, deferring setup");
    observe_suspend();
    // Our profiles disappeared with the old daemon. ConnMan outlives it,
    // so read its live AP state instead of restoring a stale request.
    if (actual_bt == 1) {
        radio_request(WAKE_BT, true);
        publish_switches(actual_bt, 1);
        bluetooth_enable();
    }
    sync_switches();
    rootd_phones_sync(ensure_bus() ? bus : NULL, DEVICES_PATH, viewer_group, NULL,
                      adapter.path[0] ? &adapter : NULL);
    while (running) {
        bool refresh = false;
        struct pollfd p[] = {{wake, POLLIN, 0}, {info_listener, POLLIN, 0}};
        int pr = poll(p, 2, rootd_discovery_active() ? 500 : 1000);
        carplay_limit_log(CARPLAY_LOG_LIMIT);
        observe_suspend();
        if (pr > 0 && (p[0].revents & POLLIN)) {
            eventfd_t events;
            if (eventfd_read(wake, &events) == 0 && running) {
                apply_switches();
                refresh = true;
            }
        }
        if (!running) break;
        if (pr > 0 && (p[1].revents & POLLIN) && info_listener == p[1].fd)
            reply_hotspot_info();
        qtcar_tick();
        bt_tick();
        PairCommand pair;
        bool requested = rootd_control_pair(&pair);
#ifndef ALLPLAY_HOSTED
        if (requested || rootd_discovery_active() || rootd_control_phone_pending())
            rootd_reconnect_cancel_block();
        if (requested || rootd_discovery_active() || front_guard.fallback || (radio.repair & WAKE_BT) ||
            rootd_control_phone_pending() || rootd_iap2_receiver_state() >= RX_CONNECTING) {
            front_enable_until = 0;
            front_phone = (FrontPhoneRetry){0};
        } else if (front_phone.id[0] && (now_ms() >= front_phone.expires ||
                   (adapter.path[0] && strcmp(adapter.address, front_phone.adapter))))
            front_phone = (FrontPhoneRetry){0};
        front_guard_tick(requested);
#endif
        if (requested || rootd_discovery_active()) {
            bool available = bt_state == BT_ADVERTISING && actual_bt == 1 &&
                             !(pending_switches() & 1u) && !(radio.repair & WAKE_BT) &&
                             rootd_iap2_receiver_state() < RX_CONNECTING && rootd_bluetooth_running();
            bool active = rootd_discovery_active();
#ifndef ALLPLAY_HOSTED
            if (!active && requested && pair.action == PAIR_DISCOVER &&
                !allplay_native_pairing(&adapter) && front_guard.last == FRONT_FW_MISMATCH &&
                allplay_same_adapter(&adapter, &front_guard.observed) && front_bt_mounted()) {
                logmsg("front Bluetooth: search deferred reason=patch-mismatch hci%u", adapter.index);
                available = false;
            }
#endif
            if (available && requested && pair.action == PAIR_DISCOVER)
                rootd_reconnect_ready(false);
            rootd_discovery_tick(ensure_bus() ? bus : NULL, available ? &adapter : NULL,
                                 requested ? &pair : NULL, PAIRING_PATH, viewer_group, now_ms());
            if (active != rootd_discovery_active() || requested) next_switch_check = 0;
        }
        if (now_ms() >= next_switch_check) {
            sync_switches();
            refresh = true;
        }
        if (refresh && running) {
            DeviceCommand cmd;
            bool action = rootd_control_device(&cmd);
            rootd_phones_sync(ensure_bus() ? bus : NULL, DEVICES_PATH, viewer_group,
                              action ? &cmd : NULL, adapter.path[0] ? &adapter : NULL);
#ifndef ALLPLAY_HOSTED
            front_phone_initial();
            front_phone_verify();
#endif
        }
        // No USB or diagnostic work in the pairing or controller startup paths.
        // The monitor reads a locked /run snapshot independently of the daemon.
        if (running && now_ms() >= next_bluetooth_log && !rootd_discovery_active() &&
            !rootd_control_pending() && !radio.repair && now_ms() >= radio.freeze_until) {
            bool advertising = bt_state == BT_ADVERTISING && actual_bt == 1;
            if (!rootd_bluetooth_log(&bluetooth_log_fd, BLUETOOTH_SNAPSHOT_PATH, bus,
                                      &adapter, advertising, &front_guard))
                logmsg("cannot publish Bluetooth diagnostics");
            next_bluetooth_log = now_ms() + 30000;
        }
    }

    rootd_reconnect_ready(false);
    wifi_resume_window(false);
    radio_publish(&bluetooth_log_fd, BLUETOOTH_SNAPSHOT_PATH, NULL, 0, getegid());
    share_requested = false;
    sync_sharing(NULL);
    rootd_mfi_stop();
    rootd_control_stop();
#ifndef ALLPLAY_HOSTED
    bool restored = rootd_restore_close();
#else
    bool restored = true;
#endif
    if (!rootd_domain_set(false)) {
        logmsg("va-block shutdown cleanup: %s", strerror(errno));
        restored = false;
    }
    rootd_input_peers_close();
    rootd_state_close();
    withdraw_hotspot();
    if (rootd_ap_owned() && !rootd_ap_stop(bus)) {
        logmsg("onboard AP cleanup incomplete");
        restored = false;
    }
    if (share_state != SIM_SHARE_OFF) restored = false;
    bluetooth_disable();
#ifndef ALLPLAY_HOSTED
    if (front_store_watch.held && !front_bt_restore_store()) restored = false;
#endif
    unlink(CONTROL_PATH);
    close(fd);
    if (bus) {
        dbus_connection_close(bus);
        dbus_connection_unref(bus);
        bus = NULL;
    }
    close(lock);
    return restored ? 0 : 1;
}

int main(int argc, char **argv) {
    setvbuf(stderr, NULL, _IOLBF, 0);
    if (argc > 1 && !strcmp(argv[1], "--request"))
        return send_request(argc, argv);
    if (argc > 1 && !strcmp(argv[1], "--help")) {
        fputs("allplay-rootd: privileged AllPlay settings backend\n"
              "  [ALLPLAY_BT_ADAPTER=auto|front|rear] allplay-rootd [--service | --check-bluetooth]\n"
              "  allplay-rootd --check-front-firmware\n"
              "  allplay-rootd --request bluetooth on|off\n"
              "  allplay-rootd --request hotspot on|off\n"
              "  allplay-rootd --request sim-share on|off  (root only)\n"
              "  allplay-rootd --request va-block on|off  (va.tesla.cn, root only)\n", stderr);
        return 0;
    }
    bool check = argc == 2 && !strcmp(argv[1], "--check-bluetooth");
    if (argc == 2 && !strcmp(argv[1], "--check-front-firmware"))
        return check_bluetooth(true);
    bool service = argc == 2 && !strcmp(argv[1], "--service");
    if (argc != 1 && !check && !service) {
        fputs("usage: allplay-rootd [--service | --check-bluetooth | --check-front-firmware | --request ...]\n", stderr);
        return 2;
    }
    const char *seat = getenv("ALLPLAY_BT_ADAPTER");
    if (seat && *seat && strcmp(seat, "auto")) {
        if (!strcmp(seat, "front")) required_adapter = ADAPTER_FRONT;
        else if (!strcmp(seat, "rear")) required_adapter = ADAPTER_REAR;
        else {
            logmsg("ALLPLAY_BT_ADAPTER must be auto, front or rear");
            return 2;
        }
        logmsg("requiring %s BlueZ adapter matching the native stack", seat);
    }
    if (check) return check_bluetooth(false);
    if (!dbus_threads_init_default()) return 1;
    signal(SIGPIPE, SIG_IGN);
    signal(SIGHUP, SIG_IGN);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_signal;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    bool started = false;
    int result = serve(service, &started);
    if (started) rootd_service_stop();
    return result;
}
