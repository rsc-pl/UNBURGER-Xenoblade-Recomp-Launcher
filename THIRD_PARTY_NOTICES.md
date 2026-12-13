# Third-party notices

The launcher and the native runtime are distributed under GPL-3.0-or-later. The full license text
is in `LICENSE` at the repository root. This file lists the third-party components that are built
or shipped and where their license texts and provenance records live.

## Native runtime

`runtime-native/THIRD_PARTY_NOTICES.md` is the authoritative notice set for the native runtime. It
covers the NXRT sources derived from SuperMarioWonderRecomp, smo-recomp, ScarletNX and
ssbu-recomp, the LLVM libc++abi pieces, SDL3, Vulkan-Headers, volk, VMA, Dear ImGui, zstd, dav1d,
the ASTC encoder, bc7enc_rdo, tegra tiling code and the remaining vendored libraries. The
corresponding license texts are stored next to the sources under
`runtime-native/third_party/gfx-tools/*/licenses/` and `runtime-native/vendor/*/LICENSE*`.

## Shader harness

`shader-harness/licenses/` contains the license texts for the harness components: Mesa NAK,
Ryubing (Ryujinx), Sascha Willems' Vulkan samples, Smo-recomp, SuperMarioWonderRecomp and the .NET
runtime (`Microsoft.NETCore.App`, MIT). The
harness uses the Ryubing shader compiler and SPIR-V generator sources pinned in
`shader-harness/third_party/ryubing/`; their license files are kept with that source tree.

## Launcher

The Rust workspace uses crates listed in `launcher/Cargo.lock` under their own licenses. Their
license metadata is available from the crate packages used to build the workspace. The launcher
code itself is GPL-3.0-or-later.

## Assets

Fonts and images that are shipped with the runtime are recorded with their source and license in
`runtime-native/THIRD_PARTY_NOTICES.md` and in the asset directories. No game data, retail
executables, encryption keys or copyrighted game assets are included in this repository.
