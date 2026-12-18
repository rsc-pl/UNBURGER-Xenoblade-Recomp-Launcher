// SPDX-License-Identifier: GPL-3.0-or-later
// PBR & screen-space lighting pass (XeGTAO + Screen-Space Contact Shadows + G-Buffer Debug).
#pragma once
#include <volk.h>

#include <cstddef>
#include <cstdint>

namespace nxrt::extras {

// True when PBR lighting or the G-Buffer debug overlay is enabled in the live F1 state.
bool pbr_lighting_wanted();

// Feed camera matrices from G-Buffer vertex UBO0 (same convention as temporal_note_gbuffer).
bool pbr_note_gbuffer_camera(const uint32_t* words, size_t n_words);

// Feed frame-exact CSM 0..2 matrices and shadow tone (fp_c3[4..15], fp_c3[29].xy) from SunShadowMask draw UBO.
bool pbr_note_shadow_mask_ubo(const float* fp_c3, size_t n_floats);

// Telemetry helpers for replay diagnostics (live F1 status + work/pbr_diag.json).
void pbr_note_diag_gbuf_seen();
void pbr_note_diag_gbuf_meta(uint32_t draws, uint32_t draws_after, uint32_t col_id, uint32_t etc_id, uint32_t nom_id, uint32_t dep_id, const char* trigger);
void pbr_note_diag_scene_tex(uint32_t scene_id);
void pbr_note_diag_tonemap(const char* hash);
void pbr_note_diag_skip(const char* reason);

// Copies G-Buffer color targets (col=albedo, etc=metal/gloss/matid, nom=view normal+ao) and linearizes hardware depth.
// Must be called outside any active render pass. `col`, `etc`, `nom` must be in VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
// `depth_view` must be in `depth_layout` (readable by compute shader).
bool pbr_capture_gbuffer(void* gfx_device, VkCommandBuffer cb,
                         VkImage col, VkFormat col_fmt,
                         VkImage etc, VkFormat etc_fmt,
                         VkImage nom, VkFormat nom_fmt,
                         VkImageView depth_view, VkImageLayout depth_layout,
                         VkExtent2D extent, int depth_mode,
                         VkImage vel = VK_NULL_HANDLE, VkFormat vel_fmt = VK_FORMAT_UNDEFINED);

bool pbr_shadow_pcss_wanted();

bool pbr_capture_shadow_mask(void* gfx_device, VkCommandBuffer cb,
                             VkImage src_image, VkFormat src_format,
                             VkExtent2D extent,
                             const VkImageView csm_views[3] = nullptr,
                             const VkImageLayout csm_layouts[3] = nullptr,
                             const VkExtent2D csm_extents[3] = nullptr);

void pbr_copy_shadow_mask_back(void* gfx_device, VkCommandBuffer cb,
                                VkImage dst_image, VkFormat dst_format,
                                VkExtent2D extent);

bool pbr_csm_capture_wanted();
void pbr_capture_csm_cascades(void* gfx_device, VkCommandBuffer cb,
                              const VkImageView views[3], const VkImageLayout layouts[3],
                              const VkExtent2D extents[3], uint32_t count);

// Runs half-res XeGTAO + half-res Contact Shadows + full-res bilateral composite / debug visualization.
// Must be called outside any active render pass. `scene_color` must be in `scene_layout`.
// Returns an RGBA16F VkImageView in VK_IMAGE_LAYOUT_GENERAL (or VK_NULL_HANDLE on failure / if G-Buffer wasn't captured).
VkImageView pbr_evaluate(void* gfx_device, VkCommandBuffer cb,
                         VkImageView scene_color, VkImageLayout scene_layout,
                         VkImageView late_depth, VkImageLayout late_layout,
                         VkExtent2D scene_extent, uint32_t frame_index,
                         uint64_t serial, uint64_t completed,
                         VkImage* out_image = nullptr);

void pbr_shutdown();

}  // namespace nxrt::extras
