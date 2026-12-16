// SPDX-License-Identifier: GPL-3.0-or-later
// Temporal upscaling / anti-aliasing on the HDR scene before the game's tone map: AMD FSR 3.1 (FidelityFX API, temporal_ffx.cpp) and NVIDIA DLSS /
// DLAA (Streamline, temporal_dlss.cpp). Both SDKs are loaded at run time; nothing is linked.
//
// Inputs ("Temporal upscaling"):
//   colour   the scene: the HDR scene a tone-map draw samples, or an LDR post-tonemap picture a title's own upscale pass reads
//   depth    the depth target of the G-buffer pass (D24S8 in Pokopia), reversed-Z, NDC z = depth (NVN depth mode NEAR_IS_ZERO)
//   camera   the G-buffer vertex shaders' uniform block c3 (NVN uniform slot 0 of the vertex stage). The shared layout is column-major:
//            floats 0..15 the view-projection (jittered), floats 52..67 the view matrix. Xenoblade X publishes a row-major
//            block instead: view 0..11, projection 12..27, view-projection 28..43. In both, the projection's x / y w-column terms are
//            the sub-pixel jitter (zero without the game's TAA, about +-1 / width with [pkp] game_taa).
//   motion   made here by a compute pass from depth, the current jittered and the previous unjittered view-projection (camera motion only).
// The projection jitter is added by the runtime (temporal_jitter_block): the game's own TAA jitter does not reach the scene camera.
#pragma once
#include <volk.h>

#include <cstddef>
#include <cstdint>
#include <string>
#include <vector>

#include "extras/dlss_model.h"
#include "nxrt/extras.h"

namespace nxrt::extras {

// One frame's inputs for a backend: every image is owned by the temporal pass, in VK_IMAGE_LAYOUT_GENERAL, readable and writable by compute.
struct TemporalImage {
    VkImage image = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
    VkFormat format = VK_FORMAT_UNDEFINED;
    uint32_t width = 0, height = 0;
    VkImageUsageFlags usage = 0;
};
struct TemporalFrame {
    TemporalImage color, depth, motion, output;
    VkExtent2D render = {}, out = {};
    float jitter_px[2] = {};         // the projection's sub-pixel offset in pixels (FSR convention: +x right, +y down in the picture)
    float mv_scale[2] = {};          // motion vectors are in UV units: times the render size gives pixels
    uint32_t network_id = 0;         // NVN DLSS network id; 0 for the single caller of the generic scene path
    bool reset = false;              // no usable history (first frame, camera cut, size change)
    bool depth_inverted = true;      // true: reversed-Z (near=1, far=0); false: forward-Z (near=0/-1, far=1)
    bool is_hdr = true;              // true: linear HDR colour before the tonemap; false: post-tonemap LDR [0..1]
    bool auto_exposure = true;       // true: let the upscaler estimate exposure from the colour; false: pre-exposed / display-referred
    float pre_exposure = 1.0f;       // exposure already applied to the colour (FFX preExposure / NGX InPreExposure); 1 = none
    float frame_ms = 16.7f;
    float near_z = 0.1f, far_z = 1000.0f, fov_y = 1.0f, aspect = 1.0f;
    float sharpness = 0.0f;          // 0..1, FSR's RCAS
    // camera (column-vector convention, stored column-major: the memory layout of a row-major matrix in row-vector convention, as Streamline wants)
    float view_to_clip[16] = {}, clip_to_view[16] = {}, clip_to_prev_clip[16] = {}, prev_clip_to_clip[16] = {};
    float cam_pos[3] = {}, cam_up[3] = {}, cam_right[3] = {}, cam_fwd[3] = {};
};

class TemporalBackend {
public:
    virtual ~TemporalBackend() = default;
    virtual const char* name() const = 0;
    // Records the upscale into cb (outside any render pass). False: nothing recorded (the caller falls back to the game's own picture).
    virtual bool evaluate(VkCommandBuffer cb, const TemporalFrame& f) = 0;
};

// ---- what the replay calls (nvn_replay.cpp) --------------------------------------------------------------------------------------
// The active render region a temporal evaluation uses: the colour picture. The depth target may be the title's DRS-sized G-buffer; the
// input pass resamples it to this region instead of treating the smaller extent as a crop.
inline bool temporal_render_extent(uint32_t color_w, uint32_t color_h, uint32_t depth_w, uint32_t depth_h, uint32_t* out_w,
                                   uint32_t* out_h) {
    if (!color_w || !color_h || !depth_w || !depth_h) return false;
    if (out_w) *out_w = color_w;
    if (out_h) *out_h = color_h;
    return true;
}
// The temporal mode the scene upscale should use. Normally [upscale] mode. A title whose only upscale is its own 1080p->4K compute
// pass (Xenoblade X) has no [upscale] mode of its own: its scene upscaler follows [dlss] upscaler when that names a
// temporal backend, so the F1 Upscaler control reaches the scene pass as well.
UpscaleMode scene_upscale_mode();
bool temporal_wanted();   // a temporal mode is selected (scene_upscale_mode() is FSR 3, DLSS or DLAA)
// A G-buffer draw: `words` is the vertex stage's uniform slot 0 (bytes / 4 words). Keeps the first block that holds a valid camera this frame.
void temporal_note_gbuffer(const uint32_t* words, size_t n_words);
bool temporal_camera_ready();   // a camera was kept since the last evaluation
// The scene camera's jitter. Pokopia's own TAA jitter (0x7102574a18, written into a view object's projection at +0xc0) never reaches the
// G-buffer camera block (its view-projection stays unjittered with the enable forced), so the runtime jitters every vertex uniform
// slot 0 block that holds a valid camera: a Halton(2, 3) offset of the frame (8 phases; 16 for the Xenoblade X row-major block)
// of +-0.5 px of width x height is added to the view-projection in `words` (a copy the draw then binds). False: not a camera block,
// already jittered, or [upscale] jitter = 0.
bool temporal_jitter_block(uint32_t* words, size_t n_words, uint32_t width, uint32_t height, uint64_t frame);
// The tone-map draw: colour (view in SHADER_READ_ONLY_OPTIMAL) and depth (depth-aspect view, layout depth_layout) of the scene, both at least
// `render` large; depth_neg_one: NVN depth mode NEAR_IS_MINUS_W (NDC z = 2 d - 1). Returns the result (`out` large, GENERAL layout, readable by
// fragment shaders after the recorded barrier) or null (nothing recorded: the draw keeps its own input).
VkImageView temporal_evaluate(void* gfx_device, VkCommandBuffer cb, VkImageView color, VkImageView depth, VkImageLayout depth_layout, VkExtent2D render,
                              VkExtent2D out, bool depth_neg_one, bool is_hdr = true);
// The same evaluation with an explicit backend mode, for a title whose upscale pass is not [upscale] mode (XBX follows
// [dlss] upscaler). The mode must be FSR 3, DLSS or DLAA; history resets when it differs from the previous evaluation.
VkImageView temporal_evaluate_as(UpscaleMode mode, void* gfx_device, VkCommandBuffer cb, VkImageView color, VkImageView depth,
                                 VkImageLayout depth_layout, VkExtent2D render, VkExtent2D out, bool depth_neg_one, bool is_hdr = true);
// The image the last evaluate() wrote (VK_NULL_HANDLE before the first one), for a caller that binds it directly.
VkImage temporal_last_output_image();

// Native Linux NVIDIA NGX Vulkan extension queries (no-ops on Windows or without NXRT_HAVE_NGX_LINUX). The device layer merges
// these into the instance/device lists only when the extension is actually advertised, so a machine without the NGX runtime still starts.
void ngx_linux_instance_extensions(std::vector<std::string>& out);
void ngx_linux_device_extensions(VkInstance instance, VkPhysicalDevice physical, std::vector<std::string>& out);

// ---- backends --------------------------------------------------------------------------------------------------------------------
// gfx_device: the gfx::Device. Null when the SDK cannot be loaded or the GPU does not support it (logged once).
TemporalBackend* temporal_ffx(void* gfx_device);
TemporalBackend* temporal_dlss(void* gfx_device, bool dlaa);
// True when the backend's runtime files can be found (for the F1 page; does not load anything).
// On native Linux this means the NGX runtime library is present, not that DLSS will initialise:
// the device, driver and selected mode are separate and the launcher reports them separately.
bool temporal_ffx_available();
bool temporal_dlss_available();
bool temporal_dlss_started();   // Streamline was initialised before the Vulkan instance (needed for DLSS; set by streamline_preinit)
// [dlss] preset: the DLSS model ("default", "J", "K", "L", "M", "auto" alias) as requested; the live call applies on the next evaluation.
void set_dlss_preset_live(const char* preset);
std::string dlss_preset_current();
// Requested vs effective model reporting (DlssModelReport in dlss_model.h). effective is the hint for the active
// quality mode; actual is filled only from runtime log lines and stays "unconfirmed" without one.
DlssModelReport dlss_model_report();
// Guest thread: the NVN network is finalized. The render thread releases its NGX feature slots before the next create.
void temporal_dlss_network_finalized(uint32_t network_id);
// Live FSR version override (e.g. "3.1", "4.1", "2.3"): tears down and rebuilds the FidelityFX context on the next evaluation.
void set_ffx_version_live(const char* version);
std::string temporal_ffx_active_version();   // e.g. "FSR 3.1.6" / "FSR 4.1.2" once a context has been created

// Streamline must own vkCreateInstance / vkCreateDevice / the swapchain calls: when the start-up mode is DLSS or DLAA, this loads
// sl.interposer.dll, runs slInit and returns its vkGetInstanceProcAddr for volkInitializeCustom (vk_device.cpp). Null: use the normal loader.
PFN_vkGetInstanceProcAddr streamline_preinit();
bool streamline_framegen_available();
void streamline_check_framegen(VkPhysicalDevice physical);
void streamline_shutdown();   // after swapchains/resources, before destroying the Vulkan device; keep interposer mapped

}  // namespace nxrt::extras
