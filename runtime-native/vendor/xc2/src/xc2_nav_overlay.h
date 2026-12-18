// SPDX-License-Identifier: GPL-3.0-or-later
// Read-only 3D quest/objective navigation overlay for Xenoblade Chronicles 2 (NS2 3.0.1).
// Reads only live camera matrices, player transform, active GfMenuLocation locators, and GmkLandmarkManager
// from guest memory via nxrt::mem::is_mapped() and draws 3D-projected beacons + elevation deltas + nearest
// skip-travel hints on nxrt::gfx::HudCanvas (Dear ImGui foreground draw list, SDR + HDR safe, zero input capture).
#pragma once
#include <cstdint>

#include "nxrt/overlay.h"

namespace xc2::nav {

// Initialize with the guest main module base (typically 0x7100000000) and read [xc2] nav_overlay / nav_debug config.
void init(uint64_t main_base);
void shutdown();

// Cycle display mode live (F3 hotkey): 2 = Beacons + Ground Guide Line, 1 = Beacons Only, 0 = Off.
void toggle();
// Cycle ribbon color scheme live (Shift+F3 hotkey): crimson (XC3) -> auto -> cyan.
void cycle_color();
bool enabled();

// Per-frame HUD draw callback registered with nxrt::play::set_hud_callback().
void draw(const nxrt::gfx::HudCanvas& c);

// Searchable Landmark / NPC destination picker callbacks registered with nxrt::play::set_picker() (F4 hotkey).
nxrt::gfx::PickerCallbacks make_picker_callbacks();

// Resolve localized Titan/Map name (from FLD_maplist -> fld_mapinfo) and resource ID (e.g. "ma05a") for a map_id.
bool resolve_map_label(uint32_t map_id, char* out_name, size_t name_n, char* out_res, size_t res_n);

}  // namespace xc2::nav
