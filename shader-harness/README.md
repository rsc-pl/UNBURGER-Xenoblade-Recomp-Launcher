# Shader harness

`spirv_harness` translates Maxwell and Ampere shader machine code to SPIR-V offline. The launcher
ships a self-contained build of it for the Setup pipeline and for diagnostics; the translator is
also exercised directly by the runtime regression tests.

This directory contains the maintained harness source, the pinned translator sources, the
effective translator patches, and the licence/provenance material needed to rebuild the production
binary. The generated binary is not source and is produced by `build.sh` or by the AppImage build.

## Production identity

The production build is **0.3.6-p18**:

| Component | Pin |
|---|---|
| Harness upstream | `weile10000/xc2-ns2-recomp` v0.3.6, commit `8f73e6044b2832d6418ec7a3a1552434c9d80c08` |
| Translator | Ryubing `a82350bb774f70fcbd41c9987bf67a3775409963` |
| .NET SDK | any 10.x SDK (10.0.1xx, 10.0.2xx or 10.0.3xx) |
| Runtime | Microsoft.NETCore.App 10 |
| Patches | the 17 translator patches applied by `harness/translator/Ryujinx.Graphics.Shader.csproj` |

No prebuilt harness archive is part of this tree. The AppImage build compiles the harness from this
source. Each publish writes `manifest.json` with a source digest, the producing SDK and a SHA-256
for every file. The launcher verifies that manifest before installing the bundle; a sibling
`.sha256` file, when present, is an additional transport check. An explicit manifest-less harness
in the exact version directory is the legacy fallback: it remains usable when no current bundle is
present and uses its executable bytes as the cache identity. The manifest, not a fixed archive
checksum, is the primary integrity and cache-compatibility contract.

The translator handles the instruction forms exercised by `--warp-tests` and refuses an
unsupported form with a diagnostic instead of translating it approximately. The Ampere decoder and
front end are described in `docs/AMPERE.md`.

## Layout

| Path | Contents |
|---|---|
| `harness/` | C# entry point (`Program.cs`, `--batch`, single-stage mode), GPU accessor, warp regression tests, and the translator project |
| `harness/translator/` | `Ryujinx.Graphics.Shader.csproj`, which applies the patch files to generated copies of the pinned sources |
| `ampere/` | Ampere SASS decoder and front end used by the translator |
| `third_party/ryubing/` | the minimal Ryubing source closure (`Ryujinx.Common`, `Ryujinx.Graphics.Shader`, `Spv.Generator`) |
| `licenses/` | licence texts for every borrowed component |
| `docs/` | Ampere decoder and warp-instruction notes |
| `scripts/apply_patch.py` | portable patch applier used by the Windows build |

## Build

```sh
./build.sh              # default: $XDG_CACHE_HOME/xenoblade-launcher/shader-harness/dist
./build.sh /path/to/output   # an explicit output directory
./build.sh --force      # rebuild even when the output is current
```

The script needs a .NET 10 SDK on `PATH` or at `DOTNET_ROOT`; it refuses any other major version.
Any 10.x feature band is accepted. The output is a self-contained Linux x64 directory
(`spirv_harness`, its runtime files and `manifest.json`) and does not need .NET on the target
machine. An existing output is reused when the source digest, the harness version and the SDK
match, so an incremental build is fast.

The first restore downloads the NuGet packages pinned by `third_party/ryubing/Directory.Packages.props`.
Set `NUGET_PACKAGES` to a shared package cache when one is available. All project outputs,
including the vendored Ryubing projects, are written under the managed cache beside the publish
(`$XDG_CACHE_HOME/xenoblade-launcher/shader-harness/artifacts`), not into this source tree.

## Use

Syntax (replace the bracketed arguments with paths or numbers):

```sh
spirv_harness <code.bin> <ctrl.bin> -o out.spv [--glsl]
spirv_harness --batch <extracted-dir> --out <dir> [--jobs N] [--limit N] [--no-val] [--no-retry]
spirv_harness --warp-tests <output-dir>
```

`--batch` reads `manifest.tsv` files produced by the container extractor. `--warp-tests` runs the
synthetic Ampere regression programs and writes one SPIR-V module per case; it needs no game data.
`spirv-val` is optional and is found through `VULKAN_SDK` or `PATH`.

## Tests

`--warp-tests` is the maintained translator regression suite. It covers subgroup shuffles/votes,
image atomics, compute-stage control flow, constant-buffer addressing, and fail-closed refusals.
An unsupported instruction form is refused with a diagnostic rather than translated approximately.

## Licences

The harness itself is MIT. Ryubing/Ryujinx components are MIT; the Ampere decoder derives from
Mesa NAK (MIT); SuperMarioWonderRecomp and smo-recomp findings are MIT/GPL-3.0 as recorded in
`licenses/`. The build also links the .NET runtime under the MIT licence. Exact copyright texts are
in `licenses/` and `third_party/ryubing/LICENSE.txt`.
