# Runtime contract

This page defines the contract between Setup, execution and readiness. It is written for a
maintainer adding a backend, changing a setup step or touching the Play decision. The launcher is
not the game, the recompiler or an emulator: it never ships, downloads or decrypts game data. All
runtime paths are inside the player's install root; the only writes outside it are the launcher's
own XDG configuration and the managed runner cache.

## Execution

### One trait, one plan

`ExecutionBackend` (`launcher-core/src/backend/mod.rs`) exposes:

```rust
fn capability(&self, target: &LaunchTarget) -> CapabilityReport;
fn plan(&self, target: &LaunchTarget, request: &LaunchRequest) -> Result<LaunchPlan, BackendError>;
fn prepare(&self, target: &LaunchTarget) -> Result<Option<PrefixLayoutState>, BackendError>;
```

Planning is side-effect free. `ProtonBackend::plan` reads facts and returns a `LaunchPlan` with one
`program`, already-split `args`, `cwd`, `env` and `env_remove`. There is no shell string and no
`sh -c`. Process construction happens only in `launcher-core::app_service::play`.

`ProtonBackend::discover` resolves the runner once and caches the words. A rescan re-runs
discovery, so a runner installed by Setup becomes visible without a restart.

### Program and arguments

Package mode appends to the runner words:

```text
xc2_boot.exe --exefs <effective-exefs> --link host --gfx window --log <logs>/play-<stamp>.log
```

Checkout mode runs the developer launch script with `-60`, or `-30` when the present interval is
30 Hz. The script is the only accepted checkout entry point.

The native backends use their own plans, described in [`LAUNCH_CONTRACT.md`](LAUNCH_CONTRACT.md).
Xenoblade 2 runs `<install>/xc2_boot` from `work/native` with the literal `exefs\<module>` shims;
Xenoblade 3 runs `<install>/xc3_boot` from the install root with an absolute
`--exefs build/exefs-patched`; Xenoblade 1 Definitive Edition runs `<install>/xc1_boot` the same way
from the install root, and Xenoblade X Definitive Edition runs `<install>/xcx_boot` from
the install root with an absolute `--exefs build/exefs-patched`.

### Working directory and prefix

`cwd` is `target.run_dir`, the install root in package mode, so the engine resolves relative ini
paths (`nxrt.ini`, `launch.env`, `upscalers/`, `fonts/`) against it. The launcher never launches
from the process working directory. The native XB2 backend is the explicit exception described in
the launch contract.

The default Wine prefix is `<install>/compatdata/pfx`; Steam-compatible data lives in
`<install>/compatdata`. An advanced `XC2_WINE_PREFIX` override is honoured only when it is
absolute. `ProtonBackend::prepare` creates the layout for the selected runner, never deletes an
existing prefix and never writes a prefix outside the installation.

### Environment

The plan sets at least `NXRT_LOG`, `NXRT_INI`, `NXRT_SYSTEM_LANGUAGE` (when set),
`NXRT_XC2_FPS`, `NXRT_NVN_PRESENT_INTERVAL_HZ`, `NXRT_FS_ROMFS`, `NXRT_FS_SAVE_DIR`,
`NXRT_NVN_SHADER_CACHE`, `NXRT_NVN_DUMP_MISSING`, `NXRT_LAUNCHER_DIR` and, when the DLC directory
exists, `NXRT_AOC_DIR`.

Runner-owned variables (`PROTONPATH`, `GAMEID`, `WINEPREFIX`, `STEAM_COMPAT_*`) come from the
selection and are merged before the request overrides. `launch.env` is merged next; request
`extra_env` wins last. In safe mode `NXRT_FS_MODS=__safe_mode_no_mods__` disables RomFS mods and
runtime cheats without editing `nxrt.ini`; already-compiled ExeFS patches still apply.

Outside safe mode the native plans set `NXRT_FS_MODS` to the absolute `<install>/mods`. The runtime
resolves a relative `[fs] mods` (default `mods`) against the process cwd. The Proton plan runs from
the install root, where the default already names `<install>/mods`; the native XB2 plan runs from
`work/native`, where it would name `work/native/mods` and skip every mod. Both plans therefore
resolve the same shared folder.

### Patched ExeFS rule

One rule, `backend::effective_exefs`:

```text
patched iff <install>/build/exefs-patched/m3_state.json exists
          and <install>/build/exefs-patched/main exists
otherwise the configured vanilla <install>/exefs
```

When the patched tree is selected its path is passed as `--exefs`. This keeps the translation
mod's patched `main` and module patches consistent with what lift linked.

### Consent and single ownership

Execution requires an explicit install root (`XC2_INSTALL_ROOT`, a folder picker or the saved
launcher configuration). The process working directory is never consent. `PlaySession::start`
rejects a missing root, missing artifact, unavailable backend and invalid plan before spawning.

Setup, recompile and Play each take ownership of the installation for their duration. A second
operation is refused with the holder's name instead of racing the first. The GUI never constructs a
process; it asks `app_service` and polls the snapshot.

## Build

### Steps and scopes

Package: `doctor → ingest → [translation] → lift → link → shaders → done`.
Checkout: `doctor → sources → runtime → ingest → [translation] → lift → link → done`.

`translation` is not an upstream step; it runs the provider's pre-lift IPS patch so lift compiles
the patched ExeFS. `bootstrap` is prepended when `<install>/app` is missing, incomplete, a
supported older release or an unknown payload. Shared game data (`exefs/`, `romfs/`) is not
rewritten by a platform update; platform artifacts (`build/`, the executable, shader cache) are.
The import planner reuses a step only when its artifact and manifest entry are current.

Bootstrap downloads or accepts the pinned upstream package, verifies its SHA-256 and extracts it
into `work/updates/`, then switches the validated `app-new` tree into `app/`. The previous tree
stays under `work/updates/previous/` for recovery, and a failed identity check restores it. A
recognised flat package is adopted into `app/` first; a verified current payload is reused without
downloading it again. Only `app/` and `work/updates/` are written: `exefs/`, `romfs/`, `nup_dump/`,
`game/`, `mods/` and the player's `.nup` file are untouched. A development checkout is never
replaced by a package download.

### Adapter pin

The native Linux link is an internal adapter over the pinned upstream `xc2_setup.py`, not a Rust
rewrite of the compiler. `native_link::native_link_pin()` records `adapter_version: 7`; the exact
base, diff, intermediate and result hashes are in
[`UPSTREAM_COMPATIBILITY.md`](UPSTREAM_COMPATIBILITY.md). The adapter applies the embedded diff to
a generated copy, verifies the result and refuses to run when the base does not match. It lives
outside the replaceable upstream tree, so an update is reported as `AdapterIncompatible` rather
than silently overwriting it.

### Managed Python and Zig

The release package ships a Windows embedded `python.exe`, which a native Linux host must not
execute. An explicit `XC2_PYTHON` override is authoritative: a missing, non-ELF or unsupported
path is reported rather than replaced, bundled payload interpreters are not used, and a venv
recorded from another interpreter is replaced. Otherwise the launcher next verifies an upstream
payload interpreter at `tools/python/bin/python3`: its path must stay inside the verified payload,
its ELF must match the host architecture, its CPython ABI must be 3.10 through 3.14, its GLIBC
requirement must not exceed 2.35, its PSF and bundled-tool licence files must exist, and its
imports must pass. A verified payload interpreter is reused in place with its own site-packages
and needs no venv or network.

When the upstream payload carries no Linux interpreter, the launcher verifies the bundled managed
Python payload beside its resources (`python-payload/` under
`<exe_dir>/../share/xenoblade-launcher/`). Its deterministic `manifest.json` is pinned by SHA-256
and lists every file with size and SHA-256, the CPython 3.13.18 version and
`cpython-313-x86_64-linux-gnu` SOABI, the three pinned binary wheel releases, the `nxrecomp` and
`games/` files and all licence texts. The verifier rejects a changed manifest, unlisted files or
symlinks, a path escape, a wrong host machine or ABI, a GLIBC requirement above 2.35, missing
licence notices, a non-executable interpreter, and failing imports. The payload carries no
`Python.h`, bytecode or pip and is used in place offline without a venv, pip or network; the
launcher does not copy it into a separate cache.

Otherwise the launcher selects a native CPython 3.10 through 3.14 host interpreter, checking
version, 64-bit host architecture, SOABI and venv/ensurepip support, and tries a compatible
alternative on `PATH` or in a validated Homebrew prefix when the first candidate is unsupported.
The managed venv at `<install>/work/python-venv` is created with `-E -s`; pip installs only the
pinned `capstone==5.0.9`, `lz4==4.4.5` and `zstandard==0.25.0` binary wheels
(`--only-binary=:all:`, `--no-deps`) without `sudo` or system site-packages, exposes the payload's
pure-Python `nxrecomp` package and its sibling `games/` directory, and validates
`import capstone, lz4.block, zstandard, nxrecomp` before the doctor proceeds. A replacement is
staged and published only after validation; the previous venv is restored on failure. The
resolved interpreter is exported as `XC2_PYTHON` to package-mode engines. Checkout keeps the host
interpreter.

Link requires a native Linux ELF `zig`. A PE `zig.exe` under Proton or Wine is not a fallback; it is
reported as `MissingZig` with the rejected path. Zig still targets `x86_64-windows-gnu`, so the
package output remains `xc2_boot.exe`; the native target links an ELF.

The shader translator is a self-contained `linux-x64` publish staged beside the launcher or named
by `XC2_SHADER_HARNESS_ARTIFACT` / `XC2_SHADER_HARNESS`. The package's Windows
`spirv_harness.exe` is never executed directly on Linux. Prefill and precompile are wrapped with
the explicit Proton runner (`XC2_PROTON_RUNNER`), so the PE only runs under the player's chosen
backend. A missing harness fails the shader preflight with the pinned SHA-256 and a provision plan.

### Manifest and link evidence

A completed build records a non-empty `lift` object and a non-empty `link` value in its backend's
manifest:

```json
{ "lift": { "main": "<hash>" }, "link": "<sha256>" }
```

The Proton target writes `<install>/build/install-manifest.json`; its `link` is the SHA-256 string
from `link_inputs_hash()` (or a legacy non-empty object). The native target writes
`<install>/build/native/install-manifest.json` with a string `link` and the native ABI record. The
manifests are independent: a Windows link never satisfies the native capability check, and a
native link never overwrites the Windows evidence.

`lift_is_reusable` requires the `lift` entry and every expected module's
`build/lift/<module>/module_<module>.cpp`. The XC2 native backend also requires the recorded lift
fingerprints to match the current patched ExeFS, sites file and installed lifter
(`native_lift_current`); XB3 uses `xb3_lift_complete` and `xb3_lift_current`, and XB1 and XBX use
their own `xb1_lift_current` and `xcx_lift_current` against the staged ExeFS and site lists. A
payload migration or a new patch therefore forces a relift even when the old module files are still
present.

Readiness requires the selected backend's link evidence and the executable it belongs to. The
native manifest's `artifact` block must match the executable's size and SHA-256 (`native_ready`,
`xb3_native_ready`); the Proton manifest's non-empty `link` hash is evidence only while the
configured executable exists. After a verified link, Setup promotes `build/m3_pending.json` to
`build/m3_applied.json` and clears `[mods] pending_rebuild`; a reused verified link does the same.
Refresh and readiness only read.

Setup extends the shader cache under
`<install>/shader_cache/spirv` without discarding usable translations, with two narrow exceptions:
a changed translator input invalidates the modules it produced, and Rebuild Shader Cache discards
the translated cache on request. A normal prefill never deletes an existing `.spv` or prefill pack.

## Platform boundaries

| Concern | Platform-independent | Platform-specific |
|---|---|---|
| Game payload (`exefs/`, `romfs/`, `game/`) | yes | none |
| Translation and IPS patching | yes | none |
| Lift (Python) | yes | bundled PE interpreter / `zig.exe` on Windows |
| Native link (Zig) | Linux ELF Zig | Windows target `tools/build/zig/zig.exe` |
| Shader translation | Linux harness | `spirv_harness.exe` on Windows |
| Execution | backend plan | Proton/UMU PE, or native ELF |
| Input | SDL3 in `nxrt::platform` | Win32-shaped calls emulated by `src/core/win_compat.cpp` |
| Save data and ini | yes | none |
| Prefix | per-install Wine prefix | Steam/Proton environment |

The platform layer owns the SDL queue. `pump_events()` runs on the window thread and refreshes the
focus, pointer and key snapshot; the boot's Win32-shaped input calls only read that snapshot and
never pump. On POSIX, `native_hwnd()` is the SDL window as a stable non-null token, so
`own && GetForegroundWindow() == own` reduces to "the window has input focus".

Play mode captures the pointer in relative mode while the window is focused and no menu or
on-screen keyboard owns it, and it releases the pointer on focus loss. A title without a
frame-update hook is serviced by the play-mode input service, which also turns the relative
movement into right-stick camera input. The camera normalises to the measured present period and
keeps the same smoothing as the Xenoblade 2 boot.

Two execution backends exist and are selected explicitly in the launcher: the Windows PE through
Proton/UMU and the native ELF built by `runtime-native/targets/<title>/native/`. A fresh profile
starts with Native Linux selected; Proton remains a manual choice for titles with a Windows target.
Both reuse the same dump, lift, patched ExeFS, shader cache, mods and saves; only the executable,
manifest, logs and state root differ. A backend choice never changes the installation.

## Reusable artifacts

| Artifact | Reuse rule |
|---|---|
| `build/lift/` | every expected module `.cpp` exists and the manifest `lift` entry is non-empty |
| `build/exefs-patched/` | `m3_state.json` and `main` exist; drives the patched ExeFS rule |
| `shader_cache/spirv/` | append-only; never invalidated by a re-run |
| `work/adapters/` | pinned adapter; excluded from package replacement |
| `work/python-venv/` | reused across runs when the imports succeed; a failed replacement leaves the previous tree in place |
| launcher `python-payload/` | verified in place against its pinned manifest; never copied to a cache or modified |
| `app/` payload | a verified current payload is reused; bootstrap replaces a missing, incomplete, older supported or unknown payload |
| `game/`, `mods/`, `voice_subtitles/`, `save/`, `nxrt.ini` | player data; only explicit user actions change them |

Bootstrap and an update both replace only the package `app/` payload. Setup writes build artifacts;
it does not move or delete player data.

## Readiness

### One authoritative value

`App::readiness` is an `InstallationReadiness`: an ordered list of checks plus cached summary facts
(backend label, selected Proton version, DLC presence, stale flag). Every Play control derives from
`App::play_availability()`, which derives only from `App::readiness` plus the live running state.
The widget layer never probes the filesystem.

Checks, in contract order:

| id | Passes when |
|---|---|
| `consent` | the root was explicitly chosen and the install state is ready |
| `game` | the selected title has a launcher runtime |
| `backend` | `ExecutionBackend::capability` reports available |
| `executable` | the package executable or checkout script exists |
| `manifest` | the selected backend's link evidence is present and the configured executable exists; a native manifest must also match the executable's size and SHA-256. XB1, XB3 and XBX use `build/native/install-manifest.json` |
| `lift` | XC2: the `lift` entry and every expected module source exist, and the native backend also requires the recorded lift to match the current patched ExeFS, sites and lifter. XB1, XB3 and XBX: every module source exists and the recorded native lift is current |
| `prefill` | Proton: `shader_cache/spirv` has at least one entry. Native: `.spv` files, `results.tsv` and `build/prefilled` are complete, and the preparation is current, has only grown, or did not finish while the translated cache did (see below) |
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
preparation the current executable needs.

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

- Execution and plan: `cargo test -p launcher-core backend`, `cargo test -p launcher-core play`.
- Setup, adapter and venv: `cargo test -p launcher-core setup`.
- GUI readiness and state machine: `cargo test -p launcher-gui --test readiness`.
- Maintenance actions and restored input: `cargo test -p launcher-gui --test maintenance`.
- Boundary: `cargo test -p launcher-gui --test no_process`.

The full maintained sequence is in [`TESTING.md`](TESTING.md).
