// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic archive check for the launcher's shader control reconciliation.
//!
//! One code block is stored twice with different control records: one record names the stage the
//! code implements, the other names a different stage. The archive scan has to keep the verified
//! pair in either record order, and the repair has to turn a cache built from either walk choice
//! into the same translation set as a clean cache. No game data is read.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::setup::archive_shaders::{
    audit_translations, repair_translations, ArchiveShaderLayout, TranslationAudit,
};
use launcher_core::setup::shader_census::{
    ensure_census_sources, manifest_path, pending, sha1_16, CensusSource,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

const CONTROL_SIZE: usize = 0xd8;
const CONTROL_MAGIC: [u8; 4] = [0x34, 0x12, 0x76, 0x98];
const CONTROL_ID: u32 = 201;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-shader-reconcile-{}-{tag}-{}",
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

/// A control record whose `+0x56` word names `stage` and whose `+0x44` word is the code size.
fn control(stage: u16, size: u32) -> Vec<u8> {
    let mut ctrl = vec![0u8; CONTROL_SIZE];
    ctrl[..4].copy_from_slice(&CONTROL_MAGIC);
    ctrl[4..8].copy_from_slice(&CONTROL_ID.to_le_bytes());
    ctrl[0x44..0x48].copy_from_slice(&size.to_le_bytes());
    ctrl[0x56..0x58].copy_from_slice(&stage.to_le_bytes());
    ctrl
}

/// Code whose first word is the SPH for `stage`.
fn graphic(stage: u16) -> Vec<u8> {
    let (sph_type, shader_type) = match stage {
        1 => (2u32, 5u32),
        2 => (1, 4),
        3 => (1, 2),
        4 => (1, 3),
        _ => (1, 1),
    };
    let word = sph_type | (4 << 5) | (shader_type << 10);
    let mut code = vec![0u8; 0x80];
    code[..4].copy_from_slice(&word.to_le_bytes());
    code
}

/// One inline record: the control section, then the 0x1000-aligned code.
fn inline_payload(ctrl: &[u8], code: &[u8]) -> Vec<u8> {
    let code_start = (ctrl.len() + 0xfff) & !0xfff;
    let mut data = vec![0u8; code_start + code.len()];
    data[..ctrl.len()].copy_from_slice(ctrl);
    data[code_start..code_start + code.len()].copy_from_slice(code);
    data
}

/// A stored `xbc1` record (kind 0) around one payload.
fn stored_record(decoded: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 0x30];
    out[..4].copy_from_slice(b"xbc1");
    out[4..8].copy_from_slice(&0u32.to_le_bytes());
    out[8..12].copy_from_slice(&(decoded.len() as u32).to_le_bytes());
    out[12..16].copy_from_slice(&(decoded.len() as u32).to_le_bytes());
    out.extend_from_slice(decoded);
    out
}

/// The same pair twice: a valid vertex record and a record that names the fragment stage for the
/// same vertex code. `valid_first` swaps the record order.
fn archive_bytes(valid_first: bool) -> Vec<u8> {
    let code = graphic(0);
    let valid = stored_record(&inline_payload(&control(0, code.len() as u32), &code));
    let wrong = stored_record(&inline_payload(&control(1, code.len() as u32), &code));
    if valid_first {
        [valid, wrong].concat()
    } else {
        [wrong, valid].concat()
    }
}

fn write_manifest(dir: &Path, rows: &[String]) {
    fs::create_dir_all(dir).unwrap();
    let mut text = String::from(
        "id\tstage\tcode_off\tcode_size\tctrl_off\tctrl_size\tprogram_start\tprogram_bytes\tconst_off\tconst_size\tcode_sha1_16\tcode_file\tctrl_file\n",
    );
    for row in rows {
        text.push_str(row);
        text.push('\n');
    }
    fs::write(dir.join("manifest.tsv"), text).unwrap();
}

fn write_block(dir: &Path, hash: &str, stage: &str, ctrl: &[u8], code: &[u8]) -> String {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(format!("code_{hash}.bin")), code).unwrap();
    fs::write(dir.join(format!("ctrl_{hash}.bin")), ctrl).unwrap();
    format!(
        "run_{hash}\t{stage}\t0x0\t{:#x}\t0x0\t0xd8\t0x0\t0x0\t0x0\t0x0\t{hash}\tcode_{hash}.bin\tctrl_{hash}.bin",
        code.len()
    )
}

fn write_translation(cache: &Path, hash: &str, stage: &str, bytes: &[u8]) {
    fs::create_dir_all(cache).unwrap();
    fs::write(cache.join(format!("{hash}.spv")), bytes).unwrap();
    let path = cache.join("results.tsv");
    let mut text = fs::read_to_string(&path).unwrap_or_else(|_| "hash\tstage\n".to_string());
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("{hash}\t{stage}\n"));
    fs::write(&path, text).unwrap();
}

fn result_stages(path: &Path) -> BTreeMap<String, String> {
    let text = fs::read_to_string(path).unwrap();
    let mut lines = text.lines();
    let _header = lines.next().unwrap();
    lines
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some((fields.next()?.to_string(), fields.next()?.to_string()))
        })
        .collect()
}

fn census_stages(dir: &Path) -> BTreeMap<String, String> {
    let text = fs::read_to_string(manifest_path(dir)).unwrap();
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next().unwrap().split('\t').collect();
    let hash_at = header
        .iter()
        .position(|column| *column == "code_sha1_16")
        .unwrap();
    let stage_at = header.iter().position(|column| *column == "stage").unwrap();
    lines
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            Some((
                fields.get(hash_at)?.to_string(),
                fields.get(stage_at)?.to_string(),
            ))
        })
        .collect()
}

fn spv_files(cache: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(cache)
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let hash = name.strip_suffix(".spv")?.to_string();
            Some((hash, fs::read(entry.path()).unwrap()))
        })
        .collect()
}

fn programs(records: &[(u64, u64, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"MPRPRG01");
    out.extend_from_slice(&(records.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    for (vs, fs, gs) in records {
        for value in [vs, fs, gs] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
struct FinalState {
    spv: BTreeMap<String, Vec<u8>>,
    stages: BTreeMap<String, String>,
    programs: Vec<u8>,
}

/// Build one install: archive, census, a walk choice and a cache history. Returns the repair
/// counters and the state after the census translation pass and the final audit.
fn scenario(clean: bool, valid_first: bool) -> (TranslationAudit, FinalState) {
    let root = TempDir::new(if clean { "clean" } else { "migrated" });
    let archive = root.0.join("romfs/bf3.ard");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(&archive, archive_bytes(valid_first)).unwrap();

    let layout = ArchiveShaderLayout::with_archive(&root.0, archive.clone());
    let census = layout.work.join("census");
    let census_result = ensure_census_sources(&[CensusSource::archive(&archive)], &census).unwrap();
    assert_eq!(census_result.summary.blocks, 1);

    let code = graphic(0);
    let valid_ctrl = control(0, code.len() as u32);
    let wrong_ctrl = control(1, code.len() as u32);
    let conflict: u64 = u64::from_str_radix(&sha1_16(&code), 16).unwrap();
    let fragment: u64 = 0x7777_7777_7777_7777;
    let sentinel: u64 = 0xaaaa_aaaa_aaaa_aaaa;
    let conflict_hash = sha1_16(&code);
    let fragment_hash = format!("{fragment:016x}");
    let sentinel_hash = format!("{sentinel:016x}");

    let blocks = layout.work.join("blocks");
    write_manifest(
        &blocks,
        &[write_block(
            &blocks,
            &conflict_hash,
            if clean { "vertex" } else { "fragment" },
            if clean { &valid_ctrl } else { &wrong_ctrl },
            &code,
        )],
    );

    write_translation(
        &layout.cache,
        &conflict_hash,
        if clean { "vertex" } else { "fragment" },
        if clean { b"translated" } else { b"stale" },
    );
    write_translation(&layout.cache, &fragment_hash, "fragment", b"unrelated");
    write_translation(&layout.cache, &sentinel_hash, "vertex", b"sentinel");
    fs::write(layout.cache.join("notes.txt"), b"keep").unwrap();
    fs::write(layout.cache.join("results.tsv.bak-before-build"), b"keep").unwrap();
    fs::write(
        layout.cache.parent().unwrap().join("spirv.preload.pack"),
        b"stale",
    )
    .unwrap();
    fs::write(
        &layout.programs,
        programs(&[(conflict, fragment, 0), (0, conflict, 0)]),
    )
    .unwrap();

    let repair = repair_translations(&layout).unwrap();
    if clean {
        assert!(!repair.changed());
    } else {
        assert_eq!(repair.repaired_controls, 1);
        assert_eq!(repair.removed_spv, 1);
        assert_eq!(repair.removed_rows, 1);
        assert_eq!(repair.implausible_blocks, 0);
    }

    let queued = pending(&census, &layout.cache);
    if clean {
        assert!(queued.is_empty(), "a clean setup has nothing to translate");
    } else {
        assert_eq!(
            queued,
            vec![conflict_hash.clone()],
            "the repaired block is the only block translated again"
        );
    }
    let stages = census_stages(&census);
    for hash in queued {
        let stage = stages.get(&hash).unwrap();
        write_translation(&layout.cache, &hash, stage, b"translated");
    }
    let audit = audit_translations(&layout).unwrap();
    assert_eq!(audit.removed_spv, 0);
    assert_eq!(audit.dropped_programs(), 1);

    assert!(layout.cache.join(format!("{fragment_hash}.spv")).is_file());
    assert!(layout.cache.join(format!("{sentinel_hash}.spv")).is_file());
    assert!(layout.cache.join("notes.txt").is_file());
    assert!(layout.cache.join("results.tsv.bak-before-build").is_file());
    let stages = result_stages(&layout.cache.join("results.tsv"));
    assert!(stages.contains_key(&fragment_hash));
    assert!(stages.contains_key(&sentinel_hash));
    assert_eq!(
        stages.get(&conflict_hash).map(String::as_str),
        Some("vertex")
    );

    (
        repair,
        FinalState {
            spv: spv_files(&layout.cache),
            stages,
            programs: fs::read(&layout.programs).unwrap(),
        },
    )
}

#[test]
fn clean_and_migrated_caches_converge_whatever_the_archive_order_or_walk_choice() {
    let orders = [true, false];
    let mut states = Vec::new();
    for valid_first in orders {
        let clean = scenario(true, valid_first);
        let migrated = scenario(false, valid_first);
        assert!(!clean.0.changed(), "a clean setup needs no repair");
        assert!(migrated.0.changed(), "a wrong walk choice is repaired");
        assert_eq!(clean.1, migrated.1);
        states.push(clean.1);
        states.push(migrated.1);
    }
    assert_eq!(states[0].spv.len(), 3);
    for state in &states[1..] {
        assert_eq!(state, &states[0], "every scenario ends with the same cache");
    }
}
