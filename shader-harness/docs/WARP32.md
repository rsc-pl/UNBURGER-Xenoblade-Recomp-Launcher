# Portable NVIDIA warps

The offline GPU accessor reports 128 so Ryujinx lowers ballots and shuffles against the generic
four-word lane model. That is an upper bound for lowering, not a hardware subgroup requirement. A
single module works at Vulkan subgroup sizes 32, 64 and 128; the runtime still requests 32 where
the device exposes it.

- Guest lane: subgroup invocation ID & 31. Guest warp: invocation ID >> 5.
- Physical shuffle source: guest source | (invocation ID & ~31).
- Ballots and all five lane masks select the guest warp's uvec4 word.
- ANY/ALL/EQ use that ballot and compare ALL with `ballot(true)`, so inactive lanes and fragment
  helpers do not become false votes. A size <=32 select preserves native votes. REDUX and MATCH
  use the same ballot and shuffle helpers.
- MATCH.ANY (32/64-bit values) builds the per-invocation equality mask; MATCH.ALL keeps its
  predicate and all-active-mask-or-zero result.
- SHFL masks the source to five bits, honours UP's clamp and the segment, and returns the original
  value with a false predicate when the source is invalid. Wider subgroups shuffle from the
  invocation itself for invalid sources. The native-32 path is preserved.

Explicit `gl_SubgroupSize <= 32` selects let the driver drop warp-base selection, mask-word
selection and lane masking, and fold the emulated vote result on a native warp32. That is a
compiler-folding property, not a measured performance guarantee. No variants or runtime
specialization constants are involved.

Subgroups smaller than 32 keep their per-subgroup behaviour; they cannot reconstruct a guest warp
spread across subgroups. Vulkan's uvec4 ballot covers the supported 32/64/128 sizes. Undefined
reads from inactive lanes remain undefined, and active masks are never replaced with `0xffffffff`.
Fragment helpers follow Vulkan subgroup participation rules. Derivatives remain `OpDPdx`/`OpDPdy`,
and swizzle-add uses `lane & 3`, independent of the warp base. WARPSYNC remains a reconvergence
no-op; this path adds no cross-invocation barrier and does not broaden participation.

## Build and shipping

`shader-harness/build.sh` publishes a self-contained `linux-x64` harness; the launcher's AppImage
build compiles the same source and ships the result in the package. The launcher's Setup pipeline
uses that executable for extraction, translation and prefill. Cache keys use the harness source
digest, so changed translator source or patches do not reuse translated output from a different
build; a rebuild with a compatible SDK and the same relevant source inputs keeps the translation
identity.

## Verification

`spirv_harness --warp-tests` runs the synthetic Ampere programs and writes one module per case. It
covers subgroup shuffles and votes, image atomics, compute control flow, constant-buffer
addressing, `SURED.D` image reductions and fail-closed refusals. The cases are translation and
structure tests, not numerical GPU tests. The authored GLSL GPU probe checks numerical warp
isolation in compute and fragment stages, exhaustive shuffle clamp cases, votes, ballots, lane
masks, reductions, matching, divergent masks and partial fragment coverage; sizes the device or
stage does not support are reported explicitly.
