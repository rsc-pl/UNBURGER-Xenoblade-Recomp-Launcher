# Build and packaging

This document covers the Rust launcher, the native runtime, the shader harness, the Linux AppImage
and the portable Windows x64 package. Build directories can live outside the source tree.

## Release build

From a Linux x86_64 host, `./scripts/build-release.sh` builds and verifies the complete release
for both platforms. It writes the final artifacts into `dist/`: the Linux AppImage and its
`.tar.zst` distribution archive with their `.sha256` sidecars, the Windows x64 ZIP package,
`SHA256SUMS` and `BUILD-INFO.txt`. The product version comes from `LAUNCHER_PRODUCT_VERSION`; a
`VERSION` setting that disagrees with it is rejected. `DIST` selects another output directory.
`--linux-only` or `--windows-only` builds one platform. `--latest` and `--glibc VERSION` select
the Linux AppImage profile and pass through to `build-appimage.sh`. `--jobs N` sets the Cargo and
CMake/Ninja job count, with `CARGO_BUILD_JOBS`, then `CMAKE_BUILD_PARALLEL_LEVEL`, then the online
CPU count capped at 8 as the fallback. The staging directory is removed after a successful build;
`--keep-work` keeps `$DIST/.work`, and it is also left in place on failure. `--help` lists the
options and environment inputs.

The Linux build runs `build-appimage.sh` in `$DIST/.work/linux` and needs the prerequisites listed
under [AppImage](#appimage). The Windows package is a cross build from Linux x86_64. Before
starting a Windows build, the script checks `cargo`, the `cargo xwin` subcommand, `clang-cl`,
`lld-link`, `llvm-lib`, `llvm-rc`, CMake 3.25 or newer, Ninja, Python 3, curl, tar, sha256sum,
find, install, binutils (`strings` and `readelf`), zstd and `readlink`, and requires
`XWIN_CACHE_DIR` (default `$XDG_CACHE_HOME/cargo-xwin`, or `$HOME/.cache/cargo-xwin`) to contain
`xwin/crt` and `xwin/sdk`. It builds the Windows launcher, the four runtime DLL, import-library and
map sets, the win-x64 shader harness and the managed Python payload, repacks the pinned Zig
toolchain, and assembles and verifies the ZIP.

The Windows build reads these additional cache and input settings:

- `XC2_PYTHON_PAYLOAD_CACHE_WINDOWS` selects the pinned Python payload input cache. The default is
  `$XDG_CACHE_HOME/xenoblade-launcher/windows-python-payload-inputs`, or the same path under
  `$HOME/.cache`.
- `NXRT_DEPS_DIR` holds the pinned runtime graphics dependency archives and defaults to a directory
  under the staging work area. `NXRT_LIBVPX_ROOT`, `NXRT_VORBIS_ROOT` and `NXRT_OPUS_ROOT` enable
  the optional static x64 media codecs when set.
- `XC2_ZIG_ARCHIVE` supplies a pre-repacked Zig archive; its pinned size and SHA-256 are checked
  and it is used directly. `XC2_ZIG_SOURCE_ARCHIVE` supplies the official Zig Windows source
  archive to repack. Without either setting, the script uses or downloads the pinned official
  archive in `$XDG_CACHE_HOME/xenoblade-launcher/zig-windows-0.17.0/`, or the same path under
  `$HOME/.cache`, and runs `packaging/repack_zig_windows.py`. The repack is described under
  **Zig toolchain** below.

`SHA256SUMS` covers the main artifacts produced by the selected build and passes `sha256sum -c`;
`BUILD-INFO.txt` records the product version, build date and time in UTC, artifact sizes and
SHA-256 values, and the package manifest, launcher, runtime closure, Python payload, shader
harness and Zig toolchain identities derived from the package manifests. When only one platform
is selected, files from the other platform already in `DIST` are left untouched. The final release
privacy check described under [Release privacy verification](#release-privacy-verification)
remains a separate step.

## Toolchain

### Linux targets

| Requirement | Used for |
|---|---|
| Linux x86_64 with X11 or Wayland | the supported Linux platform |
| Rust stable, edition 2021 | launcher, built with `Cargo.lock` |
| C/C++ compiler and Ninja | native runtime; `clang++` is the default unless `CXX` is set |
| CMake 3.25 or newer | native runtime |
| pkg-config with opus, vpx, vorbis, ogg and dav1d development packages | native runtime link at Setup time; for example `libopus-dev`, `libvpx-dev`, `libvorbis-dev`, `libogg-dev` and `libdav1d-dev` |
| Python 3, binutils (`ar`, `readelf`, `strings`), `flock` and findutils | native runtime build steps and release packaging |
| Native Linux Zig | Proton (Windows-target) link at Setup time; also the default launcher GLIBC profile |
| .NET SDK 10 | rebuilding the shader harness; players receive a self-contained binary |
| Vulkan loader and drivers | runtime and graphics tests |
| Khronos validation layer | graphics tests |

### Windows package

| Requirement | Used for |
|---|---|
| Windows x64, or a Linux host with an MSVC-compatible cross toolchain | building the launcher and runtime DLLs; Windows package builds do not need Linux GCC, pkg-config, XDG or GLIBC setup |
| Rust stable with the `x86_64-pc-windows-msvc` target or an equivalent Windows SDK/MSVC toolchain | the launcher PE32+ build; cross-builds need Windows SDK headers and libraries, for example a `cargo-xwin` cache |
| CMake 3.25 or newer, Ninja and an MSVC-compatible compiler and linker | Windows runtime DLLs; the verified route uses `clang-cl` with `lld-link`, `llvm-lib` and `llvm-rc` |
| Python 3 | package builders and verifiers, and the maintained XC2/XC3 boot patch scripts at CMake configure and build time |
| .NET SDK 10 | `shader-harness/build-win.sh`; cross-publishing from Linux also needs the `Microsoft.NETCore.App.Runtime.win-x64` pack |
| Optional static x64 `libvpx`, `libvorbis` and `libopus` | media decoders in the Windows runtime; pass `NXRT_LIBVPX_ROOT`, `NXRT_VORBIS_ROOT` and `NXRT_OPUS_ROOT`, or use a vcpkg x64-windows-static tree |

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

Native Windows builds use the `x86_64-pc-windows-msvc` release target and the packaging steps in
[Windows package](#windows-package).

## Native runtime

The build below produces the native Linux runtime. The Windows runtime DLLs are built with the
`WIN32` CMake configuration in [Windows package](#windows-package).

### Build parallelism

The native runtime and title boot builds use bounded worker pools instead of one compile process:

- **Where the count comes from.** Setup computes the job count (effective logical CPUs minus one,
  capped by a 24 GiB default memory budget at 2 GiB per job and by at most 32 jobs) and writes it
  as `NXRT_BUILD_JOBS` for CMake/Ninja and `NXRT_LIFT_JOBS` for the title builder. The doctor
  reports the selected count and reason. The launcher does not read an automation environment's
  `XC2_AGENT_JOBS`; that variable remains a separate explicit override for automated runs.
- **Override precedence.** Lift, lifter and boot compilation honour `LIFT_JOBS`, then
  `XC2_AGENT_JOBS`, then `NXRT_LIFT_JOBS`, then an automatic count from effective CPU affinity
  (including a cgroup CPU quota) and the memory budget. Runtime CMake builds honour
  `CMAKE_BUILD_PARALLEL_LEVEL`, then `NXRT_BUILD_JOBS`, then `XC2_AGENT_JOBS`, then the same
  automatic count. Invalid or non-positive values are ignored with a notice.
- **Pools.** The lift driver receives the selected count, lifted C++ translation units compile
  through a bounded pool, boot objects compile through the same pool with their per-object
  `-MMD` dependency files and markers, and CMake/Ninja `-- -j N` uses the runtime count. No title
  build runs one compiler process at a time on a multi-core host unless the selected count or an
  explicit override is 1.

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

Setup checks its host tools before it configures the runtime: CMake, Ninja, a C/C++ compiler,
`pkg-config` with the opus, vpx, vorbis, ogg and dav1d modules, Python 3, `ar`, `flock`, `find`
and `xargs`. A missing tool or development package fails with the missing item named, the effective
`pkg-config` executable and the search paths.

Discovery starts from the inherited environment and keeps explicit `PKG_CONFIG`, `PKG_CONFIG_PATH`,
`HOMEBREW_PREFIX`, `CC` and `CXX` overrides in front. A working system installation is preserved;
when the media modules are missing it validates and uses a supported x86_64 Homebrew prefix,
appending its `bin` directory and `pkg-config` directories. Repeated or empty `PKG_CONFIG_PATH`
entries are normalized without reordering the explicit entries. The doctor and the native build
scripts apply the same rules. The boot link adds the Homebrew library directory and an rpath only
when its packages were used, and the matching runtime launch keeps that directory in
`LD_LIBRARY_PATH` without replacing inherited entries.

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

The runtime archives are rebuilt through the same managed CMake tree the title build script
prepares. Changes to runtime C++ implementation files rebuild only the affected runtime objects and
archives; a runtime header rebuilds the objects whose compiler depfiles include it. The title
script packages the updated archives and relinks the executable without recompiling generated
game objects, and all four title scripts perform the same post-build freshness check and input-set
fingerprint.

Title builds track each lifted C++ object separately with a compiler depfile and object marker, so
a changed generated source recompiles only its object and archive before the relink. Boot objects
are tracked by content identities and their own depfiles; editing a build script comment does not
invalidate them, while a changed flag, define, include or compiler identity does. A generation
pointer lost from `work/native/obj/state.json` is bootstrapped from the validated
`build-identity.json` state rather than forcing a full rebuild.

The native install manifest (`<install>/build/native/install-manifest.json`) is produced by one
canonical writer shared by all four title scripts and the launcher, with byte-identical output.
It records the lift, ABI, stub, runtime closure, compiler identity, artifact identity and link
hash. A compiler or runtime closure change invalidates link reuse. Generated sources are
authenticated by `work/native/logs/lift-provenance.json`; fresh or changed generated output is
recorded with its lifter proof, per-module records let one changed module publish without
relifting every module, and unverified legacy output is re-derived by a tracked lift while the
previous bytes are preserved under `work/native/recovery/lift-before-provenance-recovery`.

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

Production identity is the semantic version `0.3.6-p18` plus that manifest. `build-appimage.sh`
packages the publish output into `spirv-harness-linux-x64-0.3.6-p18.tar.xz` under its output
directory and writes a sibling `.sha256` file; the package manifest records the archive and
manifest hashes. The launcher verifies the bundle's own `manifest.json` before extraction and
verifies the installed files before use. An installed bundle is selected by that verified
manifest identity, not by its directory name alone: an install with the same source identity is
reused, and a different identity is installed beside an older same-version directory. No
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
./build-appimage.sh              # GLIBC 2.35 (default release profile)
./build-appimage.sh --latest     # host toolchain, no GLIBC ceiling
./build-appimage.sh --glibc 2.39  # explicit ABI target and ceiling
```

The script builds the launcher in release mode, builds the shader harness from the current public
source, verifies the generated harness manifest, assembles the AppDir under `dist/AppDir` and
creates `dist/Xenoblade-Recomp-Launcher-<product-version>-x86_64.AppImage`, where
`<product-version>` is the value of `LAUNCHER_PRODUCT_VERSION`. It also writes the distribution
archive `dist/Xenoblade-Recomp-Launcher-<product-version>-x86_64.tar.zst` around that image. Both tar creation
sites use `--owner=0 --group=0 --numeric-owner`, and the script rejects a distribution member with
another owner. The script writes the harness archive, image and distribution archive SHA-256 values
into sibling `.sha256` files; none is compared with a historical value.

The default release profile targets GLIBC 2.35, the baseline of Ubuntu 22.04, using Zig's ABI
stubs and rejects a payload that imports newer GLIBC symbols. The same Zig target wrappers
compile the C dependencies, so a newer host C library cannot add symbols such as `__isoc23_*`
to the binary. `--glibc VERSION` selects a different target and ceiling; `--glibc 2.39` targets
Ubuntu 24.04. `--latest` uses the host toolchain without a GLIBC ceiling; the actual requirement
depends on the symbols imported by the resulting binary. It does not download or update glibc.
The script reports the highest imported GLIBC version in every profile.

Before `appimagetool` runs, `packaging/verify_payload.py` checks the launcher, every ELF file
in the AppDir, including the managed Python payload interpreter and extensions and the files inside
the shader-harness archive. It enforces the selected GLIBC ceiling and the matching GLIBCXX and
CXXABI ceilings, walks every bundled dependency graph, rejects system libraries outside the
baseline, duplicate bundled SONAMEs, bundled host or graphics driver libraries and absolute or
escaping RPATH/RUNPATH entries, verifies the package manifest, the managed Python payload manifest
and every listed file, the required runtime source files and the licence notices, and checks that
AppRun resolves to an executable launcher whose startup dependencies are all in the baseline. The
same check runs against the extracted AppImage, and the outer AppImage runtime ELF is checked
separately. Run it directly with `python3 packaging/verify_payload.py --appdir dist/AppDir
--max-glibc 2.35` or `python3 packaging/verify_payload.py --appimage <image> --max-glibc 2.35`;
its disposable self-test is `python3 packaging/verify_payload.py --self-test`.

The bundled .NET harness imports up to GLIBC 2.27 and libstdc++ symbols up to GLIBCXX 3.4.22 and
CXXABI 1.3.7, inside the default baseline. Its event tracing provider links `liblttng-ust.so.0`,
but normal harness startup does not load that provider, so the library is optional in practice;
the compatibility checker reports the dependency as a notice.

The legacy environment inputs `XC2_RELEASE_GLIBC` and `XC2_MAX_GLIBC` remain supported. The
first defaults to 2.35 and the second defaults to the selected link ABI. An explicitly empty
value disables the corresponding setting. Explicit GLIBC profile flags override both inputs.

The AppDir carries the launcher, its desktop entry, the icon, the harness archive with its
manifest, the managed Python payload from `packaging/build_python_payload.py` and its pinned inputs
in `packaging/python-payload-pins.json`, the licence notices (root `LICENSE`,
`THIRD_PARTY_NOTICES.md`, the shader-harness licence texts, the managed Python payload licence
directory and the `runtime-native` notices) and the `runtime-native` source closure (sources,
headers, CMake files, vendored dependencies and title build scripts). The build compares that
copied closure with the public source tree under the same exclusion rules and records the runtime
notice hashes, the managed Python payload manifest SHA-256 and the payload tree and licence digests
in the package manifest. Bytecode, object files, compiled archives, test trees and the runtime font
assets are excluded. Setup reads that read-only closure and writes its build tree,
caches and game install to managed writable locations under `$XDG_CACHE_HOME`, `$XDG_DATA_HOME` or
the player's chosen install root, so a mounted image and an extracted image behave the same way.

The managed Python payload inputs are cached under
`$XDG_CACHE_HOME/xenoblade-launcher/python-payload-inputs` unless `XC2_PYTHON_PAYLOAD_CACHE` selects
another directory. The builder verifies every pinned input by SHA-256, applies the maintained XB3
lifter corrections and game config from `runtime-native/targets/xc3ns2/native`, and refuses a
changed archive, wheel, source tree or payload identity. It places the payload at
`usr/share/xenoblade-launcher/python-payload/` in the AppDir, where the launcher reads it in place
without copying it into a tool cache.

`appimagetool` is taken from `PATH` when installed; otherwise it is downloaded from its pinned
release URL into the managed tool cache and its SHA-256 is verified. The script verifies the outer
AppImage runtime, extracts the finished image and checks the launcher, the four title build
scripts, the runtime source closure, the harness archive and its manifest, the managed Python
payload manifest and licences, the licence and notice files, and that no private root entry is
bundled.

Build prerequisites are a Rust toolchain, `cargo`, `tar`, `xz`, `zstd`, `sha256sum`, `install`,
`find`, `python3`, `curl`, binutils for `strings` and `readelf`, and any .NET 10 SDK for the source
harness build. The default release profile and `--glibc VERSION` also need Zig. Running the image needs FUSE;
`--appimage-extract-and-run` works when FUSE is unavailable.

The AppDir does not contain Proton, game data, saves, the private workspace or a previous package
bundle. A source build reads only public inputs and declared public downloads.

## Windows package

The portable Windows x64 package is assembled by `packaging/build_windows_package.py` from verified
inputs. It is one top folder named `Xenoblade-Recomp-Launcher-<product-version>-windows-x64` inside
a ZIP archive; the folder contains `xenoblade-launcher.exe`, `manifest.json`, `README.txt`,
`share/runtime-native`, the four `share/windows-runtime/<title>_rt.{dll,lib,map}` sets,
`share/shader-harness`, `share/python-payload`, the optional `share/toolchain` Zig archive and
`licenses/`. The manifest records the file identities and the Windows runtime ABI version 3. The
packager and verifier never execute a Windows binary. Native Windows Setup and gameplay validation
are separate from host-side packaging; current support status is in
[`KNOWN_LIMITATIONS.md`](KNOWN_LIMITATIONS.md).

### Inputs

Inputs are built locally from the public source or prepared from pinned release inputs:

- The launcher, four runtime DLL/lib/map sets, shader-harness publish directory and Python payload
  archive are built or assembled from the checkout and pinned downloads as described below. The
  packager does not compile or publish them itself.
- The Zig archive is the deterministic privacy-repacked `zig-x86_64-windows-0.17.0.zip`
  derived from the pinned official archive, described under **Zig toolchain** below.
- The runtime source closure and licence notices are copied from the checkout.

- **Launcher.** Build `xenoblade-launcher.exe` for `x86_64-pc-windows-msvc` from `launcher/`. The
  package requires a PE32+ x86-64 executable with the static MSVC CRT, no dynamic CRT import and
  no embedded PDB reference. A release build disables debug information, strips symbols, passes
  `/DEBUG:NONE` and remaps the checkout and Cargo home to neutral prefixes; the C flags for
  `aws-lc-sys` carry the same macro maps:

  ```bash
  cd launcher
  REPO_ROOT="$(cd .. && pwd -P)"
  CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
  RUSTFLAGS="-C target-feature=+crt-static -C debuginfo=0 -C strip=symbols \
    -C link-arg=/DEBUG:NONE \
    --remap-path-prefix=$REPO_ROOT=/build/xc2 \
    --remap-path-prefix=$CARGO_HOME_DIR=/build/cargo" \
  CFLAGS="-fmacro-prefix-map=$REPO_ROOT=/build/xc2 -fmacro-prefix-map=$CARGO_HOME_DIR=/build/cargo" \
  CXXFLAGS="$CFLAGS" \
  CFLAGS_x86_64_pc_windows_msvc="$CFLAGS" \
  CXXFLAGS_x86_64_pc_windows_msvc="$CXXFLAGS" \
  cargo build --release --locked -p xenoblade-launcher --target x86_64-pc-windows-msvc
  ```

  On a Linux cross-build, use an MSVC-compatible toolchain and Windows SDK headers and libraries,
  for example `cargo xwin build` with `XWIN_CACHE_DIR` pointing at a prepared SDK cache.
  `packaging/build_windows_package.py --dry-run` accepts a development launcher with an embedded
  PDB reference for a layout check; a release package does not.
- **Runtime DLLs.** Build the four title DLLs, import libraries and sanitized linker maps from
  `runtime-native` with a `WIN32` CMake configuration, graphics shell and all four game modules:

  ```bash
  cmake -S runtime-native -B "$TASK_ROOT/xc2-win-native-build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release \
    -DNXRT_BUILD_TESTS=OFF -DNXRT_BUILD_GFX=ON -DNXRT_BUILD_GAMES=ON \
    -DNXRT_GAMES="xc2ns2;xc3ns2;xc1de;xcxns2" \
    -DNXRT_DEPS_DIR="$TASK_ROOT/xc2-deps" \
    -DNXRT_RUNTIME_BUILD_STAMP="<build-stamp>"
  cmake --build "$TASK_ROOT/xc2-win-native-build" --target xc2_rt xc3_rt xc1_rt xcx_rt
  ```

  On a Windows host, use an x64 Visual Studio developer environment or the equivalent MSVC
  toolchain and Windows SDK. On a Linux cross-build, also pass `-DCMAKE_SYSTEM_NAME=Windows`,
  `-DCMAKE_C_COMPILER=clang-cl`, `-DCMAKE_CXX_COMPILER=clang-cl`, `-DCMAKE_LINKER=lld-link`,
  `-DCMAKE_AR=llvm-lib` and `-DCMAKE_RC_COMPILER=llvm-rc`, and make the Windows SDK include and
  library directories available. CMake requires Python 3 to apply the maintained XC2 navigation
  and XC3 boot patches to build-tree copies; a missing source, patch, applier or interpreter fails
  configuration or the build. The first graphics configure downloads the pinned SDL3,
  Vulkan-Headers, volk, VMA, ImGui and zstd sources into `NXRT_DEPS_DIR` unless that cache is
  populated. The targets produce `xc2_rt.dll`, `xc3_rt.dll`, `xc1_rt.dll`, `xcx_rt.dll` and their
  `.lib` and `.map` files in the build directory; each DLL uses the static CRT, exports the
  per-title control functions and the shared runtime ABI, and links only Windows system libraries.
  Media decoders are optional and are enabled when the static libvpx, libvorbis and libopus roots
  are found through `NXRT_LIBVPX_ROOT`, `NXRT_VORBIS_ROOT` and `NXRT_OPUS_ROOT` or a vcpkg
  x64-windows-static tree.
- **Shader harness.** Run `shader-harness/build-win.sh [output-dir] [--force]` with any .NET 10
  SDK:

  ```bash
  shader-harness/build-win.sh
  ```

  The default output is
  `$XDG_CACHE_HOME/xenoblade-launcher/shader-harness/dist-win-x64`, or the same path under
  `$HOME/.cache`. The publish contains `spirv_harness.exe`, its runtime files and a generated
  `manifest.json` recording `runtime_identifier: win-x64`, the source digest, the producing SDK,
  the build profile and the SHA-256 of every file. The packager expects harness version
  `0.3.6-p18` and the accepted source digest. `--force` rebuilds unconditionally. Cross-publishing
  from Linux needs the `Microsoft.NETCore.App.Runtime.win-x64` pack restored from the configured
  package sources. Pass the publish directory to the packager with `--harness-dir`, or supply an
  existing archive with `--harness-archive` and its manifest with `--harness-manifest`.
- **Python payload.** Assemble the managed win-x64 CPython payload from the pins in
  `packaging/python-payload-pins-windows.json`:

  ```bash
  python3 packaging/build_python_payload_windows.py \
    --downloads-cache "$TASK_ROOT/windows-payload-inputs" \
    --output "$TASK_ROOT/python-payload-win-x64-3.13.18" \
    --archive "$TASK_ROOT/python-payload-win-x64-3.13.18.zip" [--download]
  ```

  Add `--download` to fetch missing pinned inputs into the cache; without it every input must be
  present and is verified by size and SHA-256. `--upstream-package` supplies the pinned
  `XC2-package-dist-0.4.0.zip` carrying `nxrecomp` instead of downloading it. The builder excludes
  unused wheel tests, repair metadata and static link archives, applies the maintained XB3 lifter
  corrections and pinned byte-exact source normalizations, and writes `manifest.json`, the licence
  notices and the deterministic archive. Verify the payload without execution:

  ```bash
  python3 packaging/verify_python_payload_windows.py \
    --payload "$TASK_ROOT/python-payload-win-x64-3.13.18.zip"
  ```

- **Zig toolchain.** Supply the deterministic privacy-repacked `zig-x86_64-windows-0.17.0.zip`
  with `--zig`. It is produced from the pinned official `zig-x86_64-windows-0.17.0.zip` archive
  by `packaging/repack_zig_windows.py --source <official-zip> --output <cleaned-zip>`; the tool
  also accepts `--cache-dir <dir>` to use or download the pinned official archive in that
  directory. Repacking removes documentation files, applies the privacy normalizations to
  retained source files, and leaves `zig.exe` and `LICENSE` unchanged. `scripts/build-release.sh`
  runs this repack automatically from `XC2_ZIG_SOURCE_ARCHIVE` or its managed cache, or accepts a
  pre-repacked archive through `XC2_ZIG_ARCHIVE`. The packager verifies the archive size
  (`105134692`), its SHA-256 (`a6c476d36fc478e7ff81ef8f100c0b1135731f32a091b58aee9e7e8df42ad334`),
  its single top folder, the `zig.exe` identity and the absence of PDB members. Native Windows
  Setup requires the `toolchain.zig` block in the package manifest, so include `--zig` in a
  Setup-capable package.
- **Runtime sources and notices.** By default the packager copies `runtime-native` as the source
  closure, excluding top-level `build/`, `tests/` and `assets/`, any `tests/`, `.git/` or
  `__pycache__/` directory, and generated bytecode, object, archive and patch-residue suffixes; it
  fails if the closure contains a symlink. It copies
  `LICENSE`, `THIRD_PARTY_NOTICES.md`, the runtime notices,
  `packaging/runtime-native-codecs-note.md` and `shader-harness/licenses`. `--runtime-sources`,
  `--licenses-source` and `--harness-licenses` select different source trees.

### Assemble and verify

Use a dedicated output directory outside the source tree. The assemble and verify commands below
use the default `build-win.sh` output directory:

```bash
SHADER_HARNESS_WIN_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/xenoblade-launcher/shader-harness/dist-win-x64"
PRODUCT_VERSION="$(sed -n 's/^pub const LAUNCHER_PRODUCT_VERSION: &str = "\([0-9][0-9.]*\)";$/\1/p' \
  launcher/crates/launcher-core/src/version.rs)"
python3 packaging/build_windows_package.py --mode assemble \
  --launcher launcher/target/x86_64-pc-windows-msvc/release/xenoblade-launcher.exe \
  --windows-runtime "$TASK_ROOT/xc2-win-native-build" \
  --harness-dir "$SHADER_HARNESS_WIN_DIR" \
  --python-payload "$TASK_ROOT/python-payload-win-x64-3.13.18.zip" \
  --zig "$TASK_ROOT/zig-x86_64-windows-0.17.0.zip" \
  --output "$TASK_ROOT/package/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64" \
  --archive "$TASK_ROOT/package/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64.zip"

python3 packaging/build_windows_package.py --mode verify \
  --package "$TASK_ROOT/package/Xenoblade-Recomp-Launcher-${PRODUCT_VERSION}-windows-x64.zip"
```

`--version` defaults to `LAUNCHER_PRODUCT_VERSION` from
`launcher/crates/launcher-core/src/version.rs`; when supplied it must be a four-part numeric
version and is checked against the package top folder and manifest. `--archive` may be omitted, in
which case the ZIP is written beside the output folder using the package name. `--mode verify`
accepts either the package folder or its ZIP archive and, with `--json <path>`, writes a JSON
result.

`assemble` verifies each input before copying it, checks the launcher and runtime PE32+ x86-64
properties and dynamic CRT imports, rejects an embedded launcher PDB reference unless `--dry-run`
is given, verifies the shader-harness manifest and files, checks the Python payload against its
pinned identities, writes deterministic folder modes and ZIP metadata (sorted entries, fixed 1980
timestamps and explicit modes, no directory entries) and runs the verifier on both the folder and
the archive. The verifier checks the manifest fields and file hashes, required entries, layout and
name rules (including no symlinks, case collisions, PDB files, bytecode, logs, patch residues,
dynamic CRT DLLs or vendor graphics binaries), the runtime source closure, notice files and codec
notes, and the package path-privacy scan described under
[Release privacy verification](#release-privacy-verification). It exits non-zero on any error;
warnings such as third-party personal path strings are printed and do not fail the structural
check. `--dry-run` permits a development launcher with an embedded PDB reference and skips the
launcher path-privacy scan with a warning.

Packaging verification is structural and identity verification, not the final release privacy
acceptance described under [Release privacy verification](#release-privacy-verification).

## Portability and reproducibility

- All dependency downloads are pinned by URL and SHA-256 in `gfx_deps.cmake`. The harness, the
  launcher payload and the downloaded `appimagetool` are verified against manifests or checksums
  generated during the build; no historical artifact hash is required.
- The image contains no compiled title binaries. A distributed AppImage is built against the
  selected GLIBC ABI (2.35 by default). With `--latest`, the host toolchain decides the floor;
  otherwise Zig's ABI stubs keep the launcher runnable on a newer host while importing the older
  symbol versions. The selected ceiling turns a newer requirement into a build failure, and
  `readelf --version-info` reports what the binary actually imports. The ceiling is a build
  target; the actual floor is established by running the image on the oldest target distribution.
- Setup builds the title executables on the player's host from the shipped source closure. Their
  GLIBC, C++ runtime and media-library requirements follow that host toolchain and its libraries,
  so they are not part of the image's floor. The host assumptions are recorded in
  [`PORTABILITY.md`](PORTABILITY.md).
- A public build never reads a private workspace or a previous package bundle. A missing required
  input fails the build with a message naming the expected path or hash.
- The Windows package is deterministic for unchanged inputs. The packager verifies the pinned
  Python payload identities, the pinned Zig archive and `zig.exe` identities, the shader-harness
  manifest and source digest, the runtime source closure digest and every manifest file hash. It
  copies no lifted title binaries; native Windows Setup builds them on the Windows host from the
  packaged sources and tools.

## Test isolation and process ownership

Tests and benchmark runs use explicit build, install and log directories outside the source tree.
A runtime or test log goes to a writable log directory outside the repository root passed as
`NXRT_LOG`, or to the install's platform log directory. Tests that need a desktop session run
offscreen. A test that needs a nested compositor supplies it with an isolated session bus and
runtime directory plus its own configuration and state roots, and stops the compositor by exact
process id on success and failure. A test that needs pixels renders into its own offscreen target
and does not capture a screen, window or frame.

A test that starts a child process owns it: it bounds the run, identifies the child or its process
group by exact id, signals only that id or group on cancellation or timeout, and reaps it on both
success and failure. The build scripts do not take a lock; concurrent release builds are
serialized externally.

## Release privacy verification

Two checks cover different scopes.

### Package verifier

`packaging/build_windows_package.py --mode verify` checks the structural and identity rules of a
Windows package folder or ZIP archive: the manifest schema and fields, required entries, layout
and name rules, deterministic ZIP metadata and order, PE32+ x86-64 launcher and runtime DLL
properties, static CRT linkage, absence of an embedded PDB reference in a release launcher, the
shader-harness manifest and file hashes, the pinned Python payload identities and manifest, the
pinned Zig archive and `zig.exe` identity when present, the runtime source closure digest and
exclusions, notice files and codec notes, and symlink, bytecode, log, patch-residue and
case-collision rules. Its path-privacy scan reads every regular package file outside the pinned
archives as Latin-1 and as UTF-16LE starting at byte 0, and looks for the build-account home path,
the checkout path and its parent directory name, `.cargo/registry` paths and generic
`/home/<user>`, `/Users/<user>` or `C:\Users\<user>` paths. The pinned Python payload and
shader-harness ZIP archives are scanned one level deep: their regular members are read and scanned,
PDB entries are errors and a nested archive inside them is skipped with a warning. The Zig archive
branch scans member names only, not member contents. At the top level a generic personal path is
an error unless the user name is a placeholder; inside the scanned nested archives it is a warning.
A path matching the build-account home, the checkout path or its parent directory name, or
`.cargo/registry` is an error in scanned content. `--dry-run` permits a development launcher with a
PDB reference, skips the launcher path-privacy scan with a warning and reports generic personal
paths as warnings. A successful `--mode verify` is a structural and identity result, not a release
privacy pass, and its printed warnings and coverage limits are part of the result. The identity
checks on the pinned Python payload, shader-harness and Zig archives do not by themselves
establish that their contents are free of private information.

### Final release privacy check

Before release, a separate release privacy check inspects the actual distributed artifact as a
package, not only the public source tree. It reads the packaged filesystem of the AppImage or
Windows package and its distribution container, every shipped script and configuration file, every
executable and debug metadata such as PDB files, nested archives within its configured depth and
limits, and archive metadata including owner and group names. It searches text and binary strings
in ASCII and both UTF-16 byte orders. The check runs on the exact artifact identity that will be
distributed: the AppImage and its `tar.zst` distribution archive, or the Windows package ZIP. The
AppImage and Windows package builders' built-in checks are structural and do not replace it.

The verifier accepts `--appimage <file>` and `--tarball <file>` for the Linux release, or
`--archive <file>` (repeatable) for an archive-only scan such as the Windows package ZIP.
`--review-record <record.json>` supplies reviewer decisions for REVIEW findings; `--appdir <dir>`
inspects an extracted AppDir for diagnostics and does not make a release publication-valid.
`--json <path>` writes the report, including its `publication_valid` status. A release run is
publication-valid only when its verdict is `PASS` and either the AppImage and the `tar.zst`
distribution archive were both inspected without `--appdir`, or an archive-only scan is bound by a
valid review record for every supplied archive with zero unresolved REVIEW findings. `--triage` is
for triage runs and exits 3 when only REVIEW findings remain; it is not a release pass.

A review record binds its decisions to the scanned artifact identity. For an AppImage scan,
`artifact_sha256` must equal the scanned AppImage SHA-256 and an optional `tarball_sha256` must
match the supplied distribution archive when both are present; `decisions` maps each REVIEW finding
code to non-empty reviewer decision text, and any REVIEW code without a decision stays unresolved.
For an archive-only scan, the record must bind every supplied archive by SHA-256: `archive_sha256`
for exactly one archive, or `archives` as a list with one lowercase SHA-256 value per supplied
archive. An archive-bound record uses exactly one archive form, and path-only matching is never
accepted. In an archive-only record, `decisions` must map every REVIEW finding code in the scan to
non-empty text and contain no other keys. A missing or unreadable record file blocks the run;
missing, malformed, conflicting or stale identities fail closed with `review-record-stale` or
`review-record-invalid` BLOCK findings, as do missing or unexpected decisions in an archive-only
record; BLOCK findings cannot be suppressed. Supplied artifact identities are rechecked after
scanning, and a changed input produces `artifact-changed-during-verification`.

The check fails the release on a personal home, workspace or build-account path in shipped text,
binaries or debug records, a Cargo registry or build-directory path compiled into a binary, an
unsafe or non-neutral archive member, or a GLIBC requirement above the declared ceiling. It reports
GLIBCXX/CXXABI symbols and `libstdc++` dependencies for review. Each REVIEW finding needs a recorded
reviewer confirmation tied to the artifact identity before release. A third-party absolute build
path is reported as a notice, not a personal or build-account path; normalized paths such as
`/build/...`, `/cargo/registry/...` and `/rustc/...` are the accepted diagnostic form. A finding is
fixed at its cause. An allowlist, a rule suppression, a binary patch or a narrower scan is not an
accepted fix. The GLIBC ceiling and how to lower it are described above. A structural package pass
does not change the separate release privacy status.
