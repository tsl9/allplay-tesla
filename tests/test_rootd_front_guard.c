#include "rootd_front_guard.h"
#include <assert.h>
#include <fcntl.h>
#include <stdarg.h>
#include <string.h>
#include <unistd.h>

// Run the real timeout/pipe readers against the service-mode exit seen on
// the car. Neither helper may run on the test host.
static const char *mode = "\"false\"\n", *power = "BT power=off\n";
static const char *btd = "down\n", *attach = "down\n", *client = "down\n";
static const char *gear = "\"P\"\n", *speed = "\"0.00\"\n";
static int power_status;

int __wrap_open(const char *path, int flags, ...) {
    assert((flags & O_ACCMODE) == O_RDONLY);
    const char *state;
    if (!strcmp(path, "/run/service/qtcar-bluetooth/supervise/stat")) state = client;
    else if (!strcmp(path, "/run/service/btd/supervise/stat")) state = btd;
    else {
        assert(!strcmp(path, "/run/service/btattach/supervise/stat"));
        state = attach;
    }
    if (!state) return -1;
    int fds[2];
    assert(pipe(fds) == 0);
    assert(write(fds[1], state, strlen(state)) == (ssize_t)strlen(state));
    close(fds[1]);
    return fds[0];
}

int __wrap_execl(const char *path, const char *arg0, ...) {
    assert(!strcmp(path, "/usr/bin/timeout") && !strcmp(arg0, "timeout"));
    va_list args;
    va_start(args, arg0);
    assert(!strcmp(va_arg(args, const char *), "2"));
    const char *program = va_arg(args, const char *);
    const char *arg = va_arg(args, const char *);
    bool lv = !strcmp(program, "/usr/local/bin/lv");
    if (lv) {
        assert(!strcmp(arg, "GUI_serviceMode") || !strcmp(arg, "VAPI_vehicleSpeed") ||
               !strcmp(arg, "VAPI_shiftState"));
        assert(!strcmp(va_arg(args, const char *), "1"));
    } else {
        assert(!strcmp(program, "/usr/bin/bt-power") && !strcmp(arg, "state"));
    }
    assert(va_arg(args, const char *) == NULL);
    va_end(args);
    const char *result = !lv ? power : !strcmp(arg, "VAPI_vehicleSpeed") ? speed :
                         !strcmp(arg, "VAPI_shiftState") ? gear : mode;
    assert(write(STDOUT_FILENO, result, strlen(result)) == (ssize_t)strlen(result));
    _exit(lv ? 0 : power_status);
}

static void check_park_reasons(void) {
    assert(rootd_front_parked() && !rootd_front_park_blocker());
    gear = "\"D\"\n";
    assert(!strcmp(rootd_front_park_blocker(), "park-not-confirmed"));
    gear = "";
    assert(!strcmp(rootd_front_park_blocker(), "gear-read-failed"));
    gear = "\"P\"\n";
    speed = "";
    assert(!strcmp(rootd_front_park_blocker(), "speed-read-failed"));
    speed = "\"0.001\"\n";
    assert(!strcmp(rootd_front_park_blocker(), "zero-speed-not-confirmed"));
}

static void check_power_loss(void) {
    assert(!rootd_front_tcu_blocker());
    client = "down, want up\n";
    assert(!strcmp(rootd_front_tcu_blocker(), "qtcar-not-down"));
    client = "down\n";
    mode = "\"true\"\n";
    assert(!rootd_front_uart_power_off());
    mode = "\"<invalid>\"\n";
    assert(!rootd_front_uart_power_off());
    mode = "\"false\"\n";
    assert(rootd_front_uart_power_off());
    btd = "run\n";
    assert(!strcmp(rootd_front_tcu_blocker(), "btd-not-down"));
    assert(!rootd_front_uart_power_off());
    btd = "down\n";
    attach = "down, want up\n";
    assert(!rootd_front_uart_power_off());
    attach = NULL;
    assert(!strcmp(rootd_front_tcu_blocker(), "btattach-not-down"));
    assert(!rootd_front_uart_power_off());
    attach = "down\n";
    power = "BT power=on\n";
    assert(!rootd_front_uart_power_off());
    power = "BT power=off\nunexpected\n";
    assert(!rootd_front_uart_power_off());
    power = "BT power=off\n";
    power_status = 1;
    assert(!rootd_front_uart_power_off());
    power_status = 0;

    FrontPowerGuard g = {0};
    assert(!rootd_front_power_begin(&g, 0, rootd_front_uart_power_off()));
    assert(!rootd_front_power_begin(&g, 4999, true));
    assert(!rootd_front_power_begin(&g, 5000, false)); // native recovery or cancellation
    assert(!rootd_front_power_begin(&g, 10000, true));
    assert(!rootd_front_power_begin(&g, 30000, true)); // stale evidence
    assert(rootd_front_power_begin(&g, 35000, true));
    assert(g.attempts == 1 && !rootd_front_power_due(&g, 154999));
    assert(!rootd_front_power_begin(&g, 155000, true));
    assert(rootd_front_power_begin(&g, 160000, true));
    assert(g.attempts == 2 && !rootd_front_power_due(&g, 900000));
    assert(!rootd_front_power_begin(&g, 900000, true));

    g = (FrontPowerGuard){0};
    assert(!rootd_front_power_begin(&g, 0, true));
    assert(!rootd_front_power_begin(&g, 1000, false)); // cancellation between probes
    assert(!rootd_front_power_begin(&g, 5000, true));
    assert(rootd_front_power_begin(&g, 10000, true));
    assert(g.attempts == 1);
}

static void check_phone_retry(void) {
    AllplayAdapter a = {.index=0, .role=ADAPTER_FRONT, .address="01:02:03:04:05:06"};
    PairedDevices list = {.adapter="01:02:03:04:05:06", .count=1,
                          .items={{.id="02_00_00_00_00_01", .flags=DEVICE_IAP}}};
    FrontPhoneRetry retry = {0};
    char id[DEVICE_ID_SIZE];
    rootd_front_phone_arm(&retry, &a, &list, false, 1000);
    ++a.index;
    assert(rootd_front_phone_take(&retry, &a, 30000, id) && !strcmp(id, list.items[0].id));
    assert(!rootd_front_phone_take(&retry, &a, 30001, id)); // never loop on failure
    list.items[0].flags |= DEVICE_BLOCKED;
    rootd_front_phone_arm(&retry, &a, &list, false, 1000);
    assert(!rootd_front_phone_take(&retry, &a, 30000, id)); // already blocked before repair
    rootd_front_phone_arm(&retry, &a, &list, true, 1000);
    assert(rootd_front_phone_take(&retry, &a, 30000, id));
    rootd_front_phone_arm(&retry, &a, &list, true, 1000);
    assert(!rootd_front_phone_take(&retry, &a, 61000, id));
    rootd_front_phone_arm(&retry, &a, &list, true, 1000);
    a.address[16] = '7';
    assert(!rootd_front_phone_take(&retry, &a, 2000, id));
    a.address[16] = '6';
    assert(!rootd_front_phone_take(&retry, &a, 3000, id));
    a.direct_qca = true;
    rootd_front_phone_arm(&retry, &a, &list, true, 1000);
    assert(!retry.id[0]);
    a.direct_qca = false;
    list.count = 2;
    rootd_front_phone_arm(&retry, &a, &list, true, 1000);
    assert(!retry.id[0]);
    list.count = 1;
    list.items[0].flags |= DEVICE_REMOVING;
    rootd_front_phone_arm(&retry, &a, &list, true, 1000);
    assert(!retry.id[0]);
}

static void check_slow_handover(void) {
    FrontStability oem = {0};
    for (int t = 0; t < 10000; t += 1000)
        assert(!rootd_front_oem_ready(&oem, t, ":1.4"));
    assert(!rootd_front_oem_ready(&oem, 10000, "")); // service went away
    for (int t = 11000; t < 20000; t += 1000)
        assert(!rootd_front_oem_ready(&oem, t, ":1.4"));
    for (int t = 20000; t < 30000; t += 1000)
        assert(!rootd_front_oem_ready(&oem, t, ":1.5")); // new service, restart timer
    assert(rootd_front_oem_ready(&oem, 30000, ":1.5"));
    assert(!rootd_front_oem_ready(&oem, 40000, ":1.5")); // gap in observations

    FrontHandover h = {.active = true};
    assert(rootd_front_handover_step(&h, 4999, true, ":1.6") == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 5000, true, NULL) == HANDOVER_START_CLIENT);
    h.client_started = true;
    for (int t = 6000; t < 10000; t += 1000)
        assert(rootd_front_handover_step(&h, t, true, ":1.6") == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 10000, true, ":1.6") == HANDOVER_READY);

    // The front marker arrives after the old 55-second wrapper would exit.
    h = (FrontHandover){.active = true, .started = 100000};
    for (int t = 105000; t < 160000; t += 1000)
        assert(rootd_front_handover_step(&h, t, false, NULL) == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 160000, true, NULL) == HANDOVER_START_CLIENT);
    h.client_started = true;
    assert(rootd_front_handover_step(&h, 161000, true, ":1.7") == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 163000, false, ":1.7") == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 164000, true, ":1.7") == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 166000, true, NULL) == HANDOVER_WAIT);
    for (int t = 167000; t < 171000; t += 1000)
        assert(rootd_front_handover_step(&h, t, true, ":1.8") == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 171000, true, ":1.8") == HANDOVER_READY);

    h = (FrontHandover){.active = true, .started = 200000};
    assert(rootd_front_handover_step(&h, 304999, false, NULL) == HANDOVER_WAIT);
    assert(rootd_front_handover_step(&h, 305000, false, NULL) == HANDOVER_TIMEOUT);
    h.client_started = true;
    assert(rootd_front_handover_step(&h, 305001, true, ":1.9") == HANDOVER_TIMEOUT);
    h = (FrontHandover){0}; // cancellation withdraws pending work
    assert(rootd_front_handover_step(&h, 350000, true, ":1.9") == HANDOVER_WAIT);
}

static void check_tcu_reboot(void) {
    AllplayAdapter front = {.role = ADAPTER_FRONT, .index = 1, .path = "/org/bluez/hci1",
                            .owner = ":1.10", .address = "01:02:03:04:05:06"};
    FrontPatch warm = {.expected = {0x12, 0x200, 0x4d41}, .product = 0x12, .rom = 0x200,
                       .soc = 0x400b0200, .lmp = 0x4d40, .patch = 0x4d41};
    FrontPatch cold = warm;
    cold.lmp = cold.patch = 0x0fb9;
    FrontGuard g = {0};
    assert(rootd_front_sample(&g, &front, 0, FRONT_FW_WARM, &warm) == FRONT_WAIT);
    assert(!rootd_front_probe_due(&g, &front, 1000));
    rootd_front_forget(&g); // TCU disappears, rear starts advertising.
    assert(rootd_front_watch_rear(&g, ADAPTER_UNKNOWN, ADAPTER_REAR));
    strcpy(front.owner, ":1.11");
    assert(rootd_front_sample(&g, &front, 1000, FRONT_FW_MISMATCH, &cold) == FRONT_WAIT);
    assert(g.next_probe == 3000);
    // Repeated deferrals (e.g. a rear link) must not exhaust the budget.
    for (int t = 3000; t < 663000; t += 3000) {
        assert(rootd_front_sample(&g, &front, t, FRONT_FW_MISMATCH, &cold) == FRONT_REPAIR);
        assert(g.next_probe == t + 3000 && !g.attempts && !g.fallback);
    }
    // A failed final read cancels the old evidence. Two fresh reads are required.
    rootd_front_forget(&g);
    assert(rootd_front_sample(&g, &front, 663000, FRONT_FW_MISMATCH, &cold) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &front, 665000, FRONT_FW_MISMATCH, &cold) == FRONT_REPAIR);
    rootd_front_forget(&g); // Stop advertising before starting OEM initialization.
    assert(rootd_front_begin(&g, FRONT_REPAIR, 665000));
    assert(rootd_front_target(&g, ADAPTER_UNKNOWN) == ADAPTER_FRONT);
    strcpy(front.owner, ":1.12");
    for (int t = 690000; t <= 750000; t += 10000)
        assert(rootd_front_sample(&g, &front, t, FRONT_FW_WARM, &warm) == FRONT_WAIT);
    assert(!g.attempts && !g.fallback && g.last == FRONT_FW_WARM);
}

int main(void) {
    check_slow_handover();
    check_tcu_reboot();
    check_park_reasons();
    check_phone_retry();
    check_power_loss();
    assert(rootd_front_stationary("\"P\"", "\"0.000\""));
    assert(rootd_front_stationary("\"P\"", "\"0\""));
    assert(!rootd_front_stationary("\"D\"", "\"0.000\""));
    assert(!rootd_front_stationary(NULL, "\"0\""));
    const char *invalid[] = {"", "0", "\"0.", "\"0.\"", "\"0.01\"", "\"0\"x", "\"nan\"", NULL};
    for (unsigned i = 0; i < sizeof invalid / sizeof *invalid; ++i)
        assert(!rootd_front_stationary("\"P\"", invalid[i]));

    AllplayAdapter a = {.role = ADAPTER_REAR, .index = 3, .path = "/org/bluez/hci3",
                        .owner = ":1.23", .address = "01:02:03:04:05:06"};
    FrontGuard g = {0};
    FrontPatch patch = {.expected = {0x15, 0x400, 0x6456}, .product = 0x15, .rom = 0x400,
                        .soc = 0x420b0400, .lmp = 0x6287, .patch = 0x6457};
    assert(rootd_front_target(&g, ADAPTER_UNKNOWN) == ADAPTER_UNKNOWN);
    assert(rootd_front_target(&g, ADAPTER_REAR) == ADAPTER_REAR);
    assert(rootd_front_watch_rear(&g, ADAPTER_UNKNOWN, ADAPTER_REAR));
    assert(!rootd_front_watch_rear(&g, ADAPTER_REAR, ADAPTER_REAR));
    assert(!rootd_front_watch_rear(&g, ADAPTER_FRONT, ADAPTER_REAR));
    assert(!rootd_front_watch_rear(&g, ADAPTER_UNKNOWN, ADAPTER_FRONT));
    assert(!rootd_front_probe_due(&g, &a, 0));
    a.role = ADAPTER_FRONT;
    a.native_bcm = true;
    assert(!rootd_front_probe_due(&g, &a, 0));
    a.native_bcm = false;
    // A UART mismatch is diagnostic even when a previous TCU used both retries.
    a.direct_qca = true;
    FrontGuard uart = {0};
    assert(rootd_front_sample(&uart, &a, 0, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&uart, &a, 5000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(uart.last == FRONT_FW_MISMATCH && !uart.attempts);
    assert(uart.next_probe == 10000); // direct UART retains its own cadence
    assert(!rootd_front_begin(&uart, FRONT_REPAIR, 5000));
    uart.attempts = 2;
    assert(rootd_front_sample(&uart, &a, 10000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(!rootd_front_begin(&uart, FRONT_FALLBACK, 10000));
    assert(!uart.fallback);
    a.direct_qca = false;
    assert(rootd_front_probe_due(&g, &a, 0));
    assert(rootd_front_sample(&g, &a, 0, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(!rootd_front_probe_due(&g, &a, 1999));
    assert(rootd_front_probe_due(&g, &a, 2000));
    // The TCU is back but not yet idle. Recheck without consuming a repair.
    assert(rootd_front_sample(&g, &a, 2000, FRONT_FW_MISMATCH, &patch) == FRONT_REPAIR);
    assert(!rootd_front_probe_due(&g, &a, 4999) && !g.attempts);
    assert(rootd_front_sample(&g, &a, 5000, FRONT_FW_UNKNOWN, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &a, 10000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    strcpy(a.owner, ":1.24");
    assert(rootd_front_sample(&g, &a, 15000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &a, 20000, FRONT_FW_MISMATCH, &patch) == FRONT_REPAIR);

    // A decision deferred for parking/connection checks costs no attempts.
    assert(!g.attempts);
    assert(!rootd_front_begin(&g, FRONT_FALLBACK, 20000));
    assert(rootd_front_begin(&g, FRONT_REPAIR, 20000));
    rootd_front_forget(&g);
    assert(g.attempts == 1 && rootd_front_target(&g, ADAPTER_UNKNOWN) == ADAPTER_FRONT);
    assert(rootd_front_sample(&g, &a, 25000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &a, 30000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(!rootd_front_begin(&g, FRONT_REPAIR, 139999));
    assert(!rootd_front_begin(&g, FRONT_FALLBACK, 140000));
    assert(rootd_front_sample(&g, &a, 140000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &a, 145000, FRONT_FW_MISMATCH, &patch) == FRONT_REPAIR);
    assert(rootd_front_begin(&g, FRONT_REPAIR, 145000));
    assert(g.attempts == 2 && !g.fallback);
    assert(rootd_front_target(&g, ADAPTER_UNKNOWN) == ADAPTER_FRONT);

    // The second initialization may have succeeded. No fallback on a timeout.
    FrontGuard success = g;
    strcpy(a.owner, ":1.25");
    a.index = 4;
    strcpy(a.path, "/org/bluez/hci4");
    assert(rootd_front_sample(&g, &a, 150000, FRONT_FW_UNKNOWN, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &a, 155000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&g, &a, 160000, FRONT_FW_MISMATCH, &patch) == FRONT_FALLBACK);
    assert(!rootd_front_begin(&g, FRONT_REPAIR, 300000));
    assert(rootd_front_begin(&g, FRONT_FALLBACK, 300000));
    rootd_front_forget(&g);
    assert(g.fallback && rootd_front_target(&g, ADAPTER_UNKNOWN) == ADAPTER_REAR);
    assert(!rootd_front_watch_rear(&g, ADAPTER_UNKNOWN, ADAPTER_REAR));
    assert(!rootd_front_probe_due(&g, &a, 500000));
    assert(!rootd_front_begin(&g, FRONT_REPAIR, 500000));
    assert(!rootd_front_begin(&g, FRONT_FALLBACK, 500000));

    patch.patch = patch.expected.patch;
    for (int t = 150000; t <= 210000; t += 10000)
        assert(rootd_front_sample(&success, &a, t, FRONT_FW_WARM, &patch) == FRONT_WAIT);
    assert(success.last == FRONT_FW_WARM && !success.attempts && !success.fallback);
    assert(rootd_front_target(&success, ADAPTER_UNKNOWN) == ADAPTER_UNKNOWN);
    // A change in the target, live patch, or chip breaks the evidence sequence.
    patch.patch--;
    assert(rootd_front_sample(&success, &a, 220000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    patch.expected.patch++;
    assert(rootd_front_sample(&success, &a, 225000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    patch.soc++;
    assert(rootd_front_sample(&success, &a, 230000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    patch.patch--;
    assert(rootd_front_sample(&success, &a, 235000, FRONT_FW_MISMATCH, &patch) == FRONT_WAIT);
    assert(rootd_front_sample(&success, &a, 240000, FRONT_FW_MISMATCH, &patch) == FRONT_REPAIR);
    return 0;
}
