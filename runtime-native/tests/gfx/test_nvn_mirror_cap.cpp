// SPDX-License-Identifier: GPL-3.0-or-later
// S38: the cap of the device-local pool copies (src/gfx/nvn/nvn_mirror_cap.h).
#include <cstdint>

#include "nvn_mirror_cap.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_nvn_mirror_cap)

using nxrt::nvn::mirror_cap;

namespace {
constexpr uint64_t MiB = 1ull << 20;
constexpr uint64_t GiB = 1ull << 30;
}  // namespace

NXTEST(large_card_gets_a_quarter_of_the_heap_up_to_8_gib) {
    // XC2 NS2's mesh pools need a whole-pool copy of about 2.6 GiB for the capture to serve every pool it is meant to,
    // so kMirrorCapMax is 8192 MiB: a quarter of the heap, capped there, instead of a quarter capped at 2048.
    CHECK_EQ(mirror_cap(10 * GiB, -1).bytes, 2560 * MiB);
    CHECK_EQ(mirror_cap(24 * GiB, -1).bytes, 6144 * MiB);
    CHECK_EQ(mirror_cap(32 * GiB, -1).bytes, 8192 * MiB);     // a quarter is exactly the cap
    CHECK_EQ(mirror_cap(64 * GiB, -1).bytes, 8192 * MiB);     // above that the cap holds
    CHECK_EQ(mirror_cap(8 * GiB, -1).bytes, 2048 * MiB);      // exactly a quarter
}

NXTEST(mid_card_gets_a_quarter) {
    CHECK_EQ(mirror_cap(6 * GiB, -1).bytes, 1536 * MiB);
    CHECK_EQ(mirror_cap(4 * GiB, -1).bytes, 1024 * MiB);      // 4 GiB is enough
}

NXTEST(small_or_unknown_card_gets_no_copies) {
    CHECK_EQ(mirror_cap(4 * GiB - 1, -1).bytes, 0ull);
    CHECK_EQ(mirror_cap(2 * GiB, -1).bytes, 0ull);
    CHECK_EQ(mirror_cap(0, -1).bytes, 0ull);
}

NXTEST(explicit_value_wins) {
    CHECK_EQ(mirror_cap(2 * GiB, 512).bytes, 512 * MiB);      // even under 4 GiB
    CHECK_EQ(mirror_cap(24 * GiB, 4096).bytes, 4096 * MiB);   // even over 2048
    CHECK_EQ(mirror_cap(24 * GiB, 0).bytes, 0ull);            // 0 turns the copies off
    CHECK_EQ(mirror_cap(16 * GiB, -1, true).bytes, 0ull);     // integrated GPU: none by default
    CHECK_EQ(mirror_cap(16 * GiB, 1024, true).bytes, 1024 * MiB);   // but an explicit value still wins
}

NXTEST(integrated_title_budget_needs_a_16_gib_heap) {
    // game::Info::pool_mirror_igpu_mb: a title may grant whole-pool copies on a shared-memory GPU, but only on the
    // 32/64 GiB laptop class; an 8/16 GiB APU keeps the "no copies" default, and a discrete card ignores the title budget.
    CHECK_EQ(mirror_cap(32 * GiB, -1, true, 2048).bytes, 2048 * MiB);
    CHECK_EQ(mirror_cap(16 * GiB, -1, true, 2048).bytes, 2048 * MiB);   // 16 GiB is the threshold
    CHECK_EQ(mirror_cap(16 * GiB - 1, -1, true, 2048).bytes, 0ull);     // below it: none
    CHECK_EQ(mirror_cap(32 * GiB, -1, true, 0).bytes, 0ull);            // no title budget: none
    CHECK_EQ(mirror_cap(32 * GiB, -1, false, 2048).bytes, 8192 * MiB);  // a discrete card keeps the quarter-of-VRAM rule
    CHECK_EQ(mirror_cap(32 * GiB, 512, true, 2048).bytes, 512 * MiB);   // an explicit [nvn] pool_mirror_mb still wins
}
