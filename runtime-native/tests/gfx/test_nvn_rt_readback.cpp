// SPDX-License-Identifier: GPL-3.0-or-later
// CPU-readable colour render targets (Morpheus parity, src/gfx/nvn/nvn_replay.cpp): a target the game made readable (no
// COMPRESSIBLE flag, in a CPU-visible pool) is copied back into its guest block-linear storage when the submission ends, so the
// game can read the texels out of pool memory without nvnTextureReadTexels. A compressed target stays GPU-only. These cases
// build the same device/pool/texture/command buffer a game builds and inspect the pool bytes after nvnQueueFinish.
#include <cmath>
#include <cstring>
#include <vector>

#include "nvn_app.h"

#include "nvn_core.h"
#include "nvn_texture_layout.h"
#include "tegra_tiling.h"
#include "test_framework.h"
NXTEST_GROUP(gfx_nvn_rt_readback)

using namespace nvnapp;
using namespace nxrt::nvn;

namespace {

// Clears the whole target to `colour` and waits until the submission has retired (the readback runs on that retirement).
bool clear_and_wait(App& app, Tex& rt, const float colour[4]) {
    auto cb = app.make_cmdbuf();
    if (!cb) return false;
    NVNtexture* targets[] = {rt.obj.get()};
    NVNcommandBuffer* c = cb->obj.get();
    app.api.nvnCommandBufferBeginRecording(c);
    app.api.nvnCommandBufferSetRenderTargets(c, 1, targets, nullptr, nullptr, nullptr);
    app.api.nvnCommandBufferSetViewport(c, 0, 0, rt.width, rt.height);
    app.api.nvnCommandBufferSetScissor(c, 0, 0, rt.width, rt.height);
    app.api.nvnCommandBufferClearColor(c, 0, colour, NVN_CLEAR_COLOR_MASK_RGBA);
    app.end_and_submit(*cb);
    app.finish();
    return true;
}

}  // namespace

NXTEST(readable_render_target_is_tiled_back_into_guest_memory) {
    App app;
    App::Opts o;
    o.width = 64;
    o.height = 48;
    REQUIRE(app.init(o));
    // Flags 0: not COMPRESSIBLE, not LINEAR. The pool is CPU_UNCACHED | GPU_CACHED (no CPU_NO_ACCESS), so this is exactly the
    // shape of the XC3 save-screen picture: block-linear RGBA8, small enough to be read back (< 4 MiB).
    auto rt = app.make_texture_2d(NVN_FORMAT_RGBA8, 64, 48, 0);
    REQUIRE(rt != nullptr);
    const float colour[4] = {0.25f, 0.5f, 0.75f, 1.0f};
    REQUIRE(clear_and_wait(app, *rt, colour));

    be::Texture* t = be::host_of<be::Texture>(rt->obj.get());
    REQUIRE(t != nullptr);
    REQUIRE(t->mem != nullptr);
    const be::TexLayout L = be::compute_texture_layout(t->b);
    REQUIRE(L.valid);
    REQUIRE(L.block_linear);
    REQUIRE(L.levels >= 1);
    const tegra::LevelLayout& lv0 = L.layout.levels[0];
    std::printf("    guest %ux%u, storage %llu B, level 0 %ux%u (row stride %llu, tiled offset %llu)\n", t->b.width, t->b.height,
                static_cast<unsigned long long>(t->storage_size), lv0.width, lv0.height,
                static_cast<unsigned long long>(lv0.linear_row_stride), static_cast<unsigned long long>(lv0.tiled_offset));

    // Untile what reached the pool (not the Vulkan image): this is what the game would read.
    std::vector<uint8_t> linear(static_cast<size_t>(L.layout.linear_size), 0xcd);
    tegra::untile_level(L.desc, lv0, rt->memory() + lv0.tiled_offset, linear.data() + lv0.linear_offset);
    size_t wrong = 0;
    for (uint32_t y = 0; y < lv0.height; ++y) {
        for (uint32_t x = 0; x < lv0.width; ++x) {
            const uint8_t* p = linear.data() + lv0.linear_offset + static_cast<size_t>(y) * lv0.linear_row_stride + static_cast<size_t>(x) * 4;
            if (std::abs(static_cast<int>(p[0]) - 64) > 1 || std::abs(static_cast<int>(p[1]) - 128) > 1 ||
                std::abs(static_cast<int>(p[2]) - 191) > 1 || p[3] != 255)
                ++wrong;
        }
    }
    if (wrong) std::printf("    first texel %u %u %u %u, %zu of %u wrong\n", linear[lv0.linear_offset], linear[lv0.linear_offset + 1],
                           linear[lv0.linear_offset + 2], linear[lv0.linear_offset + 3], wrong, lv0.width * lv0.height);
    CHECK_EQ(wrong, 0u);
    const auto v = app.validation();
    std::printf("    validation: %llu errors %s\n", static_cast<unsigned long long>(v.errors), v.first_error.c_str());
    CHECK_EQ(v.errors, 0ull);
    app.shutdown();
}

NXTEST(compressible_render_target_is_not_read_back) {
    App app;
    App::Opts o;
    o.width = 64;
    o.height = 48;
    REQUIRE(app.init(o));
    // The console cannot let the CPU read a compressed target, so a game that does not ask to read one keeps it GPU-only: no copy.
    auto rt = app.make_texture_2d(NVN_FORMAT_RGBA8, 64, 48, NVN_TEXTURE_FLAGS_COMPRESSIBLE);
    REQUIRE(rt != nullptr);
    std::memset(rt->memory(), 0, static_cast<size_t>(rt->size));
    const float colour[4] = {1.0f, 0.0f, 0.0f, 1.0f};
    REQUIRE(clear_and_wait(app, *rt, colour));

    size_t nonzero = 0;
    const uint8_t* p = rt->memory();
    for (size_t i = 0; i < static_cast<size_t>(rt->size); ++i)
        if (p[i] != 0) ++nonzero;
    std::printf("    guest bytes written: %zu of %zu (expected 0)\n", nonzero, static_cast<size_t>(rt->size));
    CHECK_EQ(nonzero, 0u);
    app.shutdown();
}
