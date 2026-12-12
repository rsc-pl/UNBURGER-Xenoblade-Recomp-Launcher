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
        }
    }

    fn data(id: u64, files: Vec<(&'static str, Vec<u8>)>) -> Self {
        Self {
            id,
            version: 0,
            kind: 2,
            exefs: Vec::new(),
            romfs: files,
        }
    }
}

/// Write a minimal but valid format-1 `.nup` with one package entry per title. File contents are
/// uncompressed (`codec = 0`), which is the same shape the production reader must handle.
fn write_nup(directory: &Path, titles: &[Title]) -> PathBuf {
    const NO_DIR: u32 = 0xFFFF_FFFF;

    // Assign every directory id first; file ids are `dir_count + file_index`.
    let dir_count: usize = 1 + titles
        .iter()
        .map(|title| {
            1 + usize::from(!title.exefs.is_empty()) + usize::from(!title.romfs.is_empty())
        })
        .sum::<usize>();

    let mut dirs: Vec<(String, u32, u32)> = vec![(String::new(), 0, 0)];
    let mut title_dirs: Vec<(u32, u32)> = Vec::new();
    for title in titles {
        let root_id = dirs.len() as u32;
        dirs.push(("title".into(), 0, 0));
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
        title_dirs.push((root_id, exefs_id));
        let _ = romfs_id;
    }
    // Rebuild the parallel RomFS ids deterministically.
    let mut romfs_ids: Vec<u32> = Vec::new();
    {
        let mut next = 1_u32;
        for title in titles {
            next += 1; // title root
            next += u32::from(!title.exefs.is_empty());
            romfs_ids.push(if title.romfs.is_empty() { NO_DIR } else { next });
            next += u32::from(!title.romfs.is_empty());
        }
    }

    let mut files: Vec<(&'static str, Vec<u8>)> = Vec::new();
    let mut children: Vec<u32> = Vec::new();

    // Root children: one title root per package.
    dirs[0].1 = children.len() as u32;
    for (root_id, _) in &title_dirs {
        children.push(*root_id);
    }
    dirs[0].2 = title_dirs.len() as u32;

    for (index, title) in titles.iter().enumerate() {
        let (root_id, exefs_id) = title_dirs[index];
        let romfs_id = romfs_ids[index];
        dirs[root_id as usize].1 = children.len() as u32;
        let mut count = 0;
        if exefs_id != NO_DIR {
            children.push(exefs_id);
            count += 1;
        }
        if romfs_id != NO_DIR {
            children.push(romfs_id);
            count += 1;
        }
        dirs[root_id as usize].2 = count;
        if exefs_id != NO_DIR {
            dirs[exefs_id as usize].1 = children.len() as u32;
            dirs[exefs_id as usize].2 = title.exefs.len() as u32;
            for (name, bytes) in &title.exefs {
                let file_id = (dir_count + files.len()) as u32;
                children.push(file_id);
                files.push((*name, bytes.clone()));
            }
        }
        if romfs_id != NO_DIR {
            dirs[romfs_id as usize].1 = children.len() as u32;
            dirs[romfs_id as usize].2 = title.romfs.len() as u32;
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
        let (root_id, exefs_id) = title_dirs[index];
        let romfs_id = romfs_ids[index];
        let at = package_offset + index * 0x40;
        toc[at..at + 8].copy_from_slice(&title.id.to_le_bytes());
        toc[at + 0x08..at + 0x0C].copy_from_slice(&root_id.to_le_bytes());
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
    // The only RomFS-only title with content is picked as the game data title.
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
