# Build and packaging

This document covers the Rust launcher, the native runtime, the shader harness and the AppImage.
Build directories can live outside the source tree.

## Toolchain

| Requirement | Used for |
|---|---|
| Linux x86_64 with X11 or Wayland | the supported platform |
| Rust stable, edition 2021 | launcher, built with `Cargo.lock` |
| C/C++ compiler and Ninja | native runtime |
| CMake 3.25 or newer | native runtime |
| Python 3 and Zig, both native Linux | native link at Setup time; not needed to build the launcher |
| .NET SDK 10 | rebuilding the shader harness; players receive a self-contained binary |
| Vulkan loader and drivers | runtime and graphics tests |
| Khronos validation layer | graphics tests |

The Rust workspace is `launcher/Cargo.toml` with the crates `launcher-core`, `launcher-unburger`
and `launcher-gui`.

## Launcher

The first build acquires the locked Cargo dependencies. On a machine that already has them, the
verification commands are:

```bash
cd launcher
cargo fmt --all -- --check
cargo check --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo test --workspace --offline
cargo build --release --locked
```

`--offline` is for repeat builds, not the first bootstrap. The release binary is
`launcher/target/release/xenoblade-launcher`; it depends on the system C library, the graphics
stack and the game data supplied by the user.

These commands produce a local build. `build-appimage.sh` is the release path: it exports
`RUSTFLAGS` with `--remap-path-prefix` for the Cargo home and the checkout, so panic locations and
debug metadata name `/cargo/registry/...` and `/build/xenoblade-launcher/...` instead of the build
machine's account and directory.

The launcher product version is `UPSTREAM_MAJOR.UPSTREAM_MINOR.UPSTREAM_PATCH.LAUNCHER_REVISION`,
defined once by `LAUNCHER_PRODUCT_VERSION` in `launcher/crates/launcher-core/src/version.rs`.
Increment the fourth component after a substantial change, fix or milestone, not for every edit;
reset it to `1` when the upstream pin moves. About, diagnostics, the self-update comparison, the
package manifest and the distribution filenames derive from that constant. Cargo package versions
remain independent SemVer, as do the upstream, game, UNBURGER, harness and dependency versions.

## Native runtime

The shared runtime is built with CMake. A plain build has no graphics shell and is sufficient for
the runtime tests. The examples use `TASK_ROOT` for a directory outside the source tree; create it
first:

```bash
export TASK_ROOT="${TASK_ROOT:-$HOME/xc2-builds}"
mkdir -p "$TASK_ROOT"
```

```bash
cmake -S runtime-native -B "$TASK_ROOT/xc2-native-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_TESTS=ON
cmake --build "$TASK_ROOT/xc2-native-build" --target nxrt_tests
ctest --test-dir "$TASK_ROOT/xc2-native-build" -j1
```

The graphics shell builds the NVN2/Vulkan front end and registers the graphics test groups. Build
both test executables so the unrestricted CTest run has every registered group:

```bash
cmake -S runtime-native -B "$TASK_ROOT/xc2-native-gfx-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_TESTS=ON -DNXRT_BUILD_GFX=ON
cmake --build "$TASK_ROOT/xc2-native-gfx-build" --target nxrt_tests nxrt_gfx_tests
ctest --test-dir "$TASK_ROOT/xc2-native-gfx-build" -j1
```

`runtime-native/cmake/gfx_deps.cmake` fetches the pinned SDL3, Vulkan-Headers, volk, VMA, ImGui and
zstd sources into `NXRT_DEPS_DIR`, each with an exact URL and SHA-256; the first graphics
configure needs network access unless that cache is already populated. The tiling, texture and
ASTC sources are vendored under `runtime-native/third_party/gfx-tools`, and `NXRT_TOOLS_DIR` points
at that tree by default. A graphics configure fails closed when a required dependency is missing;
it does not silently disable the renderer.

The graphics suite requires the Khronos validation layer and must run serially (`-j1`); without the
layer its groups fail explicitly. See [`TESTING.md`](TESTING.md).

Setup builds the same production runtime without a separate manual step. Every title build script
sources `runtime-native/targets/shared/prepare_runtime_build.sh`, which uses one managed build
directory: `NXRT_GFX_BUILD` when set, otherwise
`$XDG_CACHE_HOME/xenoblade-launcher/runtime-build` (or `$HOME/.cache/...`). When that directory is
absent or does not describe this CMake project, the script configures it with `NXRT_BUILD_GFX=ON`,
builds `nxrt_gfx` and `nxrt`, and verifies every header and archive the boot link consumes. A
prepared directory is reused, and Ninja rebuilds only what a source or dependency change made
stale. The launcher resolves the same directory, so a link identity always describes the archives
the executable contains. `runtime-native/tests/native_runtime_prepare.sh` runs that preparation
from an empty build directory and checks the closure; `scripts/run-acceptance.sh` includes it.

To include a title module in the native build:

```bash
cmake -S runtime-native -B "$TASK_ROOT/xc2-native-xb3-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_GAMES=ON -DNXRT_GAMES=xc3ns2 -DNXRT_TEST_GAME=xc3ns2

cmake -S runtime-native -B "$TASK_ROOT/xc2-native-xb1-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_GAMES=ON -DNXRT_GAMES=xc1de -DNXRT_TEST_GAME=xc1de

cmake -S runtime-native -B "$TASK_ROOT/xc2-native-xcx-build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DNXRT_BUILD_GAMES=ON -DNXRT_GAMES=xcxns2 -DNXRT_TEST_GAME=xcxns2
```

`xc1de` is the Xenoblade 1 Definitive Edition game boundary. It builds the data and core libraries
that `xc1_boot` compiles in; the boot body itself is
`runtime-native/targets/xc1de/native/xc1_boot.cpp`, and the native build script is
`runtime-native/targets/xc1de/native/build_native_boot.sh`.

`xcxns2` is the Xenoblade X Definitive Edition boundary. Its boot is built by
`runtime-native/targets/xcxns2/native/build_native_boot.sh`; the dump uses four ExeFS modules and
the `sts.ard` RomFS archive.

## Shader harness

The harness is a self-contained Linux x64 publish of the maintained Ryubing translator. Build it
from the public source with any .NET 10 SDK:

```bash
shader-harness/build.sh
```

The default output is `$XDG_CACHE_HOME/xenoblade-launcher/shader-harness/dist`, or the same path
under `$HOME/.cache`. Pass an explicit directory to place the publish elsewhere. A normal run
writes no generated file into the public source tree.

The script reads `DOTNET_ROOT` or finds `dotnet` on `PATH`, accepts any `10.*` SDK and fails with
an explicit message when none is installed. The SDK patch level is not part of the contract:
10.0.1xx, 10.0.2xx and 10.0.3xx build the same translator source. All C# build output, including
the vendored Ryubing projects, is written under the managed cache beside the publish.

The release publish is deterministic and embeds portable debug data in each assembly, so a stack
trace keeps a readable file and line while naming a neutral path. `PathMap` maps the source tree to
`/_/shader-harness` and the managed build root to `/_/harness-build`; no separate PDB file is
published. The manifest records a `build_profile`; a cached publish that lacks the current profile
is rebuilt instead of reused.

The publish directory contains `spirv_harness`, its .NET runtime files and a generated
`manifest.json`. The manifest records the translator version and contract, the source digest, the
SDK that produced the build and the SHA-256 of every file. The source digest covers the harness
entry point, the Ampere decoder and front end, the applied patches and the pinned Ryubing
revision. The digest covers source text only; build timestamps, debug output and archive
compression are not part of it.

Production identity is the semantic version `0.3.6-p18` plus that manifest. The release bundle is
`spirv-harness-linux-x64-0.3.6-p18.tar.xz`; its SHA-256 is computed after the bundle is written
and recorded in a sibling `.sha256` file and in the package manifest. The launcher verifies the
bundle's own `manifest.json` before extraction and verifies the installed files before use. No
historical archive hash is required, and a locally built bundle is not rejected for having a
different checksum.

`shader-harness/build.sh` is incremental: it reuses an existing output when the source digest,
the harness version, the producing SDK and every recorded file's size and SHA-256 still match,
and rebuilds when any of them changes. Pass `--force` to rebuild unconditionally.
`XC2_SHADER_HARNESS_ARTIFACT` accepts an existing bundle
instead of building one; the bundle must still pass the same manifest verification.

The translator identity used for the archive shader cache is the manifest's
`contract:source_digest`. A rebuild with another compatible SDK therefore reuses already
translated blocks, while a changed patch, dependency pin or contract invalidates them. A
manifest-less legacy harness keeps its conservative byte identity.

## AppImage

```bash
./build-appimage.sh --help
./build-appimage.sh              # GLIBC 2.39 (default release profile)
./build-appimage.sh --latest     # host toolchain, no GLIBC ceiling
./build-appimage.sh --glibc 2.39  # explicit ABI target and ceiling
```

The script builds the launcher in release mode, builds the shader harness from the current public
source, verifies the generated harness manifest, assembles the AppDir under `dist/AppDir` and
creates `dist/Xenoblade-Recomp-Launcher-<product-version>-x86_64.AppImage`, where
`<product-version>` is the value of `LAUNCHER_PRODUCT_VERSION`. It also writes the distribution
archive `dist/Xenoblade-Recomp-Launcher-<product-version>-x86_64.tar.zst` around that image. Both tar creation
sites use `--owner=0 --group=0 --numeric-owner`, and the script rejects a distribution member with
another owner. The harness archive SHA-256, the image SHA-256 and the distribution archive SHA-256
are written after packaging. None is compared with a historical value.

The default release profile targets GLIBC 2.39 using Zig's ABI stubs and rejects a launcher
that imports newer GLIBC symbols. `--glibc VERSION` selects a different target and ceiling.
`--latest` uses the host toolchain without a GLIBC ceiling; the actual requirement depends on
the symbols imported by the resulting binary. It does not download or update glibc.
The script reports the highest imported GLIBC version in every profile.

The legacy environment inputs `XC2_RELEASE_GLIBC` and `XC2_MAX_GLIBC` remain supported. The
first defaults to 2.39 and the second defaults to the selected link ABI. An explicitly empty
value disables the corresponding setting. Explicit GLIBC profile flags override both inputs.

The AppDir carries the launcher, its desktop entry, the icon, the harness archive with its
manifest, the licence notices (root `LICENSE`, `THIRD_PARTY_NOTICES.md`, the shader-harness licence
texts and the `runtime-native` notices) and the `runtime-native` source closure (sources, headers,
CMake files, vendored dependencies and title build scripts). Bytecode, object files, compiled
archives and test trees are excluded. Setup reads that read-only closure and writes its build tree,
caches and game install to managed writable locations under `$XDG_CACHE_HOME`, `$XDG_DATA_HOME` or
the player's chosen install root, so a mounted image and an extracted image behave the same way.

`appimagetool` is taken from `PATH` when installed; otherwise it is downloaded from its pinned
release URL into the managed tool cache and its SHA-256 is verified. The script extracts the
finished image and checks the launcher, the four title build scripts, the harness archive and its
manifest, the licence and notice files, and that no private root entry is bundled.

Build prerequisites are a Rust toolchain, `cargo`, `tar`, `xz`, `zstd`, `sha256sum`, `install`,
`find`, `python3`, `curl`, binutils for `strings` and `readelf`, and any .NET 10 SDK for the source
harness build. The default release profile and `--glibc VERSION` also need Zig. Running the image needs FUSE;
`--appimage-extract-and-run` works when FUSE is unavailable.

The AppDir does not contain Proton, game data, saves, the private workspace or a previous package
bundle. A source build reads only public inputs and declared public downloads.

## Portability and reproducibility

- All dependency downloads are pinned by URL and SHA-256 in `gfx_deps.cmake`. The harness, the
  launcher payload and the downloaded `appimagetool` are verified against manifests or checksums
  generated during the build; no historical artifact hash is required.
- The image contains no compiled title binaries. A distributed AppImage is built against the
  selected GLIBC ABI (2.39 by default). With `--latest`, the host toolchain decides the floor;
  otherwise Zig's ABI stubs keep the launcher runnable on a newer host while importing the older
  symbol versions. The selected ceiling turns a newer requirement into a build failure, and
  `readelf --version-info` reports what the binary actually imports. The ceiling is a build target, not a portability claim: run the image on the oldest
  supported distribution before claiming that floor.
- Setup builds the title executables on the player's host from the shipped source closure. Their
  GLIBC, C++ runtime and media-library requirements follow that host toolchain and its libraries,
  so they are not part of the image's floor. The host assumptions are recorded in
  [`PORTABILITY.md`](PORTABILITY.md).
- A public build never reads a private workspace or a previous package bundle. A missing required
  input fails the build with a message naming the expected path or hash.

## Isolated test execution

Tests and benchmark runs must use explicit build and install directories outside the source tree. A
command that can leave a child behind must be bounded, and the child must be owned by a drop guard
or teardown, signalled by its exact process id or process group and reaped. Shared release builds
are serialised by the operator; the build scripts do not take a lock. A test must not connect to the
desktop session bus, restart or capture the desktop or compositor. When a nested compositor is
required, it must use an isolated session bus, runtime directory, configuration root and state
root, and be stopped by exact process id on success and failure. A test that needs pixels renders
offscreen.

## Release privacy verification

A distributed artifact is checked as a package. The check runs against both the AppImage and the
`tar.zst` distribution archive and reads the packaged filesystem, the compiled binaries and their
debug metadata (including any PDB), the nested archives and the archive metadata. It searches text
and binary strings in ASCII and UTF-16, so a path that appears only in a debug section or a nested
archive is still found.

The check fails the release on a personal home or build-account path, a cargo registry path under
the build account, a non-neutral tar owner or group, or a GLIBC requirement above the declared
ceiling.
It reports C++ runtime symbols and `libstdc++` dependencies for review; each open finding needs a
recorded reviewer confirmation tied to the artifact identity before release. A finding is fixed at
its cause. An allowlist, a rule suppression, a binary patch or a narrower scan is not an accepted
fix. The GLIBC ceiling and how to lower it are described above.
