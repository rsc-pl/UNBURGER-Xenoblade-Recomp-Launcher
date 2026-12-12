// SPDX-License-Identifier: GPL-3.0-or-later
// SPIR-V rewrites of the back end (src/gfx/nvn/nvn_spirv_patch.{h,cpp}) on the translated shaders of the shader cache. Each
// rewritten module must still pass spirv-val (vulkan1.3) and reflect to the declarations the rewrite promises. Cases skip
// when the cache or the Vulkan SDK's spirv-val is absent.
#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <map>
#include <set>
#include <string>
#include <vector>

#include "nvn_shaders.h"
#include "nvn_spirv_patch.h"
#include "test_framework.h"
#include "project_root.h"
NXTEST_GROUP(gfx_nvn_spirv_patch)

using namespace nxrt::nvn::be;
namespace gpu = nxrt::nvn::be::gpu;
namespace fs = std::filesystem;

namespace {

const std::string kSpvDirStr = nxtest::project_path("work/shader_cache/spirv");
const char* kSpvDir = kSpvDirStr.c_str();
const char* kSpirvVal = "C:\\VulkanSDK\\1.4.363.0\\Bin\\spirv-val.exe";
const char* kVertexHash = "a656883b0cdb8ebc";      // position only, no varyings
const char* kConstFragHash = "062cfa5657f5388d";   // constant colour fragment shader, no Location 1 output

constexpr uint32_t kOpDecorate = 71;
constexpr uint32_t kDecorationLocation = 30;
constexpr uint32_t kDecorationIndex = 32;

// nullptr when the inputs of a case are present, else the reason to skip.
const char* absent_input() {
    std::error_code ec;
    if (!fs::exists(fs::path(kSpvDir) / (std::string(kVertexHash) + ".spv"), ec))
        return "shader cache absent (a656883b0cdb8ebc.spv not under work/shader_cache/spirv)";
    if (!fs::exists(kSpirvVal, ec)) return "spirv-val not found at C:\\VulkanSDK\\1.4.363.0\\Bin";
    return nullptr;
}

bool load_words(const fs::path& p, std::vector<uint32_t>& w) {
    std::ifstream f(p, std::ios::binary | std::ios::ate);
    if (!f) return false;
    const std::streamsize n = f.tellg();
    if (n <= 0 || n % 4) return false;
    f.seekg(0);
    w.resize(size_t(n) / 4);
    return bool(f.read(reinterpret_cast<char*>(w.data()), n));
}

bool load_hash(const std::string& hash, std::vector<uint32_t>& w) { return load_words(fs::path(kSpvDir) / (hash + ".spv"), w); }

bool write_words(const std::string& path, const std::vector<uint32_t>& w) {
    std::ofstream f(path, std::ios::binary);
    if (!f) return false;
    f.write(reinterpret_cast<const char*>(w.data()), std::streamsize(w.size() * 4));
    return bool(f);
}

// Runs spirv-val --target-env vulkan1.3 with the given tool on the words (through a temp file in the working directory). Returns its exit
// code (0 = valid), or -1 when the file could not be written. `log` gets the start of its output.
int run_spirv_val_tool(const std::string& tool, const std::vector<uint32_t>& w, const std::string& tag, std::string& log) {
    const std::string spv = tag + ".spv", txt = tag + ".log";
    if (!write_words(spv, w)) return -1;
    const std::string cmd = tool + " --target-env vulkan1.3 " + spv + " > " + txt + " 2>&1";
    const int rc = std::system(cmd.c_str());
    std::ifstream f(txt);
    std::string text((std::istreambuf_iterator<char>(f)), std::istreambuf_iterator<char>());
    log = text.substr(0, 600);
    std::error_code ec;
    fs::remove(spv, ec);
    fs::remove(txt, ec);
    return rc;
}

int run_spirv_val(const std::vector<uint32_t>& w, const std::string& tag, std::string& log) {
    return run_spirv_val_tool(kSpirvVal, w, tag, log);
}

// A spirv-val this host can run: the shader-cache cases are pinned to the Windows SDK (the only validator on the machine
// they were written on); the synthetic switch_fallthrough case validates with a distro spirv-val here too.
const char* host_spirv_val() {
    static const std::string tool = [] {
        std::error_code ec;
        if (fs::exists(kSpirvVal, ec)) return std::string(kSpirvVal);
        if (const char* e = std::getenv("NXRT_SPIRV_VAL"); e && *e) return std::string(e);
        for (const char* dir : {"/usr/bin", "/usr/local/bin"}) {
            const std::string p = std::string(dir) + "/spirv-val";
            if (fs::exists(p, ec)) return p;
        }
        return std::string();
    }();
    return tool.c_str();
}

bool reflect(const std::vector<uint32_t>& w, ShaderReflection& r, std::string& err) {
    err.clear();
    return reflect_spirv(w.data(), w.size(), r, &err);
}

const ShaderIo* find_io(const std::vector<ShaderIo>& v, uint32_t location) {
    for (const ShaderIo& io : v)
        if (io.location == location) return &io;
    return nullptr;
}

const char* type_name(ScalarType t) {
    switch (t) {
        case ScalarType::Float: return "Float";
        case ScalarType::Sint: return "Sint";
        case ScalarType::Uint: return "Uint";
        case ScalarType::Bool: return "Bool";
        default: return "Other";
    }
}

struct Deco {
    uint32_t target, kind, value;
};

// Every OpDecorate with the 4-word form (target, decoration, one literal) of the module.
std::vector<Deco> decorations(const std::vector<uint32_t>& w) {
    std::vector<Deco> out;
    for (size_t i = 5; i < w.size();) {
        const uint32_t len = w[i] >> 16;
        if (!len || i + len > w.size()) break;
        if ((w[i] & 0xffff) == kOpDecorate && len == 4) out.push_back({w[i + 1], w[i + 2], w[i + 3]});
        i += len;
    }
    return out;
}

std::set<uint32_t> locations(const std::vector<ShaderIo>& v) {
    std::set<uint32_t> s;
    for (const ShaderIo& io : v) s.insert(io.location);
    return s;
}

}  // namespace

NXTEST(add_outputs_to_real_vertex_shader) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> in;
    REQUIRE(load_hash(kVertexHash, in));
    const std::vector<uint32_t> before = in;

    ShaderReflection r_in;
    std::string err;
    CHECK_MSG(reflect(in, r_in, err), err);
    CHECK(r_in.stage == ShaderStage::Vertex);

    const std::vector<gpu::SpvOutputSlot> slots = {
        {0, gpu::SpvScalar::Float}, {3, gpu::SpvScalar::Float}, {5, gpu::SpvScalar::Uint}, {6, gpu::SpvScalar::Sint}};
    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_add_outputs(in, slots, out));
    CHECK(in == before);
    CHECK(out.size() > in.size());
    CHECK(out[3] > in[3]);

    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_vs", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);

    ShaderReflection r;
    CHECK_MSG(reflect(out, r, err), err);
    CHECK_EQ(r.outputs.size(), slots.size());
    struct Want {
        uint32_t loc;
        ScalarType type;
    };
    const std::vector<Want> want = {{0, ScalarType::Float}, {3, ScalarType::Float}, {5, ScalarType::Uint}, {6, ScalarType::Sint}};
    for (const Want& wv : want) {
        const ShaderIo* io = find_io(r.outputs, wv.loc);
        CHECK_MSG(io != nullptr, "no output at Location " + std::to_string(wv.loc));
        if (!io) continue;
        CHECK_MSG(io->type == wv.type, "Location " + std::to_string(wv.loc) + " is " + type_name(io->type) + ", want " + type_name(wv.type));
        CHECK_MSG(io->components == 4, "Location " + std::to_string(wv.loc) + " has " + std::to_string(io->components) + " components");
    }
}

NXTEST(add_outputs_twice_is_refused) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> in;
    REQUIRE(load_hash(kVertexHash, in));
    const std::vector<gpu::SpvOutputSlot> slots = {
        {0, gpu::SpvScalar::Float}, {3, gpu::SpvScalar::Float}, {5, gpu::SpvScalar::Uint}, {6, gpu::SpvScalar::Sint}};
    std::vector<uint32_t> once;
    REQUIRE(gpu::spirv_add_outputs(in, slots, once));

    const std::vector<uint32_t> keep = {0xdeadbeefu, 7u};
    std::vector<uint32_t> out = keep;
    CHECK(!gpu::spirv_add_outputs(once, slots, out));
    CHECK(out == keep);
}

NXTEST(add_outputs_bad_input) {
    // The vertex shader when the cache is present, else a header-only stand-in: the checks below need only a module with
    // one instruction at word 5, so they run without the cache too.
    std::vector<uint32_t> base;
    if (!load_hash(kVertexHash, base)) base = {0x07230203u, 0x00010300u, 0u, 5u, 0u, 0u};
    const std::vector<gpu::SpvOutputSlot> slots = {{0, gpu::SpvScalar::Float}};
    const std::vector<uint32_t> keep = {0xdeadbeefu, 7u};

    std::vector<uint32_t> out = keep;
    CHECK(!gpu::spirv_add_outputs(base, {}, out));
    CHECK(out == keep);

    out = keep;
    CHECK(!gpu::spirv_add_outputs({}, slots, out));
    CHECK(out == keep);

    out = keep;
    CHECK(!gpu::spirv_add_outputs({0x07230203u, 0x00010300u, 0u, 5u}, slots, out));
    CHECK(out == keep);

    // First instruction word count 0: the word at index 5 keeps its opcode bits and loses its length.
    std::vector<uint32_t> zero_len = base;
    zero_len[5] &= 0xffffu;
    out = keep;
    CHECK(!gpu::spirv_add_outputs(zero_len, slots, out));
    CHECK(out == keep);
}

NXTEST(dual_source_on_real_fragment_shader) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    // Directory order; the first 400 files first, then the rest.
    std::vector<fs::path> files;
    std::error_code ec;
    for (fs::directory_iterator it(kSpvDir, ec), end; !ec && it != end; it.increment(ec))
        if (it->path().extension() == ".spv") files.push_back(it->path());

    std::vector<uint32_t> in;
    ShaderReflection r_in;
    fs::path chosen;
    auto try_file = [&](const fs::path& p) {
        std::vector<uint32_t> w;
        if (!load_words(p, w)) return false;
        ShaderReflection rr;
        if (!reflect_spirv(w.data(), w.size(), rr, nullptr) || rr.stage != ShaderStage::Fragment) return false;
        for (const ShaderIo& o : rr.outputs)
            if (o.location == 1) {
                in = std::move(w);
                r_in = std::move(rr);
                chosen = p;
                return true;
            }
        return false;
    };
    const size_t first = std::min<size_t>(400, files.size());
    for (size_t i = 0; i < first && chosen.empty(); i++) try_file(files[i]);
    for (size_t i = first; i < files.size() && chosen.empty(); i++) try_file(files[i]);
    if (chosen.empty()) {
        nxtest::skip("no fragment shader with a Location 1 output in the shader cache");
        return;
    }
    std::printf("    fragment shader %s: outputs at locations", chosen.filename().string().c_str());
    for (const ShaderIo& o : r_in.outputs) std::printf(" %u", o.location);
    std::printf("\n");

    // The variable that carries Location 1 in the input.
    bool have_t1 = false;
    uint32_t t1 = 0;
    for (const Deco& d : decorations(in))
        if (d.kind == kDecorationLocation && d.value == 1) {
            t1 = d.target;
            have_t1 = true;
        }
    CHECK_MSG(have_t1, "input has no OpDecorate Location 1 (4-word form)");

    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_dual_source_output(in, out));

    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_ds", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);

    ShaderReflection r;
    std::string err;
    CHECK_MSG(reflect(out, r, err), err);
    CHECK(!r.outputs.empty());
    for (const ShaderIo& o : r.outputs)
        CHECK_MSG(o.location == 0, "output at Location " + std::to_string(o.location) + " after the patch");

    bool loc0 = false, index1 = false, loc1 = false;
    for (const Deco& d : decorations(out)) {
        if (d.kind == kDecorationLocation && d.value == 1) loc1 = true;
        if (d.target == t1 && d.kind == kDecorationLocation && d.value == 0) loc0 = true;
        if (d.target == t1 && d.kind == kDecorationIndex && d.value == 1) index1 = true;
    }
    CHECK_MSG(!loc1, "a Location 1 decoration is left");
    CHECK_MSG(loc0, "the variable has no Location 0 decoration");
    CHECK_MSG(index1, "the variable has no OpDecorate Index 1");
}

NXTEST(dual_source_without_second_output) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> vs, fs_frag;
    REQUIRE(load_hash(kVertexHash, vs));
    REQUIRE(load_hash(kConstFragHash, fs_frag));

    // Precondition: the fragment shader really has no Location 1 output.
    ShaderReflection rf;
    std::string err;
    CHECK_MSG(reflect(fs_frag, rf, err), err);
    CHECK(rf.stage == ShaderStage::Fragment);
    CHECK_MSG(locations(rf.outputs).count(1) == 0, "fragment shader 062cfa5657f5388d has a Location 1 output");

    const std::vector<uint32_t> keep = {0xdeadbeefu, 7u};
    for (const std::vector<uint32_t>* m : {&vs, &fs_frag}) {
        std::vector<uint32_t> out = keep;
        CHECK(!gpu::spirv_dual_source_output(*m, out));
        CHECK(out == keep);
    }
}

NXTEST(xfb_variant_of_real_stream_out_shader) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    // the stream-out vertex shader of the game's shadow decals: one Location 0 output of which xyz are written
    std::vector<uint32_t> in;
    REQUIRE(load_hash("51242c6ad2a045f2", in));
    const std::vector<uint32_t> before = in;
    std::vector<uint32_t> out;
    std::vector<gpu::SpvXfbOutput> lay;
    uint32_t stride = 0;
    REQUIRE(gpu::spirv_add_xfb(in, out, &lay, &stride));
    CHECK(in == before);
    CHECK_EQ(stride, 12u);
    REQUIRE(lay.size() == 1);
    CHECK_EQ(lay[0].location, 0u);
    CHECK_EQ(lay[0].components, 3u);
    CHECK_EQ(lay[0].offset, 0u);

    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_xfb", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);

    // the decorations the pipeline needs: XfbBuffer 0, XfbStride 12 and Offset 0 on the output variable
    bool buffer = false, stride_deco = false, offset = false;
    for (const Deco& dc : decorations(out)) {
        buffer |= dc.kind == 36 && dc.value == 0;
        stride_deco |= dc.kind == 37 && dc.value == 12;
        offset |= dc.kind == 35 && dc.value == 0;
    }
    CHECK(buffer);
    CHECK(stride_deco);
    CHECK(offset);
}

NXTEST(xfb_variant_without_outputs_is_refused) {
    // a module with no Location outputs: the vertex shader of an old test in this group has only a position builtin
    std::vector<uint32_t> out = {0xdeadbeefu};
    std::vector<uint32_t> bad = {0x07230203u, 0x10300u, 0, 1, 0};
    CHECK(!gpu::spirv_add_xfb(bad, out, nullptr, nullptr));
    CHECK_EQ(out.size(), size_t(1));
}

// The translator may declare a type after the output variables (XB3's stream-out vertex shader 4eaa899e10febda7 declares
// its vec3 there, with the output variables before it). Reusing that id for the new global Output pointer without moving
// the declaration put OpTypePointer before OpTypeVector: invalid SPIR-V, and NVIDIA's SPIR-V compiler faulted on it at
// prewarm. A duplicated declaration is not an option (non-aggregate types must be unique), so it is moved before its use.
NXTEST(xfb_variant_moves_a_late_type_before_its_use) {
    enum : uint32_t {
        OpCapability = 17, OpMemoryModel = 14, OpEntryPoint = 15, OpTypeVoid = 19, OpTypeInt = 21, OpTypeFloat = 22,
        OpTypeVector = 23, OpTypePointer = 32, OpTypeFunction = 33, OpConstant = 43, OpFunction = 54, OpFunctionEnd = 56,
        OpVariable = 59, OpStore = 62, OpAccessChain = 65, OpDecorate = 71, OpLabel = 248, OpReturn = 253,
    };
    const uint32_t id_void = 1, id_fnty = 2, id_float = 3, id_vec4 = 4, id_pout = 5, id_int = 6, id_int0 = 7,
                   id_out = 8, id_main = 9, id_label = 10, id_vec3 = 11, id_pfloat = 12, id_fone = 13, id_int1 = 14,
                   id_int2 = 15, id_ac0 = 16, id_ac1 = 17, id_ac2 = 18, bound = 19;
    std::vector<uint32_t> w = {0x07230203u, 0x00010300u, 0u, bound, 0u};
    auto add = [&w](uint32_t op, std::initializer_list<uint32_t> ops) {
        w.push_back((static_cast<uint32_t>(ops.size() + 1) << 16) | op);
        w.insert(w.end(), ops.begin(), ops.end());
    };
    add(OpCapability, {1});                                  // Shader
    add(OpMemoryModel, {0, 1});                              // Logical, GLSL450
    add(OpEntryPoint, {0, id_main, 0x6e69616du, 0u, id_out});   // Vertex %main "main" %out
    add(OpDecorate, {id_out, kDecorationLocation, 0});
    add(OpTypeVoid, {id_void});
    add(OpTypeFunction, {id_fnty, id_void});
    add(OpTypeFloat, {id_float, 32});
    add(OpTypeVector, {id_vec4, id_float, 4});
    add(OpTypePointer, {id_pout, 3, id_vec4});               // Output vec4
    add(OpTypeInt, {id_int, 32, 1});
    add(OpConstant, {id_int, id_int0, 0});
    add(OpConstant, {id_int, id_int1, 1});
    add(OpConstant, {id_int, id_int2, 2});
    add(OpConstant, {id_float, id_fone, 0x3f800000u});
    add(OpVariable, {id_pout, id_out, 3});                   // Output variable, before the types below it
    add(OpTypePointer, {id_pfloat, 3, id_float});
    add(OpTypeVector, {id_vec3, id_float, 3});               // the late vec3 the rewrite has to move
    add(OpFunction, {id_void, id_main, 0, id_fnty});
    add(OpLabel, {id_label});
    for (uint32_t i = 0; i < 3; ++i) {
        const uint32_t ac = i == 0 ? id_ac0 : i == 1 ? id_ac1 : id_ac2;
        add(OpAccessChain, {id_pfloat, ac, id_out, i == 0 ? id_int0 : i == 1 ? id_int1 : id_int2});
        add(OpStore, {ac, id_fone});
    }
    add(OpReturn, {});
    add(OpFunctionEnd, {});

    std::vector<uint32_t> out;
    std::vector<gpu::SpvXfbOutput> lay;
    uint32_t stride = 0;
    REQUIRE(gpu::spirv_add_xfb(w, out, &lay, &stride));
    CHECK_EQ(stride, 12u);
    REQUIRE(lay.size() == 1);
    CHECK_EQ(lay[0].components, 3u);

    // exactly one vec3 declaration, and the new Output pointer to it comes after it
    size_t vec3_at = 0, ptr_at = 0;
    uint32_t vec3_id = 0, vec3_count = 0, ptr_count = 0;
    for (size_t i = 5; i < out.size();) {
        const uint32_t len = out[i] >> 16, op = out[i] & 0xffff;
        if (!len || i + len > out.size()) break;
        if (op == OpTypeVector && len == 4 && out[i + 2] == id_float && out[i + 3] == 3) {
            vec3_id = out[i + 1];
            vec3_at = i;
            ++vec3_count;
        }
        if (op == OpTypePointer && len == 4 && out[i + 2] == 3 && out[i + 3] == vec3_id) {
            ptr_at = i;
            ++ptr_count;
        }
        i += len;
    }
    CHECK_MSG(vec3_count == 1, "vec3 declared " + std::to_string(vec3_count) + " times");
    CHECK_MSG(ptr_count == 1, "Output vec3 pointer declared " + std::to_string(ptr_count) + " times");
    CHECK_MSG(vec3_at < ptr_at, "the vec3 declaration came after the Output pointer that uses it");

    if (fs::exists(kSpirvVal)) {
        std::string log;
        const int rc = run_spirv_val(out, "spirv_patch_xfb_local_type", log);
        CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);
    }
}

// The XFB variant zero-initialises every captured output at the entry point's start and after every OpEmitVertex with OpConstantNull
// (all components 0), so an unwritten component is 0 as on the console and not undefined/1.0 after an emit. The generic output init
// ((0,0,0,1), spirv_init_outputs) runs later through create_module, so the all-zero store must come last for every captured output.
namespace {
struct RawInst {
    size_t at;
    uint32_t op, len;
};
std::vector<RawInst> raw_insts(const std::vector<uint32_t>& w) {
    std::vector<RawInst> v;
    for (size_t i = 5; i < w.size();) {
        const uint32_t len = w[i] >> 16;
        if (!len || i + len > w.size()) break;
        v.push_back({i, w[i] & 0xffff, len});
        i += len;
    }
    return v;
}
// The captured output variables (Location-decorated, Output storage) of a module, by variable id.
std::set<uint32_t> captured_outputs(const std::vector<uint32_t>& w) {
    std::set<uint32_t> loc, out;
    for (const RawInst& n : raw_insts(w)) {
        if (n.op == 71 && n.len == 4 && w[n.at + 2] == kDecorationLocation) loc.insert(w[n.at + 1]);
        if (n.op == 59 && n.len == 4 && w[n.at + 3] == 3) out.insert(w[n.at + 2]);
    }
    std::set<uint32_t> both;
    for (uint32_t v : loc)
        if (out.count(v)) both.insert(v);
    return both;
}
// Checks the all-zero init of `w` (already patched by spirv_add_xfb): one OpConstantNull per value type, every captured output stored
// from it at entry and after every emit, and the OpConstantNull declared in the global section (before the first OpFunction).
void check_xfb_zero_init(const std::vector<uint32_t>& w, size_t want_emits, const char* tag) {
    const std::vector<RawInst> insts = raw_insts(w);
    const std::set<uint32_t> captured = captured_outputs(w);
    CHECK_MSG(!captured.empty(), std::string(tag) + ": no captured outputs");
    std::set<uint32_t> null_ids, null_types;
    size_t first_function = SIZE_MAX, last_null = 0;
    for (const RawInst& n : insts) {
        if (n.op == 46) {   // OpConstantNull
            null_ids.insert(w[n.at + 2]);
            null_types.insert(w[n.at + 1]);
            last_null = std::max(last_null, n.at);
        }
        if (n.op == 54) first_function = std::min(first_function, n.at);
    }
    CHECK_MSG(!null_ids.empty(), std::string(tag) + ": no OpConstantNull (all-zero init missing)");
    CHECK_MSG(last_null < first_function, std::string(tag) + ": OpConstantNull declared after the first OpFunction");

    size_t emits = 0, entry_runs = 0;
    std::set<uint32_t> entry_stored;
    for (size_t k = 0; k < insts.size(); ++k) {
        const RawInst& n = insts[k];
        // the store run of an emit (or of the entry block right after the first Label) is the following contiguous OpStore sequence
        const bool boundary = n.op == 218 || n.op == 220 || n.op == 248;
        if (!boundary) continue;
        std::set<uint32_t> stored;
        std::map<uint32_t, uint32_t> last_value;
        size_t j = k + 1;
        if (n.op == 248) {   // the entry block's leading OpVariable / debug instructions come before the stores
            for (; j < insts.size() && (insts[j].op == 59 || insts[j].op == 8 || insts[j].op == 317); ++j) {
            }
        }
        for (; j < insts.size() && insts[j].op == 62; ++j) {
            const uint32_t ptr = w[insts[j].at + 1], val = w[insts[j].at + 2];
            if (captured.count(ptr)) last_value[ptr] = val;
            if (captured.count(ptr) && null_ids.count(val)) stored.insert(ptr);
        }
        if (n.op != 248) {
            // the all-zero store of an emit has to be the last one: the generic (0,0,0,1) init runs before it
            for (const auto& kv : last_value)
                CHECK_MSG(null_ids.count(kv.second) != 0, std::string(tag) + ": the last store after an emit is not the all-zero one");
        }
        if (n.op == 248) {
            if (entry_runs++) continue;   // only the first block of the entry function is checked as the entry run
            entry_stored = stored;
        } else {
            ++emits;
            CHECK_MSG(stored == captured, std::string(tag) + ": emit " + std::to_string(emits) + " zero-inits " +
                                              std::to_string(stored.size()) + " of " + std::to_string(captured.size()) + " captured outputs");
        }
    }
    CHECK_MSG(emits == want_emits, std::string(tag) + ": " + std::to_string(emits) + " emits, expected " + std::to_string(want_emits));
    CHECK_MSG(entry_stored == captured, std::string(tag) + ": the entry block zero-inits " + std::to_string(entry_stored.size()) +
                                             " of " + std::to_string(captured.size()) + " captured outputs");
}
}  // namespace

// A synthetic geometry shader (two emits, two captured vec4 outputs): the rewrite adds one OpConstantNull and a store of it to both
// outputs at entry and after each emit; layering spirv_init_outputs on top (as create_module does) keeps the all-zero store last.
NXTEST(xfb_zero_init_all_zero_at_entry_and_after_every_emit) {
    enum : uint32_t { OpTypeVoid = 19, OpTypeFloat = 22, OpTypeVector = 23, OpTypePointer = 32, OpTypeFunction = 33, OpFunction = 54,
                      OpVariable = 59, OpStore = 62, OpDecorate = 71, OpLabel = 248, OpConstantNull = 46, OpEmitVertex = 218,
                      OpReturn = 253, OpFunctionEnd = 56 };
    const uint32_t id_void = 1, id_fnty = 2, id_float = 3, id_vec4 = 4, id_pout = 5, id_out0 = 6, id_out1 = 7, id_main = 8,
                   id_label = 9, bound = 10;
    std::vector<uint32_t> w = {0x07230203u, 0x00010300u, 0u, bound, 0u};
    auto add = [&w](uint32_t op, std::initializer_list<uint32_t> ops) {
        w.push_back((static_cast<uint32_t>(ops.size() + 1) << 16) | op);
        w.insert(w.end(), ops.begin(), ops.end());
    };
    add(17, {1});                                            // OpCapability Shader
    add(14, {0, 1});                                         // OpMemoryModel Logical GLSL450
    add(15, {3, id_main, 0x6e69616du, 0u, id_out0, id_out1});   // OpEntryPoint Geometry %8 "main" %6 %7
    add(16, {id_main, 0});                                   // OpExecutionMode InputPoints
    add(16, {id_main, 1});                                   // OpExecutionMode OutputPoints
    add(OpDecorate, {id_out0, kDecorationLocation, 0});
    add(OpDecorate, {id_out1, kDecorationLocation, 1});
    add(OpTypeVoid, {id_void});
    add(OpTypeFunction, {id_fnty, id_void});
    add(OpTypeFloat, {id_float, 32});
    add(OpTypeVector, {id_vec4, id_float, 4});
    add(OpTypePointer, {id_pout, 3, id_vec4});
    add(OpVariable, {id_pout, id_out0, 3});
    add(OpVariable, {id_pout, id_out1, 3});
    add(OpFunction, {id_void, id_main, 0, id_fnty});
    add(OpLabel, {id_label});
    add(OpEmitVertex, {});
    add(OpEmitVertex, {});
    add(OpReturn, {});
    add(OpFunctionEnd, {});

    std::vector<uint32_t> out;
    std::vector<gpu::SpvXfbOutput> lay;
    uint32_t stride = 0;
    REQUIRE(gpu::spirv_add_xfb(w, out, &lay, &stride));
    REQUIRE(lay.size() == 2);
    CHECK_EQ(stride, 32u);
    check_xfb_zero_init(out, 2, "spirv_add_xfb");

    // one OpConstantNull of the vec4, no scalar OpConstant 0 for the captured value
    size_t nulls = 0;
    for (const RawInst& n : raw_insts(out))
        if (n.op == OpConstantNull) {
            ++nulls;
            CHECK_EQ(out[n.at + 1], id_vec4);
        }
    CHECK_EQ(nulls, size_t(1));

    // layered with the generic (0,0,0,1) init: the all-zero store is still the last store of each captured output
    std::vector<uint32_t> layered;
    const bool init = gpu::spirv_init_outputs(out, layered);
    if (init) {
        check_xfb_zero_init(layered, 2, "spirv_add_xfb+spirv_init_outputs");
        const std::set<uint32_t> captured = captured_outputs(layered);
        const std::vector<RawInst> insts = raw_insts(layered);
        std::set<uint32_t> null_ids;
        for (const RawInst& n : insts)
            if (n.op == OpConstantNull) null_ids.insert(layered[n.at + 2]);
        size_t runs = 0;
        for (size_t k = 0; k < insts.size(); ++k) {
            if (insts[k].op != OpEmitVertex) continue;
            std::map<uint32_t, uint32_t> last_value;
            size_t j = k + 1;
            for (; j < insts.size() && insts[j].op == OpStore; ++j) {
                const uint32_t ptr = layered[insts[j].at + 1];
                if (captured.count(ptr)) last_value[ptr] = layered[insts[j].at + 2];
            }
            CHECK_MSG(last_value.size() == captured.size(), "a captured output has no store after emit " + std::to_string(runs + 1));
            for (const auto& kv : last_value) CHECK_MSG(null_ids.count(kv.second) != 0, "the last store after an emit is not the all-zero one");
            ++runs;
        }
        CHECK_EQ(runs, size_t(2));
    } else {
        std::printf("    note: spirv_init_outputs refused the synthetic geometry module\n");
    }
}

// The game's particle spawner geometry shaders: every emit must be followed by the all-zero store of all 11 captured outputs. Needs
// work/shader_cache/spirv/<hash>.spv (NXRT_ROOT or a checkout with work/); skipped otherwise. 8030a80d = 9 emits (the spawner),
// c8b28031 = 1 emit (the trail/ribbon). Both capture Location 0..10 with Location 0 narrowed to vec3 (stride 172).
NXTEST(xfb_zero_init_covers_particle_spawner_8030) {
    struct Case { const char* hash; size_t emits; };
    for (const Case& c : {Case{"8030a80d45327f71", 9}, Case{"c8b28031a73bd9d1", 1}}) {
        std::vector<uint32_t> in;
        if (!load_hash(c.hash, in)) {
            const std::string why = std::string("geometry shader ") + c.hash + " not in the shader cache";
            nxtest::skip(why.c_str());
            continue;
        }
        std::vector<uint32_t> out;
        std::vector<gpu::SpvXfbOutput> lay;
        uint32_t stride = 0;
        REQUIRE(gpu::spirv_add_xfb(in, out, &lay, &stride));
        CHECK_EQ(lay.size(), size_t(11));
        // ten vec4 outputs and one narrowed to vec3 (12 bytes): 10 * 16 + 12
        size_t vec4 = 0, vec3 = 0;
        for (const gpu::SpvXfbOutput& o : lay) {
            if (o.components == 4) ++vec4;
            if (o.components == 3) ++vec3;
        }
        CHECK_EQ(vec4, size_t(10));
        CHECK_EQ(vec3, size_t(1));
        CHECK_EQ(stride, 172u);
        check_xfb_zero_init(out, c.emits, c.hash);
        // what create_module compiles: the generic (0,0,0,1) init layered on top; the all-zero store must still be last
        std::vector<uint32_t> layered;
        if (gpu::spirv_init_outputs(out, layered)) check_xfb_zero_init(layered, c.emits, (std::string(c.hash) + "+init").c_str());
        if (const char* dir = std::getenv("NXRT_TEST_DUMP_XFB")) {
            const std::string base = std::string(dir) + "/xfb_" + c.hash;
            if (!write_words(base + ".spv", out)) std::printf("    note: could not write the XFB dump\n");
            if (!layered.empty() && !write_words(base + "_layered.spv", layered)) std::printf("    note: could not write the layered XFB dump\n");
        }
    }
}

NXTEST(outputs_to_private_on_real_fragment_shader) {    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> in;
    REQUIRE(load_hash(kConstFragHash, in));
    const std::vector<uint32_t> before = in;
    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_outputs_to_private(in, out));
    CHECK(in == before);
    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_priv", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);
    ShaderReflection r;
    std::string err;
    CHECK_MSG(reflect(out, r, err), err);
    CHECK_MSG(r.outputs.empty(), "the module still has " + std::to_string(r.outputs.size()) + " outputs");
    // a vertex shader has built-in outputs: refused
    std::vector<uint32_t> vs, keep = {1u, 2u};
    REQUIRE(load_hash(kVertexHash, vs));
    CHECK(!gpu::spirv_outputs_to_private(vs, keep));
    CHECK(keep.size() == 2);
}

// The geometry shader 80271a63 of the environment cube blend (one cube face per layer): a console passthrough geometry shader. Its translation sets
// the position and gl_Layer only; without the passthrough rewrite the fragment shader's Location 0 (u, v, layer) was an output nobody wrote and the
// blended cube came out as garbage (the rainbow noise on the Frigate).
NXTEST(gs_passthrough_copies_the_input_vertices) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> in;
    if (!load_hash("80271a630230f99a", in)) {
        nxtest::skip("geometry shader 80271a630230f99a not in the shader cache");
        return;
    }
    auto count_op = [](const std::vector<uint32_t>& w, uint32_t op) {
        size_t n = 0;
        for (size_t i = 5; i < w.size();) {
            const uint32_t len = w[i] >> 16;
            if (!len || i + len > w.size()) break;
            n += (w[i] & 0xffff) == op;
            i += len;
        }
        return n;
    };
    const std::vector<gpu::SpvOutputSlot> slots = {{0, gpu::SpvScalar::Float}};
    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_gs_passthrough(in, slots, out));
    CHECK_EQ(count_op(out, 62), count_op(in, 62) + 3);       // OpStore: one copy per emitted vertex
    CHECK_EQ(count_op(out, 218), size_t(3));                 // OpEmitVertex untouched

    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_gs", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);
    ShaderReflection r;
    std::string err;
    CHECK_MSG(reflect(out, r, err), err);
    CHECK(r.stage == ShaderStage::Geometry);
    const ShaderIo* o = find_io(r.outputs, 0);
    CHECK_MSG(o != nullptr, "no output at Location 0");

    // no Input at the Location: refused, output untouched; an integer slot: refused
    const std::vector<uint32_t> keep = {0xdeadbeefu, 7u};
    std::vector<uint32_t> out2 = keep;
    CHECK(!gpu::spirv_gs_passthrough(in, {{7, gpu::SpvScalar::Float}}, out2));
    CHECK(out2 == keep);
    CHECK(!gpu::spirv_gs_passthrough(in, {{0, gpu::SpvScalar::Uint}}, out2));
    CHECK(out2 == keep);
    // a vertex shader is no passthrough geometry shader
    std::vector<uint32_t> vs;
    REQUIRE(load_hash(kVertexHash, vs));
    CHECK(!gpu::spirv_gs_passthrough(vs, slots, out2));
    CHECK(out2 == keep);
}

// Skinned meshes: the vertex shader edfebf23 bitcasts its Location 1 input (RGBA8UI bone indices) to integers. The console hands it the raw bits;
// a scaled float format (3 becomes 3.0) made every bone index but 0 wrong, and with it the matrix palette lookup (the first person arm cannon
// sat out of the picture, characters were torn). The patch makes the input an integer vector and bitcasts it back.
NXTEST(int_attributes_give_the_shader_raw_bits) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> in;
    if (!load_hash("edfebf23808d2d31", in)) {
        nxtest::skip("vertex shader edfebf23808d2d31 not in the shader cache");
        return;
    }
    auto count_op = [](const std::vector<uint32_t>& w, uint32_t op) {
        size_t n = 0;
        for (size_t i = 5; i < w.size();) {
            const uint32_t len = w[i] >> 16;
            if (!len || i + len > w.size()) break;
            n += (w[i] & 0xffff) == op;
            i += len;
        }
        return n;
    };
    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_int_attributes(in, {{1, false}}, out));
    CHECK_EQ(count_op(out, 124), count_op(in, 124) + 1);     // OpBitcast: one more, the copy of the integer input
    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_intattr", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);
    ShaderReflection r;
    std::string err;
    CHECK_MSG(reflect(out, r, err), err);
    const ShaderIo* io = find_io(r.inputs, 1);
    CHECK_MSG(io != nullptr, "no input at Location 1");
    if (io) CHECK_MSG(io->type == ScalarType::Uint, std::string("Location 1 is ") + type_name(io->type) + ", want Uint");
    const ShaderIo* other = find_io(r.inputs, 0);
    if (other) CHECK(other->type == ScalarType::Float);       // the others stay floats

    // signed variant, and refusals: no such input, and a module that is not a vertex shader with that input
    std::vector<uint32_t> outs;
    REQUIRE(gpu::spirv_int_attributes(in, {{1, true}}, outs));
    CHECK_MSG(run_spirv_val(outs, "spirv_patch_intattr_s", log) == 0, log);
    const std::vector<uint32_t> keep = {0xdeadbeefu, 7u};
    std::vector<uint32_t> out2 = keep;
    CHECK(!gpu::spirv_int_attributes(in, {{9, false}}, out2));
    CHECK(out2 == keep);
}

// A shader that indexes its attributes by a computed value gets one Input array of vec4 (Locations 0..15) from the translator. Its draws used to
// be skipped (sweep: ef17e15bcbcfaa67 and seven more), so the objects they draw were missing. The array becomes Private, every Location gets its own
// Input and the entry point builds the array from them.
NXTEST(int_attributes_reach_an_indexed_attribute_array) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    std::vector<uint32_t> in;
    if (!load_hash("ef17e15bcbcfaa67", in)) {
        nxtest::skip("vertex shader ef17e15bcbcfaa67 not in the shader cache");
        return;
    }
    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_int_attributes(in, {{1, false}, {5, true}}, out));
    std::string log;
    const int rc = run_spirv_val(out, "spirv_patch_intattr_array", log);
    CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);
    ShaderReflection r;
    std::string err;
    CHECK_MSG(reflect(out, r, err), err);
    const ShaderIo* a = find_io(r.inputs, 1);
    const ShaderIo* b = find_io(r.inputs, 5);
    const ShaderIo* c = find_io(r.inputs, 2);
    CHECK_MSG(a && a->type == ScalarType::Uint, "Location 1 is not Uint");
    CHECK_MSG(b && b->type == ScalarType::Sint, "Location 5 is not Sint");
    CHECK_MSG(c && c->type == ScalarType::Float, "Location 2 is not Float");
    // a slot outside the array is refused
    std::vector<uint32_t> keep = {0xdeadbeefu, 7u}, out2 = keep;
    CHECK(!gpu::spirv_int_attributes(in, {{40, false}}, out2));
    CHECK(out2 == keep);
}

// The integer inputs of a vertex shader can be told from its code: an input read only through bitcasts to integers. These are shaders of the
// Frigate route; the slots are the ones the game's draws fed with integer formats (S24), and a shader with no such input gives none.
NXTEST(predict_int_inputs_from_the_code) {
    if (const char* why = absent_input()) {
        nxtest::skip(why);
        return;
    }
    struct Case { const char* hash; std::vector<uint32_t> locations; };
    const Case cases[] = {{"edfebf23808d2d31", {1}}, {"703a0d4c57b5b6cd", {3}}, {"c439de15f8c11afe", {2}}};
    for (const Case& c : cases) {
        std::vector<uint32_t> in;
        if (!load_hash(c.hash, in)) { nxtest::skip("a vertex shader of the route is not in the shader cache"); return; }
        const std::vector<gpu::SpvIntSlot> got = gpu::spirv_predict_int_inputs(in);
        std::vector<uint32_t> locs;
        for (const gpu::SpvIntSlot& g : got) {
            locs.push_back(g.location);
            CHECK(!g.is_signed);
        }
        std::printf("    %s: predicted %zu slot(s)\n", c.hash, locs.size());
        CHECK_MSG(locs == c.locations, std::string("predicted slots differ for ") + c.hash);
    }
    std::vector<uint32_t> plain;
    REQUIRE(load_hash(kVertexHash, plain));
    CHECK(gpu::spirv_predict_int_inputs(plain).empty());
    CHECK(gpu::spirv_predict_int_inputs(std::vector<uint32_t>{1u, 2u}).empty());
}

NXTEST(uint_samplers_rewrites_float_sampler_to_uint_with_bitcast) {
    // Minimal fragment shader with two combined image samplers at set=2 binding=129 (target) and binding=128 (untouched):
    //   OpCapability Shader
    //   OpMemoryModel Logical GLSL450
    //   OpEntryPoint Fragment %main "main"
    //   OpDecorate %v0 DescriptorSet 2
    //   OpDecorate %v0 Binding 128
    //   OpDecorate %v1 DescriptorSet 2
    //   OpDecorate %v1 Binding 129
    //   %void = OpTypeVoid
    //   %fn = OpTypeFunction %void
    //   %f32 = OpTypeFloat 32
    //   %v2f = OpTypeVector %f32 2
    //   %v4f = OpTypeVector %f32 4
    //   %img = OpTypeImage %f32 2D 0 0 0 1 Unknown
    //   %simg = OpTypeSampledImage %img
    //   %ptr = OpTypePointer UniformConstant %simg
    //   %v0 = OpVariable %ptr UniformConstant
    //   %v1 = OpVariable %ptr UniformConstant
    //   %c0 = OpConstant %f32 0
    //   %uv = OpConstantComposite %v2f %c0 %c0
    //   %main = OpFunction %void None %fn
    //   %lbl = OpLabel
    //   %l0 = OpLoad %simg %v0
    //   %s0 = OpImageSampleImplicitLod %v4f %l0 %uv
    //   %l1 = OpLoad %simg %v1
    //   %s1 = OpImageSampleImplicitLod %v4f %l1 %uv
    //   OpReturn
    //   OpFunctionEnd
    const uint32_t magic = 0x07230203u, ver = 0x00010000u, gen = 0u;
    std::vector<uint32_t> in;
    auto push = [&](std::initializer_list<uint32_t> ws) { in.insert(in.end(), ws.begin(), ws.end()); };
    push({magic, ver, gen, 20u, 0u});
    push({(2u << 16) | 17u, 1u});                             // OpCapability Shader
    push({(3u << 16) | 14u, 0u, 1u});                         // OpMemoryModel Logical GLSL450
    push({(5u << 16) | 15u, 4u, 1u, 0x6e69616du, 0u});        // OpEntryPoint Fragment %1 "main"
    push({(3u << 16) | 16u, 1u, 7u});                         // OpExecutionMode %1 OriginUpperLeft
    push({(4u << 16) | 71u, 11u, 34u, 2u});                   // %11 DescriptorSet 2
    push({(4u << 16) | 71u, 11u, 33u, 128u});                 // %11 Binding 128
    push({(4u << 16) | 71u, 12u, 34u, 2u});                   // %12 DescriptorSet 2
    push({(4u << 16) | 71u, 12u, 33u, 129u});                 // %12 Binding 129
    push({(2u << 16) | 19u, 2u});                             // %2 = OpTypeVoid
    push({(3u << 16) | 33u, 3u, 2u});                         // %3 = OpTypeFunction %2
    push({(3u << 16) | 22u, 4u, 32u});                        // %4 = OpTypeFloat 32
    push({(4u << 16) | 23u, 5u, 4u, 2u});                     // %5 = OpTypeVector %4 2
    push({(4u << 16) | 23u, 6u, 4u, 4u});                     // %6 = OpTypeVector %4 4
    push({(9u << 16) | 25u, 7u, 4u, 1u, 0u, 0u, 0u, 1u, 0u}); // %7 = OpTypeImage %4 2D 0 0 0 1 Unknown
    push({(3u << 16) | 27u, 8u, 7u});                         // %8 = OpTypeSampledImage %7
    push({(4u << 16) | 32u, 9u, 0u, 8u});                     // %9 = OpTypePointer UniformConstant %8
    push({(4u << 16) | 59u, 9u, 11u, 0u});                    // %11 = OpVariable %9 UniformConstant
    push({(4u << 16) | 59u, 9u, 12u, 0u});                    // %12 = OpVariable %9 UniformConstant
    push({(4u << 16) | 43u, 4u, 13u, 0u});                    // %13 = OpConstant %4 0
    push({(5u << 16) | 44u, 5u, 14u, 13u, 13u});              // %14 = OpConstantComposite %5 %13 %13
    push({(5u << 16) | 54u, 2u, 1u, 0u, 3u});                 // %1 = OpFunction %2 None %3
    push({(2u << 16) | 248u, 15u});                           // %15 = OpLabel
    push({(4u << 16) | 61u, 8u, 16u, 11u});                   // %16 = OpLoad %8 %11
    push({(5u << 16) | 87u, 6u, 17u, 16u, 14u});              // %17 = OpImageSampleImplicitLod %6 %16 %14
    push({(4u << 16) | 61u, 8u, 18u, 12u});                   // %18 = OpLoad %8 %12
    push({(5u << 16) | 87u, 6u, 19u, 18u, 14u});              // %19 = OpImageSampleImplicitLod %6 %18 %14
    push({(1u << 16) | 253u});                                // OpReturn
    push({(1u << 16) | 56u});                                 // OpFunctionEnd

    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_uint_samplers(in, {{2u, 129u}}, out));

    // Reflection must keep binding 128 as Float while moving binding 129 to Uint, with valid SPIR-V.
    ShaderReflection refl;
    std::string err;
    REQUIRE(reflect(out, refl, err));
    const DescriptorBinding* b128 = nullptr;
    const DescriptorBinding* b129 = nullptr;
    for (const DescriptorBinding& b : refl.bindings) {
        if (b.set == 2 && b.binding == 128) b128 = &b;
        if (b.set == 2 && b.binding == 129) b129 = &b;
    }
    REQUIRE(b128 != nullptr);
    REQUIRE(b129 != nullptr);
    CHECK(b128->image.component == ScalarType::Float);
    CHECK(b129->image.component == ScalarType::Uint);
    std::error_code ec;
    if (fs::exists(kSpirvVal, ec)) {
        std::string log;
        CHECK_MSG(run_spirv_val(out, "uint_sampler_test", log) == 0, log);
    }
}

NXTEST(uint_samplers_rewrites_opimage_fetch_pattern) {
    // Matches stencil-plane texelFetch shaders (fd91fdb8): OpLoad %simg -> OpImage %img -> OpImageFetch %v4f.
    const uint32_t magic = 0x07230203u, ver = 0x00010000u, gen = 0u;
    std::vector<uint32_t> in;
    auto push = [&](std::initializer_list<uint32_t> ws) { in.insert(in.end(), ws.begin(), ws.end()); };
    push({magic, ver, gen, 25u, 0u});
    push({(2u << 16) | 17u, 1u});                             // OpCapability Shader
    push({(3u << 16) | 14u, 0u, 1u});                         // OpMemoryModel Logical GLSL450
    push({(5u << 16) | 15u, 4u, 1u, 0x6e69616du, 0u});        // OpEntryPoint Fragment %1 "main"
    push({(3u << 16) | 16u, 1u, 7u});                         // OpExecutionMode %1 OriginUpperLeft
    push({(4u << 16) | 71u, 11u, 34u, 2u});                   // %11 DescriptorSet 2
    push({(4u << 16) | 71u, 11u, 33u, 128u});                 // %11 Binding 128
    push({(2u << 16) | 19u, 2u});                             // %2 = OpTypeVoid
    push({(3u << 16) | 33u, 3u, 2u});                         // %3 = OpTypeFunction %2
    push({(3u << 16) | 22u, 4u, 32u});                        // %4 = OpTypeFloat 32
    push({(4u << 16) | 23u, 6u, 4u, 4u});                     // %6 = OpTypeVector %4 4
    push({(4u << 16) | 21u, 12u, 32u, 1u});                   // %12 = OpTypeInt 32 1
    push({(4u << 16) | 23u, 13u, 12u, 2u});                   // %13 = OpTypeVector %12 2
    push({(9u << 16) | 25u, 7u, 4u, 1u, 0u, 0u, 0u, 1u, 0u}); // %7 = OpTypeImage %4 2D 0 0 0 1 Unknown
    push({(3u << 16) | 27u, 8u, 7u});                         // %8 = OpTypeSampledImage %7
    push({(4u << 16) | 32u, 9u, 0u, 8u});                     // %9 = OpTypePointer UniformConstant %8
    push({(4u << 16) | 59u, 9u, 11u, 0u});                    // %11 = OpVariable %9 UniformConstant
    push({(4u << 16) | 43u, 12u, 14u, 0u});                   // %14 = OpConstant %12 0
    push({(5u << 16) | 44u, 13u, 15u, 14u, 14u});             // %15 = OpConstantComposite %13 %14 %14
    push({(5u << 16) | 54u, 2u, 1u, 0u, 3u});                 // %1 = OpFunction %2 None %3
    push({(2u << 16) | 248u, 16u});                           // %16 = OpLabel
    push({(4u << 16) | 61u, 8u, 17u, 11u});                   // %17 = OpLoad %8 %11
    push({(4u << 16) | 100u, 7u, 18u, 17u});                  // %18 = OpImage %7 %17
    push({(7u << 16) | 95u, 6u, 19u, 18u, 15u, 2u, 14u});     // %19 = OpImageFetch %6 %18 %15 Lod %14
    push({(5u << 16) | 81u, 4u, 20u, 19u, 0u});               // %20 = OpCompositeExtract %4 %19 0
    push({(1u << 16) | 253u});                                // OpReturn
    push({(1u << 16) | 56u});                                 // OpFunctionEnd

    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_uint_samplers(in, {{2u, 128u}}, out));
    ShaderReflection refl;
    std::string err;
    REQUIRE(reflect(out, refl, err));
    REQUIRE(refl.bindings.size() == 1);
    CHECK(refl.bindings[0].image.component == ScalarType::Uint);
    std::error_code ec;
    if (fs::exists(kSpirvVal, ec)) {
        std::string log;
        CHECK_MSG(run_spirv_val(out, "uint_opimage_fetch_test", log) == 0, log);
    }
}

// The Maxwell -> SPIR-V structurizer fallthrough: a predicated switch case ends with a plain branch into the default/merge block,
// which then wipes the case's outputs (`flag = false; out_a = 0; out_b = 0`). The synthetic module below is the shape XC3's
// particle-simulator vertex shaders have; the rewrite must store the case predicate into the flag and run the default block only
// for `if (flag)`. A module of the same size whose merge does not start with `flag = false` is left alone (no false positives).
NXTEST(switch_fallthrough_guards_the_default_block) {
    // ids: 1 void, 2 fn type, 3 bool, 4 int32, 5 float, 6 ptr bool, 7 ptr int, 8 ptr float, 9 false, 10 int 0, 11 f0, 12 f1, 13 f2
    //      30 flag, 31 pred, 32 sel, 33 out_a, 34 out_b; labels 20 entry, 21 select, 22 case, 23 if_a, 24 join_a, 25 if_b,
    //      26 case_tail, 27 def (the merge), 28 done; value ids 40..47
    auto build = [](bool flag_first) {
        std::vector<uint32_t> in;
        auto push = [&](std::initializer_list<uint32_t> ws) { in.insert(in.end(), ws.begin(), ws.end()); };
        push({0x07230203u, 0x00010000u, 0u, 100u, 0u});
        push({(2u << 16) | 17u, 1u});                       // OpCapability Shader
        push({(3u << 16) | 14u, 0u, 1u});                   // OpMemoryModel Logical GLSL450
        push({(5u << 16) | 15u, 0u, 14u, 0x6e69616du, 0u}); // OpEntryPoint Vertex %14 "main"
        push({(2u << 16) | 19u, 1u});                       // %1 = OpTypeVoid
        push({(3u << 16) | 33u, 2u, 1u});                   // %2 = OpTypeFunction %1
        push({(2u << 16) | 20u, 3u});                       // %3 = OpTypeBool
        push({(4u << 16) | 21u, 4u, 32u, 1u});              // %4 = OpTypeInt 32 1
        push({(3u << 16) | 22u, 5u, 32u});                  // %5 = OpTypeFloat 32
        push({(4u << 16) | 32u, 6u, 7u, 3u});               // %6 = OpTypePointer Function %3
        push({(4u << 16) | 32u, 7u, 7u, 4u});               // %7 = OpTypePointer Function %4
        push({(4u << 16) | 32u, 8u, 7u, 5u});               // %8 = OpTypePointer Function %5
        push({(3u << 16) | 42u, 3u, 9u});                   // %9 = OpConstantFalse %3
        push({(4u << 16) | 43u, 4u, 10u, 0u});              // %10 = OpConstant %4 0
        push({(4u << 16) | 43u, 5u, 11u, 0x00000000u});     // %11 = OpConstant %5 0.0
        push({(4u << 16) | 43u, 5u, 12u, 0x3f800000u});     // %12 = OpConstant %5 1.0
        push({(4u << 16) | 43u, 5u, 13u, 0x40000000u});     // %13 = OpConstant %5 2.0
        push({(5u << 16) | 54u, 1u, 14u, 0u, 2u});          // %14 = OpFunction %1 None %2
        push({(2u << 16) | 248u, 20u});                     // %20 = OpLabel
        push({(4u << 16) | 59u, 6u, 30u, 7u});              // %30 = OpVariable Function (flag)
        push({(4u << 16) | 59u, 6u, 31u, 7u});              // %31 = OpVariable Function (pred)
        push({(4u << 16) | 59u, 7u, 32u, 7u});              // %32 = OpVariable Function (sel)
        push({(4u << 16) | 59u, 8u, 33u, 7u});              // %33 = OpVariable Function (out_a)
        push({(4u << 16) | 59u, 8u, 34u, 7u});              // %34 = OpVariable Function (out_b)
        push({(3u << 16) | 62u, 30u, 9u});                  // OpStore %flag %false
        push({(3u << 16) | 62u, 32u, 10u});                 // OpStore %sel 0
        push({(2u << 16) | 249u, 21u});                     // OpBranch %21
        push({(2u << 16) | 248u, 21u});                     // %21 = OpLabel
        push({(4u << 16) | 61u, 3u, 40u, 30u});             // %40 = OpLoad %bool %flag
        push({(4u << 16) | 168u, 3u, 41u, 40u});            // %41 = OpLogicalNot %bool %40
        push({(3u << 16) | 247u, 27u, 0u});                 // OpSelectionMerge %27 None
        push({(4u << 16) | 250u, 41u, 22u, 27u});           // OpBranchConditional %41 %22 %27
        push({(2u << 16) | 248u, 22u});                     // %22 = OpLabel (case)
        push({(4u << 16) | 61u, 4u, 42u, 32u});             // %42 = OpLoad %int %sel
        push({(5u << 16) | 171u, 3u, 43u, 42u, 10u});       // %43 = OpINotEqual %bool %42 %10
        push({(3u << 16) | 62u, 31u, 43u});                 // OpStore %pred %43
        push({(4u << 16) | 61u, 3u, 44u, 31u});             // %44 = OpLoad %bool %pred
        push({(4u << 16) | 168u, 3u, 45u, 44u});            // %45 = OpLogicalNot %bool %44
        push({(3u << 16) | 247u, 24u, 0u});                 // OpSelectionMerge %24 None
        push({(4u << 16) | 250u, 45u, 23u, 24u});           // OpBranchConditional %45 %23 %24
        push({(2u << 16) | 248u, 23u});                     // %23 = OpLabel
        push({(3u << 16) | 62u, 33u, 12u});                 // OpStore %out_a 1.0
        push({(2u << 16) | 249u, 24u});                     // OpBranch %24
        push({(2u << 16) | 248u, 24u});                     // %24 = OpLabel
        push({(4u << 16) | 61u, 3u, 46u, 31u});             // %46 = OpLoad %bool %pred
        push({(4u << 16) | 168u, 3u, 47u, 46u});            // %47 = OpLogicalNot %bool %46
        push({(3u << 16) | 247u, 26u, 0u});                 // OpSelectionMerge %26 None
        push({(4u << 16) | 250u, 47u, 25u, 26u});           // OpBranchConditional %47 %25 %26
        push({(2u << 16) | 248u, 25u});                     // %25 = OpLabel
        push({(3u << 16) | 62u, 34u, 13u});                 // OpStore %out_b 2.0
        push({(2u << 16) | 249u, 26u});                     // OpBranch %26
        push({(2u << 16) | 248u, 26u});                     // %26 = OpLabel
        push({(2u << 16) | 249u, 27u});                     // OpBranch %27 (the buggy fallthrough)
        push({(2u << 16) | 248u, 27u});                     // %27 = OpLabel (default / merge)
        push({(3u << 16) | 62u, flag_first ? 30u : 33u, flag_first ? 9u : 11u});  // OpStore %flag %false (out_a = 0.0 negative)
        push({(3u << 16) | 62u, 33u, 11u});                 // OpStore %out_a 0.0
        push({(3u << 16) | 62u, 34u, 11u});                 // OpStore %out_b 0.0
        push({(2u << 16) | 249u, 28u});                     // OpBranch %28
        push({(2u << 16) | 248u, 28u});                     // %28 = OpLabel
        push({(1u << 16) | 253u});                          // OpReturn
        push({(1u << 16) | 56u});                           // OpFunctionEnd
        return in;
    };
    auto instructions = [](const std::vector<uint32_t>& w, std::vector<std::pair<size_t, uint32_t>>* out) {
        for (size_t i = 5; i < w.size();) {
            const uint32_t len = w[i] >> 16;
            if (!len || i + len > w.size()) return false;
            out->emplace_back(i, w[i] & 0xffffu);
            i += len;
        }
        return true;
    };

    // the shape as emitted: refused, the module untouched
    std::vector<uint32_t> negative = build(false), negative_out;
    CHECK(!gpu::spirv_fix_switch_fallthrough(negative, negative_out));
    CHECK(negative_out.empty());

    std::vector<uint32_t> in = build(true);
    const std::vector<uint32_t> before = in;
    std::vector<uint32_t> out;
    REQUIRE(gpu::spirv_fix_switch_fallthrough(in, out));
    CHECK_MSG(in == before, "the input module was modified");
    // the patch adds a load/store (7 words), the guard (13 words) and replaces the merge's branch with branch/label/branch (+4)
    CHECK_EQ(out.size(), in.size() + 24);
    CHECK_EQ(out[3], 104u);   // four new ids
    // idempotent: the patched module no longer has the shape
    std::vector<uint32_t> again;
    CHECK(!gpu::spirv_fix_switch_fallthrough(out, again));

    // the flag is stored three times: the entry's false, the predicate the case tail propagates, and the default's false reset
    std::vector<std::pair<size_t, uint32_t>> ops;
    REQUIRE(instructions(out, &ops));
    std::vector<uint32_t> flag_stores;
    for (const auto& [at, op] : ops)
        if (op == 62u && out[at + 1] == 30u) flag_stores.push_back(out[at + 2]);
    CHECK_EQ(flag_stores.size(), size_t(3));
    if (flag_stores.size() == 3) {
        CHECK_EQ(std::count(flag_stores.begin(), flag_stores.end(), 9u), std::ptrdiff_t(2));      // %false, entry and default
        const auto pred_store = std::find_if(flag_stores.begin(), flag_stores.end(), [](uint32_t v) { return v != 9u; });
        REQUIRE(pred_store != flag_stores.end());
        bool from_pred = false;
        for (const auto& [at, op] : ops)
            if (op == 61u && out[at + 2] == *pred_store && out[at + 3] == 31u) from_pred = true;    // OpLoad %pred
        CHECK_MSG(from_pred, "the case tail does not store `flag = pred`");
    }
    // the default block is now the body of `if (flag)`: label %27, load flag, selection merge, branch conditional, label
    size_t def_at = 0;
    for (const auto& [at, op] : ops)
        if (op == 248u && out[at + 1] == 27u) def_at = at;
    REQUIRE(def_at != 0);
    const size_t at_load = def_at + 2, at_merge = def_at + 6, at_bc = def_at + 9, at_body = def_at + 13;
    REQUIRE(at_body + 6 <= out.size());
    CHECK_EQ(out[at_load] & 0xffffu, 61u);           // OpLoad
    CHECK_EQ(out[at_load + 1], 3u);                  // bool
    CHECK_EQ(out[at_load + 3], 30u);                 // %flag
    CHECK_EQ(out[at_merge] & 0xffffu, 247u);         // OpSelectionMerge
    CHECK_EQ(out[at_bc] & 0xffffu, 250u);            // OpBranchConditional
    CHECK_EQ(out[at_bc + 1], out[at_load + 2]);      // on the loaded flag
    CHECK_EQ(out[at_bc + 3], out[at_merge + 1]);     // false -> the selection's merge
    CHECK_EQ(out[at_body] & 0xffffu, 248u);          // the guarded body is a label
    CHECK_EQ(out[at_bc + 2], out[at_body + 1]);      // true  -> that label
    // the original default instructions are inside that body: its first instruction is the flag reset
    CHECK_EQ(out[at_body + 2] & 0xffffu, 62u);       // OpStore
    CHECK_EQ(out[at_body + 3], 30u);                 // %flag

    if (const char* tool = host_spirv_val(); tool && *tool) {
        std::string log;
        const int rc = run_spirv_val_tool(tool, out, "switch_fallthrough_test", log);
        CHECK_MSG(rc == 0, "spirv-val exit " + std::to_string(rc) + ": " + log);
    }
}
