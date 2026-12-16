// SPDX-License-Identifier: GPL-3.0-or-later
//! XBX `.nup` identity and the Switch 2 Edition program selection.
//!
//! A Switch 2 Edition package carries two executable sets: the Switch 1 base title and the
//! Switch 2 program. Every fixture is a synthetic format-1 NUP in the system temporary directory;
//! no game data is read. The tests prove that one coherent program set is selected, that the base
//! and update RomFS data is merged in version order, and that a dump from the other executable set
//! is refused.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::game::{GameKind, XCX_MODULES};
use launcher_core::setup::dump::{extract_nup_for_game, identify_nup, scan_for_game};
use launcher_core::setup::xcx::{
    stage_xcx_vanilla_exefs, xcx_ingest, xcx_native_lift, XcxPaths, XCX_PATCHED_EXEFS_REL,
};
use launcher_core::setup::GameInput;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-nup-xcx-{}-{tag}-{}",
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

const SWITCH2_MAIN: &str = "cecd404955035a51747c746cfa652e10d3ebbbb2";
const SWITCH2_SDK: &str = "dfb937c3d3e764f8393c5ce38dd276bf49b6bfe8";
const SWITCH2_SUBSDK0: &str = "03d74164c82e09504dcc218ae4493f62292ea21d";
const SWITCH2_RTLD: &str = "e8d03a20f69a04de1aa5ee3af3df0fce64fbbf15";
const SWITCH1_MAIN: &str = "ec4ed46bbc4a9ebbe7ce0af7a4a8ebbc09e5724a";
const SWITCH1_SDK: &str = "cff74470477c5fc65bb2538fd4a72441e613b40c";
const SWITCH1_SUBSDK0: &str = "99f9fc3860de320166ad07a6442a64f4d137e67c";
const SWITCH1_RTLD: &str = "0f378e93d068e7bf1d8352795a43017d3fe904b1";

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

/// An ExeFS module with the NSO0 magic and a marker after the header, so a test can tell which
/// executable set produced the file.
fn module(build_id: &str, marker: &[u8], bytes: usize) -> Vec<u8> {
    let mut contents = nso(build_id);
    contents.extend_from_slice(marker);
    contents.resize(bytes.max(contents.len()), b'.');
    contents
}

fn program_modules(
    build_ids: [&str; 4],
    npdm_bytes: usize,
    marker: &[u8],
    module_bytes: usize,
) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("main", module(build_ids[0], marker, module_bytes)),
        ("sdk", module(build_ids[1], marker, module_bytes)),
        ("subsdk0", module(build_ids[2], marker, module_bytes)),
        ("rtld", module(build_ids[3], marker, module_bytes)),
        ("main.npdm", vec![0xA5; npdm_bytes]),
    ]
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
    fn base(
        id: u64,
        version: u32,
        build_ids: [&str; 4],
        npdm_bytes: usize,
        marker: &[u8],
        bytes: usize,
    ) -> Self {
        Self {
            id,
            version,
            kind: 0,
            exefs: program_modules(build_ids, npdm_bytes, marker, bytes),
            romfs: Vec::new(),
        }
    }

    fn romfs(mut self, files: Vec<(&'static str, Vec<u8>)>) -> Self {
        self.romfs = files;
        self
    }

    fn addon(id: u64, files: Vec<(&'static str, Vec<u8>)>) -> Self {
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
        if !title.romfs.is_empty() {
            dirs.push(("romfs".into(), 0, 0));
        }
        title_dirs.push((root_id, exefs_id));
    }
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
    header[0x50..0x60].copy_from_slice(&[0xA4; 16]);

    let path = directory.join("game.nup");
    let mut bytes = header;
    bytes.extend_from_slice(&toc);
    bytes.extend_from_slice(&contents);
    fs::write(&path, bytes).unwrap();
    path
}

/// A package layout with both Switch generations: the Switch 2 program is listed first, the Switch 1 base second, and
/// both carry an ExeFS. The update also carries the changed RomFS data and two add-ons follow.
fn xcx_nup(directory: &Path) -> PathBuf {
    write_nup(
        directory,
        &[
            Title::base(
                0x0400_4530_19AA_8001,
                2,
                [SWITCH2_MAIN, SWITCH2_SDK, SWITCH2_SUBSDK0, SWITCH2_RTLD],
                1860,
                b"switch2-program",
                700,
            )
            .romfs(vec![
                ("sts.ard", b"switch2 sts".to_vec()),
                ("movie_updated.bin", b"updated".to_vec()),
            ]),
            Title::base(
                0x0100_4530_19AA_8000,
                0,
                [SWITCH1_MAIN, SWITCH1_SDK, SWITCH1_SUBSDK0, SWITCH1_RTLD],
                1604,
                b"switch1-base",
                3000,
            )
            .romfs(vec![
                ("sts.ard", b"switch1 sts".to_vec()),
                ("movie_base_only.bin", b"base only".to_vec()),
            ]),
            Title::addon(0x0100_4530_19AA_9001, vec![("bonus_gift", b"1".to_vec())]),
            Title::addon(0x0100_4530_19AA_9002, vec![("dummy_data", Vec::new())]),
        ],
    )
}

#[test]
fn identity_reports_the_switch2_program_not_the_base_title() {
    let root = TempDir::new("identify");
    let nup = xcx_nup(&root.0);
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.detected, Some(GameKind::Xcx));
    assert_eq!(identity.main_build_id.as_deref(), Some(SWITCH2_MAIN));
    assert_eq!(
        identity.base().map(|title| title.title_id),
        Some(0x0400_4530_19AA_8001)
    );
    assert_eq!(
        identity
            .titles
            .iter()
            .map(|title| title.title_id)
            .collect::<Vec<_>>(),
        vec![
            0x0400_4530_19AA_8001,
            0x0100_4530_19AA_8000,
            0x0100_4530_19AA_9001,
            0x0100_4530_19AA_9002
        ]
    );
    assert_eq!(
        identity.normal_dlc_ids(),
        vec![
            "0100453019AA9001".to_string(),
            "0100453019AA9002".to_string()
        ]
    );
}

#[test]
fn import_selects_one_coherent_switch2_module_set_and_merges_the_update_romfs() {
    let root = TempDir::new("extract");
    let nup = xcx_nup(&root.0);
    let out = root.0.join("nup_dump");
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("extract");

    let main = fs::read(out.join("exefs/main")).unwrap();
    assert_eq!(&main[..4], b"NSO0");
    assert_eq!(&main[0x40..0x54], hex_bytes(SWITCH2_MAIN));
    for module in XCX_MODULES {
        let bytes = fs::read(out.join("exefs").join(module)).unwrap();
        assert!(
            bytes
                .windows(b"switch2-program".len())
                .any(|window| window == b"switch2-program"),
            "{module} came from the Switch 2 program"
        );
        assert!(
            !bytes
                .windows(b"switch1-base".len())
                .any(|window| window == b"switch1-base"),
            "{module} must not come from the Switch 1 base"
        );
    }
    assert!(!out.join("exefs/subsdk1").exists());
    assert_eq!(fs::read(out.join("romfs/sts.ard")).unwrap(), b"switch2 sts");
    assert!(out.join("romfs/movie_base_only.bin").is_file());
    assert!(out.join("romfs/movie_updated.bin").is_file());
    assert!(out.join("dlc/0100453019AA9001/romfs/bonus_gift").is_file());
    assert!(out.join("dlc/0100453019AA9002/romfs/dummy_data").is_file());

    let report = scan_for_game(&out, GameKind::Xcx);
    assert!(report.usable(), "{:?}", report.errors);
    let checks: Vec<&str> = report
        .chosen
        .as_ref()
        .unwrap()
        .checks
        .iter()
        .map(|check| check.label.as_str())
        .collect();
    for required in ["exefs/main", "exefs/sdk", "exefs/subsdk0", "exefs/rtld"] {
        assert!(checks.contains(&required), "missing {required}: {checks:?}");
    }
    assert!(
        !checks.iter().any(|label| label.contains("subsdk1")),
        "XBX must not request the other titles' extra modules: {checks:?}"
    );
    assert!(checks.contains(&"romfs/sts.ard"));
    assert!(!scan_for_game(&out, GameKind::Xc2).usable());

    let marker = fs::read_to_string(out.join(".nup_done")).unwrap();
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("reuse");
    assert_eq!(fs::read_to_string(out.join(".nup_done")).unwrap(), marker);
    assert_eq!(
        &fs::read(out.join("exefs/main")).unwrap()[0x40..0x54],
        hex_bytes(SWITCH2_MAIN)
    );
}

#[test]
fn an_update_title_with_another_id_still_selects_the_switch2_main_build_id() {
    let root = TempDir::new("update-id");
    fs::create_dir_all(root.0.join("nup")).unwrap();
    let nup = write_nup(
        &root.0.join("nup"),
        &[
            Title::base(
                0x0100_4530_19AA_8800,
                2,
                [SWITCH2_MAIN, SWITCH2_SDK, SWITCH2_SUBSDK0, SWITCH2_RTLD],
                1860,
                b"switch2-program",
                700,
            )
            .romfs(vec![("sts.ard", b"switch2 sts".to_vec())]),
            Title::base(
                0x0100_4530_19AA_8000,
                0,
                [SWITCH1_MAIN, SWITCH1_SDK, SWITCH1_SUBSDK0, SWITCH1_RTLD],
                1604,
                b"switch1-base",
                3000,
            )
            .romfs(vec![("sts.ard", b"switch1 sts".to_vec())]),
        ],
    );
    let identity = identify_nup(&nup).unwrap();
    assert_eq!(identity.main_build_id.as_deref(), Some(SWITCH2_MAIN));
    let out = root.0.join("out");
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("extract");
    assert_eq!(
        &fs::read(out.join("exefs/main")).unwrap()[0x40..0x54],
        hex_bytes(SWITCH2_MAIN)
    );
    assert_eq!(fs::read(out.join("romfs/sts.ard")).unwrap(), b"switch2 sts");
}

#[test]
fn the_other_executable_set_is_rejected_instead_of_accepted_as_mixed_modules() {
    let root = TempDir::new("wrong-set");
    let nup = xcx_nup(&root.0);
    let out = root.0.join("nup_dump");
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("extract");

    // Simulate the old extraction result: the base title's main module at the install view.
    fs::write(out.join("exefs/main"), nso(SWITCH1_MAIN)).unwrap();
    let install = root.0.join("install");
    let error = xcx_ingest(&install, &GameInput::Dump(out)).expect_err("wrong program");
    assert!(error.contains("program identity"), "{error}");
    assert!(!install.join("exefs").exists());

    // A package that carries only the base executable set cannot supply the program either.
    fs::create_dir_all(root.0.join("base-only")).unwrap();
    let base_only = write_nup(
        &root.0.join("base-only"),
        &[Title::base(
            0x0100_4530_19AA_8000,
            0,
            [SWITCH1_MAIN, SWITCH1_SDK, SWITCH1_SUBSDK0, SWITCH1_RTLD],
            1604,
            b"switch1-base",
            3000,
        )
        .romfs(vec![("sts.ard", b"switch1 sts".to_vec())])],
    );
    let base_only_out = root.0.join("base-only-out");
    let error = extract_nup_for_game(
        &base_only,
        &base_only_out,
        GameKind::Xcx,
        &|| false,
        &mut |_| {},
    )
    .expect_err("no program");
    assert!(error.contains("Switch 2 program ExeFS title"), "{error}");
    assert!(
        !base_only_out.exists(),
        "a refused package must not publish a dump"
    );
}

#[test]
fn a_missing_required_module_is_rejected_and_ingest_agrees() {
    let root = TempDir::new("missing");
    let nup = xcx_nup(&root.0);
    let out = root.0.join("nup_dump");
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("extract");
    fs::remove_file(out.join("exefs/sdk")).unwrap();
    let report = scan_for_game(&out, GameKind::Xcx);
    assert!(!report.usable());
    let sdk = report
        .candidates
        .iter()
        .flat_map(|candidate| candidate.checks.iter())
        .find(|check| check.label == "exefs/sdk")
        .expect("sdk check");
    assert!(!sdk.ok);
    let install = root.0.join("install");
    let error = xcx_ingest(&install, &GameInput::Dump(out)).expect_err("missing sdk");
    assert!(error.contains("sdk is missing"), "{error}");
}

#[test]
fn ingest_lift_inputs_and_vanilla_staging_use_the_same_program_set() {
    let root = TempDir::new("lift");
    let nup = xcx_nup(&root.0);
    let out = root.0.join("nup_dump");
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("extract");
    let install = root.0.join("install");
    xcx_ingest(&install, &GameInput::Dump(out)).expect("ingest");

    assert_eq!(
        &fs::read(install.join("exefs/main")).unwrap()[0x40..0x54],
        hex_bytes(SWITCH2_MAIN)
    );
    stage_xcx_vanilla_exefs(&install).expect("stage");
    let patched = install.join(XCX_PATCHED_EXEFS_REL);
    assert_eq!(
        &fs::read(patched.join("main")).unwrap()[0x40..0x54],
        hex_bytes(SWITCH2_MAIN)
    );
    for module in XCX_MODULES {
        assert!(patched.join(module).is_file(), "{module}");
    }
    assert!(!patched.join("subsdk1").exists());

    let sites = install.join("app").join("xcx").join("sites");
    fs::create_dir_all(&sites).unwrap();
    for module in XCX_MODULES {
        fs::write(sites.join(format!("sites-{module}.txt")), b"").unwrap();
    }
    let lift = xcx_native_lift(&install).expect("lift inputs");
    assert_eq!(lift.modules.len(), 4);
    let mut expected = XCX_MODULES
        .iter()
        .map(|module| module.to_string())
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(lift.modules.keys().cloned().collect::<Vec<_>>(), expected);
}

#[test]
fn the_install_view_is_derived_from_the_extracted_dump_without_a_second_copy() {
    let root = TempDir::new("reuse-view");
    let nup = xcx_nup(&root.0);
    let out = root.0.join("nup_dump");
    extract_nup_for_game(&nup, &out, GameKind::Xcx, &|| false, &mut |_| {}).expect("extract");
    let paths = XcxPaths::new(root.0.join("install"));
    assert_eq!(paths.root, root.0.join("install"));
    let install = paths.root.clone();
    xcx_ingest(&install, &GameInput::Dump(out)).expect("ingest");
    assert!(fs::symlink_metadata(install.join("exefs"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fs::symlink_metadata(install.join("romfs"))
        .unwrap()
        .file_type()
        .is_symlink());
}
