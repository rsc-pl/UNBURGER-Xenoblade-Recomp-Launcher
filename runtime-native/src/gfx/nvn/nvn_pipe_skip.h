// SPDX-License-Identifier: GPL-3.0-or-later
// Which draws may be skipped while their pipeline parts compile.
//
// Deferring a draw is safe only when its render targets are drawn again soon: the next frame writes the same pixels.
// A target drawn once and then sampled, such as a bake, a look-up table or a menu background composed once, keeps the
// hole for the rest of the session. The decision therefore looks at every target of the pass. A target drawn in one of
// the last two presented frames qualifies for skipping draws while their pipelines compile. The window texture qualifies
// on its first frame because the
// game presents it every frame. Any other target without that history makes the draw build its missing parts
// immediately, which keeps the first-use result complete at the cost of a compile on the render thread.
#pragma once

#include <cstddef>
#include <cstdint>
#include <string_view>

namespace nxrt::nvn::be::gpu {

enum class PipeSkip : uint8_t { Recent, Any, All, Never };

struct PipeSkipTarget {
    uint32_t id = 0;              // texture id; 0: no attachment at this slot
    uint32_t level = 0;
    uint32_t layer = 0;
    uint32_t layers = 1;          // layer count of the attachment view
    uint32_t texture_layers = 1;  // array size or cube face count of the texture
    uint32_t width = 0, height = 0;
    bool present = false;         // the window texture
    bool target_2d = false;
};

struct PipeSkipStamp {
    uint64_t last = 0, prev = 0;  // presents + 1 at the last two frames a draw went into the target
};

inline PipeSkip pipe_skip_mode_from_string(std::string_view value) {
    if (value == "any") return PipeSkip::Any;
    if (value == "all") return PipeSkip::All;
    if (value == "never" || value == "off" || value == "0") return PipeSkip::Never;
    return PipeSkip::Recent;
}

inline bool pipe_skip_main_target(const PipeSkipTarget& target, uint32_t display_w, uint32_t display_h) {
    if (!display_w || !display_h || !target.present || !target.target_2d) return false;
    if (target.level != 0 || target.layer != 0 || target.layers != 1 || target.texture_layers != 1) return false;
    if (!target.height || target.width * 4 < display_w || target.height * 4 < display_h) return false;
    const double aspect = static_cast<double>(target.width) / static_cast<double>(target.height);
    const double display_aspect = static_cast<double>(display_w) / static_cast<double>(display_h);
    return aspect > display_aspect * 0.97 && aspect < display_aspect * 1.03;
}

inline bool pipe_skip_target_recent(const PipeSkipStamp& stamp, uint64_t now) {
    const uint64_t before = stamp.last != now ? stamp.last : stamp.prev;
    return before != 0 && now >= before && now - before <= 2;
}

// `targets` and `stamps` run in parallel; a target with id 0 is ignored. `now` is presents + 1, matching
// stamp_pass_targets in the replay.
inline bool pipe_skip_may_defer(PipeSkip mode, uint32_t display_w, uint32_t display_h, uint64_t now, const PipeSkipTarget* targets,
                                const PipeSkipStamp* stamps, size_t count) {
    if (mode == PipeSkip::All) return true;
    if (mode == PipeSkip::Never) return false;
    size_t attached = 0, recent = 0;
    bool every_attached_is_reusable = true;
    for (size_t i = 0; i < count; ++i) {
        if (targets[i].id == 0) continue;
        ++attached;
        const bool reusable = pipe_skip_target_recent(stamps[i], now) || pipe_skip_main_target(targets[i], display_w, display_h);
        if (reusable) {
            ++recent;
        } else if (mode == PipeSkip::Recent) {
            every_attached_is_reusable = false;
        }
    }
    if (mode == PipeSkip::Any) return recent > 0;
    return every_attached_is_reusable && attached > 0;
}

}  // namespace nxrt::nvn::be::gpu
