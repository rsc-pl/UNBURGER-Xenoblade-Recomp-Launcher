// SPDX-License-Identifier: GPL-3.0-or-later
// Shader preparation end to end (src/gfx/nvn/nvn_gpl.cpp, section "shader preparation"; the public nxrt::nvn::prepare_shaders of
// include/nxrt/nvn_backend.h; the stub lookups ShaderCache::load_stub / release_stub_spirv of src/gfx/nvn/nvn_shaders.cpp): a program list
// ("MPRPRG01") is read, the pipeline-library parts of each program are built and dropped, and prepare.state is written next to the list.
// A title with no program list is prepared from its recorded pipeline keys instead. The programs are real: the first six records of
// work/shader_cache/programs.bin, or, when that file is not on this machine, six vertex and six fragment shaders of
// work/shader_cache/spirv/results.tsv. Skipped when work/shader_cache is not on this machine, like test_nvn_gpl.
#include <atomic>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <set>
#include <sstream>
#include <string>
#include <system_error>
#include <vector>

#include "nvn_app.h"
#include "nvn_keyfile.h"
#include "nvn_pipeline.h"
#include "nvn_shaders.h"
#include "nxrt/config.h"
#include "nxrt/nvn_backend.h"
NXTEST_GROUP(gfx_nvn_prepare)

using namespace nvnapp;
namespace fs = std::filesystem;
namespace gpu = nxrt::nvn::be::gpu;
using nxrt::nvn::be::ShaderInfo;
using nxrt::nvn::be::ShaderStage;

namespace {

// One program of the list: vertex, fragment and geometry code hashes (0 = none).
struct Prog {
    uint64_t vs, fs, gs;
};

// A folder for the program list and the state files, removed when the case ends (declare the App of the case after it).
struct TempDir {
    fs::path path;
    TempDir() {
        const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
        path = fs::temp_directory_path() / ("nxrt_gfx_prepare_" + std::to_string(GetCurrentProcessId()) + "_" + std::to_string(stamp));
        std::error_code ec;
        fs::create_directories(path, ec);
    }
    ~TempDir() {
        std::error_code ec;
        fs::remove_all(path, ec);
    }
};

// [nvn] settings for one case: the key and cache files in the temp folder, prewarm off (a prewarm worker could build a pipeline and write
// the pipeline cache there), gpl on. Puts back what it found when the case ends, on any return.
struct PrepareConfig {
    std::string keys, cache, prewarm, gpl;
    explicit PrepareConfig(const fs::path& dir)
        : keys(nxrt::config_get_str("nvn", "pipeline_keys", "pipeline_keys.bin")),
          cache(nxrt::config_get_str("nvn", "pipeline_cache", "pipeline_cache.bin")),
          prewarm(nxrt::config_get_str("nvn", "prewarm", "1")),
          gpl(nxrt::config_get_str("nvn", "gpl", "1")) {
        const std::string k = (dir / "pipeline_keys.bin").string(), c = (dir / "pipeline_cache.bin").string();
        nxrt::config_set("nvn", "pipeline_keys", k.c_str());
        nxrt::config_set("nvn", "pipeline_cache", c.c_str());
        nxrt::config_set("nvn", "prewarm", "0");
        nxrt::config_set("nvn", "gpl", "1");
        nxrt::config_set("nvn", "prepare_cache", "1");
    }
    ~PrepareConfig() {
        nxrt::config_set("nvn", "pipeline_keys", keys.c_str());
        nxrt::config_set("nvn", "pipeline_cache", cache.c_str());
        nxrt::config_set("nvn", "prewarm", prewarm.c_str());
        nxrt::config_set("nvn", "gpl", gpl.c_str());
    }
};

std::string hex16(uint64_t h) {
    char b[20];
    std::snprintf(b, sizeof b, "%016llx", static_cast<unsigned long long>(h));
    return b;
}

void put_u32(std::ofstream& f, uint32_t v) {
    char b[4];
    for (int i = 0; i < 4; ++i) b[i] = static_cast<char>((v >> (8 * i)) & 0xff);
    f.write(b, 4);
}

void put_u64(std::ofstream& f, uint64_t v) {
    char b[8];
    for (int i = 0; i < 8; ++i) b[i] = static_cast<char>((v >> (8 * i)) & 0xff);
    f.write(b, 8);
}

uint32_t get_u32(const unsigned char* p) {
    uint32_t v = 0;
    for (int i = 0; i < 4; ++i) v |= static_cast<uint32_t>(p[i]) << (8 * i);
    return v;
}

uint64_t get_u64(const unsigned char* p) {
    uint64_t v = 0;
    for (int i = 0; i < 8; ++i) v |= static_cast<uint64_t>(p[i]) << (8 * i);
    return v;
}

// Writes a program list in the format gpl_prepare reads: "MPRPRG01", u32 count, u32 0, then three u64 per program.
bool write_programs(const fs::path& p, const std::vector<Prog>& progs) {
    std::ofstream f(p, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    f.write("MPRPRG01", 8);
    put_u32(f, static_cast<uint32_t>(progs.size()));
    put_u32(f, 0);
    for (const Prog& g : progs) {
        put_u64(f, g.vs);
        put_u64(f, g.fs);
        put_u64(f, g.gs);
    }
    return static_cast<bool>(f);
}

// The first `n` records of a real program list. False when the file is missing, has another magic or fewer records.
bool read_first_programs(const fs::path& p, size_t n, std::vector<Prog>* out) {
    std::ifstream f(p, std::ios::binary);
    if (!f) return false;
    unsigned char head[16];
    f.read(reinterpret_cast<char*>(head), 16);
    if (!f || std::memcmp(head, "MPRPRG01", 8) != 0) return false;
    if (get_u32(head + 8) < n) return false;
    out->clear();
    for (size_t i = 0; i < n; ++i) {
        unsigned char r[24];
        f.read(reinterpret_cast<char*>(r), 24);
        if (!f) return false;
        out->push_back({get_u64(r), get_u64(r + 8), get_u64(r + 16)});
    }
    return true;
}

// Six vertex and six fragment hashes from the harness's record (results.tsv: hash in column 1, stage in column 3), each with its .spv here.
bool pick_from_results(const fs::path& dir, std::vector<uint64_t>* vs, std::vector<uint64_t>* fsh) {
    std::ifstream f(dir / "results.tsv");
    if (!f) return false;
    std::string line;
    std::getline(f, line);  // header
    while (std::getline(f, line)) {
        if (!line.empty() && line.back() == '\r') line.pop_back();
        std::vector<std::string> cols;
        std::stringstream ss(line);
        std::string c;
        while (std::getline(ss, c, '\t')) cols.push_back(c);
        if (cols.size() < 3 || cols[0].size() != 16) continue;
        if (!fs::exists(dir / (cols[0] + ".spv"))) continue;
        const uint64_t h = std::strtoull(cols[0].c_str(), nullptr, 16);
        if (cols[2] == "vertex" && vs->size() < 6) vs->push_back(h);
        else if (cols[2] == "fragment" && fsh->size() < 6) fsh->push_back(h);
        if (vs->size() == 6 && fsh->size() == 6) break;
    }
    return vs->size() == 6 && fsh->size() == 6;
}

// The six programs of the cases: the first six records of the real list when it is here, else six vertex/fragment pairs from results.tsv.
bool real_programs(std::vector<Prog>* out) {
    const fs::path cache_dir = shader_cache_dir();
    if (read_first_programs(cache_dir.parent_path() / "programs.bin", 6, out)) return true;
    std::vector<uint64_t> vs, fsh;
    if (!pick_from_results(cache_dir, &vs, &fsh)) return false;
    out->clear();
    for (size_t i = 0; i < 6; ++i) out->push_back({vs[i], fsh[i], 0});
    return true;
}

// One fixed-size pipeline_keys.bin record: the three stage code hashes, the fragment usampler mask
// and the key bytes after the stage pointers. The rest stays zero (the default raster state), which
// is what a recorded prebuild key carries.
void write_key_record(std::ofstream& f, const Prog& prog, uint8_t poly = 0, uint8_t clamp = 1, uint8_t neg = 1) {
    constexpr size_t rest_bytes = offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*);
    struct Rec { uint64_t h[3]; uint64_t uint_samplers; uint8_t rest[rest_bytes]; };
    Rec r{};
    r.h[0] = prog.vs;
    r.h[1] = prog.fs;
    r.h[2] = prog.gs;
    r.rest[gpu::keyfile::kPolyOff] = poly;
    r.rest[gpu::keyfile::kClampOff] = clamp;   // the console API's default raster state: depth clamp and negative-one-to-one on
    r.rest[gpu::keyfile::kNegOff] = neg;
    f.write(reinterpret_cast<const char*>(&r), sizeof r);
}

// A key file in the format nvn_prewarm.cpp writes, with one record per program. The default raster state is the one
// write_key_record writes; `poly` selects another state for a case that checks the preparation invalidates on growth.
bool write_key_file(const fs::path& p, const std::vector<Prog>& progs, uint8_t poly = 0) {
    std::ofstream f(p, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    constexpr size_t rest_bytes = offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*);
    const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
    const uint32_t size = static_cast<uint32_t>(rest_bytes), pad = 0;
    f.write(magic, 8);
    put_u32(f, size);
    put_u32(f, pad);
    for (const Prog& prog : progs) write_key_record(f, prog, poly);
    return static_cast<bool>(f);
}

// The smallest compute shader with a .spv in the cache, so one pipeline build stays cheap in this test.
bool small_compute_shader(const fs::path& dir, uint64_t* hash) {
    std::ifstream f(dir / "results.tsv");
    if (!f) return false;
    std::string line;
    std::getline(f, line);  // header
    bool found = false;
    uintmax_t best = ~uintmax_t(0);
    while (std::getline(f, line)) {
        if (!line.empty() && line.back() == '\r') line.pop_back();
        std::vector<std::string> cols;
        std::stringstream ss(line);
        std::string c;
        while (std::getline(ss, c, '\t')) cols.push_back(c);
        if (cols.size() < 3 || cols[0].size() != 16 || cols[2] != "compute") continue;
        const fs::path spv = dir / (cols[0] + ".spv");
        std::error_code ec;
        const uintmax_t size = fs::file_size(spv, ec);
        if (ec || size >= best || size > 256 * 1024) continue;
        best = size;
        *hash = std::strtoull(cols[0].c_str(), nullptr, 16);
        found = true;
    }
    return found;
}

// A key file with one compute record (the geometry hash slot carries the compute marker).
bool write_compute_key_file(const fs::path& p, uint64_t hash) {
    std::ofstream f(p, std::ios::binary | std::ios::trunc);
    if (!f) return false;
    constexpr size_t rest_bytes = offsetof(gpu::GraphicsKey, tess) - 3 * sizeof(void*);
    const char magic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
    const uint32_t size = static_cast<uint32_t>(rest_bytes), pad = 0;
    f.write(magic, 8);
    put_u32(f, size);
    put_u32(f, pad);
    struct Rec { uint64_t h[3]; uint64_t uint_samplers; uint8_t rest[rest_bytes]; };
    Rec r{};
    r.h[0] = hash;
    r.h[2] = gpu::keyfile::kComputeKind;
    f.write(reinterpret_cast<const char*>(&r), sizeof r);
    return static_cast<bool>(f);
}

std::string read_text(const fs::path& p) {
    std::ifstream f(p, std::ios::binary);
    std::stringstream ss;
    ss << f.rdbuf();
    return ss.str();
}

// The back end on a small headless device, for one case. False (with the reason printed) when it cannot start.
bool start(App& app) {
    App::Opts o;
    o.width = 64;
    o.height = 48;
    if (!app.init(o)) {
        std::printf("    app init failed: %s\n", app.error.c_str());
        return false;
    }
    return true;
}

}  // namespace

// The shader stub lookups the preparation uses: a real vertex shader loads with its reflection, the same object comes back on a second
// call, its SPIR-V can be dropped and is read again on the next lookup, and an unknown hash gives nothing.
NXTEST(load_stub_and_release) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    TempDir td;
    PrepareConfig cfg(td.path);
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    auto& cache = nxrt::nvn::be::shader_cache();
    const std::string vhash = hex16(progs[0].vs);
    const ShaderInfo* a = cache.load_stub(vhash);
    REQUIRE(a != nullptr);
    std::printf("    %s: stage %s, %zu SPIR-V words, %zu inputs, %zu descriptor bindings\n", vhash.c_str(), nxrt::nvn::be::stage_name(a->stage),
                a->spirv.size(), a->refl.inputs.size(), a->refl.bindings.size());
    CHECK(a->stage == ShaderStage::Vertex);
    CHECK(a->refl.stage == ShaderStage::Vertex);
    CHECK(!a->spirv.empty());
    CHECK(cache.load_stub(vhash) == a);
    cache.release_stub_spirv(a);
    CHECK(a->spirv.empty());
    CHECK(cache.load_stub(vhash) == a);
    CHECK(!a->spirv.empty());
    CHECK(cache.load_stub("ffffffffffffffff") == nullptr);
    app.shutdown();
}

// The six programs are prepared with two threads: every program is counted once, at least one is prepared, the progress callback ends at
// done == total, prepare.state says complete, and no pipeline cache file is written (the preparation drops its parts).
NXTEST(prepare_six_programs) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path file = td.path / "programs.bin";
    REQUIRE(write_programs(file, progs));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::config_set("nvn", "prepare_cache", "0");           // keeps nothing in the pipeline cache file
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = file.string();
    o.threads = 2;
    std::atomic<uint64_t> calls{0}, last_done{~uint64_t(0)}, last_total{0};
    o.progress = [&](uint64_t done, uint64_t total) {
        calls.fetch_add(1);
        last_done.store(done);
        last_total.store(total);
        return true;
    };
    nxrt::nvn::ShaderPrepareResult r;
    CHECK(nxrt::nvn::prepare_shaders(o, &r));
    std::printf("    programs %llu, prepared %llu, missing %llu, failed %llu, parts %llu, %.2f s, progress calls %llu\n",
                static_cast<unsigned long long>(r.programs), static_cast<unsigned long long>(r.prepared),
                static_cast<unsigned long long>(r.missing_shaders), static_cast<unsigned long long>(r.failed),
                static_cast<unsigned long long>(r.parts), r.seconds, static_cast<unsigned long long>(calls.load()));
    CHECK_EQ(r.programs, 6ull);
    CHECK_EQ(r.prepared + r.missing_shaders + r.failed, 6ull);
    CHECK(r.prepared >= 1);
    CHECK_EQ(r.failed, 0ull);  // a state file is written only for a run without failures, so this is also what case 3 needs
    CHECK(!r.cancelled);
    CHECK_EQ(last_done.load(), 6ull);
    CHECK_EQ(last_total.load(), 6ull);
    app.shutdown();  // the pipeline cache, if any, is written at shutdown: check after it
    const std::string state = read_text(td.path / "prepare.state");
    CHECK(state.find("complete: 1") != std::string::npos);
    CHECK(!fs::exists(td.path / "pipeline_cache.bin"));
}

// With prepare_cache on (the default) the result is kept in the pipeline cache file.
NXTEST(keeps_cache_file_when_asked) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path file = td.path / "programs.bin";
    REQUIRE(write_programs(file, progs));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::config_set("nvn", "prepare_cache", "1");
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = file.string();
    o.threads = 2;
    nxrt::nvn::ShaderPrepareResult r;
    CHECK(nxrt::nvn::prepare_shaders(o, &r));
    CHECK(r.prepared >= 1);
    app.shutdown();
    std::error_code ec;
    const auto size = fs::exists(td.path / "pipeline_cache.bin") ? fs::file_size(td.path / "pipeline_cache.bin", ec) : 0;
    std::printf("    pipeline cache file: %llu bytes\n", static_cast<unsigned long long>(size));
    CHECK(size > 1000);
}

// After a finished run, a second call with only_if_needed does nothing (already_ready, no parts); with force it runs again.
NXTEST(only_if_needed_and_force) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path file = td.path / "programs.bin";
    REQUIRE(write_programs(file, progs));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = file.string();
    o.threads = 2;
    nxrt::nvn::ShaderPrepareResult first;
    REQUIRE(nxrt::nvn::prepare_shaders(o, &first));
    REQUIRE(first.prepared >= 1);

    nxrt::nvn::ShaderPrepareOptions again = o;
    again.only_if_needed = true;
    nxrt::nvn::ShaderPrepareResult r2;
    CHECK(nxrt::nvn::prepare_shaders(again, &r2));
    CHECK(r2.already_ready);
    CHECK_EQ(r2.parts, 0ull);

    nxrt::nvn::ShaderPrepareOptions forced = again;
    forced.force = true;
    nxrt::nvn::ShaderPrepareResult r3;
    CHECK(nxrt::nvn::prepare_shaders(forced, &r3));
    CHECK(!r3.already_ready);
    CHECK(r3.parts > 0);
    std::printf("    second call: already_ready %d, parts %llu; forced call: parts %llu\n", r2.already_ready ? 1 : 0,
                static_cast<unsigned long long>(r2.parts), static_cast<unsigned long long>(r3.parts));
    app.shutdown();
}

// Play appends a pipeline key for every new draw. When that record only names a program the static list already prepares
// at the same (default) raster state, it adds no build unit: the next launch must not replay the whole preparation.
NXTEST(key_file_growth_without_a_new_build_unit_does_not_reprepare) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path keys = td.path / "pipeline_keys.bin";
    REQUIRE(write_key_file(keys, {progs[0]}));
    const fs::path file = td.path / "programs.bin";
    REQUIRE(write_programs(file, progs));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = file.string();
    o.threads = 2;
    nxrt::nvn::ShaderPrepareResult first;
    REQUIRE(nxrt::nvn::prepare_shaders(o, &first));
    const std::string state = read_text(td.path / "prepare.state");
    const size_t key_at = state.find("key: ");
    REQUIRE(key_at != std::string::npos);
    const std::string first_key = state.substr(key_at + 5, state.find('\n', key_at) - key_at - 5);

    REQUIRE(write_key_file(keys, {progs[0], progs[1]}));   // one more recorded draw, same program list, same default state
    nxrt::nvn::ShaderPrepareOptions again = o;
    again.only_if_needed = true;
    nxrt::nvn::ShaderPrepareResult second;
    CHECK(nxrt::nvn::prepare_shaders(again, &second));
    std::printf("    first key: %s\n    second: already_ready %d, parts %llu\n", first_key.c_str(), second.already_ready ? 1 : 0,
                static_cast<unsigned long long>(second.parts));
    CHECK(second.already_ready);
    CHECK_EQ(second.parts, 0ull);

    // A new raster state is a new build unit and must still invalidate the finished marker.
    REQUIRE(write_key_file(keys, {progs[0]}, 1));
    nxrt::nvn::ShaderPrepareResult third;
    CHECK(nxrt::nvn::prepare_shaders(again, &third));
    std::printf("    new raster state: already_ready %d, parts %llu\n", third.already_ready ? 1 : 0,
                static_cast<unsigned long long>(third.parts));
    CHECK(!third.already_ready);
    CHECK(third.parts > 0);
    app.shutdown();
}

// A list with the wrong magic and a list that is not there both fail with a reason.
NXTEST(bad_program_files) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path bad = td.path / "bad_programs.bin";
    {
        std::ofstream f(bad, std::ios::binary | std::ios::trunc);
        f.write("NOTAPRG!", 8);
        put_u32(f, 1);
        put_u32(f, 0);
    }
    App app;
    REQUIRE(start(app));
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = bad.string();
    nxrt::nvn::ShaderPrepareResult r;
    CHECK(!nxrt::nvn::prepare_shaders(o, &r));
    std::printf("    wrong magic: %s\n", r.error.c_str());
    CHECK(!r.error.empty());

    nxrt::nvn::ShaderPrepareOptions m;
    m.programs_file = (td.path / "missing_programs.bin").string();
    nxrt::nvn::ShaderPrepareResult r2;
    CHECK(!nxrt::nvn::prepare_shaders(m, &r2));
    std::printf("    missing file: %s\n", r2.error.c_str());
    CHECK(!r2.error.empty());
    app.shutdown();
}

// A title without a static program list prepares from the recorded pipeline keys: the vertex and
// fragment hashes of each record are the program pair, the raster state is the record's, and
// prepare.state counts that key-file set. This is the XB1 offline path (no programs.bin).
NXTEST(prepare_from_recorded_pipeline_keys) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    std::set<std::pair<uint64_t, uint64_t>> pairs;
    for (const Prog& prog : progs) pairs.insert({prog.vs, prog.fs});
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path keys = td.path / "pipeline_keys.bin";
    REQUIRE(write_key_file(keys, progs));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::config_set("nvn", "prepare_cache", "0");
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = (td.path / "absent_programs.bin").string();
    o.threads = 2;
    nxrt::nvn::ShaderPrepareResult r;
    CHECK(nxrt::nvn::prepare_shaders(o, &r));
    std::printf("    key-only: programs %llu, prepared %llu, missing %llu, failed %llu, parts %llu, %.2f s\n",
                static_cast<unsigned long long>(r.programs), static_cast<unsigned long long>(r.prepared),
                static_cast<unsigned long long>(r.missing_shaders), static_cast<unsigned long long>(r.failed),
                static_cast<unsigned long long>(r.parts), r.seconds);
    CHECK_EQ(r.programs, static_cast<uint64_t>(pairs.size()));
    CHECK_EQ(r.prepared + r.missing_shaders + r.failed, r.programs);
    CHECK(r.prepared >= 1);
    CHECK_EQ(r.failed, 0ull);
    app.shutdown();
    const std::string state = read_text(td.path / "prepare.state");
    CHECK(state.find("programs: " + std::to_string(pairs.size())) != std::string::npos);
    CHECK(state.find("complete: 1") != std::string::npos);
}

// A compute record is one whole pipeline: the preparation builds it, drops it and keeps the compiled blob in the pipeline
// cache. The marker accounts for it like the whole-only set.
NXTEST(prepare_from_recorded_compute_key) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    uint64_t hash = 0;
    if (!small_compute_shader(shader_cache_dir(), &hash)) { nxtest::skip("the shader cache holds no small compute shader"); return; }
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path keys = td.path / "pipeline_keys.bin";
    REQUIRE(write_compute_key_file(keys, hash));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = (td.path / "absent_programs.bin").string();
    o.threads = 1;
    nxrt::nvn::ShaderPrepareResult r;
    CHECK(nxrt::nvn::prepare_shaders(o, &r));
    std::printf("    compute %016llx: records %llu, prepared %llu, missing %llu, failed %llu, %.2f s\n",
                static_cast<unsigned long long>(hash), static_cast<unsigned long long>(r.compute),
                static_cast<unsigned long long>(r.compute_prepared), static_cast<unsigned long long>(r.compute_missing),
                static_cast<unsigned long long>(r.compute_failed), r.seconds);
    CHECK_EQ(r.programs, 0ull);                 // no part programs
    CHECK_EQ(r.compute, 1ull);
    CHECK_EQ(r.compute_prepared, 1ull);
    CHECK_EQ(r.compute_missing, 0ull);
    CHECK_EQ(r.compute_failed, 0ull);
    CHECK_EQ(r.failed, 0ull);
    app.shutdown();
    const std::string state = read_text(td.path / "prepare.state");
    CHECK(state.find("compute: 1") != std::string::npos);
    CHECK(state.find("compute_prepared: 1") != std::string::npos);
    CHECK(state.find("complete: 1") != std::string::npos);
}

// A progress callback that says stop at its first call cancels the run: with one thread at most one program is done, and prepare.state
// is written as not complete.
NXTEST(cancel_leaves_state_incomplete) {
    if (!real_data_available()) { nxtest::skip("work/shader_cache not found"); return; }
    std::vector<Prog> progs;
    REQUIRE(real_programs(&progs));
    TempDir td;
    PrepareConfig cfg(td.path);
    const fs::path file = td.path / "programs.bin";
    REQUIRE(write_programs(file, progs));
    App app;
    REQUIRE(start(app));
    if (!gpu::gpl_active()) {
        app.shutdown();
        nxtest::skip("pipeline libraries not supported on this GPU");
        return;
    }
    nxrt::nvn::ShaderPrepareOptions o;
    o.programs_file = file.string();
    o.threads = 1;
    o.progress = [](uint64_t, uint64_t) { return false; };
    nxrt::nvn::ShaderPrepareResult r;
    CHECK(nxrt::nvn::prepare_shaders(o, &r));
    std::printf("    cancelled %d, prepared %llu of %llu\n", r.cancelled ? 1 : 0, static_cast<unsigned long long>(r.prepared),
                static_cast<unsigned long long>(r.programs));
    CHECK(r.cancelled);
    CHECK(r.prepared < r.programs);
    const std::string state = read_text(td.path / "prepare.state");
    CHECK(state.find("complete: 1") == std::string::npos);
    app.shutdown();
}
