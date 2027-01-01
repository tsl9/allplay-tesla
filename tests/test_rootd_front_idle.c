#define _GNU_SOURCE
#include "rootd_front_idle.h"
#include <assert.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

// Replay the three independent clocks from 200.11. Only the outer svlogd
// timestamp has the same timezone across all writers.
#define GUI "qtcar/current"
#define CLIENT "qtcar-bluetooth/current"
#define STACK "btd/current"
#define CLOCK(ms) "2026-12-26_02:00:26." ms "-0800 "
#define AT(ms) CLOCK(ms) "02:00:26.210\t"
#define DISPLAY CLOCK("20952") "18:00:26.209\t[BluetoothManager] INFO Going to Idle for DisplayOff \n"
#define RPC "[BluetoothImpl] INFO virtual void BluetoothImpl::"
#define GO AT("20990") RPC "goIdle(ServiceCallContext*) \n"
#define IDLE AT("21032") "[BluetoothManager] INFO smGoIdle \n"
#define SM AT("21038") "[AutoConnectSM] INFO Transition from=ACConnected to=ACDisconnectingDevice because='user disconnected from device' ms=19267 \n"
#define DISCONNECT AT("21039") "[BluetoothManager] INFO disconnectDevice \n"
#define HID AT("24314") RPC "disconnectAllHidDevices(ServiceCallContext*) \n"
#define AUTO GO IDLE SM DISCONNECT HID
#define TARGET(addr) CLOCK("21118") "[BtBluezStack]: INFO disconnectDevice \"" addr "\" \n"
#define NATIVE TARGET("02:00:00:00:00:01")
#define MANUAL AT("21035") RPC "disconnect(ServiceCallContext*) \n"
#define BY_ADDR AT("21035") RPC "disconnectByAddr(const QString&, ServiceCallContext*) \n"
#define OTHER AT("21035") "[Other] INFO ignored \n"

static FrontBlock event = {.id="02_00_00_00_00_01", .wall_ms=1798279227342LL};
static int dir;

static void put(const char *file, const char *text) {
    FILE *f = fopen(file, "w");
    assert(f && fputs(text, f) >= 0 && !fclose(f));
}

static void expect(const char *result) {
    const char *why = rootd_front_block_logs(&event, dir, getuid());
    if (result ? (!why || strcmp(why, result)) : why != NULL) {
        fprintf(stderr, "expected %s, got %s\n", result ? result : "allow", why ? why : "allow");
        abort();
    }
}

int main(void) {
    char temp[] = "/tmp/allplay-idle-XXXXXX";
    assert(mkdtemp(temp) && !chdir(temp));
    dir = open(".", O_DIRECTORY | O_RDONLY);
    assert(dir >= 0 && !mkdir("qtcar", 0700) && !mkdir("qtcar-bluetooth", 0700) && !mkdir("btd", 0700));
    put(GUI, DISPLAY);
    put(CLIENT, AUTO);
    put(STACK, NATIVE);
    expect(NULL);
    put(STACK, TARGET("020000000001"));
    expect(NULL);
    put(STACK, TARGET("02:00:00:00:00:02"));
    expect("ambiguous-disconnect");
    put(STACK, NATIVE NATIVE);
    expect("ambiguous-disconnect");
    put(STACK, NATIVE);
    put(CLIENT, MANUAL SM DISCONNECT);
    expect("manual-or-device-request");
    put(CLIENT, GO IDLE BY_ADDR DISCONNECT HID);
    expect("manual-or-device-request");
    put(CLIENT, AUTO AT("25000") "[BluetoothManager] INFO smDisconnectDeviceByAddr \n");
    expect("manual-or-device-request");
    put(CLIENT, AUTO AT("25000") RPC "forgetDeviceByAddr(const QString&, ServiceCallContext*) \n");
    expect("manual-or-device-request");
    put(CLIENT, GO IDLE SM DISCONNECT);
    expect("display-off-not-confirmed");
    put(CLIENT, SM DISCONNECT);
    expect("display-off-not-confirmed");
    put(CLIENT, AUTO);
    put(GUI, OTHER);
    expect("display-off-not-confirmed");
    put(GUI, CLOCK("93100") "18:00:26.931\t[BluetoothManager] INFO Going to Idle for DisplayOff \n");
    expect("disconnect-timing-mismatch");
    put(GUI, DISPLAY);
    event.wall_ms += 9000;
    expect("display-off-not-confirmed");
    event.wall_ms -= 9000;
    assert(!chmod(GUI, 0666));
    expect("native-log-unavailable");
    assert(!unlink(GUI) && !symlink("../btd/current", GUI));
    expect("native-log-unavailable");
    put(CLIENT, OTHER);
    put(STACK, OTHER);
    event.timeout = true;
    expect(NULL);
    put(CLIENT, MANUAL);
    expect("manual-or-device-request");
    put(CLIENT, OTHER);
    put(STACK, NATIVE);
    expect("native-log-unavailable");
    assert(!unlink(GUI) && !unlink(CLIENT) && !unlink(STACK));
    assert(!close(dir) && !rmdir("qtcar") && !rmdir("qtcar-bluetooth") && !rmdir("btd"));
    assert(!chdir("/") && !rmdir(temp));
    puts("PASS verified DisplayOff, manual intent, partial logs, timing, identity and timeout");
}
