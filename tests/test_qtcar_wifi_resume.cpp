#include "qtcar_wifi_resume.h"
#include "radio_snapshot.h"
#include <cassert>
#include <cstring>
#include <fstream>
#include <sys/mman.h>
#include <unistd.h>
#include <vector>

using namespace allplay;

static void window() {
    char dir[] = "/tmp/wifi-resume-XXXXXX";
    assert(mkdtemp(dir) && !chdir(dir));
    int writer = -1;
    const char *path = "window";
    assert(!wifiResumeActive(path, getuid(), 100));
    assert(radio_publish(&writer, path, "v1 100\n", 7, getgid()));
    assert(!wifiResumeActive(path, getuid(), 99));
    assert(wifiResumeActive(path, getuid(), 100));
    assert(wifiResumeActive(path, getuid(), 129));
    assert(!wifiResumeActive(path, getuid(), 130));
    assert(!wifiResumeActive(path, getuid() + 1, 101));
    assert(radio_publish(&writer, path, "v1 105x\n", 8, getgid()));
    assert(!wifiResumeActive(path, getuid(), 106));
    assert(radio_publish(&writer, path, "v1 105\n", 7, getgid()));
    assert(wifiResumeActive(path, getuid(), 130));
    close(writer); // a crashed writer cannot leave a live recovery window
    writer = -1;
    assert(!wifiResumeActive(path, getuid(), 130));
    assert(radio_publish(&writer, path, nullptr, 0, getgid()));
    assert(!chdir("/") && !rmdir(dir));
}

int main(int argc, char **argv) {
    assert(argc == 2);
    window();
    // Read only wifiDependencyChanged from a matching firmware copy. No
    // constructors, Qt calls or code from the image are executed.
#ifdef ALLPLAY_QTCAR_2026_2_11
    constexpr size_t fileOffset = 0x2185da0, length = 0x2a54, index = 0x11ba;
#else
    constexpr size_t fileOffset = 0x2ad0800, length = 0x2daf, index = 0x142a;
#endif
    std::ifstream file(argv[1], std::ios::binary);
    std::vector<unsigned char> original(length);
    assert(file.seekg(fileOffset).read(reinterpret_cast<char *>(original.data()), length));
    auto *code = static_cast<unsigned char *>(mmap(nullptr, length, PROT_READ | PROT_WRITE,
                                                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    assert(code != MAP_FAILED);
    std::memcpy(code, original.data(), length);
    assert(!wifiResumeMask(nullptr, length) && !wifiResumeMask(code, index));
    code[index + 1] ^= 1;
    assert(!wifiResumeMask(code, length));
    code[index + 1] ^= 1;
    auto *mask = wifiResumeMask(code, length);
    assert(mask == code + index && *mask == 1);
    assert(!mprotect(code, length, PROT_READ | PROT_EXEC));
    {
        WifiResumeFilter guard(mask);
        guard.sync(false, 1);
        guard.sync(true, 0);
        guard.sync(true, -1);
        assert(*mask == 1);
        guard.sync(true, 1);
        assert(*mask == 0);
        assert(!std::memcmp(code, original.data(), index));
        assert(!std::memcmp(mask + 1, original.data() + index + 1, length - index - 1));
        guard.sync(true, 0); // user switches off while recovery is still active
        assert(*mask == 1);
        guard.sync(true, 1);
        guard.sync(false, 1);
        assert(*mask == 1);
        guard.sync(true, 1);
        { WifiResumeFilter other(mask); other.sync(true, 1); }
        assert(*mask == 0);
    }
    assert(!std::memcmp(code, original.data(), length));
    assert(!munmap(code, length));
}
