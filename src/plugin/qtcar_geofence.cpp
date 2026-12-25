#include "qtcar_geofence.h"
#include <cstdio>
#include <cstring>
#include <dlfcn.h>
#include <sys/mman.h>
#include <unistd.h>

namespace allplay {
namespace {
// Exact x86-64 C++ ABI spelling exported by both supported QtCar builds.
constexpr char functionName[] =
    "_ZN12VehicleUtils35isServiceModeAllowedOutsideGeofenceEv";

bool allowedOutsideGeofence() {
    return true;
}

struct Range {
    Elf64_Addr start = 0;
    Elf64_Xword size = 0;
    bool contains(Elf64_Addr address, Elf64_Xword bytes) const {
        return address >= start && bytes <= size && address - start <= size - bytes;
    }
};

struct Candidate {
    QtCarGeofenceBinding binding;
    bool gui = false;
};

struct Search {
    Candidate candidates[QtCarGeofenceBindings::capacity];
    QtCarGeofenceBindings bindings;
    std::uintptr_t guiBase = 0;
    unsigned candidateCount = 0;
    bool gui = false;
};

int collect(dl_phdr_info *lib, size_t, void *argument) {
    auto &search = *static_cast<Search *>(argument);
    const auto found = qtCarGeofenceBindings(*lib);
    for (unsigned i = 0; i < found.count; ++i) {
        if (search.candidateCount == QtCarGeofenceBindings::capacity) return 1;
        search.candidates[search.candidateCount++] = {
            found.items[i], lib->dlpi_addr == search.guiBase};
    }
    return 0;
}
} // namespace

QtCarGeofenceBindings qtCarGeofenceBindings(const dl_phdr_info &lib) {
    QtCarGeofenceBindings result{};
    const auto base = lib.dlpi_addr;
    if (!base || !lib.dlpi_phdr || !lib.dlpi_phnum) return result;
    Range dynamic, relro, code, data;
    for (unsigned i = 0; i < lib.dlpi_phnum; ++i) {
        const auto &ph = lib.dlpi_phdr[i];
        const Range segment{base + ph.p_vaddr, ph.p_memsz};
        if (ph.p_type == PT_DYNAMIC) dynamic = segment;
        if (ph.p_type == PT_GNU_RELRO) relro = segment;
        if (ph.p_type == PT_LOAD && ph.p_flags == (PF_R | PF_X)) code = segment;
        if (ph.p_type == PT_LOAD && ph.p_flags == PF_R && ph.p_offset == 0) data = segment;
    }
    if (!data.size || !code.size || !dynamic.size ||
        !relro.contains(dynamic.start, dynamic.size)) return result;

    // The loader can relocate dynamic pointers in place. In both layouts
    // the symbol, string and PLT relocation tables are in the first load.
    auto table = [&](Elf64_Addr ptr) { return data.contains(ptr, 1) ? ptr : base + ptr; };
    Elf64_Addr syms = 0, names = 0, relocs = 0;
    Elf64_Xword nameBytes = 0, relocBytes = 0, symbolSize = 0, relocType = 0;
    bool bindNow = false;
    const auto *dyn = reinterpret_cast<const Elf64_Dyn *>(dynamic.start);
    for (size_t i = 0; i < dynamic.size / sizeof(*dyn) && dyn[i].d_tag != DT_NULL; ++i) {
        const auto value = dyn[i].d_un.d_val;
        switch (dyn[i].d_tag) {
        case DT_SYMTAB: syms = table(value); break;
        case DT_STRTAB: names = table(value); break;
        case DT_STRSZ: nameBytes = value; break;
        case DT_JMPREL: relocs = table(value); break;
        case DT_PLTRELSZ: relocBytes = value; break;
        case DT_PLTREL: relocType = value; break;
        case DT_SYMENT: symbolSize = value; break;
        case DT_BIND_NOW: bindNow = true; break;
        case DT_FLAGS: bindNow |= (value & DF_BIND_NOW) != 0; break;
        case DT_FLAGS_1: bindNow |= (value & DF_1_NOW) != 0; break;
        }
    }
    if (!bindNow || relocType != DT_RELA || symbolSize != sizeof(Elf64_Sym) ||
        !data.contains(syms, sizeof(Elf64_Sym)) ||
        !data.contains(names, nameBytes) || !data.contains(relocs, relocBytes) ||
        relocBytes % sizeof(Elf64_Rela)) return result;

    const auto *entries = reinterpret_cast<const Elf64_Rela *>(relocs);
    for (size_t i = 0; i < relocBytes / sizeof(*entries); ++i) {
        const auto &entry = entries[i];
        if (ELF64_R_TYPE(entry.r_info) != R_X86_64_JUMP_SLOT || entry.r_addend != 0) continue;
        const auto address = syms + ELF64_R_SYM(entry.r_info) * sizeof(Elf64_Sym);
        if (!data.contains(address, sizeof(Elf64_Sym))) continue;
        const auto &symbol = *reinterpret_cast<const Elf64_Sym *>(address);
        if (ELF64_ST_TYPE(symbol.st_info) != STT_FUNC || symbol.st_shndx == SHN_UNDEF ||
            symbol.st_name >= nameBytes) continue;
        const auto *name = reinterpret_cast<const char *>(names + symbol.st_name);
        const auto left = nameBytes - symbol.st_name;
        if (left < sizeof(functionName) || std::memcmp(name, functionName, sizeof(functionName)))
            continue;

        const auto slot = base + entry.r_offset;
        const auto original = base + symbol.st_value;
        if (!relro.contains(slot, sizeof(std::uintptr_t)) ||
            slot % alignof(std::uintptr_t) || !code.contains(original, 1)) continue;
        for (unsigned j = 0; j < result.count; ++j)
            if (result.items[j].slot == reinterpret_cast<std::uintptr_t *>(slot)) return result;
        if (result.count == QtCarGeofenceBindings::capacity) return result;
        result.items[result.count++] = {
            reinterpret_cast<std::uintptr_t *>(slot), original};
    }
    return result;
}

QtCarGeofenceBindings qtCarFindGeofenceBindings(std::uintptr_t guiBase) {
    if (!guiBase) return {};
    Search search{};
    search.guiBase = guiBase;
    dl_iterate_phdr(collect, &search);
    for (unsigned i = 0; i < search.candidateCount; ++i) {
        auto binding = search.candidates[i].binding;
        const auto current = __atomic_load_n(binding.slot, __ATOMIC_ACQUIRE);
        Dl_info info{};
        if (!current || !dladdr(reinterpret_cast<void *>(current), &info) ||
            !info.dli_sname || std::strcmp(info.dli_sname, functionName)) continue;
        binding.original = current;
        if (search.bindings.count == QtCarGeofenceBindings::capacity) break;
        search.bindings.items[search.bindings.count++] = binding;
        if (search.candidates[i].gui) search.gui = true;
    }
    // The plugin only exists inside the verified QtCarGUI process. Refuse a
    // result that did not match a binding from that object.
    return search.gui ? search.bindings : QtCarGeofenceBindings{};
}

bool qtCarGeofenceBind(const QtCarGeofenceBinding &binding, bool installed) {
    if (!binding.slot || !binding.original) return false;
    const auto hook = reinterpret_cast<std::uintptr_t>(&allowedOutsideGeofence);
    auto *slot = binding.slot;
    const auto wanted = installed ? hook : binding.original;
    auto expected = installed ? binding.original : hook;
    const auto current = __atomic_load_n(slot, __ATOMIC_ACQUIRE);
    if (current == wanted) return true;
    if (current != expected) return false;

    const long pageSize = sysconf(_SC_PAGESIZE);
    if (pageSize <= 0) return false;
    const auto address = reinterpret_cast<std::uintptr_t>(slot);
    auto *page = reinterpret_cast<void *>(address - address % std::uintptr_t(pageSize));
    if (mprotect(page, std::size_t(pageSize), PROT_READ | PROT_WRITE)) {
        // If the host denies detachment, the wrapper must remain callable
        // even after the view's library handle is released.
        if (!installed) {
            Dl_info info{};
            if (dladdr(reinterpret_cast<void *>(hook), &info) && info.dli_fname)
                dlopen(info.dli_fname, RTLD_NOW | RTLD_NOLOAD);
        }
        return false;
    }
    const bool changed = __atomic_compare_exchange_n(
        slot, &expected, wanted,
        false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE);
    if (mprotect(page, std::size_t(pageSize), PROT_READ)) {
        std::perror("AllPlay: restoring geofence binding page");
    }
    return changed;
}
} // namespace allplay
