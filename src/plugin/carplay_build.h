#pragma once
#include <cstring>
#include <link.h>

namespace {
// Refuse other layouts before allocating a view. Check the loaded objects,
// since a rootfs version string may not identify the libraries in use.
#if !defined(ALLPLAY_QTCAR_GUI_BUILD_ID) || \
    !defined(ALLPLAY_QTCAR_FRAMEWORK_BUILD_ID) || \
    !defined(ALLPLAY_QTCAR_QTCORE_BUILD_ID)
#error "missing ALLPLAY_QTCAR_*_BUILD_ID (see cmake/QtCarBuildIds.cmake)"
#endif
constexpr char gui_id[] = ALLPLAY_QTCAR_GUI_BUILD_ID;
constexpr char framework_id[] = ALLPLAY_QTCAR_FRAMEWORK_BUILD_ID;
constexpr char qtcore_id[] = ALLPLAY_QTCAR_QTCORE_BUILD_ID;
constexpr size_t build_id_bytes = 20;
static_assert(sizeof(gui_id) == build_id_bytes * 2 + 1, "Invalid GUI Build ID");
static_assert(sizeof(framework_id) == build_id_bytes * 2 + 1, "Invalid framework Build ID");
static_assert(sizeof(qtcore_id) == build_id_bytes * 2 + 1, "Invalid QtCore Build ID");

bool matches_build_id(const unsigned char *id, size_t length, const char *expected) {
    if (length != build_id_bytes) return false;
    static constexpr char digits[] = "0123456789abcdef";
    for (size_t i = 0; i < length; ++i) {
        if (digits[id[i] >> 4] != expected[i * 2] ||
            digits[id[i] & 15] != expected[i * 2 + 1]) return false;
    }
    return true;
}

struct Libraries { bool framework, qtcore; ElfW(Addr) gui; };
int check_build(dl_phdr_info *lib, size_t, void *argument) {
    auto &found = *static_cast<Libraries *>(argument);
    for (int i = 0; i < lib->dlpi_phnum; ++i) {
        const auto &ph = lib->dlpi_phdr[i];
        if (ph.p_type != PT_NOTE) continue;
        auto p = reinterpret_cast<const unsigned char *>(lib->dlpi_addr + ph.p_vaddr);
        auto end = p + ph.p_filesz;
        while (size_t(end - p) >= sizeof(Elf64_Nhdr)) {
            Elf64_Nhdr note;
            std::memcpy(&note, p, sizeof note);
            p += sizeof note;
            size_t name = (size_t(note.n_namesz) + 3) & ~size_t(3);
            size_t desc = (size_t(note.n_descsz) + 3) & ~size_t(3);
            if (name + desc > size_t(end - p)) break;
            if (note.n_type == NT_GNU_BUILD_ID && note.n_namesz == 4 &&
                !std::memcmp(p, "GNU", 4)) {
                const unsigned char *id = p + name;
                if (matches_build_id(id, note.n_descsz, gui_id)) found.gui = lib->dlpi_addr;
                found.framework |= matches_build_id(id, note.n_descsz, framework_id);
                found.qtcore |= matches_build_id(id, note.n_descsz, qtcore_id);
            }
            p += name + desc;
        }
    }
    return found.gui && found.framework && found.qtcore;
}
} // namespace
