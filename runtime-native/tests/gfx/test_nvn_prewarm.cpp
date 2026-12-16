// SPDX-License-Identifier: GPL-3.0-or-later
// Pipeline prewarm end to end (src/gfx/nvn/nvn_prewarm.cpp): the key file is written by a first run and read back by a second one,
// whose draw takes the pipeline that a worker built ahead; a disabled prewarm writes nothing; a key file of another layout is
// ignored; the pipeline cache is written while the process is still running. The scene is the triangle of
// test_nvn_scene_triangle (two real translated shaders, skipped when work/shader_cache is not on this machine).
#include <chrono>
#include <cstddef>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <sstream>
#include <string>
#include <system_error>
#include <thread>
#include <vector>

#include "nvn_app.h"
#include "nvn_gpu.h"
#include "nvn_keyfile.h"
#include "nvn_pipeline.h"
#include "nxrt/config.h"
NXTEST_GROUP(gfx_nvn_prewarm)

using namespace nvnapp;
namespace fs = std::filesystem;
namespace be = nxrt::nvn::be;
namespace gpu = nxrt::nvn::be::gpu;
using namespace std::chrono_literals;

namespace {

struct Rgba { int r, g, b, a; };
Rgba at(const std::vector<uint8_t>& px, uint32_t w, uint32_t x, uint32_t y) {
    const uint8_t* p = &px[(static_cast<size_t>(y) * w + x) * 4];
    return {p[0], p[1], p[2], p[3]};
}

// A folder for the key and cache files, removed when the case ends (the App of the case is torn down first: declare it after).
struct TempDir {
    fs::path path;
    TempDir() {
        const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
        path = fs::temp_directory_path() / ("nxrt_gfx_prewarm_" + std::to_string(GetCurrentProcessId()) + "_" + std::to_string(stamp));
        std::error_code ec;
        fs::create_directories(path, ec);
    }
    ~TempDir() {
        std::error_code ec;
        fs::remove_all(path, ec);
    }
};

// Points the [nvn] prewarm settings at the given files for one case. Restores the defaults when the case ends, on any return.
struct PrewarmConfig {
    std::string keys, cache;
    PrewarmConfig(const fs::path& k, const fs::path& c)
        : keys(nxrt::config_get_str("nvn", "pipeline_keys", "pipeline_keys.bin")),
          cache(nxrt::config_get_str("nvn", "pipeline_cache", "pipeline_cache.bin")) {
        const std::string ks = k.string(), cs = c.string();
        nxrt::config_set("nvn", "pipeline_keys", ks.c_str());
        nxrt::config_set("nvn", "pipeline_cache", cs.c_str());
        nxrt::config_set("nvn", "prewarm", "1");
    }
    ~PrewarmConfig() {
        nxrt::config_set("nvn", "pipeline_keys", keys.c_str());
        nxrt::config_set("nvn", "pipeline_cache", cache.c_str());
        nxrt::config_set("nvn", "prewarm", "1");
    }
};

// The prewarm counters are process-wide and prewarm_shutdown does not reset them, so a case reads what changed while it ran.
// `loaded` is assigned by the key file load (not counted), so it is returned as it stands.
gpu::PrewarmStats since(const gpu::PrewarmStats& from) {
    gpu::PrewarmStats d = gpu::prewarm_stats();
    d.recorded -= from.recorded;
    d.queued -= from.queued;
    d.built -= from.built;
    d.taken -= from.taken;
    d.waited -= from.waited;
    d.claimed -= from.claimed;
    d.failed -= from.failed;
    d.missing -= from.missing;
    d.wait_ms -= from.wait_ms;
    d.compute_recorded -= from.compute_recorded;
    d.compute_queued -= from.compute_queued;
    d.compute_built -= from.compute_built;
    d.compute_taken -= from.compute_taken;
    d.compute_waited -= from.compute_waited;
    d.compute_claimed -= from.compute_claimed;
    d.compute_failed -= from.compute_failed;
    d.compute_missing -= from.compute_missing;
    d.compute_wait_ms -= from.compute_wait_ms;
    return d;
}

// Waits (up to 6 s) until every queued record of the case has been built, skipped as unknown or failed.
void wait_until_settled(const gpu::PrewarmStats& from) {
    const auto t0 = std::chrono::steady_clock::now();
    for (;;) {
        const gpu::PrewarmStats now = since(from);
        if (now.built + now.missing + now.failed >= now.queued) return;
        if (std::chrono::steady_clock::now() - t0 > 6s) return;
        std::this_thread::sleep_for(10ms);
    }
}

void print_stats(const char* what, const gpu::PrewarmStats& s) {
    std::printf("    %s: recorded %llu, loaded %llu, queued %llu, built %llu, taken %llu (waited %llu, %.1f ms), claimed %llu\n", what,
                static_cast<unsigned long long>(s.recorded), static_cast<unsigned long long>(s.loaded), static_cast<unsigned long long>(s.queued),
                static_cast<unsigned long long>(s.built), static_cast<unsigned long long>(s.taken), static_cast<unsigned long long>(s.waited), s.wait_ms,
                static_cast<unsigned long long>(s.claimed));
}

// The pixel checks of test_nvn_scene_triangle.
void check_triangle(const std::vector<uint8_t>& px) {
    const Rgba inside = at(px, 64, 32, 28), above = at(px, 64, 32, 6), below = at(px, 64, 32, 42), left = at(px, 64, 8, 28);
    std::printf("    inside %d %d %d, above apex %d %d %d, below base %d %d %d, far left %d %d %d\n", inside.r, inside.g, inside.b, above.r, above.g, above.b,
                below.r, below.g, below.b, left.r, left.g, left.b);
    CHECK(inside.r == 255 && inside.g == 0 && inside.b == 255);
    CHECK(above.r == 0 && above.g == 0 && above.b == 0);
    CHECK(below.r == 0 && below.g == 0 && below.b == 0);
    CHECK(left.r == 0 && left.g == 0 && left.b == 0);
    size_t magenta = 0;
    for (size_t i = 0; i < px.size(); i += 4)
        if (px[i] == 255 && px[i + 1] == 0 && px[i + 2] == 255) ++magenta;
    std::printf("    magenta pixels %zu (base 32 px x height 24 px / 2 = 384)\n", magenta);
    CHECK(magenta > 360 && magenta < 410);
}

// Waits (up to 6 s) until the prewarm workers have built every pipeline that the program's SetShaders queued (counted from `from`,
// the counters taken just before make_program). The draw then takes them instead of racing the workers for them.
void wait_for_queued_builds(const gpu::PrewarmStats& from) {
    const auto t0 = std::chrono::steady_clock::now();
    for (;;) {
        const gpu::PrewarmStats now = gpu::prewarm_stats();
        if (now.built - from.built >= now.queued - from.queued) return;
        if (std::chrono::steady_clock::now() - t0 > 6s) return;     // the checks after the draw say what happened
        std::this_thread::sleep_for(10ms);
    }
}

// The triangle of test_nvn_scene_triangle on `app`: program, vertex data, one draw, frame captured. False when a setup step fails.
bool draw_triangle(App& app, std::vector<uint8_t>* px) {
    App::ShaderBlob vs, fsh;
    if (!App::load_shader("a656883b0cdb8ebc", &vs)) return false;   // vertex: gl_Position.xyz = attribute 0
    if (!App::load_shader("062cfa5657f5388d", &fsh)) return false;  // fragment: colour (1, 0, 1, 1)
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    auto prog = app.make_program({&vs, &fsh});
    if (!prog) return false;
    wait_for_queued_builds(before);

    const float verts[] = {-0.5f, -0.5f, 0.0f, 0.5f, -0.5f, 0.0f, 0.0f, 0.5f, 0.0f};
    App::Buf vb = app.make_buffer(sizeof verts, verts);

    auto cb = app.make_cmdbuf();
    if (!cb) return false;
    NVNcommandBuffer* c = cb->obj.get();
    auto& api = app.api;
    const int idx = app.acquire();
    NVNtexture* targets[] = {app.window_textures[idx]->obj.get()};
    api.nvnCommandBufferBeginRecording(c);
    api.nvnCommandBufferSetRenderTargets(c, 1, targets, nullptr, nullptr, nullptr);
    api.nvnCommandBufferSetViewport(c, 0, 0, 64, 48);
    api.nvnCommandBufferSetScissor(c, 0, 0, 64, 48);
    const float black[4] = {0, 0, 0, 1};
    api.nvnCommandBufferClearColor(c, 0, black, NVN_CLEAR_COLOR_MASK_RGBA);

    NVNblendState bs;       api.nvnBlendStateSetDefaults(&bs);
    NVNcolorState cs;       api.nvnColorStateSetDefaults(&cs);
    NVNchannelMaskState ms; api.nvnChannelMaskStateSetDefaults(&ms);
    NVNpolygonState ps;     api.nvnPolygonStateSetDefaults(&ps);
    NVNdepthStencilState ds; api.nvnDepthStencilStateSetDefaults(&ds);
    NVNmultisampleState mss; api.nvnMultisampleStateSetDefaults(&mss);
    api.nvnCommandBufferBindBlendState(c, &bs);
    api.nvnCommandBufferBindColorState(c, &cs);
    api.nvnCommandBufferBindChannelMaskState(c, &ms);
    api.nvnCommandBufferBindPolygonState(c, &ps);
    api.nvnCommandBufferBindDepthStencilState(c, &ds);
    api.nvnCommandBufferBindMultisampleState(c, &mss);

    NVNvertexAttribState attr;
    api.nvnVertexAttribStateSetDefaults(&attr);
    api.nvnVertexAttribStateSetFormat(&attr, NVN_FORMAT_RGB32F, 0);
    api.nvnVertexAttribStateSetStreamIndex(&attr, 0);
    NVNvertexStreamState stream;
    api.nvnVertexStreamStateSetDefaults(&stream);
    api.nvnVertexStreamStateSetStride(&stream, 12);
    api.nvnCommandBufferBindVertexAttribState(c, 1, &attr);
    api.nvnCommandBufferBindVertexStreamState(c, 1, &stream);
    api.nvnCommandBufferBindVertexBuffer(c, 0, vb.address, vb.size);
    api.nvnCommandBufferBindProgram(c, prog.get(), NVN_SHADER_STAGE_VERTEX_BIT | NVN_SHADER_STAGE_FRAGMENT_BIT);
    api.nvnCommandBufferDrawArrays(c, NVN_DRAW_PRIMITIVE_TRIANGLES, 0, 3);
    app.end_and_submit(*cb);

    return app.present_and_capture(idx, px);
}

uintmax_t file_bytes(const fs::path& p, bool* exists) {
    std::error_code ec;
    const bool e = fs::exists(p, ec);
    if (exists) *exists = e;
    const uintmax_t n = e ? fs::file_size(p, ec) : 0;
    return ec ? 0 : n;
}

}  // namespace

// Run 1 records the triangle's pipeline into the key file; run 2 loads it, its SetShaders queues the pipeline on a worker and its draw
// takes the finished one.
NXTEST(key_file_written_and_reloaded) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    App::Opts o;
    o.width = 64;
    o.height = 48;

    {
        App app;
        REQUIRE(app.init(o));
        std::vector<uint8_t> px;
        REQUIRE(draw_triangle(app, &px));
        check_triangle(px);
        const auto v = app.validation();
        CHECK_EQ(v.errors, 0ull);
        app.shutdown();
    }
    bool exists = false;
    const uintmax_t keys_bytes = file_bytes(keys, &exists);
    std::printf("    run 1: key file %llu bytes\n", static_cast<unsigned long long>(keys_bytes));
    CHECK(exists);
    CHECK(keys_bytes > 16);

    {
        const gpu::PrewarmStats before = gpu::prewarm_stats();
        App app;
        REQUIRE(app.init(o));
        gpu::prewarm_init();
        wait_until_settled(before);               // build the recorded pipeline before SetShaders, so coverage cannot come from a queued job
        std::vector<uint8_t> px;
        REQUIRE(draw_triangle(app, &px));
        check_triangle(px);
        const auto v = app.validation();
        CHECK_EQ(v.errors, 0ull);
        const gpu::PrewarmStats now = gpu::prewarm_stats();
        const gpu::PrewarmStats d = since(before);
        print_stats("run 2 (counters since its start)", d);
        CHECK(now.loaded >= 1);
        CHECK(d.queued >= 1);
        CHECK(d.built >= 1);
        CHECK(d.taken >= 1);
        CHECK(d.claimed + d.taken >= d.queued);
        CHECK_EQ(d.recorded, 0ull);
        // The key file covers this program: once its whole pipeline is built, SetShaders must not speculate its shader
        // parts again. The old promotion-count test queued them here because a finished job has no promotion to report.
        if (gpu::gpl_active()) {
            const gpu::GplStats g = gpu::gpl_stats();
            std::printf("    run 2: programs set %llu, covered %llu, new %llu, part jobs %llu\n",
                        static_cast<unsigned long long>(g.prog_set), static_cast<unsigned long long>(g.prog_covered),
                        static_cast<unsigned long long>(g.prog_new), static_cast<unsigned long long>(g.jobs));
            CHECK(g.prog_set >= 1);
            CHECK(g.prog_covered >= 1);
            CHECK_EQ(g.jobs, 0ull);
        }
        app.shutdown();
    }
}

// With [nvn] prewarm = 0 the scene renders as usual, nothing is recorded and no key file is made.
NXTEST(disabled_by_config) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);            // ends with prewarm = 1
    nxrt::config_set("nvn", "prewarm", "0");
    App::Opts o;
    o.width = 64;
    o.height = 48;

    App app;
    REQUIRE(app.init(o));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    std::vector<uint8_t> px;
    REQUIRE(draw_triangle(app, &px));
    check_triangle(px);
    const auto v = app.validation();
    CHECK_EQ(v.errors, 0ull);
    const gpu::PrewarmStats now = gpu::prewarm_stats();
    const gpu::PrewarmStats d = since(before);
    print_stats("disabled (counters since its start)", d);
    CHECK_EQ(d.recorded, 0ull);
    CHECK_EQ(d.queued, 0ull);
    CHECK_EQ(d.built, 0ull);
    CHECK_EQ(d.taken, 0ull);
    CHECK_EQ(d.waited, 0ull);
    CHECK_EQ(d.claimed, 0ull);
    CHECK(d.wait_ms == 0.0);
    CHECK(now.loaded == before.loaded);       // no key file is read either
    bool exists = true;
    file_bytes(keys, &exists);
    CHECK(!exists);
    app.shutdown();
}

// A key file of another record layout (the magic, then size 7 and 0) is ignored: the scene renders and nothing is loaded from it.
NXTEST(key_file_with_wrong_layout_is_ignored) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    {
        std::ofstream f(keys, std::ios::binary);
        const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '1'};
        const uint32_t size = 7, pad = 0;
        f.write(magic, 8);
        f.write(reinterpret_cast<const char*>(&size), 4);
        f.write(reinterpret_cast<const char*>(&pad), 4);
    }
    App::Opts o;
    o.width = 64;
    o.height = 48;

    App app;
    REQUIRE(app.init(o));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    std::vector<uint8_t> px;
    REQUIRE(draw_triangle(app, &px));
    check_triangle(px);
    const auto v = app.validation();
    CHECK_EQ(v.errors, 0ull);
    const gpu::PrewarmStats now = gpu::prewarm_stats();
    print_stats("wrong layout (counters since its start)", since(before));
    CHECK(now.loaded == before.loaded);       // the file was not read: nothing loaded from it
    app.shutdown();
}

// The pipeline cache is written by the saver thread while the process runs (it wakes every 2 s and saves when a pipeline is new).
NXTEST(cache_saved_while_running) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    App::Opts o;
    o.width = 64;
    o.height = 48;

    App app;
    REQUIRE(app.init(o));
    std::vector<uint8_t> px;
    REQUIRE(draw_triangle(app, &px));
    check_triangle(px);

    // Still running: the app is not shut down while the file is awaited.
    const auto t0 = std::chrono::steady_clock::now();
    bool appeared = false;
    uintmax_t size = 0;
    for (int i = 0; i <= 60 && !appeared; ++i) {
        std::error_code ec;
        const uintmax_t n = fs::file_size(cache, ec);
        if (!ec && n > 0) {
            appeared = true;
            size = n;
            break;
        }
        std::this_thread::sleep_for(100ms);
    }
    const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    std::printf("    pipeline cache %s after %.0f ms, %llu bytes\n", appeared ? "appeared" : "did not appear", ms, static_cast<unsigned long long>(size));
    CHECK(appeared);
    CHECK(size > 0);
    app.shutdown();
}

// should_save_pipeline_cache policy (#49 Intel igvk64 vkGetPipelineCacheData guard).
NXTEST(pipeline_cache_save_policy) {
    CHECK(!gpu::should_save_pipeline_cache("auto", 0x8086u));
    CHECK(!gpu::should_save_pipeline_cache("", 0x8086u));
    CHECK(gpu::should_save_pipeline_cache("auto", 0x1002u));
    CHECK(gpu::should_save_pipeline_cache("auto", 0x10DEu));
    CHECK(gpu::should_save_pipeline_cache("true", 0x8086u));
    CHECK(gpu::should_save_pipeline_cache("1", 0x8086u));
    CHECK(!gpu::should_save_pipeline_cache("false", 0x1002u));
    CHECK(!gpu::should_save_pipeline_cache("0", 0x10DEu));
}

// Runtime GPL cache handle is distinct from the persisted cache handle, and [nvn] pipeline_cache_save = 0 skips disk writes on real Vulkan.
NXTEST(cache_handles_separated_and_opt_out_respected) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    struct SaveCfg {
        std::string prev;
        explicit SaveCfg(const char* v) : prev(nxrt::config_get_str("nvn", "pipeline_cache_save", "auto")) {
            nxrt::config_set("nvn", "pipeline_cache_save", v);
        }
        ~SaveCfg() { nxrt::config_set("nvn", "pipeline_cache_save", prev.c_str()); }
    };

    {
        SaveCfg sc("0");
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        VkPipelineCache persisted = gpu::pipeline_cache_handle();
        VkPipelineCache gpl = gpu::pipeline_library_cache_handle();
        CHECK(persisted != VK_NULL_HANDLE);
        CHECK(gpl != VK_NULL_HANDLE);
        CHECK(persisted != gpl);
        gpu::note_pipeline_created(5.0, "test-gpl", false);
        CHECK(!gpu::pipeline_cache_dirty());
        gpu::note_pipeline_created(5.0, "test-whole", true);
        CHECK(!gpu::pipeline_cache_dirty());   // opted out by pipeline_cache_save = 0
        gpu::pipeline_cache_save();
        app.shutdown();
        std::error_code ec;
        CHECK(!fs::exists(cache, ec));
    }

    {
        SaveCfg sc("1");
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        CHECK(gpu::pipeline_cache_handle() != VK_NULL_HANDLE);
        gpu::note_pipeline_created(5.0, "test-gpl", false);
        CHECK(!gpu::pipeline_cache_dirty());   // non-persisted GPL part does not dirty disk cache
        gpu::note_pipeline_created(5.0, "test-whole", true);
        CHECK(gpu::pipeline_cache_dirty());
        gpu::pipeline_cache_save();
        CHECK(!gpu::pipeline_cache_dirty());
        app.shutdown();
        std::error_code ec;
        CHECK(fs::exists(cache, ec));
        CHECK(fs::file_size(cache, ec) > 0);
    }
}

namespace {
// One fixed-size pipeline_keys.bin record (magic NXPKEYS2, rest size 280): the three stage code hashes, the fragment usampler
// mask and the key bytes after the stage pointers. The record layout is the one nvn_prewarm.cpp reads.
void write_key_record(std::ofstream& f, uint64_t h0, uint64_t h1, uint64_t h2, uint64_t uint_samplers, uint8_t marker, bool xfb,
                      uint8_t sdr_tone_map = 0) {
    constexpr size_t rest_bytes = offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*);
    struct Rec { uint64_t h[3]; uint64_t uint_samplers; uint8_t rest[rest_bytes]; };
    Rec r{};
    r.h[0] = h0;
    r.h[1] = h1;
    r.h[2] = h2;
    r.uint_samplers = uint_samplers;
    r.rest[0] = marker;
    if (xfb) r.rest[offsetof(gpu::GraphicsKey, xfb) - 3 * sizeof(void*)] = 1;
    r.rest[offsetof(gpu::GraphicsKey, sdr_tone_map) - 3 * sizeof(void*)] = sdr_tone_map;
    f.write(reinterpret_cast<const char*>(&r), sizeof r);
}

// A key file with one compute record: h[0] is the compute code hash, h[2] the compute marker.
bool write_compute_key_file(const fs::path& p, uint64_t hash) {
    std::ofstream f(p, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    constexpr size_t rest_bytes = offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*);
    const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
    const uint32_t size = static_cast<uint32_t>(rest_bytes);
    f.write(magic, 8);
    const char sz[4] = {static_cast<char>(size), static_cast<char>(size >> 8), static_cast<char>(size >> 16), static_cast<char>(size >> 24)};
    f.write(sz, 4);
    const char zero[4] = {0, 0, 0, 0};
    f.write(zero, 4);   // padding
    struct Rec { uint64_t h[3]; uint64_t uint_samplers; uint8_t rest[rest_bytes]; };
    Rec r{};
    r.h[0] = hash;
    r.h[2] = gpu::keyfile::kComputeKind;
    f.write(reinterpret_cast<const char*>(&r), sizeof r);
    return static_cast<bool>(f);
}

std::string hex16(uint64_t h) {
    char b[20];
    std::snprintf(b, sizeof b, "%016llx", static_cast<unsigned long long>(h));
    return b;
}

// The smallest compute shader with a .spv in the cache: one pipeline build, not a 24 s menu shader.
bool small_compute_hash(uint64_t* hash) {
    std::ifstream f(shader_cache_dir() + "/results.tsv");
    if (!f) return false;
    std::string line;
    std::getline(f, line);
    bool found = false;
    uintmax_t best = ~uintmax_t(0);
    while (std::getline(f, line)) {
        if (!line.empty() && line.back() == '\r') line.pop_back();
        std::vector<std::string> cols;
        std::string c;
        std::stringstream ss(line);
        while (std::getline(ss, c, '\t')) cols.push_back(c);
        if (cols.size() < 3 || cols[0].size() != 16 || cols[2] != "compute") continue;
        std::error_code ec;
        const uintmax_t size = fs::file_size(fs::path(shader_cache_dir()) / (cols[0] + ".spv"), ec);
        if (ec || size >= best || size > 256 * 1024) continue;
        best = size;
        *hash = std::strtoull(cols[0].c_str(), nullptr, 16);
        found = true;
    }
    return found;
}
}  // namespace

// A stream-out key no longer names a fragment shader (nvn_replay.cpp leaves it out of the key). Records written before that still
// do; loading normalises them before the dedupe, so copies that differed only in the bound fragment shader collapse, while an
// ordinary graphics record keeps its fragment hash (two such records stay two).
NXTEST(xfb_records_normalise_and_dedupe_on_load) {
    // No triangle and no real shader corpus: only the key file's load path is under test, so this runs wherever the device opens.
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    {
        std::ofstream f(keys, std::ios::binary);
        const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
        const uint32_t size = static_cast<uint32_t>(offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*)), pad = 0;
        f.write(magic, 8);
        f.write(reinterpret_cast<const char*>(&size), 4);
        f.write(reinterpret_cast<const char*>(&pad), 4);
        // the same stream-out key as three records: they differ in the fragment hash and in the two fields only the fragment stage decides
        write_key_record(f, 0x1111000000000001ull, 0xaaaaaaaaaaaaaaaaull, 0x2222000000000002ull, 0xff, 0x5a, true, 1);
        write_key_record(f, 0x1111000000000001ull, 0xbbbbbbbbbbbbbbbbull, 0x2222000000000002ull, 0x0f, 0x5a, true, 1);
        write_key_record(f, 0x1111000000000001ull, 0, 0x2222000000000002ull, 0, 0x5a, true, 2);   // no fragment hash, still a tone-map bit
        // two ordinary keys that differ only in the fragment hash: the fragment stage runs, so they must stay two
        write_key_record(f, 0x3333000000000003ull, 0xccccccccccccccccull, 0, 0, 0x5b, false);
        write_key_record(f, 0x3333000000000003ull, 0xddddddddddddddddull, 0, 0, 0x5b, false);
    }
    PrewarmConfig cfg(keys, cache);
    App::Opts o;
    o.width = 64;
    o.height = 48;

    App app;
    REQUIRE(app.init(o));
    gpu::prewarm_init();
    const gpu::PrewarmStats s = gpu::prewarm_stats();
    std::printf("    5 records (3 stream-out copies of one key, 2 ordinary): %llu loaded\n", static_cast<unsigned long long>(s.loaded));
    CHECK_EQ(s.loaded, 3ull);
    gpu::prewarm_shutdown();
    app.shutdown();
}

namespace {
// One cached module of each graphics stage, taken from the cache itself: `results.tsv` says which stage each .spv was
// translated for, and `load_stub` is what the prewarm loads, so a probe build without work/shader_cache can still run this.
bool find_cached_stage_pair(uint64_t* vertex, uint64_t* fragment) {
    if (!be::shader_cache().is_open()) return false;
    std::ifstream f(shader_cache_dir() + "/results.tsv");
    std::string line;
    std::getline(f, line);                      // hash, group, stage, stages_using, status, ...
    for (int row = 0; row < 400 && std::getline(f, line); ++row) {
        const size_t t1 = line.find('\t');
        const size_t t2 = t1 == std::string::npos ? std::string::npos : line.find('\t', t1 + 1);
        const size_t t3 = t2 == std::string::npos ? std::string::npos : line.find('\t', t2 + 1);
        if (t3 == std::string::npos) continue;
        const std::string hash = line.substr(0, t1);
        if (hash.size() != 16) continue;
        const std::string stage = line.substr(t2 + 1, t3 - t2 - 1);
        if ((*vertex || stage != "vertex") && (!*vertex || stage != "fragment")) continue;
        // The words the prewarm would load, and the stage they really implement (a results row can claim another stage
        // after a re-translation, and that is exactly the disagreement this case is about).
        const be::ShaderInfo* s = be::shader_cache().load_stub(hash);
        if (!s) continue;
        if (!*vertex && s->stage == be::ShaderStage::Vertex) *vertex = std::strtoull(hash.c_str(), nullptr, 16);
        if (!*fragment && s->stage == be::ShaderStage::Fragment) *fragment = std::strtoull(hash.c_str(), nullptr, 16);
        if (*vertex && *fragment) return true;
    }
    return *vertex && *fragment;
}

// One cached fragment module whose hash is not `except`. The coverage case builds a part for a program outside the key
// file through the gpl fallback; a real module keeps that build representative (an untranslatable hash would exercise a
// different path, which the same case checks separately).
bool find_cached_fragment_other(uint64_t except, uint64_t* out) {
    if (!be::shader_cache().is_open()) return false;
    std::ifstream f(shader_cache_dir() + "/results.tsv");
    std::string line;
    std::getline(f, line);
    for (int row = 0; row < 400 && std::getline(f, line); ++row) {
        const size_t t1 = line.find('\t');
        const size_t t2 = t1 == std::string::npos ? std::string::npos : line.find('\t', t1 + 1);
        const size_t t3 = t2 == std::string::npos ? std::string::npos : line.find('\t', t2 + 1);
        if (t3 == std::string::npos) continue;
        const std::string hash = line.substr(0, t1);
        if (hash.size() != 16 || line.substr(t2 + 1, t3 - t2 - 1) != "fragment") continue;
        const uint64_t h = std::strtoull(hash.c_str(), nullptr, 16);
        if (h == except) continue;
        const be::ShaderInfo* s = be::shader_cache().load_stub(hash);
        if (s && s->stage == be::ShaderStage::Fragment) {
            *out = h;
            return true;
        }
    }
    return false;
}
}  // namespace

// A recorded compute key is built by a worker from boot, and the first dispatch takes that finished pipeline instead of creating
// it on the render thread. The record is not appended again.
NXTEST(compute_key_is_prewarmed_and_taken) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    uint64_t hash = 0;
    if (!small_compute_hash(&hash)) { nxtest::skip("the shader cache holds no small compute shader"); return; }
    REQUIRE(write_compute_key_file(keys, hash));
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    wait_until_settled(before);
    const be::ShaderInfo* cs = be::shader_cache().load_stub(hex16(hash));
    REQUIRE(cs != nullptr);
    CHECK(cs->stage == be::ShaderStage::Compute);
    const be::ShaderInfo* stages[6] = {nullptr, nullptr, nullptr, nullptr, nullptr, cs};
    const gpu::ProgLayout* pl = gpu::prog_layout(stages);
    REQUIRE(pl != nullptr);
    const VkPipeline p = gpu::compute_pipeline(cs, *pl);
    CHECK(p != VK_NULL_HANDLE);
    const gpu::PrewarmStats d = since(before);
    std::printf("    compute %016llx: queued %llu, built %llu, taken %llu, failed %llu, claimed %llu\n",
                static_cast<unsigned long long>(hash), static_cast<unsigned long long>(d.compute_queued),
                static_cast<unsigned long long>(d.compute_built), static_cast<unsigned long long>(d.compute_taken),
                static_cast<unsigned long long>(d.compute_failed), static_cast<unsigned long long>(d.compute_claimed));
    CHECK_EQ(d.compute_queued, 1ull);
    CHECK_EQ(d.compute_built, 1ull);
    CHECK_EQ(d.compute_taken, 1ull);
    CHECK_EQ(d.compute_claimed, 0ull);
    CHECK_EQ(d.compute_failed, 0ull);
    CHECK_EQ(d.recorded, 0ull);              // the record was already in the file
    gpu::prewarm_shutdown();
    app.shutdown();
}

// A compute program set through nvnProgramSetShaders (no key file yet) is built by a worker ahead of its first dispatch; the
// dispatch takes it, and the shader is recorded for the next run.
NXTEST(compute_program_set_is_built_ahead) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    uint64_t hash = 0;
    if (!small_compute_hash(&hash)) { nxtest::skip("the shader cache holds no small compute shader"); return; }
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const be::ShaderInfo* cs = be::shader_cache().load_stub(hex16(hash));
    REQUIRE(cs != nullptr);
    CHECK(cs->stage == be::ShaderStage::Compute);
    const be::ShaderInfo* stages[6] = {nullptr, nullptr, nullptr, nullptr, nullptr, cs};
    const gpu::ProgLayout* pl = gpu::prog_layout(stages);
    REQUIRE(pl != nullptr);
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_compute_program(cs);
    wait_until_settled(before);
    VkPipeline pipe = VK_NULL_HANDLE;
    CHECK(gpu::prewarm_take_compute(cs, pl->layout, &pipe));
    CHECK(pipe != VK_NULL_HANDLE);
    gpu::prewarm_record_compute(cs);
    const gpu::PrewarmStats d = since(before);
    std::printf("    program set: queued %llu, built %llu, taken %llu, recorded %llu\n",
                static_cast<unsigned long long>(d.compute_queued), static_cast<unsigned long long>(d.compute_built),
                static_cast<unsigned long long>(d.compute_taken), static_cast<unsigned long long>(d.compute_recorded));
    CHECK_EQ(d.compute_queued, 1ull);
    CHECK_EQ(d.compute_built, 1ull);
    CHECK_EQ(d.compute_taken, 1ull);
    CHECK_EQ(d.compute_recorded, 1ull);
    bool exists = false;
    CHECK(file_bytes(keys, &exists) > 16);
    CHECK(exists);
    // The compute build forces a cache write even when the loaded cache is large enough for the throttle to skip small growth.
    CHECK(gpu::pipeline_cache_dirty());
    gpu::prewarm_shutdown();
    app.shutdown();
}

// The key record's slots are stages (vertex, fragment, geometry), but its hashes name code blocks. A record written
// while the cache held a translation of the other stage, which is the shape a mis-paired control record leaves behind,
// names modules the driver cannot link in that slot. Such a record is skipped as a shader the cache does not have. It is
// never handed to vkCreateGraphicsPipelines and is not counted as a failed build, and the draw that needs it translates
// the block again.
NXTEST(a_record_with_swapped_stage_hashes_is_skipped_not_failed) {
    // No triangle and no corpus: only the record's slot check is under test, against whatever the cache holds.
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    App::Opts o;
    o.width = 64;
    o.height = 48;

    App app;
    REQUIRE(app.init(o));
    uint64_t vs = 0, fsh = 0;
    if (!find_cached_stage_pair(&vs, &fsh)) { nxtest::skip("the shader cache holds no vertex/fragment pair"); return; }
    std::printf("    cached vertex %016llx, cached fragment %016llx\n", static_cast<unsigned long long>(vs),
                static_cast<unsigned long long>(fsh));
    // The same two modules, only the slots differ: the swapped record is refused before any Vulkan call, the record in
    // its own slots is accepted. This is the guard itself, apart from the raster state a real key file also carries.
    gpu::keyfile::KeyRecord rec{};
    gpu::GraphicsKey key;
    const gpu::ProgLayout* pl = nullptr;
    rec.h[0] = fsh;
    rec.h[1] = vs;
    CHECK(!gpu::keyfile::stub_key(rec, key, pl));
    rec.h[0] = vs;
    rec.h[1] = fsh;
    CHECK(gpu::keyfile::stub_key(rec, key, pl));
    {
        std::ofstream f(keys, std::ios::binary);
        const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
        const uint32_t size = static_cast<uint32_t>(offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*)), pad = 0;
        f.write(magic, 8);
        f.write(reinterpret_cast<const char*>(&size), 4);
        f.write(reinterpret_cast<const char*>(&pad), 4);
        write_key_record(f, fsh, vs, 0, 0, 0x5b, false);    // fragment module in the vertex slot and the reverse
    }
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    wait_until_settled(before);
    const gpu::PrewarmStats d = since(before);
    print_stats("swapped stages (counters since its start)", d);
    CHECK_EQ(d.queued, 1ull);
    CHECK_EQ(d.built, 0ull);            // nothing was handed to the driver
    CHECK_EQ(d.failed, 0ull);           // a swapped record is not a driver error
    CHECK(d.missing >= 1ull);
    gpu::prewarm_shutdown();
    app.shutdown();
}

// Coverage is the exact program, not any record that shares a stage: a key-file record may be queued, built or already
// taken by a draw, and in every case the whole pipeline is the one the game asks for. A record that only shares the
// vertex or fragment hash with another program does not cover that program.
NXTEST(program_coverage_is_the_exact_key_file_record) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    App::Opts o;
    o.width = 64;
    o.height = 48;

    App app;
    REQUIRE(app.init(o));
    uint64_t vh = 0, fh = 0, other_fh = 0;
    if (!find_cached_stage_pair(&vh, &fh)) {
        app.shutdown();
        nxtest::skip("the shader cache holds no vertex/fragment pair");
        return;
    }
    if (!find_cached_fragment_other(fh, &other_fh)) {
        app.shutdown();
        nxtest::skip("the shader cache holds no second fragment shader");
        return;
    }
    {
        std::ofstream f(keys, std::ios::binary);
        const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
        const uint32_t size = static_cast<uint32_t>(offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*)), pad = 0;
        f.write(magic, 8);
        f.write(reinterpret_cast<const char*>(&size), 4);
        f.write(reinterpret_cast<const char*>(&pad), 4);
        write_key_record(f, vh, fh, 0, 0, 0x5b, false);
        write_key_record(f, 0x4444000000000004ull, 0x5555000000000005ull, 0, 0, 0x5b, false);   // no translation
    }

    // The part path reads the module bytes from these objects, so they are the cache's own stubs, not stack copies of a hash.
    const be::ShaderInfo* vs = be::shader_cache().load_stub(hex16(vh));
    const be::ShaderInfo* fs = be::shader_cache().load_stub(hex16(fh));
    const be::ShaderInfo* other_fs = be::shader_cache().load_stub(hex16(other_fh));
    REQUIRE(vs != nullptr);
    REQUIRE(fs != nullptr);
    REQUIRE(other_fs != nullptr);
    be::ShaderInfo missing_vs, missing_fs;
    missing_vs.hash = "4444000000000004";
    missing_fs.hash = "5555000000000005";
    const be::ShaderInfo* covered[6] = {vs, fs, nullptr, nullptr, nullptr, nullptr};
    const be::ShaderInfo* shares_only_the_vertex[6] = {vs, other_fs, nullptr, nullptr, nullptr, nullptr};
    const be::ShaderInfo* missing_stages[6] = {&missing_vs, &missing_fs, nullptr, nullptr, nullptr, nullptr};

    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    wait_until_settled(before);                 // built or missing: the record must still cover the program
    const gpu::PrewarmStats d = since(before);
    std::printf("    key record: queued %llu, built %llu, missing %llu, failed %llu\n", static_cast<unsigned long long>(d.queued),
                static_cast<unsigned long long>(d.built), static_cast<unsigned long long>(d.missing), static_cast<unsigned long long>(d.failed));
    CHECK(gpu::prewarm_covers_program(covered));
    CHECK(!gpu::prewarm_covers_program(shares_only_the_vertex));
    CHECK(!gpu::prewarm_covers_program(missing_stages));   // a record the cache cannot translate keeps the part fallback
    // The real call path: a program the key file covers must not queue speculative shader parts after its whole
    // pipeline is already built. A program outside the key file still does (the second half keeps the check honest).
    if (gpu::gpl_active()) {
        const uint64_t jobs_before = gpu::gpl_stats().jobs;
        gpu::prewarm_program_shaders(covered);
        CHECK_EQ(gpu::gpl_stats().jobs, jobs_before);
        gpu::prewarm_program_shaders(shares_only_the_vertex);
        CHECK(gpu::gpl_stats().jobs > jobs_before);
    }
    gpu::prewarm_shutdown();
    app.shutdown();
}

// The slot check the prewarm and the pipeline-library preparation share: a key's three slots are stages, so a module of
// another stage in a slot is a key they cannot build. No device and no cache: the predicate itself.
NXTEST(a_slot_rejects_a_module_of_the_other_stage) {
    be::ShaderInfo vs, fsh, gs;
    vs.stage = be::ShaderStage::Vertex;
    fsh.stage = be::ShaderStage::Fragment;
    gs.stage = be::ShaderStage::Geometry;

    gpu::GraphicsKey ok;
    ok.stage[0] = &vs;
    ok.stage[1] = &fsh;
    CHECK(gpu::keyfile::slot_stages_match(ok));
    ok.stage[2] = &gs;
    CHECK(gpu::keyfile::slot_stages_match(ok));

    gpu::GraphicsKey swapped;
    swapped.stage[0] = &fsh;               // a fragment module in the vertex slot
    swapped.stage[1] = &vs;
    CHECK(!gpu::keyfile::slot_stages_match(swapped));
    swapped.stage[0] = &vs;                // ... and a vertex module in the fragment slot
    swapped.stage[1] = &vs;
    CHECK(!gpu::keyfile::slot_stages_match(swapped));
    swapped.stage[1] = &fsh;
    swapped.stage[2] = &fsh;               // a fragment module in the geometry slot
    CHECK(!gpu::keyfile::slot_stages_match(swapped));
}
