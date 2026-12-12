// SPDX-License-Identifier: GPL-3.0-or-later
// AMD FSR 3.1 (temporal.h):
//   - Windows (_WIN32): loaded at run time through FidelityFX API DLLs.
//   - Linux (!_WIN32): native Vulkan 1.2 compute implementation using embedded FidelityFX FSR 3.1 SPIR-V shaders (zero external DLLs/SOs).
#ifndef _WIN32

#include <volk.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cfloat>
#include <cmath>
#include <cstdint>
#include <cstring>
#include <mutex>
#include <vector>

#include "extras/fsr1_consts.h"
#include "extras/temporal.h"
#include "nxrt/config.h"
#include "nxrt/extras.h"
#include "nxrt/gfx.h"
#include "nxrt/log.h"

namespace nxrt::extras {
namespace {

constexpr const char* kTag = "fsr3";

#include "extras/fsr3_shaders.inc"

struct Fsr3Constants {
    int32_t render_size[2];
    int32_t previous_render_size[2];
    int32_t upscale_size[2];
    int32_t previous_upscale_size[2];
    int32_t max_render_size[2];
    int32_t max_upscale_size[2];
    float device_to_view_depth[4];
    float jitter[2];
    float previous_jitter[2];
    float motion_vector_scale[2];
    float downscale_factor[2];
    float motion_vector_jitter_cancellation[2];
    float tan_half_fov;
    float jitter_phase_count;
    float delta_time;
    float delta_pre_exposure;
    float view_space_to_meters;
    float frame_index;
    float velocity_factor;
    float reactiveness_scale;
    float shading_change_scale;
    float accumulation_added_per_frame;
    float min_disocclusion_accumulation;
};
static_assert(sizeof(Fsr3Constants) == 148, "std140 cbFSR3Upscaler size mismatch");

struct Fsr3SpdConstants {
    uint32_t mips;
    uint32_t num_work_groups;
    uint32_t work_group_offset[2];
    uint32_t render_size[2];
};

struct Fsr3RcasConstants {
    uint32_t config[4];
};

enum class Kind : uint8_t { Texture, Image, Uniform };
constexpr Kind kT = Kind::Texture;
constexpr Kind kI = Kind::Image;
constexpr Kind kU = Kind::Uniform;

constexpr std::array<Kind, 9> kBindPrepareInputs = {kT, kT, kT, kI, kI, kI, kI, kI, kU};
constexpr std::array<Kind, 13> kBindLumaPyramid = {kT, kT, kI, kI, kI, kI, kI, kI, kI, kI, kI, kU, kU};
constexpr std::array<Kind, 13> kBindShadingChangePyramid = {kT, kT, kT, kT, kI, kI, kI, kI, kI, kI, kI, kU, kU};
constexpr std::array<Kind, 3> kBindShadingChange = {kT, kI, kU};
constexpr std::array<Kind, 13> kBindPrepareReactivity = {kT, kT, kT, kT, kT, kT, kT, kT, kT, kI, kI, kI, kU};
constexpr std::array<Kind, 10> kBindLumaInstability = {kT, kT, kT, kT, kT, kT, kT, kI, kI, kU};
constexpr std::array<Kind, 13> kBindAccumulate = {kT, kT, kT, kT, kT, kT, kT, kT, kT, kI, kI, kI, kU};
constexpr std::array<Kind, 5> kBindRcas = {kT, kT, kI, kU, kU};

enum PassId : size_t {
    PassPrepareInputs = 0,
    PassLumaPyramid,
    PassShadingChangePyramid,
    PassShadingChange,
    PassPrepareReactivity,
    PassLumaInstability,
    PassAccumulate,
    PassAccumulateSharpen,
    PassRcas,
    PassCount,
};

enum ProfileIdx : size_t {
    ProfHdrInv = 0,
    ProfLdrFwd = 1,
    ProfHdrFwd = 2,
    ProfLdrInv = 3,
    ProfCount = 4,
};

struct ShaderSpan {
    const uint32_t* words = nullptr;
    size_t bytes = 0;
};

constexpr uint32_t kSpdStoredMips = 6;
constexpr size_t kRing = 4;

struct DescriptorBind {
    VkImageView view = VK_NULL_HANDLE;
    VkBuffer buffer = VK_NULL_HANDLE;
    VkDeviceSize offset = 0;
    VkDeviceSize size = 0;
};

VkDeviceSize align_up(VkDeviceSize v, VkDeviceSize align) {
    return (v + align - 1) & ~(align - 1);
}

uint32_t div_ceil_u32(uint32_t n, uint32_t d) {
    return std::max<uint32_t>(1u, (n + d - 1) / d);
}

int32_t jitter_phase_count(uint32_t render_w, uint32_t out_w) {
    const float ratio = static_cast<float>(out_w) / static_cast<float>(std::max(1u, render_w));
    return std::max<int32_t>(1, static_cast<int32_t>(8.0f * ratio * ratio));
}

void cmd_compute_barrier(VkCommandBuffer cb, VkPipelineStageFlags src_stage, VkAccessFlags src_access,
                         VkPipelineStageFlags dst_stage, VkAccessFlags dst_access) {
    VkMemoryBarrier mb{VK_STRUCTURE_TYPE_MEMORY_BARRIER};
    mb.srcAccessMask = src_access;
    mb.dstAccessMask = dst_access;
    vkCmdPipelineBarrier(cb, src_stage, dst_stage, 0, 1, &mb, 0, nullptr, 0, nullptr);
}

ShaderSpan shader_for(ProfileIdx prof, PassId pass, bool quads) {
#define FSR3_CASE(P, S) return {kFsr3##P##S, sizeof(kFsr3##P##S)}
#define FSR3_PROF(P)                                                                                     \
    switch (pass) {                                                                                      \
        case PassPrepareInputs: FSR3_CASE(P, PrepareInputs);                                             \
        case PassLumaPyramid: return quads ? ShaderSpan{kFsr3##P##LumaPyramid, sizeof(kFsr3##P##LumaPyramid)} : ShaderSpan{kFsr3##P##LumaPyramidNoWave, sizeof(kFsr3##P##LumaPyramidNoWave)}; \
        case PassShadingChangePyramid: return quads ? ShaderSpan{kFsr3##P##ShadingChangePyramid, sizeof(kFsr3##P##ShadingChangePyramid)} : ShaderSpan{kFsr3##P##ShadingChangePyramidNoWave, sizeof(kFsr3##P##ShadingChangePyramidNoWave)}; \
        case PassShadingChange: FSR3_CASE(P, ShadingChange);                                             \
        case PassPrepareReactivity: FSR3_CASE(P, PrepareReactivity);                                     \
        case PassLumaInstability: FSR3_CASE(P, LumaInstability);                                         \
        case PassAccumulate: FSR3_CASE(P, Accumulate);                                                   \
        case PassAccumulateSharpen: FSR3_CASE(P, AccumulateSharpen);                                     \
        case PassRcas: FSR3_CASE(P, Rcas);                                                               \
        default: return {};                                                                              \
    }
    switch (prof) {
        case ProfHdrInv: FSR3_PROF(HdrInv);
        case ProfLdrFwd: FSR3_PROF(LdrFwd);
        case ProfHdrFwd: FSR3_PROF(HdrFwd);
        case ProfLdrInv: FSR3_PROF(LdrInv);
        default: return {};
    }
#undef FSR3_PROF
#undef FSR3_CASE
}

std::mutex g_ver_mu;
std::string g_active_version = "FSR 3.1 (Native Vulkan)";

class FfxNativeVulkan final : public TemporalBackend {
public:
    const char* name() const override { return "FSR 3.1 (Native Vulkan)"; }

    bool init(gfx::Device& dev) {
        if (initialized_) return true;
        dev_ = &dev;
        VkDevice d = dev_->device();

        auto make_sampler = [&](VkFilter filter, VkSamplerMipmapMode mipmap, VkSampler* out) -> bool {
            VkSamplerCreateInfo sci{VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO};
            sci.magFilter = filter;
            sci.minFilter = filter;
            sci.mipmapMode = mipmap;
            sci.addressModeU = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
            sci.addressModeV = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
            sci.addressModeW = VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE;
            sci.maxAnisotropy = 1.0f;
            sci.compareOp = VK_COMPARE_OP_NEVER;
            sci.maxLod = VK_LOD_CLAMP_NONE;
            sci.borderColor = VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK;
            return vkCreateSampler(d, &sci, nullptr, out) == VK_SUCCESS;
        };
        if (!make_sampler(VK_FILTER_NEAREST, VK_SAMPLER_MIPMAP_MODE_NEAREST, &point_sampler_) ||
            !make_sampler(VK_FILTER_LINEAR, VK_SAMPLER_MIPMAP_MODE_LINEAR, &linear_sampler_)) {
            NXLOG_E(kTag, "failed to create FSR 3.1 samplers");
            destroy();
            return false;
        }

        VkPhysicalDeviceSubgroupProperties sg{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
        VkPhysicalDeviceProperties2 p2{VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, &sg};
        vkGetPhysicalDeviceProperties2(dev_->physical(), &p2);
        quads_enabled_ = (sg.supportedOperations & VK_SUBGROUP_FEATURE_QUAD_BIT) != 0 &&
                         (sg.supportedStages & VK_SHADER_STAGE_COMPUTE_BIT) != 0;

        const VkDescriptorPoolSize pool_sizes[4] = {
            {VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE, 128 * static_cast<uint32_t>(kRing)},
            {VK_DESCRIPTOR_TYPE_STORAGE_IMAGE, 128 * static_cast<uint32_t>(kRing)},
            {VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER, 32 * static_cast<uint32_t>(kRing)},
            {VK_DESCRIPTOR_TYPE_SAMPLER, 32 * static_cast<uint32_t>(kRing)},
        };
        VkDescriptorPoolCreateInfo dpi{VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO};
        dpi.maxSets = static_cast<uint32_t>(PassCount * kRing);
        dpi.poolSizeCount = 4;
        dpi.pPoolSizes = pool_sizes;
        if (vkCreateDescriptorPool(d, &dpi, nullptr, &pool_) != VK_SUCCESS) {
            NXLOG_E(kTag, "failed to create FSR 3.1 descriptor pool");
            destroy();
            return false;
        }

        auto init_pass_layout = [&](PassId id, const Kind* kinds, size_t n_kinds) -> bool {
            Pass& p = passes_[id];
            p.kinds.assign(kinds, kinds + n_kinds);
            std::vector<VkDescriptorSetLayoutBinding> bindings;
            bindings.reserve(n_kinds + 2);
            for (uint32_t i = 0; i < static_cast<uint32_t>(n_kinds); ++i) {
                VkDescriptorType dt = VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE;
                if (kinds[i] == Kind::Image) dt = VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
                else if (kinds[i] == Kind::Uniform) dt = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER;
                bindings.push_back({i, dt, 1, VK_SHADER_STAGE_COMPUTE_BIT, nullptr});
            }
            const VkSampler imm[2] = {point_sampler_, linear_sampler_};
            bindings.push_back({1000, VK_DESCRIPTOR_TYPE_SAMPLER, 1, VK_SHADER_STAGE_COMPUTE_BIT, &imm[0]});
            bindings.push_back({1001, VK_DESCRIPTOR_TYPE_SAMPLER, 1, VK_SHADER_STAGE_COMPUTE_BIT, &imm[1]});

            VkDescriptorSetLayoutCreateInfo dli{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO};
            dli.bindingCount = static_cast<uint32_t>(bindings.size());
            dli.pBindings = bindings.data();
            if (vkCreateDescriptorSetLayout(d, &dli, nullptr, &p.set_layout) != VK_SUCCESS) return false;

            VkPipelineLayoutCreateInfo pli{VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO};
            pli.setLayoutCount = 1;
            pli.pSetLayouts = &p.set_layout;
            if (vkCreatePipelineLayout(d, &pli, nullptr, &p.pipe_layout) != VK_SUCCESS) return false;

            std::array<VkDescriptorSetLayout, kRing> layouts{};
            layouts.fill(p.set_layout);
            VkDescriptorSetAllocateInfo dai{VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO};
            dai.descriptorPool = pool_;
            dai.descriptorSetCount = static_cast<uint32_t>(kRing);
            dai.pSetLayouts = layouts.data();
            return vkAllocateDescriptorSets(d, &dai, p.sets) == VK_SUCCESS;
        };

        if (!init_pass_layout(PassPrepareInputs, kBindPrepareInputs.data(), kBindPrepareInputs.size()) ||
            !init_pass_layout(PassLumaPyramid, kBindLumaPyramid.data(), kBindLumaPyramid.size()) ||
            !init_pass_layout(PassShadingChangePyramid, kBindShadingChangePyramid.data(), kBindShadingChangePyramid.size()) ||
            !init_pass_layout(PassShadingChange, kBindShadingChange.data(), kBindShadingChange.size()) ||
            !init_pass_layout(PassPrepareReactivity, kBindPrepareReactivity.data(), kBindPrepareReactivity.size()) ||
            !init_pass_layout(PassLumaInstability, kBindLumaInstability.data(), kBindLumaInstability.size()) ||
            !init_pass_layout(PassAccumulate, kBindAccumulate.data(), kBindAccumulate.size()) ||
            !init_pass_layout(PassAccumulateSharpen, kBindAccumulate.data(), kBindAccumulate.size()) ||
            !init_pass_layout(PassRcas, kBindRcas.data(), kBindRcas.size())) {
            NXLOG_E(kTag, "failed to create FSR 3.1 descriptor/pipeline layouts");
            destroy();
            return false;
        }

        const VkDeviceSize ubo_align = std::max<VkDeviceSize>(dev_->properties().limits.minUniformBufferOffsetAlignment, 16);
        slot_fsr_ = align_up(sizeof(Fsr3Constants), ubo_align);
        slot_spd_ = align_up(sizeof(Fsr3SpdConstants), ubo_align);
        slot_rcas_ = align_up(sizeof(Fsr3RcasConstants), ubo_align);
        ubo_frame_stride_ = slot_fsr_ + slot_spd_ + slot_rcas_;
        if (dev_->create_buffer(ubo_frame_stride_ * kRing, VK_BUFFER_USAGE_UNIFORM_BUFFER_BIT, gfx::MemoryUse::Upload, &ubo_, "fsr3_ubo") != VK_SUCCESS) {
            NXLOG_E(kTag, "failed to create FSR 3.1 UBO");
            destroy();
            return false;
        }

        if (dev_->create_buffer(128 * sizeof(int16_t), VK_BUFFER_USAGE_TRANSFER_SRC_BIT, gfx::MemoryUse::Upload, &lut_stage_, "fsr3_lut_stage") != VK_SUCCESS) {
            NXLOG_E(kTag, "failed to create FSR 3.1 Lanczos LUT buffer");
            destroy();
            return false;
        }
        auto* weights = static_cast<int16_t*>(lut_stage_.mapped);
        constexpr float kPi = 3.14159265358979323846f;
        for (size_t i = 0; i < 128; ++i) {
            const float x = 2.0f * static_cast<float>(i) / 127.0f;
            const float pi_x = kPi * x;
            const float y = std::abs(x) < FLT_EPSILON ? 1.0f : (std::sin(pi_x) / pi_x) * (std::sin(0.5f * pi_x) / (0.5f * pi_x));
            weights[i] = static_cast<int16_t>(std::round(y * 32767.0f));
        }
        dev_->flush_buffer(lut_stage_);

        initialized_ = true;
        NXLOG_I(kTag, "Native Linux Vulkan FSR 3.1 backend ready (subgroup quads=%d)", quads_enabled_ ? 1 : 0);
        return true;
    }

    bool evaluate(VkCommandBuffer cb, const TemporalFrame& f) override {
        if (!initialized_ || failed_) return false;
        if (!f.color.view || !f.depth.view || !f.motion.view || !f.output.view ||
            f.render.width == 0 || f.render.height == 0 || f.out.width == 0 || f.out.height == 0) {
            return false;
        }

        nxrt::extras::pin_render_scale_tick();
        nxrt::extras::pin_render_size_tick();

        const ProfileIdx prof = f.is_hdr ? (f.depth_inverted ? ProfHdrInv : ProfHdrFwd) : (f.depth_inverted ? ProfLdrInv : ProfLdrFwd);
        if (!ensure_profile_pipelines(prof)) {
            failed_ = true;
            return false;
        }

        const bool prof_changed = has_active_profile_ && active_profile_ != prof;
        if (!resources_ready_ ||
            f.render.width > render_capacity_.width || f.render.height > render_capacity_.height ||
            f.out.width != upscale_extent_.width || f.out.height != upscale_extent_.height) {
            dev_->wait_idle();
            if (!create_resources({std::max(f.render.width, f.out.width), std::max(f.render.height, f.out.height)}, f.out)) {
                NXLOG_E(kTag, "FSR 3.1 resource allocation failed for %ux%u -> %ux%u",
                        f.render.width, f.render.height, f.out.width, f.out.height);
                failed_ = true;
                return false;
            }
            NXLOG_I(kTag, "context made: FSR 3.1 (Native Vulkan), %ux%u (cap %ux%u) -> %ux%u, hdr %d, invZ %d, quads %d",
                    f.render.width, f.render.height, render_capacity_.width, render_capacity_.height,
                    f.out.width, f.out.height, f.is_hdr ? 1 : 0, f.depth_inverted ? 1 : 0, quads_enabled_ ? 1 : 0);
        } else if (prof_changed) {
            NXLOG_I(kTag, "FSR 3.1 profile switched: hdr %d, invZ %d", f.is_hdr ? 1 : 0, f.depth_inverted ? 1 : 0);
        }
        active_profile_ = prof;
        has_active_profile_ = true;

        const uint32_t rw = f.render.width;
        const uint32_t rh = f.render.height;
        const uint32_t uw = upscale_extent_.width;
        const uint32_t uh = upscale_extent_.height;
        const bool first = first_execution_;
        const bool reset = f.reset || first || prof_changed;
        first_execution_ = false;

        Fsr3Constants c{};
        c.render_size[0] = static_cast<int32_t>(rw);
        c.render_size[1] = static_cast<int32_t>(rh);
        c.previous_render_size[0] = first ? c.render_size[0] : prev_render_size_[0];
        c.previous_render_size[1] = first ? c.render_size[1] : prev_render_size_[1];
        c.upscale_size[0] = static_cast<int32_t>(uw);
        c.upscale_size[1] = static_cast<int32_t>(uh);
        c.previous_upscale_size[0] = first ? c.upscale_size[0] : prev_upscale_size_[0];
        c.previous_upscale_size[1] = first ? c.upscale_size[1] : prev_upscale_size_[1];
        c.max_render_size[0] = static_cast<int32_t>(render_capacity_.width);
        c.max_render_size[1] = static_cast<int32_t>(render_capacity_.height);
        c.max_upscale_size[0] = c.upscale_size[0];
        c.max_upscale_size[1] = c.upscale_size[1];
        {
            const float near_plane = f.near_z > 0.0f ? f.near_z : 0.1f;
            const float far_plane = std::max(f.far_z, near_plane + 10.0f);
            const float fov = f.fov_y > 0.01f ? f.fov_y : 1.0f;
            const float aspect = static_cast<float>(rw) / static_cast<float>(std::max(1u, rh));
            const float cot_half_fov = std::cos(0.5f * fov) / std::sin(0.5f * fov);
            if (f.depth_inverted) {
                c.device_to_view_depth[0] = -1.0f * (0.0f + FLT_EPSILON);
                c.device_to_view_depth[1] = near_plane;
            } else {
                c.device_to_view_depth[0] = far_plane / (far_plane - near_plane);
                c.device_to_view_depth[1] = -far_plane * near_plane / (far_plane - near_plane);
            }
            c.device_to_view_depth[2] = 1.0f / (cot_half_fov / aspect);
            c.device_to_view_depth[3] = 1.0f / cot_half_fov;
            c.tan_half_fov = std::tan(std::atan(std::tan(fov * 0.5f) * aspect));
        }
        c.jitter[0] = f.jitter_px[0];
        c.jitter[1] = f.jitter_px[1];
        c.previous_jitter[0] = first ? f.jitter_px[0] : prev_jitter_[0];
        c.previous_jitter[1] = first ? f.jitter_px[1] : prev_jitter_[1];
        c.motion_vector_scale[0] = f.mv_scale[0] / static_cast<float>(rw);
        c.motion_vector_scale[1] = f.mv_scale[1] / static_cast<float>(rh);
        c.downscale_factor[0] = static_cast<float>(rw) / static_cast<float>(uw);
        c.downscale_factor[1] = static_cast<float>(rh) / static_cast<float>(uh);
        c.motion_vector_jitter_cancellation[0] = 0.0f;
        c.motion_vector_jitter_cancellation[1] = 0.0f;
        const int32_t phase_count = jitter_phase_count(rw, uw);
        if (reset || jitter_phase_count_ == 0.0f) {
            jitter_phase_count_ = static_cast<float>(phase_count);
        } else if (static_cast<float>(phase_count) > jitter_phase_count_) {
            jitter_phase_count_ += 1.0f;
        } else if (static_cast<float>(phase_count) < jitter_phase_count_) {
            jitter_phase_count_ -= 1.0f;
        }
        c.jitter_phase_count = jitter_phase_count_;
        c.delta_time = std::clamp(f.frame_ms / 1000.0f, 0.0f, 1.0f);
        c.delta_pre_exposure = 1.0f;
        c.view_space_to_meters = 1.0f;
        frame_index_ = reset ? 0.0f : frame_index_ + 1.0f;
        c.frame_index = frame_index_;
        c.velocity_factor = 1.0f;
        c.reactiveness_scale = 1.0f;
        c.shading_change_scale = 1.0f;
        c.accumulation_added_per_frame = 1.0f / 3.0f;
        c.min_disocclusion_accumulation = -1.0f / 3.0f;

        prev_render_size_[0] = c.render_size[0];
        prev_render_size_[1] = c.render_size[1];
        prev_upscale_size_[0] = c.upscale_size[0];
        prev_upscale_size_[1] = c.upscale_size[1];
        prev_jitter_[0] = f.jitter_px[0];
        prev_jitter_[1] = f.jitter_px[1];

        const uint32_t spd_gx = (rw - 1) / 64 + 1;
        const uint32_t spd_gy = (rh - 1) / 64 + 1;
        Fsr3SpdConstants spd{};
        spd.mips = static_cast<uint32_t>(std::min(std::floor(std::log2(static_cast<float>(std::max(rw, rh)))), 12.0f));
        spd.num_work_groups = spd_gx * spd_gy;
        spd.work_group_offset[0] = 0;
        spd.work_group_offset[1] = 0;
        spd.render_size[0] = rw;
        spd.render_size[1] = rh;

        Fsr3RcasConstants rcas{};
        const float sharp = std::clamp(f.sharpness, 0.0f, 1.0f);
        const bool sharpen = sharp > 0.0f;
        fsr1_rcas_consts(rcas.config, 2.0f - 2.0f * sharp);

        const size_t ring = ring_idx_;
        ring_idx_ = (ring_idx_ + 1) % kRing;
        const VkDeviceSize base_off = static_cast<VkDeviceSize>(ring) * ubo_frame_stride_;
        auto* ubo_ptr = static_cast<uint8_t*>(ubo_.mapped) + base_off;
        std::memcpy(ubo_ptr, &c, sizeof(c));
        std::memcpy(ubo_ptr + slot_fsr_, &spd, sizeof(spd));
        std::memcpy(ubo_ptr + slot_fsr_ + slot_spd_, &rcas, sizeof(rcas));
        dev_->flush_buffer(ubo_);

        const DescriptorBind cb_fsr{VK_NULL_HANDLE, ubo_.buffer, base_off, slot_fsr_};
        const DescriptorBind cb_spd{VK_NULL_HANDLE, ubo_.buffer, base_off + slot_fsr_, slot_spd_};
        const DescriptorBind cb_rcas{VK_NULL_HANDLE, ubo_.buffer, base_off + slot_fsr_ + slot_spd_, slot_rcas_};

        cmd_compute_barrier(cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                            VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT | VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT |
                                VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_TRANSFER_WRITE_BIT,
                            VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                            VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT | VK_ACCESS_TRANSFER_WRITE_BIT);

        const VkImageSubresourceRange all_levels{VK_IMAGE_ASPECT_COLOR_BIT, 0, VK_REMAINING_MIP_LEVELS, 0, 1};
        const size_t p = frame_parity_;
        const size_t q = p ^ 1;

        if (first) {
            std::vector<VkImageMemoryBarrier> init_barriers;
            init_barriers.reserve(all_images_.size());
            for (const gfx::Image* img : all_images_) {
                VkImageMemoryBarrier b{VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER};
                b.srcAccessMask = 0;
                b.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
                b.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED;
                b.newLayout = VK_IMAGE_LAYOUT_GENERAL;
                b.srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
                b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED;
                b.image = img->image;
                b.subresourceRange = all_levels;
                init_barriers.push_back(b);
            }
            vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0,
                                 0, nullptr, 0, nullptr, static_cast<uint32_t>(init_barriers.size()), init_barriers.data());

            const VkBufferImageCopy lut_copy{0, 0, 0, {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1}, {0, 0, 0}, {128, 1, 1}};
            vkCmdCopyBufferToImage(cb, lut_stage_.buffer, lanczos_lut_.image, VK_IMAGE_LAYOUT_GENERAL, 1, &lut_copy);

            const VkClearColorValue zero_clear{};
            for (const gfx::Image* img : all_images_) {
                if (img == &lanczos_lut_ || img == &frame_info_ || img == &previous_nearest_depth_ || img == &unit_exposure_) continue;
                vkCmdClearColorImage(cb, img->image, VK_IMAGE_LAYOUT_GENERAL, &zero_clear, 1, &all_levels);
            }
            VkClearColorValue unit_clear{};
            unit_clear.float32[0] = 1.0f;
            vkCmdClearColorImage(cb, unit_exposure_.image, VK_IMAGE_LAYOUT_GENERAL, &unit_clear, 1, &all_levels);
        } else {
            const VkClearColorValue zero_clear{};
            vkCmdClearColorImage(cb, spd_atomic_.image, VK_IMAGE_LAYOUT_GENERAL, &zero_clear, 1, &all_levels);
            vkCmdClearColorImage(cb, spd_mips_.image, VK_IMAGE_LAYOUT_GENERAL, &zero_clear, 1, &all_levels);
            if (reset) {
                vkCmdClearColorImage(cb, accumulation_[p].image, VK_IMAGE_LAYOUT_GENERAL, &zero_clear, 1, &all_levels);
            }
        }

        VkClearColorValue depth_clear{};
        depth_clear.uint32[0] = f.depth_inverted ? 0u : 0x3f800000u;
        vkCmdClearColorImage(cb, previous_nearest_depth_.image, VK_IMAGE_LAYOUT_GENERAL, &depth_clear, 1, &all_levels);

        if (reset) {
            VkClearColorValue fi_clear{};
            fi_clear.float32[0] = -1.0f;
            fi_clear.float32[1] = 1.0f;
            vkCmdClearColorImage(cb, frame_info_.image, VK_IMAGE_LAYOUT_GENERAL, &fi_clear, 1, &all_levels);
        }

        cmd_compute_barrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_ACCESS_TRANSFER_WRITE_BIT,
                            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT);

        auto tex = [](const gfx::Image& img) { return DescriptorBind{img.view, VK_NULL_HANDLE, 0, 0}; };
        auto mip = [&](uint32_t level) {
            const size_t idx = std::min<size_t>(level, spd_mip_views_.size() - 1);
            return DescriptorBind{spd_mip_views_[idx], VK_NULL_HANDLE, 0, 0};
        };

        const DescriptorBind color{f.color.view, VK_NULL_HANDLE, 0, 0};
        const DescriptorBind depth{f.depth.view, VK_NULL_HANDLE, 0, 0};
        const DescriptorBind motion{f.motion.view, VK_NULL_HANDLE, 0, 0};
        const DescriptorBind output_res{f.output.view, VK_NULL_HANDLE, 0, 0};
        const DescriptorBind exposure = f.is_hdr ? tex(frame_info_) : tex(unit_exposure_);
        const DescriptorBind cur_luma = tex(luma_[p]);

        dispatch(cb, prof, PassPrepareInputs, ring,
                 {motion, depth, color, tex(dilated_motion_vectors_), tex(dilated_depth_),
                  tex(previous_nearest_depth_), tex(farthest_depth_), cur_luma, cb_fsr},
                 div_ceil_u32(rw, 8), div_ceil_u32(rh, 8));

        dispatch(cb, prof, PassLumaPyramid, ring,
                 {cur_luma, tex(farthest_depth_), tex(spd_atomic_), tex(frame_info_),
                  mip(0), mip(1), mip(2), mip(3), mip(4), mip(5),
                  tex(farthest_depth_mip1_), cb_fsr, cb_spd},
                 spd_gx, spd_gy);

        dispatch(cb, prof, PassShadingChangePyramid, ring,
                 {cur_luma, tex(luma_[q]), tex(dilated_motion_vectors_), exposure,
                  tex(spd_atomic_), mip(0), mip(1), mip(2), mip(3), mip(4), mip(5), cb_fsr, cb_spd},
                 spd_gx, spd_gy);

        dispatch(cb, prof, PassShadingChange, ring,
                 {tex(spd_mips_), tex(shading_change_), cb_fsr},
                 div_ceil_u32(std::max(1u, rw / 2), 8), div_ceil_u32(std::max(1u, rh / 2), 8));

        dispatch(cb, prof, PassPrepareReactivity, ring,
                 {tex(previous_nearest_depth_), tex(dilated_motion_vectors_), tex(dilated_depth_),
                  tex(default_reactive_), tex(default_reactive_), tex(accumulation_[p]),
                  tex(shading_change_), cur_luma, exposure,
                  tex(dilated_reactive_masks_), tex(new_locks_), tex(accumulation_[q]), cb_fsr},
                 div_ceil_u32(rw, 8), div_ceil_u32(rh, 8));

        dispatch(cb, prof, PassLumaInstability, ring,
                 {exposure, tex(dilated_reactive_masks_), tex(dilated_motion_vectors_),
                  tex(frame_info_), tex(luma_history_[p]), tex(farthest_depth_mip1_), cur_luma,
                  tex(luma_history_[q]), tex(farthest_depth_), cb_fsr},
                 div_ceil_u32(rw, 8), div_ceil_u32(rh, 8));

        dispatch(cb, prof, sharpen ? PassAccumulateSharpen : PassAccumulate, ring,
                 {exposure, tex(dilated_reactive_masks_), tex(dilated_motion_vectors_),
                  tex(internal_upscaled_[p]), tex(lanczos_lut_), tex(farthest_depth_mip1_),
                  cur_luma, tex(farthest_depth_), color,
                  tex(internal_upscaled_[q]), output_res, tex(new_locks_), cb_fsr},
                 div_ceil_u32(uw, 8), div_ceil_u32(uh, 8));

        if (sharpen) {
            dispatch(cb, prof, PassRcas, ring,
                     {exposure, tex(internal_upscaled_[q]), output_res, cb_fsr, cb_rcas},
                     div_ceil_u32(uw, 16), div_ceil_u32(uh, 16));
        }

        cmd_compute_barrier(cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_SHADER_WRITE_BIT,
                            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT | VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
                            VK_ACCESS_SHADER_READ_BIT);

        frame_parity_ = q;
        return true;
    }

private:
    struct Pass {
        std::vector<Kind> kinds;
        VkDescriptorSetLayout set_layout = VK_NULL_HANDLE;
        VkPipelineLayout pipe_layout = VK_NULL_HANDLE;
        VkPipeline pipelines[ProfCount] = {};
        VkDescriptorSet sets[kRing] = {};
    };

    bool ensure_profile_pipelines(ProfileIdx prof) {
        if (profile_ready_[prof]) return true;
        VkDevice d = dev_->device();
        for (size_t id = 0; id < PassCount; ++id) {
            Pass& p = passes_[id];
            const ShaderSpan sp = shader_for(prof, static_cast<PassId>(id), quads_enabled_);
            if (!sp.words || sp.bytes == 0) return false;
            VkShaderModuleCreateInfo smi{VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO};
            smi.codeSize = sp.bytes;
            smi.pCode = sp.words;
            VkShaderModule mod = VK_NULL_HANDLE;
            if (vkCreateShaderModule(d, &smi, nullptr, &mod) != VK_SUCCESS) return false;
            VkComputePipelineCreateInfo cpi{VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO};
            cpi.stage = {VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, nullptr, 0, VK_SHADER_STAGE_COMPUTE_BIT, mod, "main", nullptr};
            cpi.layout = p.pipe_layout;
            const VkResult pr = vkCreateComputePipelines(d, VK_NULL_HANDLE, 1, &cpi, nullptr, &p.pipelines[prof]);
            vkDestroyShaderModule(d, mod, nullptr);
            if (pr != VK_SUCCESS) {
                NXLOG_E(kTag, "failed to create FSR 3.1 compute pipeline (profile %zu, pass %zu)", static_cast<size_t>(prof), id);
                return false;
            }
        }
        profile_ready_[prof] = true;
        return true;
    }

    void dispatch(VkCommandBuffer cb, ProfileIdx prof, PassId id, size_t ring,
                  std::initializer_list<DescriptorBind> binds, uint32_t gx, uint32_t gy) {
        const Pass& p = passes_[id];
        VkDescriptorSet set = p.sets[ring];
        std::array<VkDescriptorImageInfo, 16> img_infos{};
        std::array<VkDescriptorBufferInfo, 16> buf_infos{};
        std::array<VkWriteDescriptorSet, 16> writes{};
        uint32_t idx = 0;
        for (const DescriptorBind& b : binds) {
            const Kind k = p.kinds[idx];
            VkWriteDescriptorSet& w = writes[idx];
            w = {VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET};
            w.dstSet = set;
            w.dstBinding = idx;
            w.descriptorCount = 1;
            if (k == Kind::Uniform) {
                buf_infos[idx] = {b.buffer, b.offset, b.size};
                w.descriptorType = VK_DESCRIPTOR_TYPE_UNIFORM_BUFFER;
                w.pBufferInfo = &buf_infos[idx];
            } else {
                img_infos[idx] = {VK_NULL_HANDLE, b.view, VK_IMAGE_LAYOUT_GENERAL};
                w.descriptorType = k == Kind::Texture ? VK_DESCRIPTOR_TYPE_SAMPLED_IMAGE : VK_DESCRIPTOR_TYPE_STORAGE_IMAGE;
                w.pImageInfo = &img_infos[idx];
            }
            ++idx;
        }
        vkUpdateDescriptorSets(dev_->device(), idx, writes.data(), 0, nullptr);
        vkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_COMPUTE, p.pipelines[prof]);
        vkCmdBindDescriptorSets(cb, VK_PIPELINE_BIND_POINT_COMPUTE, p.pipe_layout, 0, 1, &set, 0, nullptr);
        vkCmdDispatch(cb, gx, gy, 1);
        cmd_compute_barrier(cb, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_SHADER_WRITE_BIT,
                            VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT);
    }

    bool make_image(VkFormat fmt, uint32_t w, uint32_t h, uint32_t mips, VkImageUsageFlags usage, gfx::Image* out, const char* dbg) {
        gfx::ImageDesc d;
        d.format = fmt;
        d.width = std::max(1u, w);
        d.height = std::max(1u, h);
        d.mip_levels = std::max(1u, mips);
        d.usage = usage;
        d.name = dbg;
        if (dev_->create_image(d, out) != VK_SUCCESS) return false;
        all_images_.push_back(out);
        return true;
    }

    bool create_resources(VkExtent2D render_cap, VkExtent2D out_ext) {
        destroy_resources();
        const uint32_t rw = render_cap.width;
        const uint32_t rh = render_cap.height;
        const uint32_t uw = out_ext.width;
        const uint32_t uh = out_ext.height;
        const uint32_t hrw = std::max(1u, rw / 2);
        const uint32_t hrh = std::max(1u, rh / 2);
        const VkImageUsageFlags rw_use = VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;

        for (size_t i = 0; i < 2; ++i) {
            if (!make_image(VK_FORMAT_R8_UNORM, rw, rh, 1, rw_use, &accumulation_[i], "fsr3_accum") ||
                !make_image(VK_FORMAT_R16_SFLOAT, rw, rh, 1, rw_use, &luma_[i], "fsr3_luma") ||
                !make_image(VK_FORMAT_R8G8B8A8_UNORM, rw, rh, 1, rw_use, &luma_history_[i], "fsr3_luma_hist") ||
                !make_image(VK_FORMAT_R16G16B16A16_SFLOAT, uw, uh, 1, rw_use, &internal_upscaled_[i], "fsr3_internal")) {
                destroy_resources();
                return false;
            }
        }
        const uint32_t spd_levels = static_cast<uint32_t>(std::floor(std::log2(static_cast<float>(std::max(hrw, hrh))))) + 1;
        const uint32_t mips = std::max(spd_levels, kSpdStoredMips);

        if (!make_image(VK_FORMAT_R16_SFLOAT, rw, rh, 1, rw_use, &farthest_depth_, "fsr3_fdepth") ||
            !make_image(VK_FORMAT_R8_UNORM, hrw, hrh, 1, rw_use, &shading_change_, "fsr3_shading") ||
            !make_image(VK_FORMAT_R8_UNORM, uw, uh, 1, rw_use, &new_locks_, "fsr3_locks") ||
            !make_image(VK_FORMAT_R16G16_SFLOAT, hrw, hrh, mips, rw_use, &spd_mips_, "fsr3_spd_mips") ||
            !make_image(VK_FORMAT_R16_SFLOAT, hrw, hrh, 1, rw_use, &farthest_depth_mip1_, "fsr3_fdepth_mip1") ||
            !make_image(VK_FORMAT_R16G16_SFLOAT, rw, rh, 1, rw_use, &dilated_motion_vectors_, "fsr3_dmv") ||
            !make_image(VK_FORMAT_R32_SFLOAT, rw, rh, 1, rw_use, &dilated_depth_, "fsr3_ddepth") ||
            !make_image(VK_FORMAT_R32_UINT, rw, rh, 1, rw_use, &previous_nearest_depth_, "fsr3_pnd") ||
            !make_image(VK_FORMAT_R8G8B8A8_UNORM, rw, rh, 1, rw_use, &dilated_reactive_masks_, "fsr3_dreact") ||
            !make_image(VK_FORMAT_R32G32B32A32_SFLOAT, 1, 1, 1, rw_use, &frame_info_, "fsr3_frameinfo") ||
            !make_image(VK_FORMAT_R32G32B32A32_SFLOAT, 1, 1, 1, rw_use, &unit_exposure_, "fsr3_unit_exp") ||
            !make_image(VK_FORMAT_R32_UINT, 1, 1, 1, rw_use, &spd_atomic_, "fsr3_spd_atomic") ||
            !make_image(VK_FORMAT_R16_SNORM, 128, 1, 1, VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT, &lanczos_lut_, "fsr3_lut") ||
            !make_image(VK_FORMAT_R8_UNORM, rw, rh, 1, rw_use, &default_reactive_, "fsr3_def_react")) {
            destroy_resources();
            return false;
        }

        spd_mip_views_.resize(mips, VK_NULL_HANDLE);
        for (uint32_t level = 0; level < mips; ++level) {
            VkImageViewCreateInfo vci{VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO};
            vci.image = spd_mips_.image;
            vci.viewType = VK_IMAGE_VIEW_TYPE_2D;
            vci.format = VK_FORMAT_R16G16_SFLOAT;
            vci.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, level, 1, 0, 1};
            if (vkCreateImageView(dev_->device(), &vci, nullptr, &spd_mip_views_[level]) != VK_SUCCESS) {
                destroy_resources();
                return false;
            }
        }

        render_capacity_ = render_cap;
        upscale_extent_ = out_ext;
        first_execution_ = true;
        frame_parity_ = 0;
        resources_ready_ = true;
        return true;
    }

    void destroy_resources() {
        if (!dev_) return;
        for (VkImageView v : spd_mip_views_) {
            if (v) vkDestroyImageView(dev_->device(), v, nullptr);
        }
        spd_mip_views_.clear();
        for (gfx::Image* img : all_images_) {
            dev_->destroy_image(*img);
        }
        all_images_.clear();
        resources_ready_ = false;
    }

    void destroy() {
        if (!dev_) return;
        destroy_resources();
        VkDevice d = dev_->device();
        if (ubo_.buffer) dev_->destroy_buffer(ubo_);
        if (lut_stage_.buffer) dev_->destroy_buffer(lut_stage_);
        for (Pass& p : passes_) {
            for (VkPipeline& pl : p.pipelines) {
                if (pl) vkDestroyPipeline(d, pl, nullptr);
                pl = VK_NULL_HANDLE;
            }
            if (p.pipe_layout) vkDestroyPipelineLayout(d, p.pipe_layout, nullptr);
            if (p.set_layout) vkDestroyDescriptorSetLayout(d, p.set_layout, nullptr);
            p = Pass{};
        }
        profile_ready_.fill(false);
        if (pool_) vkDestroyDescriptorPool(d, pool_, nullptr);
        if (point_sampler_) vkDestroySampler(d, point_sampler_, nullptr);
        if (linear_sampler_) vkDestroySampler(d, linear_sampler_, nullptr);
        pool_ = VK_NULL_HANDLE;
        point_sampler_ = linear_sampler_ = VK_NULL_HANDLE;
        initialized_ = false;
    }

    gfx::Device* dev_ = nullptr;
    bool initialized_ = false;
    bool failed_ = false;
    bool resources_ready_ = false;
    bool first_execution_ = true;
    bool quads_enabled_ = false;
    bool has_active_profile_ = false;
    ProfileIdx active_profile_ = ProfHdrInv;

    VkSampler point_sampler_ = VK_NULL_HANDLE;
    VkSampler linear_sampler_ = VK_NULL_HANDLE;
    VkDescriptorPool pool_ = VK_NULL_HANDLE;
    std::array<Pass, PassCount> passes_{};
    std::array<bool, ProfCount> profile_ready_{};

    gfx::Buffer ubo_{};
    gfx::Buffer lut_stage_{};
    VkDeviceSize slot_fsr_ = 0;
    VkDeviceSize slot_spd_ = 0;
    VkDeviceSize slot_rcas_ = 0;
    VkDeviceSize ubo_frame_stride_ = 0;
    size_t ring_idx_ = 0;

    VkExtent2D render_capacity_{};
    VkExtent2D upscale_extent_{};
    int32_t prev_render_size_[2] = {};
    int32_t prev_upscale_size_[2] = {};
    float prev_jitter_[2] = {};
    float jitter_phase_count_ = 0.0f;
    float frame_index_ = 0.0f;
    size_t frame_parity_ = 0;

    gfx::Image accumulation_[2]{};
    gfx::Image luma_[2]{};
    gfx::Image luma_history_[2]{};
    gfx::Image internal_upscaled_[2]{};
    gfx::Image farthest_depth_{};
    gfx::Image shading_change_{};
    gfx::Image new_locks_{};
    gfx::Image spd_mips_{};
    std::vector<VkImageView> spd_mip_views_;
    gfx::Image farthest_depth_mip1_{};
    gfx::Image dilated_motion_vectors_{};
    gfx::Image dilated_depth_{};
    gfx::Image previous_nearest_depth_{};
    gfx::Image dilated_reactive_masks_{};
    gfx::Image frame_info_{};
    gfx::Image unit_exposure_{};
    gfx::Image spd_atomic_{};
    gfx::Image lanczos_lut_{};
    gfx::Image default_reactive_{};
    std::vector<gfx::Image*> all_images_;
};

}  // namespace

void set_ffx_version_live(const char* version) {
    if (version && *version) {
        std::lock_guard<std::mutex> lk(g_ver_mu);
        g_active_version = std::string("FSR ") + version + " (Native Vulkan)";
    }
}

std::string temporal_ffx_active_version() {
    std::lock_guard<std::mutex> lk(g_ver_mu);
    return g_active_version;
}

bool temporal_ffx_available() { return true; }

TemporalBackend* temporal_ffx(void* gfx_device) {
    static std::mutex mu;
    static FfxNativeVulkan* inst = nullptr;
    static bool tried = false;
    std::lock_guard<std::mutex> lk(mu);
    if (!tried && gfx_device) {
        tried = true;
        auto* f = new FfxNativeVulkan();
        if (f->init(*static_cast<gfx::Device*>(gfx_device))) inst = f;
        else delete f;
    }
    return inst;
}

}  // namespace nxrt::extras

#else   // _WIN32
#include <windows.h>

#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <mutex>
#include <string>
#include <vector>

#include "extras/temporal.h"
#include "nxrt/config.h"
#include "nxrt/extras.h"
#include "nxrt/gfx.h"
#include "nxrt/log.h"

#include "../../../third_party/amd_ffx_api/api/include/ffx_api.h"
#include "../../../third_party/amd_ffx_api/api/include/ffx_api_types.h"
#include "../../../third_party/amd_ffx_api/api/include/vk/ffx_api_vk.h"
#include "../../../third_party/amd_ffx_api/upscalers/include/ffx_upscale.h"

namespace nxrt::extras {
namespace {

constexpr const char* kTag = "fsr3";

std::mutex g_ver_mu;
std::string g_live_want_version;
std::string g_active_version;
std::atomic<uint32_t> g_ffx_gen{0};

std::string effective_want_version() {
    {
        std::lock_guard<std::mutex> lk(g_ver_mu);
        if (!g_live_want_version.empty()) return g_live_want_version;
    }
    return nxrt::config_get_str("upscale", "fsr_version", "3.1");
}

std::wstring exe_dir() {
    wchar_t buf[MAX_PATH];
    const DWORD n = GetModuleFileNameW(nullptr, buf, MAX_PATH);
    std::wstring p(buf, n);
    const size_t s = p.find_last_of(L"\\/");
    return s == std::wstring::npos ? std::wstring() : p.substr(0, s + 1);
}
std::wstring widen(const std::string& s) {
    if (s.empty()) return {};
    const int n = MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), nullptr, 0);
    std::wstring w(static_cast<size_t>(n), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, s.data(), static_cast<int>(s.size()), w.data(), n);
    return w;
}
bool exists(const std::wstring& p) { return GetFileAttributesW(p.c_str()) != INVALID_FILE_ATTRIBUTES; }

// The candidates, in order: [upscale] fsr_dll (a DLL or the folder that holds it), then the release package's
// upscalers\fsr3\ folder next to the executable, then the executable's own folder; in each the v2.4.0 loader, the
// v2.4.0 standalone upscaler, then the v1.1.4 single DLL.
//
// The launcher's FSR field names a folder ("FSR 3 (AMD) folder"), so a directory is resolved to the first known DLL
// inside it instead of being handed to LoadLibrary, which fails on a directory with error 126 (issue #214, 2026-12-09).
// A path that names no DLL at all falls through to the default places with a log line, so a typo no longer leaves the
// upscaler off with only "no FidelityFX DLL" to go on.
//
// The upscaler exports the same five ffx* entry points as the loader (measured 2026-11-19 with llvm-readobj), so it can serve as
// the entry point when the 39 KB loader is absent and the player only dropped the one file they had (issue #10 follow-up).
// Preferring it before amd_fidelityfx_vk.dll avoids loading an incomplete v1/FG API wrapper when both sit next to each other
// without the loader (issue #18). The loader still wins when present: it is the documented front door.
const wchar_t* const kFsrDllNames[] = {L"amd_fidelityfx_loader_vk.dll", L"amd_fidelityfx_upscaler_vk.dll", L"amd_fidelityfx_vk.dll"};

bool is_directory(const std::wstring& p) {
    const DWORD attr = GetFileAttributesW(p.c_str());
    return attr != INVALID_FILE_ATTRIBUTES && (attr & FILE_ATTRIBUTE_DIRECTORY) != 0;
}

std::wstring find_dll_in_folder(const std::wstring& folder) {
    const std::wstring dir = (folder.empty() || folder.back() == L'\\' || folder.back() == L'/') ? folder : folder + L"\\";
    for (const wchar_t* n : kFsrDllNames) {
        const std::wstring p = dir + n;
        if (exists(p) && !is_directory(p)) return p;
    }
    return {};
}

std::wstring find_dll() {
    const std::string cfg = settings().upscale.fsr_dll;
    if (!cfg.empty()) {
        const std::wstring path = widen(cfg);
        if (is_directory(path)) {
            const std::wstring hit = find_dll_in_folder(path);
            if (!hit.empty()) return hit;
            NXLOG_W(kTag, "[upscale] fsr_dll = %s is a folder without a FidelityFX DLL (%s, %s, %s); searching the default places instead",
                    cfg.c_str(), "amd_fidelityfx_loader_vk.dll", "amd_fidelityfx_upscaler_vk.dll", "amd_fidelityfx_vk.dll");
        } else if (exists(path)) {
            return path;
        } else {
            NXLOG_W(kTag, "[upscale] fsr_dll = %s does not exist; searching the default places instead", cfg.c_str());
        }
    }
    const std::wstring exe = exe_dir();
    for (const std::wstring& dir : {exe + L"upscalers\\fsr3\\", exe}) {
        const std::wstring hit = find_dll_in_folder(dir);
        if (!hit.empty()) return hit;
    }
    return {};
}

void on_message(uint32_t type, const wchar_t* msg) {
    char buf[512];
    WideCharToMultiByte(CP_UTF8, 0, msg ? msg : L"", -1, buf, sizeof buf, nullptr, nullptr);
    if (type == FFX_API_MESSAGE_TYPE_ERROR) NXLOG_E(kTag, "%s", buf);
    else NXLOG_W(kTag, "%s", buf);
}

FfxApiResource resource(const TemporalImage& t, uint32_t state, uint32_t usage) {
    FfxApiResource r = {};
    r.resource = reinterpret_cast<void*>(t.image);
    r.state = state;
    r.description.type = FFX_API_RESOURCE_TYPE_TEXTURE2D;
    r.description.format = t.format == VK_FORMAT_R16G16B16A16_SFLOAT ? FFX_API_SURFACE_FORMAT_R16G16B16A16_FLOAT
                         : t.format == VK_FORMAT_R16G16_SFLOAT     ? FFX_API_SURFACE_FORMAT_R16G16_FLOAT
                         : t.format == VK_FORMAT_R32_SFLOAT        ? FFX_API_SURFACE_FORMAT_R32_FLOAT
                                                                   : FFX_API_SURFACE_FORMAT_UNKNOWN;
    r.description.width = t.width;
    r.description.height = t.height;
    r.description.depth = 1;
    r.description.mipCount = 1;
    r.description.flags = FFX_API_RESOURCE_FLAGS_NONE;
    r.description.usage = usage;
    return r;
}

// --- FSR create/dispatch flags, A/B-able while the game runs -----------------------
// [upscale] fsr_version picks the provider; the flag set decides which *code path* the provider takes.
// xc2-recomp 0.1.13 (the NS1 recomp, unpacked in work\ref\xc2-0113, runtime\vk_fsr3.c) runs FSR Upscaling
// 4.1.2 on this exact driver and GPU with FFX_UPSCALE_ENABLE_NON_LINEAR_COLORSPACE alone -- no HDR, no auto
// exposure -- while we enable HDR + auto exposure on a linear RGBA16F buffer. The HDR/auto-exposure path is
// therefore the first suspect for the amdvlk crash, and the cheapest way to test it is to switch the flags.
// Read from a file next to [dlss] hot_file (work\fsr_flags.txt) every time a context is made:
//   depth_inverted = 0|1 default: the frame   FFX_UPSCALE_ENABLE_DEPTH_INVERTED
//   hdr = 0|1            default: the frame   FFX_UPSCALE_ENABLE_HIGH_DYNAMIC_RANGE
//   auto_exposure = 0|1  default: the frame   FFX_UPSCALE_ENABLE_AUTO_EXPOSURE
//   non_linear = 0|1     default: !hdr        FFX_UPSCALE_ENABLE_NON_LINEAR_COLORSPACE (+ the dispatch's sRGB flag)
// The defaults come from the TemporalFrame (the scene's actual depth/colour class); the file only overrides them for A/B.
// A new context is made when any of them changes, so the file takes effect without an upscaler switch.
struct FsrFlags {
    bool depth_inverted = true;
    bool hdr = true;
    bool auto_exposure = true;
    bool non_linear = false;
};

std::string flag_file_path() {
    const char* hot = std::getenv("NXRT_DLSS_HOT_FILE");
    std::string p = hot && *hot ? hot : "";
    if (p.empty()) return {};
    const size_t cut = p.find_last_of("\\/");
    return (cut == std::string::npos ? std::string() : p.substr(0, cut + 1)) + "fsr_flags.txt";
}

// "key = value": 1/0, true/false, on/off, yes/no. Returns false when the line names another key.
bool flag_line(const char* line, const char* key, bool* value) {
    const size_t n = std::strlen(key);
    if (strncmp(line, key, n) != 0) return false;
    const char* v = line + n;
    while (*v == ' ' || *v == '\t' || *v == '=') ++v;
    *value = *v == '1' || (*v == 't') || (*v == 'y') || (*v == 'o' && v[1] == 'n');
    return true;
}

FsrFlags read_fsr_flags(const TemporalFrame& f) {
    FsrFlags fl;
    fl.depth_inverted = f.depth_inverted;
    fl.hdr = f.is_hdr;
    fl.auto_exposure = f.auto_exposure;
    fl.non_linear = !f.is_hdr;
    const std::string path = flag_file_path();
    if (path.empty()) return fl;
    FILE* fp = std::fopen(path.c_str(), "r");
    if (!fp) return fl;
    char line[256];
    while (std::fgets(line, sizeof line, fp)) {
        for (char* c = line; *c; ++c)
            if (*c >= 'A' && *c <= 'Z') *c = static_cast<char>(*c - 'A' + 'a');
        bool v = false;
        if (flag_line(line, "depth_inverted", &v)) fl.depth_inverted = v;
        else if (flag_line(line, "hdr", &v)) fl.hdr = v;
        else if (flag_line(line, "auto_exposure", &v)) fl.auto_exposure = v;
        else if (flag_line(line, "non_linear", &v)) fl.non_linear = v;
    }
    std::fclose(fp);
    return fl;
}

uint32_t build_create_flags(const FsrFlags& fl) {
    uint32_t flags = 0;
    if (fl.depth_inverted) flags |= FFX_UPSCALE_ENABLE_DEPTH_INVERTED;
    if (fl.hdr) flags |= FFX_UPSCALE_ENABLE_HIGH_DYNAMIC_RANGE;
    if (fl.auto_exposure) flags |= FFX_UPSCALE_ENABLE_AUTO_EXPOSURE;
    if (fl.non_linear) flags |= FFX_UPSCALE_ENABLE_NON_LINEAR_COLORSPACE;
    return flags;
}

// --- FidelityFX barrier watchdog (amdvlk crash) -------------------------------------
// amdvlk (Adrenalin 26.10.1, amdvlk64.dll 9.2.10.353, Vulkan 1.4.315 / driver 2.0.353) crashes with
// 0xC0000005 reading 0x250 inside vkCmdPipelineBarrier, on the barrier list the FSR 4.1.2 upscaler
// rebuilds during ffxDispatch: the driver dereferences a NULL resource from that list. Measured
// 4 crashes in 21.1 minutes of FSR 4.1.2 (15 sessions) against 0 in 236 minutes of FSR 3.1.6 / TAAU
// (docs 41). Mode 1 on a crash session saw no NULL handle at all, so the pointer comes
// from inside the driver and dropping entries (mode 2) would not fix it; 3.1.6 is the default instead.
// This sits between FidelityFX and the driver, i.e. it is the vkDeviceProcAddr we hand to FFX:
//   [upscale] barrier_check = 0  wrapper installed, pass-through (default: no behaviour change)
//                             1  log every barrier that carries a NULL image or buffer handle
//                             2  log it and drop those entries before the driver sees them
using PfnCmdBarrier = void (*)(VkCommandBuffer, VkPipelineStageFlags, VkPipelineStageFlags, VkDependencyFlags, uint32_t,
                               const VkMemoryBarrier*, uint32_t, const VkBufferMemoryBarrier*, uint32_t,
                               const VkImageMemoryBarrier*);
PfnCmdBarrier g_barrier = nullptr;
VkDevice g_barrier_device = VK_NULL_HANDLE;
uint64_t g_barrier_calls = 0, g_barrier_null_images = 0, g_barrier_null_buffers = 0;
bool g_barrier_first_logged = false;

int barrier_mode() {
    static int mode = -1;
    if (mode < 0) mode = static_cast<int>(nxrt::config_get_int("upscale", "barrier_check", 0));
    return mode;
}

// mode >= 3 also tracks the images FidelityFX creates and destroys itself (it asks us for vkCreateImage through the
// same proc address), so a barrier can be printed together with what its image actually is. The
// barrier that kills amdvlk is a one-off, UNDEFINED -> TRANSFER_SRC on an image that no earlier barrier mentions -- so
// "which image is that" is the question worth answering.
struct FfxImageInfo {
    VkFormat format = VK_FORMAT_UNDEFINED;
    uint32_t width = 0, height = 0, mips = 0, layers = 0;
    VkImageUsageFlags usage = 0;
    bool destroyed = false;
};
std::map<uint64_t, FfxImageInfo> g_ffx_images;
uint64_t g_ffx_created = 0, g_ffx_destroyed = 0;

using PfnCreateImage = VkResult (*)(VkDevice, const VkImageCreateInfo*, const VkAllocationCallbacks*, VkImage*);
using PfnDestroyImage = void (*)(VkDevice, VkImage, const VkAllocationCallbacks*);
PfnCreateImage g_create_image = nullptr;
PfnDestroyImage g_destroy_image = nullptr;

VkResult image_created(VkDevice dev, const VkImageCreateInfo* ci, const VkAllocationCallbacks* alloc, VkImage* out) {
    if (!g_create_image) return VK_ERROR_INITIALIZATION_FAILED;
    const VkResult r = g_create_image(dev, ci, alloc, out);
    if (r == VK_SUCCESS && out && *out && barrier_mode() >= 3) {
        FfxImageInfo info;
        info.format = ci->format;
        info.width = ci->extent.width;
        info.height = ci->extent.height;
        info.mips = ci->mipLevels;
        info.layers = ci->arrayLayers;
        info.usage = ci->usage;
        g_ffx_images[reinterpret_cast<uint64_t>(*out)] = info;
        ++g_ffx_created;
        NXLOG_I(kTag, "image #%llu created by FidelityFX: 0x%llx %ux%u format %d mips %u layers %u usage 0x%x", static_cast<unsigned long long>(g_ffx_created),
                static_cast<unsigned long long>(reinterpret_cast<uint64_t>(*out)), ci->extent.width, ci->extent.height, static_cast<int>(ci->format),
                ci->mipLevels, ci->arrayLayers, static_cast<unsigned>(ci->usage));
    }
    return r;
}

void image_destroyed(VkDevice dev, VkImage img, const VkAllocationCallbacks* alloc) {
    if (!g_destroy_image) return;
    const uint64_t h = reinterpret_cast<uint64_t>(img);
    auto it = g_ffx_images.find(h);
    if (it != g_ffx_images.end()) {
        it->second.destroyed = true;
        ++g_ffx_destroyed;
        if (barrier_mode() >= 3)
            NXLOG_I(kTag, "image destroyed by FidelityFX: 0x%llx (%llu destroyed so far)", static_cast<unsigned long long>(h),
                    static_cast<unsigned long long>(g_ffx_destroyed));
    }
    g_destroy_image(dev, img, alloc);
}

const char* image_describe(uint64_t h, char* buf, size_t n) {
    auto it = g_ffx_images.find(h);
    if (it == g_ffx_images.end()) {
        const char* app = gfx::image_trace_describe(h);   // one of the runtime's own images?
        snprintf(buf, n, "%s", app ? app : "not created through us");
        return buf;
    }
    const FfxImageInfo& i = it->second;
    snprintf(buf, n, "%ux%u fmt %d mips %u layers %u usage 0x%x%s", i.width, i.height, static_cast<int>(i.format), i.mips, i.layers,
             static_cast<unsigned>(i.usage), i.destroyed ? " DESTROYED" : "");
    return buf;
}

// mode 3: print the barrier's shape every time it *changes* (run length). FidelityFX records the same handful of
// barriers every frame, so a session produces a handful of lines instead of millions -- and the line right before a
// crash is the shape of the barrier that killed the driver.
uint64_t g_trace_img = 0, g_trace_buf = 0;
int g_trace_img_layout = -1, g_trace_img_aspect = -1;
VkDeviceSize g_trace_buf_range = 0;
uint64_t g_trace_stages = 0;

void trace_barrier(uint32_t mem_n, uint32_t buf_n, const VkBufferMemoryBarrier* bufs, uint32_t img_n, const VkImageMemoryBarrier* imgs,
                   VkPipelineStageFlags src_stage, VkPipelineStageFlags dst_stage) {
    const uint64_t img = img_n && imgs ? reinterpret_cast<uint64_t>(imgs[0].image) : 0;
    const int lay = img_n && imgs ? static_cast<int>(static_cast<int>(imgs[0].oldLayout) * 32 + static_cast<int>(imgs[0].newLayout)) : -1;
    const int asp = img_n && imgs ? static_cast<int>(imgs[0].subresourceRange.aspectMask) : -1;
    const uint64_t buf = buf_n && bufs ? reinterpret_cast<uint64_t>(bufs[0].buffer) : 0;
    const VkDeviceSize range = buf_n && bufs ? bufs[0].offset ^ bufs[0].size : 0;
    const uint64_t stages = (static_cast<uint64_t>(src_stage) << 32) ^ dst_stage;
    if (img == g_trace_img && lay == g_trace_img_layout && asp == g_trace_img_aspect && buf == g_trace_buf && range == g_trace_buf_range &&
        stages == g_trace_stages)
        return;
    g_trace_img = img, g_trace_img_layout = lay, g_trace_img_aspect = asp;
    g_trace_buf = buf, g_trace_buf_range = range, g_trace_stages = stages;
    char desc[160] = "";
    if (img) image_describe(img, desc, sizeof desc);
    NXLOG_I(kTag, "barrier trace #%llu: %u memory, %u buffer, %u image; stages 0x%x -> 0x%x; image 0x%llx layout %u->%u aspect 0x%x%s [%s]; buffer 0x%llx off %llu size %llu%s",
            static_cast<unsigned long long>(g_barrier_calls), mem_n, buf_n, img_n, static_cast<unsigned>(src_stage),
            static_cast<unsigned>(dst_stage), static_cast<unsigned long long>(img), img_n && imgs ? static_cast<unsigned>(imgs[0].oldLayout) : 0,
            img_n && imgs ? static_cast<unsigned>(imgs[0].newLayout) : 0, img_n && imgs ? static_cast<unsigned>(imgs[0].subresourceRange.aspectMask) : 0,
            img_n > 1 ? " (+more)" : "", desc, static_cast<unsigned long long>(buf),
            buf_n && bufs ? static_cast<unsigned long long>(bufs[0].offset) : 0,
            buf_n && bufs ? static_cast<unsigned long long>(bufs[0].size) : 0, buf_n > 1 ? " (+more)" : "");
}

void cmd_pipeline_barrier(VkCommandBuffer cb, VkPipelineStageFlags src_stage, VkPipelineStageFlags dst_stage,
                          VkDependencyFlags flags, uint32_t mem_n, const VkMemoryBarrier* mem, uint32_t buf_n,
                          const VkBufferMemoryBarrier* bufs, uint32_t img_n, const VkImageMemoryBarrier* imgs) {
    if (!g_barrier && g_barrier_device != VK_NULL_HANDLE)
        g_barrier = reinterpret_cast<PfnCmdBarrier>(vkGetDeviceProcAddr(g_barrier_device, "vkCmdPipelineBarrier"));
    if (!g_barrier) return;
    ++g_barrier_calls;
    const int mode = barrier_mode();
    if (mode >= 1 && !g_barrier_first_logged) {
        g_barrier_first_logged = true;
        NXLOG_I(kTag, "barrier_check: FidelityFX records barriers through us (first one: %u memory, %u buffer, %u image)", mem_n,
                buf_n, img_n);
    }
    if (mode < 1) {
        g_barrier(cb, src_stage, dst_stage, flags, mem_n, mem, buf_n, bufs, img_n, imgs);
        return;
    }
    if (mode >= 3) trace_barrier(mem_n, buf_n, bufs, img_n, imgs, src_stage, dst_stage);
    uint32_t null_bufs = 0, null_imgs = 0;
    for (uint32_t i = 0; buf_n && i < buf_n; ++i) null_bufs += bufs[i].buffer == VK_NULL_HANDLE ? 1u : 0u;
    for (uint32_t i = 0; img_n && i < img_n; ++i) null_imgs += imgs[i].image == VK_NULL_HANDLE ? 1u : 0u;
    if (null_bufs || null_imgs) {
        const uint64_t seen = null_bufs ? ++g_barrier_null_buffers : ++g_barrier_null_images;
        if (seen <= 8 || seen % 100 == 0) {
            NXLOG_E(kTag, "barrier_check: barrier #%llu holds %u/%u NULL buffer and %u/%u NULL image handles (src 0x%x dst 0x%x dep 0x%x, %u memory); mode %d",
                    static_cast<unsigned long long>(g_barrier_calls), null_bufs, buf_n, null_imgs, img_n,
                    static_cast<unsigned>(src_stage), static_cast<unsigned>(dst_stage), static_cast<unsigned>(flags), mem_n, mode);
        }
        if (mode >= 2) {
            std::vector<VkBufferMemoryBarrier> kept_bufs;
            std::vector<VkImageMemoryBarrier> kept_imgs;
            for (uint32_t i = 0; buf_n && i < buf_n; ++i)
                if (bufs[i].buffer != VK_NULL_HANDLE) kept_bufs.push_back(bufs[i]);
            for (uint32_t i = 0; img_n && i < img_n; ++i)
                if (imgs[i].image != VK_NULL_HANDLE) kept_imgs.push_back(imgs[i]);
            g_barrier(cb, src_stage, dst_stage, flags, mem_n, mem, static_cast<uint32_t>(kept_bufs.size()),
                      kept_bufs.empty() ? nullptr : kept_bufs.data(), static_cast<uint32_t>(kept_imgs.size()),
                      kept_imgs.empty() ? nullptr : kept_imgs.data());
            return;
        }
    }
    g_barrier(cb, src_stage, dst_stage, flags, mem_n, mem, buf_n, bufs, img_n, imgs);
}

PFN_vkVoidFunction fx_device_proc(VkDevice dev, const char* name) {
    const PFN_vkVoidFunction p = vkGetDeviceProcAddr(dev, name);
    if (name && std::strcmp(name, "vkCmdPipelineBarrier") == 0) {
        g_barrier = reinterpret_cast<PfnCmdBarrier>(p);
        g_barrier_device = dev;
        if (!g_barrier) return nullptr;
        return reinterpret_cast<PFN_vkVoidFunction>(&cmd_pipeline_barrier);
    }
    if (name && std::strcmp(name, "vkCreateImage") == 0 && p) {
        g_create_image = reinterpret_cast<PfnCreateImage>(p);
        return reinterpret_cast<PFN_vkVoidFunction>(&image_created);
    }
    if (name && std::strcmp(name, "vkDestroyImage") == 0 && p) {
        g_destroy_image = reinterpret_cast<PfnDestroyImage>(p);
        return reinterpret_cast<PFN_vkVoidFunction>(&image_destroyed);
    }
    return p;
}

class Ffx final : public TemporalBackend {
public:
    const char* name() const override { return version_.empty() ? "FSR 3" : version_.c_str(); }

    bool load(gfx::Device& dev) {
        dev_ = &dev;
        const std::wstring path = find_dll();
        if (path.empty()) {
            NXLOG_W(kTag, "no FidelityFX DLL: put amd_fidelityfx_loader_vk.dll (39 KB) and amd_fidelityfx_upscaler_vk.dll (36 MB) from the "
                          "FidelityFX SDK v2.4.0 signedbin in upscalers\\fsr3 next to the executable, or name the DLL in [upscale] fsr_dll; "
                          "the upscaler alone is enough if that is the only file you have");
            return false;
        }
        mod_ = LoadLibraryW(path.c_str());
        if (!mod_) {
            // Error 126 is "module not found" for the DLL *or one of its dependencies*, so name the file that was tried:
            // a player cannot tell a wrong folder from a missing dependency otherwise (issue #18).
            const std::error_code ec(static_cast<int>(GetLastError()), std::system_category());
            char narrow_path[520] = {};
            WideCharToMultiByte(CP_UTF8, 0, path.c_str(), -1, narrow_path, sizeof narrow_path - 1, nullptr, nullptr);
            NXLOG_E(kTag, "LoadLibrary(%s) failed: %s (error %lu). Error 126 means the file or one of the DLLs it needs is missing",
                    narrow_path, ec.message().c_str(), GetLastError());
            return false;
        }
        create_ = reinterpret_cast<PfnFfxCreateContext>(GetProcAddress(mod_, "ffxCreateContext"));
        destroy_ = reinterpret_cast<PfnFfxDestroyContext>(GetProcAddress(mod_, "ffxDestroyContext"));
        query_ = reinterpret_cast<PfnFfxQuery>(GetProcAddress(mod_, "ffxQuery"));
        dispatch_ = reinterpret_cast<PfnFfxDispatch>(GetProcAddress(mod_, "ffxDispatch"));
        if (!create_ || !destroy_ || !query_ || !dispatch_) {
            NXLOG_E(kTag, "the DLL does not export the FidelityFX API");
            return false;
        }
        char n[MAX_PATH];
        WideCharToMultiByte(CP_UTF8, 0, path.c_str(), -1, n, sizeof n, nullptr, nullptr);
        NXLOG_I(kTag, "FidelityFX API loaded from %s", n);
        return true;
    }

    bool evaluate(VkCommandBuffer cb, const TemporalFrame& f) override {
        // pin the game's dynamic resolution before the upscaler runs (no-op unless [upscale] pin_render_scale)
        nxrt::extras::pin_render_scale_tick();
        nxrt::extras::pin_render_size_tick();
        const uint32_t gen = g_ffx_gen.load(std::memory_order_acquire);
        if (gen != seen_gen_) {
            seen_gen_ = gen;
            failed_ = false;
            reset_contexts();
        }
        if (failed_) return false;
        // the game's dynamic resolution changes the input size every few dozen frames, and FSR 4.1.2 on
        // amdvlk dies on the barrier it records a few milliseconds after such a change. The NS1
        // recomp never sees that because it tears the FidelityFX context down whenever the size changes; [upscale]
        // fsr_follow_size does the same here. Always enable per-size isolation for FSR 4.x to protect amdvlk.
        const std::string want_v = effective_want_version();
        bool follow_size = nxrt::config_get_bool("upscale", "fsr_follow_size", false) || (!want_v.empty() && want_v[0] == '4') ||
                           version_.rfind("FSR 4", 0) == 0;
        if (follow_size != follow_size_active_) {
            reset_contexts();
            follow_size_active_ = follow_size;
        }
        const FsrFlags fl = read_fsr_flags(f);
        const uint32_t want_flags = build_create_flags(fl);
        if (follow_size && !slot_for(f.render, f.out, fl, want_flags)) {
            failed_ = true;
            return false;
        }
        // A context this size has never seen starts with no history. The game only sets its own reset flag when it
        // changes scene, which is not the same moment: FSR 4's model reads uninitialised history and can keep writing
        // black for as long as that screen lasts (issue #96), so force the first dispatch of a new context to reset.
        bool force_reset = false;
        if (cur_slot_ < slots_.size()) {
            Slot& cs = slots_[cur_slot_];
            if (cs.fresh) { cs.fresh = false; force_reset = true; }
        }
        if (!follow_size && (!ctx_ || ctx_flags_ != want_flags || f.render.width > max_render_.width || f.render.height > max_render_.height ||
                             f.out.width != max_out_.width || f.out.height != max_out_.height)) {
            if (!make(f.render, f.out, fl, want_flags)) {
                failed_ = true;
                return false;
            }
            if (version_.rfind("FSR 4", 0) == 0 && !follow_size_active_) {
                // Provider resolved to FSR 4.x even without an explicit fsr_version = 4*: isolate future resizes immediately.
                follow_size_active_ = true;
                slots_.push_back(Slot{ctx_, f.render, f.out, want_flags, ++slot_tick_, false});
                ctx_ = nullptr;
                active_ = &slots_.back().ctx;
            }
        }
        non_linear_ = (want_flags & FFX_UPSCALE_ENABLE_NON_LINEAR_COLORSPACE) != 0;
        ffxDispatchDescUpscale d = {};
        d.header.type = FFX_API_DISPATCH_DESC_TYPE_UPSCALE;
        d.commandList = reinterpret_cast<void*>(cb);
        d.color = resource(f.color, FFX_API_RESOURCE_STATE_UNORDERED_ACCESS, FFX_API_RESOURCE_USAGE_UAV);
        d.depth = resource(f.depth, FFX_API_RESOURCE_STATE_UNORDERED_ACCESS, FFX_API_RESOURCE_USAGE_UAV);
        d.motionVectors = resource(f.motion, FFX_API_RESOURCE_STATE_UNORDERED_ACCESS, FFX_API_RESOURCE_USAGE_UAV);
        d.output = resource(f.output, FFX_API_RESOURCE_STATE_UNORDERED_ACCESS, FFX_API_RESOURCE_USAGE_UAV);
        d.jitterOffset = {f.jitter_px[0], f.jitter_px[1]};
        d.motionVectorScale = {f.mv_scale[0], f.mv_scale[1]};
        d.renderSize = {f.render.width, f.render.height};
        d.upscaleSize = {f.out.width, f.out.height};
        d.enableSharpening = f.sharpness > 0.0f;
        d.sharpness = f.sharpness;
        d.frameTimeDelta = f.frame_ms;
        d.preExposure = f.pre_exposure > 0.0f ? f.pre_exposure : 1.0f;
        d.reset = f.reset || force_reset;
        d.cameraNear = f.near_z;   // FSR orders near / far itself from the inverted-depth flag
        d.cameraFar = f.far_z;
        d.cameraFovAngleVertical = f.fov_y;
        d.viewSpaceToMetersFactor = 1.0f;
        d.flags = non_linear_ ? FFX_UPSCALE_FLAG_NON_LINEAR_COLOR_SRGB : 0u;
        static uint64_t told[4] = {0, 0, 0, 0};
        const uint64_t now[4] = {reinterpret_cast<uint64_t>(f.color.image), reinterpret_cast<uint64_t>(f.depth.image),
                                 reinterpret_cast<uint64_t>(f.motion.image), reinterpret_cast<uint64_t>(f.output.image)};
        if (told[0] != now[0] || told[1] != now[1] || told[2] != now[2] || told[3] != now[3]) {
            for (int i = 0; i < 4; ++i) told[i] = now[i];
            NXLOG_I(kTag, "resources handed to the upscaler: colour 0x%llx depth 0x%llx motion 0x%llx output 0x%llx (%ux%u -> %ux%u)",
                    static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(f.color.image)),
                    static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(f.depth.image)),
                    static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(f.motion.image)),
                    static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(f.output.image)), f.render.width,
                    f.render.height, f.out.width, f.out.height);
        }
        const ffxReturnCode_t r = dispatch_(active_ ? active_ : &ctx_, &d.header);
        if (r != FFX_API_RETURN_OK) {
            NXLOG_E(kTag, "ffxDispatch failed (%u): FSR 3 off", r);
            failed_ = true;
            return false;
        }
        return true;
    }

private:
    bool make(VkExtent2D render, VkExtent2D out, const FsrFlags& fl, uint32_t create_flags) {
        if (ctx_) {
            dev_->wait_idle();
            destroy_(&ctx_, nullptr);
            ctx_ = nullptr;
        }
        ffxCreateBackendVKDesc be = {};
        be.header.type = FFX_API_CREATE_CONTEXT_DESC_TYPE_BACKEND_VK;
        be.deviceContext.vkDevice = dev_->device();
        be.deviceContext.vkPhysicalDevice = dev_->physical();
        be.deviceContext.vkDeviceProcAddr = fx_device_proc;
        // [upscale] fsr_version picks the provider: the 4.x DLL carries both implementations (its strings list
        // fsr3upscaler and fsr4_*; the provider names are "3.1.6" and "4.1.2"), and without an override the DLL hands
        // out the newest one. FFX selects a version with ffxQuery(GET_VERSIONS) + ffxOverrideVersion chained into the
        // create desc. Older FSR 4 model builds ran at 0.1 fps on RDNA2; with the current optimisations that is not a
        // reason to prefer 3.1.
        // read per context, not once per process: switching [dlss] upscaler away from fsr3 and back re-reads it, so the
        // ini can change without a restart (the version list itself is only logged when it changes)
        const std::string want_version = effective_want_version();
        ffxOverrideVersion ov = {};
        // FSR 4.x refuses the newer API entry points unless the create desc carries the upscale-specific version desc
        // as well: the 4.1.2 DLL answers "An instance of ffxCreateContextDescUpscaleVersion must be attached to
        // ffxCreateContextDescUpscale and specify a valid version to access new API functions" and falls back to the
        // 3.x behaviour (issue #96, log at 439 s). ffxOverrideVersion alone selects the provider but does not open
        // that path, so both go into the chain when a 4.x provider is chosen.
        ffxCreateContextDescUpscaleVersion ver = {};
        bool api4 = false;
        bool override_ready = false;
        if (!want_version.empty()) {
            ffxQueryDescGetVersions qv = {};
            qv.header.type = FFX_API_QUERY_DESC_TYPE_GET_VERSIONS;
            qv.createDescType = FFX_API_CREATE_CONTEXT_DESC_TYPE_UPSCALE;
            qv.device = &be.deviceContext;
            uint64_t count = 8, ids[8] = {};
            const char* names[8] = {};
            qv.outputCount = &count;
            qv.versionIds = ids;
            qv.versionNames = names;
            const ffxReturnCode_t qr = query_(nullptr, &qv.header);
            if (qr == FFX_API_RETURN_OK && count > 0) {
                std::string list;
                for (uint64_t i = 0; i < count && i < 8; ++i) {
                    if (!list.empty()) list += ", ";
                    list += names[i] ? names[i] : "?";
                }
                static std::string told_versions;
                if (told_versions != list) { told_versions = list; NXLOG_I(kTag, "versions this DLL offers: %s (want %s)", list.c_str(), want_version.c_str()); }
                for (uint64_t i = 0; i < count && i < 8; ++i) {
                    if (names[i] && std::string(names[i]).rfind(want_version, 0) == 0) {
                        ov.header.type = FFX_API_DESC_TYPE_OVERRIDE_VERSION;
                        ov.versionId = ids[i];
                        ov.header.pNext = &be.header;
                        override_ready = true;
                        api4 = names[i][0] == '4';
                        NXLOG_I(kTag, "version override: %s (id %llu) instead of the DLL default", names[i],
                                static_cast<unsigned long long>(ids[i]));
                        break;
                    }
                }
            } else {
                NXLOG_W(kTag, "GET_VERSIONS failed (%u): the fsr_version setting is ignored", static_cast<unsigned>(qr));
            }
        }
        if (api4) {
            ver.header.type = FFX_API_CREATE_CONTEXT_DESC_TYPE_UPSCALE_VERSION;
            ver.version = FFX_UPSCALER_VERSION;   // the API this build was compiled against (4.1.2)
            ver.header.pNext = &be.header;
            ov.header.pNext = &ver.header;        // ov -> ver -> backend
        }
        ffxCreateContextDescUpscale cd = {};
        cd.header.type = FFX_API_CREATE_CONTEXT_DESC_TYPE_UPSCALE;
        cd.header.pNext = override_ready ? &ov.header : (api4 ? &ver.header : &be.header);
        // the flag set comes from the frame (depth_inverted, hdr, auto_exposure) and can be overridden at
        // run time through work\fsr_flags.txt for A/B testing.
        cd.flags = create_flags;
        NXLOG_I(kTag, "create flags: depth_inverted %d, hdr %d, auto exposure %d, non linear %d (0x%x)", fl.depth_inverted ? 1 : 0,
                fl.hdr ? 1 : 0, fl.auto_exposure ? 1 : 0, fl.non_linear ? 1 : 0, static_cast<unsigned>(create_flags));
        cd.maxRenderSize = {render.width, render.height};
        cd.maxUpscaleSize = {out.width, out.height};
        cd.fpMessage = &on_message;
        ffxReturnCode_t r = create_(&ctx_, &cd.header, nullptr);
        if (r != FFX_API_RETURN_OK) {   // the v1.1.4 DLL knows only the older backend descriptor
            ffxCreateBackendVKDesc_DEPRECATED old = {};
            old.header.type = FFX_API_CREATE_CONTEXT_DESC_TYPE_BACKEND_VK_DEPRECATED;
            old.vkDevice = dev_->device();
            old.vkPhysicalDevice = dev_->physical();
            old.vkDeviceProcAddr = fx_device_proc;
            if (api4) ver.header.pNext = &old.header;
            if (override_ready) ov.header.pNext = api4 ? &ver.header : &old.header;
            cd.header.pNext = override_ready ? &ov.header : (api4 ? &ver.header : &old.header);
            ctx_ = nullptr;
            r = create_(&ctx_, &cd.header, nullptr);
        }
        if (r != FFX_API_RETURN_OK) {
            NXLOG_E(kTag, "ffxCreateContext (upscale %ux%u -> %ux%u) failed (%u): FSR 3 off", render.width, render.height, out.width, out.height, r);
            ctx_ = nullptr;
            return false;
        }
        max_render_ = render;
        max_out_ = out;
        ctx_flags_ = create_flags;
        ffxQueryGetProviderVersion pv = {};
        pv.header.type = FFX_API_QUERY_DESC_TYPE_GET_PROVIDER_VERSION;
        if (query_(&ctx_, &pv.header) == FFX_API_RETURN_OK && pv.versionName) version_ = std::string("FSR ") + pv.versionName;
        {
            std::lock_guard<std::mutex> lk(g_ver_mu);
            g_active_version = version_.empty() ? "FSR 3" : version_;
        }
        NXLOG_I(kTag, "context made: %s, %ux%u -> %ux%u, %s depth, hdr %d, auto exposure %d, non linear %d", name(), render.width, render.height,
                out.width, out.height, (cd.flags & FFX_UPSCALE_ENABLE_DEPTH_INVERTED) ? "inverted" : "standard",
                (cd.flags & FFX_UPSCALE_ENABLE_HIGH_DYNAMIC_RANGE) ? 1 : 0,
                (cd.flags & FFX_UPSCALE_ENABLE_AUTO_EXPOSURE) ? 1 : 0,
                (cd.flags & FFX_UPSCALE_ENABLE_NON_LINEAR_COLORSPACE) ? 1 : 0);
        if (active_slot_) {   // the context belongs to its slot from here on; ctx_ must not own (and later destroy) it
            active_slot_->ctx = ctx_;
            active_slot_->render = render;
            active_slot_->out = out;
            active_slot_->flags = create_flags;
            ctx_ = nullptr;
        }
        return true;
    }

    gfx::Device* dev_ = nullptr;
    HMODULE mod_ = nullptr;
    PfnFfxCreateContext create_ = nullptr;
    PfnFfxDestroyContext destroy_ = nullptr;
    PfnFfxQuery query_ = nullptr;
    PfnFfxDispatch dispatch_ = nullptr;
    struct Slot {
        ffxContext ctx = nullptr;
        VkExtent2D render = {}, out = {};
        uint32_t flags = 0;
        uint64_t used = 0;
        bool fresh = true;   // no history yet: the first dispatch into a new context must reset
    };
    // Which slot the dispatch is about to use, as an index because slots_ can reallocate. -1 = the single ctx_.
    size_t cur_slot_ = static_cast<size_t>(-1);
    Slot* active_slot_ = nullptr;      // the slot make() is filling in
    ffxContext* active_ = nullptr;     // its context, for the dispatch
    std::vector<Slot> slots_;          // up to kSlots contexts, one per size
    // six covers the whole dynamic-resolution ladder (960x540, 1024x576, 1120x632, 1216x684, 1280x720) plus the one-off
    // 1920x1080 evaluation the game does before it settles, so no size has to be rebuilt once it has been seen
    static constexpr size_t kSlots = 6;

    Slot* slot_for(VkExtent2D render, VkExtent2D out, const FsrFlags& fl, uint32_t flags) {
        for (Slot& s : slots_) {
            if (s.render.width == render.width && s.render.height == render.height && s.out.width == out.width && s.out.height == out.height &&
                s.flags == flags) {
                s.used = ++slot_tick_;
                active_ = &s.ctx;
                cur_slot_ = static_cast<size_t>(&s - slots_.data());
                return &s;
            }
        }
        if (slots_.size() >= kSlots) {   // evict the least recently used
            size_t victim = 0;
            for (size_t i = 1; i < slots_.size(); ++i)
                if (slots_[i].used < slots_[victim].used) victim = i;
            if (dev_) dev_->wait_idle();
            if (slots_[victim].ctx) destroy_(&slots_[victim].ctx, nullptr);
            slots_.erase(slots_.begin() + static_cast<long>(victim));
        }
        slots_.push_back(Slot{});
        active_slot_ = &slots_.back();
        cur_slot_ = slots_.size() - 1;
        active_slot_->used = ++slot_tick_;
        active_ = &active_slot_->ctx;
        ctx_ = nullptr;   // make() would otherwise destroy the previous slot's context
        if (!make(render, out, fl, flags)) {
            active_ = nullptr;
            if (!slots_.empty()) slots_.pop_back();
            cur_slot_ = static_cast<size_t>(-1);
            return nullptr;
        }
        NXLOG_I(kTag, "contexts alive: %zu (one per size, FSR follows the game's dynamic resolution)", slots_.size());
        return active_slot_;
    }
    void reset_contexts() {
        if (!ctx_ && slots_.empty()) return;
        cur_slot_ = static_cast<size_t>(-1);
        if (dev_) dev_->wait_idle();
        if (ctx_) {
            destroy_(&ctx_, nullptr);
            ctx_ = nullptr;
        }
        for (Slot& s : slots_) {
            if (s.ctx) destroy_(&s.ctx, nullptr);
        }
        slots_.clear();
        active_slot_ = nullptr;
        active_ = nullptr;
        max_render_ = {};
        max_out_ = {};
        ctx_flags_ = 0;
    }

    uint64_t slot_tick_ = 0;
    uint32_t seen_gen_ = 0;
    bool follow_size_active_ = false;

    ffxContext ctx_ = nullptr;
    VkExtent2D max_render_ = {}, max_out_ = {};
    uint32_t ctx_flags_ = 0;
    std::string version_;
    bool non_linear_ = false;   // the flag set the context (or the pending dispatch) was made for
    bool failed_ = false;
};

}  // namespace

void set_ffx_version_live(const char* version) {
    const std::string next = version ? version : "";
    if (effective_want_version() == next) return;
    {
        std::lock_guard<std::mutex> lk(g_ver_mu);
        g_live_want_version = next;
    }
    g_ffx_gen.fetch_add(1, std::memory_order_release);
}

std::string temporal_ffx_active_version() {
    std::lock_guard<std::mutex> lk(g_ver_mu);
    return g_active_version;
}

bool temporal_ffx_available() { return !find_dll().empty(); }

TemporalBackend* temporal_ffx(void* gfx_device) {
    static Ffx* inst = nullptr;
    static bool tried = false;
    if (!tried && gfx_device) {
        tried = true;
        auto* f = new Ffx();
        if (f->load(*static_cast<gfx::Device*>(gfx_device))) inst = f;
        else delete f;
    }
    return inst;
}

}  // namespace nxrt::extras
#endif  // _WIN32
