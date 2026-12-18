# Known limitations

The limits below are user-visible or affect what the software can do.

## Supported platforms

Supported hosts are Linux x86_64 and Windows x64. Both support all four titles: Xenoblade 2,
Xenoblade 3, Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition (XBX), all Nintendo
Switch 2 editions. Linux uses native ELF builds by default and offers an optional Proton route for
Xenoblade 2. Windows x64 uses a native PE executable and a per-title runtime DLL. Windows Setup
requires the portable x64 package beside the launcher with its managed CPython payload, pinned Zig
toolchain, win-x64 shader harness and per-title runtime DLL, import library and map. No macOS, ARM
or Steam Deck-specific build exists. The upstream pin remains
`weile10000/xc2-ns2-recomp` v0.4.0.

## Play and the retail game

- Play needs the player's own dump, a display and the runtime. Checking a fresh retail build's exit
  codes, crash handling and in-game log content requires a retail run.
- The launcher enables Play only when an explicit install root, an available backend, the selected
  title executable and every readiness check pass. The checks include the link evidence, a current
  lift, compatible shader data and a clean mod state. An unfinished required step keeps Play
  disabled; compatible caches with optional pipeline prewarm or maintenance pending remain
  playable. A failed required check names the missing step. A pending launcher update does not
  block a run. The download and install services refuse to run while a game is considered active.
- The launcher has no live "game is running" detector outside its own services. A game started
  outside the launcher does not block Setup, updates or a second Play session in another process.

## Setup

- Linux Setup uses a native Linux Python 3.11 through 3.14 environment, a verified upstream Linux
  interpreter or the packaged managed Python payload, and a native Linux ELF Zig for the Proton
  (Windows-target) Xenoblade 2 link. A Windows `python.exe` or `zig.exe` beside the Linux payload
  is rejected, not executed under Proton. A source build has no bundled payload, so it needs a
  compatible host interpreter on `PATH`, in a supported Homebrew prefix or named by `XC2_PYTHON`.
  A host with only a newer CPython ABI without validated wheels, such as 3.15 for lz4 4.4.5 and
  NumPy 2.3.5, fails with `PythonUnsupported`; the launcher does not change or replace the system
  Python.
- When no verified Python payload is usable on Linux, the managed venv needs network access to
  PyPI or a populated pip cache to install the pinned `capstone==5.0.9`, `lz4==4.4.5`,
  `zstandard==0.25.0`, `pillow==12.3.0` and `numpy==2.3.5` binary wheels. Only binary wheels are
  accepted, so no source build or `Python.h` headers are used. An explicit `XC2_PYTHON` override is
  authoritative, and a changed override replaces a venv recorded from a different interpreter.
- Linux Setup refuses to start with less than roughly 2 GiB free on the data and cache
  filesystems.
- Native Windows Setup runs from its portable package and uses the packaged managed CPython
  3.13.18 payload, pinned Zig 0.17.0 toolchain, win-x64 shader harness, per-title runtime DLL,
  import library and map, and runtime-native source closure. A loose `xenoblade-launcher.exe`
  without that package cannot provision Setup; a diagnostic run can set
  `XC2_WINDOWS_PACKAGE_ROOT` to a package root. The Windows host does not need GCC, pkg-config, XDG
  paths, GLIBC, host Python or a separately installed Zig.
- The Linux AppImage carries the managed Linux Python payload, the shader harness with its
  manifest and the runtime-native source closure. It does not bundle Zig, Proton, UMU, game data or
  the upstream setup payload. The Windows portable package carries the managed Windows Python
  payload, Zig toolchain, win-x64 harness, per-title runtime DLL/import library/map and
  runtime-native source closure; it does not bundle game data or the upstream setup service
  payload. Both platforms require the player to supply a dump or `.nup` package; the launcher never
  downloads or decrypts game data.
- Linux Setup invokes the pinned upstream `xc2_setup.py` for its engine steps and the launcher owns
  process order, cancellation, logging, its native link adapter and title build scripts. Native
  Windows Setup runs its own doctor, ingest, translation, lift, link, shader and done steps with the
  packaged tools.
- A package install and a checkout install use different inputs. Updating a checkout is a manual
  source operation, not an in-app update.

## Native runtime and rendering

- The native runtime is implemented for Xenoblade 2, Xenoblade 3, Xenoblade 1 Definitive Edition
  and Xenoblade X Definitive Edition on Linux and Windows x64. All four titles share the runtime
  and the title adapters.
- Xenoblade 1 Definitive Edition has no `.ard` shader archive. Setup inventories the `.wishp`
  shader packs and an `NDSR` `.pck` when present, translates the blocks the cache misses, and runs
  the bounded headless discovery for blocks that exist only at runtime. The per-model and per-map
  carriers can be added with `XC2_XB1_FULL_SHADER_CENSUS=1`, but they repeat the global set and
  make the first scan take minutes. A new scene can still compile shaders on demand. Its `main`
  image is the only module that differs from the Xenoblade 2 3.0.1 dump, and it installs no
  title-specific scene hooks yet.
- Linux builds a monolithic ELF per title from the player's lifted C++. Native Windows builds a
  PE executable and links it against the per-title runtime DLL. The build scripts and
  `runtime-native` source closure needed by Setup are bundled in the Linux AppImage and the
  Windows package, so a package install can link without a source checkout.
- Shader coverage depends on the selected title's shader cache. Runtime-generated blocks are
  translated on demand when a verified harness is available; the static census does not contain
  every block a retail run can produce. On native Linux and native Windows the runtime translates
  missing blocks on demand with its installed harness. Under Proton on Linux the game is a Windows
  PE and the installed harness is a Linux ELF, so the Proton plan disables on-demand translation
  and records missing blocks under `work/missing` for the next Setup.
- A draw whose pipeline is still compiling is skipped while frames flow, but only when its
  render targets are redrawn within two frames or are the window texture. A target drawn once and
  then sampled (a menu background, a bake, a look-up table) builds its missing shader parts at the
  draw instead, so its first use is complete at the cost of one longer frame.
- `[nvn] front_face_mode` has a runtime default of `1`. The Xenoblade 1, Xenoblade 2 and Xenoblade 3
  launch plans and the shader prefill export `NXRT_NVN_FRONT_FACE_MODE=2` (no flip), and the
  Xenoblade X adapter sets the same value as a title default without an environment
  override. Do not confuse the runtime default with the title values.
- Xenoblade 3 caps its fixed internal scene at 1920x1080. Higher render-quality presets may
  therefore share the same internal resolution, even at a higher output resolution. The cap
  preserves the title's reconstruction pipeline.
- Xenoblade X uses a guest 3D scene of up to 1920x1080 and may lower it through its own
  dynamic resolution. The NVN back end scales the scene the title builds, so the effective host
  render extent can exceed 1920x1080. When DLSS or FSR 3 is selected and the runtime recognises the
  title's 1080p-to-output compute pass, the temporal upscaler replaces that pass; otherwise the
  title's own spatial upscale remains. The `Lock render resolution` setting is the Xenoblade 2
  dynamic-resolution lock and does not apply to Xenoblade X; its effective scene size is reported in
  the log.
- Rendering and upscaler availability depend on the GPU and driver. DLSS needs a supported NVIDIA
  GPU, driver and the corresponding runtime library; FSR 3 depends on the selected backend route.
- PBR texture replacement (`[pbr] tex_override`) and the PBR Workbench (`[pbr] workbench`) are
  optional and off by default; texture replacement scans nothing while disabled. The Workbench
  runs through the verified managed Python payload, which bundles Pillow and numpy, so no user
  Python installation is required. A missing or incomplete payload is reported with the reason and
  the workbench log path.
- The Vulkan validation layer is required for the graphics test suite. A run without it fails; it
  is not silently skipped.

## Proton and UMU

- Managed GE-Proton download, SHA-512 verification, transactional install, switching, rollback and
  removal are implemented on Linux. The Proton route is optional and applies to Xenoblade 2.
- Release selection accepts an exact single archive for the host architecture, permits one legacy
  unsuffixed archive as fallback, rejects two same-architecture archives as ambiguous and rejects
  a release that only publishes another architecture. The launcher itself supports x86_64 hosts.
- `umu-run` is a supported backend and its variables are explicit in the launch plan. In-game
  behaviour through UMU is unverified.
- Managed runners and Steam Proton are separate. The launcher does not modify Steam's own Proton
  installations, and it does not silently fall back to Steam when a managed runner is missing.
- Each install that uses the Proton backend has its own Wine prefix under
  `<install>/compatdata/pfx`; a legacy `<install>/prefix` is copied once and kept as a backup. The
  first real Proton/UMU run initialises the registry. Proton and UMU are Linux compatibility
  routes; native Windows creates no prefix.

## Updates, mods, voice and UNBURGER

- On Linux, Setup verifies the upstream payload's identity. It installs the pinned upstream
  package into `<install>/app` when the payload is missing, incomplete, an older supported release
  or unknown, and reuses a verified current payload. A development checkout is updated with its
  own source tools, not from the GUI.
- The managed-AppImage launcher-release channel is exposed on the Updates page and the Overview
  page. It checks GitHub Releases at startup and on request, and can install or roll back a managed
  Linux `.AppImage`. A development, extracted or Windows executable cannot be replaced in place
  and receives the official release entry instead; a Windows launcher package is replaced from
  the official release archive.
- Launcher releases are checksum-verified and staged with backup and rollback. Discovery accepts a
  release only when its compatible AppImage asset advertises a valid SHA-256 digest; a missing or
  invalid digest is not offered for automatic installation. Discovery uses the unauthenticated
  GitHub API, so a rate limit or network failure leaves the installed launcher unchanged and the
  Updates page shows the error.
- Mods support ZIP and folder import, drag-and-drop, enable/disable, ordering, options, cheats,
  conflict reporting and per-mod folder opening. Import rejects traversal, absolute paths,
  duplicates and oversized entries, and a failed import does not leave a partial mod.
- Voice packs are data-only JSON or ZIP imports. There is no voice recording or editing UI.
- UNBURGER installation, update, rollback and removal are implemented. Installing or updating is
  refused while a game is running. Downloads can be cancelled between stages; cancellation may
  wait for the current download to finish because the HTTP client has no per-byte callback.
- Xenoblade X runs with the Japanese text slot: the UNBURGER provider requires it, and its launch
  plan sets `NXRT_SYSTEM_LANGUAGE=Japanese` for every run. Choosing Original game omits the mod but
  does not switch the text language, and this title has no separate text-language selector.
- The provider validates archive structure, IPS compatibility, Build ID matching and
  transactional installation for Xenoblade 2, Xenoblade 3, Xenoblade 1 Definitive Edition and
  Xenoblade X Definitive Edition; observing the translation in game requires a retail run.

## Diagnostics, configuration and packaging

- Diagnostics is read-only and starts no process. It reads known paths and system facts; unusual
  layouts yield "unknown", not an invented value. The system-fact probe is Linux-based, so a
  Windows host reports "not detected" or unknown where no equivalent probe exists.
- Log viewing is a tail with level and search filters. It does not follow a live file or rotate
  logs. Export writes a report archive; game dumps, ExeFS/RomFS content and executables are never
  exported, and saves require explicit consent.
- There is no crash reporter, telemetry uploader or automatic report submission.
- `nxrt.ini` and `launcher.json` are written conservatively: unknown keys and comments survive in
  INI files. Settings that require a game restart are reported, not applied live.
- Locale packs are data-only with English fallback. Not every hard-coded string is translated yet.
- The Linux AppImage bundles the launcher, a desktop entry, an icon, the shader harness with its
  generated manifest and the `runtime-native` source closure that Setup needs. The root `LICENSE`,
  `THIRD_PARTY_NOTICES.md`, the shader-harness licence texts and the runtime notices are included.
  Build trees and caches stay in the host launcher directories, so a mounted or extracted image
  can run Setup and Play.
- The Windows portable package bundles the launcher, package manifest, runtime-native source
  closure, prebuilt runtime DLL/import library/map sets, win-x64 harness, managed Python payload,
  pinned Zig toolchain and notices. Build trees and caches remain under the chosen install root
  and the launcher's host data directories.
- A host-toolchain Linux build imports the GLIBC symbols of its build host. The official AppImage is
  built against the configured `XC2_RELEASE_GLIBC` ceiling (2.35 by default); a Linux distribution
  below that ceiling or with a different libc needs a matching build. The Windows package uses PE
  binaries and does not carry the Linux GLIBC ceiling.
- The bundled Linux shader-harness runtime includes an event tracing provider that links
  `liblttng-ust.so.0`. Normal harness startup does not load that provider, so the library is
  optional in practice; the build compatibility check reports the dependency as a notice.
- The AppImage container hash varies with squashfs timestamps, so Linux image rebuilds are not
  byte-identical.
- No system installer, Flatpak manifest or Linux system package is produced; the Windows release
  is a portable ZIP.
