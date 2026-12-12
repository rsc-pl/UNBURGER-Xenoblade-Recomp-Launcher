// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 3 - Nintendo Switch 2 Edition: the game boundary.
//
// Three libraries, all subsets of what the FEFW base does:
//   nxrt_game_xc3ns2_data   identity and file names (pure data; the launcher can link it alone)
//   nxrt_game_xc3ns2_core   + title facts read from main.npdm; the play table too when the runtime
//                             graphics library is part of the build (links nxrt)
//   nxrt_game_xc3ns2        the same module as an interface target, for the graphics tests
//
// Facts: base title / runtime program_id 010074F013262000; recompiler config title_id
// 040074F013262001; port version 3.0.0 (recompiler program version "NS2 Edition 12.0.0");
// main Build ID D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1. The other six modules (sdk,
// subsdk0-3, rtld) are byte-identical to the XC2 NS2 3.0.1 dump.
//
// No boot body (xc3_boot.cpp / xc3_fixes.cpp) and no game data are copied here: the adapter is
// the identity + title facts + play-mode scene management.
#pragma once

#include <cstdint>

#include "nxrt/game.h"

void nxrt_register_game_xc3ns2();
void nxrt_register_game_xc3ns2_core();
void nxrt_register_game_xc3ns2_data();

namespace nxrt::games::xc3ns2 {

// Main-thread per-frame loop body, called in `while (f_710148d400())` inside f_7101481500 <-
// f_7100013260 <- nnMain. Play mode's single frame-boundary hook (GamePlay::frame_update); the
// lifter site is `entryhook 710148d400` in targets/xc3ns2/native/sites/sites-main.txt.
constexpr uint64_t kFrameUpdate = 0x148d400;

// A 3D scene or output size in guest pixels.
struct SceneSize {
    uint32_t width = 0, height = 0;
};

const game::Info& data_info();     // xc3ns2_data.cpp
const game::Info& core_info();     // xc3ns2_core.cpp (play set when built with nxrt_gfx)
const game::Info& full_info();     // xc3ns2_game.cpp (core_info as registered by the boot)
const play::GamePlay& xc3_game_play();   // xc3ns2_game.cpp (only built with nxrt_gfx)

// The scene size a fixed-quality mode pins at an out_w x out_h output: the share of the output
// rounded to 4-texel groups, floored at 0.5x for XC3's DLSS network, then capped at 1920x1080
// (clamp_xc3_scene). {0, 0} for the console mode (share <= 0): no pin.
SceneSize scene_size_for(int out_w, int out_h, double share);

// The output the quality is a share of: play::render_output_height() ([am] resolution's height,
// else 1080) and [am] resolution's width when it parses, else 16:9 of that height.
SceneSize output_size_for_config();

// Verifies the instruction words at the eight hook sites in guest `main` at `base`
// (xc3ns2_scene_sites.h). Read-only.
// Returns the first mismatching site's name, or nullptr when all match.
const char* verify_guest_sites(uint64_t base);

// Installs the seven scene callbacks at `base + offset` only when verify_guest_sites passes the
// whole table; otherwise installs nothing, logs the mismatching site and returns false. `scene`
// is the pinned size the callbacks write. Returns true when the hooks are installed.
bool install_scene_hooks(uint64_t base, SceneSize scene);

// Removes whatever install_scene_hooks installed, resets the rebuild state and clears the fixed scene
// size this module published (it never clears one it did not write). Safe when nothing is installed.
void remove_scene_hooks();

}  // namespace nxrt::games::xc3ns2
