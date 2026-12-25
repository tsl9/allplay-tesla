#pragma once
#include "layout_policy.h"
#include <array>
#include <cstdio>

namespace allplay {
// The X11 property can stay at 9 while individual gates change. Deduplicate
// the reason and UI state independently of property publication.
class ExpandTrace {
    static constexpr long long repeatMs = 15000;
    using Snapshot = std::array<unsigned, 17>;
    using TypeName = const char *(*)(int);
    TypeName typeName;
    Snapshot previous{};
    long long loggedAt = -1;

    static const char *label(ExpandBlock block) {
        switch (block) {
        case ExpandBlock::Ready:         return "none";
        case ExpandBlock::Inactive:      return "inactive";
        case ExpandBlock::Popup:         return "overlay";
        case ExpandBlock::Reversing:     return "reversing";
        case ExpandBlock::GearUnknown:   return "gearUnknown";
        case ExpandBlock::GearReverse:   return "gearReverse";
        case ExpandBlock::Covered:       return "covered";
        case ExpandBlock::AppNotAllowed: return "appNotAllowed";
        case ExpandBlock::NeedsCluster:  return "needsCluster";
        case ExpandBlock::WidthPolicy:   return "fullWidthGear";
        }
        return "unknown";
    }

    static const char *readPath(GearPath path) {
        switch (path) {
        case GearPath::Unobserved:       return "unobserved";
        case GearPath::ValidityRejected: return "isGearValidFalse";
        case GearPath::ReverseHelper:    return "isGearReverseTrue";
        case GearPath::InvalidVariant:   return "invalidVariant";
        case GearPath::ConversionFailed: return "toIntFailed";
        case GearPath::UnmappedCode:     return "unmappedCode";
        case GearPath::Mapped:           return "mapped";
        }
        return "unknown";
    }

public:
    explicit ExpandTrace(TypeName lookup = nullptr) : typeName(lookup) {}

    void record(const WindowState &s, ExpandBlock block, unsigned flags, unsigned published,
                bool waiting, bool invalidSize, bool send, long long now, FILE *out = stderr) {
        const bool deferred = waiting || invalidSize;
        const unsigned effective = deferred ? published : flags;
        // update() can latch reversing before flags() runs. An unknown read
        // keeps that latch set, so firstBlock alone cannot explain the sample.
        const bool reversing = block == ExpandBlock::Reversing;
        const bool explain = reversing || block == ExpandBlock::GearUnknown ||
                             block == ExpandBlock::GearReverse;
        const bool unknown = explain && s.gear == Gear::Unknown;
        const bool reverse = explain && s.gear == Gear::Reverse;
        const auto read = explain ? s.gearRead : GearReadInfo{};
        const Snapshot current{{unsigned(block), s.active, s.otherApp, s.allowed, s.covered,
                                s.settled, s.wide, s.presented, flags, effective, waiting, invalidSize,
                                unknown, reverse, unsigned(read.path), unsigned(read.typeId), read.nullVariant}};
        const bool blocked = !(effective & (ALLPLAY_CAN_EXPAND | ALLPLAY_WIDE));
        const bool change = loggedAt < 0 || current != previous;
        if (!change && !send && !(s.active && blocked && now - loggedAt >= repeatMs)) return;
        char detail[224] = {};
        if (explain) {
            const bool sampled = read.typeId >= 0;
            const char *name = !sampled ? "notRead" : typeName ? typeName(read.typeId) : nullptr;
            std::snprintf(detail, sizeof detail,
                          " reversing=%d gearUnknown=%d gearReverse=%d currentGear=%s "
                          "qtTypeId=%d qtType=%.72s qtNull=%d",
                          int(reversing), int(unknown), int(reverse), readPath(read.path),
                          read.typeId, name ? name : "unknown", sampled ? int(read.nullVariant) : -1);
        }
        std::fprintf(out, "[AllPlayExpand] t_ms=%lld active=%d otherApp=%d allowed=%d covered=%d "
                          "settled=%d wide=%d presented=%d canExpand=%d firstBlock=%s%s "
                          "candidate=%u previous=%u effective=%u delivery=%s button=%s\n",
                     now, int(s.active), int(s.otherApp), int(s.allowed), int(s.covered),
                     int(s.settled), int(s.wide), int(s.presented), int(block == ExpandBlock::Ready),
                     label(block), detail, flags, published, effective,
                     waiting ? "waitingSize" : invalidSize ? "invalidSize" : send ? "publish" : "same",
                     !(effective & ALLPLAY_CONTROLS) ? "hidden" : (effective & ALLPLAY_WIDE) ?
                     "shrink" : blocked ? "disabled" : "expand");
        previous = current;
        loggedAt = now;
    }
};
} // namespace allplay
