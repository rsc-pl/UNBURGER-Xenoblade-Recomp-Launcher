// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade X Definitive Edition - Nintendo Switch 2 Edition: the game boundary.
//
// These declarations describe the identity module: the title, program id, save folder and launch
// profile the shared runtime reads. The target tree owns the module table, Build ID, entry points
// and lift sites, so nothing here repeats them.
//
// Facts: base title 0100453019AA8000; Switch 2 program 0400453019AA8001 (display version 2.0.0).
// The native boot body and the lift are built from the player's own ExeFS.
#pragma once

#include <cstdint>

#include "nxrt/game.h"

void nxrt_register_game_xcxns2_data();
void nxrt_register_game_xcxns2_core();
/// Register the complete module: the identity, launch profile and play defaults.
void nxrt_register_game_xcxns2();

namespace nxrt::games::xcxns2 {

const game::Info& data_info();
const game::Info& core_info();

}  // namespace nxrt::games::xcxns2
