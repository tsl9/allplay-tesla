#include "qtcar_geofence.h"
#include <algorithm>
#include <cassert>
#include <cstring>
#include <fstream>
#include <iostream>
#include <sys/mman.h>
#include <vector>

namespace {
struct Image {
    std::vector<char> bytes;
    std::vector<Elf64_Phdr> phdr;
    dl_phdr_info info{};
};

Image load(const char *path) {
    std::ifstream file(path, std::ios::binary);
    Elf64_Ehdr header{};
    assert(file.read(reinterpret_cast<char *>(&header), sizeof header));
    assert(!std::memcmp(header.e_ident, ELFMAG, SELFMAG) &&
           header.e_ident[EI_CLASS] == ELFCLASS64 && header.e_machine == EM_X86_64 &&
           header.e_phentsize == sizeof(Elf64_Phdr));
    Image image;
    image.phdr.resize(header.e_phnum);
    file.seekg(header.e_phoff);
    assert(file.read(reinterpret_cast<char *>(image.phdr.data()),
                     image.phdr.size() * sizeof(Elf64_Phdr)));
    size_t size = 0;
    for (const auto &ph : image.phdr) {
        if (ph.p_type != PT_LOAD) continue;
        assert(ph.p_vaddr < 256 * 1024 * 1024 &&
               ph.p_memsz <= 256 * 1024 * 1024 - ph.p_vaddr &&
               ph.p_filesz <= ph.p_memsz);
        size = std::max(size, size_t(ph.p_vaddr + ph.p_memsz));
    }
    image.bytes.resize(size);
    for (const auto &ph : image.phdr) {
        if (ph.p_type != PT_LOAD) continue;
        file.seekg(ph.p_offset);
        assert(file.read(image.bytes.data() + ph.p_vaddr, ph.p_filesz));
    }
    image.info.dlpi_addr = reinterpret_cast<Elf64_Addr>(image.bytes.data());
    image.info.dlpi_phdr = image.phdr.data();
    image.info.dlpi_phnum = header.e_phnum;
    return image;
}

void check(const char *path, unsigned expected) {
    auto image = load(path);
    const auto bindings = allplay::qtCarGeofenceBindings(image.info);
    assert(bindings.count == expected);
    if (!expected) {
        std::cout << path << ": no geofence call binding\n";
        return;
    }
    const auto &binding = bindings.items[0];
    assert(binding.slot && binding.original);
    const auto slot = reinterpret_cast<std::uintptr_t>(binding.slot) - image.info.dlpi_addr;
    const auto original = binding.original - image.info.dlpi_addr;
    std::cout << path << ": slot " << std::hex << slot << " function " << original << '\n';
}

void checkToggle() {
    void *memory = mmap(nullptr, 4096, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(memory != MAP_FAILED);
    auto *slot = static_cast<std::uintptr_t *>(memory);
    allplay::QtCarGeofenceBinding binding;
    binding.slot = slot;
    binding.original = reinterpret_cast<std::uintptr_t>(&checkToggle);
    *slot = binding.original;
    assert(allplay::qtCarGeofenceBind(binding, true));
    assert(*slot != binding.original);
    assert(reinterpret_cast<bool (*)()>(*slot)());
    assert(allplay::qtCarGeofenceBind(binding, true));
    assert(allplay::qtCarGeofenceBind(binding, false));
    assert(*slot == binding.original);
    assert(allplay::qtCarGeofenceBind(binding, false));
    assert(allplay::qtCarGeofenceBind(binding, true));
    assert(allplay::qtCarGeofenceBind(binding, false));
    assert(mprotect(slot, 4096, PROT_READ | PROT_WRITE) == 0);
    *slot = 0x1234;
    assert(!allplay::qtCarGeofenceBind(binding, true));
    assert(munmap(memory, 4096) == 0);
}
} // namespace

int main(int argc, char **argv) {
    assert(argc == 3);
    check(argv[1], 1);
    check(argv[2], 0);
    checkToggle();
    std::cout << "geofence bindings and toggle verified\n";
}
