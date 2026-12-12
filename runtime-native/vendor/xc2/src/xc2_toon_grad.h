// SPDX-License-Identifier: GPL-3.0-or-later
// The four official XC2 toon gradient LUTs, read from the player's own copy of the game into the PBR composite.
#pragma once

namespace xc2::toon_grad {

// Reads monolib/shader/toon_grad[_night] and toon_dlc_grad[_night].witex out of the game's bf2 archive, inflates and
// untiles mip 0 and hands the four 512x256 RGBA8 tables to the runtime (nxrt::extras::pbr_set_toon_grad_tables).
// Runs at most once, on the first frame; a missing or unexpected archive just logs why and leaves the feature off.
void ensure_loaded();

}  // namespace xc2::toon_grad
