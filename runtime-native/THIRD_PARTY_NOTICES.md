# Third-party notices

## miniz (public domain / Unlicense)

`vendor/third_party/miniz/` (`miniz.c`, `miniz.h`, `LICENSE`) is the inflate implementation
vendored by the upstream runtime tree (`third_party/miniz/`). It is included directly by the
vendored XC2 nav-mesh reader and is not linked as a separate target. The files carry their own
public-domain statement and the `LICENSE` alongside them.

## PBR multi-bounce ambient occlusion (Skyrim Community Shaders, GPL-3.0)

`scripts/gen_pbr_shaders.py` writes `src/gfx/extras/pbr_shaders.inc`. The six-line multi-bounce
ambient-occlusion expression in it follows `MultiBounceAO` from Skyrim Community Shaders
(`package/Shaders/Common/Shading.hlsli`, https://github.com/community-shaders/skyrim-community-shaders),
which is GPL-3.0 (`COPYING.txt` in that repository). The method itself is the Activision GTAO
multi-bounce approximation from Jimenez et al., "Practical Realtime Strategies for Accurate
Indirect Occlusion" (2016). Skyrim Community Shaders is GPL-3.0 and this runtime is
GPL-3.0-or-later, so the derived expression is distributed under the same terms; the complete
GPL-3.0 text is the `LICENSE` file at the repository root. The rest of the generated file is this
project's or the upstream v0.4.0 PBR composite's, covered by
`vendor/xc2/UPSTREAM-PROVENANCE.md`.

## XC2 PBR workbench tools (`weile10000/xc2-ns2-recomp` v0.4.1, GPL-3.0-or-later)

`tools/pbr/` contains the Python workbench scripts from the upstream `tools/pbr/` directory and
`arh_index.py` from upstream `tools/mods/`, adapted for this tree's runtime layout. They are
distributed under GPL-3.0-or-later, the same licence as this project. The upstream paths, source
SHA-256 values and local adaptations are recorded in `tools/pbr/PROVENANCE.md`. Pillow and NumPy
are not part of the runtime source tree; they ship only inside the managed Python payload, whose
`licenses/` directory records their licence texts and dependency provenance.

The nxrt files below name SuperMarioWonderRecomp as a source in their header comments: include/nxrt/diag.h, include/nxrt/dispatch.h, include/nxrt/ipc.h, include/nxrt/kernel.h, include/nxrt/memory.h, include/nxrt/module.h, include/nxrt/svc.h, src/core/dispatch.cpp, src/diag/memguard.cpp, src/diag/watchdog.cpp, src/ipc/ipc.cpp, src/ipc/sm.cpp, src/kernel/handles.cpp, src/kernel/kernel_sync.cpp, src/kernel/svc.cpp, src/kernel/svc_info.cpp, src/kernel/svc_memory.cpp, src/kernel/svc_thread.cpp, src/kernel/thread.cpp, src/kernel/time.cpp, src/loader/module.cpp.

## SuperMarioWonderRecomp (MIT)

Source: the SuperMarioWonderRecomp repository's `LICENSE` file, reproduced verbatim:

```text
MIT License

Copyright (c) 2026 BelmanteGu

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## smo-recomp, ScarletNX and ssbu-recomp (GPL-3.0)

`src/media/movie_mf.cpp` (the `movie::` library on Media Foundation) follows the design of smo-recomp `runtime/services/nnmovie_mf.c` (GPL-3.0): the object layouts of the library, the decoder's two buffer pools, and the token that carries a decoded sample from the extractor to a decoder. The code is rewritten for nxrt (C++, a decode-ahead worker, edit lists, the plain exported wrappers instead of virtual calls).

The nxrt parts that come from smo-recomp and ScarletNX are under GPL-3.0, like nxrt itself (GPL-3.0-or-later). The same holds for the ssbu-recomp references in `include/nxrt/diag.h`, `src/eh/*` (facts read from `runtime/eh_runtime.h` and `runtime/nncxxrt.c`: header layout of the SDK's libc++abi, the non-unique-name bit) and `src/core/hooks.cpp` (idea only). Upstream licence files: smo-recomp `LICENSE` (GPL-3.0), ScarletNX `LICENSE` (GPL-3.0; its source headers say GPL-3.0-or-later), ssbu-recomp `LICENSE` (GPL-3.0). The GPL-3.0 text for nxrt is the `LICENSE` file at the repository root.

## LLVM libc++abi (Apache-2.0 with LLVM exceptions)

`src/eh/typeinfo.cpp`, `src/eh/unwind.cpp`, `include/nxrt/eh.h` and `tests/lift/guest/rt2.h` follow the behaviour and data layouts of LLVM libc++abi (`libcxxabi/src/private_typeinfo.cpp`, `cxa_exception.h`, `cxa_exception.cpp`, `cxa_personality.cpp`), read from the llvm-project repository on 2026-10-21. The code was written from that behaviour and from the Itanium C++ ABI; no libc++abi source text was copied. The licence of the upstream files is Apache-2.0 WITH LLVM-exception (https://llvm.org/LICENSE.txt), which is compatible with GPL-3.0-or-later for this use. This source tree does not contain a separate copy of that licence text; a binary distribution must include it with the other bundled notices.

## recomp `oracle/e2e/rt/eh_rt.cpp` (GPL-3.0-or-later)

`src/eh/unwind.cpp` and `src/eh/catch_call.cpp` rework the table walk and landing protocol of this test-only runtime (same upstream project and licence). `tests/tools/guest_build.py` and `tests/tools/unicorn_expect.py` import that project's `build_prog.py` and `unicorn_side.py` from a local `recomp/oracle/e2e` checkout at build time without copying them.

## leitoga/XCX-PC-PORT (GPL-3.0)

`targets/xcxns2/native/xcx_boot.cpp` adapts the Xenoblade X boot sequence and the two SDK hook
handlers from this port at revision `f5bf9590a0eabbbcf7853ddf90a51514c8ab124f`, which is itself
built on `weile10000/xc2-ns2-recomp`, the project's pinned upstream. The four-module loader table,
the boot-parameter write at `sdk+0x150244` and the VammManager initializer before
`sdk+0x14e040` follow that source.

The snapshot's `LICENSE` is the GNU General Public License version 3 text (byte-identical to this
repository's `LICENSE`, SHA-256 `3972dc9744f6499f0f9b2dbf76696f2ae7ad8af9b23dde66d6af86c9dfb36986`),
and its README states "GNU GPL v3"; its adapted source file carries
`SPDX-License-Identifier: GPL-3.0-or-later`. The adaptation keeps that grant and is distributed under
GPL-3.0-or-later. No copyright or licence notice from the snapshot is removed. The earlier
`leitoga/xcx-switch2-port` snapshot publishes no licence file; it was read for facts only and no
code was taken from it.

## libnx (ISC)

`tests/tools/gen_hipc_vectors.py` re-implements the message packing of libnx `sf/hipc.h` and `sf/cmif.h` to produce independent test vectors. libnx is distributed under this licence:

```
Copyright 2017-2018 libnx Authors

Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee is hereby granted, provided that the above copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
```

## Graphics shell

The graphics shell (`src/gfx`, `cmake/gfx*.cmake`) downloads the components below at configure time, each pinned by URL and SHA256 (see README.md, "Third-party code fetched at configure time"). The generated NVN tables take names, argument classes and object sizes from the headers named at the end of this section.

### SDL3 (zlib)

Source: SDL 3.4.18, `LICENSE.txt`:

```text
Copyright (C) 1997-2026 Sam Lantinga <slouken@libsdl.org>

This software is provided 'as-is', without any express or implied
warranty.  In no event will the authors be held liable for any damages
arising from the use of this software.

Permission is granted to anyone to use this software for any purpose,
including commercial applications, and to alter it and redistribute it
freely, subject to the following restrictions:

1. The origin of this software must not be misrepresented; you must not
   claim that you wrote the original software. If you use this software
   in a product, an acknowledgment in the product documentation would be
   appreciated but is not required.
2. Altered source versions must be plainly marked as such, and must not be
   misrepresented as being the original software.
3. This notice may not be removed or altered from any source distribution.
```

### volk (MIT)

Copyright (c) 2018-2026 Arseny Kapoulkine. MIT licence, same text as the Wonder notice above.

### VulkanMemoryAllocator (MIT)

Copyright (c) 2017-2026 Advanced Micro Devices, Inc. All rights reserved. MIT licence, same text as the Wonder notice above.

### Zstandard 1.5.7 (BSD-3-Clause; dual-licensed BSD or GPL-2.0, used under BSD)

The library sources (lib/common, lib/compress, lib/decompress), fetched pinned by cmake/gfx_deps.cmake, compress and read the
shader preload pack (src/gfx/nvn/nvn_shaders.cpp).

```
BSD License

For Zstandard software

Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved.

Redistribution and use in source and binary forms, with or without modification,
are permitted provided that the following conditions are met:

 * Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

 * Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

 * Neither the name Facebook, nor Meta, nor the names of its contributors may
   be used to endorse or promote products derived from this software without
   specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
(INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON
ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### Dear ImGui (MIT)

Copyright (c) 2014-2026 Omar Cornut. MIT licence, same text as the Wonder notice above.

### Vulkan-Headers (Apache-2.0 OR MIT)

Copyright 2015-2026 The Khronos Group Inc. Files fall under Apache-2.0 or MIT (SPDX `Apache-2.0 OR MIT`); nxrt uses them under MIT.

### NVN interface facts

`src/gfx/nvn/nvn_table.inc` and `nvn_sizes.inc` list NVN function names, argument classes and object sizes. They were read from `nvn.h` of the mp1r-practice-mod repository (MIT notice in the file: "Copyright (c) 2020 h1k421"; the repository as a whole is GPL-2.0) and checked against smo-recomp, ssbu-recomp (both GPL-3.0), SuperMarioWonderRecomp (MIT, Copyright (c) 2026 BelmanteGu) and LASRecomp (MIT, Copyright (c) 2026 Peiikai). No source text is copied into the tables.

### NVN header (MIT) and shader cache module

`src/gfx/nvn/third_party/nvn/nvn.h` is the NVN header of the mp1r-practice-mod repository, copied with its MIT notice ("Copyright (c) 2020 h1k421") and a few corrected typedefs (marked in the file). `src/gfx/nvn/nvn_shaders.h` and `nvn_shaders.cpp` are adapted from SuperMarioWonderRecomp `runtime/src/nvn/nvn_shaders.{h,cpp}` (MIT, Copyright (c) 2026 BelmanteGu; MIT text as above), which in turn follows Ryujinx's `SupportBuffer.cs` (MIT, Copyright Ryujinx Team and Contributors). The translator patches in `tools/shaders` are Ryujinx source in context lines (MIT).

### Tools linked at build time

`nxrt_gfx` links `tools/textures` (astc2bc7, GPL-3.0-or-later; it bundles ARM astcenc 5.7.0, Apache-2.0, loaded as decoder DLLs next to the executable, and bc7e from bc7enc_rdo, Apache-2.0) and `tools/tiling` (GPL-3.0-or-later). Their notices are in those folders.
## libvpx 1.16.0 (BSD-3-Clause; x86inc assembly macros ISC)

Linked statically into Switch 2 builds for the host nn::codec VP9/VP8 decoders (src/media/video_codec.cpp, cmake/media_deps.cmake). The
Windows release runtime links a static x64 build of the pinned libvpx 1.16.0 source (clang-cl, static MSVC runtime); the same version is
available through vcpkg as port libvpx 1.16.0#3 (`vcpkg install libvpx:x64-windows-static`). Upstream: https://chromium.googlesource.com/webm/libvpx.
Licence text from the pinned 1.16.0 source (`LICENSE` and `third_party/x86inc/LICENSE`, the order and headings of the
vcpkg `share/libvpx/copyright` file), reproduced verbatim:

```text
The first LICENSE below is the libvpx license (BSD-3-Clause).
The second LICENSE below is the license of the bundled third_party/x86inc assembly macros (ISC), which are assembled into libvpx on x86 and x64 targets.


LICENSE:

Copyright (c) 2010, The WebM Project authors. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

  * Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.

  * Redistributions in binary form must reproduce the above copyright
    notice, this list of conditions and the following disclaimer in
    the documentation and/or other materials provided with the
    distribution.

  * Neither the name of Google, nor the WebM Project, nor the names
    of its contributors may be used to endorse or promote products
    derived from this software without specific prior written
    permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.



LICENSE:

Copyright (C) 2005-2012 x264 project

Authors: Loren Merritt <lorenm@u.washington.edu>
         Anton Mitrofanov <BugMaster@narod.ru>
         Jason Garrett-Glaser <darkshikari@gmail.com>
         Henrik Gramner <hengar-6@student.ltu.se>

Permission to use, copy, modify, and/or distribute this software for any
purpose with or without fee is hereby granted, provided that the above
copyright notice and this permission notice appear in all copies.

THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
```

## libogg 1.3.5 (BSD-3-Clause)

Built from the pinned 1.3.5 source with clang-cl and the static MSVC runtime, and placed on the Windows link line next
to libvorbis. The movie player frames its own Vorbis packets (`src/media/movie_adec.cpp`), so the decoder path calls
libvorbis only and no libogg object is pulled into the DLL; the library is listed because libvorbis is normally built
and shipped with it. Upstream: https://gitlab.xiph.org/xiph/ogg. Licence: `COPYING` of libogg 1.3.5, reproduced
verbatim:

```text
Copyright (c) 2002, Xiph.org Foundation

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.

- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

- Neither the name of the Xiph.org Foundation nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED.  IN NO EVENT SHALL THE FOUNDATION
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## libvorbis 1.3.7 (BSD-3-Clause)

Linked statically into the Windows runtime for the movie player's Vorbis audio (`src/media/movie_adec.cpp`). Built from the
pinned 1.3.7 source with clang-cl and the static MSVC runtime. Upstream: https://gitlab.xiph.org/xiph/vorbis. Licence:
`COPYING` of libvorbis 1.3.7, reproduced verbatim:

```text
Copyright (c) 2002-2020 Xiph.org Foundation

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.

- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

- Neither the name of the Xiph.org Foundation nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED.  IN NO EVENT SHALL THE FOUNDATION
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## opus 1.5.2 (BSD-3-Clause)

Linked statically into the Windows runtime for the hwopus service decoder (`src/services/misc.cpp`). Built from the pinned
1.5.2 source with clang-cl and the static MSVC runtime. Upstream: https://gitlab.xiph.org/xiph/opus. Licence: `COPYING` of
opus 1.5.2, reproduced verbatim, including the patent statement it carries:

```text
Copyright 2001-2023 Xiph.Org, Skype Limited, Octasic,
                    Jean-Marc Valin, Timothy B. Terriberry,
                    CSIRO, Gregory Maxwell, Mark Borgerding,
                    Erik de Castro Lopo, Mozilla, Amazon

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.

- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

- Neither the name of Internet Society, IETF or IETF Trust, nor the
names of specific contributors, may be used to endorse or promote
products derived from this software without specific prior written
permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

Opus is subject to the royalty-free patent licenses which are
specified at:

Xiph.Org Foundation:
https://datatracker.ietf.org/ipr/1524/

Microsoft Corporation:
https://datatracker.ietf.org/ipr/1914/

Broadcom Corporation:
https://datatracker.ietf.org/ipr/1526/
```

## Ryujinx and ryubing (MIT)

The service files below adapt code, tables or layouts from Ryujinx and its fork ryubing, both under the MIT licence (their headers name the source files): `src/services/acc.cpp`, `am.cpp`, `audio_out.cpp`, `hid.cpp`, `logfault.cpp`, `misc.cpp`, `network.cpp`, `pl.cpp`, `power.cpp`, `settings.cpp`, `time.cpp`, `timezone.cpp` and `vi_nv.cpp`. Licence text from the ryubing repository's `LICENSE.txt`:

```text
MIT License

Copyright (c) Ryujinx Team and Contributors

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

## yuzu and Eden (GPL-2.0-or-later)

`src/services/fs_romfs.cpp` adapts yuzu's `src/core/file_sys/fsmitm_romfsbuild.cpp`. `src/services/audio_out.cpp` and `src/services/vi_nv.cpp` take layouts from Eden and yuzu, which ScarletNX also ports (ScarletNX is covered above). `src/services/hid_shm.h` follows the Eden HID layout as cross-checked through ScarletNX; its offsets are Ryujinx's (see the Ryujinx section). The upstream licence is GPL-2.0-or-later; Eden's copies of the same files are marked GPL-3.0-or-later. nxrt is GPL-3.0-or-later, and GPL-2.0-or-later code may be used under GPL-3.0. The GPL-2.0 text, with a header naming these files, is `licenses/LICENSE.yuzu-Eden.GPL-2.0.txt` in the release (source: `tools/release/licenses/LICENSE.yuzu-Eden.GPL-2.0.txt`).

## DejaVu fonts (Bitstream Vera licence)

`src/services/pl.cpp` uses DejaVu Sans (`DejaVuSans.ttf`) as the fallback shared font, and
`src/gfx/overlay.cpp` merges it into the ImGui atlas for the HUD marks the CJK faces lack
(for example U+2715 MULTIPLICATION X in `A / ✕`). The file is bundled at
`assets/fonts/DejaVuSans.ttf`; its licence is `assets/fonts/LICENSE-DejaVu.txt`, the Bitstream Vera
licence as the DejaVu fonts name it. The file is the copy shipped by the upstream runtime
(`runtime/assets/fonts/DejaVuSans.ttf`).

## Source Han Sans SC (SIL Open Font License 1.1)

`src/gfx/overlay.cpp` uses Source Han Sans SC (`SourceHanSansSC-Regular.otf`) as the bundled
pan-CJK overlay face: Latin, kana, Hangul and the CJK ideographs, so a machine without a Chinese,
Japanese or Korean system font draws text instead of `?`. The file is bundled at
`assets/fonts/SourceHanSansSC-Regular.otf` (16.5 MB, the regular weight only). It is the copy
shipped by the upstream runtime (`runtime/assets/fonts/SourceHanSansSC-Regular.otf`), copyright
2014-2025 Adobe (http://www.adobe.com/), with Reserved Font Name 'Source'. Licensed under the SIL
Open Font License, Version 1.1; the full licence text, including the Adobe copyright notice, is
`assets/fonts/LICENSE-SourceHanSans.txt`. It is distributed unmodified.

## AMD FidelityFX SDK v1.1.4, FSR 1 shader headers (MIT)

Files: `third_party/ffx_fsr1/` (`fsr1/ffx_fsr1.h`, `ffx_core*.h`, `ffx_common_types.h` and the other headers listed in `third_party/ffx_fsr1/README.txt`). Copyright (C) 2024 Advanced Micro Devices, Inc. Licence text: `third_party/ffx_fsr1/LICENSE.txt`. Source: https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK, tag v1.1.4. Used by `src/gfx/extras/`: the EASU and RCAS compute shaders are generated from these headers by `scripts/gen_extras_shaders.py`, and the constant setup is a port in `src/gfx/extras/fsr1_consts.cpp`.

## NVIDIA Image Scaling SDK v1.0.3 (MIT)

Files: `third_party/nvidia_nis/` (`NIS_Scaler.h`, `NIS_Config.h`, unmodified). Copyright (c) 2022 NVIDIA CORPORATION & AFFILIATES. Licence text: `third_party/nvidia_nis/LICENSE.txt`. Source: https://github.com/NVIDIAGameWorks/NVIDIAImageScaling, tag v1.0.3. Used by `src/gfx/extras/nis_spatial.cpp` (the constant setup, `NVScalerUpdateConfig`) and by the compute shader in `src/gfx/extras/nis_shaders.inc`, generated from these headers by `scripts/gen_nis_shaders.py`.

## AMD FidelityFX SDK v2.4.0, FidelityFX API headers (MIT)

Files: `third_party/amd_ffx_api/` (`api/include/ffx_api.h`, `ffx_api_types.h`, `ffx_api_loader.h`, `vk/ffx_api_vk.h`, `upscalers/include/ffx_upscale.h`, unmodified). Copyright (c) Advanced Micro Devices, Inc. Licence text: `third_party/amd_ffx_api/LICENSE.txt`. Source: https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK, release v2.4.0. Used by `src/gfx/extras/temporal_ffx.cpp`.

## AMD FidelityFX SDK v1.1.4, frame-generation API headers (MIT)

Files: `third_party/amd_ffx_api_fg/` (`ffx_api.h`, `ffx_api_types.h`, `ffx_framegeneration.h`, `vk/ffx_api_vk.h`, unmodified). Copyright (C) Advanced Micro Devices, Inc. Licence text: `third_party/amd_ffx_api_fg/LICENSE.txt`. Source: https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK, tag v1.1.4. Used by `src/gfx/extras/framegen_ffx.cpp`. These headers stay separate from `amd_ffx_api`: the v2.4.0 frame-generation swapchain is DX12-only, while v1.1.4's `amd_fidelityfx_vk.dll` provides it for Vulkan.

## AMD FidelityFX FSR 3.1 / FSR 3 runtime (not bundled)

`amd_fidelityfx_loader_vk.dll` and `amd_fidelityfx_upscaler_vk.dll` (AMD-signed, from `Kits/FidelityFX/signedbin/` in FidelityFX SDK v2.4.0, https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/tree/v2.4.0) are governed by the AMD FidelityFX SDK binary licence (`Kits/FidelityFX/docs/license.md`, which prohibits reverse engineering/decompilation), and `amd_fidelityfx_vk.dll` (from `PrebuiltSignedDLL/` in FidelityFX SDK v1.1.4, https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/tree/v1.1.4) is under the MIT licence (`LICENSE.txt`). None of these prebuilt DLLs are contained in this repository or redistributed in release packages. The game loads them at run time only (`LoadLibrary`) if present in `upscalers/fsr3/`, beside the executable, or configured via `[upscale] fsr_dll`. The launcher optionally provides an explicit, user-confirmed direct download of those official GPUOpen files (with SHA-256 verification and the corresponding upstream licence texts saved beside them) directly onto the user's machine once the user accepts AMD's licence terms. Copyright (C) Advanced Micro Devices, Inc.

## ffnvcodec headers (MIT)

Files: `third_party/ffnvcodec/` (`nvEncodeAPI.h`, `dynlink_cuda.h`, `dynlink_cuviddec.h`, `dynlink_loader.h`, `dynlink_nvcuvid.h`, `dynlink_nvml.h`, unmodified). Copyright (c) 2010-2026 NVIDIA Corporation. Source: upstream `fefw-recomp` `runtime/third_party/ffnvcodec/` (v0.4.0, commit `1732b2b64b91`), originally https://github.com/FFmpeg/nv-codec-headers. Used by `src/media/video_nvdec.cpp` for the NVDEC (nvcuvid) decode path. The files are headers only and carry their own MIT licence text. Nothing from the NVIDIA driver is redistributed.

## NVIDIA Streamline SDK v2.14.16 headers (MIT)

Files: `third_party/nvidia_streamline/include/` (unmodified). Copyright (c) NVIDIA CORPORATION. Licence text: `third_party/nvidia_streamline/license.txt`. Source: https://github.com/NVIDIA-RTX/Streamline, release v2.14.16. Used by the Windows path of `src/gfx/extras/temporal_dlss.cpp`; nothing from Streamline is linked.

## NVIDIA NGX SDK headers and loader archive (NVIDIA RTX SDKs License, not bundled)

`third_party/ngx-sdk/` is not part of this repository. The launcher's "Install DLSS" action downloads the NGX Vulkan headers and `lib/Linux_x86_64/libnvsdk_ngx.a` from the NVIDIA/DLSS repository at commit `9981c6350dc58c0ce21f024fd65e31e851c31689` into the per-user managed SDK directory (`$XDG_CACHE_HOME/xenoblade-launcher/ngx-sdk`, `$HOME/.cache/xenoblade-launcher/ngx-sdk`, or `NXRT_NGX_SDK_DIR`) after the user accepts NVIDIA's licence. When that directory contains `include/nvsdk_ngx_vk.h` and `lib/libnvsdk_ngx.a`, a native Linux build defines `NXRT_HAVE_NGX_LINUX` and links the archive statically into the runtime executable (`cmake/gfx.cmake`). The NGX runtime library (`libnvidia-ngx-dlss.so*`) is downloaded separately and loaded at run time from `upscalers/ngx/`, the build-time runtime directory, or `[dlss] ngx_dir`. The SDK files and the runtime library are not contained in this repository or redistributed in release archives; the native executable is built on the player's machine from the player's installed SDK. Licence: NVIDIA RTX SDKs License (`LICENSE.txt` in the NVIDIA/DLSS repository). Copyright (c) NVIDIA CORPORATION & AFFILIATES.

## NVIDIA Streamline runtime DLLs (MIT, not bundled) and NVIDIA DLSS (`nvngx_dlss.dll`, not bundled)

`sl.interposer.dll`, `sl.common.dll` and `sl.dlss.dll` (NVIDIA-signed, from `bin/x64` of the Streamline SDK v2.14.16 release, https://github.com/NVIDIA-RTX/Streamline/releases/tag/v2.14.16; MIT) and `nvngx_dlss.dll` (NVIDIA DLSS Super Resolution, governed by the NVIDIA RTX SDKs LICENSE v. March 14, 2024; https://github.com/NVIDIA/DLSS/blob/main/LICENSE.txt) are not contained in this repository and are not redistributed in release archives. Because the NVIDIA RTX SDKs LICENSE restricts redistribution and conflicts with GPL-3.0-or-later (section 4e), `nvngx_dlss.dll` is never packaged with the project; the game loads the Streamline/DLSS DLLs at run time only if the user installs them into `upscalers/streamline/`, beside the executable, or points `[upscale] dlss_dll` to them. As an optional convenience, the launcher lets the user initiate a direct download of the official `streamline-sdk-v2.14.16.zip` release from NVIDIA's GitHub onto their own machine (with SHA-256 verification and upstream `license.txt` extracted beside the DLLs) only after explicitly confirming acceptance of NVIDIA's licence terms. `libxess.dll` (Intel XeSS) is never shipped either; `xess_dll` is read but not used (see `docs/INI_REFERENCE.md`). The Windows/Proton path does not use the NGX static library; the native Linux path uses the NGX SDK described above.

## dav1d 1.5.1 (BSD-2-Clause)

`third_party/dav1d`: the AV1 decoder of the Switch 2 movie player (`src/media/movie_vdec.cpp`), 8-bit, built from source. The C
sources come from nxnative-penis6's vendored copy (`dm/third_party/dav1d`, MIT repository, dav1d itself BSD-2-Clause) without its arm64
assembly; the x86-64 assembly (`src/x86`, `src/ext/x86`) is upstream 1.5.1's and is built when NASM is found (`src/ext/x86/x86inc.asm`
is under the ISC licence stated in its header); `config/config.h` is written for Windows x64 and `src/win32/thread.c` is upstream's. Upstream: https://code.videolan.org/videolan/dav1d.
Licence: `third_party/dav1d/COPYING` (Copyright © 2018-2019, VideoLAN and dav1d authors; BSD-2-Clause).

## nxnative-penis6 (MIT)

`src/media/movie_vdec.cpp` (the Switch 2 movie decoder front end) is ported from nxnative-penis6 `dm/host/hle_nx2_movie.c`, and the dav1d
copy in `third_party/dav1d` comes from its `dm/third_party/dav1d`. Several comments cite its commits for hardware facts (NVN2 sync scope,
display modes, shader forms); those facts are re-implemented here, not copied. Nothing is taken from its `nx2_lower` (GPL-3.0-or-later),
which would in any case be compatible with this project's GPL-3.0 licence. Source: https://git.eden-emu.dev/penis6/nxnative-penis6.

```
MIT License

Copyright (c) 2026 seedds

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
