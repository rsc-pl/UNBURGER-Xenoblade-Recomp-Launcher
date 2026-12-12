// SPDX-License-Identifier: GPL-3.0-or-later
// Wardrobe for XC2 3.0.1: pick each Driver's and Blade's outfit from F1 > Gameplay, applied live and purely visual.
#pragma once

#include <cstdint>

namespace nxrt::play {
struct GameChoice;
}

namespace xc2::wardrobe {

// Hooks the game's outfit pickers (Driver f_71003420d0, Blade f_7100341b50) and the GameApplet tick that reloads
// party models after a change. Call after xc2::party::arm_301 (both wrap GameApplet::update).
void arm_301(uint64_t main_base);

// The per-character rows for F1 > Gameplay, shown under the [xc2] wardrobe toggle.
const nxrt::play::GameChoice* f1_choices(unsigned* count);

}  // namespace xc2::wardrobe
