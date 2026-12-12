// SPDX-License-Identifier: GPL-3.0-or-later
// Xenoblade Chronicles 3 - Nintendo Switch 2 Edition: la ficha del juego para el runtime
// (copia mínima de runtime/games/xc2ns2 del port del XC2).
#pragma once
#include <cstdint>
#include "nxrt/game.h"

void nxrt_register_game_xc3ns2_core();

namespace nxrt::games::xc3ns2 {
const game::Info& data_info();
const game::Info& core_info();
}  // namespace nxrt::games::xc3ns2
