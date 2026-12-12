// SPDX-License-Identifier: GPL-3.0-or-later
// Standalone translucent UE-style PBR tuning overlay (End hotkey) with external JSON presets & hot-reload.
#pragma once
#include <cstdint>

namespace nxrt::extras {

// Draws the floating translucent PBR tuning window inside an active ImGui frame (menu-independent).
void pbr_overlay_draw(bool* open, uint32_t viewport_w, uint32_t viewport_h, float fps);

// Periodically checks `<save_parent>/pbr_presets/active.json` for external edits (~500 ms interval).
void pbr_overlay_tick_hotreload();

}  // namespace nxrt::extras
