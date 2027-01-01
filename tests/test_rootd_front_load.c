// Exercise the private H4 transaction without exposing an API that accepts
// arbitrary firmware buffers in the daemon. No controller or real firmware.
#include "../src/rootd/rootd_front_load.c"
#include <assert.h>
#include <pthread.h>

enum Fault { OK, VENDOR, ADDRESS, ROM, REJECT, DROP, STALE, WRONG_OPCODE, BAD_NVM,
             LATE_ADDRESS, TRUNCATED, UNIFIED, BAD_BAUD, TCU_BAUD, STALE_BAUD };
typedef struct {
    int fd;
    enum Fault fault;
    size_t patch, nvm;
    bool reset, fast;
} Chip;

static void respond(int fd, uint16_t op, const uint8_t *payload, size_t n, bool vendor) {
    uint8_t b[32] = {4, 14, n + 3, 1, op & 255, op >> 8};
    if (vendor) {
        uint8_t event[32] = {4, 255, n};
        memcpy(event + 3, payload, n);
        assert(write(fd, event, 2) == 2);
        usleep(1000); // A split header followed by the rest and a completion.
        assert(write(fd, event + 2, n + 1) == (ssize_t)n + 1);
        b[2] = 4;
        n = 1;
    } else memcpy(b + 6, payload, n);
    assert(write(fd, b, n + 6) == (ssize_t)n + 6);
}

static void *controller(void *ctx) {
    Chip *c = ctx;
    uint8_t cmd[256], addr[] = {0, 6, 5, 4, 3, 2, 1};
    while (move_bytes(c->fd, cmd, 4, false, millis() + 3000)) {
        int n = cmd[3] + 4;
        assert(n <= (int)sizeof cmd && cmd[0] == 1);
        assert(move_bytes(c->fd, cmd + 4, cmd[3], false, millis() + 1000));
        const uint16_t op = bt_get_le16(cmd + 1);
        if (op == 0x1009) {
            if (c->fault == TRUNCATED) {
                assert(write(c->fd, (uint8_t[]){4, 14, 10, 1}, 4) == 4);
                break;
            }
            if (c->fault == ADDRESS || (c->fault == LATE_ADDRESS && c->reset)) ++addr[1];
            respond(c->fd, op, addr, sizeof addr, false);
        } else if (op == 0x1001) {
            uint8_t local[] = {0, 9, 0, 0, 9, 29, 0, 0xb9, 0x0f};
            respond(c->fd, op, local, sizeof local, false);
        } else if (op == SET_BAUD) {
            assert(n == 5 && cmd[4] == 0x0e && !c->fast && !c->patch);
            c->fast = c->fault != BAD_BAUD;
            if (c->fault == VENDOR)
                respond(c->fd, op, (uint8_t[]){0x92, 1}, 2, true);
            else
                respond(c->fd, op, (uint8_t[]){!c->fast ? 0x0c :
                    c->fault == TCU_BAUD || c->fault == STALE_BAUD, 1},
                    c->fault == UNIFIED ? 2 : 1, false);
        } else if (op == 0x0c03) {
            assert(c->patch == PATCH_SIZE && c->nvm == NVM_SIZE);
            c->reset = true;
            respond(c->fd, op, (uint8_t[]){0}, 1, false);
        } else if (op == QCA && cmd[4] == 0x19) {
            uint8_t v[] = {0, 0x19, 12, 0x12, 0, 0, 0, 0xb9, 0x0f, 0, 2, 0, 2, 0x0b, 0x40};
            if (c->fault == ROM || (c->fault == STALE_BAUD && c->fast)) v[10]++;
            if (c->reset && c->fault != STALE) bt_put_le16(0x4d41, v + 7);
            respond(c->fd, c->fault == WRONG_OPCODE ? 0x1009 : op, v, sizeof v, c->fault == VENDOR);
        } else {
            assert(c->fast && op == QCA && cmd[4] == 0x1e && cmd[5] == n - 6 && cmd[5] <= SEGMENT);
            if (c->patch < PATCH_SIZE) {
                c->patch += cmd[5];
                if (c->patch < PATCH_SIZE) continue;
                assert(c->patch == PATCH_SIZE);
                if (c->fault == DROP) break;
            } else {
                if (!c->nvm) assert(!memcmp(cmd + 6 + 16, addr + 1, 6));
                c->nvm += cmd[5];
                assert(c->nvm <= NVM_SIZE);
            }
            if (c->fault == UNIFIED) {
                respond(c->fd, op, (uint8_t[]){0, 0x1e, 1, 0}, 4, false);
                continue;
            }
            uint8_t ack[] = {0, c->fault == VENDOR ? 4 : 0x1e,
                             c->fault == REJECT || (c->fault == BAD_NVM && c->nvm)};
            respond(c->fd, op, ack, sizeof ack, c->fault == VENDOR);
        }
    }
    close(c->fd);
    return NULL;
}

static void check(enum Fault fault, const char *expected) {
    int pair[2];
    // Exercise a real raw PTY, including partial reads and back-to-back events.
    pair[1] = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
    assert(pair[1] >= 0 && !grantpt(pair[1]) && !unlockpt(pair[1]));
    pair[0] = open(ptsname(pair[1]), O_RDWR | O_NONBLOCK | O_NOCTTY | O_CLOEXEC);
    struct termios tty;
    assert(pair[0] >= 0 && !tcgetattr(pair[0], &tty));
    cfmakeraw(&tty);
    assert(!tcsetattr(pair[0], TCSANOW, &tty));
    assert(!ioctl(pair[0], TIOCEXCL));
    Chip chip = {.fd = pair[1], .fault = fault};
    AllplayAdapter a = {.role = ADAPTER_FRONT, .address = "01:02:03:04:05:06"};
    TcuFiles files = {.patch = {[14]=3}, .nvm = {[4]=2, [6]=6}};
    pthread_t worker;
    assert(!pthread_create(&worker, NULL, controller, &chip));
    const char *error = load_pair(pair[0], &a, &files);
    if (fault != DROP && fault != TRUNCATED) assert(!ioctl(pair[0], TIOCNXCL));
    close(pair[0]);
    assert(!pthread_join(worker, NULL));
    assert(expected ? error && !strcmp(expected, error) : !error);
    if (fault == ADDRESS || fault == ROM || fault == WRONG_OPCODE || fault == BAD_BAUD ||
        fault == STALE_BAUD)
        assert(!chip.patch);
    if (fault == REJECT || fault == DROP) assert(!chip.nvm);
    assert(chip.reset == (!expected || fault == STALE || fault == LATE_ADDRESS));
}

int main(void) {
    AllplayAdapter front = {.role = ADAPTER_FRONT};
    FrontPatch cold = {.expected = {0x12, 0x200, 0x4d41}, .product = 0x12, .soc = 0x400b0200,
                       .patch = 0x0fb9, .lmp = 0x0fb9, .rom = 0x200};
    assert(eligible(&front, &cold));
    front.role = ADAPTER_REAR;
    assert(!eligible(&front, &cold));
    front.role = ADAPTER_FRONT;
    front.direct_qca = true;
    assert(!eligible(&front, &cold));
    front.direct_qca = false;
    cold.patch = 0x4d41;
    assert(!eligible(&front, &cold));
    check(OK, NULL);
    check(VENDOR, NULL);
    check(UNIFIED, NULL);
    check(TRUNCATED, "address-check");
    check(LATE_ADDRESS, "address-readback");
    check(ADDRESS, "address-check");
    check(ROM, "rom-version");
    check(BAD_BAUD, "baud-rate");
    check(TCU_BAUD, NULL);
    check(STALE_BAUD, "baud-confirm");
    check(WRONG_OPCODE, "rom-version");
    check(REJECT, "patch-transfer");
    check(DROP, "patch-transfer");
    check(BAD_NVM, "nvm-transfer");
    check(STALE, "patch-readback");
    return 0;
}
