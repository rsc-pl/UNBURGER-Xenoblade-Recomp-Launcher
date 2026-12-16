// SPDX-License-Identifier: GPL-3.0-or-later
// Failure-safe submission transactions: explicit outcome states, pre-admission allocation failures,
// failed submit wake-up and readback suppression, split-submit cancellation, and the isolated
// device-loss diagnostic path. Isolated GPU fixtures run offscreen with validation enabled.
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <memory>
#include <string>
#include <system_error>
#include <thread>
#include <vector>

#include "nvn_cmd.h"
#include "nvn_gpu.h"
#include "nvn_gpu_internal.h"
#include "nvn_transaction.h"
#include "nxrt/config.h"
#include "nxrt/diag.h"
#include "nxrt/gfx.h"
#include "nxrt/win_compat.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_nvn_transaction)

using nxrt::gfx::Device;
using nxrt::gfx::DeviceDesc;
using nxrt::gfx::ValidationStats;
namespace gpu = nxrt::nvn::be::gpu;
namespace fs = std::filesystem;

namespace {

struct Rig {
    std::unique_ptr<Device> dev;
    uint64_t baseline_allocs = 0;
};

bool bring_up(Rig& r, bool validation) {
    DeviceDesc dd;
    dd.validation = validation ? 1 : 0;
    dd.headless = 1;
    std::string err;
    r.dev = Device::create(dd, &err);
    if (!r.dev) {
        std::printf("    device: %s\n", err.c_str());
        return false;
    }
    r.baseline_allocs = r.dev->memory_stats().allocations;
    if (!gpu::init_for_test(*r.dev, nullptr)) {
        std::printf("    back end did not start\n");
        return false;
    }
    return true;
}

void teardown(Rig& r, bool expect_validation) {
    if (!r.dev) return;
    gpu::finish();
    gpu::run_on_render_thread([] { gpu::flush_deferred_destroys(); });
    gpu::shutdown_for_test();
    if (expect_validation) {
        const ValidationStats v = r.dev->validation_stats();
        std::printf("    validation: %llu errors, %llu warnings\n",
                    static_cast<unsigned long long>(v.errors), static_cast<unsigned long long>(v.warnings));
        if (!v.first_error.empty()) std::printf("      first error: %s\n", v.first_error.c_str());
        CHECK_EQ(v.errors, 0ull);
        CHECK_EQ(v.warnings, 0ull);
    }
    CHECK_EQ(r.dev->memory_stats().allocations, r.baseline_allocs);
    r.dev.reset();
}

}  // namespace

NXTEST(coherent_host_import_type_selection) {
    const uint32_t flags[4] = {
        VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT,
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
        VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT,
        VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT | VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
    };
    uint32_t ty = 99;
    bool noncoherent = true;
    CHECK(gpu::select_coherent_host_import_type(0x3u, flags, 4, &ty, &noncoherent));
    CHECK_EQ(ty, 1u);   // first coherent host-visible type wins over the earlier device-local type
    CHECK(!noncoherent);
    CHECK(gpu::select_coherent_host_import_type(0x8u, flags, 4, &ty, &noncoherent));
    CHECK_EQ(ty, 3u);
    CHECK(!gpu::select_coherent_host_import_type(0x4u, flags, 4, &ty, &noncoherent));
    CHECK(noncoherent);   // visible but non-coherent is reported separately
    CHECK(!gpu::select_coherent_host_import_type(0x1u, flags, 4, &ty, &noncoherent));
    CHECK(!noncoherent);
}

NXTEST(host_coherence_diagnostics_and_cpu_gpu_cpu_bytes) {
    gpu::host_coherence_reset_for_test();
    Rig r;
    REQUIRE(bring_up(r, true));
    gpu::run_on_render_thread([] { (void)gpu::dummy_buffer(); });
    {
        const gpu::HostCoherenceStats h = gpu::host_coherence_stats();
        CHECK(h.dummy_flushes >= 1);
        CHECK_EQ(h.dummy_flush_failures, 0ull);
    }
    constexpr size_t kBytes = 8192;
    std::vector<uint8_t> up_data(kBytes), rb_data(kBytes, 0);
    for (size_t i = 0; i < kBytes; ++i) up_data[i] = static_cast<uint8_t>((i * 37 + 11) & 0xff);
    nxrt::gfx::Buffer up, rb;
    const VkBufferUsageFlags up_usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT;
    REQUIRE(r.dev->create_buffer(kBytes, up_usage, nxrt::gfx::MemoryUse::Upload, &up, "coherence upload") == VK_SUCCESS);
    REQUIRE(r.dev->create_buffer(kBytes, VK_BUFFER_USAGE_TRANSFER_DST_BIT, nxrt::gfx::MemoryUse::Readback, &rb, "coherence readback") == VK_SUCCESS);
    std::memcpy(up.mapped, up_data.data(), kBytes);
    r.dev->flush_buffer(up);
    // Two adjacent ranges in one submission: the CPU->GPU visibility and the GPU->CPU invalidation
    // cover both ranges independently.
    gpu::run_frame_sync([&](gpu::Frame& f) {
        VkBufferCopy c0{0, 0, kBytes / 2}, c1{kBytes / 2, kBytes / 2, kBytes / 2};
        vkCmdCopyBuffer(f.cb, up.buffer, rb.buffer, 1, &c0);
        vkCmdCopyBuffer(f.cb, up.buffer, rb.buffer, 1, &c1);
        gpu::memory_barrier(f.cb);
    });
    r.dev->invalidate_buffer(rb);
    if (rb.mapped) std::memcpy(rb_data.data(), rb.mapped, kBytes);
    CHECK_EQ(std::memcmp(up_data.data(), rb_data.data(), kBytes), 0);
    {
        const gpu::HostCoherenceStats h = gpu::host_coherence_stats();
        CHECK_EQ(h.flush_failures, 0ull);
        CHECK_EQ(h.invalidate_failures, 0ull);
        CHECK(h.coherent_buffer_allocs + h.noncoherent_buffer_allocs >= 2);
        std::printf("    coherence: coherent allocs %llu, noncoherent %llu, flush calls %llu, invalidate calls %llu, dummy flush %llu\n",
                    static_cast<unsigned long long>(h.coherent_buffer_allocs), static_cast<unsigned long long>(h.noncoherent_buffer_allocs),
                    static_cast<unsigned long long>(h.flush_calls), static_cast<unsigned long long>(h.invalidate_calls),
                    static_cast<unsigned long long>(h.dummy_flushes));
    }
    r.dev->destroy_buffer(up);
    r.dev->destroy_buffer(rb);
    teardown(r, true);
}

