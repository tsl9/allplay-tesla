#include "carplay_build.h"
#include "qtcar_update_checks.h"
#include <algorithm>
#include <cassert>
#include <fstream>
#include <iostream>
#include <string_view>
#include <vector>

int main(int argc, char **argv) {
    assert(argc == 2);
    // Reproduce the load segments in a private buffer. No QtCar constructors,
    // other firmware dependencies, or executable mappings are needed.
    std::ifstream file(argv[1], std::ios::binary);
    Elf64_Ehdr header{};
    assert(file.read(reinterpret_cast<char *>(&header), sizeof header));
    assert(!std::memcmp(header.e_ident, ELFMAG, SELFMAG) && header.e_ident[EI_CLASS] == ELFCLASS64);
    assert(header.e_machine == EM_X86_64 && header.e_phentsize == sizeof(Elf64_Phdr));
    std::vector<Elf64_Phdr> headers(header.e_phnum);
    file.seekg(header.e_phoff);
    assert(file.read(reinterpret_cast<char *>(headers.data()), headers.size() * sizeof(Elf64_Phdr)));
    size_t size = 0;
    for (const auto &ph : headers) {
        if (ph.p_type != PT_LOAD) continue;
        constexpr size_t limit = 256 * 1024 * 1024;
        assert(ph.p_vaddr < limit && ph.p_memsz <= limit - ph.p_vaddr && ph.p_filesz <= ph.p_memsz);
        size = std::max(size, size_t(ph.p_vaddr + ph.p_memsz));
    }
    std::vector<char> image(size);
    for (const auto &ph : headers) {
        if (ph.p_type == PT_NOTE || ph.p_type == PT_DYNAMIC)
            assert(ph.p_vaddr <= size && ph.p_memsz <= size - ph.p_vaddr && ph.p_filesz <= ph.p_memsz);
        if (ph.p_type != PT_LOAD) continue;
        file.seekg(ph.p_offset);
        assert(file.read(image.data() + ph.p_vaddr, ph.p_filesz));
    }
    dl_phdr_info gui{};
    gui.dlpi_addr = reinterpret_cast<Elf64_Addr>(image.data());
    gui.dlpi_phdr = headers.data();
    gui.dlpi_phnum = header.e_phnum;
    Libraries ids{};
    check_build(&gui, sizeof gui, &ids);
    assert(ids.gui && ids.gui == gui.dlpi_addr);

    const auto found = allplay::qtCarUpdateChecks(gui);
    assert(found.staged.slot && found.softwarePage.slot && found.staged.slot != found.softwarePage.slot);
    assert(found.staged.original && found.softwarePage.original &&
           found.staged.original != found.softwarePage.original);
    for (auto binding : {found.staged, found.softwarePage})
        std::cout << std::hex << "slot " << reinterpret_cast<std::uintptr_t>(binding.slot) - ids.gui
                  << " function " << binding.original - ids.gui << '\n';

    // Remove one name at a time in the copy. The other lookup must still work.
    auto without = [&](const char *name) {
        const auto at = std::string_view(image.data(), image.size()).find(name);
        assert(at != std::string_view::npos);
        image[at] = '?';
        const auto checks = allplay::qtCarUpdateChecks(gui);
        image[at] = name[0];
        return checks;
    };
    const auto noScan = without("_ZN21SoftwareUpdateManager21checkSentinelFileName");
    assert(!noScan.staged.slot && noScan.softwarePage.slot == found.softwarePage.slot);
    const auto noQuery = without("_ZNK26VersionInfoAndReleaseNotes34shouldRequestCurrentServiceFirmareEv");
    assert(!noQuery.softwarePage.slot && noQuery.staged.slot == found.staged.slot);

    for (auto &ph : headers)
        if (ph.p_type == PT_GNU_RELRO) ph.p_type = PT_NULL;
    const auto noRelro = allplay::qtCarUpdateChecks(gui);
    assert(!noRelro.staged.slot && !noRelro.softwarePage.slot);
}
