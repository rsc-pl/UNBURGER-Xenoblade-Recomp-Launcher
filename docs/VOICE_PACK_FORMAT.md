# Voice Pack Format: XC2 NS2 3.0.1

Voice packs are pure-text JSON files containing text and metadata only. The repository does not
distribute extracted game dialogue or audio as voice packs. Create packs from your own game data.

---

## 1. Location and naming

```text
<install>/
  xc2_boot  or  xc2_boot.exe
  voice_subtitles/
    en.json
    ja.json
    zh_hans.json
    zh_hant.json
    <any-code>.json
```

- Choose an installed voice pack by its filename stem. The launcher normalizes known language
  aliases and accepts custom codes containing 1-32 ASCII letters, digits, underscores or hyphens;
  imported filenames are normalized to lowercase.
- The runtime uses the configured `[xc2] voice_lang` value as the file stem, and the launcher
  lists every regular `.json` file in `voice_subtitles/`. A manually copied file must use the
  normalized lowercase stem so the selection resolves it.
- Only `en`, `ja` and `zh*` change the overlay's own label language; other codes use Latin labels.
- Audio-track agnostic: Japanese and English voice tracks emit the same Wwise event names.

The launcher imports a `.json` file or a `.zip` containing one or more `.json` files (at the
archive root or under `voice_subtitles/`). A pack can also be copied manually into
`<install>/voice_subtitles/`. The importer validates a non-empty `cues` object before copying.

---

## 2. Top-level object

Valid UTF-8 JSON (BOM optional) with:

| Field | Required | Meaning |
|---|---|---|
| `cues` | **yes** | non-empty object; event name or decimal cue id → cue |
| `speakers` | no | voice id → speaker metadata; built-in metadata is the fallback |
| `meta` | no | descriptive metadata; the launcher reads `display_name`, `language` and `pack_version` for pack information |

The runtime reads `speakers` and `cues`; it ignores `meta` entirely.

---

## 3. `speakers.<voice_id>`

| Field | Type | Required | Description |
|---|---|---|---|
| `name` | string | yes | display name on the card/banter bar, localised for the pack |
| `role` | string | no | `driver` or `blade` |
| `partner_id` | integer | no | partner's numeric VoiceID (`0` if none) |
| `element` | string | no | `fire`, `water`, `wind`, `earth`, `elec`/`electric`, `ice`, `light`, `dark`, or empty |
| `color_hex` | string | no | `#RRGGBB` or `#RRGGBBAA`; default `#38BDF8` |

---

## 4. `cues.<event_name>`

Keys are Wwise event names (`voice_CCKKNNVV_Play`, e.g. `voice_01050101_Play`) or decimal cue ID
strings.

| Field | Type | Required | Description |
|---|---|---|---|
| `speaker_id` | integer | **yes** | numeric VoiceID matching `speakers` (main cast 1-28, Rare Blades 31-59, Common Blades 61-80, DLC Blades 501-506, Iira 701-709) |
| `priority` | integer | no | `0` story/post-battle/exploration (bottom bar); `1` high-priority tactical combat (left cards); `2` ambient combat chatter (left cards, `voice_density = full`); `3` suppressed non-verbal grunts. Default `2` |
| `tag` | string | no | `Break`, `Topple`, `Launch`, `Smash`, `SpecialReady`, `AggroWarning`, `LowHPHelp`, `HealPotion`, `Banter`, or empty |
| `duration_sec` | number | no | display duration hint; `0` = auto from text length |
| `text_full` | string | **yes** | spoken line |
| `text_compact` | string | no | short tactical summary; fallback if `text_full` is empty |

Example:

```json
{
  "speakers": {
    "1": { "name": "Example Driver", "role": "driver", "partner_id": 11,
           "element": "fire", "color_hex": "#3B82F6" }
  },
  "cues": {
    "voice_01050101_Play": {
      "speaker_id": 1,
      "priority": 1,
      "tag": "Break",
      "duration_sec": 2.4,
      "text_full": "Example tactical battle callout.",
      "text_compact": "Example short summary."
    }
  }
}
```

---

## 5. `meta` (optional)

The launcher reads `display_name`, `language` and `pack_version` for pack information. Without
`display_name` the file stem is shown. Packs are sorted by stem. `format_version` or
`schema_version` selects the file schema (section 9); `pack_version` describes the pack release
and does not select a schema. Other descriptive keys do not affect import validation unless
covered by the format rules, for example `quality`, `verified`, `upstream`, `upstream_note`,
`bridge`, `root_source`, `updated`, `proofread_scope` and `note`. Any additional field is
preserved, not rejected.

---

## 6. Rendering facts

- `[xc2] voice_subtitles` enables the overlay (boolean).
- `[xc2] voice_lang` selects the file stem.
- `[xc2] voice_max_lines` defaults to `3`; cards grow to fit.
- `[xc2] voice_debug` defaults to `false`; it logs triggered event names to help authors map keys.
- Width follows the script: CJK/kana/Hangul count as two half-width units, everything else as one.
  Long lines wrap; only a line that still overflows is truncated with `...`. A combat card holds
  roughly 210 units; the bottom bar roughly 270.

`[xc2] voice_density` selects `full`, `balanced` or `minimal` (default `full`); section 10 lists the
values in the settings table.

---

## 7. Runtime neutrality

Packs are runtime-neutral text keyed by game events. `launcher-core` keeps the directory in the
shared layout (`crates/launcher-core/src/voice.rs`) and validates the document plus the file-stem
safety (sections 8-9), so every execution backend reads the same packs without copying them.

---

## 8. Import contract

The launcher exposes one manager API (`launcher-core::voice::VoiceManager`) and one GUI page.
Listing, import, activation, settings and deletion all go through that manager, so the Play page
entry point and the Voice Subtitles page cannot drift apart.

Accepted inputs:

1. **One loose `.json`**: validated, then copied to `voice_subtitles/<sanitized-stem>.json`.
2. **A `.zip`** containing one or more packs at the archive root or under `voice_subtitles/`.
   A packaging wrapper folder (for example `MyPack/`) is stripped; `voice_subtitles/` is a
   semantic root and is never stripped. A `README`/`README.md`/`README.txt` is accepted and
   ignored; every other non-JSON member is ignored. Only `*.json` members are installed.

Stem rule (upstream `sanitize_voice_lang_stem`): trim, lower-case, keep ASCII alphanumerics,
`_` and `-`, reject an empty result or more than 32 characters. `en_unburger` stays
`en_unburger`; `EN (UNBURGER)` becomes `enunburger`. A manually copied file is not renamed by the
launcher; use this normalized lowercase stem as the filename so the selection resolves it.

Safety limits, matching the mod importer's rules:

| Limit | Value |
|---|---|
| ZIP entries | 10,000 |
| Uncompressed archive | 128 MiB |
| One pack | 64 MiB |
| Cues | 1,000,000 |
| Speakers | 100,000 |

Absolute paths, `..`, backslashes, symlinks, duplicate archive members and duplicate stems are
rejected before anything is written. ZIP import is **all-or-nothing**: if any selected JSON is
invalid, no pack is installed. A file is written with mode `0644`; nothing from an archive is
executed.

An existing stem is a conflict unless the caller explicitly requests replacement. A replacement
captures the previous file in a temporary backup and restores it if a later write fails; the
backup is discarded after success. `save/`, `mods/`, other packs and unrelated `nxrt.ini` lines
are never touched.

## 9. Validation and schema versions

A pack is valid when:

- the document is a UTF-8 JSON object (a single UTF-8 BOM is tolerated);
- `cues` is a **non-empty object**;
- every cue is an object with `speaker_id` (integer) and `text_full` (string);
- optional cue fields have the documented type: `priority` is an integer `0..=3`, `tag` and
  `text_compact` are strings, `duration_sec` is a number;
- `speakers`, when present, is an object whose entries each have a non-empty `name` string;
- optional speaker fields (`role`, `partner_id`, `element`, `color_hex`) have the documented
  types;
- `meta`, when present, is an object.

Schema version detection checks a top-level `format_version`, then a top-level `schema_version`,
then `meta.format_version`, then `meta.schema_version`. The value may be an integer (`1`) or a
string whose leading major number is `1` (`"1"`, `"1.0"`, `"1.3"`, `"v1"`). A missing version means
version 1, the only format upstream has produced. **Any major version other than 1 is rejected**
with `UnsupportedVersion { found, supported: 1 }` and nothing is imported. A future pack format
must be implemented explicitly instead of being half-read.

`meta.pack_version` is the pack release (for example `1.3`), not the schema version. It is shown
as metadata and never used to accept or reject a pack.

Invalid packs already sitting in `voice_subtitles/` remain visible in the manager's list with a
per-file error, so the page can explain the problem. They cannot be activated through
`VoiceManager::activate` and are never repaired or rewritten by the launcher.

## 10. Settings and active pack

The manager reads and writes exactly the upstream keys, preserving unknown lines, comments and
other sections:

| Key | Values | Default |
|---|---|---|
| `[xc2] voice_subtitles` | `0`/`1` | `1` |
| `[xc2] voice_density` | `full`, `balanced`, `minimal` | `full` |
| `[xc2] voice_lang` | base label or installed stem | `zh_hans` |

`voice_lang` normalisation is reused from the registry:
`zh_cn`/`zh-cn`/`zh_hans`/`zh-hans` → `zh_hans`, `zh_tw`/`zh-tw`/`zh_hant`/`zh-hant` → `zh_hant`,
`jp` → `ja`; any `[a-z0-9_-]{1,32}` custom stem is kept, and an unsupported value falls back to
`zh_hans`. The active pack is always the file stem named by `[xc2] voice_lang`; selecting a row in
the GUI writes that key. The separate `voice_subtitles` toggle stays independent, so turning
captions off does not uninstall or deselect a pack.

## 11. Location and update behaviour

Packs live in the shared tree (`<install>/voice_subtitles/`, `StorageLayout::shared.voice_subtitles`)
and are runtime-neutral. Launcher/runtime replacement only rewrites platform artifacts
(`build/native/` and `work/native/`, `build/native-windows/` and `work/native-windows/`, or the
upstream package files); it never moves `voice_subtitles/`. Every backend reuses the same installed
packs.

Deletion is scoped to exactly one regular file `voice_subtitles/<stem>.json`. Directories,
symlinks, other extensions and any path outside the root are refused. Deleting the active pack
removes the file but leaves `voice_lang` untouched; the page then shows the missing active stem
instead of silently rewriting settings.

## 12. Play-page action

`play.open_voice_dir` opens `<install>/voice_subtitles/` (created on demand) through
`launcher-core::shell::open_voice_dir`. The GUI never constructs a process; the platform shell
opener opens the folder (`xdg-open` on Linux, `ShellExecuteW` on Windows). Unit tests use a fake
`Opener` and assert the exact path.
