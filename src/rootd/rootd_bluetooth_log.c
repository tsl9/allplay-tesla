#define _GNU_SOURCE
#include "rootd_bluetooth_log.h"
#include "radio_snapshot.h"

#include <stdio.h>
#include <string.h>
#include <unistd.h>

const char *rootd_patch_label(FrontFirmware status) {
    return status == FRONT_FW_WARM ? "warm" : status == FRONT_FW_MISMATCH ? "mismatch" : "unknown";
}

static void versions(FILE *out, DBusConnection *bus, AdapterRole role) {
    // Keep transitions in rootd.log as well. The USB snapshot only shows
    // the latest state, which may already be the fallback controller.
    static char previous[2][192];
    const bool rear = role == ADAPTER_REAR;
    AdapterVersions v = rootd_adapter_versions(bus, role);
    char line[sizeof previous[0]];
    snprintf(line, sizeof line, "%s service=%s hardware=%s software=%s",
             rear ? "rear" : "front", v.available ? "available" : "unavailable",
             *v.hardware ? v.hardware : "unknown", *v.software ? v.software : "unknown");
    if (strcmp(previous[rear], line)) {
        fprintf(stderr, "allplay-rootd: Bluetooth %s\n", line);
        strcpy(previous[rear], line);
    }
    fputs(line, out);
}

static void hex_field(FILE *out, const char *key, uint32_t value, int width) {
    if (value) fprintf(out, " %s=0x%0*X", key, width, value);
    else fprintf(out, " %s=unknown", key);
}

bool rootd_bluetooth_log(int *held, const char *path, DBusConnection *bus,
                         const AllplayAdapter *a, bool advertising, const FrontGuard *guard) {
    char text[RADIO_SNAPSHOT_MAX];
    FILE *out = fmemopen(text, sizeof text, "w");
    if (!out) return false;
    const char *seat = !a->path[0] ? "none" : a->role == ADAPTER_FRONT ? "front" :
                       a->role == ADAPTER_REAR ? "rear" : "unknown";
    fprintf(out, "allplay selected=%s controller=", seat);
    if (a->path[0]) fprintf(out, "hci%u", a->index);
    else fputs("none", out);
    fprintf(out, " advertising=%s attempts=%u fallback=%s\n",
            advertising ? "yes" : "no", guard->attempts, guard->fallback ? "yes" : "no");

    // A new HCI can reuse the previous controller's index. Only show a
    // validated result from the guard for this exact front registration.
    bool bcm = a->role == ADAPTER_FRONT && a->native_bcm;
    bool uart = a->role == ADAPTER_FRONT && a->direct_qca;
    bool synergy = a->role != ADAPTER_FRONT && rootd_front_uart_synergy();
    bool observed = !bcm && a->role == ADAPTER_FRONT && a->path[0] &&
                    allplay_same_adapter(a, &guard->observed);
    FrontFirmware status = observed ? guard->last : FRONT_FW_UNKNOWN;
    FrontPatch p = status == FRONT_FW_UNKNOWN ? (FrontPatch){0} : guard->patch;
    if (!bcm && !p.expected.patch) {
        if (uart || synergy) rootd_front_uart_ready(&p.expected);
        else rootd_front_tcu_ready(&p.expected);
    }
    versions(out, bus, ADAPTER_FRONT);
    if (synergy) fputs(" stack=qca transport=uart", out);
    if (uart) fputs(" stack=bluez-qca pairing=native", out);
    if (bcm) fputs(" stack=bluez-bcm pairing=native patch=not_applicable", out);
    else fprintf(out, " patch=%s", rootd_patch_label(status));
    hex_field(out, "product", p.product, 8);
    hex_field(out, "soc", p.soc, 8);
    hex_field(out, "rom", p.rom, 4);
    hex_field(out, "lmp", p.lmp, 4);
    hex_field(out, "running", p.patch, 4);
    hex_field(out, "expected", p.expected.patch, 4);
    fputc('\n', out);
    versions(out, bus, ADAPTER_REAR);
    fputc('\n', out);
    if (fclose(out)) return false;
    return radio_publish(held, path, text, strlen(text), getegid());
}
