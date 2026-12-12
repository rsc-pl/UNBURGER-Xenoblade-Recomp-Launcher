# Provenance and licences

This directory is a minimal, file-level subset of the `tools/` tree of the recompilation project
this runtime derives from: the two libraries the native runtime compiles and links, their licences,
and nothing else.

| Path | Source | Licence |
|---|---|---|
| `tiling/include`, `tiling/src` | `tools/tiling` in that upstream tree, derived from Ryujinx.Graphics.Texture with the pattern of SuperMarioWonderRecomp `tools/maxwell` | MIT (Ryujinx Team and Contributors; BelmanteGu), texts in `tiling/licenses/` |
| `textures/include`, `textures/src`, `textures/cmake` | `tools/textures` in that upstream tree (ASTC → BC7 transcoder) | GPL-3.0-or-later |
| `textures/third_party/astc-encoder` | ARM astc-encoder 5.7.0, decode-only sources used by the transcoder | Apache-2.0, `textures/licenses/LICENSE.astc-encoder.Apache-2.0` |
| `textures/third_party/bc7enc_rdo` | bc7enc_rdo (bc7e), C++ port used by the transcoder | MIT-style attribution, `textures/licenses/LICENSE.bc7enc_rdo` |
| `textures/third_party/ispc`-derived headers | ISPC runtime helpers used by the generated BC7 port | BSD-3-Clause, `textures/licenses/LICENSE.ispc.BSD-3-Clause` |

The subset contains only the translation units, headers and CMake fragments the runtime build
reads (`tiling/src/tegra_tiling.cpp`, `textures/cmake/a2b_cpp.cmake` and the sources it adds).
Upstream READMEs, command-line tools, tests, benchmark data, generated binaries and the ISPC
toolchain are not copied. `astcenccli_internal.h` was removed because no retained source
includes it.

The runtime build selects this copy with `NXRT_TOOLS_DIR`; it does not read a `tools/`
checkout or any private reference at build or run time.
