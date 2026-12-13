// SPDX-License-Identifier: GPL-3.0-or-later
// The post-tonemap compute replacement in the dispatch path (temporal upscaling of a title's own
// final compute pass) is implemented for Xenoblade X only. Its hash and binding-shape rules
// describe that title's pass, so another title's compute dispatch must not be matched against them.
#pragma once

#include <string_view>

#include "nxrt/game.h"

namespace nxrt::nvn::be::gpu {

inline bool temporal_output_compute_title_supported(std::string_view id) {
    return id == "xcxns2";
}

// The gate used by the dispatch path: true only for the registered Xenoblade X title.
inline bool temporal_output_compute_enabled_for_current_game() {
    const char* id = nxrt::game::info().id;
    return id != nullptr && temporal_output_compute_title_supported(id);
}

}  // namespace nxrt::nvn::be::gpu
