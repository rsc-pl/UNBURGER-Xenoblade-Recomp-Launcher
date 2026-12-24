// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic fixtures for the identity and name contract. The binary layout is built in memory, so
//! the tests never read game data or start a process.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::bdat::{self, BdatFile};
use super::*;

const ENABLED_INI: &str = "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\n";
const DISABLED_INI: &str =
    "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\ndisabled = UNBURGER\n";
const PENDING_INI: &str =
    "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\npending_rebuild = UNBURGER\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xcx-character-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
enum Cell {
    U8(u8),
    U16(u16),
    U32(u32),
    Str(&'static str),
}

struct TableSpec {
    name: &'static str,
    base: u32,
    columns: Vec<(&'static str, u8)>,
    rows: Vec<Vec<Cell>>,
}

fn cell_size(kind: u8) -> usize {
    match kind {
        1 | 4 | 10 | 12 => 1,
        2 | 5 | 13 => 2,
        3 | 6 | 7 | 8 | 9 | 11 => 4,
        other => panic!("unknown synthetic column type {other}"),
    }
}

fn build_table(spec: &TableSpec) -> Vec<u8> {
    let column_count = spec.columns.len();
    let row_count = spec.rows.len();
    let row_length: usize = spec.columns.iter().map(|(_, kind)| cell_size(*kind)).sum();

    let mut pool = Vec::new();
    pool.push(0u8);
    pool.extend_from_slice(&bdat::murmur3(spec.name.as_bytes()).to_le_bytes());
    pool.extend_from_slice(&0u32.to_le_bytes());
    for (name, _) in &spec.columns {
        pool.extend_from_slice(&bdat::murmur3(name.as_bytes()).to_le_bytes());
    }
    let mut string_offsets: Vec<Vec<u32>> = Vec::with_capacity(row_count);
    for row in &spec.rows {
        let mut offsets = Vec::with_capacity(column_count);
        for ((_, kind), cell) in spec.columns.iter().zip(row) {
            if *kind == 7 || *kind == 11 {
                let Cell::Str(text) = cell else {
                    panic!("a string column needs a string cell");
                };
                offsets.push(pool.len() as u32);
                pool.extend_from_slice(text.as_bytes());
                pool.push(0);
            } else {
                offsets.push(0);
            }
        }
        string_offsets.push(offsets);
    }

    let mut rows = Vec::with_capacity(row_count * row_length);
    for (row_index, row) in spec.rows.iter().enumerate() {
        for (column_index, ((_, kind), cell)) in spec.columns.iter().zip(row).enumerate() {
            match kind {
                1 | 4 | 10 | 12 => {
                    let Cell::U8(value) = cell else {
                        panic!("a u8 column needs a u8 cell");
                    };
                    rows.push(*value);
                }
                2 | 5 | 13 => {
                    let Cell::U16(value) = cell else {
                        panic!("a u16 column needs a u16 cell");
                    };
                    rows.extend_from_slice(&value.to_le_bytes());
                }
                3 | 6 | 8 | 9 => {
                    let Cell::U32(value) = cell else {
                        panic!("a u32 column needs a u32 cell");
                    };
                    rows.extend_from_slice(&value.to_le_bytes());
                }
                7 | 11 => {
                    rows.extend_from_slice(&string_offsets[row_index][column_index].to_le_bytes());
                }
                _ => panic!("unknown synthetic column type"),
            }
        }
    }

    let column_offset = 48usize;
    let row_offset = column_offset + 3 * column_count;
    let string_offset = row_offset + rows.len();
    let mut table = Vec::new();
    table.extend_from_slice(b"BDAT");
    table.extend_from_slice(&0x3004u32.to_le_bytes());
    table.extend_from_slice(&(column_count as u32).to_le_bytes());
    table.extend_from_slice(&(row_count as u32).to_le_bytes());
    table.extend_from_slice(&spec.base.to_le_bytes());
    table.extend_from_slice(&0u32.to_le_bytes());
    table.extend_from_slice(&(column_offset as u32).to_le_bytes());
    table.extend_from_slice(&0u32.to_le_bytes());
    table.extend_from_slice(&(row_offset as u32).to_le_bytes());
    table.extend_from_slice(&(row_length as u32).to_le_bytes());
    table.extend_from_slice(&(string_offset as u32).to_le_bytes());
    table.extend_from_slice(&(pool.len() as u32).to_le_bytes());
    for (index, (_, kind)) in spec.columns.iter().enumerate() {
        table.push(*kind);
        table.extend_from_slice(&((9 + 4 * index) as u16).to_le_bytes());
    }
    table.extend_from_slice(&rows);
    table.extend_from_slice(&pool);
    table
}

fn build_bdat(tables: &[TableSpec]) -> Vec<u8> {
    let count = tables.len();
    let encoded: Vec<Vec<u8>> = tables.iter().map(build_table).collect();
    let mut data = Vec::new();
    data.extend_from_slice(b"BDAT");
    data.extend_from_slice(&0x0100_1004u32.to_le_bytes());
    data.extend_from_slice(&(count as u32).to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    let mut offset = 16 + 4 * count;
    for table in &encoded {
        data.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += table.len().div_ceil(4) * 4;
    }
    for table in &encoded {
        data.extend_from_slice(table);
        let padding = (4 - data.len() % 4) % 4;
        data.extend(std::iter::repeat_n(0u8, padding));
    }
    let size = data.len() as u32;
    data[12..16].copy_from_slice(&size.to_le_bytes());
    data
}

struct ArchiveMember<'a> {
    path: &'a str,
    bytes: Vec<u8>,
    compress: bool,
}

fn build_archive(members: &[ArchiveMember<'_>]) -> (Vec<u8>, Vec<u8>) {
    const ALIGN: u64 = 16;
    let mut index = Vec::new();
    index.extend_from_slice(b"arh2");
    index.extend_from_slice(&(members.len() as u32).to_le_bytes());
    index.extend_from_slice(&(ALIGN as u32).to_le_bytes());
    index.extend_from_slice(&0u32.to_le_bytes());
    let mut data = Vec::new();
    for member in members {
        let stored = if member.compress {
            let payload = zstd::stream::encode_all(&member.bytes[..], 0).expect("zstd");
            let mut xbc1 = vec![0u8; 0x30];
            xbc1[..4].copy_from_slice(b"xbc1");
            xbc1[4..8].copy_from_slice(&3u32.to_le_bytes());
            xbc1[8..12].copy_from_slice(&(member.bytes.len() as u32).to_le_bytes());
            xbc1[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            xbc1.extend_from_slice(&payload);
            xbc1
        } else {
            member.bytes.clone()
        };
        let hash = bdat::xxh64(format!("/{}", member.path).as_bytes());
        index.extend_from_slice(&hash.to_le_bytes());
        index.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        index.extend_from_slice(&(member.bytes.len() as u32).to_le_bytes());
        data.extend_from_slice(&stored);
        let padding = (ALIGN - data.len() as u64 % ALIGN) % ALIGN;
        data.extend(std::iter::repeat_n(0u8, padding as usize));
    }
    (index, data)
}

/// A `DEF_PcList` fixture with the supported roster shape. Rows 1 to 22 are the party, row 50 is an
/// alternate row of the character at row 11, and the remaining rows are non-playable fillers.
fn catalog_tables() -> Vec<TableSpec> {
    let mut pc_rows = Vec::new();
    for row_id in 1..=50u32 {
        let name_ref = match row_id {
            1..=18 => 5 + row_id,
            19 => 83,
            20 => 81,
            21 => 82,
            22 => 84,
            50 => 16,
            _ => 1,
        };
        let sex = match row_id {
            1..=10 | 19 | 22 => 1,
            _ => 2,
        };
        let ui = match row_id {
            1..=18 => 2835 + row_id as u16,
            19..=22 => 2836 + row_id as u16,
            50 => 2854,
            _ => 0,
        };
        pc_rows.push(vec![
            Cell::U16(name_ref as u16),
            Cell::U16(row_id as u16),
            Cell::U16(sex),
            Cell::U8(100),
            Cell::U8(100),
            Cell::U8(100),
            Cell::U8(100),
            Cell::U16(ui),
        ]);
    }

    let mut npc_rows = Vec::new();
    for id in 1..=23u32 {
        let sex = match id {
            1..=10 | 19 | 22 => 1,
            _ => 2,
        };
        let age = match id {
            2 => UNKNOWN_AGE,
            12 => 13,
            13 => 18,
            18 => 19,
            23 => UNKNOWN_AGE,
            _ => 30,
        };
        let path_mot = if id == 11 || id == 23 {
            "pc/test/alt"
        } else {
            "pc/test/model"
        };
        npc_rows.push(vec![
            Cell::U8(sex),
            Cell::U16(age),
            Cell::Str("pc/test/base"),
            Cell::Str(path_mot),
            Cell::U16(1600 + id as u16),
        ]);
    }

    let mut avatar_rows = Vec::new();
    for face in 0..=13u32 {
        let (sex_type, scale_min, scale_max, bust_min, bust_max) = if face < 7 {
            (0u8, 92u8, 106u8, 0u8, 0u8)
        } else {
            (1u8, 89u8, 100u8, 70u8, 140u8)
        };
        avatar_rows.push(vec![
            Cell::U16(58 + face as u16),
            Cell::U8(sex_type),
            Cell::U8(0),
            Cell::U8(scale_min),
            Cell::U8(scale_max),
            Cell::U8(bust_min),
            Cell::U8(bust_min),
            Cell::U8(bust_min),
            Cell::U8(bust_max),
            Cell::U8(bust_max),
            Cell::U8(bust_max),
        ]);
    }

    vec![
        TableSpec {
            name: "DEF_PcList",
            base: 1,
            columns: vec![
                ("Name", 2),
                ("FaceID", 2),
                ("Sex", 2),
                ("Scale", 1),
                ("BustScaleX", 1),
                ("BustScaleY", 1),
                ("BustScaleZ", 1),
                ("UI", 2),
            ],
            rows: pc_rows,
        },
        TableSpec {
            name: "npc_union",
            base: 1,
            columns: vec![
                ("sex", 1),
                ("age", 2),
                ("PathChr", 7),
                ("PathMot", 7),
                ("UI", 2),
            ],
            rows: npc_rows,
        },
        TableSpec {
            name: "MNU_AvatarCharList",
            base: 0,
            columns: vec![
                ("ResourceID", 2),
                ("SexType", 1),
                ("AgeType", 1),
                ("ScaleMin", 1),
                ("ScaleMax", 1),
                ("BustScaleXMin", 1),
                ("BustScaleYMin", 1),
                ("BustScaleZMin", 1),
                ("BustScaleXMax", 1),
                ("BustScaleYMax", 1),
                ("BustScaleZMax", 1),
            ],
            rows: avatar_rows,
        },
    ]
}

fn name_table(entries: &[(u32, &'static str)]) -> TableSpec {
    let highest = entries.iter().map(|(id, _)| *id).max().unwrap_or(1);
    let rows = (1..=highest)
        .map(|id| {
            let name = entries
                .iter()
                .find(|(entry_id, _)| *entry_id == id)
                .map(|(_, name)| *name)
                .unwrap_or("");
            vec![Cell::U32(0), Cell::U16(14), Cell::Str(name)]
        })
        .collect();
    TableSpec {
        name: "DEF_PcList_ms",
        base: 1,
        columns: vec![("label", 9), ("style", 2), ("name", 7)],
        rows,
    }
}

fn catalog_tables_with_avatar_rows(keep: impl Fn(usize) -> bool) -> Vec<TableSpec> {
    let mut tables = catalog_tables();
    let avatar = tables
        .iter_mut()
        .find(|table| table.name == "MNU_AvatarCharList")
        .expect("avatar table");
    let mut index = 0;
    avatar.rows.retain(|_| {
        let keep_row = keep(index);
        index += 1;
        keep_row
    });
    tables
}

fn catalog_from_tables() -> CharacterCatalog {
    let bytes = build_bdat(&catalog_tables());
    let bdat = BdatFile::parse(bytes).expect("synthetic common.bdat");
    CharacterCatalog::from_common(&bdat).expect("catalog")
}

fn catalog_from_avatar_rows(keep: impl Fn(usize) -> bool) -> CharacterCatalog {
    let bytes = build_bdat(&catalog_tables_with_avatar_rows(keep));
    let bdat = BdatFile::parse(bytes).expect("synthetic common.bdat");
    CharacterCatalog::from_common(&bdat).expect("catalog")
}

fn ids(catalog: &CharacterCatalog) -> Vec<u32> {
    catalog
        .eligible()
        .map(|character| character.pc_id.get())
        .collect()
}

#[test]
fn the_catalog_detects_the_technically_compatible_female_set() {
    let catalog = catalog_from_tables();
    assert_eq!(catalog.characters().len(), 22);
    assert_eq!(ids(&catalog), vec![11, 12, 13, 14, 15, 16, 17, 18, 20, 21]);

    assert_eq!(
        catalog
            .character(PcId(1))
            .map(|character| character.eligibility),
        Some(Eligibility::Ineligible(IneligibleReason::Male))
    );
    assert_eq!(
        catalog
            .character(PcId(2))
            .map(|character| character.eligibility),
        Some(Eligibility::Ineligible(IneligibleReason::Male))
    );
    assert_eq!(
        catalog
            .character(PcId(12))
            .map(|character| character.eligibility),
        Some(Eligibility::Eligible)
    );
    assert_eq!(
        catalog
            .character(PcId(13))
            .map(|character| character.eligibility),
        Some(Eligibility::Eligible)
    );
}

#[test]
fn an_alternate_row_resolves_to_the_canonical_identity() {
    let catalog = catalog_from_tables();
    assert_eq!(catalog.canonical_pc_id(50), Some(PcId(11)));
    assert_eq!(catalog.canonical_pc_id(11), Some(PcId(11)));
    assert_eq!(catalog.canonical_pc_id(12), Some(PcId(12)));
    assert_eq!(catalog.canonical_pc_id(999), None);
    let character = catalog.character(PcId(11)).expect("canonical character");
    assert_eq!(character.variant_rows, vec![50]);
    // The alternate row's own npc record has an unknown age. Eligibility uses the canonical row,
    // so the character stays eligible.
    assert_eq!(character.eligibility, Eligibility::Eligible);
    assert!(catalog.unresolved_rows().is_empty());
}

#[test]
fn the_avatar_requires_a_female_face_with_a_native_bust_range() {
    let catalog = catalog_from_tables();
    assert_eq!(
        avatar_compatibility(&catalog, Some(65)),
        AvatarCompatibility::Eligible
    );
    assert_eq!(
        avatar_compatibility(&catalog, Some(58)),
        AvatarCompatibility::Unsupported
    );
    assert_eq!(
        avatar_compatibility(&catalog, None),
        AvatarCompatibility::Deferred
    );
    assert_eq!(
        avatar_compatibility(&catalog, Some(999)),
        AvatarCompatibility::Deferred
    );
    assert_eq!(
        catalog.avatar_face_by_index(7).map(|face| face.resource_id),
        Some(65)
    );
}

#[test]
fn a_compatible_female_avatar_face_is_detected() {
    assert!(catalog_from_tables().has_compatible_female_avatar_face());
    assert!(!catalog_from_avatar_rows(|_| false).has_compatible_female_avatar_face());
    assert!(!catalog_from_avatar_rows(|index| index < 7).has_compatible_female_avatar_face());
}

fn write_install_with_catalog(
    root: &Path,
    tables: &[TableSpec],
    ini: &str,
    unburger_names: Option<&[(u32, &'static str)]>,
    game_names: &[(u32, &'static str)],
    language_folder: &str,
) {
    let romfs = root.join("romfs");
    fs::create_dir_all(&romfs).expect("romfs");
    let common = build_bdat(tables);
    let game_ms = build_bdat(&[name_table(game_names)]);
    let member = format!("bdat/{language_folder}/common_ms.bdat");
    let (index, data) = build_archive(&[
        ArchiveMember {
            path: "bdat/common.bdat",
            bytes: common.clone(),
            compress: false,
        },
        ArchiveMember {
            path: &member,
            bytes: game_ms,
            compress: true,
        },
    ]);
    fs::write(romfs.join("sts.arh"), index).expect("sts.arh");
    fs::write(romfs.join("sts.ard"), data).expect("sts.ard");

    if let Some(names) = unburger_names {
        let ub = root
            .join("mods")
            .join(MOD_DIR_NAME)
            .join("romfs")
            .join("ub");
        fs::create_dir_all(&ub).expect("unburger romfs");
        fs::write(ub.join("common.bdat"), common).expect("unburger common.bdat");
        fs::write(ub.join("common_ms.bdat"), build_bdat(&[name_table(names)]))
            .expect("unburger common_ms.bdat");
    } else {
        let _ = fs::remove_dir_all(root.join("mods").join(MOD_DIR_NAME));
    }
    fs::write(root.join("nxrt.ini"), ini).expect("nxrt.ini");
}

fn write_install(
    root: &Path,
    ini: &str,
    unburger_names: Option<&[(u32, &'static str)]>,
    game_names: &[(u32, &'static str)],
    language_folder: &str,
) {
    write_install_with_catalog(
        root,
        &catalog_tables(),
        ini,
        unburger_names,
        game_names,
        language_folder,
    );
}

#[test]
fn the_surface_row_list_puts_a_compatible_avatar_row_first() {
    let temp = TempDir::new("surface-rows");
    let root = temp.path();
    let game = [(16, "Japanese Sixteen")];

    write_install(root, DISABLED_INI, None, &game, "jp");
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("data");
    let rows: Vec<(PcId, &str)> = data.surface_rows().collect();
    assert_eq!(rows.first().copied(), Some((PcId::AVATAR, AVATAR_LABEL)));
    assert_eq!(rows[0].1, "Avatar");
    let parties: Vec<(PcId, &str)> = data
        .selectable()
        .map(|(character, name)| (character.pc_id, name))
        .collect();
    assert_eq!(&rows[1..], parties.as_slice());

    write_install_with_catalog(
        root,
        &catalog_tables_with_avatar_rows(|index| index < 7),
        DISABLED_INI,
        None,
        &game,
        "jp",
    );
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("male-only data");
    assert!(!data.catalog.has_compatible_female_avatar_face());
    assert!(data.surface_rows().all(|(pc_id, _)| !pc_id.is_avatar()));
    assert_eq!(
        data.surface_rows()
            .map(|(pc_id, _)| pc_id)
            .collect::<Vec<_>>(),
        data.selectable()
            .map(|(character, _)| character.pc_id)
            .collect::<Vec<_>>()
    );
}

#[test]
fn effective_names_prefer_unburger_and_fall_back_to_the_language() {
    let temp = TempDir::new("names");
    let root = temp.path();
    let unburger = [(16, "Unburger Sixteen"), (17, "")];
    let game = [(16, "Japanese Sixteen"), (17, "Japanese Seventeen")];

    write_install(root, ENABLED_INI, Some(&unburger), &game, "jp");
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("unburger data");
    assert_eq!(data.source.text, TextSlot::Unburger);
    let character = data.catalog.character(PcId(11)).expect("character");
    assert_eq!(data.names.name_of(character), Some("Unburger Sixteen"));
    // An empty text row is missing, not a name from another table.
    assert_eq!(data.names.resolve(17), None);
    assert_eq!(data.names.resolve(999), None);
    // The id does not depend on the display name or the text source.
    assert_eq!(data.catalog.canonical_pc_id(50), Some(PcId(11)));

    write_install(root, DISABLED_INI, Some(&unburger), &game, "jp");
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("game data");
    assert_eq!(
        data.source.text,
        TextSlot::Game {
            slot: "Japanese".into(),
            folder: "jp"
        }
    );
    assert_eq!(
        data.names
            .name_of(data.catalog.character(PcId(11)).expect("character")),
        Some("Japanese Sixteen")
    );
    assert_eq!(data.names.resolve(17), Some("Japanese Seventeen"));

    // A different active language selects its own folder.
    let english = [
        "[system]\nlanguage = AmericanEnglish\n\n[mods]\norder = UNBURGER\ndisabled = UNBURGER\n",
    ];
    let english_names = [(16, "English Sixteen")];
    write_install(root, english[0], Some(&unburger), &english_names, "us");
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("english data");
    assert_eq!(
        data.source.text,
        TextSlot::Game {
            slot: "AmericanEnglish".into(),
            folder: "us"
        }
    );
    assert_eq!(data.names.resolve(16), Some("English Sixteen"));
}

#[test]
fn a_pending_or_missing_override_uses_the_game_text() {
    let temp = TempDir::new("pending");
    let root = temp.path();
    let unburger = [(16, "Unburger Sixteen")];
    let game = [(16, "English Sixteen")];

    write_install(root, PENDING_INI, Some(&unburger), &game, "jp");
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("pending data");
    assert_eq!(
        data.source.text,
        TextSlot::Game {
            slot: "Japanese".into(),
            folder: "jp"
        }
    );
    assert_eq!(
        data.names
            .name_of(data.catalog.character(PcId(11)).expect("character")),
        Some("English Sixteen")
    );

    write_install(root, ENABLED_INI, None, &game, "jp");
    let data = load_character_data(root, &root.join("nxrt.ini")).expect("no override");
    assert_eq!(data.names.resolve(16), Some("English Sixteen"));
}

#[test]
fn a_missing_or_invalid_configuration_reports_the_reason() {
    let temp = TempDir::new("errors");
    let root = temp.path();
    let game = [(16, "Japanese Sixteen")];

    // No ini: the language slot is unknown, so the text cannot be selected.
    write_install(root, "", None, &game, "jp");
    let error = load_character_data(root, &root.join("nxrt.ini")).expect_err("missing language");
    assert!(matches!(error, DataError::LanguageUnresolved(_)), "{error}");

    // An unknown language is not mapped to another language.
    write_install(root, "[system]\nlanguage = Klingon\n", None, &game, "jp");
    let error = load_character_data(root, &root.join("nxrt.ini")).expect_err("unknown language");
    assert!(matches!(error, DataError::LanguageUnresolved(_)), "{error}");

    // A present but undecodable common.bdat is refused.
    write_install(root, DISABLED_INI, None, &game, "jp");
    fs::write(root.join("romfs").join("sts.ard"), b"not a bdat file").expect("broken archive");
    let error = load_character_data(root, &root.join("nxrt.ini")).expect_err("broken data");
    assert!(
        matches!(error, DataError::Unreadable(_) | DataError::BadTable(_)),
        "{error}"
    );
}

#[test]
fn the_bdat_and_archive_readers_decode_the_supported_layout() {
    let raw = build_bdat(&catalog_tables());
    let parsed = BdatFile::parse(raw.clone()).expect("synthetic bdat");
    assert!(parsed.table("DEF_PcList").is_some());
    assert!(parsed.table("npc_union").is_some());
    assert!(parsed.table("MNU_AvatarCharList").is_some());
    assert!(parsed.table("not_a_table").is_none());

    let temp = TempDir::new("archive");
    let romfs = temp.path().join("romfs");
    fs::create_dir_all(&romfs).expect("romfs");
    let (index, data) = build_archive(&[
        ArchiveMember {
            path: "raw.bdat",
            bytes: raw.clone(),
            compress: false,
        },
        ArchiveMember {
            path: "packed.bdat",
            bytes: raw.clone(),
            compress: true,
        },
    ]);
    fs::write(romfs.join("sts.arh"), index).expect("sts.arh");
    fs::write(romfs.join("sts.ard"), data).expect("sts.ard");
    assert_eq!(
        bdat::read_archive_member(&romfs, "raw.bdat")
            .expect("raw member")
            .expect("raw bytes"),
        raw
    );
    assert_eq!(
        bdat::read_archive_member(&romfs, "packed.bdat")
            .expect("packed member")
            .expect("packed bytes"),
        raw
    );
    assert!(bdat::read_archive_member(&romfs, "missing.bdat")
        .expect("missing member")
        .is_none());
}
