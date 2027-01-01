#pragma once
#include <cstdint>
#include <cstring>

namespace allplay {
// VizClient::data() returns QtCar's current VizMessageData FlatBuffer
// table, valid only on the GUI thread until the next frame. Both supported
// ClusterNotificationsController::drivableSpaceFCWChanged implementations
// read the same optional bool at vtable slot 0x36. Never retain the frame.
inline bool visualCollisionActive(const unsigned char *table) {
    if (!table) return false;
    constexpr unsigned slot = 0x36;
    std::int32_t distance;
    std::memcpy(&distance, table, sizeof(distance));
    // This root table has its own preceding vtable. Reject missing fields,
    // implausible sizes and offsets outside the inline object.
    if (distance < int(slot + 2) || distance > 512) return false;
    const auto *vtable = table - distance;
    auto word = [vtable](unsigned offset) {
        return unsigned(vtable[offset]) | (unsigned(vtable[offset + 1]) << 8);
    };
    const unsigned bytes = word(0), size = word(2);
    if (bytes < slot + 2 || bytes > unsigned(distance) || size > 1024) return false;
    const unsigned field = word(slot);
    return field >= sizeof(distance) && field < size && table[field] == 1;
}
} // namespace allplay
