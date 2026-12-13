// SPDX-License-Identifier: GPL-3.0-or-later
//! Container, edition and title-data compatibility for installed mods.
//!
//! The BDAT container has two layouts in the supported titles. XB2 and XB1 store the table count
//! first, followed by the declared size and the offset array. XB3 and XBX start with the `BDAT`
//! magic, then a version, then the table count and the declared size. Reading one layout with the
//! other's field offsets turns the magic into an enormous table count, so the layout is detected
//! from the header and each field is read at its own offset.
//!
//! Container validation is separate from data compatibility. The container check proves the
//! header, declared size, table count, offset array, table bounds and table magics. The data check
//! compares the mod's `common.bdat`/`common_ms.bdat` table count with the installed game's own
//! copy when the launcher can read it. XBX exposes its data through `sts.arh`/`sts.ard`, so the
//! installed revision is the reference. XB2 keeps its pinned 3.0.1 contract because the launcher
//! has no `bf2.arh` reader. A title the launcher cannot compare stays structurally valid instead of
//! being rejected against another title's count.
//!
//! Edition validation uses the mod's own tree. A Switch 2 archive for XB2, XB1 or XBX carries
//! `romfs/ub` (and normally an ExeFS IPS); the XBX Switch 1 archive carries `romfs/mod/bdat` and
//! `exefs/subsdk9` plus `main.npdm`, with no IPS. The table count cannot tell them apart, so the
//! structure does. An ExeFS IPS is never required for a pure RomFS mod.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::game::GameKind;

/// Version word of the magic-first container (`BDAT`, version, table count, declared size).
pub const MAGIC_FIRST_VERSION: u32 = 0x0100_1004;
const COUNT_FIRST_HEADER: usize = 8;
/// Smallest table header either container family can carry. The real headers are larger; this is
/// the bound the validator can prove without decoding column types it does not own.
const TABLE_HEADER: usize = 0x30;
/// A data file larger than this is refused instead of being read into memory.
const MAX_BDAT_BYTES: u64 = 256 * 1024 * 1024;
/// A table count above this cannot fit the offset array in any supported file.
const MAX_TABLES: u32 = 1_000_000;

/// The pinned XB2 Switch 2 contract. The XB2 archive index (`bf2.arh`) is not read by the
/// launcher, so the supported 3.0.1 release is the only reference the launcher can name.
pub const XB2_COMMON_BDAT_TABLES: u32 = 926;

/// Which field order a BDAT file uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdatLayout {
    /// `BDAT`, version, table count, declared size, offset array (XB3, XBX).
    MagicFirst,
    /// Table count, declared size, offset array (XB2, XB1).
    CountFirst,
}

impl BdatLayout {
    pub const fn label(self) -> &'static str {
        match self {
            BdatLayout::MagicFirst => "BDAT magic first",
            BdatLayout::CountFirst => "table count first",
        }
    }
}

/// The facts a valid container exposes to the compatibility check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BdatFacts {
    pub layout: BdatLayout,
    pub tables: u32,
    pub declared_bytes: u64,
}

/// A container defect. Every variant is a refusal, never a guess at the intended bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BdatIssue {
    Unreadable(String),
    TooLarge(u64),
    ShortHeader,
    DeclaredSize { declared: u64, actual: u64 },
    TableCount(u32),
    TableListOutOfRange,
    TableOffset { index: usize },
    TableHeader { index: usize },
    Xbc1(String),
    Damaged(String),
}

impl fmt::Display for BdatIssue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BdatIssue::Unreadable(message) => write!(formatter, "cannot be read: {message}"),
            BdatIssue::TooLarge(bytes) => {
                write!(formatter, "is {bytes} bytes; the limit is {MAX_BDAT_BYTES}")
            }
            BdatIssue::ShortHeader => formatter.write_str("is shorter than an 8-byte header"),
            BdatIssue::DeclaredSize { declared, actual } => write!(
                formatter,
                "declares {declared} bytes but the file is {actual} bytes"
            ),
            BdatIssue::TableCount(count) => {
                write!(formatter, "has an impossible table count ({count})")
            }
            BdatIssue::TableListOutOfRange => {
                formatter.write_str("has an offset array that does not fit the file")
            }
            BdatIssue::TableOffset { index } => {
                write!(
                    formatter,
                    "has an out-of-order or out-of-range table offset at index {index}"
                )
            }
            BdatIssue::TableHeader { index } => {
                write!(
                    formatter,
                    "has no valid table header at offset index {index}"
                )
            }
            BdatIssue::Xbc1(message) => {
                write!(formatter, "has an unreadable xbc1 wrapper: {message}")
            }
            BdatIssue::Damaged(message) => formatter.write_str(message),
        }
    }
}

/// Which edition the mod's own tree belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModEdition {
    Switch2,
    Switch1,
    Unknown,
}

impl ModEdition {
    pub const fn label(self) -> &'static str {
        match self {
            ModEdition::Switch2 => "Switch 2",
            ModEdition::Switch1 => "Switch 1",
            ModEdition::Unknown => "unknown",
        }
    }
}

/// Where an expected table count came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableReference {
    /// Read from the installed game's own data file.
    Installed(u32),
    /// The pinned contract of a title whose archive the launcher cannot read.
    Contract(u32),
}

/// Detect the container layout and validate its structure.
pub fn inspect_bdat_bytes(bytes: Vec<u8>) -> Result<BdatFacts, BdatIssue> {
    if bytes.len() < COUNT_FIRST_HEADER {
        return Err(BdatIssue::ShortHeader);
    }
    if &bytes[..4] == b"BDAT" {
        inspect_magic_first(bytes)
    } else {
        inspect_count_first(&bytes)
    }
}

/// Read, unwrap and validate one BDAT file.
pub fn inspect_bdat_file(path: &Path) -> Result<BdatFacts, BdatIssue> {
    let metadata = fs::metadata(path)
        .map_err(|error| BdatIssue::Unreadable(format!("{}: {error}", path.display())))?;
    if metadata.len() > MAX_BDAT_BYTES {
        return Err(BdatIssue::TooLarge(metadata.len()));
    }
    let bytes = fs::read(path)
        .map_err(|error| BdatIssue::Unreadable(format!("{}: {error}", path.display())))?;
    if bytes.len() >= 4 && &bytes[..4] == b"xbc1" {
        let decoded = crate::xcx_character::bdat::decode_xbc1(&bytes)
            .map_err(|error| BdatIssue::Xbc1(error.to_string()))?;
        return inspect_bdat_bytes(decoded);
    }
    inspect_bdat_bytes(bytes)
}

fn inspect_magic_first(bytes: Vec<u8>) -> Result<BdatFacts, BdatIssue> {
    let declared = u32::from_le_bytes(
        bytes
            .get(12..16)
            .ok_or(BdatIssue::ShortHeader)?
            .try_into()
            .map_err(|_| BdatIssue::ShortHeader)?,
    ) as u64;
    let tables = u32::from_le_bytes(
        bytes
            .get(8..12)
            .ok_or(BdatIssue::ShortHeader)?
            .try_into()
            .map_err(|_| BdatIssue::ShortHeader)?,
    );
    if declared != bytes.len() as u64 {
        return Err(BdatIssue::DeclaredSize {
            declared,
            actual: bytes.len() as u64,
        });
    }
    if u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")) != MAGIC_FIRST_VERSION {
        return Err(BdatIssue::Damaged(
            "has a magic-first header with an unknown version word".into(),
        ));
    }
    // The audited XBX reader owns the magic-first layout: it checks the table list, every table
    // header, each table range and each string pool. Reuse it so the launcher has one parser.
    crate::xcx_character::bdat::BdatFile::parse(bytes)
        .map_err(|error| BdatIssue::Damaged(format!("has a damaged container: {error}")))?;
    Ok(BdatFacts {
        layout: BdatLayout::MagicFirst,
        tables,
        declared_bytes: declared,
    })
}

fn inspect_count_first(bytes: &[u8]) -> Result<BdatFacts, BdatIssue> {
    let tables = u32::from_le_bytes(bytes[0..4].try_into().expect("4 bytes"));
    let declared = u32::from_le_bytes(bytes[4..8].try_into().expect("4 bytes")) as u64;
    if declared != bytes.len() as u64 {
        return Err(BdatIssue::DeclaredSize {
            declared,
            actual: bytes.len() as u64,
        });
    }
    if tables == 0 || tables > MAX_TABLES {
        return Err(BdatIssue::TableCount(tables));
    }
    let count = tables as usize;
    let list_end = COUNT_FIRST_HEADER
        .checked_add(count.checked_mul(4).ok_or(BdatIssue::TableListOutOfRange)?)
        .ok_or(BdatIssue::TableListOutOfRange)?;
    if list_end > bytes.len() {
        return Err(BdatIssue::TableListOutOfRange);
    }
    let offset_at = |index: usize| -> Option<usize> {
        let start = COUNT_FIRST_HEADER + index * 4;
        bytes
            .get(start..start + 4)
            .map(|raw| u32::from_le_bytes(raw.try_into().expect("4 bytes")) as usize)
    };
    let mut previous = None;
    for index in 0..count {
        let start = offset_at(index).ok_or(BdatIssue::TableOffset { index })?;
        let end = if index + 1 < count {
            offset_at(index + 1).ok_or(BdatIssue::TableOffset { index: index + 1 })?
        } else {
            bytes.len()
        };
        if start < list_end
            || start >= end
            || end > bytes.len()
            || previous.is_some_and(|value| start <= value)
        {
            return Err(BdatIssue::TableOffset { index });
        }
        let table = &bytes[start..end];
        if table.len() < TABLE_HEADER || &table[..4] != b"BDAT" {
            return Err(BdatIssue::TableHeader { index });
        }
        previous = Some(start);
    }
    Ok(BdatFacts {
        layout: BdatLayout::CountFirst,
        tables,
        declared_bytes: declared,
    })
}

/// A file is a Switch 1 tree only when a Switch 1 marker is present and no Switch 2 marker is.
/// The markers are structural; a filename or a version string cannot flip the answer.
pub fn detect_edition(mod_dir: &Path, romfs_layers: &[PathBuf]) -> ModEdition {
    let mut switch2 = false;
    let mut switch1 = false;
    for layer in romfs_layers {
        if layer.join("ub").is_dir() {
            switch2 = true;
        }
        if layer.join("mod").join("bdat").is_dir() {
            switch1 = true;
        }
    }
    for exefs in exefs_roots(mod_dir) {
        if exefs.join("subsdk9").is_file() && exefs.join("main.npdm").is_file() {
            switch1 = true;
        }
        if let Ok(entries) = fs::read_dir(&exefs) {
            if entries.flatten().any(|entry| {
                entry.path().is_file()
                    && entry
                        .path()
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("ips"))
            }) {
                switch2 = true;
            }
        }
    }
    match (switch1, switch2) {
        (true, false) => ModEdition::Switch1,
        (false, true) => ModEdition::Switch2,
        _ => ModEdition::Unknown,
    }
}

fn exefs_roots(mod_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if mod_dir.join("exefs").is_dir() {
        roots.push(mod_dir.join("exefs"));
    }
    // Emulator-style trees name the title directory, which differs per game. Look at every child
    // instead of importing one title's application id into the shared check.
    for base in [
        mod_dir.join("atmosphere").join("contents"),
        mod_dir.join("contents"),
    ] {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let candidate = entry.path().join("exefs");
            if candidate.is_dir() {
                roots.push(candidate);
            }
        }
    }
    roots
}

/// The installed game's table count for one data file, or the pinned contract when the launcher
/// has no reader for that title's archive.
pub fn table_reference(
    game: GameKind,
    romfs: &Path,
    ini: &Path,
    file_name: &str,
) -> Option<TableReference> {
    if let Some(tables) = installed_count(game, romfs, ini, file_name) {
        return Some(TableReference::Installed(tables));
    }
    contract_count(game, file_name).map(TableReference::Contract)
}

fn contract_count(game: GameKind, file_name: &str) -> Option<u32> {
    match (game, file_name) {
        (GameKind::Xc2, "common.bdat") => Some(XB2_COMMON_BDAT_TABLES),
        _ => None,
    }
}

fn installed_count(game: GameKind, romfs: &Path, ini: &Path, file_name: &str) -> Option<u32> {
    let member = match (game, file_name) {
        // A loose base data file is the same logical path in every supported title. Archived
        // copies are readable only for XBX, whose index the shared reader understands.
        (_, "common.bdat") => "bdat/common.bdat".to_string(),
        (GameKind::Xcx, "common_ms.bdat") => {
            let slot = read_ini_value(ini, "system", "language")?;
            let folder = crate::xcx_character::language_folder(&slot)?;
            format!("bdat/{folder}/common_ms.bdat")
        }
        _ => return None,
    };
    let bytes = read_game_member(romfs, &member, game == GameKind::Xcx)?;
    inspect_bdat_bytes(bytes).ok().map(|facts| facts.tables)
}

fn read_game_member(romfs: &Path, member: &str, archive: bool) -> Option<Vec<u8>> {
    let loose = romfs.join(member);
    if loose.is_file() {
        return fs::read(loose).ok();
    }
    if !archive {
        return None;
    }
    crate::xcx_character::bdat::read_archive_member(romfs, member)
        .ok()
        .flatten()
}

fn read_ini_value(ini: &Path, section: &str, key: &str) -> Option<String> {
    let text = fs::read_to_string(ini).ok()?;
    crate::config::writer::Ini::parse(&text).get(section, key)
}

/// Validate the data files and the edition of one mod. `game` is the selected title; `None` keeps
/// the check structural so a test or utility caller never inherits another title's expectations.
pub fn check_mod(
    game: Option<GameKind>,
    romfs: &Path,
    ini: &Path,
    layers: &[PathBuf],
    edition: ModEdition,
) -> Option<String> {
    if let Some(game) = game {
        if edition == ModEdition::Switch1 {
            let profile = game.profile();
            return Some(format!(
                "this is a Switch 1 edition tree; {} {} runs the Switch 2 edition",
                profile.label,
                profile.required_game_version()
            ));
        }
    }
    for layer in layers {
        for file_name in ["common.bdat", "common_ms.bdat"] {
            for path in find_files(layer, file_name) {
                let facts = match inspect_bdat_file(&path) {
                    Ok(facts) => facts,
                    Err(issue) => return Some(format!("{file_name}: {issue}")),
                };
                let Some(game) = game else {
                    continue;
                };
                let Some(reference) = table_reference(game, romfs, ini, file_name) else {
                    continue;
                };
                let expected = match reference {
                    TableReference::Installed(tables) => tables,
                    TableReference::Contract(tables) => tables,
                };
                if facts.tables == expected {
                    continue;
                }
                let profile = game.profile();
                return Some(match reference {
                    TableReference::Installed(_) => format!(
                        "{file_name} has {} tables; the installed {} {} data has {expected}",
                        facts.tables, profile.label, profile.required_game_version()
                    ),
                    TableReference::Contract(_) => format!(
                        "{file_name} has {} tables; the supported {} {} contract requires {expected}",
                        facts.tables, profile.label, profile.required_game_version()
                    ),
                });
            }
        }
    }
    None
}

fn find_files(root: &Path, name: &str) -> Vec<PathBuf> {
    fn walk(current: &Path, name: &str, out: &mut Vec<PathBuf>, depth: usize) {
        if depth > 12 {
            return;
        }
        let Ok(entries) = fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, name, out, depth + 1);
            } else if path.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(name)
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, name, &mut out, 0);
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-mod-compat-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// One valid table for the magic-first parser: header, one column, an empty row list and a
    /// string pool whose first byte is NUL.
    fn magic_first_table() -> Vec<u8> {
        let column_offset = 0x30;
        let string_offset = column_offset + 3;
        let string_length = 16;
        let mut table = vec![0u8; string_offset + string_length];
        table[..4].copy_from_slice(b"BDAT");
        table[4..8].copy_from_slice(&0x3004u32.to_le_bytes());
        table[8..12].copy_from_slice(&1u32.to_le_bytes());
        table[12..16].copy_from_slice(&0u32.to_le_bytes());
        table[16..20].copy_from_slice(&0u32.to_le_bytes());
        table[20..24].copy_from_slice(&0u32.to_le_bytes());
        table[24..28].copy_from_slice(&(column_offset as u32).to_le_bytes());
        table[28..32].copy_from_slice(&(column_offset as u32).to_le_bytes());
        table[32..36].copy_from_slice(&(column_offset as u32).to_le_bytes());
        table[36..40].copy_from_slice(&1u32.to_le_bytes());
        table[40..44].copy_from_slice(&(string_offset as u32).to_le_bytes());
        table[44..48].copy_from_slice(&(string_length as u32).to_le_bytes());
        table[column_offset] = 1;
        table[column_offset + 1..column_offset + 3].copy_from_slice(&0u16.to_le_bytes());
        table[string_offset + 1..string_offset + 5].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        table
    }

    fn count_first_table() -> Vec<u8> {
        let mut table = vec![0u8; TABLE_HEADER];
        table[..4].copy_from_slice(b"BDAT");
        table
    }

    fn container(layout: BdatLayout, tables: u32) -> Vec<u8> {
        let table = match layout {
            BdatLayout::MagicFirst => magic_first_table(),
            BdatLayout::CountFirst => count_first_table(),
        };
        let header = match layout {
            BdatLayout::MagicFirst => 16 + tables as usize * 4,
            BdatLayout::CountFirst => 8 + tables as usize * 4,
        };
        let mut out = vec![0u8; header];
        let mut offsets = Vec::with_capacity(tables as usize);
        for _ in 0..tables {
            offsets.push(out.len() as u32);
            out.extend_from_slice(&table);
        }
        match layout {
            BdatLayout::MagicFirst => {
                out[..4].copy_from_slice(b"BDAT");
                out[4..8].copy_from_slice(&MAGIC_FIRST_VERSION.to_le_bytes());
                out[8..12].copy_from_slice(&tables.to_le_bytes());
                let len = out.len() as u32;
                out[12..16].copy_from_slice(&len.to_le_bytes());
                for (index, offset) in offsets.iter().enumerate() {
                    let at = 16 + index * 4;
                    out[at..at + 4].copy_from_slice(&offset.to_le_bytes());
                }
            }
            BdatLayout::CountFirst => {
                out[..4].copy_from_slice(&tables.to_le_bytes());
                let len = out.len() as u32;
                out[4..8].copy_from_slice(&len.to_le_bytes());
                for (index, offset) in offsets.iter().enumerate() {
                    let at = 8 + index * 4;
                    out[at..at + 4].copy_from_slice(&offset.to_le_bytes());
                }
            }
        }
        out
    }

    fn write_xcx_archive(romfs: &Path, member: &str, bytes: &[u8]) {
        use crate::xcx_character::bdat::xxh64;
        fs::create_dir_all(romfs).unwrap();
        let mut arh = vec![0u8; 32];
        arh[..4].copy_from_slice(b"arh2");
        arh[4..8].copy_from_slice(&1u32.to_le_bytes());
        arh[8..12].copy_from_slice(&4u32.to_le_bytes());
        arh[16..24].copy_from_slice(&xxh64(format!("/{member}").as_bytes()).to_le_bytes());
        arh[24..28].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        arh[28..32].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        fs::write(romfs.join("sts.arh"), arh).unwrap();
        fs::write(romfs.join("sts.ard"), bytes).unwrap();
    }

    #[test]
    fn the_magic_first_count_comes_from_its_own_field() {
        let facts = inspect_bdat_bytes(container(BdatLayout::MagicFirst, 704)).unwrap();
        assert_eq!(facts.layout, BdatLayout::MagicFirst);
        assert_eq!(facts.tables, 704);
        assert_eq!(
            u32::from_le_bytes(*b"BDAT"),
            1_413_563_458,
            "the reported regression value is the magic read as a count"
        );
        assert_ne!(
            facts.tables, 1_413_563_458,
            "the magic is not a table count"
        );
    }

    #[test]
    fn both_container_families_keep_their_own_count_field() {
        assert_eq!(
            inspect_bdat_bytes(container(BdatLayout::MagicFirst, 1))
                .unwrap()
                .tables,
            1
        );
        assert_eq!(
            inspect_bdat_bytes(container(BdatLayout::CountFirst, 926))
                .unwrap()
                .tables,
            926
        );
        assert_eq!(
            inspect_bdat_bytes(container(BdatLayout::CountFirst, 844))
                .unwrap()
                .tables,
            844
        );
        assert_eq!(
            inspect_bdat_bytes(container(BdatLayout::CountFirst, 105))
                .unwrap()
                .tables,
            105
        );
    }

    #[test]
    fn a_truncated_or_damaged_container_is_refused() {
        assert_eq!(
            inspect_bdat_bytes(b"BDAT".to_vec()),
            Err(BdatIssue::ShortHeader)
        );
        let valid = container(BdatLayout::MagicFirst, 3);
        let mut wrong_size = valid.clone();
        wrong_size[12..16].copy_from_slice(&(valid.len() as u32 - 1).to_le_bytes());
        assert!(matches!(
            inspect_bdat_bytes(wrong_size),
            Err(BdatIssue::DeclaredSize { .. })
        ));
        let mut bad_offset = valid.clone();
        bad_offset[16..20].copy_from_slice(&1_000_000u32.to_le_bytes());
        assert!(inspect_bdat_bytes(bad_offset).is_err());
        let mut bad_magic = valid.clone();
        let first = u32::from_le_bytes(valid[16..20].try_into().unwrap()) as usize;
        bad_magic[first..first + 4].copy_from_slice(b"NOPE");
        assert!(inspect_bdat_bytes(bad_magic).is_err());
        let mut unordered = valid.clone();
        let header = 16 + 3 * 4;
        unordered[header..header + 4].copy_from_slice(&(header as u32 + 0x1000).to_le_bytes());
        assert!(inspect_bdat_bytes(unordered).is_err());
        let count_first = container(BdatLayout::CountFirst, 2);
        let mut bad_count_first = count_first.clone();
        bad_count_first[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert!(inspect_bdat_bytes(bad_count_first).is_err());
        let mut bad_count_first_magic = count_first;
        let first = 8 + 2 * 4;
        bad_count_first_magic[first..first + 4].copy_from_slice(b"NOPE");
        assert!(inspect_bdat_bytes(bad_count_first_magic).is_err());
    }

    #[test]
    fn an_xbc1_wrapped_container_is_unwrapped_before_validation() {
        use std::io::Write;

        let root = temp_root("xbc1");
        let magic_first = container(BdatLayout::MagicFirst, 2);
        let mut raw = vec![0u8; 0x30];
        raw[..4].copy_from_slice(b"xbc1");
        raw[4..8].copy_from_slice(&0u32.to_le_bytes());
        raw[8..12].copy_from_slice(&(magic_first.len() as u32).to_le_bytes());
        raw[12..16].copy_from_slice(&(magic_first.len() as u32).to_le_bytes());
        raw.extend_from_slice(&magic_first);
        let magic_path = root.join("magic.bdat");
        fs::write(&magic_path, &raw).unwrap();
        assert_eq!(inspect_bdat_file(&magic_path).unwrap().tables, 2);

        let count_first = container(BdatLayout::CountFirst, 926);
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&count_first).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut zlib = vec![0u8; 0x30];
        zlib[..4].copy_from_slice(b"xbc1");
        zlib[4..8].copy_from_slice(&1u32.to_le_bytes());
        zlib[8..12].copy_from_slice(&(count_first.len() as u32).to_le_bytes());
        zlib[12..16].copy_from_slice(&(compressed.len() as u32).to_le_bytes());
        zlib.extend_from_slice(&compressed);
        let zlib_path = root.join("count.bdat");
        fs::write(&zlib_path, zlib).unwrap();
        assert_eq!(inspect_bdat_file(&zlib_path).unwrap().tables, 926);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_installed_game_data_is_the_reference_for_xcx() {
        let root = temp_root("reference");
        let romfs = root.join("romfs");
        write_xcx_archive(
            &romfs,
            "bdat/common.bdat",
            &container(BdatLayout::MagicFirst, 704),
        );
        assert_eq!(
            table_reference(GameKind::Xcx, &romfs, &root.join("nxrt.ini"), "common.bdat"),
            Some(TableReference::Installed(704))
        );
        // A future revision changes the reference without a code change.
        write_xcx_archive(
            &romfs,
            "bdat/common.bdat",
            &container(BdatLayout::MagicFirst, 705),
        );
        assert_eq!(
            table_reference(GameKind::Xcx, &romfs, &root.join("nxrt.ini"), "common.bdat"),
            Some(TableReference::Installed(705))
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_installed_ms_reference_uses_the_active_text_slot() {
        let root = temp_root("ms-reference");
        let romfs = root.join("romfs");
        write_xcx_archive(
            &romfs,
            "bdat/jp/common_ms.bdat",
            &container(BdatLayout::MagicFirst, 154),
        );
        let ini = root.join("nxrt.ini");
        fs::write(&ini, "[system]\nlanguage = Japanese\n").unwrap();
        assert_eq!(
            table_reference(GameKind::Xcx, &romfs, &ini, "common_ms.bdat"),
            Some(TableReference::Installed(154))
        );
        fs::write(&ini, "[system]\nlanguage = auto\n").unwrap();
        assert_eq!(
            table_reference(GameKind::Xcx, &romfs, &ini, "common_ms.bdat"),
            None
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_loose_installed_file_is_the_reference_before_the_contract() {
        let root = temp_root("loose-reference");
        let romfs = root.join("romfs");
        fs::create_dir_all(romfs.join("bdat")).unwrap();
        fs::write(
            romfs.join("bdat/common.bdat"),
            container(BdatLayout::CountFirst, 927),
        )
        .unwrap();
        assert_eq!(
            table_reference(GameKind::Xc2, &romfs, &root.join("nxrt.ini"), "common.bdat"),
            Some(TableReference::Installed(927))
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_xb2_contract_is_used_only_when_no_reader_exists() {
        let missing = Path::new("/nonexistent-mod-compat");
        assert_eq!(
            table_reference(GameKind::Xc2, missing, missing, "common.bdat"),
            Some(TableReference::Contract(926))
        );
        assert_eq!(
            table_reference(GameKind::Xc2, missing, missing, "common_ms.bdat"),
            None
        );
        assert_eq!(
            table_reference(GameKind::Xc3, missing, missing, "common.bdat"),
            None
        );
    }

    #[test]
    fn a_switch_one_tree_is_recognised_and_refused_for_a_switch_two_title() {
        let root = temp_root("edition");
        let mod_dir = root.join("mods/Mod");
        fs::create_dir_all(mod_dir.join("romfs/mod/bdat")).unwrap();
        fs::create_dir_all(mod_dir.join("exefs")).unwrap();
        fs::write(mod_dir.join("exefs/subsdk9"), b"code").unwrap();
        fs::write(mod_dir.join("exefs/main.npdm"), b"npdm").unwrap();
        let layers = vec![mod_dir.join("romfs")];
        assert_eq!(detect_edition(&mod_dir, &layers), ModEdition::Switch1);
        let error = check_mod(
            Some(GameKind::Xcx),
            &root.join("romfs"),
            &root.join("nxrt.ini"),
            &layers,
            ModEdition::Switch1,
        )
        .expect("the Switch 1 tree must be refused");
        assert!(error.contains("Switch 1"), "{error}");
        assert!(error.contains("XBX 2.0.0"), "{error}");

        let sw2 = root.join("mods/Sw2");
        fs::create_dir_all(sw2.join("romfs/ub")).unwrap();
        fs::create_dir_all(sw2.join("exefs")).unwrap();
        fs::write(sw2.join("exefs/CECD.ips"), b"PATCH").unwrap();
        let sw2_layers = vec![sw2.join("romfs")];
        assert_eq!(detect_edition(&sw2, &sw2_layers), ModEdition::Switch2);
        assert_eq!(
            check_mod(
                Some(GameKind::Xcx),
                &root.join("romfs"),
                &root.join("nxrt.ini"),
                &sw2_layers,
                ModEdition::Switch2,
            ),
            None
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_title_mismatch_names_the_title_and_the_installed_count() {
        let root = temp_root("mismatch");
        let romfs = root.join("romfs");
        write_xcx_archive(
            &romfs,
            "bdat/common.bdat",
            &container(BdatLayout::MagicFirst, 704),
        );
        let mod_dir = root.join("mods/Translation");
        fs::create_dir_all(mod_dir.join("romfs/ub")).unwrap();
        fs::write(
            mod_dir.join("romfs/ub/common.bdat"),
            container(BdatLayout::MagicFirst, 703),
        )
        .unwrap();
        let layers = vec![mod_dir.join("romfs")];
        let error = check_mod(
            Some(GameKind::Xcx),
            &romfs,
            &root.join("nxrt.ini"),
            &layers,
            detect_edition(&mod_dir, &layers),
        )
        .expect("a count mismatch must be refused");
        assert!(error.contains("703"), "{error}");
        assert!(error.contains("XBX 2.0.0"), "{error}");
        assert!(error.contains("704"), "{error}");
        let _ = fs::remove_dir_all(root);
    }
}
