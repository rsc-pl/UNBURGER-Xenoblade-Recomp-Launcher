# Launch contract

This page defines how a built artifact is started. Setup builds an artifact; the execution backend
only starts it. The same `LaunchPlan` shape is used by the read-only preview, Play and the
headless shader steps, so the preview cannot diverge from the real launch.

## Install shape

| Item | Proton package (Linux, Xenoblade 2) | Native Linux | Native Windows |
|---|---|---|---|
| Run directory | install root | install root; Xenoblade 2 uses `<install>/work/native` | install root |
| Executable | `<install>/xc2_boot.exe` | `<install>/xc2_boot`, `xc3_boot`, `xc1_boot` or `xcx_boot` | `<install>/xc2_boot.exe`, `xc3_boot.exe`, `xc1_boot.exe` or `xcx_boot.exe`, beside `<prefix>_rt.dll` |
| ExeFS | patched rule below | patched rule below; Xenoblade 2 passes the bare name `exefs` from `work/native` | patched rule below, passed as an absolute path |
| RomFS | `<install>/game/romfs-301` | `<install>/romfs`, or the resolved player RomFS for Xenoblade 1, 3 and X | `<install>/romfs` |
| Shared data | `exefs/`, `romfs/`, `mods/`, `save/`, `voice_subtitles/`, `nxrt.ini`, `launch.env` | same shared paths | same shared paths |
| Manifest | `<install>/build/install-manifest.json` with a non-empty `link` | `<install>/build/native/install-manifest.json` with `link` and artifact identity | `<install>/build/native-windows/install-manifest.json`, agreeing with the shared `build/install-manifest.json` |
| Logs | `<install>/work/logs` | `<install>/work/native/logs` | `<install>/work/native-windows/logs` |
| Prefix or state | per-install Wine prefix `<install>/compatdata/pfx` | state at `<install>/work/native/state` | state at `<install>/work/native-windows/state`; no Wine prefix |

A source checkout is not launched by the native backends.

`effective_exefs` selects the patched ExeFS only when both `build/exefs-patched/m3_state.json` and
`build/exefs-patched/main` exist and the state does not record `active: false`. A state without an
`active` key is treated as active. A metadata-only or module-only patch directory is never
selected, and a malformed state document is rejected by Setup and readiness instead of choosing
either tree. The same rule is used by the plan, the GUI cards and the pending-rebuild hash.

## Runner selection (Proton backend)

`backend::selection::resolve` chooses the runner. Its priority order is documented once in
[`PROTON_MANAGER.md`](PROTON_MANAGER.md#backend-integration). This section describes the runner
words the launch plan produces from that selection.

An explicit `runner` value is split like a shell: whitespace separates, `'...'` and `"..."`
group, and a backslash escapes the next character outside quotes (inside double quotes only before
`"`, `\`, `$` and a backtick). When the Steam backend is selected, the Steam root is found under
`~/.local/share/Steam`, `~/.steam/steam`, `~/.steam/root` or the Flatpak path by reading
`libraryfolders.vdf`; `Proton Experimental` is preferred, otherwise the newest `Proton N.N` by
numeric segments. `PROTON_DIR` pointing at a folder with `proton` overrides the search.

Steam selection sets `STEAM_COMPAT_DATA_PATH=<install>/compatdata` and
`STEAM_COMPAT_CLIENT_INSTALL_PATH=<steam root>` as environment assignments. Its runner words have
this shape:

```text
[<library>/steamapps/common/<runtime>/_v2-entry-point --verb=waitforexitandrun --]
<proton-dir>/proton waitforexitandrun
```

The runtime entry point is added only when `toolmanifest.vdf` names `require_tool_appid` and the
matching `_v2-entry-point` exists.

The first resolved runner word is the program; the remaining words are placed before the game
executable and its arguments. Runner-owned values such as `PROTONPATH`, `GAMEID`, `WINEPREFIX` and
`STEAM_COMPAT_CLIENT_INSTALL_PATH` are carried as plan environment assignments rather than as
leading `NAME=value` arguments. The resolved runner words are always prepended by `ProtonBackend`:
the upstream engine reads them but does not prepend them, and a Windows PE cannot start on Linux
otherwise. The game's own arguments and environment are unchanged.

## Environment

Child processes inherit the launcher environment. The plan removes the names in `env_remove` and
applies its runtime assignments and explicit overrides on top; it does not clear the environment.
There is no shell.

- `GAMEID=0` is set for `umu-run` when neither the plan nor the runner words define it.
- `STEAM_COMPAT_MOUNTS` is set for a container runner when absent. It lists paths the game reads
  (run directory, ExeFS, RomFS, saves, shader cache, launcher assets) that are outside `$HOME`,
  `/mnt`, `/media` and `/run/media`.
- `NXRT_LAUNCHER_DIR` points at the folder holding `upscalers/` and `fonts/`.

The Proton package plan sets:

| Variable | Value |
|---|---|
| `NXRT_LOG` | `<install>/work/logs/play-<stamp>.log` (the same path as `--log`) |
| `NXRT_INI` | `<install>/nxrt.ini` |
| `NXRT_SYSTEM_LANGUAGE` | `[system] language` when non-empty |
| `NXRT_XC2_FPS` | `[xc2] fps`: `0`/`30` → `0`; `31..240` → value; otherwise `60` |
| `NXRT_NVN_PRESENT_INTERVAL_HZ` | `0`/`30` → `30`; `31..240` → value; otherwise `60` |
| `NXRT_FS_ROMFS` | `<install>/game/romfs-301` |
| `NXRT_FS_SAVE_DIR` | `<install>/save` |
| `NXRT_NVN_SHADER_CACHE` | `<install>/shader_cache/spirv` |
| `NXRT_NVN_DUMP_MISSING` | `<install>/work/missing` |
| `NXRT_NVN_ONDEMAND` | `0` (the Windows PE cannot spawn the native Linux harness; misses are recorded for Setup) |
| `NXRT_AOC_DIR` | `<install>/game/dlc-301` when the directory exists |
| `launch.env` | every `KEY=VALUE` line; lines starting `#` are skipped |
| safe mode | `NXRT_FS_MODS=__safe_mode_no_mods__` |

The order is shared defaults (including safe mode when requested), then `launch.env`, then
runner-owned variables from the compatibility selection, then explicit request overrides. Later
entries replace earlier ones.

Package arguments are `--exefs <dir> --link host --gfx window --log <log>`. `PlaySession` creates
the log directory and the `play-<stamp>.log` and `.err.txt` files before spawning the child.

`plan` is pure. It may probe the filesystem, but it does not spawn, create a prefix or refresh
files. Start-up actions belong to `PlaySession` and to `ExecutionBackend::prepare`.

## Native Linux backend, Xenoblade 2

```text
program = <install>/xc2_boot
args    = --exefs exefs --link host --gfx window|headless --log <install>/work/native/logs/play-<stamp>.log
cwd     = <install>/work/native
```

The unchanged boot opens ExeFS members as `exefs + "\" + module`. On Linux that resolves only
against the literal `work/native/exefs/<module>` links the native build creates; an absolute POSIX
`--exefs` makes the boot look for a single file and exit before the first frame. `prepare`
recreates those links for the effective ExeFS and creates `work/native/state`; it never creates a
Wine prefix.

- `NXRT_FS_ROMFS` is `<install>/romfs`. `NXRT_FS_SAVE_DIR`, `NXRT_NVN_SHADER_CACHE` and `NXRT_INI`
  are the shared paths, so mods, saves and the cache are identical to the Proton route.
- `NATIVE_BASE_ENV` carries the measured retail defaults: `XC2_301_BOOTPARAM`,
  `XC2_301_VAMM`, `XC2_301_OPUS`, `XC2_301_AUDIO`,
  `NXRT_PROCESS_SYSTEM_RESOURCE_SIZE=0x6000000`, `NXRT_TITLE_DISPLAY_VERSION=3.0.1`,
  `NXRT_IPC_STUB_RESULT=0`, `NXRT_MEMORY_LIMIT_GB=24`, `NXRT_XC2_FPS=60`,
  `NXRT_NVN_PRESENT_INTERVAL_HZ=60`, `NXRT_NVN_QUAD_SPLIT=16`, `NXRT_NVN_EARLYZ_FS=auto`,
  `NXRT_NVN_EARLYZ_MASK=1`, `NXRT_NVN_FRONT_FACE_MODE=2` and the supported-language list.
  `NXRT_PROCESS_SYSTEM_RESOURCE_SIZE` is load-bearing: without it `GetInfo(16)` is 0, VAMM's
  allocator stays null and the boot faults before naming a block. `launch.env` and explicit
  overrides still win over the defaults.
- `NXRT_FS_MODS` is absolute, because a relative `mods` would resolve under `work/native`.
- Proton, UMU, Wine and `STEAM_COMPAT_*` assignments and `XC2_SHADER_HARNESS` are filtered from
  the environment the plan constructs; the inherited environment otherwise remains as described
  above.
- Readiness requires the ELF magic on `xc2_boot` and a valid `link` and artifact identity in the
  native manifest. The Windows manifest and `xc2_boot.exe` are not consulted.

## Native Linux backend, Xenoblade 3

```text
program = <install>/xc3_boot
args    = --exefs <effective-exefs> --link host --gfx window|headless --log <log>
cwd     = <install>
```

The XB3 boot differs from XB2 in three ways:

- It takes an **absolute** effective ExeFS path and runs from the install root: `build/exefs-patched`
  while a code patch is active, otherwise `<install>/exefs`. The XB3 build does not create the
  literal `work/native/exefs/<module>` links.
- The retail launch set is required and has no player-facing alternative:
  `XC2_301_BOOTPARAM=1`, `XC2_301_VAMM=1` and `NXRT_NVN_FRONT_FACE_MODE=2`. The Japanese
  language slot is set explicitly and `NXRT_AOC_DIR` is set when the add-on root is found.
- RomFS comes from the player's own `romfs_source()` (a `nup_dump/romfs` folder or a
  `<dump>/dlc/<title>/romfs` symlink), not the XB2 `game/romfs-301` junction.

The plan applies `launch.env` after the measured set and then explicit overrides, and filters
Proton, Wine, UMU and `STEAM_COMPAT_*` assignments and `XC2_SHADER_HARNESS` from the plan
environment. Readiness requires the `xc3_boot` ELF, the native
manifest `link`, and a workflow with no missing mandatory artifact. Present rate is part of the
contract: Xenoblade 3 advances its logic by a fixed 1/60 s per presented frame, so 30 Hz is half
speed. The backend sets `NXRT_XC2_FPS` and `NXRT_NVN_PRESENT_INTERVAL_HZ` from `[xc2] fps` with the
same mapping XB2 uses, which outranks the boot body's 30 Hz ini fallback.

## Native Linux backend, Xenoblade 1 Definitive Edition

```text
program = <install>/xc1_boot
args    = --exefs <install>/build/exefs-patched --link host --gfx window|headless --log <log>
cwd     = <install>
```

The XB1 boot takes an absolute `--exefs build/exefs-patched` and runs from the install root. RomFS
comes from the player's own `romfs_source()` and `NXRT_AOC_DIR` is set when the title's add-on root
exists. The boot installs the three SDK-level corrections itself. Beyond the shared file paths, the
Japanese language slot and the shader-cache location, the backend pins
`NXRT_NVN_FRONT_FACE_MODE=2` (no flip): the runtime default rejects the title's one-sided terrain
and part of the party as back faces. The title facts carry the game's own 60 Hz present rate. The
backend adds no separate `NXRT_NVN_PRESENT_INTERVAL_HZ` override, so `launch.env` and explicit
overrides remain the only source above the title default. Readiness requires the `xc1_boot` ELF,
the native manifest `link` and current lift records for the staged ExeFS.

## Native Linux backend, Xenoblade X Definitive Edition

```text
program = <install>/xcx_boot
args    = --exefs <install>/build/exefs-patched --link host --gfx window|headless --log <log>
cwd     = <install>
```

The XBX boot takes an absolute `--exefs build/exefs-patched` and runs from the install root. Its
ExeFS is the four-module set (`main`, `sdk`, `subsdk0`, `rtld`); the readiness check refuses a
mixed or incomplete set before a plan is returned. RomFS comes from the player's own
`romfs_source()` (`<install>/romfs`, or the extracted `nup_dump/romfs`), and `NXRT_AOC_DIR` is set
when `dump/dlc`, `nup_dump/dlc` or `game/dlc-301` exists. The plan pins the Japanese text slot
(`NXRT_SYSTEM_LANGUAGE=Japanese`) that the UNBURGER release requires. It sets no front-face or
present-rate variable: those are the title's own runtime defaults, not values transplanted from
another title. Readiness requires the `xcx_boot` ELF, the native manifest `link` and current lift
records for the staged ExeFS.

## Native Windows backend

```text
program = <install>/<title>_boot.exe
args    = --exefs <effective-exefs> --link host --gfx window|headless --log <install>/work/native-windows/logs/play-<stamp>.log
cwd     = <install>
```

The native Windows executable is a PE32+ x86-64 image linked against the per-title runtime DLL
(`xc2_rt.dll`, `xc3_rt.dll`, `xc1_rt.dll` or `xcx_rt.dll`) beside it. Capability requires package
mode, a valid PE32+ x86-64 executable with console or GUI subsystem, and a native Windows manifest
whose artifact matches the executable on disk. It also requires the effective ExeFS modules, the
`<install>/romfs` content, a current lift that agrees with the shared `build/install-manifest.json`,
and the package identity checks when the portable package is discoverable. A checkout install and
a non-PE file are refused.

- The plan runs from `<install>`, passes the absolute effective ExeFS path, and sets `NXRT_LOG`,
  `NXRT_INI`, `NXRT_SYSTEM_LANGUAGE` when non-empty, `NXRT_XC2_FPS`,
  `NXRT_NVN_PRESENT_INTERVAL_HZ`, `NXRT_FS_ROMFS` (`<install>/romfs`), `NXRT_FS_SAVE_DIR`,
  `NXRT_NVN_SHADER_CACHE`, `NXRT_NVN_DUMP_MISSING` (`work/native-windows/missing`),
  `NXRT_LAUNCHER_DIR` and `NXRT_FS_MODS` (`<install>/mods` or the safe-mode sentinel).
- `NXRT_AOC_DIR` is set when the title's add-on root is found. For Xenoblade 2 a normalized
  `game/dlc-301` or raw add-on folder is accepted only when it contains a direct `<16-hex>/romfs`
  add-on and is not the Switch 2 upgrade pack. The other titles use their shared title helpers.
- The shared native base environment is inserted for keys not already set; the Xenoblade 2
  display-version and supported-language keys are omitted for the other titles so their own runtime
  profiles remain in force.
- `launch.env` is read when the caller supplies no map, then explicit request overrides are
  applied. Proton, Wine, UMU and `STEAM_COMPAT_*` variables, `LD_LIBRARY_PATH`, `LD_PRELOAD`,
  `LD_AUDIT` and `XC2_SHADER_HARNESS` are removed from the plan environment; the inherited
  `LD_LIBRARY_PATH` and `LD_PRELOAD` names are removed at process creation.
- `NXRT_NVN_SHADER_HARNESS` points at a verified win-x64 harness from
  `<install>/work/native-windows/harness`, the launcher's `share/shader-harness` or the package's
  `share/shader-harness` when one is present.
- `prepare` creates only `<install>/work/native-windows/state`. No Wine prefix, Proton runner or
  UMU process is used.

## Paths the game resolves itself

The runtime reads `nxrt.ini` from its working directory unless `NXRT_INI` overrides it. The log path
is resolved as `NXRT_LOG`, then `[log] path`, then `--log`; the launcher sets both `NXRT_LOG` and
`--log` so a session log is always available.

## Play service

`launcher-gui` never constructs a process. Pressing Play calls
`launcher-core::app_service::PlaySession::start` with the `LaunchTarget`, the `LaunchRequest` used
for the preview, an `Arc<dyn ExecutionBackend>` and an explicit install root.

The start path is synchronous up to spawn, so every refusal is visible before a child exists:

1. **Install root selection**: a start without an explicitly chosen install root is refused before
   any process is created. `XC2_INSTALL_ROOT`, a folder picker or the saved launcher configuration
   provides that choice; the process working directory is never used as an implicit root.
2. **Executable**: the backend capability must be available (`ExecutableMissing` otherwise).
3. **Double launch**: a process-wide claim keyed by the run directory is `AlreadyRunning` while a
   session for that install is alive; it is released when the worker ends.
4. **Backend and plan**: an unavailable backend or a plan failure is reported, never faked. The
   backend's `prepare` step creates the Proton prefix or the native state directory before spawn.
5. **Log files**: the selected backend's log directory (`work/logs`, `work/native/logs` or
   `work/native-windows/logs`) is created and `play-<stamp>.log` (also the plan's `NXRT_LOG`) and
   `play-<stamp>.err.txt` are opened.
6. **Spawn**: `program`, separate `args`, `cwd`, `env`, `env_remove` and the inherited environment
   are applied through the platform process host. On Linux the child starts in its own process
   group; on Windows it is created suspended, assigned to a Job Object with kill-on-close, and then
   resumed. Stdout and stderr are piped.

While it runs, the service publishes an immutable `PlaySnapshot` for the GUI's 250 ms polling
subscription: state (`Running`, `Complete`, `Failed`, `Cancelled`), pid, exit code, the last 200
lines of each stream, and an error or stop note.

Stop sets a cancellation flag. On Linux, the worker sends `SIGTERM` to the negative PID of its own
process group, waits up to 500 ms, then sends `SIGKILL` and reaps the child. On Windows, the worker
terminates the session's Job Object, waits up to the same 500 ms grace period, calls
`TerminateProcess` if the child is still alive, and reaps it. Neither path scans for processes or
runs `killall` or `wineserver -k`, so other game sessions and unrelated processes are untouched.

The game also ends itself without the launcher's Stop. A window close request raises the platform
quit flag, and the F1 overlay's **Quit game** button raises the same flag after a confirmation
popup that warns about unsaved progress. A window close is honoured only while `[play] quit_on_close`
is on (the default). `play.cpp` checks the flag at a frame boundary (`quit_if_requested`); a title
without a frame-update hook lets the input service consume it. The exit path saves dirty settings,
flushes the pipeline cache and logs, writes a trace result when one is active, and terminates with
code 0. This is a normal quit, distinct from the launcher's Stop cancellation.

The service tests use controlled child processes to cover install-root refusal, argument and
environment propagation, stream separation, exit codes, spawn failure, cancellation of only the
session's process tree and double-launch rejection. A retail game is not required by those tests.

## Proton prefix and runner resolution

`backend::selection::resolve` is the single resolver used by `ProtonBackend::discover`, the
shader and prefill wrappers, Setup and the GUI. Priority:

1. the runner marked `active` in the managed manifest, otherwise the newest managed version;
2. an explicit `runner` command line or `PROTON_DIR`;
3. `umu-run` with an explicit `PROTONPATH`, otherwise UMU's default;
4. Steam Proton only after an explicit Steam backend choice;
5. `wine`.

There is no silent Steam fallback. If nothing matches, availability fails and Play/Setup stay
disabled with the reason.

Prefix contract:

```text
WINEPREFIX             = <install>/compatdata/pfx
STEAM_COMPAT_DATA_PATH = <install>/compatdata
```

This is the Steam `compatdata/<appid>/pfx` shape and is consistent for UMU and a direct Proton
start. An advanced `WINEPREFIX` overrides it and its parent becomes the compat data root. Nothing
is written to a global Proton or UMU path. Runners and tools stay shared; each install that uses
the Proton backend gets its own prefix.

`ProtonBackend::prepare` runs before the first spawn: it creates the compat directories, copies a
legacy `<install>/prefix` once (preserving symlinks and permissions, keeping the old tree as a
backup and writing `prefix-migration.json`), never touches `save/`, and reports `initialised` only
when `system.reg` exists. The session log records the resolved backend, version, executable, cwd,
arguments and prefix variables so a report shows which prefix a session used.
