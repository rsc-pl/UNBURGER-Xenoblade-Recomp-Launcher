# Render resolution contract

This is the contract for the shared renderer in `runtime-native/src/gfx` (the NVN Vulkan back
end and the play layer). This document is the single definition of the resolution terms the
back end uses. Sizes are never inferred from one another by coincidence: a sampler, a viewport, a
scissor, a storage dispatch and a copy each name the extent they mean below.

The renderer never assumes a single fixed output. It resolves every mode coherently and leaves the
guest's own dynamic-resolution behaviour intact where the title uses it.

## 1. The dimensions

These are distinct quantities. Two of them can be equal in a given frame; that equality is never a
reason to treat one as the other.

| Term | What it is | Where it lives |
|---|---|---|
| **Host window** | The OS window client area (SDL). Not a texture. | `window_w/h` handed to `GamePlay::install_render`; `DisplaySettings`. |
| **Swapchain** | The Vulkan presentable images. Their extents come from the window (or the chosen internal resolution); presentation crops/blits the guest's window texture into them. | `nvn_present.cpp`, `nvn_present_pass`; `GameViewportInfo::base_w/h` when a crop applies. |
| **Guest logical resolution** | The NVN window texture the guest renders its final, pre-upscale picture into (the "present" texture). Marked `Texture::is_display`. | The NVN texture's own size; `TextureBuilderInfo::width/height`. |
| **Internal scene resolution** | The game's 3D render targets: the G-buffer, depth and their full-res auxiliaries. This is what the upscaler reconstructs from. | Scene render targets; scaled by `attachment_scale()` unless the title fixes it. |
| **G-buffer** | The colour targets of the scene set that hold normals, albedo, material data. Scales with the scene; never sampled at a different ratio than the depth/colour pair it belongs to. | Part of the scene set. |
| **Depth** | The depth/stencil target paired with the scene colour targets. Same scale as the scene colour target. | Depth `Texture`. |
| **Aux** | Auxiliary scene targets (velocity, prev-depth, masks, half/quarter-res effect masks). Follow the scene scale, with the width caps in §4. | Scene set. |
| **Full-res effects** | Post-process targets at output resolution (bloom, tone map, UI composite). Scaled by the output scale and the output-height lock, not by the scene scale. | Targets at or above `[gfx] output_min_width` (default 1920). |
| **Half-res effects** | Effect masks at half/quarter of the scene (e.g. 960x540, 640x360). Follow the scene scale unless capped, so they stay texel-aligned with the scene. | Small targets; §4 caps. |
| **Reconstruction input** | The image the upscaler reads (the scene, or a resolved copy of it). Its extent is the scene extent. | `DlssEval` colour region. |
| **Reconstruction output** | The upscaler's output texture. A render target in all but name but never a scene target: it resolves to the output size even when its guest size equals the scene size. | `Texture::is_reconstruction_output`, set by `dlss_replay()`. |
| **HUD / UI** | 2D UI, menus, subtitles. Drawn into the guest's UI set (often the window texture or a separate output-sized set). Not a scene target; never classified as one by size alone. | Display/UI targets. |
| **Upscaler dims** | The upscaler's input and output extents, derived from the reconstruction input/output regions each frame. | `region_of()` results in `api_dlss_replay.cpp`. |

## 2. The scale settings

Three independent knobs decide whether and how the back end resizes a target:

- `[gfx] render_scale` (a factor) or the play-setting `gfx::tuning().render_scale`: the scene-side
  scale.
- `[gfx] output_scale` (default: the scene scale): the output-side scale, applied to targets at
  least `[gfx] output_min_width` wide.
- `[upscale] render_quality` (a mode with a `share`): derives the scene and output scales from the
  output height, and may lock the scene ladder.

`render_scale_now()` / `output_scale_now()` / `quality_output_height_live()` expose them.
`attachment_scaling_active()` is true when **any** of them implies a resize, including the case
where both scale factors read 1 but a 4K post-process target is still shrunk to the selected output
height (1080p Quality). That is why the support buffer's per-texture texelFetch/gl_FragCoord scales
are keyed off `attachment_scaling_active()` and `has_scaled_non_display_textures()`, not off a raw
"scale != 1" test.

## 3. Fixed resolution (a title that sizes its own scene)

Some titles (the Switch 2 edition of Xenoblade 3) size their own 3D scene and reconstruct it
themselves. For those the back end must not scale the scene a second time. The contract:

- `GamePlay::fixed_render_resolution` (in `src/gfx/play/play_game.h`) is the title's declaration
  that it sizes its scene. The game module sets it and owns the scene-size hooks; the shared
  renderer only reads it.
- `QualityScales` (in `nvn_gpu_texture.cpp`) latches, once, on first use:
  - `scene = 1.0f` (the scene is not scaled by NVN), and
  - `fixed_scene_w/h`, the exact guest scene size.
- The exact size comes from `gfx::tuning().fixed_scene_width/height` when the game publishes one
  (it does, because its own clamp may differ from the plain share), otherwise it is derived from
  `[upscale] render_quality`'s share at the output height.
- `nxrt::fixed_render_dimension(output, share)` (in `include/nxrt/render_quality.h`) rounds to whole
  4-texel groups (block-compressed layouts work in 4x4 blocks). A share of 0 (console) or an unknown
  output returns 0.
- `nxrt::clamp_xc3_scene(w, h)` keeps the aspect and caps a pinned scene at
  `kXc3SceneMaxWidth/Height` (1920x1080). The cap is the title's own supported maximum: its
  reconstruction pipeline is built around a 1080p scene, and a larger pin leaves it without a
  valid output (the world is not composited even though the larger targets exist). The game layer
  clamps through this helper before publishing.
- A selection above that maximum is not silently mapped upward. The game module logs the requested
  and actual scene sizes, and the F1 Graphics page prints the size the title actually builds with a
  note that the higher presets share that scene. The selection is still stored as intent, so it
  remains meaningful at a lower output resolution.

Once latched, a scene target whose guest size equals `fixed_scene_w/h` is left at 1x. A fixed-tier
change requested by the game module is applied at the next frame boundary
(`apply_pending_render_quality()`), which recomputes the fixed size, so it takes effect without a
restart. An explicit `[gfx] render_scale` or `output_scale` override, the `console` mode and a
boot-time `[xc2] native_res` choice are read once, so changing one needs a restart (documented, not
hidden). The published size is read at each recomputation, so a fixed title must publish before the
first scene texture is used; the game module does so in its render hooks.

### Modes are preserved

- The **console** mode (`share == 0`) uses the title's own dynamic resolution: the title does not
  pin a scene, the scene hooks stay out, and the guest resizes its targets itself.
- `native`, `quality`, `balanced`, `performance` and `ultra_performance` each resolve through the
  same `render_quality_scales()` and, for a fixed title, the same fixed-scene derivation. For a
  title whose scene is capped (Xenoblade 3 at 1920x1080), presets whose share would exceed the cap
  resolve to the same scene size; the effective sizes are reported as described above rather than
  presented as a larger render.
- Render-quality presets select the scene scale. Output resolution and aspect ratio are selected
  independently by the display settings and the title's resolution hooks. The frame limit is
  independent of the scene preset, and no mode adds a launcher option.

## 4. Attachment classification (`attachment_scale`)

`attachment_scale(const Texture&)` and its pure helper
`compute_attachment_scale_roles()` decide a render target's image scale in this order:

1. **Reconstruction output.** `Texture::is_reconstruction_output` is excluded from rule 2: it must
   resolve to the output size even when its guest size equals the fixed scene size (1080p at 4K
   Performance).
2. **Fixed scene.** With a latched fixed scene and `!is_reconstruction_output`, a target whose size
   is exactly `fixed_scene_w` x `fixed_scene_h` gets 1.0x.
3. **Size rules** (`compute_attachment_scale`): at or above `output_min_width` use the output scale,
   else the scene scale; cap output-side derivative targets; keep 960x540 at the half-res path;
   handle targets taller than 1080 lines through the output height; then refuse to scale
   block-compressed, non-2D, pitch-linear/video, small (<32) or power-of-two targets.
4. **Present/window target.** For `Texture::is_display`, when presentation crops to the guest's base
   size (`GameViewportInfo::apply_present_crop`), raise the scale to cover `base_w/h`, never above
   1x, so a window texture larger than the base is left whole and the crop reads a fully written
   image.

The classification is per `Texture` object, not per shared image. Aliasing (`tex_or_null` sharing a
`TexGpu` between two `Texture`s) never leaks a role: a role flag lives on the `Texture`.

### Reconstruction identity and texture lifecycle

`Texture::is_reconstruction_output` is set on the render thread in `dlss_replay()` immediately
before the upscaler makes the output an attachment. A `Texture` is created per
`nvnTextureInitialize` (re-initializing an `nvnTexture` destroys the old object first), so a role
flag can never stick to a reused texture: a new object starts `false`. Finalize/destroy removes the
object, so nothing survives into a later frame's unrelated texture. The explicit reset in
`nvnTextureInitialize` documents and guarantees this invariant.

## 5. Coherence across state changes

- **Title / save / transition.** The scale settings and the fixed scene are latched once; a
  transition does not re-latch them. Role flags are per-texture and are re-derived from live use.
- **Dynamic resolution (guest).** A title using the console mode keeps resizing its scene. The
  fixed-scene shortcut only exempts a target of exactly the latched size; other scene sizes go
  through the size rules with `scene = 1.0`, so the guest's choice is honoured at 1x, not scaled.
- **Mode change.** On a fixed title a fixed upscaler tier or output preset can apply live: the
  play layer applies the selection through `set_render_quality_live_impl()` only when the current
  game exposes a live resolution callback and `can_apply_resolution_live()` accepts it. The render
  thread then applies the pending tier at the next frame boundary through
  `apply_pending_render_quality()`, which recomputes the fixed scene. The console mode, an explicit
  `[gfx] render_scale` or `output_scale` override and a boot-time `[xc2] native_res` choice are
  read once, so changing one takes effect on the next process start. A non-fixed title follows the
  same boot-time rule for its scale settings; it has no pending fixed-scene tier.
- **Resize.** The window texture, present crop (`base_w/h`) and swapchain are re-read per frame;
  `attachment_scale` consults the live `GameViewportInfo` for the display target only.
- **Upscaler.** The reconstruction input is the scene extent; the output resolves to the output
  size via rule 1. In- and out-dims are read from the evaluation's regions, not assumed equal.
- **Aspect.** The present crop uses the guest base size; the fixed scene size is whatever the game
  published (it already accounts for the aspect). Output resolution and aspect are selected by the
  display settings (`[am] resolution`, `[display]` in `controls.ini` and `[xc2] ultrawide`) and the
  title's resolution hooks; no path rescales by a guessed 16:9.

## 6. XB2 / non-fixed titles

With `fixed_render_resolution` unset, `QualityScales.fixed_scene_w/h` stay 0, rule 2 never fires,
and the scale path is exactly the general size-rule path. The present-crop raise (rule 4) only acts
on a `is_display` texture whose guest base is cropped to a smaller area than the texture; the XB2
paths that do not set `apply_present_crop` are unchanged.

## 7. Xenoblade X

Xenoblade X sizes its 3D scene itself and finishes the picture in a dedicated spatial
compute pass (`97f8cdb9ffb73869`, `cp_t_cb0_18` -> `cp_i_cb0_1C_`) before it draws the 4K HUD.
Its scene top rung is 1920x1080. The title's own dynamic resolution can step below that under
load, and the NVN back end scales the scene it actually builds by the output scale (2.0 at
2160p). The effective scene is the guest target size multiplied by that scale, not a fixed 4K
scene.

The dedicated pass is replaced by the scene temporal upscaler when `[upscale] mode` selects FSR 3,
DLSS or DLAA, the runtime recognises that pass from its compute-shader bindings and has the
G-buffer camera and depth for it. `[upscale] mode = fsr1` or `nis` is the post-present window
sharpener, not a scene upscaler, and does not select the scene backend. XBX normally leaves
`[upscale] mode` unset, because its upscale is that compute pass rather than an NVN DLSS call; the
same replacement therefore follows `[dlss] upscaler` when it selects `dlss` or `fsr3` (`auto`
follows the available backend). The replacement reads the colour picture and the G-buffer depth.
The colour picture is the active region: it stays at the fixed post-tonemap size (1920x1080,
scaled to the output) while the title's DRS changes the G-buffer depth size. The input pass samples both in normalised
coordinates at the colour size, so a smaller DRS depth target is resampled to the colour region
instead of being read as a top-left crop. The temporal input therefore stays at the colour size
across a DRS step, which preserves native DLAA and avoids feature switching. Without a backend for
the selection, or before the pass and its camera are recognised, the title's own spatial pass
remains; `taau` has no scene backend in this path.

The G-buffer camera block is row-major: view at floats 0..11, projection at 12..27 and
view-projection at 28..43. It receives the runtime's 16-phase Halton jitter, which is also the
camera the temporal pass reprojects with. The jitter changes only the projection's x/y offset, never
its scale, so the field of view is unchanged across a dynamic-resolution step.

`[upscale] lock_render_size` is the Xenoblade 2 boot's dynamic-resolution lock and has no XBX
equivalent in this build: the title's own dynamic resolution is not hooked. The log reports the
original target size and the effective scaled size whenever the targets are rebuilt, so a request
above the scene that the title builds is not presented as internal 4K.

## 8. Code map

- `include/nxrt/render_quality.h`: `fixed_render_dimension`, `clamp_xc3_scene`, `kXc3SceneMax*`.
- `include/nxrt/gfx_tuning.h`: `fixed_scene_width/height` (published scene size).
- `src/gfx/play/play_game.h`: `GamePlay::fixed_render_resolution`.
- `src/gfx/nvn/nvn_core.h`: `Texture::is_reconstruction_output`.
- `src/gfx/nvn/nvn_gpu_texture.cpp`: `QualityScales`, `compute_attachment_scale_roles`,
  `attachment_scale`, `attachment_scaling_active`, `has_scaled_non_display_textures`.
- `src/gfx/nvn/api_dlss_replay.cpp`: sets the reconstruction-output role.
- `src/gfx/extras/temporal.cpp`: `scene_upscale_mode()`, `temporal_evaluate_as()`, the camera
  layouts and the jitter.
- `src/gfx/nvn/nvn_replay.cpp`: `try_temporal_upscaled_output_compute()` replaces the XBX
  post-tonemap compute pass when a temporal backend is selected.
- `src/gfx/nvn/api_texture.cpp`: resets the role on texture creation.
- `src/gfx/nvn/nvn_replay.cpp`: the actual viewport and scissor of every pass are the guest's
  rectangles multiplied by `P.scale`, and `P.scale` is the pass's target scale from
  `attach_targets()` → `tex_scale_wanted()` → `attachment_scale()` (per target, role-aware). So a
  fixed scene pass draws at 1x with the guest's scene-coordinate viewport, and the upscaler's
  output pass draws at the output scale. The support buffer and the scale-dependent pass logic
  follow `attachment_scaling_active()` / `has_scaled_non_display_textures()`.
- `src/gfx/nvn/nvn_gpu.cpp`: `scale_viewport_info` / `scaled_game_viewport_info`: the *diagnostic*
  readout the overlay HUD prints ("3D scene" and %). It is not the render viewport. It deliberately
  goes through the role-less `compute_attachment_scale`, so for a fixed title it reports the
  post-scale (share-derived) scene number rather than the pinned guest scene; the rendered
  viewport never depends on it.
