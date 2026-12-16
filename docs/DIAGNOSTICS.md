# Diagnostics, Reports and Log Tail

The diagnostics module is `launcher/crates/launcher-core/src/diagnostics.rs`. The GUI page is a
thin read-only renderer in `launcher/crates/launcher-gui/src/` (`model.rs`, `app.rs`, `view.rs`,
`message.rs`).

**Core rule:** collecting or viewing diagnostics never starts a process, never writes to the
install, and never reads data outside the paths named below. Export is a separate, explicit call.

---

## 1. Report contents

`collect_diagnostics(&DiagnosticRequest) -> DiagnosticReport` (schema 1) produces these sections:

| Section id | Contents |
|---|---|
| `versions` | launcher version, upstream runtime version (`PAYLOAD-VERSION`), active GE-Proton, required game version of the selected title (`3.0.1` for Xenoblade 2, `3.0.0` for Xenoblade 3, `2.0.0` for Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition) |
| `backend` | selected backend, availability, reason, capability details, launch-plan notes where available |
| `setup` | setup log tail (including the orchestrator's `discovery:` and `pipeline:` progress lines), install manifest presence, ExeFS/RomFS/executable presence |
| `config` | checked setting count, invalid values, unmanaged keys, missing config files, parse errors |
| `mods` | mod summary, total/enabled/invalid counts, per-mod notes |
| `voice` | voice pack summary, total/enabled/invalid counts, per-pack notes |
| `proton` | managed GE-Proton manifest summary (versions, active, integrity notes) when a manifest path is supplied |
| `unburger` | UNBURGER manifest summary (installed/target/language/voice) when present |
| `system` | OS name/version, kernel, architecture, GPU name/driver from read-only sources |
| `logs` | capped tails for setup, play and stderr logs (plus the Proton log where known) |

`DiagnosticReport::plain_text()` renders a stable human report; `to_json()` is the machine form.
Both are deterministic except for `generated_at`.

### Version rules

- `read_payload_version(path)` returns the first non-empty line of `PAYLOAD-VERSION`, up to 128
  characters. A missing/empty/oversized file is `None`, rendered as unknown.
- The active GE-Proton version comes from the managed manifest; without one it is
  `not configured`.
- The target game content version is the required version of the selected title
  (`GameProfile::required_game_version`): `3.0.1` for Xenoblade 2, `3.0.0` for Xenoblade 3 and
  `2.0.0` for Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition. It is not inferred
  from a dump or from the install directory name.

### System facts (read-only, no process)

`SystemProbe` reads:

- `/etc/os-release` for `PRETTY_NAME` (fallback `NAME`/`ID`),
- `/proc/sys/kernel/osrelease` (fallback `uname`),
- `std::env::consts::ARCH`,
- `/sys/class/drm/card*/device/{vendor,device}` with a small vendor map, plus the bound driver name
  when readable.

A missing/unreadable source yields `unknown` or `None`. No `lspci`, `vulkaninfo`, `glxinfo`,
Proton, Python or game process is executed. Tests inject a fake `SystemProbe` so they do not depend
on the host.

## 2. Log tail and filters

```rust
let tail = read_log_tail(path, 200, &LogFilter::level(LogLevel::Error));
```

- `LogLevel::{Error, Warn, Info, Debug}`; `LogLevel::matches` recognises common prefixes
  (`ERROR`, `WARN`/`WARNING`, `INFO`, `DEBUG`/`TRACE`) case-insensitively.
- `LogFilter { level, search }`: `search` is a case-insensitive substring match. `LogFilter::all()`
  keeps every line.
- `LogTail` reports `path`, `lines`, `total_lines`, `truncated` and `error`.
- The reader keeps only the last `max_lines` **matching** lines. It never rewrites, truncates or
  rotates the file. A directory or unreadable file is an `error`, not an empty success.
- Default UI tail: `DEFAULT_LOG_TAIL = 200`.
- The GUI keeps `log_query` and `log_level` in `DiagnosticsView`; changing either re-reads the log.
  There is no live follow/tail-f mode.

GUI controls: a text filter, a level pick list (`all levels`, `errors`, `warnings`, `info`,
`debug`) and a **Refresh** button that rebuilds the report from read-only files. Nothing on the
page mutates the install; in particular there is no export button (export is core API only).

### 2.1 Shader preparation and discovery lines

The shader pipeline writes ordinary text logs, so the same tail/filter reads them. The report
never starts the discovery pass, the prefill or the translator; it only shows lines a Setup run
already wrote. The default report still tails only the setup, play and stderr logs (§1); the
shader logs below are available to the same `read_log_tail` when a caller supplies their path.

| Log | Stable lines |
|---|---|
| `work/native/logs/prefill.log` | the mandatory headless prefill (120 s bound) and its block/dump lines |
| `work/native/logs/discovery.log` | the opt-in scripted pass's runtime log (`NXRT_LOG`); its `result.json` and shots are under `work/native/discovery/out/` |
| `work/native/logs/prepare.log` | `nvn.gpl: key file...`, `prepare: key file covers...`, `nvn.gpl: raster states from the key file...`, pipeline preparation timing |
| `work/setup.log` | orchestrator progress, including `discovery: running... up to 90 s`, `discovery: ended...`, `discovery:... (non-fatal)`, and `pipeline: precompiled...` |
| `work/native/logs/play-<stamp>.log` | `nvn.gpl: prep mode:...` (the effective `[nvn] prep_mode` at boot; a later F1 change logs `prep mode -> ... (live; queued work kept)`); with `[nvn] rt_readback_log = 1`: `rt_cpu_readback: texture... copy N: value (low..., high...)` (the CPU-visible 1x1 luminance values) |

Every row above names a path under the installation's `work/` directory. The runtime rows use the
path the launcher and the Setup engine pass as `NXRT_LOG`; `work/setup.log` is the engine's own
progress log. A direct runtime run that does not set `NXRT_LOG` falls back to `nxrt.log` in its
working directory; that file is a scratch log, not an installation artifact, and it must stay out of
a source export or package.

The pipeline preparation reports its key-file coverage in those lines: `nvn.gpl: key file...` names
the key-file records/programs/raster states, `prepare: key file covers...` names how many programs
were prepared at recorded states versus the default, and
`nvn.gpl: raster states from the key file:...` confirms the Play-side seed when the file adds a
state beyond the default. With no key file the seed and coverage lines are absent and preparation
keeps the default state only (`prepare.state` then counts the static program list at that state);
that is a valid configuration, not an error. When an optional prewarm exits non-zero or times out,
`shader_cache/prepare.failure.json` records the reason and the inputs; the next line says
`pipeline: ... (non-fatal; the runtime prepares on launch)`. The coverage and seeding semantics are
in [`SETUP_PIPELINE.md`](SETUP_PIPELINE.md#pipeline-key-prepare-coverage). Diagnostics only reads
these lines; it never runs a prepare, prefill or discovery pass.

The optional discovery pass is off unless the install drops `work/native/discovery.nxs` or sets
`XC2_DISCOVERY_SCRIPT`; when active, its scratch save copy lives under `work/native/discovery/`
(it only reads `save/` to make that copy, never writing it). See the discovery and pipeline-key sections of
[`SETUP_PIPELINE.md`](SETUP_PIPELINE.md) for the contract. A diagnostic report does not need that pass: the log tail simply
shows what was written.

## 3. Export

```rust
let outcome = export_zip(&report, &layout, destination, &ExportOptions::default())?;
let outcome = export_tar_gz(&report, &layout, destination, &options)?;
```

| Option | Default | Meaning |
|---|---|---|
| `include_saves` | `false` | include `save/` under `player/save/` |
| `overwrite` | `false` | replace an existing destination archive |
| `max_log_lines` | `5000` | per-log cap in the archive |

Archive layout:

```text
report.json          full DiagnosticReport
report.txt           human-readable report
logs/<name>.log      capped log tails
manifests/<name>.json raw Proton/UNBURGER manifests that exist
player/save/...      only with include_saves = true
```

Rules:

- `romfs/`, `exefs/`, game dumps, executables and the upstream payload are **never** exported.
- Save data is opt-in. Without consent nothing under `save/` is read.
- An existing destination is refused unless `overwrite` is set; the exporter will not clobber an
  arbitrary user file by default.
- Entry names are validated; absolute paths and `..` are rejected.
- The archive is written to the destination; the install is not touched.
- `ExportOutcome` reports archive path, entries, bytes and skipped items.

The writer is a small internal ustar/ZIP implementation; diagnostics does not depend on a `tar`
crate.

## 4. GUI wiring

`DiagnosticsSources` lets the composition root supply facts it already discovered:

```rust
DiagnosticsSources {
    proton_manifest: Some(&proton.manifest_path),
    upstream_version: read_payload_version(&payload_root.join("PAYLOAD-VERSION")).as_deref(),
    capability: capability.as_ref(),
    target: Some(&target),
}
```

`refresh_diagnostics(app)` rebuilds the report and re-applies the current log query/level. It
only reads files and updates view state; it does not start a worker.

## 5. Tests

- `cargo test -p launcher-core --offline diagnostics`: report sections, unknown versions, manifest
  summaries, config validation, mods/voice counts, system probe, log tail/filter, export contents,
  save consent, overwrite refusal, corrupt archive rejection, safe entry names.
- `cargo test -p launcher-gui --offline --test view_model`: `diagnostics_use_the_core_layout`,
  `diagnostics_log_tail_is_read_only_and_filters_without_touching_files`,
  `about_facts_match_the_packaged_shell`.
- `cargo test -p launcher-core --offline --test negative_paths`: cross-cutting negative paths
  including export-overwrite refusal and offline manifests.

Tests use temporary directories and injected probes; they do not read `$HOME` or open a socket.
