// SPDX-License-Identifier: GPL-3.0-or-later
// Shader cache (src/gfx/nvn/nvn_shaders.{h,cpp}): SHA-1 vectors, the control section, the cache's failure path, and the
// full offline cache: every block of the corpus manifest is looked up through shader_cache() and checked against the
// manifest (size, hash, stage, constants) and against the harness's results.tsv record (reflected bindings).
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <map>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#include "nvn_shaders.h"
#include "nxrt/config.h"
#include "test_framework.h"
#include "project_root.h"
NXTEST_GROUP(gfx_nvn_shaders)

using namespace nxrt::nvn::be;
namespace fs = std::filesystem;

namespace {

const std::string kCorpusDirStr = nxtest::project_path("work/shader_cache/corpus_code");
const char* kCorpusDir = kCorpusDirStr.c_str();

bool read_file(const fs::path& p, std::string& out) {
    std::ifstream f(p, std::ios::binary);
    if (!f) return false;
    std::ostringstream s;
    s << f.rdbuf();
    out = s.str();
    return true;
}

std::vector<std::string> split(const std::string& s, char sep) {
    std::vector<std::string> out;
    std::string cur;
    std::istringstream in(s);
    while (std::getline(in, cur, sep)) out.push_back(cur);
    if (!s.empty() && s.back() == sep) out.push_back("");
    return out;
}

std::vector<std::string> sorted_tokens(const std::string& s) {
    std::vector<std::string> t;
    for (auto& x : split(s, ' '))
        if (!x.empty()) t.push_back(x);
    std::sort(t.begin(), t.end());
    return t;
}

// The control section of a block as the corpus files hold it (0x880 bytes), zeroed except what is set.
void make_control(uint8_t* ctrl, uint32_t code_size, uint32_t const_offset, uint32_t const_size) {
    std::memset(ctrl, 0, 0x880);
    auto put = [&](size_t off, uint32_t v) { std::memcpy(ctrl + off, &v, 4); };
    put(0, kShaderControlMagic);
    put(0x6f8, 0x100);
    put(0x6fc, const_size);
    put(0x700, const_offset);
    put(0x704, code_size);
    put(0x708, 0x30);
    put(0x748, 8);
    put(0x74c, 4);
    put(0x750, 2);
}

}  // namespace

NXTEST(sha1_standard_vectors) {
    CHECK_EQ(sha1_hex("", 0), std::string("da39a3ee5e6b4b0d3255bfef95601890afd80709"));
    CHECK_EQ(sha1_hex("abc", 3), std::string("a9993e364706816aba3e25717850c26c9cd0d89d"));
    const std::string two_block = "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    CHECK_EQ(sha1_hex(two_block.data(), two_block.size()), std::string("84983e441c3bd26ebaae4aa1f95129e5e54670f1"));
    // One million 'a', fed in uneven pieces to exercise the buffering.
    Sha1 s;
    std::string a(1000000, 'a');
    size_t off = 0, step = 1;
    while (off < a.size()) {
        size_t n = std::min(step, a.size() - off);
        s.update(a.data() + off, n);
        off += n;
        step = step * 7 % 131 + 1;
    }
    uint8_t d[20];
    s.finish(d);
    char hex[41];
    for (int i = 0; i < 20; i++) std::snprintf(hex + 2 * i, 3, "%02x", d[i]);
    CHECK_EQ(std::string(hex), std::string("34aa973cd4c4daa4f61eeb2bdbad27316534016f"));
}

// Numbers in a harness record that do not fit an int are refused (the parser used a 32-bit long and overflowed before its range check).
NXTEST(harness_numbers_out_of_range) {
    std::vector<HarnessResource> r;
    CHECK(parse_harness_resources("cb2147483647=s0b1", r));
    CHECK_EQ(r.size(), size_t(1));
    if (!r.empty()) CHECK_EQ(r[0].bank, 2147483647);
    CHECK(!parse_harness_resources("cb2147483648=s0b1", r));
    CHECK(!parse_harness_resources("cb4294967297=s0b1", r));      // wrapped to 1 with a 32-bit accumulator
    CHECK(!parse_harness_resources("cb99999999999=s0b1", r));
    CHECK(!parse_harness_resources("sb[c0+0x100000000]=s0b1", r));
}

NXTEST(shader_hash_is_sha1_prefix) {
    CHECK_EQ(shader_hash(reinterpret_cast<const uint8_t*>("abc"), 3), std::string("a9993e364706816a"));
}

// A shader with no results.tsv row still declares its storage buffers; resolve each to the
// NVN slot named in the SPIR-V ("<stage>_s<slot>"), which is what BindStorageBuffer keys on, so the
// replay binds the game's buffer instead of warning per draw and reading zeros.
NXTEST(unrecorded_storage_resolves_from_the_named_slot) {
    ShaderReflection vp;
    vp.stage = ShaderStage::Vertex;
    DescriptorBinding vb;
    vb.type = DescriptorType::StorageBuffer;
    vb.set = 1;
    vb.binding = 0;
    vb.name = "vp_s0";
    vb.nvn.sb_slot = 0;
    vp.bindings.push_back(vb);
    resolve_unrecorded_storage(vp, "orphan_vertex");
    const DescriptorBinding* vgot = vp.find(1, 0);
    CHECK(vgot != nullptr);
    if (vgot) {
        CHECK(vgot->nvn.source == NvnSource::StorageBuffer);
        CHECK_EQ(vgot->nvn.index, 0);
        CHECK_EQ(vgot->nvn.c0_offset, 0x110);
    }

    // The same slot on a fragment shader lands at its own c[0] base (0x510).
    ShaderReflection fp;
    fp.stage = ShaderStage::Fragment;
    DescriptorBinding fb;
    fb.type = DescriptorType::StorageBuffer;
    fb.set = 1;
    fb.binding = 16;   // stage_slot(fragment) * 16 + slot 0
    fb.name = "fp_s0";
    fb.nvn.sb_slot = 0;
    fp.bindings.push_back(fb);
    resolve_unrecorded_storage(fp, "orphan_fragment");
    const DescriptorBinding* fgot = fp.find(1, 16);
    CHECK(fgot != nullptr);
    if (fgot) {
        CHECK(fgot->nvn.source == NvnSource::StorageBuffer);
        CHECK_EQ(fgot->nvn.index, 0);
        CHECK_EQ(fgot->nvn.c0_offset, 0x510);
    }
}

NXTEST(unrecorded_storage_keeps_a_resolved_binding_and_leaves_an_unknown_one) {
    ShaderReflection refl;
    refl.stage = ShaderStage::Vertex;
    DescriptorBinding resolved;
    resolved.type = DescriptorType::StorageBuffer;
    resolved.set = 1;
    resolved.binding = 2;
    resolved.name = "vp_s2";
    resolved.nvn.source = NvnSource::UniformAsStorage;
    resolved.nvn.index = 7;
    refl.bindings.push_back(resolved);
    DescriptorBinding unknown;
    unknown.type = DescriptorType::StorageBuffer;
    unknown.set = 2;   // not set 1 and no "s<slot>" name: nothing to resolve from
    unknown.binding = 5;
    unknown.name = "weird";
    refl.bindings.push_back(unknown);
    resolve_unrecorded_storage(refl, "orphan_mixed");
    const DescriptorBinding* r = refl.find(1, 2);
    CHECK(r != nullptr && r->nvn.source == NvnSource::UniformAsStorage);
    if (r) CHECK_EQ(r->nvn.index, 7);
    const DescriptorBinding* u = refl.find(2, 5);
    CHECK(u != nullptr && u->nvn.source == NvnSource::Unknown);
}

// Regression coverage, kept because the call sites without a control section (`preload_one`, `load_stub`) run this
// before `apply_nvn2_compute_table` exists. A compute row records its descriptor in the NVN2 per-program table, so
// `set_c0_offset` cannot classify it yet and leaves (Unknown, index -1) with the recorded byte offset (here 0x70 =
// table slot 2 after the header and push words). Overwriting that with the Switch-1 base 0x310 + 0x10 * <name slot>
// is what bound the wrong guest buffer on the boot preload path. The offset must survive untouched for the table
// pass to classify.
NXTEST(unrecorded_storage_never_replaces_a_known_offset) {
    ShaderReflection refl;
    refl.stage = ShaderStage::Compute;
    DescriptorBinding b;
    b.type = DescriptorType::StorageBuffer;
    b.set = 1;
    b.binding = 0;
    b.name = "cp_s0";
    b.nvn.sb_slot = 0;
    b.nvn.c0_offset = 0x70;
    b.nvn.source = NvnSource::Unknown;
    b.nvn.index = -1;
    refl.bindings.push_back(b);
    resolve_unrecorded_storage(refl, "preload_compute_table_0x70");
    const DescriptorBinding* got = refl.find(1, 0);
    CHECK(got != nullptr);
    if (got) {
        CHECK_EQ(got->nvn.c0_offset, 0x70);
        CHECK(got->nvn.source == NvnSource::Unknown);
        CHECK_EQ(got->nvn.index, -1);
    }
}

// The XB3 stream-out VS 8bf360e4c9bef68d declares one storage buffer (`vp_s0`, set 1 binding 0). Its
// results.tsv row records the descriptor at c[0] word 0x44; the translator prints a 32-bit word index, so the byte
// offset is 0x110 = the vertex stage's first NVN `nvnCommandBufferBindStorageBuffer` slot (index 0). The guest draw
// binds that slot to a 1040-byte uint table, while the transform-feedback target is a different address bound
// through the stream state; the binding is (StorageBuffer, 0), never the XFB buffer. `apply_harness` must classify
// the row that way and `describe_like_harness` must print it back unchanged.
NXTEST(xb3_xfb_vertex_storage_row_binds_storage_slot_zero) {
    ShaderReflection refl;
    refl.stage = ShaderStage::Vertex;
    DescriptorBinding b;
    b.type = DescriptorType::StorageBuffer;
    b.set = 1;
    b.binding = 0;
    b.declared_set = 1;
    b.declared_binding = 0;
    b.name = "vp_s0";
    b.used = true;
    b.nvn.sb_slot = 0;
    refl.bindings.push_back(b);
    std::vector<HarnessResource> list;
    CHECK(parse_harness_resources("sb[c0+0x44]=s1b0", list));
    CHECK(apply_harness(refl, list));
    const DescriptorBinding* got = refl.find(1, 0);
    CHECK(got != nullptr);
    if (got) {
        CHECK_EQ(got->nvn.c0_offset, 0x110);   // 0x44 is a word index, as the harness prints it
        CHECK(got->nvn.source == NvnSource::StorageBuffer);
        CHECK_EQ(got->nvn.index, 0);
    }
    CHECK_EQ(describe_like_harness(refl), std::string("sb[c0+0x44]=s1b0"));
}

NXTEST(read_control_fields) {
    uint8_t ctrl[0x880];
    make_control(ctrl, 0x1400, 0x1300, 0x18);
    ShaderControl c = read_control(ctrl);
    CHECK(c.valid);
    CHECK_EQ(c.code_size, 0x1400u);
    CHECK_EQ(c.const_offset, 0x1300u);
    CHECK_EQ(c.const_size, 0x18u);
    CHECK_EQ(c.program_start, 0x30u);
    CHECK_EQ(c.program_size, 0x100u);
    CHECK_EQ(c.local_size[0], 8u);
    CHECK_EQ(c.local_size[1], 4u);
    CHECK_EQ(c.local_size[2], 2u);
    std::memset(ctrl, 0, sizeof ctrl);
    CHECK(!read_control(ctrl).valid);
}

NXTEST(read_control_on_first_corpus_block) {
    std::string manifest, code, ctrl;
    if (!read_file(fs::path(kCorpusDir) / "manifest.tsv", manifest)) {
        nxtest::skip("corpus manifest missing");
        return;
    }
    auto lines = split(manifest, '\n');
    if (lines.size() < 2) {
        nxtest::skip("corpus manifest empty");
        return;
    }
    auto head = split(lines[0], '\t');
    auto row = split(lines[1], '\t');
    auto col = [&](const char* name) {
        for (size_t i = 0; i < head.size(); i++)
            if (head[i] == name) return row[i];
        return std::string();
    };
    if (!read_file(fs::path(kCorpusDir) / col("code_file"), code) ||
        !read_file(fs::path(kCorpusDir) / col("ctrl_file"), ctrl) || ctrl.size() < 0x880) {
        nxtest::skip("corpus files missing");
        return;
    }
    ShaderControl c = read_control(reinterpret_cast<const uint8_t*>(ctrl.data()));
    CHECK(c.valid);
    CHECK_EQ(uint64_t(c.code_size), uint64_t(code.size()));
    CHECK_EQ(uint64_t(c.const_offset), std::stoull(col("const_off"), nullptr, 16));
    CHECK_EQ(uint64_t(c.const_size), std::stoull(col("const_size"), nullptr, 16));
    CHECK_EQ(uint64_t(c.program_start), std::stoull(col("program_start"), nullptr, 16));
}

NXTEST(cache_missing_directory_fails_quietly) {
    ShaderCache c;
    CHECK(!c.open("D:/no/such/shader/cache"));
    CHECK(!c.is_open());
    uint8_t code[64] = {}, ctrl[0x880];
    make_control(ctrl, sizeof code, 0, 0);
    CHECK(c.find(code, ctrl) == nullptr);
    CHECK(c.find_by_hash("0123456789abcdef") == nullptr);
    CHECK_EQ(c.loaded(), size_t(0));
    CHECK_EQ(c.missing(), size_t(0));
}

NXTEST(cache_rejects_malformed_control) {
    ShaderCache c;
    uint8_t code[64] = {}, ctrl[0x880] = {};  // no magic
    CHECK(c.find(code, ctrl) == nullptr);
    CHECK(c.find(nullptr, ctrl) == nullptr);
}

// [nvn] ondemand is inert when no harness is configured: a miss still returns null at once, nothing is queued, no
// process is started and no work directory is made. The launcher sets NXRT_NVN_SHADER_HARNESS (or NXRT_LAUNCHER_DIR
// below an install) only for a Play session; a test or an install without the harness behaves as before.
NXTEST(ondemand_is_inert_without_a_harness) {
    if (std::getenv("NXRT_NVN_SHADER_HARNESS") || std::getenv("NXRT_NVN_ONDEMAND_HARNESS") || std::getenv("NXRT_LAUNCHER_DIR")) {
        nxtest::skip("a shader harness is configured in this environment");
        return;
    }
    const fs::path dir = fs::temp_directory_path() / "nxrt_test_ondemand_inert" / "spirv";
    std::error_code ec;
    fs::remove_all(dir.parent_path(), ec);
    fs::create_directories(dir);
    std::ofstream(dir / "results.tsv") << "hash\tgroup\tstage\tstages_using\tstatus\tms\tspv_bytes\tresources\ttranslator_messages\terror\tdraw_time_queries\tglslc_reflection\n";
    nxrt::config_set("nvn", "ondemand", "1");
    nxrt::config_set("nvn", "ondemand_harness", "");
    nxrt::config_set("nvn", "dump_missing", "");
    nxrt::config_set("nvn", "shader_order", "");
    {
        ShaderCache c;
        CHECK(c.open(dir.generic_string()));
        CHECK(!c.ondemand_enabled());
        uint8_t code[0x100], ctrl[0x880];
        for (size_t i = 0; i < sizeof code; ++i) code[i] = static_cast<uint8_t>(i * 7 + 3);
        make_control(ctrl, sizeof code, 0, 0);
        const std::string hash = shader_hash(code, sizeof code);
        const auto t0 = std::chrono::steady_clock::now();
        CHECK(c.find(code, ctrl) == nullptr);
        CHECK(!c.ondemand_pending(hash));
        CHECK(!c.wait_ondemand(hash, 5000));
        const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(std::chrono::steady_clock::now() - t0).count();
        CHECK(elapsed < 1000);   // no harness means no first-use delay
        CHECK_EQ(c.ondemand_translated(), size_t(0));
        CHECK_EQ(c.ondemand_failed(), size_t(0));
        CHECK_EQ(c.ondemand_queued(), size_t(0));
        CHECK(!fs::exists(dir / ".ondemand"));
    }
    fs::remove_all(dir.parent_path(), ec);
    nxrt::config_set("nvn", "ondemand_harness", "");
    nxrt::config_set("nvn", "shader_order", "shader_order.txt");
}

NXTEST(corpus_all_blocks_through_shader_cache) {
    std::string manifest;
    if (!read_file(fs::path(kCorpusDir) / "manifest.tsv", manifest)) {
        nxtest::skip("corpus manifest missing");
        return;
    }
    if (!shader_cache().is_open()) {
        nxtest::skip("shader cache not open (no results.tsv in the configured or default folder)");
        return;
    }
    const fs::path dir(kCorpusDir);
    const std::string cache_dir = shader_cache().dir();
    std::string tsv;
    if (!read_file(fs::path(cache_dir) / "results.tsv", tsv)) {
        nxtest::skip("results.tsv unreadable");
        return;
    }
    std::unordered_map<std::string, std::string> resources;
    parse_results_tsv(tsv, resources);

    std::vector<std::string> head, failures, unknown;
    size_t rows = 0, found = 0, mismatches = 0, bindings = 0, with_storage = 0;
    std::map<std::string, size_t> stages, sources;
    auto fail_row = [&](const std::string& id, const std::string& why) {
        if (mismatches++ < 10) failures.push_back(id + ": " + why);
    };
    for (const std::string& raw : split(manifest, '\n')) {
        std::string line = raw;
        if (!line.empty() && line.back() == '\r') line.pop_back();
        auto cells = split(line, '\t');
        if (cells.size() < 13) continue;
        if (head.empty()) {
            head = cells;
            continue;
        }
        auto col = [&](const char* name) {
            for (size_t i = 0; i < head.size(); i++)
                if (head[i] == name) return cells[i];
            return std::string();
        };
        rows++;
        const std::string id = col("id"), hash = col("code_sha1_16"), stage = col("stage");
        std::string code, ctrl;
        if (!read_file(dir / col("code_file"), code) || !read_file(dir / col("ctrl_file"), ctrl) || ctrl.size() < 0x880) {
            fail_row(id, "code or control file missing");
            continue;
        }
        const auto* cb = reinterpret_cast<const uint8_t*>(code.data());
        const auto* cc = reinterpret_cast<const uint8_t*>(ctrl.data());
        ShaderControl sc = read_control(cc);
        if (!sc.valid) {
            fail_row(id, "control magic");
            continue;
        }
        if (sc.code_size != code.size() || sc.code_size != std::stoul(col("code_size"), nullptr, 16)) {
            fail_row(id, "code size at control +0x704 differs from the file");
            continue;
        }
        if (shader_hash(cb, sc.code_size) != hash) {
            fail_row(id, "shader_hash(code) differs from code_sha1_16");
            continue;
        }
        const ShaderInfo* info = shader_cache().find(cb, cc);
        if (!info) {
            fail_row(id, "not found in the cache");
            continue;
        }
        found++;
        if (found == 1) {  // the same block again returns the same ShaderInfo, and find_by_hash sees it
            CHECK(shader_cache().find(cb, cc) == info);
            CHECK(shader_cache().find_by_hash(hash) == info);
        }
        if (info->hash != hash) fail_row(id, "ShaderInfo.hash differs");
        if (stage_name(info->stage) != stage) fail_row(id, "stage " + std::string(stage_name(info->stage)) + " vs " + stage);
        if (info->constants.size() != std::stoul(col("const_size"), nullptr, 16) ||
            info->constants.size() != sc.const_size)
            fail_row(id, "constant data length differs from const_size");
        auto rec = resources.find(hash);
        if (rec == resources.end()) {
            fail_row(id, "no results.tsv record");
        } else {
            std::string mine = describe_like_harness(info->refl);
            if (sorted_tokens(mine) != sorted_tokens(rec->second))
                fail_row(id, "reflected \"" + mine + "\" vs harness \"" + rec->second + "\"");
        }
        stages[stage_name(info->stage)]++;
        bool storage = false;
        for (const auto& b : info->refl.bindings) {
            bindings++;
            sources[source_name(b.nvn.source)]++;
            if (b.nvn.source == NvnSource::Unknown) {
                unknown.push_back(id + " set" + std::to_string(b.set) + " binding" + std::to_string(b.binding) + " " +
                                  b.name);
                fail_row(id, "binding " + b.name + " has no NVN meaning");
            }
            if (b.type == DescriptorType::StorageBuffer) storage = true;
        }
        if (storage) with_storage++;
    }

    std::printf("corpus: %zu blocks checked, %zu found in %s, %zu mismatches, %zu bindings, %zu blocks with storage "
                "buffers\n",
                rows, found, cache_dir.c_str(), mismatches, bindings, with_storage);
    for (auto& [k, v] : stages) std::printf("  stage %-9s %zu\n", k.c_str(), v);
    for (auto& [k, v] : sources) std::printf("  binding %-28s %zu\n", k.c_str(), v);
    for (auto& u : unknown) std::printf("  UNKNOWN meaning: %s\n", u.c_str());
    for (auto& f : failures) std::printf("  FAIL %s\n", f.c_str());
    std::printf("  loaded %zu, missing %zu\n", shader_cache().loaded(), shader_cache().missing());
    CHECK(rows > 0);
    CHECK_EQ(found, rows);
    CHECK_EQ(mismatches, size_t(0));
}

// The preload pack (nvn_shaders.cpp "the preload pack") round trip: a cache whose order file lists 40 real shaders writes
// <dir>.preload.pack.new after its boot preload; the next cache renames it to preload.pack and serves those shaders from it with the
// .spv files gone. Real .spv files because load_stub reflects them; skipped without a shader cache.
NXTEST(preload_pack_round_trip) {
    if (!shader_cache().is_open()) {
        nxtest::skip("shader cache not open (no results.tsv in the configured or default folder)");
        return;
    }
    std::string tsv;
    if (!read_file(fs::path(shader_cache().dir()) / "results.tsv", tsv)) {
        nxtest::skip("results.tsv unreadable");
        return;
    }
    const fs::path dir = fs::temp_directory_path() / "nxrt_test_preload_pack" / "spirv";
    std::error_code ec;
    fs::remove_all(dir.parent_path(), ec);
    fs::create_directories(dir);
    std::vector<std::string> lines = split(tsv, '\n'), hashes;
    std::string out_tsv = lines[0] + "\n", order;
    for (size_t i = 1; i < lines.size() && hashes.size() < 40; i++) {
        const std::string hash = lines[i].substr(0, lines[i].find('\t'));
        if (hash.size() != 16 || !fs::copy_file(fs::path(shader_cache().dir()) / (hash + ".spv"), dir / (hash + ".spv"), ec)) continue;
        hashes.push_back(hash);
        out_tsv += lines[i] + "\n";
        order += hash + "\n";
    }
    if (hashes.size() < 40) {
        nxtest::skip("fewer than 40 .spv files in the shader cache");
        return;
    }
    std::ofstream(dir / "results.tsv", std::ios::binary) << out_tsv;
    std::ofstream(dir.parent_path() / "order.txt", std::ios::binary) << order;
    const std::string order_path = (dir.parent_path() / "order.txt").string(), dir_s = dir.generic_string();
    nxrt::config_set("nvn", "shader_order", order_path.c_str());
    const fs::path fresh = dir.parent_path() / "spirv.preload.pack.new", pack = dir.parent_path() / "spirv.preload.pack";
    {
        ShaderCache c;
        CHECK(c.open(dir_s));
        for (int i = 0; i < 300 && !fs::exists(fresh); i++) std::this_thread::sleep_for(std::chrono::milliseconds(100));   // the writer runs after the preload
    }
    CHECK(fs::exists(fresh));
    for (const std::string& h : hashes) fs::remove(dir / (h + ".spv"));
    {
        ShaderCache c;
        CHECK(c.open(dir_s));
        CHECK(fs::exists(pack) && !fs::exists(fresh));
        size_t served = 0;
        for (const std::string& h : hashes)
            if (const ShaderInfo* s = c.load_stub(h); s && !s->spirv.empty()) served++;
        CHECK_EQ(served, hashes.size());
    }
    nxrt::config_set("nvn", "shader_order", "shader_order.txt");
    fs::remove_all(dir.parent_path(), ec);
}
