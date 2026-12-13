# NUP reference: add-on titles and zstd frames

This document describes the `.nup` container that the launcher accepts and the extractor in
`launcher/crates/launcher-core/src/setup/dump.rs`. The launcher parses the container itself; it
does not ship or execute the Python tool that was used as the format reference.

## Container layout (NUP v1)

Little-endian throughout.

| Offset | Field | Notes |
|---|---|---|
| `0x00` | magic `NUP\x01` | 4 bytes |
| `0x80` | TOC header, magic `TOC\x01` | 4 bytes |
| `0x84` | `title_count` (`u32`) | |
| `0x88` | `dir_count` (`u64`) | |
| `0x90` | `file_count` (`u64`) | |
| `0x98` | `strings_offset` (`u64`) | relative to `0x80` |
| `0xA0` | `strings_size` (`u64`) | |

Metadata lives in `0x80 + strings_offset + strings_size` bytes and is indexed as follows.

| Table | Start | Stride | Entry |
|---|---:|---:|---|
| Titles | `0xB0` | `0x40` | `id:u64, root:u32, exefs:u32, romfs:u32, version:u32` |
| Directories | `0xB0 + 0x40*title_count` | 24 | `name_off:u32, name_len:u32, first_child:u32, child_count:u32` |
| Files | after directories | 80 | `name_off:u32, name_len:u32, size:u64, offset:u64, stored:u64`; codec byte at `+64` |
| Child indices | after files | 4 each | `u32`; `< dir_count` is a directory, otherwise `index - dir_count` is a file |
| Strings | `0x80 + strings_offset` | none | UTF-8 names |

`0xFFFFFFFF` in `exefs` or `romfs` means the title has no such section. `root` is not used by the
walk; it starts at the title's `exefs` or `romfs` directory index. Names are joined with `/`.
Extraction rejects `..`, absolute paths and empty components.

## Compression and zstd frames

A file is compressed when its codec byte is `1`, or when its stored bytes begin with the zstd magic
`28 B5 2F FD` and the frame's declared content size equals the file's uncompressed `size`. For a
name ending in `.zs`, rule 2 applies only when the decompressed first four bytes are themselves
zstd magic, so the game's own `.zs` container is not treated as another layer.

Frame content-size parsing:

- `FHD = head[4]`; single-segment flag `(FHD >> 5) & 1`; dictionary-id flag `FHD & 3`;
  content-size flag `FHD >> 6`.
- content-size field starts at `5 + (single ? 0 : 1) + (0, 1, 2, 4)[dict_id_flag]`.
- field width is `(single ? 1 : 0, 2, 4, 8)[content_size_flag]`.
- a 2-byte content size is biased by `+256`.

Decompression contract:

- The Rust engine uses its bundled zstd decoder. It does not require a system `zstd` binary.
- Bound the compressed read: use `stored` bytes when the codec byte is `1` **and** `stored != 0`;
  otherwise the bound is `size + 64 KiB`. Never read into the next file's bytes.
- Stop at exactly the declared uncompressed `size`, truncate trailing bytes, and fail on a short
  result. A zstd error after the expected size has been produced is tolerated.
- Write to `<name>.part`, then rename atomically. An existing file of the same final size is
  skipped.

## Base title, data title and add-ons

Selection is structural and comes from the title table, never from a hard-coded title id:

1. `games` are the titles with `exefs != 0xFFFFFFFF`; if none, all titles.
2. The base title is `--title N` when given, otherwise the game with the highest `version`.
3. `addons` are the other titles with `exefs == 0xFFFFFFFF` and `romfs != 0xFFFFFFFF`.
4. If `--title` was given, the base title has its own RomFS, or `--only exefs` was requested, the
   add-ons are extracted only with `--dlc`.
5. For the Switch 2 Edition shape (base ExeFS and no RomFS), the largest add-on by total
   uncompressed size becomes the game RomFS. With `--dlc` it is extracted to
   `<out>/dlc/<id>/romfs` and `<out>/romfs` is a relative symlink, with a copy fallback when the
   filesystem refuses symlinks. Remaining add-ons go to `<out>/dlc/<id>/romfs` when `--dlc` is
   set.
6. Without `--dlc`, the largest data title is extracted directly to `<out>/romfs` and the other
   add-ons are not extracted.

The XC3 title id and the XC2 add-on ids are read from the title table. They are not constants in
the launcher.

## Rust integration contract

- `identify_nup(path)` reads the title table and, for the base title, the bounded/decompressed
  `exefs/main` NSO0 header. It returns title ids, versions, the `main` Build ID and the detected
  profile. The GUI calls it before extraction, so a wrong-game package is not unpacked.
- `extract_nup_with_layout(path, out, layout, cancelled, progress)` is the explicit layout entry
  point: `BaseDir` for Xenoblade 2, `Switch2Dlc` for Xenoblade 3 and `Switch2ProgramZero` for
  Xenoblade 1 Definitive Edition.
- The Xenoblade 1 Definitive Edition shape extracts the program title's ExeFS to `exefs/` and the
  program index 0 title's RomFS to `romfs/`. The Switch 2 program's own RomFS is a five-byte
  placeholder and is never used as game data. Remaining add-ons go to `dlc/<id>/romfs`. The
  completeness check is a non-empty `romfs/` root, because no XB1 RomFS archive file name is
  verified.
- `extract_nup_for_game(path, out, game, cancelled, progress)` selects the layout from the profile
  and verifies the archive's own marker (`bf2.ard` or `bf3.ard`) before reporting success.
- The result is the `dump/` layout the upstream steps expect: `base/`, `updates/<version>/`,
  `dlc/<id>/`, plus the profile-specific RomFS placement.
- Synthetic coverage is in `launcher/crates/launcher-core/tests/nup_xc3.rs` and `nup_xc1.rs`.
  Both generate a format-1 NUP in a temporary directory; the tests assert title-table identity,
  the base NSO0 Build ID, the Switch 2 symlink/copy shape, the `bf3.ard` proof and rejection of a
  package without `bf3.ard`. The XB1 tests assert the program-title ExeFS, the program index 0
  RomFS at the root, the separate add-on directory and rejection of a package without the program
  or its RomFS. No real `.nup` is opened by the public suite.
