// SPDX-License-Identifier: GPL-3.0-or-later
// Pipeline prewarm coverage on a synthetic shader cache (no work/shader_cache needed): a recorded key is written by the first
// session, loaded and built ahead by the second, and covers exactly its recorded program; shared stages, missing translations
// and swapped stage slots do not cover or build. Compute records, key-file tail repair, the key-file part prebuild and the
// bounded cold queue are checked on the same fixture.
#include <atomic>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <string>
#include <system_error>
#include <thread>
#include <vector>

#include "nvn_app.h"
#include "nvn_gpu.h"
#include "nvn_gpu_internal.h"
#include "nvn_keyfile.h"
#include "nvn_pipeline.h"
#include "nvn_shaders.h"
#include "nxrt/config.h"
#include "nxrt/diag.h"
#include "shaderint_spirv.inc"
NXTEST_GROUP(gfx_nvn_prewarm_coverage)

using namespace nvnapp;
namespace fs = std::filesystem;
namespace be = nxrt::nvn::be;
namespace gpu = nxrt::nvn::be::gpu;
using namespace std::chrono_literals;

namespace {

// A folder for the key and cache files, removed when the case ends (the App of the case is torn down first: declare it after).
struct TempDir {
    fs::path path;
    TempDir() {
        const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
        path = fs::temp_directory_path() / ("nxrt_gfx_prewarm_cov_" + std::to_string(GetCurrentProcessId()) + "_" + std::to_string(stamp));
        std::error_code ec;
        fs::create_directories(path, ec);
    }
    ~TempDir() {
        std::error_code ec;
        fs::remove_all(path, ec);
    }
};

struct ConfigStr {
    std::string section, key, old;
    ConfigStr(const char* s, const char* k, const char* v) : section(s), key(k), old(nxrt::config_get_str(s, k, "")) { nxrt::config_set(s, k, v); }
    ~ConfigStr() { nxrt::config_set(section.c_str(), key.c_str(), old.c_str()); }
};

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

struct SaveConfig {
    std::string prev;
    explicit SaveConfig(const char* v) : prev(nxrt::config_get_str("nvn", "pipeline_cache_save", "auto")) {
        nxrt::config_set("nvn", "pipeline_cache_save", v);
    }
    ~SaveConfig() { nxrt::config_set("nvn", "pipeline_cache_save", prev.c_str()); }
};

void put32(std::vector<uint8_t>& v, size_t off, uint32_t x) { std::memcpy(v.data() + off, &x, 4); }
void put16(std::vector<uint8_t>& v, size_t off, uint16_t x) { std::memcpy(v.data() + off, &x, 2); }

template <size_t N>
std::vector<uint32_t> spv(const uint32_t (&a)[N]) {
    return std::vector<uint32_t>(a, a + N);
}

struct Block {
    std::vector<uint8_t> code, control;
    std::vector<uint32_t> spirv;
    std::string resources, hash;
};

// The synthetic NVN2 control section and code block of test_nvn_shaderint: the block hash names its SPIR-V and stage.
Block make_block(uint8_t seed, int stage, std::vector<uint32_t> spirv, std::string resources, uint8_t push_words = 0, uint8_t ssbos = 0) {
    Block b;
    b.code.resize(0x100);
    for (size_t i = 0; i < b.code.size(); ++i) b.code[i] = static_cast<uint8_t>(seed * 31 + i * 7);
    b.control.assign(0xe0, 0);
    put32(b.control, 0, be::kShaderControlMagic);
    put32(b.control, 4, 201);
    put32(b.control, 8, 20);
    put32(b.control, 0x38, 0x100);
    put32(b.control, 0x44, 0x100);
    put16(b.control, 0x56, static_cast<uint16_t>(stage));
    if (stage == 5) {
        for (int i = 0; i < 3; ++i) put32(b.control, 0x58 + 4 * i, 1);
        b.control[0xa9] = push_words;
        b.control[0xb2] = ssbos;
        put16(b.control, 0xba, static_cast<uint16_t>(0x10 + 4 * push_words + 0x10 * ssbos));
    }
    b.spirv = std::move(spirv);
    b.resources = std::move(resources);
    b.hash = be::shader_hash(b.code.data(), static_cast<uint32_t>(b.code.size()));
    return b;
}

struct Synth {
    fs::path dir;
    Block vs, fs1, fs2, cs, cs2;
    bool ok = false;
    Synth() {
        dir = fs::temp_directory_path() / ("nxrt_prewarm_synth_" + std::to_string(GetCurrentProcessId()));
        std::error_code ec;
        fs::remove_all(dir, ec);
        fs::create_directories(dir, ec);
        vs = make_block(1, 0, spv(kSpvFullscreenVs), "");
        fs1 = make_block(2, 1, spv(kSpvPushFs), "cb24=s0b111");
        fs2 = make_block(6, 1, spv(kSpvPushFs), "cb24=s0b111");
        cs = make_block(4, 5, spv(kSpvPushCs), "cb0=s0b1 sb[c0+0x20]=s1b0", 28, 1);
        cs2 = make_block(7, 5, spv(kSpvPushCs), "cb0=s0b1 sb[c0+0x20]=s1b0", 28, 1);
        std::string tsv = "hash\tstage\tstatus\tresources\n";
        for (Block* b : {&vs, &fs1, &fs2, &cs, &cs2}) {
            std::ofstream(dir / (b->hash + ".spv"), std::ios::binary)
                .write(reinterpret_cast<const char*>(b->spirv.data()), static_cast<std::streamsize>(b->spirv.size() * 4));
            tsv += b->hash + "\t-\tok\t" + b->resources + "\n";
        }
        std::ofstream(dir / "results.tsv", std::ios::binary) << tsv;
        const std::string d = dir.generic_string();
        _putenv_s("NXRT_NVN_SHADER_CACHE", d.c_str());
        nxrt::config_set("nvn", "shader_cache", d.c_str());
        nxrt::config_set("nvn", "shader_order", "");
        nxrt::config_set("nvn", "shader_pack", "false");
        nxrt::config_set("nvn", "ondemand", "0");
        ok = be::shader_cache().is_open() && be::shader_cache().dir() == d;
    }
    ~Synth() {
        std::error_code ec;
        fs::remove_all(dir, ec);
    }
};

Synth& synth() {
    static Synth s;
    return s;
}

const be::ShaderInfo* stub(const Block& b) { return be::shader_cache().load_stub(b.hash); }

gpu::GraphicsKey make_key(const be::ShaderInfo* vs, const be::ShaderInfo* fs) {
    gpu::GraphicsKey k{};
    std::memset(static_cast<void*>(&k), 0, sizeof k);
    k.stage[0] = vs;
    k.stage[1] = fs;
    k.color_format[0] = VK_FORMAT_R8G8B8A8_UNORM;
    k.color_count = 1;
    k.samples = 1;
    k.write_mask[0] = 0xF;
    k.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
    return k;
}

void write_header(std::ofstream& f) {
    const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
    const uint32_t size = static_cast<uint32_t>(gpu::keyfile::kRestBytes), pad = 0;
    f.write(magic, 8);
    f.write(reinterpret_cast<const char*>(&size), 4);
    f.write(reinterpret_cast<const char*>(&pad), 4);
}

void write_key_file(const fs::path& p, const gpu::GraphicsKey& key) {
    gpu::keyfile::KeyRecord rec{};
    if (!gpu::keyfile::record_of(key, &rec)) return;
    std::ofstream f(p, std::ios::binary | std::ios::trunc);
    if (!f) return;
    write_header(f);
    f.write(reinterpret_cast<const char*>(&rec), sizeof rec);
}

bool write_compute_key_file(const fs::path& p, const be::ShaderInfo* cs) {
    gpu::keyfile::KeyRecord rec{};
    if (!gpu::keyfile::record_of_compute(cs, &rec)) return false;
    std::ofstream f(p, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    write_header(f);
    f.write(reinterpret_cast<const char*>(&rec), sizeof rec);
    return static_cast<bool>(f);
}

std::uintmax_t file_bytes(const fs::path& p, bool* exists) {
    std::error_code ec;
    const bool e = fs::exists(p, ec);
    if (exists) *exists = e;
    const std::uintmax_t n = e ? fs::file_size(p, ec) : 0;
    return ec ? 0 : n;
}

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

void wait_until_settled(const gpu::PrewarmStats& from, std::chrono::milliseconds limit = 6000ms) {
    const auto t0 = std::chrono::steady_clock::now();
    for (;;) {
        const gpu::PrewarmStats now = since(from);
        if (now.built + now.missing + now.failed >= now.queued) return;
        if (std::chrono::steady_clock::now() - t0 > limit) return;
        std::this_thread::sleep_for(10ms);
    }
}

bool wait_for_prebuild(int64_t jobs_before, std::chrono::milliseconds limit = 6000ms) {
    const auto t0 = std::chrono::steady_clock::now();
    for (;;) {
        const gpu::GplStats s = gpu::gpl_stats();
        if (s.prebuild_jobs > static_cast<uint64_t>(jobs_before) && s.prebuild_run >= s.prebuild_jobs && s.jobs_pending == 0) return true;
        if (std::chrono::steady_clock::now() - t0 > limit) return false;
        std::this_thread::sleep_for(10ms);
    }
}

bool wait_for_flag(const std::atomic<bool>& flag, std::chrono::milliseconds limit) {
    const auto end = std::chrono::steady_clock::now() + limit;
    while (!flag.load(std::memory_order_acquire) && std::chrono::steady_clock::now() < end) std::this_thread::sleep_for(1ms);
    return flag.load(std::memory_order_acquire);
}

VkResult create_compute_with_cache(const be::ShaderInfo* cs, VkPipelineCache cache, VkPipeline* out) {
    const be::ShaderInfo* st6[6] = {nullptr, nullptr, nullptr, nullptr, nullptr, cs};
    const gpu::ProgLayout* pl = gpu::prog_layout(st6);
    if (!pl || pl->layout == VK_NULL_HANDLE) return VK_ERROR_INITIALIZATION_FAILED;
    const VkShaderModule mod = gpu::shader_module(cs);
    if (!mod) return VK_ERROR_INITIALIZATION_FAILED;
    VkComputePipelineCreateInfo ci = {VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO, gpu::ubo_robustness()};
    ci.stage = {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, gpu::ubo_robustness()};
    ci.stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
    ci.stage.module = mod;
    ci.stage.pName = "main";
    VkPipelineShaderStageRequiredSubgroupSizeCreateInfo subgroup_size{};
    gpu::configure_guest_subgroup(ci.stage, subgroup_size);
    ci.layout = pl->layout;
    *out = VK_NULL_HANDLE;
    return gpu::create_compute_pipeline_tracked(gpu::vkdev(), cache, &ci, out);
}

// A minimal graphics pipeline for the lock tests. It uses the same create wrapper and layout as a real key, with
// rendering and dynamic state that need no attachments or descriptor sets bound.
VkResult create_graphics_with_cache(const gpu::GraphicsKey& key, const gpu::ProgLayout& layout, VkPipelineCache cache, VkPipeline* out) {
    gpu::StageModules sm;
    if (!gpu::resolve_stage_modules(key, &sm)) return VK_ERROR_INITIALIZATION_FAILED;
    VkPipelineShaderStageCreateInfo stages[2] = {};
    uint32_t ns = 0;
    const VkShaderStageFlagBits bits[2] = {VK_SHADER_STAGE_VERTEX_BIT, VK_SHADER_STAGE_FRAGMENT_BIT};
    for (int i = 0; i < 2; ++i) {
        if (!sm.m[i]) continue;
        stages[ns] = {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, gpu::ubo_robustness()};
        stages[ns].stage = bits[i];
        stages[ns].module = sm.m[i];
        stages[ns].pName = "main";
        ++ns;
    }
    VkPipelineVertexInputStateCreateInfo vi = {VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO};
    VkPipelineInputAssemblyStateCreateInfo ia = {VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO};
    ia.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
    VkPipelineViewportStateCreateInfo vp = {VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO};
    VkPipelineRasterizationStateCreateInfo rs = {VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO};
    rs.polygonMode = VK_POLYGON_MODE_FILL;
    rs.lineWidth = 1.0f;
    rs.cullMode = VK_CULL_MODE_NONE;
    rs.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE;
    VkPipelineMultisampleStateCreateInfo ms = {VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO};
    ms.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
    VkPipelineColorBlendAttachmentState cba = {};
    cba.colorWriteMask = 0xf;
    VkPipelineColorBlendStateCreateInfo cb = {VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO};
    cb.attachmentCount = 1;
    cb.pAttachments = &cba;
    const VkFormat fmt = VK_FORMAT_R8G8B8A8_UNORM;
    VkPipelineRenderingCreateInfo ri = {VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO};
    ri.colorAttachmentCount = 1;
    ri.pColorAttachmentFormats = &fmt;
    VkGraphicsPipelineCreateInfo gi = {VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO, &ri};
    gi.stageCount = ns;
    gi.pStages = stages;
    gi.pVertexInputState = &vi;
    gi.pInputAssemblyState = &ia;
    gi.pViewportState = &vp;
    gi.pRasterizationState = &rs;
    gi.pMultisampleState = &ms;
    gi.pColorBlendState = &cb;
    gi.pDynamicState = gpu::pipeline_dynamic_state();
    gi.layout = layout.layout;
    *out = VK_NULL_HANDLE;
    return gpu::create_graphics_pipeline_tracked(gpu::vkdev(), cache, &gi, out);
}

}  // namespace

// Session 1 records the key of a synthetic vertex/fragment pair; session 2 builds it ahead, sees the exact program covered,
// skips speculative parts for it, and takes the finished whole pipeline at the draw side. The key file is not appended again.
NXTEST(synthetic_key_file_round_trip_and_coverage) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    REQUIRE(vs != nullptr);
    REQUIRE(fs != nullptr);
    CHECK(vs->stage == be::ShaderStage::Vertex);
    CHECK(fs->stage == be::ShaderStage::Fragment);
    const be::ShaderInfo* st6[6] = {vs, fs, nullptr, nullptr, nullptr, nullptr};
    const gpu::GraphicsKey key = make_key(vs, fs);

    {
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        const gpu::ProgLayout* pl = gpu::prog_layout(st6);
        REQUIRE(pl != nullptr);
        REQUIRE(pl->layout != VK_NULL_HANDLE);
        gpu::prewarm_init();
        const gpu::PrewarmStats before = gpu::prewarm_stats();
        const VkPipeline p1 = gpu::graphics_pipeline(key, *pl);
        CHECK(p1 != VK_NULL_HANDLE);
        const VkPipeline p2 = gpu::graphics_pipeline(key, *pl);   // cached lookup: no second record
        CHECK(p2 == p1);
        const gpu::PrewarmStats d = since(before);
        std::printf("    run 1: recorded %llu, built %llu\n", static_cast<unsigned long long>(d.recorded), static_cast<unsigned long long>(d.built));
        CHECK_EQ(d.recorded, 1ull);
        app.shutdown();
    }
    bool exists = false;
    const std::uintmax_t bytes = file_bytes(keys, &exists);
    std::printf("    key file after run 1: %s, %llu bytes\n", exists ? "present" : "missing", static_cast<unsigned long long>(bytes));
    CHECK(exists);
    CHECK_EQ(bytes, 16 + sizeof(gpu::keyfile::KeyRecord));

    {
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        const gpu::ProgLayout* pl = gpu::prog_layout(st6);
        REQUIRE(pl != nullptr);
        REQUIRE(pl->layout != VK_NULL_HANDLE);
        const gpu::PrewarmStats before = gpu::prewarm_stats();
        gpu::prewarm_init();
        CHECK(gpu::prewarm_covers_program(st6));                  // queued or building already covers it
        wait_until_settled(before);
        const gpu::PrewarmStats d = since(before);
        std::printf("    run 2: loaded %llu, queued %llu, built %llu, failed %llu\n", static_cast<unsigned long long>(d.loaded),
                    static_cast<unsigned long long>(d.queued), static_cast<unsigned long long>(d.built), static_cast<unsigned long long>(d.failed));
        CHECK(d.loaded >= 1ull);
        CHECK(d.queued >= 1ull);
        CHECK(d.built >= 1ull);
        CHECK_EQ(d.failed, 0ull);
        CHECK(gpu::prewarm_covers_program(st6));
        if (gpu::gpl_active()) {
            const gpu::GplStats g0 = gpu::gpl_stats();
            gpu::prewarm_program_shaders(st6);
            const gpu::GplStats g1 = gpu::gpl_stats();
            CHECK(g1.prog_covered > g0.prog_covered);
            CHECK_EQ(g1.jobs, g0.jobs);
        }
        const gpu::PrewarmStats before_draw = gpu::prewarm_stats();
        const VkPipeline p = gpu::graphics_pipeline(key, *pl);
        CHECK(p != VK_NULL_HANDLE);
        const gpu::PrewarmStats d2 = since(before_draw);
        std::printf("    run 2 draw: taken %llu, recorded %llu\n", static_cast<unsigned long long>(d2.taken), static_cast<unsigned long long>(d2.recorded));
        CHECK_EQ(d2.taken, 1ull);
        CHECK_EQ(d2.recorded, 0ull);
        CHECK(gpu::prewarm_covers_program(st6));                  // still covered after the draw took the pipeline
        app.shutdown();
    }
    CHECK_EQ(file_bytes(keys, &exists), 16 + sizeof(gpu::keyfile::KeyRecord));
}

// Coverage is the exact program triple: a record that only shares the vertex stage does not cover the program and the
// ordinary part path still queues its parts; unknown stages keep the part fallback too.
NXTEST(synthetic_coverage_rejects_shared_stage_and_missing) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    const be::ShaderInfo* other = stub(s.fs2);
    REQUIRE(vs != nullptr && fs != nullptr && other != nullptr);
    write_key_file(keys, make_key(vs, fs));
    const be::ShaderInfo* covered[6] = {vs, fs, nullptr, nullptr, nullptr, nullptr};
    const be::ShaderInfo* shares_only_the_vertex[6] = {vs, other, nullptr, nullptr, nullptr, nullptr};
    be::ShaderInfo missing_vs, missing_fs;
    missing_vs.hash = "4444000000000004";
    missing_fs.hash = "5555000000000005";
    missing_vs.stage = be::ShaderStage::Vertex;
    missing_fs.stage = be::ShaderStage::Fragment;
    const be::ShaderInfo* missing_stages[6] = {&missing_vs, &missing_fs, nullptr, nullptr, nullptr, nullptr};

    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    CHECK(gpu::prewarm_covers_program(covered));
    CHECK(!gpu::prewarm_covers_program(shares_only_the_vertex));
    CHECK(!gpu::prewarm_covers_program(missing_stages));
    wait_until_settled(before);
    CHECK(gpu::prewarm_covers_program(covered));
    CHECK(!gpu::prewarm_covers_program(shares_only_the_vertex));
    CHECK(!gpu::prewarm_covers_program(missing_stages));
    if (gpu::gpl_active()) {
        const uint64_t jobs_before = gpu::gpl_stats().jobs;
        gpu::prewarm_program_shaders(covered);
        CHECK_EQ(gpu::gpl_stats().jobs, jobs_before);
        gpu::prewarm_program_shaders(shares_only_the_vertex);
        CHECK(gpu::gpl_stats().jobs > jobs_before);
    }
    app.shutdown();
}

// A record whose hashes are in the other stage slot is refused before any Vulkan call: missing, not failed.
NXTEST(synthetic_swapped_stage_record_is_skipped_not_failed) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    REQUIRE(vs != nullptr && fs != nullptr);
    gpu::keyfile::KeyRecord rec{};
    std::memset(&rec, 0, sizeof rec);
    rec.h[0] = gpu::keyfile::parse_hash(fs->hash);   // fragment module in the vertex slot
    rec.h[1] = gpu::keyfile::parse_hash(vs->hash);
    {
        std::ofstream f(keys, std::ios::binary | std::ios::trunc);
        write_header(f);
        f.write(reinterpret_cast<const char*>(&rec), sizeof rec);
    }
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    wait_until_settled(before);
    const gpu::PrewarmStats d = since(before);
    std::printf("    swapped slots: queued %llu, built %llu, missing %llu, failed %llu\n", static_cast<unsigned long long>(d.queued),
                static_cast<unsigned long long>(d.built), static_cast<unsigned long long>(d.missing), static_cast<unsigned long long>(d.failed));
    CHECK_EQ(d.queued, 1ull);
    CHECK_EQ(d.built, 0ull);
    CHECK_EQ(d.failed, 0ull);
    CHECK(d.missing >= 1ull);
    app.shutdown();
}

// A recorded compute key is built by a worker from boot and the first dispatch takes that pipeline; the record is not appended.
NXTEST(synthetic_compute_record_is_prewarmed_and_taken) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* cs = stub(s.cs);
    REQUIRE(cs != nullptr);
    CHECK(cs->stage == be::ShaderStage::Compute);
    const be::ShaderInfo* st6[6] = {nullptr, nullptr, nullptr, nullptr, nullptr, cs};
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::ProgLayout* pl = gpu::prog_layout(st6);
    REQUIRE(pl != nullptr && pl->layout != VK_NULL_HANDLE);
    REQUIRE(write_compute_key_file(keys, cs));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    wait_until_settled(before);
    const gpu::PrewarmStats d = since(before);
    std::printf("    compute record: queued %llu, built %llu, taken %llu, recorded %llu\n", static_cast<unsigned long long>(d.compute_queued),
                static_cast<unsigned long long>(d.compute_built), static_cast<unsigned long long>(d.compute_taken), static_cast<unsigned long long>(d.recorded));
    CHECK(d.compute_queued >= 1ull);
    CHECK(d.compute_built >= 1ull);
    const VkPipeline p = gpu::compute_pipeline(cs, *pl);
    CHECK(p != VK_NULL_HANDLE);
    const gpu::PrewarmStats d2 = since(before);
    CHECK(d2.compute_taken >= 1ull);
    CHECK_EQ(d2.recorded, 0ull);
    app.shutdown();
}

// A compute shader set by the program queues its pipeline ahead of the first dispatch, and the dispatch records it once.
NXTEST(synthetic_compute_program_set_builds_ahead_and_records) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* cs = stub(s.cs);
    const be::ShaderInfo* cs2 = stub(s.cs2);
    REQUIRE(cs != nullptr && cs2 != nullptr);
    CHECK(cs->stage == be::ShaderStage::Compute);
    const be::ShaderInfo* st6[6] = {nullptr, nullptr, nullptr, nullptr, nullptr, cs};
    {
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        const gpu::ProgLayout* pl = gpu::prog_layout(st6);
        REQUIRE(pl != nullptr && pl->layout != VK_NULL_HANDLE);
        const gpu::PrewarmStats before = gpu::prewarm_stats();
        gpu::prewarm_compute_program(cs);
        wait_until_settled(before);
        const VkPipeline p = gpu::compute_pipeline(cs, *pl);
        CHECK(p != VK_NULL_HANDLE);
        const gpu::PrewarmStats d = since(before);
        std::printf("    program set: queued %llu, built %llu, taken %llu, recorded %llu\n", static_cast<unsigned long long>(d.compute_queued),
                    static_cast<unsigned long long>(d.compute_built), static_cast<unsigned long long>(d.compute_taken), static_cast<unsigned long long>(d.recorded));
        CHECK_EQ(d.compute_queued, 1ull);
        CHECK_EQ(d.compute_built, 1ull);
        CHECK_EQ(d.compute_taken, 1ull);
        CHECK_EQ(d.compute_recorded, 1ull);
        gpu::prewarm_record_compute(cs);   // duplicate record attempt must not append or count
        const gpu::PrewarmStats d2 = since(before);
        CHECK_EQ(d2.compute_recorded, 1ull);
        gpu::prewarm_record_compute(cs2);  // second record for the tail test below
        app.shutdown();
    }
    bool exists = false;
    const std::uintmax_t bytes = file_bytes(keys, &exists);
    CHECK(exists);
    CHECK_EQ(bytes, 16 + 2 * sizeof(gpu::keyfile::KeyRecord));
}

// A partial record at the key-file tail (a process that ended during an append) is dropped before the next launch reads or
// appends, so later records stay aligned and keep loading.
NXTEST(synthetic_key_file_partial_tail_is_dropped_before_append) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* cs = stub(s.cs);
    const be::ShaderInfo* cs2 = stub(s.cs2);
    REQUIRE(cs != nullptr && cs2 != nullptr);
    gpu::keyfile::KeyRecord rec{};
    REQUIRE(gpu::keyfile::record_of_compute(cs, &rec));
    {
        std::ofstream f(keys, std::ios::binary | std::ios::trunc);
        write_header(f);
        f.write(reinterpret_cast<const char*>(&rec), sizeof rec);
        const char tail[13] = {'p', 'a', 'r', 't', 'i', 'a', 'l', ' ', 't', 'a', 'i', 'l', '\0'};
        f.write(tail, sizeof tail);
    }
    {
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        const gpu::PrewarmStats before = gpu::prewarm_stats();
        gpu::prewarm_init();
        CHECK_EQ(gpu::prewarm_stats().loaded, 1ull);
        CHECK_EQ(file_bytes(keys, nullptr), 16 + sizeof(gpu::keyfile::KeyRecord));   // tail removed on load
        gpu::prewarm_record_compute(cs2);
        wait_until_settled(before);
        const gpu::PrewarmStats d = since(before);
        CHECK_EQ(d.recorded, 1ull);
        CHECK(d.built >= 1ull);
        app.shutdown();
    }
    CHECK_EQ(file_bytes(keys, nullptr), 16 + 2 * sizeof(gpu::keyfile::KeyRecord));
    {
        App::Opts o;
        o.width = 64;
        o.height = 48;
        App app;
        REQUIRE(app.init(o));
        gpu::prewarm_init();
        CHECK_EQ(gpu::prewarm_stats().loaded, 2ull);
        app.shutdown();
    }
}

// The key-file part prebuild makes only the two shader parts (pre-rasterisation and fragment); the cheap vertex-input and
// fragment-output parts are made at the draw, so no extra GPL part objects are created ahead for each key-file record.
NXTEST(synthetic_prebuild_builds_only_shader_parts) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    REQUIRE(vs != nullptr && fs != nullptr);
    write_key_file(keys, make_key(vs, fs));
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    if (!gpu::gpl_active()) { nxtest::skip("pipeline libraries are not available on this GPU or driver"); app.shutdown(); return; }
    const int64_t jobs_before = static_cast<int64_t>(gpu::gpl_stats().prebuild_jobs);
    const uint64_t parts_before = gpu::gpl_stats().parts_ahead;
    gpu::prewarm_init();
    REQUIRE(wait_for_prebuild(jobs_before));
    const gpu::GplStats g = gpu::gpl_stats();
    std::printf("    key-file prebuild: jobs %llu, parts ahead %llu, parts at draw %llu\n", static_cast<unsigned long long>(g.prebuild_jobs),
                static_cast<unsigned long long>(g.parts_ahead), static_cast<unsigned long long>(g.parts_at_draw));
    CHECK_EQ(g.prebuild_jobs, static_cast<uint64_t>(jobs_before + 1));
    CHECK(g.prebuild_run >= 1ull);
    CHECK_EQ(g.parts_ahead - parts_before, 2ull);
    CHECK_EQ(g.parts_at_draw, 0ull);
    app.shutdown();
}

// [nvn] gpl_cold_max bounds the speculative cold queue: with a limit of two jobs, two programs of two jobs each leave two
// queued jobs and count the oldest two as dropped. Hot jobs are not part of this bound.
NXTEST(synthetic_cold_queue_is_bounded) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    ConfigStr cold_max("nvn", "gpl_cold_max", "2");
    ConfigStr ab_pause("nvn", "gpl_ab_pause", "1");   // rest the workers so the queued count is deterministic
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs1 = stub(s.fs1);
    const be::ShaderInfo* fs2 = stub(s.fs2);
    REQUIRE(vs != nullptr && fs1 != nullptr && fs2 != nullptr);
    const be::ShaderInfo* p1[6] = {vs, fs1, nullptr, nullptr, nullptr, nullptr};
    const be::ShaderInfo* p2[6] = {vs, fs2, nullptr, nullptr, nullptr, nullptr};
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    if (!gpu::gpl_active()) { nxtest::skip("pipeline libraries are not available on this GPU or driver"); app.shutdown(); return; }
    gpu::prewarm_program_shaders(p1);
    gpu::prewarm_program_shaders(p2);
    const gpu::GplStats g = gpu::gpl_stats();
    std::printf("    cold bound: jobs %llu, dropped %llu, pending %llu\n", static_cast<unsigned long long>(g.jobs),
                static_cast<unsigned long long>(g.jobs_dropped), static_cast<unsigned long long>(g.jobs_pending));
    CHECK_EQ(g.jobs, 4ull);
    CHECK_EQ(g.jobs_dropped, 2ull);
    CHECK_EQ(g.jobs_pending, 2ull);
    app.shutdown();
}

// A configured worker count of zero is clamped to one worker, so a recorded key is still built ahead and does not stall
// on a queue with no consumer.
NXTEST(synthetic_prewarm_threads_are_clamped) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    ConfigStr threads("nvn", "prewarm_threads", "0");
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    REQUIRE(vs != nullptr && fs != nullptr);
    write_key_file(keys, make_key(vs, fs));
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::PrewarmStats before = gpu::prewarm_stats();
    gpu::prewarm_init();
    wait_until_settled(before, 3000ms);
    const gpu::PrewarmStats d = since(before);
    std::printf("    zero threads -> built %llu of %llu queued\n", static_cast<unsigned long long>(d.built), static_cast<unsigned long long>(d.queued));
    CHECK(d.queued >= 1ull);
    CHECK(d.built >= 1ull);
    CHECK_EQ(d.failed, 0ull);
    app.shutdown();
}

// Pipeline creations with the runtime library cache do not wait on the persisted cache lock, even while a save or
// shutdown holds that lock exclusively.
NXTEST(library_cache_creation_does_not_wait_on_persisted_cache_lock) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    const be::ShaderInfo* cs = stub(s.cs);
    REQUIRE(vs != nullptr && fs != nullptr && cs != nullptr);
    const be::ShaderInfo* st6[6] = {vs, fs, nullptr, nullptr, nullptr, nullptr};
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::ProgLayout* pl = gpu::prog_layout(st6);
    REQUIRE(pl != nullptr && pl->layout != VK_NULL_HANDLE);
    const gpu::GraphicsKey key = make_key(vs, fs);
    VkPipelineCache persisted = gpu::pipeline_cache_handle();
    VkPipelineCache library = gpu::pipeline_library_cache_handle();
    REQUIRE(persisted != VK_NULL_HANDLE);
    REQUIRE(library != VK_NULL_HANDLE);
    CHECK(persisted != library);

    std::atomic<bool> done{false};
    VkResult gfx_res = VK_ERROR_UNKNOWN, compute_res = VK_ERROR_UNKNOWN;
    VkPipeline gfx = VK_NULL_HANDLE, compute = VK_NULL_HANDLE;
    std::thread worker;
    {
        gpu::PipelineCacheTestLock hold(gpu::PipelineCacheTestLock::Cache::Persisted, true);
        CHECK(hold.held());
        worker = std::thread([&] {
            gfx_res = create_graphics_with_cache(key, *pl, library, &gfx);
            compute_res = create_compute_with_cache(cs, library, &compute);
            done.store(true, std::memory_order_release);
        });
        const bool completed = wait_for_flag(done, 3000ms);
        std::printf("    library cache creations under a held persisted lock: %s\n", completed ? "completed" : "blocked");
        CHECK(completed);
    }
    worker.join();
    CHECK(gfx_res == VK_SUCCESS);
    CHECK(compute_res == VK_SUCCESS);
    CHECK(gfx != VK_NULL_HANDLE);
    CHECK(compute != VK_NULL_HANDLE);
    if (gfx) vkDestroyPipeline(gpu::vkdev(), gfx, nullptr);
    if (compute) vkDestroyPipeline(gpu::vkdev(), compute, nullptr);
    app.shutdown();
}

// The periodic cache save skips while pipeline creation holds the cache shared, keeps the dirty state for a later
// attempt, and saves once the readers are gone. Explicit flush still saves with the blocking path.
NXTEST(periodic_cache_save_skips_active_readers_and_retries) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    SaveConfig save_on("1");
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    CHECK(gpu::pipeline_cache_handle() != VK_NULL_HANDLE);
    gpu::note_pipeline_created(5.0, "test-whole", true);
    CHECK(gpu::pipeline_cache_dirty());
    {
        gpu::PipelineCacheTestLock reader(gpu::PipelineCacheTestLock::Cache::Persisted, false);
        CHECK(reader.held());
        CHECK(!gpu::pipeline_cache_save_periodic());
        CHECK(gpu::pipeline_cache_dirty());
        std::error_code ec;
        CHECK(!fs::exists(cache, ec));
    }
    CHECK(gpu::pipeline_cache_save_periodic());
    CHECK(!gpu::pipeline_cache_dirty());
    std::error_code ec;
    CHECK(fs::exists(cache, ec));
    CHECK(fs::file_size(cache, ec) > 0);
    gpu::note_pipeline_created(5.0, "test-whole-2", true);
    CHECK(gpu::pipeline_cache_dirty());
    gpu::pipeline_cache_flush();
    CHECK(!gpu::pipeline_cache_dirty());
    app.shutdown();
}

// A persisted-cache pipeline creation during an in-progress save does not wait for the save: it creates without a
// cache and stays a valid pipeline.
NXTEST(persisted_pipeline_creation_during_save_does_not_wait) {
    Synth& s = synth();
    if (!s.ok) { nxtest::skip("synthetic shader cache could not be opened"); return; }
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    const be::ShaderInfo* vs = stub(s.vs);
    const be::ShaderInfo* fs = stub(s.fs1);
    const be::ShaderInfo* cs = stub(s.cs);
    REQUIRE(vs != nullptr && fs != nullptr && cs != nullptr);
    const be::ShaderInfo* st6[6] = {vs, fs, nullptr, nullptr, nullptr, nullptr};
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    const gpu::ProgLayout* pl = gpu::prog_layout(st6);
    REQUIRE(pl != nullptr && pl->layout != VK_NULL_HANDLE);
    const gpu::GraphicsKey key = make_key(vs, fs);
    VkPipelineCache persisted = gpu::pipeline_cache_handle();
    REQUIRE(persisted != VK_NULL_HANDLE);
    VkPipeline gfx = VK_NULL_HANDLE, compute = VK_NULL_HANDLE;
    VkResult compute_res = VK_ERROR_UNKNOWN;
    std::atomic<bool> done{false};
    std::thread worker;
    {
        gpu::PipelineCacheTestLock hold(gpu::PipelineCacheTestLock::Cache::Persisted, true);
        CHECK(hold.held());
        worker = std::thread([&] {
            gfx = gpu::build_graphics_pipeline(key, *pl);
            compute_res = create_compute_with_cache(cs, persisted, &compute);
            done.store(true, std::memory_order_release);
        });
        const bool completed = wait_for_flag(done, 3000ms);
        std::printf("    persisted cache creations under an exclusive save lock: %s\n", completed ? "completed" : "blocked");
        CHECK(completed);
    }
    worker.join();
    CHECK(gfx != VK_NULL_HANDLE);
    CHECK(compute_res == VK_SUCCESS);
    CHECK(compute != VK_NULL_HANDLE);
    if (gfx) vkDestroyPipeline(gpu::vkdev(), gfx, nullptr);
    if (compute) vkDestroyPipeline(gpu::vkdev(), compute, nullptr);
    app.shutdown();
}

// Shutdown flushes the cache and destroys both cache handles; a later session creates them again and saves normally.
NXTEST(cache_shutdown_saves_and_destroys_caches_safely) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    SaveConfig save_on("1");
    App::Opts o;
    o.width = 64;
    o.height = 48;
    {
        App app;
        REQUIRE(app.init(o));
        VkPipelineCache persisted = gpu::pipeline_cache_handle();
        VkPipelineCache library = gpu::pipeline_library_cache_handle();
        CHECK(persisted != VK_NULL_HANDLE);
        CHECK(library != VK_NULL_HANDLE);
        CHECK(persisted != library);
        gpu::note_pipeline_created(5.0, "test-whole", true);
        CHECK(gpu::pipeline_cache_dirty());
        app.shutdown();
    }
    std::error_code ec;
    CHECK(fs::exists(cache, ec));
    CHECK(fs::file_size(cache, ec) > 0);
    {
        App app;
        REQUIRE(app.init(o));
        VkPipelineCache persisted = gpu::pipeline_cache_handle();
        VkPipelineCache library = gpu::pipeline_library_cache_handle();
        CHECK(persisted != VK_NULL_HANDLE);
        CHECK(library != VK_NULL_HANDLE);
        CHECK(persisted != library);
        gpu::note_pipeline_created(5.0, "test-whole-next", true);
        CHECK(gpu::pipeline_cache_dirty());
        CHECK(gpu::pipeline_cache_save_periodic());
        CHECK(!gpu::pipeline_cache_dirty());
        app.shutdown();
    }
    CHECK(fs::exists(cache, ec));
    CHECK(fs::file_size(cache, ec) > 0);
}

// A blocking save must acquire the persisted cache lock even while readers keep arriving. The writer-priority gate makes
// new persisted-cache readers skip the cache during the save, so the save waits only for the readers already inside.
NXTEST(blocking_save_does_not_starve_under_continuous_readers) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    SaveConfig save_on("1");
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    CHECK(gpu::pipeline_cache_handle() != VK_NULL_HANDLE);
    gpu::note_pipeline_created(5.0, "test-starve", true);
    CHECK(gpu::pipeline_cache_dirty());

    std::atomic<bool> stop{false};
    std::atomic<uint64_t> reads{0}, skipped{0};
    std::vector<std::thread> readers;
    for (int i = 0; i < 4; ++i) {
        readers.emplace_back([&] {
            while (!stop.load(std::memory_order_acquire)) {
                {
                    gpu::PipelineCacheTestLock lk(gpu::PipelineCacheTestLock::Cache::Persisted, false);
                    if (lk.held()) {
                        reads.fetch_add(1, std::memory_order_relaxed);
                        std::this_thread::sleep_for(5ms);
                    } else {
                        skipped.fetch_add(1, std::memory_order_relaxed);
                    }
                }
                std::this_thread::yield();
            }
        });
    }
    std::this_thread::sleep_for(5ms);
    const auto started = std::chrono::steady_clock::now();
    gpu::pipeline_cache_save();
    const double elapsed = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - started).count();
    stop.store(true, std::memory_order_release);
    for (auto& t : readers) t.join();
    std::printf("    blocking save under 4 continuous readers: %.1f ms, %llu reader holds, %llu skipped while pending\n", elapsed,
                static_cast<unsigned long long>(reads.load()), static_cast<unsigned long long>(skipped.load()));
    CHECK(elapsed < 200.0);
    CHECK(reads.load() > 0);
    CHECK(!gpu::pipeline_cache_dirty());
    std::error_code ec;
    CHECK(fs::exists(cache, ec));
    CHECK(fs::file_size(cache, ec) > 0);
    app.shutdown();
}

// An exit flush bounded to 50 ms must return promptly when a reader still holds the persisted cache lock.
NXTEST(bounded_exit_flush_respects_timeout_when_cache_locked) {
    TempDir td;
    const fs::path keys = td.path / "pipeline_keys.bin", cache = td.path / "pipeline_cache.bin";
    PrewarmConfig cfg(keys, cache);
    SaveConfig save_on("1");
    App::Opts o;
    o.width = 64;
    o.height = 48;
    App app;
    REQUIRE(app.init(o));
    CHECK(gpu::pipeline_cache_handle() != VK_NULL_HANDLE);
    gpu::note_pipeline_created(5.0, "test-bounded", true);
    const auto started = std::chrono::steady_clock::now();
    {
        gpu::PipelineCacheTestLock reader(gpu::PipelineCacheTestLock::Cache::Persisted, false);
        CHECK(reader.held());
        gpu::pipeline_cache_flush_bounded(50);
    }
    const double elapsed = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - started).count();
    std::printf("    bounded exit flush with cache reader held: %.1f ms\n", elapsed);
    CHECK(elapsed < 200.0);
    app.shutdown();
}

NXTEST(diag_is_exiting_reflects_diag_set_exiting) {
    CHECK(!nxrt::diag_is_exiting());
    nxrt::diag_set_exiting();
    CHECK(nxrt::diag_is_exiting());
}
