// SPDX-License-Identifier: GPL-3.0-or-later
// The pipeline key-file record codec, shared by the prewarm (nvn_prewarm.cpp) and shader preparation (nvn_gpl.cpp).
//
// A record is one pipeline a draw asked for: the code hashes of its shader stages and the bytes of its GraphicsKey
// after the shader pointers. The prewarm builds every record whole from boot. Shader preparation builds the
// part-expressible records from pipeline-library parts and the whole-only ones (stream-out, no fragment stage) whole,
// so both sides read the same file with exactly this layout and this digest. One definition, so a change to the
// byte layout cannot make the two disagree.
#pragma once

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

#include "nvn_pipeline.h"

namespace nxrt::nvn::be::gpu {
namespace keyfile {

constexpr char kMagic[8] = {'N', 'X', 'P', 'K', 'E', 'Y', 'S', '2'};
constexpr size_t kStageBytes = sizeof(const ShaderInfo*) * 3;
// The key after the shader pointers, up to (not including) the tessellation stages: tessellated keys are never recorded.
constexpr size_t kRestBytes = offsetof(GraphicsKey, tess) - kStageBytes;
static_assert(offsetof(GraphicsKey, stage) == 0, "the shader pointers come first in GraphicsKey");
static_assert(offsetof(GraphicsKey, color_format) == kStageBytes, "the plain key bytes follow the shader pointers");
static_assert(sizeof(const ShaderInfo*) == sizeof(uint64_t), "the record layout assumes 64-bit pointers");
constexpr size_t kMaxRecords = 400000;

// A compute pipeline has no baked graphics state: its key is one compute shader and the program layout that
// shader's reflection produces. The record reuses the graphics size; the geometry hash slot carries this
// marker so a reader that predates compute records never mistakes one for a graphics key.
constexpr uint64_t kComputeKind = 0x434f4d5055544531ull;  // "COMPUTE1"

// Offsets of the record bytes shader preparation reads: the raster state a recorded draw used and the two flags that
// make a key whole-only.
constexpr size_t kPolyOff = offsetof(GraphicsKey, polygon_mode) - kStageBytes;
constexpr size_t kClampOff = offsetof(GraphicsKey, depth_clamp) - kStageBytes;
constexpr size_t kNegOff = offsetof(GraphicsKey, depth_neg_one) - kStageBytes;
constexpr size_t kPatchOff = offsetof(GraphicsKey, patch_control_points) - kStageBytes;
constexpr size_t kXfbOff = offsetof(GraphicsKey, xfb) - kStageBytes;
constexpr size_t kToneMapOff = offsetof(GraphicsKey, sdr_tone_map) - kStageBytes;

struct KeyRecord {
    uint64_t h[3];                  // code hashes of vertex, fragment, geometry (0 = stage absent)
    uint64_t uint_samplers;         // fragment refl.bindings bitmask rewritten to usampler (nvn_replay.cpp)
    uint8_t rest[kRestBytes];       // the key after the shader pointers, byte for byte
};
static_assert(sizeof(KeyRecord) == 32 + kRestBytes, "key file record layout");

// A compute record carries the marker in the geometry hash slot; no graphics key has a geometry hash there.
inline bool is_compute_record(const KeyRecord& r) {
    return r.h[0] != 0 && r.h[1] == 0 && r.h[2] == kComputeKind;
}

// A pipeline create faster than this did not compile shader code: the driver already had the blob (its on-disk
// VkPipelineCache). Both the preparation and the prewarm classify with this one threshold so their logs agree.
constexpr double kDriverCacheHitMs = 2.0;

inline uint64_t parse_hash(const std::string& hex) {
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

inline std::string hex16(uint64_t h) {
    char b[20];
    std::snprintf(b, sizeof b, "%016llx", static_cast<unsigned long long>(h));
    return b;
}

// A content digest of one record (order of appends does not matter to the caller: the digest covers the record as it
// is stored, and readers dedupe before using it).
inline uint64_t digest(const KeyRecord& r) {
    uint64_t d = 1469598103934665603ull;
    auto mix = [&d](uint8_t b) { d = (d ^ b) * 1099511628211ull; };
    for (int i = 0; i < 3; ++i)
        for (int k = 0; k < 8; ++k) mix(static_cast<uint8_t>(r.h[i] >> (8 * k)));
    for (int k = 0; k < 8; ++k) mix(static_cast<uint8_t>(r.uint_samplers >> (8 * k)));
    for (size_t i = 0; i < kRestBytes; ++i) mix(r.rest[i]);
    return d;
}

// A stream-out key runs no fragment stage: nvn_replay.cpp leaves the fragment shader out of such a key and its layout,
// so one vertex/geometry pair is one pipeline under whatever fragment shader the game had bound. Records written
// before that (an older key file, a shipped seed) still carry that fragment shader in h[1] and the fields only it
// decides; the draw now asks for the key without them, so anything building the record would build a pipeline it can
// never hand out. Drop those fields here, before any dedupe, so every such record becomes the key the draw asks for and
// the copies that differed only in the bound fragment shader become one.
inline void normalise_xfb(KeyRecord& r) {
    if (!r.rest[kXfbOff]) return;
    r.h[1] = 0;
    r.uint_samplers = 0;
    r.rest[kToneMapOff] = 0;
}

// The record of a key; false when it cannot be recorded (tessellation or no shader hash).
inline bool record_of(const GraphicsKey& key, KeyRecord* r) {
    if (key.tess[0] || key.tess[1]) return false;
    std::memset(r, 0, sizeof *r);
    for (int i = 0; i < 3; ++i) r->h[i] = key.stage[i] ? parse_hash(key.stage[i]->hash) : 0;
    if (!r->h[0]) return false;
    r->uint_samplers = key.uint_samplers;
    std::memcpy(r->rest, reinterpret_cast<const uint8_t*>(&key) + kStageBytes, kRestBytes);
    return true;
}

// The record of a compute pipeline: the compute shader's code hash and the compute marker.
inline bool record_of_compute(const ShaderInfo* cs, KeyRecord* r) {
    if (!cs || cs->stage != ShaderStage::Compute) return false;
    std::memset(r, 0, sizeof *r);
    r->h[0] = parse_hash(cs->hash);
    if (!r->h[0]) return false;
    r->h[2] = kComputeKind;
    return true;
}

// The stand-in compute shader and program layout of a compute record. Any thread; takes no lock of the caller.
inline bool compute_stub(const KeyRecord& r, const ShaderInfo*& cs, const ProgLayout*& pl) {
    cs = nullptr;
    pl = nullptr;
    if (!is_compute_record(r) || !shader_cache().is_open()) return false;
    cs = shader_cache().load_stub(hex16(r.h[0]));
    if (!cs || cs->stage != ShaderStage::Compute) {
        cs = nullptr;
        return false;
    }
    const ShaderInfo* stages[6] = {nullptr, nullptr, nullptr, nullptr, nullptr, cs};
    pl = prog_layout(stages);
    return pl != nullptr;
}

// The execution model each slot of a key names: vertex, fragment, geometry.
inline bool slot_stages_match(const GraphicsKey& k) {
    return (!k.stage[0] || k.stage[0]->stage == ShaderStage::Vertex) &&
           (!k.stage[1] || k.stage[1]->stage == ShaderStage::Fragment) &&
           (!k.stage[2] || k.stage[2]->stage == ShaderStage::Geometry);
}

// The key of a record with stand-in shaders from the shader cache, and its layout (the shared one of the same
// descriptors, so the same VkPipelineLayout the game's program gets). Any thread; takes no lock of the caller.
inline bool stub_key(const KeyRecord& r, GraphicsKey& k, const ProgLayout*& pl) {
    if (is_compute_record(r)) return false;   // built by the compute path, not as a graphics pipeline
    if (!shader_cache().is_open()) return false;
    std::memset(&k, 0, sizeof k);
    for (int i = 0; i < 3; ++i) {
        if (!r.h[i]) continue;
        k.stage[i] = shader_cache().load_stub(hex16(r.h[i]));
        if (!k.stage[i]) return false;
    }
    // A record written while the cache held a translation of the other stage names a module the driver cannot
    // link in that slot. The cache cannot serve the record; the draw that needs the pipeline translates it again.
    if (!slot_stages_match(k)) return false;
    std::memcpy(reinterpret_cast<uint8_t*>(&k) + kStageBytes, r.rest, kRestBytes);
    k.uint_samplers = r.uint_samplers;
    const ShaderInfo* st6[6] = {k.stage[0], k.stage[1], k.stage[2], nullptr, nullptr, nullptr};
    pl = prog_layout(st6);
    return pl != nullptr;
}

// The order whole-only records are built and hashed in: by (h, uint_samplers, rest), so appending a record to the file
// in a different order (or re-reading it on another machine) produces the same sorted set.
inline bool record_less(const KeyRecord& a, const KeyRecord& b) {
    if (a.h[0] != b.h[0]) return a.h[0] < b.h[0];
    if (a.h[1] != b.h[1]) return a.h[1] < b.h[1];
    if (a.h[2] != b.h[2]) return a.h[2] < b.h[2];
    if (a.uint_samplers != b.uint_samplers) return a.uint_samplers < b.uint_samplers;
    return std::memcmp(a.rest, b.rest, kRestBytes) < 0;
}

inline bool record_equal(const KeyRecord& a, const KeyRecord& b) {
    return std::memcmp(&a, &b, sizeof a) == 0;
}

}  // namespace keyfile
}  // namespace nxrt::nvn::be::gpu
