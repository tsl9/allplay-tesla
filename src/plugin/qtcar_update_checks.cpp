#include "qtcar_update_checks.h"
#include <cstring>

namespace allplay {
namespace {
// Exact x86-64 C++ ABI exported by both supported QtCar builds. The
// spelling of "Firmare" and the by-value C++11 string are intentional.
constexpr char stagedName[] =
    "_ZN21SoftwareUpdateManager21checkSentinelFileNameENSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEE";
constexpr char pageName[] = "_ZNK26VersionInfoAndReleaseNotes34shouldRequestCurrentServiceFirmareEv";

struct Range {
    Elf64_Addr start = 0;
    Elf64_Xword size = 0;
    bool contains(Elf64_Addr address, Elf64_Xword bytes) const {
        return address >= start && bytes <= size && address - start <= size - bytes;
    }
};
} // namespace

QtCarUpdateChecks qtCarUpdateChecks(const dl_phdr_info &gui) {
    const auto base = gui.dlpi_addr;
    Range dynamic, relro, code, data;
    for (unsigned i = 0; i < gui.dlpi_phnum; ++i) {
        const auto &ph = gui.dlpi_phdr[i];
        const Range segment{base + ph.p_vaddr, ph.p_memsz};
        if (ph.p_type == PT_DYNAMIC) dynamic = segment;
        if (ph.p_type == PT_GNU_RELRO) relro = segment;
        if (ph.p_type == PT_LOAD && ph.p_flags == (PF_R | PF_X)) code = segment;
        if (ph.p_type == PT_LOAD && ph.p_flags == PF_R && ph.p_offset == 0) data = segment;
    }
    if (!base || !data.size || !code.size || !dynamic.size ||
        !relro.contains(dynamic.start, dynamic.size)) return {};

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
        !data.contains(syms, sizeof(Elf64_Sym)) || !data.contains(names, nameBytes) ||
        !data.contains(relocs, relocBytes) || relocBytes % sizeof(Elf64_Rela)) return {};

    QtCarUpdateChecks result{};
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
        QtCarUpdateChecks::Binding *binding;
        if (left >= sizeof(stagedName) && !std::memcmp(name, stagedName, sizeof(stagedName)))
            binding = &result.staged;
        else if (left >= sizeof(pageName) && !std::memcmp(name, pageName, sizeof(pageName)))
            binding = &result.softwarePage;
        else continue;

        const auto slot = base + entry.r_offset;
        const auto original = base + symbol.st_value;
        if (!relro.contains(slot, sizeof(std::uintptr_t)) || slot % alignof(std::uintptr_t) ||
            !code.contains(original, 1)) continue;
        // An ambiguous binding must never select a slot by table order.
        if (binding->original) binding->slot = nullptr;
        else *binding = {reinterpret_cast<std::uintptr_t *>(slot), original};
    }
    return result;
}
} // namespace allplay
