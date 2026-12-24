// SPDX-License-Identifier: GPL-3.0-or-later
//! XC3 `.nup` identity and Switch 2 `--dlc` extraction.
//!
//! Every fixture is a synthetic format-1 NUP under `/tmp`; no real game dump, network or
//! reference file is read. The tests cover the title table, the `main` NSO0 Build ID, the
//! largest-data-title RomFS link/copy rule, the `bf3.ard` proof and profile-aware scanning.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::game::{GameKind, NupLayout};
use launcher_core::platform::fs::{HostFs, SystemHostFs};
use launcher_core::setup::dump::{
    extract_nup_for_game, extract_nup_with_layout, game_marker, identify_nup, scan_for_game,
    GAME_MARKER_FILE,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-nup-xc3-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const XC3_MAIN: &str = "d93b70bcb9347c11c815f29b6f18bda0c4acbef1";

fn hex_bytes(value: &str) -> Vec<u8> {
    (0..value.len() / 2)
        .map(|index| u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).unwrap())
        .collect()
}

fn nso(build_id: &str) -> Vec<u8> {
    let mut header = vec![0_u8; 0x100];
    header[..4].copy_from_slice(b"NSO0");
    header[0x40..0x54].copy_from_slice(&hex_bytes(build_id));
    header
}

#[derive(Clone)]
struct Title {
    id: u64,
    version: u32,
    kind: u8,
    exefs: Vec<(&'static str, Vec<u8>)>,
    romfs: Vec<(&'static str, Vec<u8>)>,
    nested_program: bool,
}

impl Title {
    fn base(id: u64, build_id: &str) -> Self {
        let mut exefs = vec![
            ("sdk", b"NSO0".to_vec()),
            ("subsdk0", b"NSO0".to_vec()),
            ("subsdk1", b"NSO0".to_vec()),
            ("subsdk2", b"NSO0".to_vec()),
            ("subsdk3", b"NSO0".to_vec()),
            ("rtld", b"NSO0".to_vec()),
        ];
        exefs.insert(0, ("main", nso(build_id)));
        Self {
            id,
            version: 0,
            kind: 0,
            exefs,
            romfs: Vec::new(),
            nested_program: false,
        }
    }

    fn data(id: u64, files: Vec<(&'static str, Vec<u8>)>) -> Self {
        Self {
            id,
            version: 0,
            kind: 2,
            exefs: Vec::new(),
            romfs: files,
            nested_program: false,
        }
    }

    fn with_romfs(mut self, files: Vec<(&'static str, Vec<u8>)>) -> Self {
        self.romfs = files;
        self
    }

    fn with_version(mut self, version: u32) -> Self {
        self.version = version;
        self
    }

    fn nested(mut self) -> Self {
        self.nested_program = true;
        self
    }
}

/// Write a minimal but valid format-1 `.nup` with one package entry per title. File contents are
/// uncompressed (`codec = 0`), which is the same shape the production reader must handle. A
/// nested title stores its sections as `<root>/program/<n>/{exefs,romfs}` and records no
/// section directories in the package record.
fn write_nup(directory: &Path, titles: &[Title]) -> PathBuf {
    const NO_DIR: u32 = 0xFFFF_FFFF;

    struct TitleDirs {
        root: u32,
        exefs: u32,
        romfs: u32,
        nested: Option<(u32, u32)>,
    }
    fn wire_dir(
        dirs: &mut [(String, u32, u32)],
        children: &mut Vec<u32>,
        parent: u32,
        child_ids: &[u32],
    ) {
        dirs[parent as usize].1 = children.len() as u32;
        dirs[parent as usize].2 = child_ids.len() as u32;
        children.extend_from_slice(child_ids);
    }

    let mut dirs: Vec<(String, u32, u32)> = vec![(String::new(), 0, 0)];
    let mut title_dirs: Vec<TitleDirs> = Vec::new();
    for title in titles {
        let root_id = dirs.len() as u32;
        dirs.push(("title".into(), 0, 0));
        let nested = if title.nested_program {
            let program_id = dirs.len() as u32;
            dirs.push(("program".into(), 0, 0));
            let slot_id = dirs.len() as u32;
            dirs.push(("0".into(), 0, 0));
            Some((program_id, slot_id))
        } else {
            None
        };
        let exefs_id = if title.exefs.is_empty() {
            NO_DIR
        } else {
            let id = dirs.len() as u32;
            dirs.push(("exefs".into(), 0, 0));
            id
        };
        let romfs_id = if title.romfs.is_empty() {
            NO_DIR
        } else {
            let id = dirs.len() as u32;
            dirs.push(("romfs".into(), 0, 0));
            id
        };
        title_dirs.push(TitleDirs {
            root: root_id,
            exefs: exefs_id,
            romfs: romfs_id,
            nested,
        });
    }
    let dir_count = dirs.len();
    let mut files: Vec<(&'static str, Vec<u8>)> = Vec::new();
    let mut children: Vec<u32> = Vec::new();

    dirs[0].1 = 0;
    dirs[0].2 = title_dirs.len() as u32;
    for title in &title_dirs {
        children.push(title.root);
    }

    for (index, title) in titles.iter().enumerate() {
        let d = &title_dirs[index];
        let mut sections = Vec::new();
        if d.exefs != NO_DIR {
            sections.push(d.exefs);
        }
        if d.romfs != NO_DIR {
            sections.push(d.romfs);
        }
        match d.nested {
            Some((program_id, slot_id)) => {
                wire_dir(&mut dirs, &mut children, d.root, &[program_id]);
                wire_dir(&mut dirs, &mut children, program_id, &[slot_id]);
                wire_dir(&mut dirs, &mut children, slot_id, &sections);
            }
            None => wire_dir(&mut dirs, &mut children, d.root, &sections),
        }
        if d.exefs != NO_DIR {
            dirs[d.exefs as usize].1 = children.len() as u32;
            dirs[d.exefs as usize].2 = title.exefs.len() as u32;
            for (name, bytes) in &title.exefs {
                let file_id = (dir_count + files.len()) as u32;
                children.push(file_id);
                files.push((*name, bytes.clone()));
            }
        }
        if d.romfs != NO_DIR {
            dirs[d.romfs as usize].1 = children.len() as u32;
            dirs[d.romfs as usize].2 = title.romfs.len() as u32;
            for (name, bytes) in &title.romfs {
                let file_id = (dir_count + files.len()) as u32;
                children.push(file_id);
                files.push((*name, bytes.clone()));
            }
        }
    }

    let mut pool = Vec::new();
    let mut names: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    let mut name_at = |name: &str, pool: &mut Vec<u8>| {
        *names.entry(name.to_string()).or_insert_with(|| {
            let offset = pool.len() as u32;
            pool.extend_from_slice(name.as_bytes());
            (offset, name.len() as u32)
        })
    };
    for (name, _, _) in &dirs {
        // The empty root name must not reserve a shared entry that looks like a real name.
        if name.is_empty() {
            continue;
        }
        name_at(name, &mut pool);
    }
    for (name, _) in &files {
        name_at(name, &mut pool);
    }
    let name = |value: &str| names.get(value).copied().unwrap_or((0, 0));

    let package_offset = 0x30_usize;
    let dirs_offset = package_offset + titles.len() * 0x40;
    let files_offset = dirs_offset + dirs.len() * 0x18;
    let children_offset = files_offset + files.len() * 0x50;
    let pool_offset = children_offset + children.len() * 4;
    let mut toc = vec![0_u8; pool_offset + pool.len()];
    toc[..4].copy_from_slice(b"TOC\x01");
    toc[4..8].copy_from_slice(&(titles.len() as u32).to_le_bytes());
    toc[8..16].copy_from_slice(&(dirs.len() as u64).to_le_bytes());
    toc[0x10..0x18].copy_from_slice(&(files.len() as u64).to_le_bytes());
    toc[0x18..0x20].copy_from_slice(&(pool_offset as u64).to_le_bytes());
    toc[0x20..0x28].copy_from_slice(&(pool.len() as u64).to_le_bytes());

    let mut contents = Vec::new();
    let mut extent = 0x80_u64 + toc.len() as u64;
    for (index, title) in titles.iter().enumerate() {
        let d = &title_dirs[index];
        let exefs_id = if title.nested_program {
            NO_DIR
        } else {
            d.exefs
        };
        let romfs_id = if title.nested_program {
            NO_DIR
        } else {
            d.romfs
        };
        let at = package_offset + index * 0x40;
        toc[at..at + 8].copy_from_slice(&title.id.to_le_bytes());
        toc[at + 0x08..at + 0x0C].copy_from_slice(&d.root.to_le_bytes());
        toc[at + 0x0C..at + 0x10].copy_from_slice(&exefs_id.to_le_bytes());
        toc[at + 0x10..at + 0x14].copy_from_slice(&romfs_id.to_le_bytes());
        toc[at + 0x14..at + 0x18].copy_from_slice(&title.version.to_le_bytes());
        toc[at + 0x18] = title.kind;
    }
    for (index, (dir_name, first_child, child_count)) in dirs.iter().enumerate() {
        let at = dirs_offset + index * 0x18;
        let (offset, length) = name(dir_name);
        toc[at..at + 4].copy_from_slice(&offset.to_le_bytes());
        toc[at + 4..at + 8].copy_from_slice(&length.to_le_bytes());
        toc[at + 8..at + 0xC].copy_from_slice(&first_child.to_le_bytes());
        toc[at + 0xC..at + 0x10].copy_from_slice(&child_count.to_le_bytes());
    }
    for (index, (file_name, bytes)) in files.iter().enumerate() {
        let at = files_offset + index * 0x50;
        let (offset, length) = name(file_name);
        toc[at..at + 4].copy_from_slice(&offset.to_le_bytes());
        toc[at + 4..at + 8].copy_from_slice(&length.to_le_bytes());
        toc[at + 8..at + 0x10].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        toc[at + 0x10..at + 0x18].copy_from_slice(&extent.to_le_bytes());
        toc[at + 0x18..at + 0x20].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        toc[at + 0x40] = 0;
        contents.extend_from_slice(bytes);
        extent += bytes.len() as u64;
    }
    for (index, child) in children.iter().enumerate() {
        let at = children_offset + index * 4;
        toc[at..at + 4].copy_from_slice(&child.to_le_bytes());
    }
    toc[pool_offset..].copy_from_slice(&pool);

    let file_size = 0x80_u64 + toc.len() as u64 + contents.len() as u64;
    let mut header = vec![0_u8; 0x80];
    header[..4].copy_from_slice(b"NUP\x01");
    header[0x08..0x10].copy_from_slice(&0x80_u64.to_le_bytes());
    header[0x10..0x18].copy_from_slice(&(toc.len() as u64).to_le_bytes());
    header[0x40..0x48].copy_from_slice(&file_size.to_le_bytes());
    header[0x50..0x60].copy_from_slice(&[0xA3; 16]);

    let path = directory.join("game.nup");
    let mut bytes = header;
    bytes.extend_from_slice(&toc);
    bytes.extend_from_slice(&contents);
    fs::write(&path, bytes).unwrap();
    path
}

fn xc3_nup(directory: &Path) -> PathBuf {
    write_nup(
        directory,
        &[
            Title::base(0x0100_74F0_1326_2000, XC3_MAIN),
            Title::data(
                0x0100_74F0_1326_2001,
                vec![("bf3.ard", b"XC3 ROMFS".repeat(32))],
            ),
            Title::data(
                0x0100_74F0_1326_3001,
                vec![("dlc.bin", b"FUTURE REDEEMED".to_vec())],
            ),
        ],
    )
}

const XC3_PROGRAM: u64 = 0x0400_74F0_1326_2001;
const XC3_DATA: u64 = 0x0100_74F0_1326_3009;

fn program_placeholder() -> Title {
    Title::base(XC3_PROGRAM, XC3_MAIN).with_romfs(vec![("dummy.bin", b"dummy".to_vec())])
}

/// A retail-shaped XB3 package: the program title carries ExeFS and a placeholder RomFS, and
/// separate add-on titles carry the game archive and the normal DLC content.
fn xc3_retail_nup(directory: &Path) -> PathBuf {
    write_nup(
        directory,
        &[
            program_placeholder(),
            Title::data(
                0x0100_74F0_1326_3001,
                vec![("dlc1.bin", b"FUTURE REDEEMED".to_vec())],
            ),
            Title::data(
                0x0100_74F0_1326_3002,
                vec![("dlc2.bin", b"WAVE 2".to_vec())],
            ),
            Title::data(
                XC3_DATA,
                vec![
                    ("bf3.ard", b"XC3 GAME ROMFS".repeat(128)),
                    ("bf3.arh", b"XC3 GAME INDEX".repeat(16)),
                ],
            ),
        ],
    )
}

fn remove_root_romfs(out: &Path) {
    let link = out.join("romfs");
    if SystemHostFs.is_reparse(&link) {
        SystemHostFs.remove_link(&link).unwrap();
    } else if link.is_dir() {
        fs::remove_dir_all(&link).unwrap();
    } else if link.exists() {
        fs::remove_file(&link).unwrap();
    }
}

fn replace_root_romfs_with_placeholder(out: &Path) {
    remove_root_romfs(out);
    let link = out.join("romfs");
    fs::create_dir_all(&link).unwrap();
    fs::write(link.join("dummy.bin"), b"dummy").unwrap();
    let _ = fs::remove_file(out.join(GAME_MARKER_FILE));
}

#[test]
fn identity_comes_from_the_title_table_and_main_build_id() {
    let root = TempDir::new("identify");
    let nup = xc3_nup(&root.0);
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xc3));
    assert_eq!(identity.main_build_id.as_deref(), Some(XC3_MAIN));
    assert!(identity.candidates.iter().any(|p| p.kind == GameKind::Xc3));
    assert_eq!(identity.titles.len(), 3);
    assert!(identity.base().is_some_and(|title| title.has_exefs));
    // The archive-bearing title is the game data title.
    assert_eq!(
        identity.data_title().map(|title| title.title_id),
        Some(0x0100_74F0_1326_2001)
    );
    assert_eq!(
        identity.normal_dlc_ids(),
        vec!["010074F013263001".to_string()]
    );
}

#[test]
fn an_unknown_title_family_is_not_identified() {
    let root = TempDir::new("unknown");
    let nup = write_nup(
        &root.0,
        &[Title::base(
            0x0100_0000_0000_0001,
            "0000000000000000000000000000000000000001",
        )],
    );
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, None);
    assert!(identity.candidates.is_empty());
}

#[test]
fn switch2_extraction_links_the_largest_data_title_and_keeps_normal_dlc() {
    let root = TempDir::new("extract");
    let nup = xc3_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_with_layout(&nup, &out, NupLayout::Switch2Dlc, &|| false, &mut |_| {})
        .expect("extract");

    // The base ExeFS is at the root, not under `base/`.
    assert_eq!(fs::read(out.join("exefs/main")).unwrap()[..4], *b"NSO0");
    assert!(!out.join("base").exists());

    // The data title is extracted once and `romfs` points at it.
    assert!(out.join("dlc/010074F013262001/romfs/bf3.ard").is_file());
    assert!(out.join("dlc/010074F013263001/romfs/dlc.bin").is_file());
    let link = out.join("romfs");
    assert!(
        fs::symlink_metadata(&link)
            .expect("romfs link")
            .file_type()
            .is_symlink(),
        "the Switch 2 layout must link `romfs` to the data title, not duplicate it"
    );
    assert_eq!(
        fs::read(link.join("bf3.ard")).unwrap(),
        b"XC3 ROMFS".repeat(32)
    );

    let report = scan_for_game(&out, GameKind::Xc3);
    assert!(report.usable(), "{:?}", report.errors);
    assert!(report
        .chosen
        .as_ref()
        .is_some_and(|candidate| candidate.checks.iter().all(|check| check.ok)));
    let xc2 = scan_for_game(&out, GameKind::Xc2);
    assert!(!xc2.usable(), "an XC3 dump must not pass the XC2 scan");
}

#[test]
fn switch2_extraction_refuses_a_package_without_bf3_ard() {
    let root = TempDir::new("no-ard");
    let nup = write_nup(
        &root.0,
        &[
            Title::base(0x0100_74F0_1326_2000, XC3_MAIN),
            Title::data(
                0x0100_74F0_1326_2001,
                vec![("something.bin", b"not the game".to_vec())],
            ),
        ],
    );
    let out = root.0.join("dump");
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("missing bf3.ard must fail");
    assert!(error.contains("bf3.ard"), "{error}");
    assert!(error.contains("XB3"), "{error}");
}

#[test]
fn extraction_refuses_a_root_whose_main_build_id_belongs_to_the_other_game() {
    // A pre-marker XB2 dump: no `.launcher-game`, but its base `main` NSO is proof. An XB3
    // extraction must stop before writing anything there.
    let root = TempDir::new("pre-marker");
    let out = root.0.join("xb2-dump");
    let xc2_build_id = GameKind::Xc2.profile().supported_main_build_ids[0];
    fs::create_dir_all(out.join("exefs")).unwrap();
    fs::write(out.join("exefs/main"), nso(xc2_build_id)).unwrap();
    fs::write(out.join("keep.me"), b"player data").unwrap();

    let nup = xc3_nup(&root.0);
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("an XB2 dump must not become an XB3 install");
    assert!(error.contains("XB2"), "{error}");
    assert!(error.contains("separate install root"), "{error}");
    assert_eq!(game_marker(&out), None);
    assert!(!out.join("romfs/bf3.ard").exists());
    assert_eq!(fs::read(out.join("keep.me")).unwrap(), b"player data");
}

#[test]
fn extraction_refuses_a_pre_marker_base_dump_of_the_other_game() {
    // XC2 installs imported before `.launcher-game` keep the upstream `nup_dump/base/exefs`
    // shape; the base `main` Build ID is still proof and must stop an XB3 import.
    let root = TempDir::new("pre-marker-base");
    let out = root.0.join("xb2-dump");
    let xc2_build_id = GameKind::Xc2.profile().supported_main_build_ids[0];
    fs::create_dir_all(out.join("base/exefs")).unwrap();
    fs::write(out.join("base/exefs/main"), nso(xc2_build_id)).unwrap();
    fs::write(out.join("keep.me"), b"player data").unwrap();

    let nup = xc3_nup(&root.0);
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("an XB2 base dump must not become an XB3 install");
    assert!(error.contains("XB2"), "{error}");
    assert!(error.contains("separate install root"), "{error}");
    assert_eq!(game_marker(&out), None);
    assert!(!out.join("romfs/bf3.ard").exists());
    assert_eq!(fs::read(out.join("keep.me")).unwrap(), b"player data");
}

#[test]
fn extraction_refuses_a_pre_marker_nup_dump_of_the_other_game() {
    // The upstream Switch 2 `--dlc` import writes `nup_dump/exefs/main`; an XB3 install created
    // that way has no `.launcher-game` marker. Its `main` Build ID is still proof.
    let root = TempDir::new("pre-marker-nup");
    let out = root.0.join("xb2-nup-dump");
    let xc2_build_id = GameKind::Xc2.profile().supported_main_build_ids[0];
    fs::create_dir_all(out.join("nup_dump/exefs")).unwrap();
    fs::write(out.join("nup_dump/exefs/main"), nso(xc2_build_id)).unwrap();
    fs::write(out.join("keep.me"), b"player data").unwrap();

    let nup = xc3_nup(&root.0);
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("an XB2 nup_dump must not become an XB3 install");
    assert!(error.contains("XB2"), "{error}");
    assert!(error.contains("separate install root"), "{error}");
    assert_eq!(game_marker(&out), None);
    assert_eq!(fs::read(out.join("keep.me")).unwrap(), b"player data");
}

#[test]
fn extraction_records_the_game_marker_and_refuses_the_other_game() {
    let root = TempDir::new("marker");
    let nup = xc3_nup(&root.0);
    let out = root.0.join("xb3");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).unwrap();
    assert_eq!(game_marker(&out).as_deref(), Some("xb3"));
    assert_eq!(
        fs::read_to_string(out.join(GAME_MARKER_FILE))
            .unwrap()
            .trim(),
        "xb3"
    );

    // Re-extracting the same game into its own root is allowed.
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).unwrap();
    assert_eq!(game_marker(&out).as_deref(), Some("xb3"));

    // Claiming an XB3 root for XB2 is refused before anything is replaced.
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc2, &|| false, &mut |_| {})
        .expect_err("an XB3 root must not become an XB2 install");
    assert!(error.contains("XB3"), "{error}");
    assert!(error.contains("separate install root"), "{error}");
    assert_eq!(game_marker(&out).as_deref(), Some("xb3"));

    // And an XB2-marked root rejects an XB3 extraction.
    let xb2 = root.0.join("xb2");
    fs::create_dir_all(&xb2).unwrap();
    fs::write(xb2.join(GAME_MARKER_FILE), "xb2").unwrap();
    let error = extract_nup_for_game(&nup, &xb2, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("an XB2 root must not become an XB3 install");
    assert!(error.contains("XB2"), "{error}");
    assert!(error.contains("separate install root"), "{error}");
}

#[test]
fn retail_shaped_identity_selects_the_program_and_the_archive_data_title() {
    let root = TempDir::new("retail-identity");
    let nup = xc3_retail_nup(&root.0);
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xc3));
    assert_eq!(identity.main_build_id.as_deref(), Some(XC3_MAIN));
    assert_eq!(
        identity.base().map(|title| title.title_id),
        Some(XC3_PROGRAM)
    );
    assert_eq!(
        identity.data_title().map(|title| title.title_id),
        Some(XC3_DATA)
    );
    assert_eq!(
        identity.normal_dlc_ids(),
        vec![
            "010074F013263001".to_string(),
            "010074F013263002".to_string()
        ]
    );
}

#[test]
fn retail_shaped_extraction_skips_the_placeholder_and_links_the_data_title() {
    let root = TempDir::new("retail-extract");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");

    let main = fs::read(out.join("exefs/main")).unwrap();
    assert_eq!(&main[..4], b"NSO0");
    assert_eq!(&main[0x40..0x54], &hex_bytes(XC3_MAIN)[..]);
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert!(out.join("dlc/010074F013263009/romfs/bf3.ard").is_file());
    assert!(out.join("dlc/010074F013263009/romfs/bf3.arh").is_file());
    assert!(out.join("dlc/010074F013263001/romfs/dlc1.bin").is_file());
    assert!(out.join("dlc/010074F013263002/romfs/dlc2.bin").is_file());

    let link = out.join("romfs");
    assert!(
        SystemHostFs.is_reparse(&link),
        "the Switch 2 layout must link `romfs` to the data title"
    );
    assert_eq!(
        fs::read(link.join("bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert!(!out.join("romfs/dummy.bin").exists());
    assert!(!out.join("dummy.bin").exists());

    let report = scan_for_game(&out, GameKind::Xc3);
    assert!(report.usable(), "{:?}", report.errors);
    assert!(report
        .chosen
        .as_ref()
        .is_some_and(|candidate| candidate.checks.iter().all(|check| check.ok)));
    for game in [GameKind::Xc2, GameKind::Xc1, GameKind::Xcx] {
        assert!(
            !scan_for_game(&out, game).usable(),
            "an XC3 dump must not pass the {} scan",
            game.label()
        );
    }
}

#[test]
fn program_title_supplies_exefs_when_a_base_exefs_title_is_present() {
    let root = TempDir::new("program-preference");
    let nup = write_nup(
        &root.0,
        &[
            Title::base(
                0x0100_74F0_1326_2000,
                "1111111111111111111111111111111111111111",
            )
            .with_version(9),
            program_placeholder(),
            Title::data(
                XC3_DATA,
                vec![
                    ("bf3.ard", b"XC3 GAME ROMFS".repeat(16)),
                    ("bf3.arh", b"XC3 GAME INDEX".to_vec()),
                ],
            ),
        ],
    );
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xc3));
    assert_eq!(identity.main_build_id.as_deref(), Some(XC3_MAIN));
    assert_eq!(
        identity.base().map(|title| title.title_id),
        Some(XC3_PROGRAM)
    );
    assert_eq!(
        identity.data_title().map(|title| title.title_id),
        Some(XC3_DATA)
    );

    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let main = fs::read(out.join("exefs/main")).unwrap();
    assert_eq!(&main[0x40..0x54], &hex_bytes(XC3_MAIN)[..]);
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(16)
    );
    assert!(!out.join("romfs/dummy.bin").exists());
}

#[test]
fn archive_bearing_data_title_wins_over_a_larger_addon() {
    let root = TempDir::new("archive-rule");
    let nup = write_nup(
        &root.0,
        &[
            program_placeholder(),
            Title::data(
                0x0100_74F0_1326_3001,
                vec![("big-dlc.bin", vec![b'D'; 4096])],
            ),
            Title::data(XC3_DATA, vec![("bf3.ard", b"small archive".to_vec())]),
        ],
    );
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(
        identity.data_title().map(|title| title.title_id),
        Some(XC3_DATA)
    );
    assert_eq!(
        identity.normal_dlc_ids(),
        vec!["010074F013263001".to_string()]
    );

    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"small archive"
    );
    assert!(!out.join("romfs/big-dlc.bin").exists());
    assert!(out.join("dlc/010074F013263001/romfs/big-dlc.bin").is_file());
}

#[test]
fn generic_switch2_layout_skips_a_placeholder_base_romfs_for_a_larger_data_title() {
    let root = TempDir::new("generic-placeholder");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_with_layout(&nup, &out, NupLayout::Switch2Dlc, &|| false, &mut |_| {})
        .expect("extract");
    assert!(out.join("dlc/010074F013263009/romfs/bf3.ard").is_file());
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert!(!out.join("romfs/dummy.bin").exists());
}

#[test]
fn retail_shaped_program_without_archive_is_refused_with_the_missing_archive_error() {
    let root = TempDir::new("retail-no-ard");
    let nup = write_nup(
        &root.0,
        &[
            program_placeholder(),
            Title::data(
                0x0100_74F0_1326_3001,
                vec![("dlc.bin", b"not the game".to_vec())],
            ),
        ],
    );
    let out = root.0.join("dump");
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("a package without the archive must fail");
    assert!(error.contains("bf3.ard"), "{error}");
    assert!(error.contains("XB3"), "{error}");
}

#[test]
fn program_romfs_with_the_archive_is_extracted_at_the_root() {
    let root = TempDir::new("program-romfs-archive");
    let nup = write_nup(
        &root.0,
        &[
            Title::base(XC3_PROGRAM, XC3_MAIN).with_romfs(vec![
                ("bf3.ard", b"PROGRAM ARCHIVE".to_vec()),
                ("bf3.arh", b"PROGRAM INDEX".to_vec()),
            ]),
            Title::data(
                0x0100_74F0_1326_3001,
                vec![("dlc.bin", b"FUTURE REDEEMED".to_vec())],
            ),
        ],
    );
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xc3));
    assert_eq!(
        identity.base().map(|title| title.title_id),
        Some(XC3_PROGRAM)
    );
    assert!(identity.data_title().is_none());
    assert_eq!(
        identity.normal_dlc_ids(),
        vec!["010074F013263001".to_string()]
    );

    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"PROGRAM ARCHIVE"
    );
    assert!(out.join("romfs/bf3.arh").is_file());
    assert!(!fs::symlink_metadata(out.join("romfs"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(out.join("dlc/010074F013263001/romfs/dlc.bin").is_file());
}

#[test]
fn reuse_creates_a_missing_root_romfs_link() {
    let root = TempDir::new("reuse-missing-romfs");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    let link = out.join("romfs");
    remove_root_romfs(&out);
    assert!(!link.exists());

    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect("reuse creates the missing romfs view");
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert!(!out.join("romfs/dummy.bin").exists());
    assert!(SystemHostFs.is_reparse(&link));
}

#[test]
fn nested_program_package_directories_are_resolved_for_identity_and_extraction() {
    let root = TempDir::new("nested-program");
    let nup = write_nup(
        &root.0,
        &[
            program_placeholder().nested(),
            Title::data(
                0x0100_74F0_1326_3001,
                vec![("dlc.bin", b"FUTURE REDEEMED".to_vec())],
            ),
            Title::data(
                XC3_DATA,
                vec![
                    ("bf3.ard", b"XC3 GAME ROMFS".repeat(32)),
                    ("bf3.arh", b"XC3 GAME INDEX".to_vec()),
                ],
            )
            .nested(),
        ],
    );
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xc3));
    assert_eq!(identity.main_build_id.as_deref(), Some(XC3_MAIN));
    assert_eq!(
        identity.base().map(|title| title.title_id),
        Some(XC3_PROGRAM)
    );
    assert_eq!(
        identity.data_title().map(|title| title.title_id),
        Some(XC3_DATA)
    );
    assert_eq!(
        identity.normal_dlc_ids(),
        vec!["010074F013263001".to_string()]
    );

    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let main = fs::read(out.join("exefs/main")).unwrap();
    assert_eq!(&main[0x40..0x54], &hex_bytes(XC3_MAIN)[..]);
    assert!(out.join("dlc/010074F013263009/romfs/bf3.arh").is_file());
    assert!(out.join("dlc/010074F013263001/romfs/dlc.bin").is_file());
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(32)
    );
    assert!(!out.join("romfs/dummy.bin").exists());
}

#[test]
fn reuse_repairs_a_placeholder_root_romfs_from_an_existing_marker() {
    let root = TempDir::new("reuse-repair");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    replace_root_romfs_with_placeholder(&out);

    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    let expected_marker = format!(
        "{}:{}:dlc:switch2",
        "a3".repeat(16),
        fs::metadata(&nup).unwrap().len()
    );
    assert_eq!(
        marker, expected_marker,
        "reuse accepts the existing uuid:file_size:dlc:switch2 marker"
    );
    let sentinel = out.join("dlc/010074F013263001/romfs/sentinel.txt");
    fs::write(&sentinel, b"keep this addon").unwrap();
    let data_extra = out.join("dlc/010074F013263009/romfs/user-extra.bin");
    fs::write(&data_extra, b"keep this data").unwrap();
    let data_archive = out.join("dlc/010074F013263009/romfs/bf3.ard");
    let data_before = fs::read(&data_archive).unwrap();

    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect("reuse repairs the placeholder root");
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert!(!out.join("romfs/dummy.bin").exists());
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep this addon");
    assert_eq!(fs::read(&data_extra).unwrap(), b"keep this data");
    assert_eq!(fs::read(&data_archive).unwrap(), data_before);
    assert_eq!(game_marker(&out).as_deref(), Some("xb3"));
    #[cfg(unix)]
    assert!(fs::symlink_metadata(out.join("romfs"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn reuse_keeps_an_existing_correct_manual_data_title_link() {
    let root = TempDir::new("reuse-correct-link");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    let sentinel = out.join("dlc/010074F013263001/romfs/sentinel.txt");
    fs::write(&sentinel, b"keep").unwrap();
    #[cfg(unix)]
    let before = {
        let link = out.join("romfs");
        remove_root_romfs(&out);
        let target = out.join("dlc/010074F013263009/romfs");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        use std::os::unix::fs::MetadataExt;
        (
            fs::read_link(&link).unwrap(),
            fs::symlink_metadata(&link).unwrap().ino(),
        )
    };

    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("reuse");
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let link = out.join("romfs");
        assert_eq!(fs::read_link(&link).unwrap(), before.0);
        assert_eq!(fs::symlink_metadata(&link).unwrap().ino(), before.1);
    }
}

#[test]
fn reuse_keeps_a_manual_link_that_exposes_the_archive() {
    let root = TempDir::new("reuse-manual-archive");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    #[cfg(unix)]
    let before = {
        let link = out.join("romfs");
        remove_root_romfs(&out);
        let elsewhere = root.0.join("manual-romfs");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("bf3.ard"), b"manual archive").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        use std::os::unix::fs::MetadataExt;
        (
            fs::read_link(&link).unwrap(),
            fs::symlink_metadata(&link).unwrap().ino(),
        )
    };

    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("reuse");
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert!(out.join("romfs/bf3.ard").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let link = out.join("romfs");
        assert_eq!(fs::read_link(&link).unwrap(), before.0);
        assert_eq!(fs::symlink_metadata(&link).unwrap().ino(), before.1);
        assert_eq!(
            fs::read(root.0.join("manual-romfs/bf3.ard")).unwrap(),
            b"manual archive"
        );
    }
}

#[test]
fn reuse_preserves_an_unrecognised_root_romfs_directory() {
    let root = TempDir::new("reuse-preserve-dir");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    let link = out.join("romfs");
    remove_root_romfs(&out);
    fs::create_dir_all(&link).unwrap();
    fs::write(link.join("player-notes.txt"), b"keep my notes").unwrap();
    let sentinel = out.join("dlc/010074F013263001/romfs/sentinel.txt");
    fs::write(&sentinel, b"keep").unwrap();
    let data_archive = out.join("dlc/010074F013263009/romfs/bf3.ard");
    let data_before = fs::read(&data_archive).unwrap();

    let error = extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {})
        .expect_err("a preserved directory without the archive must fail validation");
    assert!(error.contains("bf3.ard"), "{error}");
    assert!(error.contains("XB3"), "{error}");
    assert_eq!(
        fs::read(link.join("player-notes.txt")).unwrap(),
        b"keep my notes"
    );
    assert!(!link.join("bf3.ard").exists());
    assert!(!link.join("dummy.bin").exists());
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    assert_eq!(fs::read(&data_archive).unwrap(), data_before);
}

#[cfg(unix)]
#[test]
fn reuse_replaces_a_redirected_or_broken_root_romfs_link_without_touching_the_target() {
    let root = TempDir::new("reuse-redirected-link");
    let nup = xc3_retail_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("extract");
    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    let link = out.join("romfs");
    remove_root_romfs(&out);
    let elsewhere = root.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("keep.bin"), b"target data").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();

    extract_nup_for_game(&nup, &out, GameKind::Xc3, &|| false, &mut |_| {}).expect("reuse");
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert_eq!(
        fs::read(out.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert_eq!(
        fs::read(elsewhere.join("keep.bin")).unwrap(),
        b"target data"
    );

    // A broken link is replaced the same way.
    let out_broken = root.0.join("dump-broken");
    extract_nup_for_game(&nup, &out_broken, GameKind::Xc3, &|| false, &mut |_| {})
        .expect("extract");
    let broken_marker = fs::read_to_string(out_broken.join(".nup_done")).unwrap();
    let broken_link = out_broken.join("romfs");
    remove_root_romfs(&out_broken);
    std::os::unix::fs::symlink(root.0.join("missing-target"), &broken_link).unwrap();

    extract_nup_for_game(&nup, &out_broken, GameKind::Xc3, &|| false, &mut |_| {}).expect("reuse");
    assert_eq!(
        fs::read_to_string(out_broken.join(".nup_done")).unwrap(),
        broken_marker
    );
    assert_eq!(
        fs::read(out_broken.join("romfs/bf3.ard")).unwrap(),
        b"XC3 GAME ROMFS".repeat(128)
    );
    assert!(!out_broken.join("romfs/dummy.bin").exists());
}
