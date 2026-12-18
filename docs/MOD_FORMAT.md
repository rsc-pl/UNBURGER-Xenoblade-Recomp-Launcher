# Mod format

The launcher reads mod metadata and runtime settings from the installed game tree. The repository
ships no game data, mods, cheats or generated asset tables; tools read the player's own dump
locally.

---

## 1. Xenoblade 2 target contract

The examples in this page use Xenoblade 2, Nintendo Switch 2 Edition, retail 3.0.1. The other
supported titles use their own profile values (application id, Build ID and archive name).

| Item | Value |
|---|---|
| Game | Xenoblade 2, Nintendo Switch 2 Edition, retail **3.0.1** |
| Application ID | `0100E95004038000` (shared base Title ID with NS1; not sufficient to identify NS1) |
| `main` build ID (16 hex) | `8BEF68ED1EEBC24B` |
| `main` build ID (40 hex) | `8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2` |
| `common.bdat` tables | XB2 NS2 3.0.1: **926**; NS1 2.0.2/2.1.0: **844** and is rejected. XBX compares with its installed data; XB3 and XB1 are validated structurally. |

---

## 2. Folder layout

The example uses the Xenoblade 2 application id, Build ID and `bf2.ard`; other titles substitute
their profile values.

```text
mods/
  <ModName>/
    mod.json                    optional metadata and declarative options
    romfs/                      loose RomFS files; override matching bf2.ard entries
    exefs/                      .ips / .pchtxt code patches (requires a link rebuild)
    cheats/
      8BEF68ED1EEBC24B.txt      Atmosphère DMNT cheats for 3.0.1 main
```

Emulator-style layouts are also accepted by the importer:

```text
atmosphere/contents/0100E95004038000/{romfs,exefs,cheats}
contents/0100E95004038000/...
0100E95004038000/...
atmosphere/exefs_patches/...
```

- **Load order:** top of the list is highest priority (`#1` wins). Higher mods override lower mods
  per file; there is no automatic file merge.
- **RomFS overlay:** loose `mods/<name>/romfs/<logical_path>` files override matching entries
  inside the title's archive in memory (for Xenoblade 2, `bf2.ard`, raw or stored-zlib `xbc1`
  tail slices). The archive is not repacked.
- **No separate ResourceSizeTable:** archive sizes come from each 24-byte `bf2.arh` entry; loose
  sizes come from synthesized RomFS tables.
- **ExeFS code patches** are applied to a staging copy (`build/exefs-patched`), never to the
  vanilla dump. Applying them invalidates only changed modules and requires Setup to re-lift and
  re-link.
- **Intake:** a dropped ZIP or folder is imported through the same core importer as the file
  picker, and every mod row has an "Open folder" action scoped to `mods/<name>`. Runtime DLLs from
  `runtime/` are deployed beside the executable by `native_artifacts::deploy_runtime_dlls`; only
  DLLs this launcher previously shipped are ever removed.

---

## 3. `mod.json`

Optional. Observed fields:

```json
{
  "name": "Better UI",
  "version": "1.0",
  "game": "3.0.1",
  "author": "AuthorName",
  "description": "Short description shown in the mod drawer.",
  "options": {
    "style": {
      "label": "HUD Style",
      "type": "select",
      "default": "clean",
      "values": {
        "clean":   { "label": "Clean",   "path": "opts/clean" },
        "classic": { "label": "Classic", "path": "opts/classic" }
      }
    }
  }
}
```

`options` values point at alternative subtrees. No other `mod.json` schema is documented upstream;
unknown fields are not interpreted by the launcher.

---

## 4. Cheats (Xenoblade 2 example)

- Path: `cheats/8BEF68ED1EEBC24B.txt` (Atmosphère DMNT format; the XB2 3.0.1 `main` Build ID).
- **Memory cheats** (types `5`, `7`, `6`) take effect at runtime.
- **Code cheats** (type `0`, writes to `main.text`) are applied to the staged ExeFS by Setup and
  require a rebuild of the selected executable.
- NS1 cheat pointers are invalid for 3.0.1. Renaming an NS1 file is not a port; each
  `main + offset` pointer must be re-verified against the player's 3.0.1 `main` NSO.
- NS1 60 FPS/RRS/dynamic-resolution patches must not be ported: FPS, resolution scaling, FSR/DLSS
  and frame generation are native settings, and patching dynres records causes a black screen.

---

## 5. Runtime keys

| Key | Meaning |
|---|---|
| `[fs] mods` (`NXRT_FS_MODS`) | mods root; a non-existent path disables RomFS mods and runtime cheats |
| `[mods] order` | highest priority first |
| `[mods] disabled` | disabled mod names |
| `[mods] pending_rebuild` | code-patch state waiting for Setup to finish |

Safe mode (`NXRT_FS_MODS=__safe_mode_no_mods__`) skips RomFS mods and runtime cheats without
editing `nxrt.ini`. ExeFS code patches already compiled into the selected executable still apply
until the mod is disabled or removed and Setup is run again.

The native Linux plan for Xenoblade 2 runs the boot from `<install>/work/native` (the unchanged
boot resolves its literal `exefs\<module>` links there), so Play passes `NXRT_FS_MODS` as the
absolute `<install>/mods`. The Xenoblade 1 Definitive Edition, Xenoblade 3 and Xenoblade X
Definitive Edition native plans and the native Windows plan run from the install root and pass the
absolute `<install>/mods`. Safe mode passes the sentinel `__safe_mode_no_mods__` instead. The
Proton backend runs from `<install>`, where the default relative `mods` already names the same
folder.

---

## 6. Launcher status indicators

| Colour | Meaning |
|---|---|
| Green `Active` | confirmed in the latest `nxrt.log` / `play-*.log` with no warnings; shows replaced/override counts |
| Yellow `Active with warnings` / `Not verified yet` / `Rebuild needed` | unmatched paths, lower-priority conflicts, not yet run, or waiting for Setup |
| Red `Inactive` | empty folder, an invalid data container, a Switch 1 tree on a Switch 2 title, or a table count that differs from the title's installed data |
| Gray `Disabled` | unchecked by the player |

Category badges summarise touched areas: `Data / BDAT`, `UI / Menu`, `Models / Textures`,
`Maps / Shaders`, `Audio / Video`, `Archive`, `Code patch`, `Cheats`, `Other assets`.

---

## 7. Deliberately unsupported

- Arbitrary runtime DLL/engine hooks.
- Mid-session mod swapping.
- Automatic binary conversion of NS1 `common.bdat` or code offsets.

---

## 8. Runtime neutrality

The mod tree is runtime-neutral: it is read by the game build, not by Proton. `launcher-core`
keeps `mods/` in the shared layout (`crates/launcher-core/src/mods.rs`) and reports an ExeFS patch
as a rebuild that Setup performs. Every execution backend reuses the same folder and format.

---

## 9. UNBURGER as a first-class mod

UNBURGER uses the normal mod folder rather than a private format:

```text
mods/UNBURGER/
  romfs/ub/*.bdat          # dedicated Switch 2 BDAT directory, never bdat/jp
  exefs/<build-id>.ips     # applied by tools/mods/exefs_patch.py to the staging ExeFS
```

It is listed in the same `[mods] order` / `[mods] disabled` keys as any other mod and is enabled
first by the provider. Its required language is `[system] language = Japanese`, recorded with its
previous value so disable/uninstall can offer a restore. The provider adds no second patch engine
and no second manifest: `m3_state.json` and the upstream `build/install-manifest.json` remain
authoritative, with provider facts under one `unburger` key. See `docs/UNBURGER.md`.

---

## 10. Import, safety and rollback

The launcher accepts a ZIP archive or a folder and always copies it into `mods/<name>/`; it never
runs anything from the archive. Extraction mirrors the UNBURGER extractor:

- absolute paths, `..`, backslashes, colons, tabs and newlines in entry names are rejected;
- symlinks and other special files are rejected, both in ZIP entries and in a source folder;
- duplicate logical paths (for example `a/b` and `./a/b`) are rejected;
- at most 100 000 entries and 2 GiB uncompressed bytes;
- files are written `0644`, directories `0755`, so an executable bit inside an archive cannot be
  used to launch a script.

A single packaging folder around `romfs/`, `exefs/`, `cheats/`, `atmosphere/`, `contents/`, `aoc/`
is stripped. Import is staged under a hidden directory inside `mods/` and renamed into place only
after validation. A replacement captures the previous folder and restores it if extraction or
validation fails. Deleting a mod removes only `mods/<name>/` and its entries in the mod state
files; it never touches `save/`, a game dump or `build/`.

## 11. Code-patch formats (`exefs/` or `atmosphere/exefs_patches/`)

Both formats are read-only validated in Rust and applied by the upstream
`tools/mods/exefs_patch.py` through the launcher's process adapter; no archive script is executed.

### IPS / IPS32

- Header `PATCH` with an `EOF` footer, or `IPS32` with an `EEOF` footer.
- Records are 3-byte (IPS) or 4-byte (IPS32) offsets, a 2-byte size, payload; size `0` is an RLE
  record with a 2-byte count and one value byte.
- The target Build ID is carried by the filename, for example
  `8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2.ips`. A 40-hex prefix (or the full 64-hex ID) matches
  the `main` NSO0 Build ID; a 16-hex prefix only matches when the remaining ID bytes are zero.
- Framing, record presence and the Build ID are checked before Setup is allowed to apply the file.

### PCHTXT

```text
@nsobid-8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2
@enabled
04000000 00001000 00000001
@stop
```

- `@nsobid-<id>` carries the target Build ID (required).
- `@enabled` / `@disabled` gate the records; `@stop` ends the file.
- A file with no Build ID or no enabled record is ignored, not silently applied.
- The same Build ID match rule as IPS applies.

A patch whose Build ID does not match any ExeFS module is reported as **unmatched** and is not
compiled into the executable.

## 12. Archive record override and DLC LayeredFS

- Loose BDAT/archive overrides live under `romfs/`, including `romfs/bf2.ard/` directories and
  `.arh`/`.ard` files. They are detected as `ARH/ARD` records and layered over the matching
  `bf2.ard` entry; the archive is never repacked on disk.
- `common.bdat` and `common_ms.bdat` are opened read-only. The container layout is detected from
  the header: XB3 and XBX store `BDAT`, a version, the table count and the declared size; XB2 and
  XB1 store the table count, the declared size and the offset array first. The declared size,
  offset array, table bounds and table magics are checked before any count is compared.
- A data file is compared with the selected title's own copy when the launcher can read it. XBX
  reads `bdat/common.bdat` and the active language's `common_ms.bdat` through `sts.arh`/`sts.ard`.
  XB2 keeps its pinned 926-table 3.0.1 contract because the launcher has no `bf2.arh` reader. A
  different count is rejected with the title and version named; a title without a reader is not
  judged by another title's count.
- A Switch 1 XBX tree (`romfs/mod/bdat`, `exefs/subsdk9` and `main.npdm`, no IPS) is rejected on
  the Switch 2 edition. The table count is identical (704) in both editions, so the structure
  decides. An ExeFS IPS is not required for a RomFS-only mod.
- DLC LayeredFS is a second title tree, not base-game data:
  `aoc/<DLC-title-id>/romfs/...` (or `atmosphere/contents/<DLC-title-id>/romfs/...`). It is shown
  as `DLC LayeredFS` and is not merged with the base-game RomFS path namespace.

## 13. Persistent state files

### `.mod_choices.json`

Written next to `mod.json` choices under the mods root:

```json
{
  "Better UI": {
    "style": "clean",
    "hd": false
  }
}
```

A boolean option stores `true`/`false`; a select option stores the chosen value key. Only values
declared by the mod's `mod.json` are accepted; saving an unknown option or value is an error.

### `.cheats_enabled.tsv`

One `<mod-folder>\t<cheat-title>` line per enabled cheat, with a comment header. A cheat title is
only accepted when the mod's cheat file for the current Build ID actually contains that section.
Code cheats are separated from runtime memory cheats so a toggle can mark the `main` module
pending rather than claiming an instant effect.

## 14. Conflicts and rebuild

- **RomFS conflict:** two enabled mods provide the same lowercase logical path. The mod earlier in
  `[mods] order` wins; the later mod is reported as losing that path. There is no automatic merge.
- **ExeFS conflict:** two enabled mods target the same module (the module is selected through the
  patch Build ID). Patches are applied in priority order; the collision is reported as
  `exefs/<module>`.
- **Incremental rebuild:** for every module the manager derives a desired fingerprint from the
  ordered enabled sources and compares it with `build/m3_applied.json` and the
  `build/exefs-patched/m3_state.json` facts. Only modules whose fingerprint changed are affected;
  `[mods] pending_rebuild` records the mods waiting for Setup, and Setup owns the actual link.
  The launcher reports a rebuild as applied only after Setup writes the applied state. After a
  link is verified for the selected title and backend (the title's executable and a non-empty
  `link` in that platform manifest: `build/install-manifest.json` for Proton,
  `build/native/install-manifest.json` for native Linux, or
  `build/native-windows/install-manifest.json` for native Windows), Setup promotes
  `build/m3_pending.json` to `build/m3_applied.json` and clears `[mods] pending_rebuild`; a reused
  verified link does the same. The shared `pending_rebuild` flag is cleared only by a verified
  backend link, so a native finalization does not clear a Windows manifest entry (or vice versa),
  and Refresh and readiness only read these files.
- **Backup and rollback:** configuration and state writes go through a sibling temporary file with
  a backup that is restored on failure. Import, enable/disable, option/cheat writes and delete all
  use the backup guard for the file or folder they replace.
