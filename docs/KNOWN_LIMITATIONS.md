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

- Setup needs a native Linux Python 3 at run time, and a native Linux ELF Zig for the Proton
  (Windows-target) link. A Windows `python.exe` or `zig.exe` beside the payload is rejected, not
  executed under Proton.
- The first managed Python environment is created with the host `python3` and needs network
  access to PyPI (or a populated pip cache) to install `capstone`, `lz4` and `zstandard`.
- Setup refuses to start with less than roughly 2 GiB free on the data and cache filesystems.
- No Python, Zig, Proton, UMU, game data or upstream payload is bundled. The user supplies a dump
  or `.nup` package; the repository never downloads or decrypts game data.
- The upstream setup engine performs ingest, lift and the Windows-target compilation. The
  launcher owns process order, cancellation, logging, manifests and the native Linux link.
- A package install (the upstream `.nup` payload) and a checkout install use different inputs.
  Updating a checkout is a manual source operation, not an in-app update.

## Native runtime and rendering

- The native Linux target is implemented for Xenoblade 2, Xenoblade 3 and Xenoblade 1 Definitive
  Edition. All three share the runtime; a windowed retail run is the remaining visual check for
  each title.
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
- `[nvn] front_face_mode` has a runtime default of `1`. Every title launch plan and the shader
  prefill explicitly export `NXRT_NVN_FRONT_FACE_MODE=2` (no flip). Do not confuse the two values.
- Xenoblade 3 caps its fixed internal scene at 1920x1080. Higher render-quality presets may
  therefore share the same internal resolution, even at a higher output resolution. The cap
  preserves the title's reconstruction pipeline.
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
- The managed-AppImage launcher-release channel is exposed on the Updates page: it can check,
  install and roll back a managed `.AppImage`. No production release index is configured, so the
  self-update path has no live endpoint to contact until an index is supplied, and an extracted or
  otherwise unmanaged executable receives manual instructions.
- Launcher releases are checksum-verified and staged with backup and rollback. The updater is
  covered with a simulated index; a live download requires a configured index and a public
  endpoint.
- Mods support ZIP and folder import, drag-and-drop, enable/disable, ordering, options, cheats,
  conflict reporting and per-mod folder opening. Import rejects traversal, absolute paths,
  duplicates and oversized entries, and a failed import does not leave a partial mod.
- Voice packs are data-only JSON or ZIP imports. There is no voice recording or editing UI.
- UNBURGER installation, update, rollback and removal are implemented. Installing or updating is
  refused while a game is running. Downloads can be cancelled between stages; cancellation may
  wait for the current download to finish because the HTTP client has no per-byte callback.
- The in-game effect of the UNBURGER translation requires a retail run. Archive structure, IPS
  compatibility, Build ID matching and transactional installation are covered for Xenoblade 2,
  Xenoblade 3 and Xenoblade 1 Definitive Edition.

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
- Only Linux x86_64 is targeted. There is no Windows, macOS, ARM or Steam Deck-specific build.
- The AppImage bundles the launcher, a desktop entry, an icon, the shader harness with its
  generated manifest and the `runtime-native` source closure that Setup needs. Build trees and
  caches stay under the XDG directories, so a mounted or extracted image can run Setup and Play.
- A host-toolchain build imports the GLIBC symbols of its build host. The official AppImage is
  built against the configured `XC2_RELEASE_GLIBC` ceiling; a distribution below that ceiling, or a
  different libc, needs a matching build. Broad portability is unverified.
- The AppImage container hash varies with squashfs timestamps, so byte-identical image rebuilds are
  not claimed.
- No installer, Flatpak manifest or system package is produced.
