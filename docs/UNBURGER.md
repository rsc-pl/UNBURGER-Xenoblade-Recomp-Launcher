# UNBURGER re-translation

The launcher supports the optional UNBURGER re-translation mod for Xenoblade 2, Xenoblade 3,
Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition. It is a first-class
Setup choice, not a manual post-Setup procedure: when selected, Setup installs the mod, applies its
IPS to a staging ExeFS copy and then lifts the patched modules, all in the same run. The provider
lives in `launcher/crates/launcher-unburger/` and is reached from core through the
`TranslationHook` trait, so `launcher-core` does not depend on the crate.

| Title | Provider repository | Required game version | Required text slot | Mod directory |
|---|---|---|---|---|
| Xenoblade 2 | `rsc-pl/Xenoblade-2-Unburger` | `3.0.1` | `Japanese` | `mods/UNBURGER` |
| Xenoblade 3 | `rsc-pl/Xenoblade-3-Unburger` | `3.0.0` | `Japanese` | `mods/UNBURGER` |
| Xenoblade 1 Definitive Edition | `rsc-pl/Xenoblade-DE-Unburger` | `2.0.0` | `Japanese` | `mods/UNBURGER` |
| Xenoblade X Definitive Edition | `rsc-pl/Xenoblade-X-DE-Unburger` | `2.0.0` | `Japanese` | `mods/UNBURGER` |

Xenoblade X Definitive Edition uses the same Switch 2 archive shape: a `romfs/ub` text override
and one ExeFS IPS, staged under `mods/UNBURGER`, with the IPS applied before the native lift. The
provider installs no audio and renames no content. Selection and the reference releases are
described below.

Xenoblade 1 Definitive Edition uses its own provider in `launcher-unburger`. Setup selects the
newest compatible release from `rsc-pl/Xenoblade-DE-Unburger`, or a local archive, validates the
Switch 2 structure and the IPS Build ID, stages the RomFS override and IPS under `mods/UNBURGER`,
switches the language slot and records the digest. Setup applies the IPS before the native lift, so
the linked game runs with the retranslation. The archive covers the main story and Future Connected.

The launcher never bundles translated data, never advertises a current upstream release as part of
its own version, and never executes a script from an archive. It contacts only the official GitHub
repositories.

## Selection

A ZIP is never selected because it is first, newest, largest or the only asset. Adapters classify
assets by their real names and then inspect the archive. Every provider uses the same edition
classifier, which accepts both the long `Switch2`/`Switch1` and the short `SW2`/`SW1` forms
case-insensitively. A hyphen or underscore separator is required between the repository stem, the
edition marker and the version. The classifier never treats one edition as the other:

Xenoblade 2:

- Translation asset stem `xenoblade-2-unburger-switch2-` or `xenoblade-2-unburger-sw2-`, and voice
  asset stem `xenoblade-2-voice-subtitles-unburger-switch2-` or
  `xenoblade-2-voice-subtitles-unburger-sw2-`.
- Switch 2 layout: at least one `romfs/ub/*.bdat` and one `exefs/<build-id>.ips`, and no
  `romfs/bdat/*` entry.
- The IPS Build ID must match the installed `exefs/main` NSO0 Build ID (exact, trailing-zero or
  prefix match; a 40-hex IPS stem matches a 64-hex NSO Build ID).

Xenoblade 1 Definitive Edition:

- Translation asset stem `xenoblade-1-de-unburger-sw2-` or `xenoblade-1-de-unburger-switch2-`
  (the matching Switch 1 stem is never a candidate).
- Switch 2 layout: at least one `romfs/ub/*.bdat` and one `exefs/<build-id>.ips`. `romfs/bdat/gb`
  belongs to the Switch 1 archive and is rejected.
- The IPS Build ID must match the installed XB1 `main` Build ID `BB7B2F62784F5FAA1282AA5F5C61EF168763DCD7`.
  The V0.2.0 reference release archive is `Xenoblade-1-DE-Unburger-SW2-0-2.zip`, SHA-256
  `18abd804d7e05fd629a9f0b8209476999adeea29a76e15769eaf94eebc1016ab`, with 60 BDAT files and a
  55-record IPS. A different archive is accepted only when its structure and Build ID are valid.

Xenoblade X Definitive Edition:

- Translation asset stem `xenoblade-x-de-unburger-sw2-` or `xenoblade-x-de-unburger-switch2-`
  (the matching `sw1`/`switch1` stem is never a candidate).
- Switch 2 layout: at least one `romfs/ub/*.bdat` and one `exefs/<build-id>.ips`; the Switch 1
  `romfs/mod/bdat` tree (`exefs/subsdk9` and `main.npdm`, no IPS) is rejected.
- The IPS Build ID must match the installed XBX `main` Build ID
  `CECD404955035A51747C746CFA652E10D3EBBBB2`. The V0.5.0 reference release archive is
  `Xenoblade-X-DE-Unburger-SW2-0-5-0.zip`, SHA-256
  `0f7cca0660d66f6f60f810af8163a7fa84ba49df1278fc99462ca842bf7ce739`, with 1,802 BDAT files and
  one classic IPS. A different archive is accepted only when its structure and Build ID are valid.

Xenoblade 3:

- Translation asset stem `xenoblade-3-unburger-sw2-` or `xenoblade-3-unburger-switch2-` (the
  matching Switch 1 stem is never a candidate).
- Switch 2 layout: `romfs/bdat/ub/*.bdat` plus `romfs/bdat/ub/sortkey.bin`. `romfs/bdat/gb` and
  `romfs/bdat/jp` belong to other editions and are rejected.
- The IPS32 Build IDs must target the installed XB3 `main` Build ID. For the v0.5.0 reference
  release (`Xenoblade-3-Unburger-Switch2-0.5.0.zip`, SHA-256
  `49b815135395c849767d30c2e682a996955734b91db000faa0c6729a509a7c53`) the provider also checks the
  archived bytes and size against the recorded values. Selection for any other release uses that
  release's metadata and the same layout and Build ID rules.

Selection walks releases newest-first and, for each, probes only the real Switch 2 assets. A
compatible archive from an older release is used when the newest is incompatible. Two compatible
Switch 2 archives in one release abort, and a release set with only Switch 1 or generic archives
aborts; neither case falls back or guesses. A local archive is validated by the same structure and
Build ID rules before it is accepted.

## Archive layout and safety

Xenoblade 2, Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition Switch 2:

```text
Xenoblade 2 Unburger SW2/          # one packaging wrapper may be stripped
  romfs/ub/*.bdat                  # dedicated ub directory, bytes preserved
  exefs/8BEF68ED…E2E2.ips          # IPS32, 64 records
```

Xenoblade 3 Switch 2:

```text
Xenoblade 3 Unburger SW2/
  romfs/bdat/ub/*.bdat             # XB3 Switch 2 BDAT override
  romfs/bdat/ub/sortkey.bin
  exefs/<build-id>.ips
```

Extraction writes regular files and never sets an executable bit. Absolute paths, `..`,
backslashes, symlinks, hard links, special files, duplicates and oversized payloads are rejected.
The archive's SHA-256 is computed and stored; a GitHub digest is checked when present. The vanilla
`exefs/`, `romfs/` and `game/` trees are read only. The installed mod is always `mods/UNBURGER`.

## Setup order

The upstream pipeline is `doctor → ingest → lift → link → shaders → done`. With a translation,
`pipeline_steps` inserts `translation` after `ingest` and makes `lift` depend on it, so Setup
applies the IPS before lift. The translation stage:

1. reads `exefs/main` and its NSO0 Build ID;
2. selects and downloads one compatible Switch 2 release, or validates a local archive;
3. validates archive name, layout, IPS framing, Build ID and SHA-256;
4. imports the archive into `mods/UNBURGER` transactionally;
5. enables it in `[mods] order` and sets `[system] language = Japanese`, recording the previous
   value;
6. validates the IPS against the Build ID again;
7. runs the upstream `tools/mods/exefs_patch.py` with `--out build/exefs-patched`.

Lift then consumes `build/exefs-patched`. The only IPS applier is the upstream Python script; the
Rust provider adds read-only pre-flight validation and the process bridge, and never writes patch
bytes itself. This preserves the upstream NSO0 segment handling, LZ4, segment hashes and
`m3_state.json`/`m3_pending.json`/`m3_applied.json` contract.

If a translation is selected but no provider was supplied, Setup fails the step with
`TranslationUnavailable`; it is never silently skipped. With Original game selected, the
`translation` step is absent and the upstream order is unchanged.

## Language slot

UNBURGER requires the Japanese runtime text slot:

```ini
[system]
language = Japanese
```

`ja` and `JP` are not accepted aliases. The recomp keeps archived Japanese text; UNBURGER replaces
that slot. On first enabling install the provider records the previous value. Updating or
reinstalling while enabled does not overwrite it with `Japanese`. Disable and uninstall return a
`LanguageRestore` decision: if the player changed the slot after installation, the provider offers
the previous and current values instead of overwriting. `validate` warns when the mod is enabled
but the slot is not Japanese. Japanese audio is recommended but independent of the text slot.

## Runtime interface terminology

The in-game interface the runtime draws has its own English terminology variant, independent of
the game's `[system] language` slot, the voice language and the F1 menu language. It is resolved
from the configuration at start-up and revalidated when the controls file changes, in this order:
`[ui] terminology` (or `NXRT_UI_TERMINOLOGY`) when set to `unburger` or
`standard`; otherwise the effective applied translation; otherwise standard English. "Effective
applied" means the `mods/UNBURGER` folder is present, `[mods] disabled` does not contain it and
`[mods] pending_rebuild` does not hold it back: the same files the RomFS mount uses. A Setup
selection that has not been applied does not change it.

Xenoblade 2 has a per-title catalog of stable semantic keys
for the character, outfit, wardrobe and navigation terms the runtime draws itself; a missing or
unknown key keeps the standard text, so official wording is never overwritten. Xenoblade 3's
runtime interface draws no game names, so its catalog is empty and standard English already matches
the translation's wording. Chinese interface text is unchanged, and switching between English and
Chinese never enables or disables the translation.

The catalog holds display text only. Character keys, outfit values, model paths, mod folder names
and configuration keys keep their stored values, so a terminology change does not invalidate a
wardrobe selection, a mod or a saved configuration.

## Lifecycle after Setup

Xenoblade 2 provider (`UnburgerProvider`):

| Action | API | Behaviour |
|---|---|---|
| Install | `install(package, enable)` | transactional staging, backup and restore on failure |
| Enable / disable | `enable()` / `disable()` | keeps files; disable sets `[mods] disabled` |
| Update | `update(package, enable)` | translation-only fast path when the IPS is unchanged |
| Reinstall | `reinstall(enable)` | cached archive, SHA-256 re-verified |
| Rollback | `rollback(enable)` | previous official archive from the cache |
| Uninstall | `uninstall(restore_language)` | removes only `mods/UNBURGER` |
| Check / select | `fetch_releases()` / `select(…)` | strict Switch 2 rule |
| Compatibility | `validate()` | Build ID, IPS, language, patch state |
| Conflicts | `conflicts()` | RomFS overlap and ExeFS IPS Build ID collision |
| Recovery | `recover()` | removes interrupted staging; restores the newest backup |

Xenoblade 3 provider (`Xb3Provider`):

| Action | API | Behaviour |
|---|---|---|
| Install or update | `install(package, enable)` | transactional; stages a text-only widening of `main` so the upstream patcher can place both code caves |
| Disable | `disable()` | removes the applied patch, keeps files |
| Uninstall | `uninstall(restore_language)` | removes `mods/UNBURGER` and the mod entry |
| Check / select | `fetch_releases()` / `select(…)` | strict Switch 2 rule |
| Recovery | `recover()` | removes interrupted staging |

Xenoblade 1 Definitive Edition provider (`Xb1Provider`):

| Action | API | Behaviour |
|---|---|---|
| Install | `install(package, enable)` | stages the validated RomFS override and IPS under `mods/UNBURGER` |
| Enable / disable | `set_enabled(paths, enabled)` | keeps the files; disable clears the `[mods]` entry |
| Update | `update(package, enable)` | a RomFS-only change keeps the staged ExeFS, lift and link; a changed IPS set invalidates the staged patch state and lift records for the next Setup |
| Uninstall | `uninstall(paths, restore_language)` | removes `mods/UNBURGER`, restores the language it changed and invalidates the staged build |
| Check / select | `check_update(manual, now)` / `select(…)` | strict Switch 2 rule, own repository and release cache |
| Validate | `validate(paths)` | RomFS override, IPS presence and enabled state |

Xenoblade X Definitive Edition provider (`XcxProvider`):

| Action | API | Behaviour |
|---|---|---|
| Install | `install(package, enable)` | stages the validated RomFS text override and IPS under `mods/UNBURGER` |
| Enable / disable | `set_enabled(paths, enabled)` | keeps the files; disable clears the `[mods]` entry |
| Update | `update(package, enable)` | a RomFS-only change keeps the staged ExeFS, lift and link; a changed IPS set invalidates the staged patch state and lift records for the next Setup |
| Uninstall | `uninstall(paths, restore_language)` | removes `mods/UNBURGER`, restores the language it changed and invalidates the staged build |
| Check / select | `check_update(manual, now)` / `select(…)` | strict Switch 2 rule, own repository and release cache |
| Validate | `validate(paths)` | RomFS override, IPS presence and enabled state |

Xenoblade 2 distinguishes a translation-only update
(same IPS hash: `compile_state = link_state = NotRequired`) from an IPS change (only modules whose
patch hash changed are invalidated, using `m3_state.json`). An enable patches the modules that
gain a patch; a disable returns them to vanilla. A changed game Build ID is rejected until the
metadata and installed executable validate. The link policy is native Linux Zig when the doctor
reports it available; otherwise planning fails with a visible error and never falls back to Windows
Zig under Proton.

Deferred finalization is owned by the launcher: after the native executable and the manifest `link`
entry are verified, `setup::finalize::finalize_link_state` promotes `build/m3_pending.json` to
`build/m3_applied.json` and clears `[mods] pending_rebuild`. A reused verified link during resume
promotes it too; Refresh and readiness never trigger the promotion.

## Updates

The Overview fact row shows whether the installed UNBURGER release is current, and the Mods page
offers a check and an update. A check reads release metadata only and never downloads a package.

- An automatic check runs when a translation is installed and reuses the per-repository release
  cache for one hour. While the cache is fresh and its timestamp is not in the future it answers
  without contacting the release index. A corrupt, wrong-repository, old-schema or future-dated
  cache is ignored and fetched again. A manual check bypasses a fresh cache and performs a new
  request. A cache write failure is reported but never hides a release fetched in the same check.
- Only a newer stable release with a real Switch 2 translation asset is offered. Both the GitHub
  prerelease flag and the tag must identify a stable release for a stable installation; a
  prerelease is considered only when the installed version is itself a prerelease.
- A pinned installation keeps its pinned release and a local archive is never replaced by a
  repository release. Both still discover and report a newer compatible official release, which
  their policy does not offer as an update.
- Force Update sits beside the normal update. It bypasses the discovery cache and the download
  cache, selects the newest compatible official release even when the installed version is current,
  and can reinstall the same version when the asset was replaced without a version bump. It keeps
  the enabled state, language, voice settings and unrelated mods, and uses the same transactional
  install and content-difference maintenance as a normal update. A pinned or local installation
  needs explicit confirmation before it is replaced; after a confirmed Force Update the installation
  follows the latest compatible release again. A failed download, validation or install leaves the
  existing payload unchanged.
- A disabled installation still reports a newer release; applying the update keeps it disabled.
- A network or API failure is reported as a failed check, never as "up to date". A previously
  cached available release survives a failed refresh.
- Applying an update needs explicit consent and is refused while a game is running. It uses the
  same transactional provider path as an install and compares the installed payload with the
  selected archive before writing anything.
- A RomFS-only change replaces the mod payload and keeps the lift, link and shader artifacts. A
  subtitle-only change keeps every compiled artifact. A changed effective ExeFS patch set replaces
  the patch payload, invalidates only the affected lift and link outputs and marks them pending; the
  next Setup re-lifts and re-links those modules, and refreshes the shader preparation only when the
  executable changes. The installed language decision, enabled state and voice language are
  preserved. The Xenoblade 1 Definitive Edition provider applies the same rule to its staged ExeFS:
  the next Setup re-applies the new IPS before it lifts and links.

## Download and install session

`launcher-unburger/src/session.rs` provides `UnburgerInstallSession`. It owns a worker thread and
publishes an immutable snapshot (running, state, selected package, summary, error), and is generic
over an installer trait: production uses the provider with the real HTTP client, tests inject a
fake so no socket or subprocess opens.

Install and cancel are enabled only with an explicit install root, network allowed, no running
worker or game, and a selected compatible release or local archive. Every disabled state names its
cause, and Original is refused with a concrete reason. Consent and the running-game check happen
in core before the worker starts. Cancellation is checkpoint-based because the HTTP client has no
per-byte callback: a cancel after selection performs no install write and leaves the manifest
untouched.

## Manifest

Each provider writes one `unburger` key in the upstream `build/install-manifest.json` (the XB3
provider writes its own install manifest). The other keys are preserved, and the write is atomic.
The key records provider and repository, target game version and Build ID, installed release
version, asset name and URL, archive/payload/RomFS SHA-256, per-IPS file/Build ID/hash/record
count, mod name and enable state, required language, install time, patched ExeFS hashes and module
list, compile and link state, and the language decision. `previous` keeps the prior official
installation for rollback; `voice` records the optional voice pack.

Authoritative state is not duplicated:

| Fact | Authoritative location |
|---|---|
| Build, lift, link and shader inputs | upstream install manifest top-level keys |
| Patched module hashes and applied patches | `build/exefs-patched/m3_state.json` |
| Pending link | `build/m3_pending.json`, promoted to `m3_applied.json` after a verified link |
| UNBURGER source, version, archive, IPS and language | the `unburger` key |

## English voice subtitles (Xenoblade 2)

- Discovered only from published release assets matching
  `xenoblade-2-voice-subtitles-unburger-switch2-*` or `xenoblade-2-voice-subtitles-unburger-sw2-*`.
- The translation works without a voice pack. The pack is independent and optional.
- Only `voice_subtitles/*.json` is extracted; the pack's README and other files are ignored.
- Enabling it writes `voice_subtitles/unburger_en.json`, `[xc2] voice_subtitles = true` and
  `[xc2] voice_lang = unburger_en`.
- If a release has no voice asset, the page shows none. No URL is fabricated.

## Compatibility and safety

| Check | Behaviour |
|---|---|
| Edition | name, structure and IPS must all be Switch 2 |
| Game version | base target is `3.0.1` (XB2), `3.0.0` (XB3) or `2.0.0` (XB1 and XBX); unknown versions are rejected until metadata and the executable validate |
| Build ID | the IPS must target the installed `main` NSO0 Build ID |
| IPS format | `PATCH`/IPS32 framing, non-empty records, complete footer |
| Patched content | applied only to `build/exefs-patched`; vanilla ExeFS is read-only |
| RomFS layout | `romfs/ub` for XB2, XB1 and XBX; `romfs/bdat/ub` plus `sortkey.bin` for XB3 |
| Archive safety | no traversal, absolute paths, symlinks, duplicates or executables; entry and size caps |
| Integrity | SHA-256 always stored, GitHub digest checked when present, archive cached by hash |
| Transaction | staging, backup and restore; `recover()` cleans interrupted staging |
| Writes | only `mods/UNBURGER`, the owned INI keys and `build/` |

## Tests

The crate's tests use synthetic archives and a fake HTTP client. They cover classification of the
real asset names, selection order, fallback to an older compatible release, abort for Switch 1-only
or ambiguous sets, local archive validation, traversal and duplicate rejection, IPS/build-ID
mismatch, transactional install, enable/disable, translation-only versus IPS update, rollback,
language decisions, conflict detection and interrupted-install recovery. The session tests cover
successful install summary, selection error, cancel before write, install error, denied consent,
running game and Original refusal.

A deterministic translated-text check in the running game needs a retail dump, a display and the
recomp runtime. The file and IPS checks above do not verify in-game rendering.
