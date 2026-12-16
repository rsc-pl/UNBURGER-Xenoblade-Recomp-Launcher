# Known limitations

The limits below are user-visible or affect what the software can do. A feature verified only
against synthetic fixtures or controlled processes is described that way.

## Play and the retail game

- Play is implemented. A retail game run on a fresh native build needs the player's own dump, a
  display and the recomp runtime. The argument, working-directory and environment contract is
  covered by tests on controlled processes. Retail gameplay is not part of the automated suite;
  exit codes, crash detection and in-game log content for a fresh build remain manual checks.
- The launcher enables Play only when an explicit install root, an available backend, the title
  executable and every readiness check pass. The checks include the link evidence, a current lift,
  compatible shader data and a clean mod state. An unfinished required step keeps Play disabled;
  compatible caches with optional pipeline prewarm or maintenance pending remain playable.
  A failed required check names the missing step. A pending launcher update
  does not block a run. The download and install services do refuse to run while a game is
  considered active.
- The GUI has no live "game is running" detector; the services' own session state is the gate.

## Setup

- Setup uses a native Linux Python 3.10 through 3.14 environment and a native Linux ELF Zig for
  the Proton (Windows-target) link. A Windows `python.exe` or `zig.exe` beside the payload is
  rejected, not executed under Proton. An upstream payload interpreter is accepted when present;
  otherwise the packaged launcher selects its verified bundled portable CPython 3.13.18 payload
  offline. A source build has no bundled payload, so it needs a compatible host interpreter on
  `PATH`, in a supported Homebrew prefix or named by `XC2_PYTHON`. A host with only a newer CPython
  ABI without validated wheels, such as 3.15 for lz4 4.4.5, fails with `PythonUnsupported`; the
  launcher does not change or replace the system Python.
- When no verified payload is usable, the managed venv needs network access to PyPI (or a populated
  pip cache) to install the pinned `capstone==5.0.9`, `lz4==4.4.5` and `zstandard==0.25.0` binary
  wheels. Only binary wheels are accepted, so no source build or `Python.h` headers are used. An
  explicit `XC2_PYTHON` override is authoritative and a changed override replaces a venv recorded
  from a different interpreter.
- Setup refuses to start with less than roughly 2 GiB free on the data and cache filesystems.
- The AppImage carries the managed Python payload. Zig, Proton, UMU, game data and the upstream
  setup payload are not bundled; the source tree requires a host Python 3. The user supplies a dump
  or `.nup` package; the repository never downloads or decrypts game data.
- The upstream setup engine performs ingest, lift and the Windows-target compilation. The
  launcher owns process order, cancellation, logging, manifests and the native Linux link.
- A package install (the upstream `.nup` payload) and a checkout install use different inputs.
  Updating a checkout is a manual source operation, not an in-app update.

## Native runtime and rendering

- The native Linux target is implemented for Xenoblade 2, Xenoblade 3, Xenoblade 1 Definitive
  Edition and Xenoblade X Definitive Edition. All four share the runtime; a windowed
  retail run is the remaining visual check for each title.
- Xenoblade 1 Definitive Edition has no `.ard` shader archive. Setup inventories the `.wishp`
  shader packs (and an `NDSR` `.pck` when present), translates the blocks the cache misses, and
  runs the bounded headless discovery for blocks that exist only at runtime. The per-model and
  per-map carriers can be added with `XC2_XB1_FULL_SHADER_CENSUS=1`, but they repeat the global
  set and make the first scan take minutes. A new scene can still compile shaders on demand. Its
  `main` image is the only module that differs from the Xenoblade 2 3.0.1 dump, and it installs no
  title-specific scene hooks yet.
- The native executable is a monolithic ELF built by `runtime-native/targets/<title>/native/` from
  the player's lifted C++. The build scripts and the `runtime-native` source closure they need are
  bundled in the AppImage, so a package install can link without a source checkout (see below).
- Shader coverage depends on the selected title's shader cache. Runtime-generated blocks are
  translated on demand; the static census does not contain every block a retail run can produce.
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
  render extent can exceed 1920x1080. When DLSS or FSR 3 is
  selected and the runtime recognises the title's 1080p-to-output compute pass, the temporal
  upscaler replaces that pass; otherwise the title's own spatial upscale remains. The
  `Lock render resolution` setting is the Xenoblade 2 dynamic-resolution lock and does not apply to
  Xenoblade X; its effective scene size is reported in the log.
- Rendering behaviour can differ by GPU and driver; no universal rendering claim is made.
- Native on-demand shader translation is verified for the native ELF path. Under Proton the game is
  a Windows PE and the installed harness is a Linux ELF, so the Proton plan disables on-demand
  translation and missing blocks are recorded under `work/missing` for Setup.
- The Vulkan validation layer is required for the graphics test suite. A run without it fails; it
  is not silently skipped.

## Proton and UMU

- Managed GE-Proton download, SHA-512 verification, transactional install, switching, rollback and
  removal are implemented and unit-tested with an injected transport. A real download and a real
  game launch through the managed runner are manual retail checks.
- Release selection accepts an exact single archive for the host architecture, permits one legacy
  unsuffixed archive as fallback, rejects two same-architecture archives as ambiguous and rejects
  a release that only publishes another architecture. The launcher itself supports x86_64 hosts.
- `umu-run` is a supported backend and its variables are explicit in the launch plan. In-game
  behaviour through UMU is unverified.
- Managed runners and Steam Proton are separate. The launcher does not modify Steam's own Proton
  installations, and it does not silently fall back to Steam when a managed runner is missing.
- Each install has its own Wine prefix under `<install>/compatdata/pfx`; a legacy
  `<install>/prefix` is copied once and kept as a backup. The first real Proton/UMU run
  initialises the registry.

## Updates, mods, voice and UNBURGER

- Setup verifies the installed payload's identity. It installs the pinned upstream package into
  `<install>/app` when the payload is missing, incomplete, an older supported release or unknown,
  and reuses a verified current payload. A development checkout is updated with its own source
  tools, not from the GUI.
- The managed-AppImage launcher-release channel is exposed on the Updates page and the Overview
  page: it checks GitHub Releases at startup and on request, and can install or roll back a
  managed `.AppImage`. An extracted, development or otherwise unmanaged executable cannot be
  replaced in place and receives the official release download link instead.
- Launcher releases are checksum-verified and staged with backup and rollback. Discovery accepts a
  release only when its compatible AppImage asset advertises a valid SHA-256 digest; a missing or
  invalid digest is not offered for automatic installation. Discovery uses the unauthenticated
  GitHub API, so a rate limit or network failure leaves the installed launcher unchanged and the
  Updates page shows the error. The updater's discovery, filtering, install, rollback and recovery
  paths are covered with synthetic release metadata; the first real update is the live end-to-end
  check.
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
- The in-game effect of the UNBURGER translation requires a retail run. Archive structure, IPS
  compatibility, Build ID matching and transactional installation are covered for Xenoblade 2,
  Xenoblade 3, Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition.

## Diagnostics, configuration and packaging

- Diagnostics is read-only and starts no process. It reads known paths and system facts; unusual
  layouts yield "unknown", not an invented value.
- Log viewing is a tail with level and search filters. It does not follow a live file or rotate
  logs. Export writes a report archive; game dumps, ExeFS/RomFS content and executables are never
  exported, and saves require explicit consent.
- There is no crash reporter, telemetry uploader or automatic report submission.
- `nxrt.ini` and `launcher.json` are written conservatively: unknown keys and comments survive.
  Settings that require a game restart are reported, not applied live.
- Locale packs are data-only with English fallback. Not every hard-coded string is translated yet.
- Linux x86_64 is the supported release target. Native Windows x64 platform support is under
  development; full Windows Setup, distribution packaging and gameplay are not release-validated.
  There is no macOS, ARM or Steam Deck-specific build.
- The AppImage bundles the launcher, a desktop entry, an icon, the shader harness with its
  generated manifest and the `runtime-native` source closure that Setup needs. The root `LICENSE`,
  `THIRD_PARTY_NOTICES.md`, the shader-harness licence texts and the runtime notices are included.
  Build trees and caches stay under the XDG directories, so a mounted or extracted image can run
  Setup and Play.
- A host-toolchain build imports the GLIBC symbols of its build host. The official AppImage is
  built against the configured `XC2_RELEASE_GLIBC` ceiling (2.35 by default); a distribution below
  that ceiling, or a different libc, needs a matching build. Broad portability is unverified.
- The bundled .NET shader-harness runtime includes an event tracing provider that links
  `liblttng-ust.so.0`. Normal harness startup does not load that provider, so the library is
  optional in practice; the build compatibility check reports the dependency as a notice.
- The AppImage container hash varies with squashfs timestamps, so byte-identical image rebuilds are
  not claimed.
- No installer, Flatpak manifest or system package is produced.
