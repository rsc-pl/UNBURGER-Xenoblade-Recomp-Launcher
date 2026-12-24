# Setup pipeline

Setup turns the player's own game files into a runnable native executable. On Linux hosts,
`launcher-core::setup::SetupOrchestrator` orchestrates the pinned upstream engine
`engine/xc2_setup.py` (production upstream `weile10000/xc2-ns2-recomp` v0.4.0, commit
`1732b2b64b9106bbce4e7942fb4553bd1167a127`). The engine performs ingest, lift and shader
translation; the launcher owns process order, cancellation, logging, manifests and the native
Linux link. The native Windows target runs a launcher-hosted engine with the same step names; see
[Native Windows Setup](#native-windows-setup).

## Inputs and modes

On Linux hosts, the upstream engine is invoked as:

```text
python -u <payload>/engine/xc2_setup.py \
  --repo <payload-root> --install <install-root> \
  --nup <file> | --dump <dir> | --exefs <dir> --romfs <dir> \
  [--jobs N] [--dry-run] [--skip step,step]
```

`<payload-root>` is a source checkout or `<install>/app` in a release package. `<install-root>` is
the player's game folder and never moves.

The mode is derived from the payload, not selected by a flag:

- **Package** mode when `package_tools(repo)` finds `tools/python/python.exe`,
  `tools/build/zig/zig.exe` and `runtime/xc2_rt.lib`. This is the normal player path.
- **Checkout** mode otherwise. An incomplete release payload is an error: the engine must not slide
  into checkout mode on a player machine.

Three roots are kept separate (`setup::bootstrap::InstallLayout`):

```text
install_root   game folder: exefs/, romfs/, nup_dump/, nxrt.ini, work/, app/
app_root       <install>/app: upstream payload (engine/xc2_setup.py, runtime, tools)
payload_root   app_root when the payload is there, otherwise the legacy flat install_root
```

Setup establishes the installed payload's identity before deciding whether to bootstrap.
`payload_identity(app_root)` hashes `engine/xc2_setup.py` and cross-checks the declared
`PAYLOAD-VERSION`, `.payload` and `.bootstrap.json` markers. It reports one of: **missing**,
**incomplete** (a partial tree), **current** (the pinned v0.4.0 engine and every required
component), **supported older** (a recognised earlier engine), **unknown** (bytes that match no
supported release, or a marker that contradicts them), or **development checkout** (an explicit
`tools/setup/xc2_setup.py`). File presence alone is not identity, and a version string is evidence
only when the engine bytes agree with it.

For Linux package installs, normal online Setup reuses a current payload, leaves a development
checkout alone, and prepends a `bootstrap` step for a missing, incomplete, supported older or
unknown payload. Bootstrap installs
the pinned official `XC2-package-dist-0.4.0.zip`: download (or a local archive), verification
against the compiled `BOOTSTRAP_PACKAGE_SHA256`, safe extraction into `work/updates/staging`,
assembly into a staged `app-new`, identity validation, then two renames into place. The publisher's
`SHA256SUMS.txt` must name the pinned digest; a disagreement fails before the package is installed.
The previous `app/` is kept under `work/updates/previous/app-<stamp>`, a failure before the switch
leaves it untouched, a failure after the switch restores it, and an interrupted two-rename switch is
recovered on the next run. Bootstrap writes only `app/` and `work/updates/`; game data, mods, saves
and the player's `.nup` are never touched. Failures are distinct (`MissingUpstreamPackage`,
`BootstrapFailed`, `InvalidLayout`), and a bootstrap failure is never reported as a doctor
rejection.

Upstream engine utility entry points without a full setup:

| Flag | Effect |
|---|---|
| `--emit-env` | print `GAME_ENV` as `KEY=VALUE` lines |
| `--check-manifest` | query install-manifest alignment; JSON on stdout |
| `--migrate-layout` | move a flat package payload into `app/`; JSON on stdout |

## Package pipeline

The table and order below describe the Linux package pipeline. The native Windows target uses the
same step ids with its own engine and artifacts; see [Native Windows Setup](#native-windows-setup).

| Step | What it does | Output |
|---|---|---|
| `doctor` | provisions and validates tools, then checks the machine and dump | none |
| `ingest` | reads the player's dump: `.nup` extraction or junctions to ExeFS/RomFS; links DLC | `exefs/`, `romfs/`, `game/dlc-301` (shared) |
| `translation` (optional) | installs the selected UNBURGER translation and stages IPS | `mods/UNBURGER`, `build/exefs-patched` (platform) |
| `lift` | lifts each NSO/ELF module to C++ with `nxrecomp` | `build/lift/`, `build/obj-zig/`, `build/exefs-patched/` (platform) |
| `link` | native link: compiles the lifted code and shared runtime and links one ELF | `xc2_boot`/`xc3_boot`/`xc1_boot`/`xcx_boot`, `build/native/` (platform) |
| `shaders` | static census, translation, prefill and pipeline precompile | `shader_cache/spirv`, `build/shader-cache/`, `build/prefilled` (platform) |
| `done` | writes `launch.env` and `nxrt.ini`, creates the RomFS mount, writes setup state | shared config and junctions |

Order is fixed by `setup::PACKAGE_STEPS`: `doctor → ingest → lift → link → shaders → done`, with
`translation` inserted before `lift` when selected and a conditional `bootstrap` prepended.

Add-on discovery stays with the selected dump root. A selected `nup_dump`, a flat dump, an
explicit `ExeFS`/`RomFS` pair and a selected `nup_dump/base` all resolve the sibling `dlc/`
folder. The doctor, the upstream `XC2_AOC_DIR` environment and the restored install view use the
same candidate list, which also sees `<install>/nup_dump/dlc`, `<install>/dump/dlc` and
`<install>/game/dlc-301`.

The lift and link read one resolved ExeFS tree. The upstream patcher writes
`build/exefs-patched/m3_state.json` when it applies an enabled ExeFS code patch; that state makes
the staging copy the input for the lift, the native build and the manifest fingerprint. With no
active patch, or with `active: false`, the original `exefs/` is the input and any staging directory
left by an earlier install is ignored. A state that claims active patches while a module is missing
fails the link instead of falling back to the original modules. `XC2_EXEFS` and `XC3_EXEFS` carry
the resolved path to the build scripts so they cannot choose a different tree.

Xenoblade 1 Definitive Edition runs the same step names with its own work. `bootstrap` installs
the pinned recompiler payload because the native build needs `nxrecomp` and its patch tool;
`doctor` runs the native host checks and the managed Python environment; `ingest` validates the program
ExeFS module set and `main` Build ID, requires a non-empty program-zero RomFS, and links the
extracted `nup_dump` at the install root. `translation` stages the IPS under `mods/`. `lift` applies
that IPS (or copies the vanilla modules) into `build/exefs-patched` and leaves the actual lift to
the build script. `link` runs `build_native_boot.sh`, which lifts the staged ExeFS, compiles it and
links `xc1_boot`, then the launcher writes `build/native/install-manifest.json`. `shaders` runs a
bounded headless pass to discover and translate the blocks the game asks for and writes
`build/prefilled`. `done` writes `nxrt.ini` and verifies the native manifest.

Xenoblade X Definitive Edition runs the same names with a four-module contract.
`ingest` validates `main`, `sdk`, `subsdk0` and `rtld`, requires `romfs/sts.ard`, and links the
extracted `nup_dump` at the install root. `translation` stages the IPS under `mods/`. `lift` applies
it (or copies the vanilla modules) into `build/exefs-patched`. `link` runs
`build_native_boot.sh`, which lifts the staged ExeFS, compiles it and links `xcx_boot`, then the
launcher writes `build/native/install-manifest.json`. `shaders` follows the archive path and
prepares the pipeline; `done` writes `nxrt.ini` and verifies the native manifest. The title's own
runtime defaults decide front-face orientation and presentation cadence.

The work is incremental: `build/native/install-manifest.json` records input hashes for lift,
shader and prefill work, and stale module directories are removed only when their own inputs
changed. A paused setup resumes because every step re-checks its own artifact.

## Checkout pipeline

`doctor → sources → runtime → ingest → lift → link → done` (`setup::CHECKOUT_STEPS`).

The checkout pipeline is the Linux checkout mode. The native Windows target runs from the
portable package described under [Native Windows Setup](#native-windows-setup).

The checkout `sources` step fetches `nxrecomp` and texture sources from `deps.lock.json`;
`runtime` builds `nxrt`, `nxrt_gfx` and the title adapter through CMake and Ninja. Ingest, the
native link and `done` are the same as package mode. Checkout keeps the host Python interpreter
because it has no bundled `python.exe`.

## Native Windows Setup

On the native Windows target (`x86_64-pc-windows-native`), Setup runs in
`launcher-core::setup::native_windows::NativeWindowsSetup` instead of invoking `engine/xc2_setup.py`
or the Linux build scripts. The package step order is
`doctor → ingest → [translation] → lift → link → shaders → done`. In `<install>/`, each title
produces `xc2_boot.exe`, `xc3_boot.exe`, `xc1_boot.exe` or `xcx_boot.exe` beside its matching
`xc2_rt.dll`, `xc3_rt.dll`, `xc1_rt.dll` or `xcx_rt.dll`.

The portable package beside `xenoblade-launcher.exe` (or the directory named by
`XC2_WINDOWS_PACKAGE_ROOT`) supplies `manifest.json`, `share/runtime-native`,
`share/windows-runtime`, `share/python-payload`, `share/toolchain` and `share/shader-harness`.
`doctor` verifies the package manifest and the title runtime DLL, import library and map
identities; verifies and extracts the managed CPython payload to `<install>/app` and the pinned
Zig toolchain (0.17.0) to `<install>/work/native-windows/tools/zig-0.17.0`; stages the ExeFS patch
tool, site lists, game config, shader tools and optional PBR tools; and runs a Python import probe
and `zig.exe version`. A missing or mismatched mandatory package input fails the step; the native
Windows engine does not fall back to a host interpreter or compiler.

`ingest` validates the title's ExeFS modules and RomFS layout and exposes the shared
`<install>/exefs` and `<install>/romfs` view. `translation` runs the same UNBURGER provider before
`lift`. `lift` runs `windows_lift.py` with the managed Python payload, applies the maintained XBX
lifter correction before an XBX lift, stages the selected game config and site lists, and writes
`<install>/build/lift/<module>/module_<module>.cpp`; the recorded lift identity covers the actual
imported payload bytes, ExeFS, site lists and selected game config. `link` compiles the lifted C++
with the packaged `zig.exe` for `x86_64-windows-gnu`, links the generated stub against the title
import library, verifies the PE32+ x86-64 executable (console or Windows subsystem, static CRT,
`HIGH_ENTROPY_VA` clear) and publishes the executable, runtime DLL, `runtime/<prefix>_rt.lib` and
`.map`, the shared `build/install-manifest.json` lift and link records and
`<install>/build/native-windows/install-manifest.json` as one generation with rollback on a failed
verification.

`shaders` translates the title archive, drains the runtime inbox in
`<install>/work/native-windows/missing` (the Play plan writes blocks it cannot translate there),
translates the XB3 and XB1 static census, runs the shared XB3 repair and audit, and prepares the
pipeline cache with its log at `<install>/work/native-windows/logs/prepare.log`. There is no
headless discovery pass on native Windows; a Play session populates the inbox for the next Setup.
`done` writes `nxrt.ini` with the resolved ExeFS, RomFS, mods, add-on and shader cache paths; a
fresh XB3 install is seeded from the shared baseline, while existing files keep unrelated keys and
values. It then verifies the linked executable and stages the optional PBR workbench scripts.

## Install state, logs and resumption

- One shared log: `<install>/work/setup.log` (`setup::setup_log_path`), used by the orchestrator
  and both native engines; the GUI shows a bounded tail. Shader-step logs are under the target's
  platform log directory: `work/native/logs` for native Linux and `work/native-windows/logs` for
  native Windows.
- State: `<install>/setup/status.json` in the upstream shape (`state`, `step`, `steps[]`, `note`,
  `progress`), plus launcher state under `install-manifest.json` → `launcher_setup.steps`.
- A status claim is trusted only after the step's artifact is re-checked. `resume_completed_steps`
  requires: all seven lifted module sources (XBX's four) and a non-empty manifest `lift`; the ELF
  plus a non-empty manifest `link`; a populated `shader_cache/spirv`; `nxrt.ini` and `launch.env`
  for `done`. A child exit 0 or a status row is not proof. The native XB1 target has no
  `launch.env`:
  its `lift` evidence is the staged `build/exefs-patched`, its `link` evidence is
  `build/native/install-manifest.json`, and its `done` evidence is `nxrt.ini` plus that manifest.
  The native XB3 target uses `build/lift-state.json` instead of the upstream lift manifest. The
  native XBX target uses the staged `build/exefs-patched` for `lift`, the native manifest for
  `link`, and `nxrt.ini` plus that manifest for `done`. On native Windows, resume uses
  `native_windows::lift_complete` (per-module lifted sources plus the recorded lifter, ExeFS,
  site and package identity), `link_current` (verified PE plus current lift and manifest
  identity), `shaders_complete` (cache, results, prefill and preparation readiness under the
  Windows paths) and `done_complete` (`nxrt.ini` plus `link_current`).
- `Complete` is gated by `missing_mandatory_artifact`: every mandatory step must have left its
  artifact. The GUI also refuses "Setup completed" while the post-Setup readiness probe still
  fails, and names the failing check.
- `SetupSession` owns the worker thread. Start requires an explicitly chosen install root; Pause
  and Cancel set the same `CancelToken`; Start after a pause resumes by skipping verified
  artifacts. A cancelled run is `Interrupted`, never success.
- On Linux targets, the doctor runs its native checks on every start, because a tool or a dump
  can disappear between runs: native Python, ELF Zig for the Windows-target link, free space on
  the data and cache filesystems, dump completeness
  (`exefs/main` NSO0 Build ID, RomFS archive, optional DLC), lift manifest and jobs. A missing tool
  is reported with the exact component, not a generic failure. The native Windows doctor checks
  the packaged runtime surface, managed payload, Zig toolchain and Python imports as described in
  [Native Windows Setup](#native-windows-setup).
- Auto jobs are memory-aware: `min(cpu-1, floor(effective_budget / 2 GiB), 32)`, with the budget
  the minimum of the configured limit (24 GiB default), `MemAvailable` and the cgroup limit. The
  doctor line names the selected count and its reason. The resolved count is passed to every
  upstream step and to each native boot script as explicit `NXRT_LIFT_JOBS` / `NXRT_BUILD_JOBS`
  values; the scripts also accept explicit `LIFT_JOBS` or `CMAKE_BUILD_PARALLEL_LEVEL` overrides
  (and an automation environment's `XC2_AGENT_JOBS`), then fall back to a bounded automatic count
  from CPU affinity, cgroup CPU quota and the same 2 GiB/job memory budget. The launcher's own
  selection does not read `XC2_AGENT_JOBS`, so a normal Setup uses the host count. The native
  Windows engine uses the same memory-aware CPU and job policy for its compile pool.

### Install manifest

`build/install-manifest.json` is the shared upstream/Proton manifest and lift record.
`build/native/install-manifest.json` (native Linux) and
`build/native-windows/install-manifest.json` (native Windows) are target-isolated manifests; the
native Windows link also updates the shared `build/install-manifest.json` with its lift and link
records and embeds its native manifest under `windows_native_manifest`, so either file can repair
the other. The manifests are separate caches, not locks. They record lift inputs, runtime ABI
signature, link inputs, shader and prefill inputs and copied runtime library names; the native
Windows manifest additionally records the package identity, artifact, stub and per-title runtime
DLL/import-library/map identities. `version: 1` and every unknown key are preserved because the
upstream engine also reads the document. For the shared upstream/Proton manifest the top-level
`link` value is the SHA-256 hex string from the upstream `link_inputs_hash()` and `lift` is a
non-empty object; `setup::manifest` validates these same fields for readiness and Setup resume.
The native Linux manifest writes its own SHA-256 `link` hash from the shared native writer over
the ABI, CPU variant, stub, lift, runtime closure (or navigation patch) and compiler identities,
with a non-empty `lift` object. The native Windows manifest uses its own link hash over the
compiled objects, stub, runtime and ABI identities; its `lift` records the imported lifter, game
config, ExeFS and site identity.

One shared canonical writer (`runtime-native/targets/shared/native_manifest_lib.py`, mirrored by
the launcher's Rust writers) produces byte-identical native ELF manifests for all four title build
scripts. The document records the lift, ABI, module stub hash, runtime closure, compiler identity,
executable artifact identity and a `link` hash over those inputs. The build script writes the
manifest in its staged generation, records that manifest hash in `build-identity.json`, and the
launcher verifies the same document before publication; a changed compiler identity or runtime
closure fails link reuse and forces a relink. The native Windows manifest is a separate schema
written by the launcher-hosted engine; it is not produced by this shared writer.

On native Linux targets, generated lifted sources are authenticated by
`work/native/logs/lift-provenance.json` (schema `nxrt.lift-provenance/1`). A fresh or tracked lift
records the complete tree inventory and
per-module file lists; the XB2 launcher records proof around the upstream lift step, while XB1,
XB3 and XBX use their embedded lifter driver. A relifted module can update its own provenance
entry and publish without relifting unchanged modules. Missing, partial or unverified legacy
records trigger an automatic tracked lift; the previous generated bytes stay available under
`work/native/recovery/lift-before-provenance-recovery`. A failed tracked lift restores the
previous tree and publishes nothing.

The native writer recomputes the shared lift inputs and refuses a mismatch: a native manifest can
never describe archives built from different inputs. Finalization is per verified link: each
backend promotes `build/m3_pending.json` and clears `pending_rebuild` only after its own executable
and manifest `link` are verified. A failure in one backend does not clear or block the other. After
a verified link, `setup::finalize::finalize_link_state` promotes `m3_pending.json` to
`m3_applied.json`; refresh and readiness only read.

The XB3 link reads the ExeFS tree selected by `build/exefs-patched/m3_state.json` directly, since
no upstream `prepare_patched_exefs` runs: the staging copy while a patch is active, otherwise
`exefs/`. When the applied document is missing, a verified link records the patch state it
consumed, so the mods snapshot does not keep Play disabled after a completed Setup. The
XB3 `link`/`done` gates also require the recorded lift to match the current ExeFS input, so a
stale link is rerun instead of skipped.

The XB1 `lift` step applies the staged IPS with the upstream `exefs_patch.py` and writes
`build/exefs-patched`; `build_native_boot.sh` lifts that tree and records the per-module inputs the
reuse gate checks. An UNBURGER update whose effective IPS set changed removes `m3_state.json` and
those lift records, so the next Setup re-stages the patches and re-lifts; a RomFS-only update keeps
them.

## Native link adapter (native Linux)

`launcher-core::setup::native_link` integrates the native Linux link as an internal step. The
native Windows link uses the packaged Zig toolchain and per-title import library as described in
[Native Windows Setup](#native-windows-setup). The native Linux adapter command is:

```text
python <install>/work/adapters/native-linux/<version>/xc2_setup.py \
  --linux-link --install <install> --jobs N --zig <native-ELF-zig>
```

`--linux-link` is added by the launcher; it is not a user-facing Setup flag. The adapter:

- is generated from the pinned upstream base and stacked patches; any hash mismatch is a visible
  `AdapterError::AdapterIncompatible` and no process starts;
- validates each module PCH against a sidecar stamp (header bytes and mtimes, header template,
  compiler command), removes only that module's PCH (and `.o` files when declarations changed),
  builds with `-Xclang -fno-pch-timestamp` plus a cache-busting define, and retries a stale-PCH
  compile once after rebuilding the affected PCH;
- computes a schema-2 cache key from the lift hash, compiler identity, CPU, flags, headers,
  runtime ABI, stub sources, module list and install root, so an IPS change invalidates the object
  directory;
- seeds an existing ABI-compatible executable and objects without recompiling, and treats a
  missing runtime ABI as a named error rather than a fabricated manifest entry.

Capability is checked before any run. `probe_native_link` needs a Linux host, a native ELF Zig
(the `\x7fELF` magic; a Windows `zig.exe` is refused), all seven
`build/lift/<module>/module_<module>.cpp` files and a non-empty lift object in the manifest.
Otherwise the reason is `MissingZig`, `NotElf`, `IncompleteLift` or `ManifestMismatch`. There is no
fallback to Windows Zig under Wine or Proton; using the Windows toolchain under Proton is a
separate explicit opt-in.

`run_native_link` captures stdout/stderr into `work/setup.log`, maps the adapter's
`native compile <done>/<total>` lines to the `link` checklist and reports idle before the run and
done after success. The other steps stay with `UpstreamPythonSetup`.

### Managed Python environment (Linux package mode)

The upstream release package ships a Windows `tools/python/python.exe`. A native Linux host
must not execute that file. The native Windows target instead uses the package's managed win-x64
Python payload described in [Native Windows Setup](#native-windows-setup). The launcher selects an
environment that can `import capstone, lz4.block, zstandard, nxrecomp, PIL, numpy` in this order:

- **Explicit override.** `XC2_PYTHON` names the host source interpreter. A missing or non-ELF path
  and an unsupported ABI are reported instead of being replaced by a PATH candidate, bundled
  payload interpreters are not consulted, and a managed venv recorded from another interpreter is
  replaced.
- **Upstream payload interpreter.** An upstream Linux payload may carry a relocatable CPython at
  `tools/python/bin/python3`. The launcher accepts it only when the interpreter resolves inside
  the verified payload, is a 64-bit little-endian ELF for the host architecture, matches the
  CPython 3.11 through 3.14 ABI matrix, requires no GLIBC symbol above `GLIBC_2.35`, carries the
  PSF licence at `tools/python/LICENSE.txt` and the bundled-tool notice at
  `licenses/BUNDLED_TOOLS.txt`, and passes the upstream payload import check. A verified payload
  interpreter is reused in place with its own site-packages; no venv, pip or network access is
  involved.
- **Managed launcher payload.** The packaged launcher carries a portable CPython 3.13.18 payload
  at `python-payload/` beside its resources
  (`<exe_dir>/../share/xenoblade-launcher/python-payload`). Its `manifest.json` is pinned by
  SHA-256 in the launcher and records every file with size and SHA-256, the CPython version and
  SOABI (`cpython-313-x86_64-linux-gnu`), the `capstone==5.0.9`, `lz4==4.4.5`,
  `zstandard==0.25.0`, `pillow==12.3.0` and `numpy==2.3.5` binary wheel pins, the `nxrecomp` and
  `games/` files, every licence text and the dependency provenance file. Verification rejects a
  changed manifest, an unlisted file or symlink, a path outside the payload, a wrong host machine
  or ABI, an unsupported CPython version, a GLIBC requirement above `GLIBC_2.35`, missing PSF,
  bundled-tool or dependency notices, an interpreter without execute permission, and failing
  imports. The payload carries no `Python.h` headers, no bytecode and no pip; it is used in place
  offline without a venv, pip or network access and is not copied into a tool cache.
- **Managed host venv.** Otherwise the probe checks CPython 3.11 through 3.14, 64-bit host
  architecture, SOABI and availability of the `venv`/`ensurepip` modules. An unsupported
  interpreter such as CPython 3.15 is rejected before pip runs. The launcher tries compatible
  alternatives on `PATH` and in a validated Homebrew prefix when no explicit override is set.

`<install>/work/python-venv` is created with `-E -s -m venv` (no `sudo`, no
`--system-site-packages`, no `--break-system-packages`). Pip installs the pinned releases
`capstone==5.0.9`, `lz4==4.4.5`, `zstandard==0.25.0`, `pillow==12.3.0` and `numpy==2.3.5` with
`--only-binary=:all:` and `--no-deps`. The pins publish wheels for CPython 3.11 through 3.14, so
no sdist is built and `Python.h` is not required. The diagnostic for an unsupported ABI states
that the launcher does not build from source and whether matching headers exist; headers from
another interpreter are never used.

Replacement is staged in `work/python-venv.new`. A source marker in the venv records the
selected host interpreter and package pins so an explicit override cannot reuse a venv built by
another interpreter. The previous venv is moved to `work/python-venv.old` only after the new
environment installs and validates, and is restored if publishing or the final import check
fails. A valid existing venv is reused without probing the host interpreter; a failed attempt
leaves the previous tree in place for a clean rerun, and an interrupted replacement is recovered
from `.old` on the next run.

`nxrecomp` is not installed from PyPI. The managed launcher payload includes its own pure-Python
`nxrecomp` and sibling `games/` package from the pinned upstream payload, with the maintained XB3
lifter corrections and `games/xc3ns2/config.py` applied from
`runtime-native/targets/xc3ns2/native` before the pinned tree digest check. In a managed venv
the payload's pure-Python package is exposed through `<venv>/nxrecomp-path/nxrecomp` and a
`xc2_nxrecomp.pth`. The sibling `games/` directory is linked beside it as
`<venv>/nxrecomp-path/games`, because `nxrecomp.config.load_game` reads
`nxrecomp-path/games/<id>/config.py`. The venv is reused only when the import expression succeeds,
and the links and `.pth` are repaired on every doctor run, so a moved install cannot leave a stale
closure.

The doctor selects the same fallback interpreter when no host interpreter is configured or found
on `PATH`, and the GUI services use the same read-only payload selection for their Python scripts.
A verified managed payload or existing working venv satisfies the doctor without a host
interpreter. A rejected or absent payload leaves an existing venv untouched for reuse and falls
back to the pinned binary-wheel host venv when a compatible host interpreter is available.

The resolved interpreter is exported as `XC2_PYTHON` to package-mode engine and upstream children
and stored as the pipeline's `python`. Each native title build script also receives it under its
title-specific variable: `XC1_PYTHON` for Xenoblade 1 Definitive Edition, `XC2_PYTHON` for
Xenoblade 2, `XC3_PYTHON` for Xenoblade 3 and `XCX_PYTHON` for Xenoblade X Definitive Edition.
Failure reasons are distinct: `PythonMissing` (no host interpreter and no managed payload),
`PythonUnsupported` (an incompatible or unusable explicit/host interpreter), `PythonPayloadMissing`
(a payload directory without its manifest), `PythonPayloadInvalid` (manifest identity, file
integrity, architecture, ABI, GLIBC or licence validation), `VenvCreateFailed`,
`VenvDependencyFailed` (pip binary-wheel installation) and `VenvImportFailed` (the selected
environment cannot import the required modules). Checkout mode keeps the host interpreter and
fetches `nxrecomp` during `sources`.

## Orchestrator and step isolation

On Linux targets, every non-`link` upstream engine step is one `UpstreamPythonSetup` invocation
of the same `xc2_setup.py` command with `--skip` listing all other upstream steps, including
`link`. The engine therefore runs exactly one step per child process, which makes cancellation
and resume boundaries explicit; the optional `translation` stage runs through the translation
hook. The native Windows target runs its `doctor`, `ingest`, `lift`, `link`, `shaders` and `done`
steps through `NativeWindowsSetup` in the launcher process using the same `CommandRunner` boundary
for child processes.

- The upstream step ids are defined once (`UPSTREAM_PACKAGE_STEPS`, `UPSTREAM_CHECKOUT_STEPS` in
  `setup/mod.rs`), and the `--skip` list is derived from that list. A test parses the pinned
  `xc2_setup.py` to prove the constants still match.
- On native Linux, `link` is always `NativeLinuxSetup` and is never dispatched to the upstream
  engine, which avoids an upstream `step_link` failure when no lift exists in that child. On
  native Windows, `link` runs the launcher-hosted Windows link described above.
- `CommandRunner` is the single process boundary: `SystemRunner` in production (process group,
  streamed lines, SIGKILL on cancel) and a fake in tests. Cancel is a cooperative token checked
  before every step and while a child runs.
- The orchestrator parses the engine's `STEP: <name>...` markers. A non-skipped stage other than
  the requested id is a structured `UnexpectedStage` error; the raw upstream line stays in the log.
  A `skipped` row is the expected marker for a `--skip` entry, not an error.

The managed venv exists only under `<install>/work/python-venv`, with its staging and rollback
siblings `work/python-venv.new` and `work/python-venv.old`. A verified upstream payload interpreter
or managed launcher payload is used in place and the launcher writes nothing into the payload.
The native Windows target uses its managed Python payload under `<install>/app` and does not
create this host venv or run pip.
`cargo test` never provisions a venv or pip: `SetupRunOptions::managed_venv` defaults to `true` in
production and is disabled by hermetic tests; the venv unit tests use a scripted runner and fake
interpreters and never invoke pip.

## Shader work

### Static census (XB3 and XB1)

The upstream shader step validates archive records with zlib only, which drops raw-zstd records and
does not understand every archive/control layout. `setup::shader_census` is the launcher-owned half
of the same extraction infrastructure; it spawns no process and edits nothing upstream. It streams
the player's RomFS and decodes zlib and zstd `xbc1` records, walks the group, ARC/Firehawk (`+0x30`
code delta or the real `+0xd8` `f0`/`f1` distance), `HCPS` pack (`.wishp`), `NDSR`, `SLCT`, nested
`xbc1` and `cmp\0zlib`/`cmp\0zstd` layouts, and writes one hash-sorted
`build/shader-cache/census/manifest.tsv` plus `code_*`/`ctrl_*` columns in the form
`build_cache.py --blocks` reads. A trailing `sources` column names every archive a block came from
(base first, then DLC in path order). The `NDSR` payload's own index owns its layout, so the generic
walk never treats its metadata as a contiguous code run.

For Xenoblade 3 the sources are the base `bf3.ard` and every add-on archive the served RomFS root
carries. For Xenoblade 1 Definitive Edition, which has no single archive, the sources are the
`.wishp` packs and an `NDSR` `.pck` when present. Those packs use the NVN1 control section (its own
length at `+0x20`, the code length at `+0x704`) and Maxwell code words, so the scanner keeps the
NVN1 and NVN2 walks separate. The per-model and per-map carriers (`.wismt`, `.wismda`, and the
`.wimdo`/`.wilay`/`.wismhd` files) repeat the same blocks and make a full inventory take minutes on
the retail image, so the default XB1 pass reads the global packs only. Setting
`XC2_XB1_FULL_SHADER_CENSUS=1` inventories every named carrier as well.

Order inside the step: the archive walk when the title has one (XB2, XB3 and XBX), then the census
for the titles that have one (XB3 and XB1; reused when every source's size/mtime and
`CENSUS_VERSION` match), then translate the census blocks the cache misses through the same
harness, then move rejected blocks to `unresolved.tsv`, then prefill. The manifest describes
verified coverage only: every row has a `.spv`. `census.json` records every source identity and the
verified/unresolved counts, so adding, removing or replacing a source invalidates the stamp.
Identity stays `sha1(code)[..16]`, so a block carried by several sources is staged and translated
once; a later source with the same code but a different control record keeps the first translation
and is listed in `collisions.tsv`. `shaders_pending` treats a missing or stale census, or any
census block without a `.spv`, as pending work for XB3 and XB1.

A block the harness rejects stays runtime on-demand work; bumping `CENSUS_VERSION` retries it.
On native Linux, `done` creates `<install>/game/romfs-301`, which the runtime names through
`NXRT_FS_ROMFS`; the native Windows target uses `<install>/romfs` directly.

### Harness resolution and prefill

On native Linux and Proton targets, `setup/shader.rs` picks one effective harness, in order:
explicit override, `<install>/work/shader-harness/spirv_harness`, then the shared tools root. Only
a `\x7fELF` file is accepted on those targets; a present `.exe` is a hard error, never silently
skipped. Inside the shared tools root the launcher uses the recorded bundle only while its manifest
and executable still match; other installed bundles follow, newest verified install first. A
version directory name alone does not select a bundle. The patched engine reads
`XC2_SHADER_HARNESS` and fails with a clear message if the launcher did not set one.

On native Windows, `NativeWindowsSetup` verifies the package's win-x64 harness archive and manifest,
extracts it under `<install>/work/native-windows/harness` and runs `spirv_harness.exe`; the
ELF-only rule, the shared tools root and the Proton wrapper do not apply to that target.

The only Proton fallback is an explicit player choice on Linux: the resolver generates
`<install>/work/shader-harness/umu-harness`, a `#!/bin/sh` wrapper that `exec`s
`umu-run <spirv_harness.exe> "$@"`. `build_cache.py` still receives a normal `--harness <path>` and
starts a shell script, not a PE.

The headless prefill that produces the required `build/prefilled` marker uses the same
`XC2_PROTON_RUNNER` wrapper when a compatibility runner is selected. Both generated wrappers
export the same `WINEPREFIX=<install>/compatdata/pfx` and
`STEAM_COMPAT_DATA_PATH=<install>/compatdata` that Play uses; the orchestrator creates the
directories and copies a legacy `<install>/prefix` once as a backup. Without an explicit runner
the prefill logs why and returns a clear error; the archive half stays reusable.

### Native archive translation

`setup/archive_shaders.rs` owns the backend-independent shader pipeline and takes the archive path
explicitly, so `bf2.ard`, `bf3.ard` and `sts.ard` use the same commands. The steps below describe
the native Linux pipeline. The native Windows shader step uses the shared archive translation,
census, repair and audit helpers with its own win-x64 harness extraction and its
`work/native-windows` inbox and logs, and has no headless prefill or discovery step.

1. **Harness.** `toolchain::ensure_harness` reads the bundled current-source `manifest.json` and
   reuses an installed bundle only when its verified source identity matches and the install is
   intact. A
   same-version directory with different contents is not selected, and an incomplete install is
   skipped; the bundled translator is installed beside it instead of replacing it. The installed
   directory is recorded, so Setup and Play resolve the same bundle. The bundle's `manifest.json`
   is the primary identity; a sibling `.sha256` is verified when present. A manifest-less ELF in
   the exact version directory is the legacy fallback when no bundle is installed, and it uses its
   executable bytes as the cache identity. The Proton fallback is never used here.
2. **Archive walk.** `build_cache.py --ard <archive> --cache <install>/shader_cache/spirv
   --harness <ELF> --work <install>/build/shader-cache --programs <programs.bin> --jobs N
   --no-val`. The stamp separates two identities. A change to the harness source digest or the
   translation scripts invalidates every translation, because an existing `.spv` was produced by
   inputs that no longer exist; the launcher removes the `.spv` files, `results.tsv`, the
   preload pack, the census `unresolved.tsv`, the preparation and the prefill marker before
   translating again, so the bounded discovery pass renames the runtime blocks it had found
   before. A
   change to the archive name, size or mtime alone reuses every translation whose code hash is
   still present and refreshes append-only with `--refresh`. A `.spv` without a `results.tsv` row
   is an orphan: setup deletes and re-runs it, then retries once if a new orphan appears.
3. **Programs.** When `files.tsv` exists but `programs.bin` does not, `extract_embedded.py
   --programs-only` regenerates it.
4. **Reconcile and audit.** Before the census pass, `archive_shaders::repair_translations`
   reconciles installed translations with the census's validated stage. A translation whose
   recorded stage disagrees with the census stage is removed; a walk or inbox control record is
   replaced with the census pair when the same code hash has one, and the stale `.spv`, its
   `results.tsv` row and the preload pack are dropped so the following translation pass installs it
   again. A block without a verified census pair is discarded, and a `programs.bin` record that
   names a removed, missing or wrong-stage shader is dropped. The runtime's stage guard reports such
   a record as `missing` and skips that draw; the draw path translates an unknown shader on demand.
   The removal alone does not prove the draw works until the translation is installed again.
   `audit_translations` runs after the archive and discovery translations, always before the
   pipeline precompile. Both steps are Xenoblade 3 only; Xenoblade 2, Xenoblade 1 Definitive
   Edition and Xenoblade X Definitive Edition keep their own paths.
5. **Discovery.** On native Linux, the native ELF runs headless from its Play working directory
   with the dump-missing inbox and `NXRT_AUDIO_SINK=paced`, bounded to 120 s and settled 6 s after
   the last new block,
   `ds_debug:` line or `pipeline_keys.bin` growth. Xenoblade X runs its first pass for at least
   45 s, so the loading and title screens record their draw states for the pipeline precompile
   before Play. `run_bounded` kills only that child's process group. A capped pass that named no
   block is normal when the cache already has the runtime-generated blocks; it passes only when the
   log has no crash, no `E`/`F` line and a timestamp past 5 s.
6. **Translate and retype.** `build_cache.py --blocks <missing>` installs the runtime-generated
   `.spv` rows, then `patch_ds_samplers.py` retypes the stencil-plane samplers. The block run is
   read from its `--json` stream: an all-`unsupported` rejection set is a harness gap that is
   logged and tolerated, while `exception`/`invalid`/`timeout`, a missing `done` or a non-zero run
   without one fails the step.
7. **Pipeline.** The title boot executable (`xc2_boot`, `xc3_boot`, `xc1_boot`, `xcx_boot` or its
   `.exe` counterpart on native Windows) runs `--prepare-shaders` and precompiles the pipeline
   cache, including the key file's recorded
   program/raster-state pairs. A
   failure is non-fatal: a crashed attempt is re-audited and retried once with a forced rebuild,
   then the launcher records `prepare.failure.json` and continues. A timeout is recorded without a
   retry. See "Pending prewarm" under "Pipeline-key prepare coverage".
8. **Verify.** `results.tsv` and at least one `.spv` must exist, every `.spv` must have a
   `results.tsv` row (zero orphans), and `build/prefilled` must exist. Resume uses the same
   predicate through `archive_shaders::native_shaders_ready` and its `translation_complete`, so an
   empty, half-written or orphan-bearing cache is never a finished `shaders` step, while a
   complete translation with a pending optional prewarm is.

The doctor's `shader-prefill` check is backend-aware: on the native target it reports that the ELF
runs headless directly and does not warn about a missing Proton runner.

### Optional bounded discovery pass

On native Linux, one supplementary scripted headless pass can run between the prefill work and the
pipeline precompile. It is not the required prefill: it records new pipeline keys ahead of Play,
not Setup completion. This applies to every native Linux title, including XB1. For XB1 the title
boot never presses Start or loads a save, so the scripted pass is the way the menu and field
blocks enter Setup without the player visiting those screens. The native Windows target has no
headless discovery pass; its Play plan writes untranslated blocks to the Windows inbox for the
next Setup.

- **Opt-in.** `XC2_DISCOVERY_SCRIPT` naming an existing file, or
  `<install>/work/native/discovery.nxs`. With neither, Setup does nothing.
- **Stamp.** `work/native/discovery/discovery.stamp` holds the last pass signature (script bytes,
  `save/` tree, executable, build stamp). An unchanged signature skips the pass.
- **Save copy.** The pass copies `save/` to `work/native/discovery/save` and points
  `NXRT_FS_SAVE_DIR` at the copy; the real `save/` is only read.
- **Bound.** The install's own executable runs through the runtime test harness with
  `NXRT_TEST_WALL_TIMEOUT_S=85`, wrapped in a 90 s `run_bounded`; on expiry it kills only the
  process group it started. There is no retry loop.
- **Non-fatal.** A save-copy failure or a failed/timed-out run is logged and the step continues.
  Only explicit cancellation interrupts.

### Pipeline-key prepare coverage

`[nvn] pipeline_keys` (default `pipeline_keys.bin`, empty disables it) is appended by Play and read
by Setup and by the next Play's raster seeding. A record names the program's three code hashes and
the draw's rest state: polygon mode, depth-clamp and depth-neg-one flags.

- **Prepare state.** Next to `programs.bin`, `prepare.state` records the prepare key, counts and
  `complete: 1`. The key includes `scheme=5`, program count, recorded raster states, the effective
  build-set digest (each program at its recorded states or the default, plus whole-only and compute
  records), the GPU, driver, API, pipeline-cache UUID and `[nvn] spirv_salt`. A rerun with the same
  key and `complete: 1` is skipped. A change to the executable, the salt, the key path, the GPU, the
  driver, the pipeline-cache UUID or the scheme invalidates the preparation; a Play session that
  appends a key for a program and state the preparation already covers does not, because it adds no
  build unit. A key that adds a new program or raster state is prepared on demand by the runtime and
  does not block Play. Setup still runs the shaders step while that translation work is queued.
- **XB1 without an archive list.** Xenoblade 1 Definitive Edition translates blocks on demand, so
  it has no `programs.bin`. The preparation reads `pipeline_keys.bin` first and uses its recorded
  vertex/fragment pairs as the program list; an install that has never recorded a key has nothing
  offline to prepare and the translated cache is the whole shaders step. Once keys exist, the
  first Setup run records a preparation attempt. After that attempt, Play growth is incremental:
  appended keys or translated shaders do not make the step run again. A deleted record or an
  incompatible identity still does. A finished marker that built no pipelines is a pending
  prewarm, not a broken installation.
- **Compute pipelines.** A compute record names one compute shader. The preparation builds it whole
  from boot in the offscreen device, drops the handle and keeps the compiled blob in
  `pipeline_cache.bin`; the marker records `compute`, `compute_prepared`, `compute_missing` and
  `compute_failed`, and a new compute record invalidates a finished preparation. Play also records
  a compute shader's first dispatch and prewarms it on a worker before the next launch. A compute
  pipeline is never linked from graphics parts.
- **Pending prewarm.** The prewarm is a performance pass, not a readiness requirement. When it
  exits non-zero, faults in the driver's compiler or exceeds its 300 s bound, the launcher records
  `prepare.failure.json` with the reason and the inputs it consumed. Readiness then reports
  `PrecompilePending`: the translated cache is complete and Play is allowed, because `auto_prepare`
  performs the same pass on launch. The record stays valid through Play growth: appended programs
  or pipeline keys do not open a new attempt. A deleted program or key file, a changed executable,
  salt, cache identity or runtime preparation identity does, a successful pass removes the record,
  and Rebuild Shader Cache discards it with the rest of the cache.
- **Coverage.** The static program list is extended with key-file pairs that have a vertex and a
  fragment stage. Each such program's pre-raster part is built at its recorded raster states; its
  fragment part is built once. Every other program uses the default state. The part count is one
  fragment part per program plus one pre-raster part per recorded state, never a cross product.
- **Play seeding.** Play reads the same key file relative to its working directory and joins every
  recorded raster state to the live set, so the first draw does not learn it and does not queue
  every program against it. A missing key file seeds nothing.
- **Neutrality.** Seeding changes only which parts are built ahead. A part's key is still its exact
  module, layout and raster flags, so output and cache validity do not depend on the seed. Pacing
  keys are scheduling only.

## Game input normalization

The launcher's `.nup` import and the upstream engine disagree about dump roots. The launcher
extracts to `nup_dump/base/exefs`, `nup_dump/updates/<version>/` and `nup_dump/dlc/<id>/`
(`setup/dump.rs`, `setup/nup_session.rs`). Upstream `step_ingest` reads `--dump` as an ExeFS folder
itself or a folder holding `exefs/`; it does not look at `base/exefs`.

`setup::upstream_dump_arg(root)` returns `root/base` when `root/base/exefs` or `root/base/main`
exists, and `root` otherwise. `UpstreamPythonSetup::invocation` uses it for the dump argument; the
native doctor still receives the original root and accepts both shapes. No file is moved. The
parent folder stays visible: `find_romfs` and `find_ns2_upgrade_romfs` check the dump, its parent
and sibling `romfs`, and `link_dlc` checks the hint, its parent and sibling `dlc`, so `updates/`
and `dlc/` beside `base/` are found.

### Reusing the installed input

Once ingest has run, the installation owns `exefs/` and `romfs/`. On every start, game switch and
Refresh the launcher derives the input it already carries instead of asking for the game folder
again:

| State | Meaning |
|---|---|
| valid imported | the install's ExeFS/RomFS, or a retained `dump/` or `nup_dump/` root in flat or `base/` shape, passes the same module and archive checks ingest uses |
| derived only | the ingest evidence and a reusable lift or native link exist; maintenance can still run |
| needs attention | the root holds a partial installation; Setup asks for the game folder again with the exact reason |
| new needs input | nothing usable is installed |

The derived path is passed to the same pipeline, so the doctor and ingest steps still prove the
identity and Build ID. Nothing is copied or re-imported; a manual import is only needed when the
installation does not carry valid input. The rest of the launcher's input normalization is
unchanged.

## Native-host adapter patch (Linux)

`native-host.patch` is stacked on the Python-resolved copy and makes the pinned engine usable on a
native Linux host without changing its compilation work or its Windows path:

- `junction()` creates a directory symlink instead of `cmd /c mklink /J`. Ingest and `done` rely on
  this.
- `_redact_home()` writes `~` instead of `%USERPROFILE%` on Linux; it rewrites log text only.
- The package doctor does not execute the Windows Zig or `llvm-cxxfilt.exe`; the effective
  compiler is the launcher's native ELF Zig, and the log says `spirv-val not required in package
  mode` because `step_shaders_package` passes `--no-val`.
- The patched engine prefers a native ELF `XC2_PYTHON` and uses the bundled `python.exe` only on
  Windows.

## Optional translation stage

`xc2_setup.py` does not know about UNBURGER. The launcher adds one optional stage between `ingest`
and `lift`:

```text
package:  doctor → ingest → translation → lift → link → shaders → done
checkout: doctor → sources → runtime → ingest → translation → lift → link → done
```

`pipeline_steps(mode, translation)` encodes this order and makes `lift` require `translation`. The
stage is implemented by `launcher-unburger::UnburgerProvider`:

1. Read `exefs/main` and its NSO0 Build ID.
2. Select and download the newest compatible Switch 2 release (selection rules in
   [`UNBURGER.md`](UNBURGER.md)).
3. Validate archive name, `romfs/ub` layout, IPS framing, Build ID and SHA-256.
4. Import the archive into `mods/UNBURGER`, preserving its layout.
5. Enable it in `[mods] order` and set `[system] language = Japanese`, recording the previous
   value.
6. Validate the IPS against the Build ID again.
7. Run upstream `tools/mods/exefs_patch.py --exefs … --mods … --out build/exefs-patched --ini …`.

Lift then consumes `build/exefs-patched`; the vanilla `exefs/` directory is only read. The IPS
applier is not reimplemented in Rust. If a translation was selected but no hook was supplied,
Setup fails the `translation` step with `TranslationUnavailable` instead of skipping it.

## Game library

`launcher_core::game` owns the shared profile facts (`GameKind`, `GameProfile`, `NupLayout`,
UNBURGER metadata). Selecting a profile replaces the whole context: install root, Setup inputs,
manifests, config, mods, saves, logs, shader cache and remembered backend. A root recorded for one
game is refused for another profile.

All four titles have a native Setup path. The bullets describe the native Linux targets; on
native Windows, all four use the same profile facts and produce `<title>_boot.exe` beside the
matching `<prefix>_rt.dll` through the launcher-hosted engine, with `<install>/romfs` as the
content root for every title:

- XC2 uses `BaseDir` NUP layout, `xc2_boot`, the shared runtime with `NXRT_FS_ROMFS` at
  `game/romfs-301`, and the native ELF target in `runtime-native/targets/xc2ns2/`.
- XC3 uses `Switch2Dlc` layout, `xc3_boot`, its own ingest and RomFS resolution, the retail launch
  set (`XC2_301_BOOTPARAM`, `XC2_301_VAMM`), the Japanese language slot and `NXRT_AOC_DIR`. It links
  through `runtime-native/targets/xc3ns2/native/build_native_boot.sh`.
- XB1 uses `Switch2ProgramZero`, `xc1_boot` and the program index 0 RomFS. Its build script is
  `runtime-native/targets/xc1de/native/build_native_boot.sh`.
- XBX uses `Switch2Program` with a four-module ExeFS selected from the Switch 2 program title,
  `xcx_boot` and `romfs/sts.ard`. Its build script is
  `runtime-native/targets/xcxns2/native/build_native_boot.sh`; the ingest step validates every
  module Build ID, the coherent Switch 2 executable set and `sts.ard`, and finalisation verifies
  the native link.

The `.nup` flow identifies the package from its title table and the Switch 2 program's `main` NSO0
Build ID before extraction. A package that belongs to the other game prompts to switch profile and extracts into
that game's own root only after the switch.

## Setup page contract

The Setup page is ordered so every choice appears before the execution controls. Numbering is
computed from the visible sections, so a hidden section leaves no gap:

1. **Installation location**: folder, explicit-consent state, free space, existing-install import.
2. **Game source**: `.nup` package or dump folder; separate ExeFS+RomFS are under Advanced.
3. **Execution backend**: a prominent target choice with compile target and link step. On Linux
   the choices are Proton (XB2 only) and Native Linux; on a non-Linux host the native choice is
   Native Windows. A fresh profile defaults to Native Linux on Linux and Native Windows on other
   hosts. An explicit supported choice is preserved; a saved Proton choice for a title without a
   Proton target falls back to the host default with a notice. Choosing a backend only selects the
   target; it does not require the executable yet and never falls back to the other backend.
4. **Game version and components**: detected version, updates, DLC, compatibility.
5. **Translation and voice**: UNBURGER Re-translation Mod selected by default (latest compatible
   release), with Original game as an explicit reversible choice; release selection and the
   automatic Japanese language slot. XB2 also offers the English Voice Subtitles pack.
6. **Proton/compatibility**: only when the Proton backend is selected. Automatic newest compatible
   GE-Proton, an installed runner or an external read-only runner; download controls live here.
   On the native backend this section and the Proton/UMU surface are hidden, not disabled.
7. **Advanced**: collapsed by default; standard vs source build (checkout is the Linux source
   build; native Windows uses the portable package), ExeFS/RomFS, native link, ordered checklist.
8. **Installation summary**: every frozen choice, IPS-before-Lift and same-run voice install.
9. **Setup execution**: Start/Pause/Cancel/Resume, stage progress and an expandable log.

Pressing Start captures an immutable `SetupPlan` (source, translation, voice, language, Proton,
mode). While the request runs, the GUI refuses changes to those controls; the player must
Pause/Cancel and re-plan. The default plan selects the Re-translation Mod and its Japanese text
slot. Selecting Original game restores the previously recorded language. On XB2 the voice pack is
also selected by default and can be enabled or disabled independently. Setup installs the selected
mod (IPS before Lift) and, when selected on XB2, the voice JSON in the same run; failures are
reported.

The backend choice is also visible outside Setup: Overview shows the selected target, Compatibility
shows the selected backend's own capability report and the same readiness checks Play and Setup
read, and Play reads the same single `selected_backend` state. The Proton runner tables and the
Windows host-Zig link capability appear only for the Proton target; the native Linux and native
Windows targets report their own capability instead of the Proton host-Zig requirement. The
compile target stays on screen even when Proton controls are hidden.
