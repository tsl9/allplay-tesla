#pragma once
#include "airplay/server.h"
#include <cstdint>
#include <string_view>
#include <vector>

namespace allplay {
struct TouchRect {
    int x = 0, y = 0, w = 0, h = 0;
    bool contains(int px, int py) const {
        return px >= x && py >= y && px < x+w && py < y+h;
    }
};

class TouchInput {
    using Receiver = core::airplay::Receiver;
    // AllPlay's two-contact HID descriptor uses the vector index as the
    // contact ID. Slot 1 must not move to slot 0 when the first finger lifts.
    std::vector<core::airplay::TouchPoint> points{2};
    uint64_t generation = 0;

    void clear() {
        points[0] = points[1] = {};
        generation = 0;
    }
    void release(Receiver& rx) {
        if ((points[0].down || points[1].down) && generation == rx.controlsGeneration()) {
            points[0].down = points[1].down = false;
            rx.sendTouch(points);
        }
        clear();
    }
public:
    TouchRect image;

    bool pressed() const { return points[0].down || points[1].down; }

    void reset(Receiver& rx) {
        release(rx);
        image = {};
    }
    void input(Receiver& rx, std::string_view action, int x, int y) {
        // An unnumbered cancel releases both contacts.
        if (action == "cancel") { release(rx); return; }
        const bool second = !action.empty() && action.back() == '2';
        if (second) action.remove_suffix(1);
        if (action != "down" && action != "move" && action != "up" && action != "cancel")
            return;
        const auto current = rx.controlsGeneration();
        if (current != generation) {
            clear();
            generation = current;
        }
        if (!current) return;
        auto& point = points[second ? 1 : 0];
        if (!point.down && action != "down") return;
        if (action == "cancel" || !image.contains(x, y)) {
            if (!point.down) return;
            point.down = false;
        } else {
            if (action == "down" && point.down) {
                point.down = false;
                if (!rx.sendTouch(points)) { clear(); return; }
            }
            point = {float(x-image.x) / image.w, float(y-image.y) / image.h, action != "up"};
        }
        if (!rx.sendTouch(points)) clear();
    }
};
} // namespace allplay
