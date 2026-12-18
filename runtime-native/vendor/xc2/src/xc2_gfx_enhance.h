// SPDX-License-Identifier: GPL-3.0-or-later
// Optional model LOD, procedural grass draw distance, and town-safe NPC pop-in enhancements for XC2 (3.0.1).
#pragma once

#include <cstdint>

namespace nxrt::play {
struct GameChoice;
}

namespace xc2::gfx_enhance {

// Registers the 3.0.1 inline hooks; safe when master toggle is off at boot.
void arm_301(uint64_t main_base);

// Refreshes live settings from nxrt config ([pbr] world / legacy [xc2] draw_distance and sub-keys).
void sync_config();

bool draw_distance_enabled();

// Sub-rows shown under the [pbr] world toggle in F1 > Graphics.
const nxrt::play::GameChoice* f1_choices(unsigned* count);

}  // namespace xc2::gfx_enhance
