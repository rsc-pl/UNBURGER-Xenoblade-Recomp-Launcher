// SPDX-License-Identifier: GPL-3.0-or-later
// NVNprogram: the host Program object (nvn_core.h) behind the 0xC0-byte guest object, and the entry points that set its
// stages. SetShaders takes each NVNshaderData{data, control}: data is the GPU address of the code block (a host pointer into
// the game's pool), control the control section. The shader cache (nvn_shaders.h) gives the ShaderInfo of the block; its
// NVN stage comes from the SPIR-V execution model. A block the cache cannot translate leaves the program unlinked.
//
// Signatures: the five entries in work/nvn/sigs.txt use those types. nvnProgramSetSampleShading has no signature in sigs.txt
// (table entry '?'): assumed void(NVNprogram*, int), the argument order smo-recomp runtime/gfx/nvn_gl.c (GPL-3.0) uses
// (layout/defaults checked, no code copied). nvnProgramSetShadersExt(NVNprogram*, int count, entries): 0x18-byte entries whose first
// two words are NVNshaderData's {data, control}; the third word is not used here. Stride from ACNH 3.0.3 main+0x24d9a8 (the caller
// fills the array with `mov w24, #0x18`), as ACNHRecomp (MIT) found. nvnProgramSetSubroutineLinkage is accepted and ignored: the back end has no subroutine support.
#include <algorithm>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <filesystem>
#include <mutex>
#include <set>
#include <cstring>
#include <string>

#include "nvn_core.h"
#include "nvn_gpu.h"
#include "nvn_impl.h"
#include "nvn_shaders.h"
#include "nxrt/config.h"
#include "nxrt/gauge.h"
#include "nxrt/log.h"

namespace nxrt::nvn {
using namespace be;
namespace {

// Live programs (nxrt/gauge.h): from Initialize to Finalize, or to an Initialize over the program.
nxrt::GaugeCounter g_programs("nvn.programs");

static_assert(sizeof(GuestHeader) <= sizeof(NVNprogram), "program header fits the NVN object");

// Blocks larger than this are not hashed for a log key (a corrupt control section must not make us read far).
constexpr uint32_t kMaxLogHashBytes = 16u << 20;

// NVN stage index of a translated stage (NVNshaderStage values); -1 for a stage the back end does not know.
int nvn_stage_of(ShaderStage s) {
    switch (s) {
        case ShaderStage::Vertex: return 0;
        case ShaderStage::Fragment: return 1;
        case ShaderStage::Geometry: return 2;
        case ShaderStage::TessControl: return 3;
        case ShaderStage::TessEval: return 4;
        case ShaderStage::Compute: return 5;
        default: return -1;
    }
}

// The 16 hex digits of a shader hash as a number. 0 if the text is not hex.
uint64_t parse_hash(const std::string& hex) {
    uint64_t v = 0;
    for (char ch : hex) {
        uint64_t d;
        if (ch >= '0' && ch <= '9') d = static_cast<uint64_t>(ch - '0');
        else if (ch >= 'a' && ch <= 'f') d = static_cast<uint64_t>(ch - 'a' + 10);
        else if (ch >= 'A' && ch <= 'F') d = static_cast<uint64_t>(ch - 'A' + 10);
        else return 0;
        v = (v << 4) | d;
    }
    return v;
}

// True the first time a key is seen: the log line of a missing shader is written once per hash.
bool first_report(const std::string& key) {
    static std::mutex mu;
    static std::set<std::string> seen;
    std::lock_guard<std::mutex> lk(mu);
    return seen.insert(key).second;
}

// The key of a block the cache could not load: its hash when the control section is sane, else the control address.
std::string missing_key(const uint8_t* code, const uint8_t* control) {
    const ShaderControl c = read_control(control);
    if (c.valid && c.code_size != 0 && c.code_size <= kMaxLogHashBytes) return shader_hash(code, c.code_size);
    char buf[40];
    std::snprintf(buf, sizeof buf, "control@%p", static_cast<const void*>(control));
    return buf;
}

// [nvn] shader_dump = 1 (NXRT_NVN_SHADER_DUMP, debug): write the code area and the control section of every block the cache
// cannot resolve into shader_dump/ under the working directory. The file names are the cache's own key, so a
// dumped pair feeds the translator unchanged, and a run on another archive collects exactly the blocks that one asks for.
void dump_missing(const std::string& key, const uint8_t* code, const uint8_t* control) {
    static const bool on = config_get_bool("nvn", "shader_dump", false);
    if (!on) return;
    static bool made = false;
    if (!made) {
        std::error_code ec;
        std::filesystem::create_directories("shader_dump", ec);
        made = true;
    }
    const ShaderControl c = read_control(control);
    const size_t code_size = c.valid ? c.code_size : 0;
    const size_t ctrl_size = c.nvn2 ? 0xd8u : 0x848u;
    char path[64];
    std::snprintf(path, sizeof path, "shader_dump/code_%s.bin", key.c_str());
    if (std::FILE* f = std::fopen(path, "wb")) {
        if (code_size) std::fwrite(code, 1, code_size, f);
        std::fclose(f);
    }
    std::snprintf(path, sizeof path, "shader_dump/ctrl_%s.bin", key.c_str());
    if (std::FILE* f = std::fopen(path, "wb")) {
        std::fwrite(control, 1, ctrl_size, f);
        std::fclose(f);
    }
    NXLOG_I("nvn", "shader dumped: %s (code %zu bytes, %s control %zu bytes)", key.c_str(), code_size,
            c.nvn2 ? "NVN2" : "NVN", ctrl_size);
}

void report_missing(const uint8_t* code, const uint8_t* control) {
    if (!code || !control) {
        if (first_report("null")) NXLOG_W("nvn", "nvnProgramSetShaders: a stage has no code or control address; program not linked");
        return;
    }
    const std::string key = missing_key(code, control);
    dump_missing(key, code, control);
    if (first_report(key)) NXLOG_W("nvn", "nvnProgramSetShaders: no translated shader for block %s; program not linked", key.c_str());
}

NVNboolean nvnProgramInitialize(NVNprogram* program, NVNdevice* device) {
    (void)device;   // the program needs no device state of its own
    if (!program) return 0;
    const bool was_live = host_of<Program>(program) != nullptr;   // initialised over a live program: replaced, not added
    bind_guest(program, new Program());
    if (!was_live) g_programs.add(1);
    return 1;
}

void nvnProgramFinalize(NVNprogram* program) {
    if (!host_of<Program>(program)) return;
    g_programs.sub(1);
    unbind_guest(program);
}

void nvnProgramSetDebugLabel(NVNprogram* program, const char* label) {
    if (Program* p = host_of<Program>(program)) p->label = label ? label : "";
}

NVNboolean nvnProgramSetShaders(NVNprogram* program, int count, const NVNshaderData* shaders) {
    Program* p = host_of<Program>(program);
    if (!p) return 0;
    for (int s = 0; s < 6; ++s) {
        p->stage[s] = nullptr;
        p->code_hash[s] = 0;
        p->missing_hash[s] = 0;
    }
    p->missing[0] = 0;
    p->missing_hash_count = 0;
    p->relinkable = false;
    p->ondemand_wait_serial = 0xFFFFFFFFu;
    ++p->serial;
    p->linked = false;
    p->gpl_bound.store(0, std::memory_order_relaxed);
    if (count > 0 && !shaders) return 0;

    bool all_found = true;
    bool addresses_ok = true;     // every stage had a code and a control address (the block is just not in the cache)
    bool relinkable = count > 0;  // every failed stage was only a cache miss, so an on-demand translation can fix it
    for (int k = 0; k < count; ++k) {
        const uint8_t* code = host_ptr(shaders[k].data);
        const uint8_t* control = static_cast<const uint8_t*>(shaders[k].control);
        const ShaderInfo* si = (code && control) ? shader_cache().find(code, control) : nullptr;
        if (!si) {
            report_missing(code, control);
            if (code && control) {   // remembered for the trace of the program's binds and dispatches
                const std::string key = missing_key(code, control);
                const size_t used = std::strlen(p->missing);
                std::snprintf(p->missing + used, sizeof p->missing - used, "%s%s", used ? "," : "", key.c_str());
                const ShaderControl c = read_control(control);
                if (c.valid && c.code_size != 0 && c.code_size <= kMaxLogHashBytes) {
                    if (p->missing_hash_count < 6) p->missing_hash[p->missing_hash_count++] = parse_hash(key);
                } else {
                    relinkable = false;   // the block itself is unreadable: no translation can name it
                }
            } else {
                relinkable = false;
            }
            all_found = false;
            if (!code || !control) addresses_ok = false;
            continue;
        }
        const int stage = nvn_stage_of(si->stage);
        if (stage < 0) {
            if (first_report("stage:" + si->hash))
                NXLOG_W("nvn", "nvnProgramSetShaders: block %s is a stage the back end does not run; program not linked", si->hash.c_str());
            all_found = false;
            relinkable = false;   // a stage the back end does not run cannot be fixed by translating it again
            continue;
        }
        p->stage[stage] = si;
        p->code_hash[stage] = parse_hash(si->hash);
    }
    p->linked = all_found;
    p->relinkable = !all_found && relinkable && p->missing_hash_count > 0;
    if (all_found && gpu::active()) gpu::prewarm_program_shaders(p->stage);
    // A block missing from the shader cache leaves the program unlinked (its draws are skipped). The call still reports success: the game treats a
    // failed SetShaders as "shader not built" and rebuilds it (programs, buffer allocations out of its pool allocator) on every bind, which costs
    // milliseconds per attempt under the allocator's lock and grows without bound (S18). [nvn] accept_unlinked = 0 restores the old return value.
    static const bool accept_unlinked = config_get_bool("nvn", "accept_unlinked", true);
    return (all_found || (accept_unlinked && addresses_ok)) ? 1 : 0;
}

// The Ext entry: NVNshaderData plus one more word (see the header comment).
struct ShaderDataExt {
    NVNshaderData base;
    uint64_t extra;
};
static_assert(sizeof(ShaderDataExt) == 0x18, "nvnProgramSetShadersExt entries are 0x18 bytes");

NVNboolean nvnProgramSetShadersExt(NVNprogram* program, int count, const ShaderDataExt* shaders) {
    if (count > 0 && !shaders) return nvnProgramSetShaders(program, count, nullptr);
    NVNshaderData plain[6]{};
    if (count < 0 || count > 6) {
        NXLOG_W("nvn", "nvnProgramSetShadersExt: %d stages (at most 6)", count);
        return 0;
    }
    for (int k = 0; k < count; ++k) plain[k] = shaders[k].base;
    return nvnProgramSetShaders(program, count, plain);
}

NVNboolean nvnProgramSetSubroutineLinkage(NVNprogram* program, int stage, const NVNsubroutineLinkageMapPtr* map) {
    (void)stage;
    (void)map;
    if (!host_of<Program>(program)) return 0;
    if (first_report("subroutine-linkage")) NXLOG_W("nvn", "nvnProgramSetSubroutineLinkage: subroutines are not supported; the linkage is ignored");
    return 1;
}

// Assumed signature (see the header comment). The back end keeps no sample-shading state yet, so this only validates.
void nvnProgramSetSampleShading(NVNprogram* program, int mode) {
    (void)mode;
    if (!host_of<Program>(program)) return;
}

// NVN 55 name the game asks for and never calls (signature assumed): the sub-tile size is not modelled; it reports 0 x 0.
int nvnProgramGetSubtileSize(const NVNprogram*, int* width, int* height) {
    if (width) *width = 0;
    if (height) *height = 0;
    return 0;
}

// NVN2's program builder (not in the NVN1 table). nn::gfx 22.2 builds every program with SetDefaults, SetDevice, SetShaders and
// nvnProgramInitializeFromBuilder, which replaces nvnProgramInitialize + nvnProgramSetShaders and must return 1 (Fortune's Weave main
// 0x604CB8-0x604D40, a 0x80-byte zeroed builder on the stack). The sdk keeps the shader count and array at +0x28/+0x30
// The other fields are this layout's own. The builder only holds pointers: the array is read at initialise time.
struct ProgramBuilder {
    NVNdevice* device;                  // +0x00
    int32_t sample_shading;             // +0x08
    int32_t linkage_count;              // +0x0C
    const void* linkage;                // +0x10
    uint64_t reserved[2];               // +0x18
    int32_t shader_count;               // +0x28
    int32_t pad;
    const NVNshaderData* shaders;       // +0x30
};
static_assert(sizeof(ProgramBuilder) <= 0x40, "within the bytes the game gives the builder");

void nvnProgramBuilderSetDefaults(ProgramBuilder* b) {
    if (b) std::memset(b, 0, sizeof *b);
}
void nvnProgramBuilderSetDevice(ProgramBuilder* b, NVNdevice* device) { if (b) b->device = device; }
NVNdevice* nvnProgramBuilderGetDevice(const ProgramBuilder* b) { return b ? b->device : nullptr; }
void nvnProgramBuilderSetShaders(ProgramBuilder* b, int count, const NVNshaderData* shaders) {
    if (!b) return;
    b->shader_count = count;
    b->shaders = shaders;
}
const NVNshaderData* nvnProgramBuilderGetShaders(const ProgramBuilder* b) { return b ? b->shaders : nullptr; }
int nvnProgramBuilderGetShaderCount(const ProgramBuilder* b) { return b ? b->shader_count : 0; }
void nvnProgramBuilderSetSampleShading(ProgramBuilder* b, int mode) { if (b) b->sample_shading = mode; }
int nvnProgramBuilderGetSampleShading(const ProgramBuilder* b) { return b ? b->sample_shading : 0; }
void nvnProgramBuilderSetSubroutineLinkage(ProgramBuilder* b, int count, const void* linkage) {
    if (!b) return;
    b->linkage_count = count;
    b->linkage = linkage;
}
const void* nvnProgramBuilderGetSubroutineLinkage(const ProgramBuilder* b) { return b ? b->linkage : nullptr; }
int nvnProgramBuilderGetSubroutineLinkageCount(const ProgramBuilder* b) { return b ? b->linkage_count : 0; }

NVNboolean nvnProgramInitializeFromBuilder(NVNprogram* program, const ProgramBuilder* b) {
    if (!program || !b) return 0;
    if (!nvnProgramInitialize(program, b->device)) return 0;
    if (b->linkage_count > 0 && first_report("subroutine-linkage"))
        NXLOG_W("nvn", "nvnProgramInitializeFromBuilder: subroutines are not supported; the linkage is ignored");
    nvnProgramSetSampleShading(program, b->sample_shading);
    return nvnProgramSetShaders(program, b->shader_count, b->shaders);
}

}  // namespace

// [nvn] ondemand: a program SetShaders left unlinked because a block was not in the cache is linked again when the
// translation arrives. Only the hashes are remembered (the game may reuse the code/control pool), so this is a map
// lookup per missing stage. Called by the replay before the draw/dispatch that needs the program.
bool relink_program(be::Program* p) {
    if (!p) return false;
    if (p->linked) return true;
    if (!p->relinkable || p->missing_hash_count == 0 || p->missing_hash_count > 6) return false;
    ShaderCache& cache = shader_cache();
    const ShaderInfo* found[6] = {};
    for (uint8_t i = 0; i < p->missing_hash_count; ++i) {
        char hex[17];
        std::snprintf(hex, sizeof hex, "%016llx", static_cast<unsigned long long>(p->missing_hash[i]));
        const ShaderInfo* si = cache.find_by_hash(hex);
        if (!si) return false;
        const int st = nvn_stage_of(si->stage);
        if (st < 0 || st >= 6) return false;
        if (p->stage[st] && p->stage[st] != si) return false;   // two blocks claim one stage: not this program's fix
        found[st] = si;
    }
    for (int st = 0; st < 6; ++st) {
        if (!found[st]) continue;
        p->stage[st] = found[st];
        p->code_hash[st] = parse_hash(found[st]->hash);
    }
    p->missing_hash_count = 0;
    p->missing[0] = 0;
    p->linked = true;
    p->gpl_bound.store(0, std::memory_order_relaxed);   // the shader parts were never queued for this program
    if (gpu::active()) gpu::program_bound(p->stage);
    NXLOG_I("nvn", "program %s: linked when its on-demand translation arrived", p->label.empty() ? "(no label)" : p->label.c_str());
    return true;
}

// Bounded first-use wait: at most once per SetShaders serial, then the cheap relink above on later binds. A block the
// harness cannot translate ends Failed, so wait_ondemand() returns at once and the draw is skipped as before (the
// block stays in the dump folder for Setup); no unbounded retry and no render-thread lock is held while the harness runs.
bool wait_and_relink_program(be::Program* p) {
    if (!p) return false;
    if (p->linked) return true;
    if (!p->relinkable || p->missing_hash_count == 0) return false;
    if (relink_program(p)) return true;
    ShaderCache& cache = shader_cache();
    if (!cache.ondemand_enabled()) return false;
    if (p->ondemand_wait_serial == p->serial) return false;   // already spent this program version's wait
    p->ondemand_wait_serial = p->serial;
    const int budget = static_cast<int>(std::clamp<int64_t>(nxrt::config_get_int("nvn", "ondemand_wait_ms", 2000), 0, 30000));
    if (budget <= 0) return false;
    const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(budget);
    for (uint8_t i = 0; i < p->missing_hash_count; ++i) {
        const auto left = std::chrono::duration_cast<std::chrono::milliseconds>(deadline - std::chrono::steady_clock::now()).count();
        if (left <= 0) break;
        char hex[17];
        std::snprintf(hex, sizeof hex, "%016llx", static_cast<unsigned long long>(p->missing_hash[i]));
        cache.wait_ondemand(hex, static_cast<int>(left));
    }
    return relink_program(p);
}

void register_api_program() {
    NVN_REG(nvnProgramGetSubtileSize);
    NVN_REG(nvnProgramInitialize);
    NVN_REG(nvnProgramFinalize);
    NVN_REG(nvnProgramSetDebugLabel);
    NVN_REG(nvnProgramSetShaders);
    NVN_REG(nvnProgramSetShadersExt);
    NVN_REG(nvnProgramSetSubroutineLinkage);
    NVN_REG(nvnProgramSetSampleShading);
    NVN2_REG(nvnProgramBuilderSetDefaults);
    NVN2_REG(nvnProgramBuilderSetDevice);
    NVN2_REG(nvnProgramBuilderGetDevice);
    NVN2_REG(nvnProgramBuilderSetShaders);
    NVN2_REG(nvnProgramBuilderGetShaders);
    NVN2_REG(nvnProgramBuilderGetShaderCount);
    NVN2_REG(nvnProgramBuilderSetSampleShading);
    NVN2_REG(nvnProgramBuilderGetSampleShading);
    NVN2_REG(nvnProgramBuilderSetSubroutineLinkage);
    NVN2_REG(nvnProgramBuilderGetSubroutineLinkage);
    NVN2_REG(nvnProgramBuilderGetSubroutineLinkageCount);
    NVN2_REG(nvnProgramInitializeFromBuilder);
}

}  // namespace nxrt::nvn
