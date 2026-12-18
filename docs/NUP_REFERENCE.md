# NUP reference: add-on titles and zstd frames

This document describes the `.nup` container that the launcher accepts and the Rust reader and
extractor in `launcher/crates/launcher-core/src/setup/dump.rs`. The launcher parses the container
itself; it does not ship or execute the Python tool that was used as the format reference.

## Container layout (NUP v1)

Little-endian throughout. The header is `0x80` bytes; the table of contents starts at the declared
offset and every TOC offset below is measured from that offset.

### Header

| Offset | Field | Notes |
|---|---|---|
| `0x00` | magic `NUP\x01` | 4 bytes |
| `0x08` | `toc_offset` (`u64`) | file offset of the table of contents |
| `0x10` | `toc_size` (`u64`) | must fit in the file; rejected above 1 GiB |
| `0x40` | `file_size` (`u64`) | must equal the actual file length |
| `0x4C` | `feature_bits` (`u32`) | must be zero; any other value is rejected |
| `0x50` | UUID | 16 bytes |

### Table of contents

| Offset from TOC | Field | Notes |
|---|---|---|
| `0x00` | magic `TOC\x01` | 4 bytes |
| `0x04` | `package_count` (`u32`) | number of package records |
| `0x08` | `dir_count` (`u64`) | number of directory records |
| `0x10` | `file_count` (`u64`) | number of file records |
| `0x18` | `pool_offset` (`u64`) | start of the string pool, TOC-relative |
| `0x20` | `pool_size` (`u64`) | string pool length |
| `0x30` | package records | `package_count` records, stride `0x40` |
| after packages | directory records | `dir_count` records, stride `0x18` |
| after directories | file records | `file_count` records, stride `0x50` |
| after files | child indices | `u32` each, until `pool_offset` |
| `pool_offset` | string pool | UTF-8 names |

A package record holds `title_id` (`u64`, `+0x00`), `root_dir` (`u32`, `+0x08`), `exefs_dir`
(`u32`, `+0x0C`), `romfs_dir` (`u32`, `+0x10`), `version` (`u32`, `+0x14`) and `kind` (`u8`,
`+0x18`: `0` base, `1` update, `2` add-on). A directory record holds `name_off` (`u32`),
`name_len` (`u32`), `first_child` (`u32`) and `child_count` (`u32`). A file record holds
`name_off` (`u32`), `name_len` (`u32`), `size` (`u64`, uncompressed), `extent_offset` (`u64`),
`extent_size` (`u64`) and `codec` (`u8` at `+0x40`). Names are decoded with
`String::from_utf8_lossy`; `safe_name` rejects an empty name, `.`, `..`, `/`, `\`, `:` and NUL.
`0xFFFFFFFF` in `exefs_dir` or `romfs_dir` means the package has no such section. A directory's
`first_child` and `child_count` index the child array: an index below `dir_count` names a
directory, otherwise `index - dir_count` names a file. Names are joined with `/`; the directory
walk is capped at depth 64.

## Compression and completion

Each nonempty file is read from its declared extent (`extent_offset`, `extent_size`), after the
extent is checked to lie inside the archive. Codec `0` is copied unchanged and codec `1` is
decoded with the bundled zstd decoder. Any other codec value, a read or decoding error, or a
mismatch between decoded and declared size fails the extraction.

The extractor writes into a sibling staging directory and records a `.nup_done` marker containing
the archive UUID, declared file size, whether an add-on package is present and the layout tag. A
finished extraction with a matching marker reuses the existing tree. After the marker is written,
the staged tree is published in place: the previous tree is moved aside first and restored if
publication fails. The marker is an identity hint, not a cryptographic authentication and not a
pre-write bound on decoded output.

`read_file_prefix(file, node, want)` is a separate identification reader. It reads at most the
requested prefix, decompresses codec-1 files or a stored zstd frame (`28 B5 2F FD` magic) with a
bounded read, and does not extract files.

## Layout selection

`extract_nup_for_game` selects the layout from the selected game profile and passes the profile's
recorded title ids:

1. `BaseDir` (Xenoblade 2): packages are written by `kind`: base to `base/`, update to
   `updates/<version>/` and add-on to `dlc/<title-id>/`.
2. `Switch2Dlc` (Xenoblade 3): the highest-version package with an ExeFS becomes `exefs/`; the
   largest RomFS-only package is the game RomFS and goes to `dlc/<title-id>/romfs` with a `romfs`
   link to it (relative symlink on Unix, absolute junction on Windows, copy fallback); remaining
   add-ons go to `dlc/<title-id>/romfs`.
3. `Switch2ProgramZero` (Xenoblade 1 Definitive Edition): the package whose title id matches the
   profile's program title id supplies `exefs/`; the package whose title id matches the recorded
   program-zero title id supplies `romfs/`; remaining add-ons go to `dlc/<title-id>/romfs`. The
   program title's own RomFS placeholder is ignored.
4. `Switch2Program` (Xenoblade X Definitive Edition): the profile's Switch 2 program title
   supplies the whole `exefs/`; every ExeFS-bearing title with RomFS is extracted over `romfs/`
   in ascending version order so update files replace base files; add-ons go to
   `dlc/<title-id>/romfs`.

`extract_nup_with_layout` takes a layout directly without a profile; `extract_nup` uses `BaseDir`.
The extractor has no `--title`, `--only` or `--dlc` options; layout and title selection come from
the profile and the package records. A package without a usable base, program title or RomFS is
refused rather than guessed. The program title ids are profile facts recorded in the launcher;
add-on titles are selected from the package table by kind, size or version rules above.

## Rust integration contract

- `identify_nup(path)` reads the title table and, for the base title, the bounded/decompressed
  `exefs/main` NSO0 header. It returns title ids, versions, the `main` Build ID and the detected
  profile. The GUI calls it before extraction, so a wrong-game package is not unpacked.
- `extract_nup_with_layout(path, out, layout, cancelled, progress)` is the explicit layout entry
  point: `BaseDir` for Xenoblade 2, `Switch2Dlc` for Xenoblade 3, `Switch2ProgramZero` for
  Xenoblade 1 Definitive Edition and `Switch2Program` for Xenoblade X Definitive Edition.
- The Xenoblade 1 Definitive Edition shape extracts the program title's ExeFS to `exefs/` and the
  program index 0 title's RomFS to `romfs/`. The Switch 2 program's own RomFS is a five-byte
  placeholder and is never used as game data. Remaining add-ons go to `dlc/<id>/romfs`. The
  completeness check is a non-empty `romfs/` root, because no XB1 RomFS archive file name is
  verified.
- The Xenoblade X Definitive Edition shape extracts only the title recorded as the Switch 2
  program into `exefs/`. The Switch 1 base title also carries an ExeFS, so the program is
  selected by title id, never by version alone and never by merging the two module sets. Every
  ExeFS-bearing title with a RomFS is extracted over `romfs/` in ascending version order, so the
  update's files replace the base's files while base-only files remain. Add-ons go to
  `dlc/<id>/romfs`. The profile verifies each module's Build ID and `sts.ard` before accepting the
  tree.
- `extract_nup_for_game(path, out, game, cancelled, progress)` selects the layout from the profile
  and verifies the archive's own marker (`bf2.ard`, `bf3.ard` or `sts.ard`) before reporting
  success; Xenoblade 1 Definitive Edition proves a non-empty RomFS root instead.
- The result is the `dump/` layout the upstream steps expect: `base/`, `updates/<version>/` and
  `dlc/<id>/` for `BaseDir`, or a flat `exefs/` + `romfs/` for the Switch 2 program layouts.
- Synthetic coverage is in `launcher/crates/launcher-core/tests/nup_xc3.rs`, `nup_xc1.rs` and
  `nup_xcx.rs`. They generate a format-1 NUP in a temporary directory; the tests assert
  title-table identity, the NSO0 Build IDs, the Switch 2 symlink/copy shape, the archive proofs and
  rejection of incomplete packages. The XB1 tests assert the program-title ExeFS, the program
  index 0 RomFS at the root, the separate add-on directory and rejection of a package without the
  program or its RomFS. The XBX tests carry both the Switch 1 base and Switch 2 program ExeFS,
  assert that only the program's coherent module set is extracted, that the update RomFS wins, and
  that a package without the program title is refused. No real `.nup` is opened by the public
  suite.
