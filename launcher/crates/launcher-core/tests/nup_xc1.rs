// SPDX-License-Identifier: GPL-3.0-or-later
//! XB1 DE `.nup` identity and the Switch 2 program-zero extraction.
//!
//! Every fixture is a synthetic format-1 NUP under `/tmp`; no real game dump, network or
//! reference file is read. The tests cover the title table, the `main` NSO0 Build ID, the
//! program-title ExeFS, the program index 0 RomFS and the add-on/DLC layout.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::game::GameKind;
use launcher_core::setup::dump::{extract_nup_for_game, identify_nup, scan_for_game};
use launcher_core::setup::xb1::xb1_ingest;
use launcher_core::setup::GameInput;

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

const XC1_MAIN: &str = "bb7b2f62784f5faa1282aa5f5c61ef168763dcd7";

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

fn xc1_nup(directory: &Path) -> PathBuf {
    write_nup(
        directory,
        &[
            Title::base(0x0400_FF50_0E34_A001, XC1_MAIN),
            Title::data(
                0x0400_FF50_0E34_A000,
                vec![("game.bin", b"XB1 GAME ROMFS".repeat(64))],
            ),
            Title::data(0x0100_FF50_0E34_B001, vec![("dlcver.bin", b"DLC".to_vec())]),
        ],
    )
}

#[test]
fn identity_comes_from_the_program_title_and_main_build_id() {
    let root = TempDir::new("identify");
    let nup = xc1_nup(&root.0);
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xc1));
    assert_eq!(identity.main_build_id.as_deref(), Some(XC1_MAIN));
    assert!(identity.candidates.iter().any(|p| p.kind == GameKind::Xc1));
    assert_eq!(identity.titles.len(), 3);
    assert!(identity.base().is_some_and(|title| title.has_exefs));
}

#[test]
fn program_zero_extraction_puts_the_game_romfs_at_the_root() {
    let root = TempDir::new("extract");
    let nup = xc1_nup(&root.0);
    let out = root.0.join("dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc1, &|| false, &mut |_| {}).expect("extract");

    // The Switch 2 program supplies the ExeFS; its five-byte placeholder RomFS is never used.
    assert_eq!(fs::read(out.join("exefs/main")).unwrap()[..4], *b"NSO0");
    assert!(out.join("exefs/sdk").is_file());
    assert_eq!(
        fs::read(out.join("romfs/game.bin")).unwrap(),
        b"XB1 GAME ROMFS".repeat(64)
    );
    assert!(!out.join("romfs").join("romfs").exists());
    // The add-on keeps its own title directory and is not merged into the game RomFS.
    assert!(out.join("dlc/0100FF500E34B001/romfs/dlcver.bin").is_file());
    assert!(!out.join("romfs/dlcver.bin").exists());

    let report = scan_for_game(&out, GameKind::Xc1);
    assert!(report.usable(), "{:?}", report.errors);
    let xc2 = scan_for_game(&out, GameKind::Xc2);
    assert!(!xc2.usable(), "an XB1 dump must not pass the XB2 scan");
    let xc3 = scan_for_game(&out, GameKind::Xc3);
    assert!(!xc3.usable(), "an XB1 dump must not pass the XB3 scan");

    // Setup's ingest links the extracted dump at the install root without copying it.
    let install = root.0.join("install");
    let report = xb1_ingest(&install, &GameInput::Dump(out)).expect("ingest");
    assert_eq!(report.created, vec!["exefs", "romfs"]);
    assert!(install.join("exefs/main").is_file());
    assert!(install.join("romfs/game.bin").is_file());
    assert!(!install.join("romfs/dlcver.bin").exists());
}

#[test]
fn a_matching_xb1_dump_is_reused_and_the_source_archive_is_not_copied() {
    let root = TempDir::new("reuse");
    let nup = xc1_nup(&root.0);
    let archive_before = fs::read(&nup).unwrap();
    let out = root.0.join("install").join("nup_dump");
    extract_nup_for_game(&nup, &out, GameKind::Xc1, &|| false, &mut |_| {}).expect("extract");
    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();

    // A second import of the same package reuses the finished dump instead of extracting again.
    extract_nup_for_game(&nup, &out, GameKind::Xc1, &|| false, &mut |_| {}).expect("reuse");
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert!(out.join("exefs/main").is_file());
    assert!(out.join("romfs/game.bin").is_file());

    // Import leaves the source archive unchanged and in place.
    assert!(nup.is_file());
    assert_eq!(fs::read(&nup).unwrap(), archive_before);
    assert!(!out.join(nup.file_name().unwrap()).exists());
    assert!(!out.join("archive").exists());
}

#[test]
fn program_zero_extraction_refuses_a_package_without_the_program_zero_romfs() {
    let root = TempDir::new("no-p0");
    let nup = write_nup(&root.0, &[Title::base(0x0400_FF50_0E34_A001, XC1_MAIN)]);
    let out = root.0.join("dump");
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc1, &|| false, &mut |_| {})
        .expect_err("a program without its RomFS title must fail");
    assert!(error.contains("program index 0"), "{error}");
    assert!(error.contains("XB1"), "{error}");
}

#[test]
fn a_package_without_the_program_title_is_refused() {
    let root = TempDir::new("no-program");
    let nup = write_nup(
        &root.0,
        &[Title::data(
            0x0400_FF50_0E34_A000,
            vec![("game.bin", b"data without a program".to_vec())],
        )],
    );
    let out = root.0.join("dump");
    let error = extract_nup_for_game(&nup, &out, GameKind::Xc1, &|| false, &mut |_| {})
        .expect_err("a data-only package must not import as XB1");
    assert!(error.contains("Switch 2 program"), "{error}");
}
