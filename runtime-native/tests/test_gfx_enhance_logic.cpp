// SPDX-License-Identifier: GPL-3.0-or-later
// Host unit tests for vendor/xc2/src/xc2_gfx_enhance_logic.h (no game data or runtime required).
// Adapted from upstream weile10000/xc2-ns2-recomp v0.4.1 xc2/tests/test_gfx_enhance_logic.cpp
// (tag archive SHA-256 a00c909d5ed59007154d023c371237ee69d2474544a696b4a0f7efb29295a840) to
// the project test framework; the checks include the upstream World LOD, grass, NPC guard,
// live-snapshot/capture-status and preset IO cases.

#include <atomic>
#include <cmath>
#include <cstdint>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <limits>
#include <mutex>
#include <string>
#include <string_view>
#include <thread>

#include "../src/gfx/extras/live_snapshot.h"
#include "../src/gfx/extras/pbr_preset.h"
#include "../vendor/xc2/src/xc2_gfx_enhance_logic.h"
#include "test_framework.h"

NXTEST_GROUP(gfx_enhance_logic)

using namespace xc2::gfx_enhance;

namespace {

bool near(float actual, float expected, float eps) {
    return std::fabs(actual - expected) <= eps;
}

struct Pair {
    int left = 0;
    int right = 0;
};
Pair pair_state;
std::mutex pair_mu;
std::atomic<uint64_t> pair_seq{0};

}  // namespace

NXTEST(defaults_are_stock_no_ops) {
    const Config cfg;
    CHECK(!cfg.draw_distance);
    CHECK(near(effective_lod_mult(cfg), 1.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Named), 1.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Crowd), 1.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Other), 1.0f, 1e-6f));
}

NXTEST(sanitize_bounds_and_nan) {
    Config dirty;
    dirty.lod_dist_mult = std::numeric_limits<float>::quiet_NaN();
    dirty.npc_dist_mult = 0.2f;

    const Config clean = sanitize_config(dirty);
    CHECK(near(clean.lod_dist_mult, 3.0f, 1e-6f));
    CHECK(near(clean.npc_dist_mult, 1.0f, 1e-6f));
}

NXTEST(smart_lod_capping) {
    // Mid-range objects scale up cleanly until 360 m cap when smart_cap is on.
    CHECK(near(scale_map_lod_dist(57.0f, 5.0f, true), 285.0f, 1e-4f));
    CHECK(near(scale_map_lod_dist(150.0f, 5.0f, true), 360.0f, 1e-4f));
    CHECK(near(scale_map_lod_dist(150.0f, 5.0f, false), 750.0f, 1e-4f));

    // Already >360 m horizon chunks stay unshrunk at their vanilla distance under smart_cap.
    CHECK(near(scale_map_lod_dist(600.0f, 5.0f, true), 600.0f, 1e-4f));

    // Zero, negative, and 1e15 sentinel distances never distort.
    CHECK(near(scale_map_lod_dist(0.0f, 5.0f, true), 0.0f, 1e-6f));
    CHECK(near(scale_map_lod_dist(-10.0f, 5.0f, true), -10.0f, 1e-6f));
    CHECK(near(scale_map_lod_dist(1e20f, 5.0f, true), 1e20f, 1e14f));

    // BVH squared cap (360^2 = 129600).
    CHECK(near(scale_map_lod_dist_sq(10000.0f, 5.0f, true), 129600.0f, 1e-2f));
    CHECK(near(scale_map_lod_dist_sq(200000.0f, 5.0f, true), 200000.0f, 1e-2f));
}

NXTEST(grass_scaling) {
    CHECK(near(compute_grass_ring_inner(180.0f, 3.0f), 90.0f, 1e-4f));
    CHECK(near(compute_grass_ring_inner(100.0f, 3.0f), 75.0f, 1e-4f));
    CHECK(near(compute_grass_ring_inner(300.0f, 6.0f), 150.0f, 1e-4f));

    CHECK(near(combined_grass_dist_scale(false, 2.5f, false, 3.0f), 1.0f, 1e-6f));
    CHECK(near(combined_grass_dist_scale(true, 0.7f, false, 3.0f), 0.7f, 1e-6f));
    CHECK(near(combined_grass_dist_scale(false, 1.6f, true, 2.5f), 2.5f, 1e-6f));
    CHECK(near(combined_grass_dist_scale(true, 1.6f, true, 2.5f), 2.5f, 1e-6f));
    CHECK(near(combined_grass_dist_scale(true, 3.2f, true, 2.0f), 3.2f, 1e-6f));
    CHECK(near(combined_grass_dist_scale(false, 1.6f, true, std::numeric_limits<float>::quiet_NaN()), 2.0f, 1e-6f));
}

NXTEST(npc_classification_and_pool_guard) {
    CHECK_EQ(static_cast<int>(classify_npc_pop_rva(0x67ea20ULL)), static_cast<int>(NpcPopKind::Named));
    CHECK_EQ(static_cast<int>(classify_npc_pop_rva(0x67edd8ULL)), static_cast<int>(NpcPopKind::Named));
    CHECK_EQ(static_cast<int>(classify_npc_pop_rva(0x687d28ULL)), static_cast<int>(NpcPopKind::Crowd));
    CHECK_EQ(static_cast<int>(classify_npc_pop_rva(0x687f58ULL)), static_cast<int>(NpcPopKind::Crowd));
    CHECK_EQ(static_cast<int>(classify_npc_pop_rva(0x6a1454ULL)), static_cast<int>(NpcPopKind::Other));

    Config cfg;
    cfg.draw_distance = true;
    // Default npc_dist_mult is stock 1.0x so enabling draw_distance never starves quest NPCs, UMs, or enemy waves.
    CHECK(near(cfg.npc_dist_mult, 1.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Named), 1.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Crowd), 1.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Other), 1.0f, 1e-6f));

    // Explicit opt-in npc_dist_mult with npc_pool_guard protects field entities/enemies (1.0x) and caps crowd (1.25x).
    cfg.npc_dist_mult = 4.0f;
    cfg.npc_pool_guard = true;

    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Named), 4.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Crowd), 1.25f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Other), 1.0f, 1e-6f));

    cfg.npc_pool_guard = false;
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Crowd), 4.0f, 1e-6f));
    CHECK(near(effective_npc_mult(cfg, NpcPopKind::Other), 4.0f, 1e-6f));
}

NXTEST(snapshot_and_gpu_gates) {
    using namespace nxrt::extras;
    std::atomic<bool> failed{false};
    auto write = [] {
        for (int i = 0; i < 10000; ++i) {
            std::lock_guard lock(pair_mu);
            ++pair_state.left;
            ++pair_state.right;
            pair_seq.fetch_add(1, std::memory_order_release);
        }
    };
    auto read = [&] {
        for (int i = 0; i < 20000; ++i) {
            auto copy = live_snapshot<pair_state, pair_mu, pair_seq>();
            if (copy.left != copy.right) failed = true;
        }
    };
    std::thread a(write), b(write), c(read), d(read);
    a.join();
    b.join();
    c.join();
    d.join();
    CHECK(!failed && pair_state.left == 20000);

    CaptureStatus capture;
    CHECK(capture.begin());
    CHECK(!capture.valid && !capture.begin());
    capture = {};
    CHECK(capture.begin());
    capture.valid = true;
    capture = {};
    CHECK(!capture.valid && !capture.attempted);
    PendingReadback pending{77};
    for (int i = 0; i < 12; ++i) CHECK(!pending.retire(76));
    CHECK(pending.retire(77));
    CHECK(!pending.retire(78));
}

NXTEST(preset_io) {
    using namespace nxrt::extras;
    namespace fs = std::filesystem;
    const fs::path dir = fs::current_path() / "preset-fixture";
    std::error_code cleanup_ec;
    fs::remove_all(dir, cleanup_ec);
    const auto path = dir / "test.json";
    PbrLookDevLive src{}, dst{};
    src.enabled = true;
    dst.enabled = false;
    src.gtao_strength = 1.25f;
    bool portable = false;
    CHECK(write_preset_file(path, src, true));
    CHECK(read_preset_file(path, dst, &portable));
    CHECK(portable && !dst.enabled && dst.gtao_strength == 1.25f);
    CHECK(write_preset_file(path, src));
    CHECK(read_preset_file(path, dst, &portable));
    CHECK(!portable && dst.enabled);
    std::ifstream in(path);
    std::string text((std::istreambuf_iterator<char>(in)), {});
    in.close();
    dst.enabled = false;
    CHECK(!parse_preset(text.substr(0, text.size() / 2), dst));
    CHECK(!parse_preset("{\"enabled\":true}", dst));
    CHECK(!parse_preset("{\"enabled\":false," + text.substr(1), dst));
    auto pos = text.find("1.25");
    CHECK(pos != text.npos);
    if (pos != text.npos) {
        for (auto bad : {"null", "true", "1e999", "nan", "99", "01", "1.", "\"1\""}) {
            auto corrupt = text;
            corrupt.replace(pos, 4, bad);
            CHECK(!parse_preset(corrupt, dst));
        }
    }
    CHECK(!dst.enabled);
    if (fs::create_directory(dir / "test.json.tmp")) {
        CHECK(!write_preset_file(path, dst));
        CHECK(read_preset_file(path, dst) && dst.enabled);
        fs::remove(dir / "test.json.tmp");
    }
    fs::create_directory(dir / "occupied");
    CHECK(!write_preset_file(dir / "occupied", src));
    CHECK(fs::is_directory(dir / "occupied"));
    fs::remove_all(dir, cleanup_ec);
}
