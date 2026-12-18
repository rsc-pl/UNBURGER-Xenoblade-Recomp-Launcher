// SPDX-License-Identifier: GPL-3.0-or-later
// [nvn] mirror_capture / present_ahead defaults: the capture needs the pool copies, and the one-frame lead follows the capture
// and the GPU vendor (nvn_pool_policy.h, nvn_gpu_pool.cpp, nvn_gpu.cpp).
#include <cstdint>

#include "nvn_mirror_cap.h"
#include "nvn_pool_policy.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_nvn_capture_defaults)

using nxrt::nvn::kCaptureMinBudget;
namespace gpu = nxrt::nvn::be::gpu;

namespace {
constexpr uint64_t MiB = 1ull << 20;
}

NXTEST(capture_auto_needs_a_whole_pool_budget) {
    CHECK(!gpu::capture_auto_on(true, kCaptureMinBudget - MiB));
    CHECK(gpu::capture_auto_on(true, kCaptureMinBudget));
    CHECK(!gpu::capture_auto_on(true, 0));
}

// Regression: [nvn] pool_mirror = off leaves no copy to capture into, so mirror_capture = auto resolves off whatever the card's
// budget is. Before the gate, the capture stayed on and present_ahead/acquire_wait/snapshot_instances took the capture path
// while the replay read live guest memory.
NXTEST(pool_mirror_off_turns_the_capture_auto_off) {
    CHECK(!gpu::capture_auto_on(false, kCaptureMinBudget));
    CHECK(!gpu::capture_auto_on(false, 8ull << 30));
}

NXTEST(present_ahead_auto_follows_the_capture) {
    CHECK_EQ(gpu::present_ahead_auto(false, gpu::kVendorNvidia, false), 0);
    CHECK_EQ(gpu::present_ahead_auto(true, gpu::kVendorNvidia, false), 1);
    CHECK_EQ(gpu::present_ahead_auto(true, 0x1002u, false), 1);   // AMD: the default title rule is unchanged
}

NXTEST(present_ahead_auto_nvidia_only_title_waits_on_other_vendors) {
    CHECK_EQ(gpu::present_ahead_auto(true, gpu::kVendorNvidia, true), 1);
    CHECK_EQ(gpu::present_ahead_auto(true, 0x1002u, true), 0);      // AMD
    CHECK_EQ(gpu::present_ahead_auto(true, 0x8086u, true), 0);      // Intel
}
