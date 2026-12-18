# Architecture

The project is a native Iced desktop launcher for four Xenoblade titles on Linux and Windows x64:
Xenoblade 2, Xenoblade 3, Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition (XBX),
all Nintendo Switch 2 editions. The launcher does not contain a game, a recompiler or an emulator.
It manages the player's game files, builds a native executable with the pinned upstream engine
and toolchain, and starts that executable through an explicit execution backend. Linux uses native
ELF builds, with an optional Proton route for Xenoblade 2. Windows x64 uses a native PE executable
and the per-title runtime DLL.

Three things must be kept distinct:

- **launcher** (`launcher/`): configuration, storage, mods, voice packs, launcher updates,
  diagnostics, the Setup orchestration for Linux and native Windows, Proton management and the
  Play service. Written in Rust.
- **native runtime** (`runtime-native/`): the shared NVN/Vulkan runtime and the title adapters for
  Xenoblade 1 Definitive Edition, Xenoblade 2, Xenoblade 3 and Xenoblade X Definitive
  Edition. C++/CMake.
- **shader harness** (`shader-harness/`): the pinned Ryubing translator and its shader tooling.
  Setup installs it; Play points the runtime at it.

The upstream setup engine (`weile10000/xc2-ns2-recomp` v0.4.0, commit
`1732b2b64b9106bbce4e7942fb4553bd1167a127`) is a pinned third-party component, not part of this
workspace. See [`UPSTREAM_COMPATIBILITY.md`](UPSTREAM_COMPATIBILITY.md).

## Workspace layout

```text
launcher/
  crates/
    launcher-core      configuration, storage, backends, setup orchestration for Linux and
                       native Windows, mods, voice, launcher updates, diagnostics, Proton
                       manager, Play service
    launcher-unburger  optional UNBURGER re-translation provider
    launcher-gui       Iced application (binary: xenoblade-launcher)
runtime-native/
  include/nxrt/        shared runtime headers
  src/                 shared NVN2/Vulkan runtime, OS/HLE services, graphics shell
  games/xc1de/         Xenoblade 1 Definitive Edition game boundary (identity, launch facts, input defaults)
  games/xc2ns2/        Xenoblade 2 title adapter
  games/xc3ns2/        Xenoblade 3 title adapter
  games/xcxns2/        Xenoblade X Definitive Edition title adapter
  targets/shared/      common CMake and build helpers
  targets/xc1de/       target descriptor, native boot and lift/build driver
  targets/xc2ns2/      target descriptor, lift/link scripts, manifest writer
  targets/xc3ns2/      target descriptor, lift/link scripts, manifest writer
  targets/xcxns2/      target descriptor, native boot and lift/build driver
shader-harness/        pinned translator, patches, spv tooling
packaging/             AppImage payload verification; Windows portable package assembly and verification
docs/                  maintained reference documentation
```

The GUI has no dependency on `runtime-native` sources. It names a target and an install root; the
setup engine and the build scripts resolve everything else.

## Layering and dependency direction

```text
launcher-gui (Iced views, view models, navigation)
        │ typed messages and view models only
        ▼
launcher-core (contracts and services)
        ├── ExecutionBackend  ProtonBackend | NativeLinuxBackend (XB2) | Xb3NativeBackend |
        │                     Xb1NativeBackend | XcxNativeBackend | NativeWindowsBackend
        ├── SetupEngine       UpstreamPythonSetup | NativeLinuxSetup | NativeWindowsSetup
        ├── StorageLayout     shared game data + per-backend platform artifacts
        └── sessions          PlaySession, SetupSession, ProtonInstallSession,
                              UnburgerInstallSession, LauncherReleaseSession
        │
        ▼
launcher-unburger (optional provider behind core's TranslationHook trait)

runtime-native (native ELF, Windows PE/DLL and shared runtime inputs)
packaging (release assembly and payload verification)
upstream setup engine (pinned third party; invoked on Linux, not vendored into the launcher)
```

**GUI to core.** The view layer renders `model.rs` structures and sends messages. It constructs no
process and reads no upstream file directly; `tests/no_process.rs` scans the crate for process
construction. `services.rs` is the composition root that turns filesystem facts into view models and
supplies the concrete backends and providers.

**Core to backend.** `ExecutionBackend::plan` is the single place a launch plan is formed. It is
pure with respect to the install: it may probe, but it does not spawn or mutate. A `LaunchPlan`
carries `program`, separate `args`, `cwd`, `env`, `env_remove` and notes; no module builds a shell
string.

**Core to upstream.** On Linux, the Rust side invokes the pinned Python engine through a versioned
adapter and supplies a native link step. Native Windows Setup runs a launcher-hosted engine with a
managed Python payload, the packaged Zig toolchain and the per-title runtime DLL. An upstream
package replacement does not overwrite the adapter, and the Rust code does not reimplement upstream
game logic.

`launcher-core` declares its direct dependencies in
[`launcher/crates/launcher-core/Cargo.toml`](../launcher/crates/launcher-core/Cargo.toml); the
Unix-only `libc` dependency is gated to Unix targets. The Iced stack stays in `launcher-gui`, and
`launcher-unburger` remains optional behind the translation hook.

## Game profiles and shared data

`launcher-core/src/game.rs` holds one `GameProfile` per title and is the authoritative source for
the title id, accepted `main` Build ID, RomFS archive name, executable base name and NUP layout.
Target descriptors and title adapters repeat some of those facts as data for their build steps, so a
change starts in `game.rs` and is carried to those copies. Native Windows appends `.exe` to the
executable base name. The current values:

| Fact | Xenoblade 2 | Xenoblade 3 | Xenoblade 1 Definitive Edition | Xenoblade X Definitive Edition |
|---|---|---|---|---|
| Base title | `0100e95004038000` | `010074f013262000` | `0100ff500e34a000` | `0100453019aa8000` |
| Program title | `0400e95004038001` | `040074f013262001` | `0400ff500e34a001` | `0400453019aa8001` |
| Accepted `main` Build ID (prefix) | `8bef68ed1eebc24bf7278040e63b83f6e417e2e2` | `d93b70bcb9347c11c815f29b6f18bda0c4acbef1` | `bb7b2f62784f5faa1282aa5f5c61ef168763dcd7` | `cecd404955035a51747c746cfa652e10d3ebbbb2` |
| RomFS archive | `bf2.ard` | `bf3.ard` | none verified; program index 0 RomFS | `sts.ard` |
| Executable basename | `xc2_boot` | `xc3_boot` | `xc1_boot` | `xcx_boot` |
| NUP layout | `BaseDir` | `Switch2Dlc` | `Switch2ProgramZero` | `Switch2Program` (four modules) |
| Save folder | `Xenoblade2NS2RecompPC` | `Xenoblade3NS2RecompPC` | `Xenoblade1NS2RecompPC` | `XenobladeXNS2RecompPC` |

All four titles have `runtime_available = true`: the native link, boot and Play plan exist for
each on Linux and Windows x64. Xenoblade 1 Definitive Edition lifts inside its own build script
and shares the three SDK-level launch corrections with Xenoblade 2, because its `sdk` and `rtld`
images are byte-identical to the Xenoblade 2 3.0.1 images. Xenoblade X ships four ExeFS modules
instead of seven. Its profile records the verified Switch 2 program Build ID for each module, so a
Switch 1 base executable set is refused instead of being mixed in. It lifts inside its own build
script too. Platform support and limitations are in
[`KNOWN_LIMITATIONS.md`](KNOWN_LIMITATIONS.md).

Shared player data is backend-neutral and is read directly by the game, never by the runner:

```text
<install>/exefs                  dumped ExeFS modules and build/exefs-patched staging
<install>/romfs                  dumped RomFS
<install>/game/romfs-301         Proton mount named through NXRT_FS_ROMFS
<install>/game/dlc-301           add-on content (NXRT_AOC_DIR)
<install>/mods                   mod folders
<install>/voice_subtitles        Voice Pack JSON
<install>/save                   saves
<install>/nxrt.ini               game/runtime configuration
<install>/launch.env             engine-written launch switches
<install>/shader_cache/spirv     shared shader cache, maintained by translator identity,
                                 audit/repair and explicit rebuild
```

`SharedLayout` owns these paths. `StorageLayout` adds one `PlatformLayout` for exactly one
backend/target pair. The Proton package layout keeps the upstream release-package names
(`xc2_boot.exe`, `build/`, `build/install-manifest.json`); the native Linux layout names
`<install>/xc2_boot`, `<install>/xc3_boot`, `<install>/xc1_boot` or `<install>/xcx_boot`,
`build/native/install-manifest.json` and `work/native/`. The native Windows layout names
`<install>/<title>_boot.exe` beside `<prefix>_rt.dll`, `build/native-windows/install-manifest.json`
and `work/native-windows/`. The three manifests are independent, so a link for one target cannot
overwrite another target's manifest.

## Execution backends

`backend/mod.rs` defines:

```rust
pub trait ExecutionBackend: Send + Sync {
    fn id(&self) -> BackendId;
    fn capability(&self, target: &LaunchTarget) -> CapabilityReport;
    fn plan(&self, target: &LaunchTarget, request: &LaunchRequest)
        -> Result<LaunchPlan, BackendError>;
}
```

The launcher uses one explicit selection. The GUI composition root supplies the backend the player
selected, and capability reasons from that backend keep Play disabled without switching to another
backend. `select_backend` checks a supplied backend list in order and returns the first available
one for callers that supply a list; when none is available, the caller receives the union of
capability reasons and never a fabricated executable.

### Proton backend (Linux, Xenoblade 2)

`backend/proton.rs` implements the upstream Windows launch contract through a compatibility runner
for Xenoblade 2 on Linux:

- Runner selection is shared through `backend/selection.rs`: an active managed GE-Proton runner,
  an explicit `runner` setting or `PROTON_DIR`, `umu-run` with an explicit or default `PROTONPATH`,
  Steam Proton only after an explicit Steam choice, then `wine`.
- Steam environment: `STEAM_COMPAT_DATA_PATH`, `STEAM_COMPAT_CLIENT_INSTALL_PATH`, optional
  `_v2-entry-point --verb=waitforexitandrun --`.
- UMU environment: `GAMEID` (default `0`), `PROTONPATH`, `WINEPREFIX`.
- Game environment: `NXRT_LOG`, `NXRT_INI`, `NXRT_SYSTEM_LANGUAGE`, `NXRT_XC2_FPS`,
  `NXRT_NVN_PRESENT_INTERVAL_HZ`, `NXRT_FS_ROMFS`, `NXRT_FS_SAVE_DIR`, `NXRT_NVN_SHADER_CACHE`,
  `NXRT_NVN_DUMP_MISSING`, `NXRT_LAUNCHER_DIR`, optional `NXRT_AOC_DIR`. `launch.env` is loaded
  unless the caller supplies it. `NXRT_NVN_ONDEMAND=0` keeps on-demand translation off because the
  Windows PE cannot spawn the native Linux harness.
- Safe mode: `NXRT_FS_MODS=__safe_mode_no_mods__`.
- Package arguments: `--exefs <dir> --link host --gfx window --log <work/logs/play-<stamp>.log>`.
- `STEAM_COMPAT_MOUNTS` is built for paths outside `$HOME`, `/mnt`, `/media` and `/run/media`.
- The runner words are always prepended to the program path: the upstream engine reads the words
  but does not prepend them, so a Windows PE cannot start on Linux without this correction.

The full environment and argument contract is in [`LAUNCH_CONTRACT.md`](LAUNCH_CONTRACT.md).

### Native Linux backend, Xenoblade 2

`backend/native_linux.rs` runs the monolithic ELF directly. Capability requires the install-root
`xc2_boot` to start with the ELF magic and `<install>/build/native/install-manifest.json` to carry a
non-empty `link` entry and a matching artifact identity written by the native build. A PE, a
missing manifest or a checkout install is refused with a concrete reason; there is no fallback to
Proton from this backend.

The plan uses `cwd = <install>/work/native`, `--exefs exefs --link host`, an absolute
`NXRT_FS_ROMFS`, an absolute `NXRT_FS_MODS` (the runtime would otherwise resolve a relative `mods`
under `work/native`), and the measured `NATIVE_BASE_ENV` table. The table includes
`NXRT_PROCESS_SYSTEM_RESOURCE_SIZE=0x6000000`, the NVN pacing switches and
`NXRT_NVN_FRONT_FACE_MODE=2`. No `STEAM_COMPAT_*`, UMU, Wine or Proton variable is present.

### Native Linux backend, Xenoblade 3

`backend/xb3_native.rs` implements the same trait for `xc3_boot` but uses the different XB3 boot
contract from `setup::xb3::boot_plan`:

- absolute `--exefs` naming the effective ExeFS tree (`build/exefs-patched` while a code patch is
  active, otherwise `exefs`), run from the install root (the XB3 build does not create the literal
  `work/native/exefs/<module>` links the XB2 boot opens);
- the retail launch set (`XC2_301_BOOTPARAM`, `XC2_301_VAMM`, `NXRT_NVN_FRONT_FACE_MODE=2`), the
  Japanese language slot and `NXRT_AOC_DIR` are applied; `[xc2] fps` sets the present rate so
  Xenoblade 3 does not fall back to 30 Hz;
- RomFS is resolved from the player's own `romfs_source()`, not the XB2 `game/romfs-301` junction.

### Native Linux backend, Xenoblade 1 Definitive Edition

`backend/xb1_native.rs` adapts `setup::xb1::boot_plan` for `xc1_boot`: it runs from the install root
with an absolute `--exefs build/exefs-patched`, resolves RomFS from the player's `romfs_source()`,
installs no Proton/Wine switch, and injects no second present rate: the title facts carry the
game's own 60 Hz present rate and a player's ini or environment key remains the only override above
it. Readiness requires the `xc1_boot` ELF, the native manifest `link` and lift records that still
describe the staged ExeFS.

### Native Linux backend, Xenoblade X Definitive Edition

`backend/xcx_native.rs` adapts `setup::xcx::boot_plan` for `xcx_boot`: it runs from the install
root with an absolute `--exefs build/exefs-patched`, resolves RomFS from the player's
`romfs_source()`, and installs no Proton/Wine switch. Readiness requires the `xcx_boot` ELF, the
native manifest `link` and lift records that still describe the staged four-module ExeFS. The
title's own runtime defaults decide front-face orientation and presentation cadence; the launcher
does not transplant another title's values.

### Native Windows backend

`backend/native_windows.rs` wraps the planner in `platform/native_windows.rs` for all four titles.
Capability requires package mode, a PE32+ x86-64 `<install>/<title>_boot.exe` with a console or GUI
subsystem, `<install>/build/native-windows/install-manifest.json` whose artifact matches the file
on disk, a current lift that agrees with the shared `build/install-manifest.json`, the effective
ExeFS modules and `<install>/romfs` content. When the portable package is discoverable, the
package identity and shader readiness checks must also pass. The plan runs from the install root
with an absolute effective `--exefs`, `<install>/romfs`, and logs under
`work/native-windows/logs`. It sets the shared `NXRT_*` paths and the native base environment
(skipping the Xenoblade 2 display-version and supported-language keys for the other titles), then
applies `launch.env` and explicit overrides, removes POSIX loader variables, `XC2_SHADER_HARNESS`
and Proton/Wine switches, and exports `NXRT_NVN_SHADER_HARNESS` when a verified win-x64 harness is
found. No Wine, Proton or UMU process or prefix is used; `prepare` creates only
`work/native-windows/state`. The exact arguments and precedence are in
[`LAUNCH_CONTRACT.md`](LAUNCH_CONTRACT.md).

The title adapter is selected by `GameKind`; adding another title means adding a profile and an
adapter, not editing the GUI.

## Graphics upscalers

The launcher acquires optional third-party upscalers for the selected execution backend; it never
bundles or redistributes them. The upscaler card installs only what that backend can use. On native
Linux, DLSS uses NVIDIA NGX Vulkan: the official `libnvidia-ngx-dlss` library is installed under
`<game>/upscalers/ngx`, and the NGX headers and loader archive go to the managed per-user cache
directory (`NXRT_NGX_SDK_DIR` overrides it). The next Setup builds and relinks the runtime with
`NXRT_HAVE_NGX_LINUX`; it reuses the existing lift and shader cache. FSR 3.1 is already part of the
native runtime as embedded FidelityFX SPIR-V shaders, so there is nothing to download. On Proton
and native Windows, DLSS uses the Streamline DLLs under `<game>/upscalers/streamline` and FSR uses
the FidelityFX DLLs under `<game>/upscalers/fsr3`.

Every asset comes from the vendor's official package and is checked against a pinned SHA-256 before
installation. A download is refused while the game is running, and a cancelled or failed download
removes its partial file. On native Linux the runtime writes its NGX state to
`<install>/work/ngx-status.txt`, so the launcher can distinguish "the library is installed" from
"the running game activated DLSS".

## Setup engines and pipeline

`setup/mod.rs` records the observed engine shape and owns the step order:

- Package: `doctor → ingest → lift → link → shaders → done`.
- Checkout: `doctor → sources → runtime → ingest → lift → link → done`.

`pipeline_steps(mode, translation)` inserts an optional `translation` step between `ingest` and
`lift` and sets the `lift` step's `requires` to `translation`, which places IPS patching before
lift in the declared dependency order. On Linux package and checkout Setup, a conditional
`bootstrap` step is prepended when a payload source is configured and the installed payload is
missing, incomplete, a supported older release or unknown; a verified current payload or explicit
development checkout is reused. Native Windows Setup provisions its own payload from the portable
package and omits this step.
`ArtifactScope` marks each step as shared game data, platform artifacts or no output.

`UpstreamPythonSetup` invokes `engine/xc2_setup.py` with the pinned CLI contract and refuses a
non-Linux target. `NativeLinuxSetup` runs the `link` step for the Proton target: it prepares the
adapter and links with native Zig targeting `x86_64-windows-gnu`. For a native ELF target the same
step runs the title's `build_native_boot.sh` with the host C++ toolchain. `NativeWindowsSetup` runs
`doctor`, `ingest`, `translation`, `lift`, `link`, `shaders` and `done` on the Windows host with the
portable package's managed CPython, pinned Zig toolchain, win-x64 shader harness and per-title
runtime DLL/import library. The orchestrator owns process management, progress, cancellation,
logging, manifests and per-target publication on both hosts.

The full pipeline, including NUP import, validation, cache invalidation, prefill and resumability,
is in [`SETUP_PIPELINE.md`](SETUP_PIPELINE.md). The exact lift/compile/link inputs are in
[`LINUX_LINK_REFERENCE.md`](LINUX_LINK_REFERENCE.md). Windows package assembly and verification are
in [`BUILD.md`](BUILD.md).

### Toolchain and shader harness

`launcher-core/src/toolchain/mod.rs` checks and installs the Linux host tools:
the managed Python environment (the verified launcher payload, a verified upstream payload
interpreter, or a managed venv), `capstone`/`lz4`/`zstandard`/Pillow/NumPy dependencies, native
Linux ELF Zig, the linux-x64 shader harness and optional UMU, Proton and `spirv-val`. Detection is
read-only and returns one status plus a `ProvisionPlan` per downloadable component with its URL and
checksum. Installation writes happen only through explicit calls: a downloaded archive is
checksum-verified, extracted into a fresh directory and renamed atomically; a project-built shader
harness is verified through its generated manifest and optional sibling archive checksum rather
than a pinned artifact hash. The launcher's managed Python payload is verified in place against its
pinned manifest and its own per-file SHA-256 records; it is not copied into a tool cache.

`setup/shader.rs` resolves one effective harness on Linux: explicit override, then
`<install>/work/shader-harness/spirv_harness`, then the shared tools root. Only an ELF is accepted
as a direct executable. A managed-Proton wrapper is generated for the headless prefill and is a
`#!/bin/sh` script that `exec`s `umu-run`; the Windows PE is never used directly on Linux. On
native Windows, `platform/native_windows.rs` resolves a verified win-x64 harness from
`<install>/work/native-windows/harness`, the launcher's `share/shader-harness`, or the package's
`share/shader-harness`, and passes it to Play through `NXRT_NVN_SHADER_HARNESS`.

The harness build, pin and identity are in [`BUILD.md`](BUILD.md) and
[`../shader-harness/README.md`](../shader-harness/README.md).

## Configuration and writers

`launcher-core/src/config` owns the typed settings model and the lossless writers:

- `model.rs` has one `SettingDef` per supported key with file, section, widget kind, allowed
  values, default, bounds, restart/rebuild flags and normalisation. The GUI renders rows from these
  definitions and cannot disagree with the writer about allowed values.
- `writer.rs` changes only the addressed value: comments, unknown keys and sections, ordering,
  quoting, LF/CRLF and the final newline survive. New keys append to their section. Writes validate
  everything first and then use temp file plus rename.
- `launch.rs` is the only `nxrt.ini`/`launch.env` to `LaunchRequest` bridge. It does not construct a
  process environment; each backend's `plan` exports the `NXRT_*` launch values for its own route
  (`ProtonBackend`, `NativeLinuxBackend`, `Xb3NativeBackend`, `Xb1NativeBackend`,
  `XcxNativeBackend`, `NativeWindowsBackend`).

The configuration reference, defaults and title scope are in
[`INI_REFERENCE.md`](INI_REFERENCE.md).

## Application services

The GUI never owns a child process. Every long-running action is a session in core:

```text
Message::PlayStart/PlayCancel/PlayTick        → app_service::PlaySession
Message::SetupStart/Pause/Resume/Cancel/Tick  → setup::SetupSession
Message::ProtonCheck/Install/Cancel/Tick      → proton_manager::ProtonInstallSession
Message::UnburgerInstall/Cancel/Tick          → launcher_unburger::UnburgerInstallSession
Message::LauncherReleaseCheck/Install/Cancel/Tick → updates::LauncherReleaseSession
```

Voice-subtitle downloads and upscaler downloads also run through core sessions; the GUI only polls
their snapshots.

`PlaySession` validates the explicit install root and executable, asks the backend for a capability
and a plan, lets the backend prepare its prefix or state directory, spawns `plan.program` with
`plan.args`/`cwd`/`env` in a session-owned process tree, streams output to the selected backend's
logs directory (`work/logs`, `work/native/logs` or `work/native-windows/logs`) as
`play-<stamp>.log` and `.err.txt`, publishes a snapshot (`Running`, `Complete`, `Failed`,
`Cancelled`, pid, exit code, tails) and terminates only that session's process tree. On Linux, Stop
signals the session's process group and escalates after the grace period. On Windows, the child is
assigned to a Job Object and Stop terminates that job. Double launch is rejected.

Setup, Proton install and UNBURGER install follow the same pattern: the view sends a message and
polls a snapshot; consent, running-game checks, download, verification, extraction and manifest
writes stay in core. `GuiServices::headless` disables network access so a test cannot start a
network mutation by accident.

## GUI shell

`launcher/crates/launcher-gui` builds `xenoblade-launcher`. It has 15 pages: Overview, Play, Setup,
Graphics, Audio, Controls, In-Game Features, Character Customization, Voice Subtitles, Mods,
Compatibility, Updates, Diagnostics, About and Settings. Character Customization appears only for
Xenoblade X and Voice Subtitles only for Xenoblade 2; a title without the capability does
not offer the page. `nav.rs` owns labels, shortcuts and order; `model.rs` holds pure
view models; `view.rs` renders; `message.rs` defines every UI message; `app.rs` is the update loop
and subscription owner; `services.rs` is the composition root.

The renderer is a compile-time Cargo feature: `wgpu` is the default and `tiny-skia` is the
software fallback. The About page reports which one was compiled in. Theme and game skin are view
state only; no install file is written by an appearance change. File pickers use native dialogs
(the XDG portal on Linux and the system dialog on Windows) on the async task path so the UI thread
never blocks.

The first-run state is explicit (`InstallState::{Unconfigured, Locating, Ready, Unavailable,
Invalid}`). A missing or unmounted remembered folder is a recoverable state, not an error, and the
launcher never treats the working directory as an implicit install root. The install location is
stored in the launcher configuration directory beneath the host configuration root, outside the
install; [`PORTABILITY.md`](PORTABILITY.md) records the host directory roles.

The Setup, Play and status wording for each page is described in the GUI section of the relevant
reference; the readiness rules and the process boundary are stated in
[`RUNTIME_CONTRACT.md`](RUNTIME_CONTRACT.md).

## Proton manager

`launcher-core/src/proton_manager` installs and tracks managed GE-Proton runners on Linux under
`$XDG_DATA_HOME/xenoblade-launcher/proton` (or `$XC2_PROTON_ROOT`). It never writes to a Steam
library, `compatibilitytools.d` or an UMU directory. Every install that uses the Proton backend gets
its own prefix at `<install>/compatdata/pfx`; runners are shared across installs. External runners
are discovered read-only and are only described in a plan. On Windows there is no managed Proton
root. Checksums, transactional install, switching, rollback, removal, cancellation and the
running-game guard are specified in [`PROTON_MANAGER.md`](PROTON_MANAGER.md).

## Updates, diagnostics and packaging

- `updates::launcher_release` is the managed-AppImage release channel on Linux: it discovers
  releases from the official GitHub Releases API, verifies the advertised asset SHA-256 and the
  downloaded image, replaces only a managed `.AppImage`, keeps the previous image for rollback and
  converges an interrupted replacement. Discovery reads numeric four-component tags, ignores drafts
  and prereleases, accepts only a compatible Linux AppImage and omits a release whose asset has no
  valid digest. A development, extracted, Windows or otherwise unmanaged executable receives the
  official release link instead of an in-place replacement. `XC2_LAUNCHER_RELEASE_INDEX` remains an
  explicit local-file or HTTPS override for development.
- `diagnostics` builds a read-only report (versions, backend capability, setup facts, manifests,
  config validation, counts, system facts where the host probe supports them, capped log tails) and
  can export a report archive. It never exports game dumps or saves without explicit consent. See
  [`DIAGNOSTICS.md`](DIAGNOSTICS.md).
- `cargo build --release` produces the launcher binary. Linux packaging is `build-appimage.sh`; it
  runs `packaging/verify_payload.py` to check symbol versions, dependency closure, search paths,
  manifest identity and payload closure before and after image creation. Windows packaging is
  `packaging/build_windows_package.py` in `assemble` and `verify` modes; it assembles the portable
  x64 folder and ZIP from the launcher executable, prebuilt runtime DLL/import library/map sets,
  shader harness, managed Python payload and pinned Zig toolchain, and verifies their manifest
  identities. The package payloads, harness verification and release checks are described in
  [`BUILD.md`](BUILD.md).

## Design constraints

- Process construction lives only in core services; the GUI crate contains none, and
  `tests/no_process.rs` asserts that boundary.
- A selected backend either plans or reports why it cannot; backend selection never switches
  silently to a different route.
- No game data, keys, decryption or shipping of game dumps. The player supplies the dump or `.nup`
  package.
- The native link adapter is version-pinned and hash-verified. Upstream package replacement is
  separate from the adapter code, and an unrecognised upstream version is reported as an adapter
  incompatibility.
