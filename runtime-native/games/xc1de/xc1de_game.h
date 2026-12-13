// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade 1 Definitive Edition - Nintendo Switch 2 Edition: the game boundary.
//
// These declarations describe the identity module: the title, program id, save folder and launch
// profile the shared runtime reads. The native boot body, entry points and lift sites live in
// targets/xc1de/native/, which is built together with a lift of the player's own ExeFS.
//
// Facts: base title 0100FF500E34A000; Switch 2 program 0400FF500E34A001 (display version 2.0.0);
// program index 0 title 0400FF500E34A000 carries the full game RomFS; main Build ID
// BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7. The other six ExeFS modules are byte-identical to
// the XC2 3.0.1 dump.
#pragma once

#include <cstdint>

#include "nxrt/game.h"

void nxrt_register_game_xc1de_data();
void nxrt_register_game_xc1de_core();

namespace nxrt::games::xc1de {

const game::Info& data_info();
const game::Info& core_info();

}  // namespace nxrt::games::xc1de
