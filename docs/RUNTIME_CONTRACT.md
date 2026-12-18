# Runtime contract

This page defines the contract between Setup, execution and readiness. It is written for a
maintainer adding a backend, changing a setup step or touching the Play decision. The launcher is
not the game, the recompiler or an emulator: it never ships, downloads or decrypts game data. All
runtime paths are inside the player's install root. Outside it, the launcher writes only its own
configuration, data, cache, state and log roots; [`PORTABILITY.md`](PORTABILITY.md) records the
host directory roles.

## Execution

### One trait, one plan

`ExecutionBackend` (`launcher-core/src/backend/mod.rs`) exposes:

```rust
fn capability(&self, target: &LaunchTarget) -> CapabilityReport;
fn plan(&self, target: &LaunchTarget, request: &LaunchRequest) -> Result<LaunchPlan, BackendError>;
fn prepare(&self, target: &LaunchTarget) -> Result<Option<PrefixLayoutState>, BackendError>;
```

Planning is side-effect free. `plan` reads facts and returns a `LaunchPlan` with one `program`,
already-split `args`, `cwd`, `env` and `env_remove`. There is no shell string and no `sh -c`.
Process construction lives in launcher core services; the GUI constructs no process. `prepare`
creates the selected backend's per-install state immediately before the first spawn.

`ProtonBackend::discover` resolves the runner once and caches the words. A rescan re-runs
discovery, so a runner installed by Setup becomes visible without a restart.

### Program and arguments

Proton package mode appends to the runner words:

```text
xc2_boot.exe --exefs <effective-exefs> --link host --gfx window --log <logs>/play-<stamp>.log
```

Proton checkout mode runs the developer launch script with `-60`, or `-30` when the present
interval is 30 Hz. The script is the only accepted checkout entry point.

The native Linux backends use their own plans, described in
[`LAUNCH_CONTRACT.md`](LAUNCH_CONTRACT.md). Xenoblade 2 runs `<install>/xc2_boot` from
`work/native` with literal `exefs\<module>` links. Xenoblade 3 runs `<install>/xc3_boot` from the
install root with an absolute effective ExeFS. Xenoblade 1 Definitive Edition runs
`<install>/xc1_boot` from the install root with absolute `build/exefs-patched`, and Xenoblade X
Definitive Edition runs `<install>/xcx_boot` from the install root with absolute
`build/exefs-patched`. The native Windows backend runs `<install>/<title>_boot.exe` from the
install root with an absolute effective ExeFS and the same argument shape; its per-title runtime
DLL stays beside the executable.

### Working directory and prefix

For the Proton backend, `cwd` is `target.run_dir`, the install root in package mode, so the engine
resolves relative ini paths (`nxrt.ini`, `launch.env`, `upscalers/`, `fonts/`) against it. The
launcher never launches from the process working directory. The native Xenoblade 2 backend uses
`work/native` as its working directory because its boot opens literal `exefs\<module>` links; the
other native Linux backends and the native Windows backend run from the install root.

The Proton default Wine prefix is `<install>/compatdata/pfx`; Steam-compatible data lives in
`<install>/compatdata`. An advanced `XC2_WINE_PREFIX` override is honoured only when it is
absolute. `ProtonBackend::prepare` creates the layout for the selected runner, never deletes an
existing prefix and never writes a prefix outside the installation. Native Linux and native
Windows create no Wine prefix: their state roots are `<install>/work/native/state` and
`<install>/work/native-windows/state`.

### Environment

Child processes inherit the launcher environment. The launch plan removes the variables listed in
`env_remove` and applies its runtime assignments and explicit overrides on top; it does not clear
the environment. The plan sets at least `NXRT_LOG`, `NXRT_INI`, `NXRT_SYSTEM_LANGUAGE` (when set),
`NXRT_XC2_FPS`, `NXRT_NVN_PRESENT_INTERVAL_HZ`, `NXRT_FS_ROMFS`, `NXRT_FS_SAVE_DIR`,
`NXRT_NVN_SHADER_CACHE`, `NXRT_NVN_DUMP_MISSING` and `NXRT_LAUNCHER_DIR`, and sets `NXRT_AOC_DIR`
when the title's add-on root exists.

For the Proton plan, shared runtime values are set first, including
`NXRT_NVN_ONDEMAND=0` and safe mode when requested. `launch.env` is merged next, then runner-owned
variables from the compatibility selection, then explicit request overrides; later entries
replace earlier ones. In safe mode `NXRT_FS_MODS=__safe_mode_no_mods__` disables RomFS mods and
runtime cheats without editing `nxrt.ini`; already-compiled ExeFS patches still apply.

Outside safe mode the native plans set `NXRT_FS_MODS` to the absolute `<install>/mods`. The runtime
resolves a relative `[fs] mods` (default `mods`) against the process cwd. The Proton plan runs from
the install root, where the default already names `<install>/mods`; the native Xenoblade 2 plan
runs from `work/native`, where it would name `work/native/mods` and skip every mod. Both plans
therefore resolve the same shared folder.

The native plans filter Proton, Wine, UMU and `STEAM_COMPAT_*` variables and `XC2_SHADER_HARNESS`
from the environment they construct. The native Windows plan also removes `LD_LIBRARY_PATH` and
`LD_PRELOAD` from the inherited environment and filters `LD_AUDIT` from the plan map.

### Patched ExeFS rule

One rule, `backend::effective_exefs`:

```text
patched iff <install>/build/exefs-patched/m3_state.json exists
          and its active field is true or absent
          and <install>/build/exefs-patched/main exists
otherwise the configured vanilla <install>/exefs
```

A state with `active: false`, a missing state file or an incomplete staging tree selects the
vanilla tree. Setup and readiness reject a malformed state document rather than guessing. Backends that pass an ExeFS directory receive the selected tree's path as `--exefs`; native
Xenoblade 2 instead resolves the selected tree through its `work/native/exefs/<module>` links. This
keeps a translation mod's patched `main` and module patches consistent with what lift linked.

### Selection and single ownership

Execution requires an explicitly chosen install root (`XC2_INSTALL_ROOT`, a folder picker or the
saved launcher configuration). The process working directory is never used as an implicit install
root. `PlaySession::start` rejects a missing root, missing artifact, unavailable backend, double
launch and invalid plan before spawning.

Setup, recompile and Play each take ownership of the installation for their duration. A second
operation is refused with the holder's name instead of racing the first. The GUI never constructs a
process; it asks `app_service` and polls the snapshot.

## Build

### Steps and scopes

Package: `doctor → ingest → [translation] → lift → link → shaders → done`.
Checkout: `doctor → sources → runtime → ingest → [translation] → lift → link → done`.

`translation` is not an upstream step; it runs the provider's pre-lift IPS patch so lift compiles
the patched ExeFS. On Linux package and checkout Setup, `bootstrap` is prepended when a payload
source is configured and `<install>/app` is missing, incomplete, a supported older release or an
unknown payload. Native Windows Setup provisions its own managed payload from the portable
package and does not run the bootstrap step. A verified current payload is reused; an explicit development checkout is not
replaced. Shared game data (`exefs/`, `romfs/`, `game/`) is not rewritten by a payload or platform
update; each target keeps its own executable, manifest, build directory and work state. The import
planner reuses a step only when its artifact and recorded identity are current.

Bootstrap downloads or accepts the pinned upstream package, verifies its SHA-256 and extracts it
into `work/updates/`, then switches the validated `app-new` tree into `app/`. The previous tree
stays under `work/updates/previous/` for recovery, and a failed identity check restores it. A
recognised flat package is adopted into `app/` first; a verified current payload is reused without
downloading it again. Only `app/` and `work/updates/` are written: `exefs/`, `romfs/`, `nup_dump/`,
`game/`, `mods/`, `save/` and the player's `.nup` file are untouched. A development checkout is
never replaced by a package download.

### Adapter pin

The native Linux link is an internal adapter over the pinned upstream `xc2_setup.py`, not a Rust
rewrite of the compiler. `native_link::native_link_pin()` records `adapter_version: 7`; the exact
base, diff, intermediate and result hashes are in
[`UPSTREAM_COMPATIBILITY.md`](UPSTREAM_COMPATIBILITY.md). The adapter applies its embedded patch
stack to a generated copy, verifies every stage and refuses to run when the base does not match.
It lives outside the replaceable upstream tree, so an update is reported as `AdapterIncompatible`
rather than silently overwriting it.

### Linux managed Python, Zig and shader harness

The release package ships a Windows embedded `python.exe`, which a native Linux host must not
execute. An explicit `XC2_PYTHON` override is authoritative: a missing, non-ELF or unsupported
path is reported rather than replaced, bundled payload interpreters are not used, and a venv
recorded from another interpreter is replaced. Otherwise the launcher next verifies an upstream
payload interpreter at `tools/python/bin/python3`: its path must stay inside the verified payload,
its ELF must match the host architecture, its CPython ABI must be 3.11 through 3.14, its GLIBC
requirement must not exceed 2.35, its PSF and bundled-tool licence files must exist, and its
imports must pass. A verified payload interpreter is reused in place with its own site-packages
and needs no venv or network.

When the upstream payload carries no Linux interpreter, the launcher verifies the bundled managed
Python payload beside its resources (`python-payload/` under
`<exe_dir>/../share/xenoblade-launcher/`). Its deterministic `manifest.json` is pinned by SHA-256
and lists every file with size and SHA-256, the CPython 3.13.18 version and
`cpython-313-x86_64-linux-gnu` SOABI, the five pinned binary wheel releases (capstone, lz4,
zstandard, Pillow and NumPy), the `nxrecomp` and `games/` files, all licence texts and the
dependency provenance file. The verifier rejects a changed manifest, unlisted files or
symlinks, a path escape, a wrong host machine or ABI, a GLIBC requirement above 2.35, missing
licence notices, a non-executable interpreter, and failing imports. The payload carries no
`Python.h`, bytecode or pip and is used in place offline without a venv, pip or network; the
launcher does not copy it into a separate cache.

Otherwise the launcher selects a native CPython 3.11 through 3.14 host interpreter, checking
version, 64-bit host architecture, SOABI and venv/ensurepip support, and tries a compatible
alternative on `PATH` or in a validated Homebrew prefix when the first candidate is unsupported.
The managed venv at `<install>/work/python-venv` is created with `-E -s`; pip installs only the
pinned `capstone==5.0.9`, `lz4==4.4.5`, `zstandard==0.25.0`, `pillow==12.3.0` and
`numpy==2.3.5` binary wheels (`--only-binary=:all:`, `--no-deps`) without `sudo` or system
site-packages, exposes the payload's pure-Python `nxrecomp` package and its sibling `games/`
directory, and validates `import capstone, lz4.block, zstandard, nxrecomp, PIL, numpy` before
the doctor proceeds. A replacement is staged and published only after validation; the previous
venv is restored on failure. The resolved interpreter is exported as `XC2_PYTHON` to package-mode
engines. Checkout keeps the host interpreter.

Link requires a native Linux ELF `zig`. A PE `zig.exe` under Proton or Wine is not a fallback; it is
reported as `MissingZig` with the rejected path. Zig still targets `x86_64-windows-gnu` for the
Proton target, so that package output remains `xc2_boot.exe`; the native ELF target links an ELF
with the title build script and the host C++ toolchain.

The Linux shader translator is a self-contained `linux-x64` publish staged beside the launcher or
named by `XC2_SHADER_HARNESS_ARTIFACT` / `XC2_SHADER_HARNESS`. The package's Windows
`spirv_harness.exe` is never executed directly on Linux. Prefill and precompile are wrapped with
the explicit Proton runner (`XC2_PROTON_RUNNER`), so the PE only runs under the player's chosen
Proton backend. A missing harness fails the shader preflight with the pinned identity and a
provision plan.

### Native Windows provisioning

Native Windows Setup does not use the Linux tool status or a host Python. It locates the portable
package beside the launcher through `manifest.json` and `share/python-payload` (or
`XC2_WINDOWS_PACKAGE_ROOT` for a diagnostic run). The package supplies the managed CPython 3.13.18
payload, pinned Zig 0.17.0 toolchain, win-x64 shader harness, per-title runtime DLL, import library
and map, and the `runtime-native` source closure. Setup verifies the package manifest, archive
sizes and SHA-256 hashes, the managed payload manifest and tree digest, the harness manifest, and
the runtime DLL PE32+ x86-64 identity, and reports missing required exports. It extracts the
payload and toolchain into `<install>/app` and `work/native-windows/tools`, installs the harness under
`work/native-windows/harness`, stages the runtime surface and links the PE executable against the
per-title import library with the packaged `zig.exe`. It runs the packaged `python.exe` for lift
and shader scripts directly on the Windows host. The full step contract is in
[`SETUP_PIPELINE.md`](SETUP_PIPELINE.md).

### Manifest and link evidence

A completed native build records a non-empty `lift` object and a non-empty `link` value in its
target's manifest:

```json
{ "lift": { "main": "<hash>" }, "link": "<sha256>" }
```

The Proton target writes `<install>/build/install-manifest.json`; its `link` is the SHA-256 string
from `link_inputs_hash()` (or a legacy non-empty object). The native Linux target writes
`<install>/build/native/install-manifest.json` with a string `link`, the artifact size and SHA-256,
the native ABI record, compiler identity and runtime closure. The native Windows target writes
`<install>/build/native-windows/install-manifest.json` with the PE artifact identity, runtime DLL
and import library hashes, ABI exports, lift record and package identity; it must also agree with
the shared `build/install-manifest.json` lift, link and embedded native manifest. The manifests are
independent: a link for one target never satisfies another target's capability check or overwrites
its evidence.

Lift reuse is identity-based. `lift_is_reusable` requires the `lift` entry and every expected
module's `build/lift/<module>/module_<module>.cpp`; it is only the baseline existence check for the
upstream engine. Native Linux readiness additionally requires the title's current-lift predicate:
`native_lift_current` for Xenoblade 2, and `xb3_lift_current`, `xb1_lift_current` or
`xcx_lift_current` for the other titles against the effective ExeFS, site lists and installed
lifter. Native Windows `lift_complete` requires the expected module files, the recomputed lift
against the effective ExeFS, sites and installed lifter (including the Xenoblade X lifter
correction) and the discoverable package identity. On native Linux, generated sources are
authenticated by their lifter provenance records; unverified legacy generated output is re-derived
while its previous bytes are preserved under `work/native/recovery/`. A payload migration, changed
site list, changed ExeFS input or new patch therefore forces a relift or re-link even when old
module files are still present.

Readiness requires the selected backend's link evidence and the executable it belongs to. The
native Linux and native Windows manifests' artifact blocks must match the executable's size and
SHA-256; the Proton manifest's non-empty `link` hash is evidence only while the configured
executable exists. After a verified link, Setup promotes `build/m3_pending.json` to
`build/m3_applied.json` and clears `[mods] pending_rebuild`; a reused verified link does the same.
Refresh and readiness only read.

Shader translations are maintained by identity. The stamp records the archive identity, the
harness translator source identity (or a legacy executable identity for a manifest-less ELF) and
the translation script digest. A changed translator source or script set invalidates the
translated cache and Setup retranslates it; an archive change reuses blocks whose code hash is
still present and refreshes what is missing. Setup audits translated blocks against the
deterministic census for Xenoblade 3, removes stage-mismatched or implausible translations,
prunes their `results.tsv` rows and removes program records that name an unusable shader, and
repairs conflicting control records from the census. On native Windows, a changed package
shader-harness identity, script digest or shader repair-policy schema runs the shaders step once to
repair the cache and records the new identity for reuse. Rebuild Shader Cache discards the
translated cache and preparation on request. A normal prefill never deletes a usable `.spv` or
prefill pack.

## Platform boundaries

| Concern | Linux x86_64 | Windows x64 |
|---|---|---|
| Native executable | ELF `<install>/<title>_boot`; optional Proton package `xc2_boot.exe` for Xenoblade 2 | PE32+ x86-64 `<install>/<title>_boot.exe` beside `<prefix>_rt.dll` |
| Manifest | `build/native/install-manifest.json`; Proton `build/install-manifest.json` | `build/native-windows/install-manifest.json`, agreeing with shared `build/install-manifest.json` |
| Work, logs and missing shaders | `work/native/{logs,missing}`; Proton `work/logs` and `work/missing` | `work/native-windows/{logs,missing,obj,harness}` |
| State and prefix | `work/native/state`; Proton per-install `<install>/compatdata/pfx` | `work/native-windows/state`; no Wine prefix |
| Shader cache | shared `<install>/shader_cache/spirv` | shared `<install>/shader_cache/spirv` |
| Setup tools | managed Linux Python payload or host Python and venv; native ELF Zig for the Proton link; linux-x64 harness | packaged managed CPython 3.13.18, pinned Zig 0.17.0, win-x64 harness and per-title runtime DLL/import library |
| Execution default | native ELF for all four titles; Proton is an explicit route for Xenoblade 2 | native PE for all four titles |

The platform layer owns the SDL queue. `pump_events()` runs on the window thread and refreshes the
focus, pointer and key snapshot; the boot's Win32-shaped input calls only read that snapshot and
never pump. On POSIX, `native_hwnd()` is the SDL window as a stable non-null token, so
`own && GetForegroundWindow() == own` reduces to "the window has input focus".

Play mode captures the pointer in relative mode while the window is focused and no menu or
on-screen keyboard owns it, and it releases the pointer on focus loss. A title without a
frame-update hook is serviced by the play-mode input service, which also turns the relative
movement into right-stick camera input. The camera normalises to the measured present period and
keeps the same smoothing as the Xenoblade 2 boot.

Three execution backends are selected explicitly in the launcher: `Proton` runs the Windows PE
through Proton/UMU on Linux for Xenoblade 2, `NativeLinux` runs the native ELF built by
`runtime-native/targets/<title>/native/`, and `NativeWindows` runs the native PE with its title
DLL. A fresh profile defaults to `NativeLinux` on Linux and `NativeWindows` on Windows for all four
titles; Xenoblade 2 also accepts an explicit Proton choice on Linux. The targets reuse the same
dump, patched ExeFS, shader cache, mods and saves; each target keeps its own executable, manifest,
logs and state root, and changing the backend choice does not change the installation. Shared game
input does not make platform artifacts interchangeable: Setup, readiness and Play validate the
selected target's own manifest, lift identity and executable.

## Reusable artifacts

| Artifact | Reuse and invalidation rule |
|---|---|
| `build/lift/` | Lift reuse checks lifter provenance and the recorded lift identity. A module is reused only when its recorded inputs match the current effective ExeFS, site list and lifter; a changed module or lifter invalidates the affected lift, and unverified legacy output is re-derived with previous bytes preserved in recovery. Native Windows also requires the discoverable package identity. |
| `work/native/obj/`, `work/native-windows/obj/` | Compiled objects are reused only when their recorded source, header dependency, compiler, define and partition identities match the current build. A changed object input recompiles that object; a changed compiler or runtime closure forces a relink. |
| `build/exefs-patched/` | Selected only when `m3_state.json` records an active patch set and `main` exists; otherwise the vanilla `exefs/` tree is the lift and launch input. |
| `shader_cache/spirv/` | Shared by all targets and keyed by block code hash. Translator source, script or stamp-schema changes invalidate the translated cache; archive changes refresh missing blocks; census audit and repair remove invalid translations and programs; native Windows runs a one-time repair when its repair-policy schema changes. Rebuild Shader Cache discards it on request. |
| `work/adapters/` | Pinned adapter stack selected by upstream engine hash; excluded from package replacement. |
| `work/python-venv/` | Linux only; reused across runs when its interpreter marker and imports succeed, and replaced transactionally when the interpreter changes. A failed replacement leaves the previous tree in place. |
| launcher `python-payload/` | Linux managed payload verified in place against its pinned manifest and per-file SHA-256 records; never copied to a cache or modified. |
| native Windows `app/` | Managed CPython payload verified against the package manifest and tree digest; reused only while that identity matches, otherwise replaced from the package archive. |
| `app/` upstream payload | A verified current payload is reused; normal Linux Setup migrates a missing, incomplete, supported older or unknown payload through a staged switch and keeps the previous tree for recovery. |
| `game/`, `mods/`, `voice_subtitles/`, `save/`, `nxrt.ini` | Player data. Setup ingest and build steps do not rewrite the source dump or saves; explicit user actions change mods, voice packs, translations and settings. |

A package or payload update replaces only the package `app/` tree, the affected platform
artifacts and its manifest. Setup writes build artifacts and does not move or delete the source
dump, saves or unrelated player data.

## Readiness

### One authoritative value

`App::readiness` is an `InstallationReadiness`: an ordered list of checks plus cached summary facts
(backend label, selected Proton version, DLC presence, stale flag). Every Play control derives from
`App::play_availability()`, which derives only from `App::readiness` plus the live running state.
The widget layer never probes the filesystem.

Checks, in contract order:

| id | Passes when |
|---|---|
| `consent` | an install root was explicitly chosen and the install state is ready |
| `game` | the selected title has a launcher runtime |
| `backend` | the selected `ExecutionBackend::capability` reports available |
| `executable` | the selected target's package executable or checkout script exists |
| `manifest` | the selected target's link record is present and the executable exists; native Linux and native Windows manifests must also match the executable's size and SHA-256, and the native Windows manifest must agree with the shared manifest and discoverable package identity |
| `lift` | Proton: the `lift` entry and every expected module source exist. Native Linux and native Windows: every module source exists and the selected title's lift records match the effective ExeFS, sites and lifter; native Windows also checks package identity |
| `prefill` | Proton: `shader_cache/spirv` has at least one entry. Native Linux and native Windows: `.spv` files, `results.tsv` and `build/prefilled` are complete, and the preparation is current, has only grown, or did not finish while the translated cache did (see below); native Windows also checks the package shader identity |
| `rebuild` | no mod output is pending a relink |

Absence of DLC never blocks Play; it is informational on the Overview page.

### Preparation growth and maintenance

The native shader preparation records its inputs in `prepare.signature.json` and its device and
cache identity in `prepare.state`. The key file names both graphics pipelines (parts, stream-out and
no-fragment records) and compute pipelines; the preparation and the runtime prewarm cover both. A
Play session appends shader programs and pipeline keys, and the runtime rewrites `prepare.state`
for the same GPU, driver and pipeline cache. That growth does not block Play: the next launch
prepares only when the appended records add a program or raster state the preparation did not
cover. A change to the executable, the translator salt, the key path, the GPU, the driver, the
pipeline-cache UUID, the preparation scheme or the removal of `programs.bin`, `pipeline_keys.bin` or
`pipeline_cache.bin` is an incompatibility: Setup prepares again, and Play waits for the
preparation the current executable needs. On native Windows the recorded runtime DLL hash is part
of the preparation inputs.

The pipeline prewarm itself is optional. When it exits non-zero or exceeds its 300 s bound, the
launcher records the attempt (`prepare.failure.json`) and reports the installation as translated
with the prewarm pending. That state is playable: `auto_prepare` performs the same pass on launch.
A changed input opens a new attempt, a successful pass clears the record, and Rebuild Shader Cache
discards it with the rest of the cache.

Setup and resume re-run the shaders step while any runtime-discovered translation work is pending,
so a resume drains the queue instead of leaving it for the next launch. The step is complete when
the translated cache is complete; a pending prewarm does not force it to run again.

When a check fails, Overview and the footer offer one direct action derived from that check, and the
Actions card carries the same action id:

| Failed check | Action | Runs |
|---|---|---|
| `prefill` | Rebuild Shader Cache | discards the translated shader cache and its preparation, then translates from the archive; ingest, the ExeFS/voice translation, lift, link and the executable are reused |
| `rebuild` | Rebuild Game | the link step, then the shaders step only if the new executable invalidated the preparation; the lift and translated cache are kept |
| `executable`, `manifest`, `lift` | Resume Setup | only steps whose artifacts are missing or no longer current |

The action with the most upstream effect is offered when several checks fail (resume, then relink,
then shader-only), because a relink rewrites the executable and invalidates the old preparation.
Rebuild Shader Cache is the one destructive action: it removes the translation and preparation
artifacts only, after the player chooses it, so an older or broken cache can be replaced wholesale.

### When it is recomputed

The decision is recomputed only when the installation can have changed:

| Trigger | Effect |
|---|---|
| explicit Refresh | full rescan: config, request, compatibility, backend, Proton, mods, readiness |
| Setup complete | same full rescan |
| Recompile complete | same full rescan |
| Play end | readiness probe, because a run can create saves and logs |
| settings save with `rebuild_required` | marks the `rebuild` check stale; other facts survive |
| settings save without `rebuild_required` | recomputes readiness; must not disable Play |

A failed or cancelled Setup recomputes readiness from the current artifacts instead of restoring the
value captured when the run started, so a half-written tree is never presented as ready and a step
that did finish is still shown as reusable. `rescan_for_root` rebuilds install-derived state from the
install root and reuses the session's XDG roots. Production re-discovers the managed runner; a locked
test backend is preserved so the contract is testable hermetically. `App::new` and every rescan run
the same `refresh_derived_state` sequence, so a restart and an explicit Refresh cannot disagree.
Refresh is read-only: it never rewrites the install manifest and never promotes `m3_pending.json`.

A Setup run reports `Complete` only after `missing_mandatory_artifact` re-checks every mandatory
step artifact (ingest, optional translation, lift, link, shaders, done). A successful child exit or
a `status.json` row is not proof. After `Complete` the GUI re-runs readiness and shows an error
naming the failing check instead of claiming success.

### Failure modes that stay visible

- missing executable: the `executable` check names the path
- missing or partial manifest: the `manifest` check names the file, and a `link` without its
  artifact is never shown as pass
- incomplete lift: the `lift` check names `build/lift`
- incomplete shader work: the `prefill` check names the missing native piece or the empty cache;
  runtime growth for the same device is reported as preparation Play performs on demand, not as a
  failure
- pending mod rebuild: the `rebuild` check says to run Setup before Play
- unavailable runner: the `backend` check carries the capability reason

The status line and tooltip show the first failed check. Play is disabled with that reason, not a
generic "not available".

## Verification

- Execution and plan: `cargo test -p launcher-core backend`.
- Play service: `cargo test -p launcher-core play`.
- Setup, adapter and venv: `cargo test -p launcher-core setup`.
- Platform parity and Windows contracts: `cargo test -p launcher-core --test platform_parity_audit`,
  `cargo test -p launcher-core --test platform_windows` and
  `cargo test -p launcher-core --test windows_update_invalidation`.
- GUI readiness and state machine: `cargo test -p launcher-gui --test readiness`.
- Maintenance actions and restored input: `cargo test -p launcher-gui --test maintenance`.
- Execution-mode defaults and Windows package readiness:
  `cargo test -p launcher-gui --test execution_mode_default` and
  `cargo test -p launcher-gui --test windows_package_readiness`.
- Boundary: `cargo test -p launcher-gui --test no_process`.

The full maintained sequence is in [`TESTING.md`](TESTING.md).
