// SPDX-License-Identifier: GPL-3.0-or-later
// Optional model LOD, procedural grass draw distance, NPC pop-in, and 4K environment/character shadow enhancements for XC2 (3.0.1).
#pragma once

#include <cstdint>

namespace xc2::gfx_enhance {

// Registers the 3.0.1 inline hooks; safe when master toggles are off at boot.
void arm_301(uint64_t main_base);

// Refreshes live settings from nxrt config ([xc2] draw_distance, shadow_enhance, and sub-keys).
void sync_config();

bool draw_distance_enabled();
bool shadow_enhance_enabled();

}  // namespace xc2::gfx_enhance
