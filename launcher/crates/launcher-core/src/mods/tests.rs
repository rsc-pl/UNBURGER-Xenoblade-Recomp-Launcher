// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end scenarios for the mod manager.
//!
//! Every fixture is created below `std::env::temp_dir()`; no user data is touched, no process is
//! spawned and no network is used. The NSO/IPS/PCHTXT fixtures are synthetic headers, not game
//! files.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use crate::game::GameKind;

use super::cheat::CheatKind;
use super::inspect::{compute_snapshot, ModHealth, ModKind, ModsPaths, SAFE_MODE_MODS};
use super::manager::{ModsManager, MoveDirection};
use super::options::OptionKind;
use super::patch::RETAIL_BUILD_ID;

static COUNTER: AtomicU64 = AtomicU64::new(0);

const FULL_MAIN_BUILD_ID: &str = "8bef68ed1eebc24bf7278040e63b83f6e417e2e2aabbccddeeff001122334455";
const MAIN_BUILD_ID_40: &str = "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2";

fn temp_root(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "xc2-mods-scenario-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn write(path: &Path, contents: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// A minimal NSO0 header: magic, `.text` at memory offset 0 with size 0x10000, Build ID at 0x40.
fn write_nso(path: &Path, build_id: &str) {
    let mut header = vec![0u8; 0x100];
    header[..4].copy_from_slice(b"NSO0");
    header[0x14..0x18].copy_from_slice(&0u32.to_le_bytes());
    header[0x18..0x1c].copy_from_slice(&0x1_0000u32.to_le_bytes());
    let id = build_id.trim().to_ascii_lowercase();
    assert_eq!(id.len(), 64, "test Build ID must be 64 hex");
    for (index, byte) in header[0x40..0x60].iter_mut().enumerate() {
        *byte = u8::from_str_radix(&id[index * 2..index * 2 + 2], 16).unwrap();
    }
    write(path, header);
}

fn ips_bytes() -> Vec<u8> {
    let mut ips = b"PATCH".to_vec();
    ips.extend_from_slice(&[0x00, 0x10, 0x00]); // 3-byte offset 0x001000
    ips.extend_from_slice(&[0x00, 0x02]); // 2-byte size
    ips.extend_from_slice(&[0xaa, 0xbb]); // payload
    ips.extend_from_slice(b"EOF");
    ips
}

/// One valid table for the magic-first container parser.
fn magic_first_table() -> Vec<u8> {
    let column_offset = 0x30;
    let string_offset = column_offset + 3;
    let string_length = 16;
    let mut table = vec![0u8; string_offset + string_length];
    table[..4].copy_from_slice(b"BDAT");
    table[4..8].copy_from_slice(&0x3004u32.to_le_bytes());
    table[8..12].copy_from_slice(&1u32.to_le_bytes());
    table[24..28].copy_from_slice(&(column_offset as u32).to_le_bytes());
    table[28..32].copy_from_slice(&(column_offset as u32).to_le_bytes());
    table[32..36].copy_from_slice(&(column_offset as u32).to_le_bytes());
    table[36..40].copy_from_slice(&1u32.to_le_bytes());
    table[40..44].copy_from_slice(&(string_offset as u32).to_le_bytes());
    table[44..48].copy_from_slice(&(string_length as u32).to_le_bytes());
    table[column_offset] = 1;
    table[string_offset + 1..string_offset + 5].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    table
}

/// A valid XBX/XB3 container with the table count at 0x08 and the offsets at 0x10.
fn magic_first_bdat(tables: u32) -> Vec<u8> {
    let table = magic_first_table();
    let header = 16 + tables as usize * 4;
    let mut out = vec![0u8; header];
    for index in 0..tables as usize {
        let offset = out.len() as u32;
        out[16 + index * 4..20 + index * 4].copy_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&table);
    }
    out[..4].copy_from_slice(b"BDAT");
    out[4..8].copy_from_slice(&0x0100_1004u32.to_le_bytes());
    out[8..12].copy_from_slice(&tables.to_le_bytes());
    let len = out.len() as u32;
    out[12..16].copy_from_slice(&len.to_le_bytes());
    out
}

/// A valid XB2/XB1 container with the table count at 0x00 and the offsets at 0x08.
fn count_first_bdat(tables: u32) -> Vec<u8> {
    let table = {
        let mut table = vec![0u8; 0x30];
        table[..4].copy_from_slice(b"BDAT");
        table
    };
    let header = 8 + tables as usize * 4;
    let mut out = vec![0u8; header];
    for index in 0..tables as usize {
        let offset = out.len() as u32;
        out[8 + index * 4..12 + index * 4].copy_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&table);
    }
    out[..4].copy_from_slice(&tables.to_le_bytes());
    let len = out.len() as u32;
    out[4..8].copy_from_slice(&len.to_le_bytes());
    out
}

fn add_romfs_mod(root: &Path, name: &str, relative: &str) -> PathBuf {
    let folder = root.join("mods").join(name);
    write(&folder.join("romfs").join(relative), b"payload");
    write(
        &folder.join("mod.json"),
        format!("{{\"name\":\"{name}\",\"version\":\"1.0.0\",\"game\":\"3.0.1\"}}"),
    );
    folder
}

fn enable_all(manager: &ModsManager, names: &[&str]) {
    // Enabling inserts at the front, so enable in reverse to preserve the given priority.
    for name in names.iter().rev() {
        manager.set_enabled(name, true).unwrap();
    }
}

#[test]
fn enable_disable_keeps_priority_and_disabled_set() {
    let root = temp_root("enable");
    add_romfs_mod(&root, "A", "menu/a.bin");
    add_romfs_mod(&root, "B", "menu/b.bin");
    let manager = ModsManager::for_root(&root);

    manager.set_enabled("A", true).unwrap();
    let snapshot = manager.set_enabled("B", true).unwrap();
    assert_eq!(
        snapshot
            .mods
            .iter()
            .map(|item| item.folder.as_str())
            .collect::<Vec<_>>(),
        vec!["B", "A"]
    );
    assert!(snapshot.mods.iter().all(|item| item.enabled));

    let snapshot = manager.set_enabled("A", false).unwrap();
    assert!(!snapshot.find("A").unwrap().enabled);
    assert_eq!(snapshot.find("A").unwrap().health, ModHealth::Off);
    assert_eq!(snapshot.find("A").unwrap().health_reason, "disabled");
    assert!(snapshot.find("B").unwrap().enabled);
    let raw = fs::read_to_string(root.join("nxrt.ini")).unwrap();
    assert!(raw.contains("disabled = A"), "{raw}");
}

#[test]
fn reorder_up_and_down_changes_rank_and_conflict_winner() {
    let root = temp_root("reorder");
    for name in ["A", "B", "C"] {
        write(
            &root.join("mods").join(name).join("romfs/menu/shared.bin"),
            name,
        );
    }
    let manager = ModsManager::for_root(&root);
    enable_all(&manager, &["A", "B", "C"]);

    let moved = manager.move_mod("A", MoveDirection::Down).unwrap();
    assert_eq!(
        moved
            .mods
            .iter()
            .map(|item| item.folder.as_str())
            .collect::<Vec<_>>(),
        vec!["B", "A", "C"]
    );
    let moved = manager.move_mod("C", MoveDirection::Up).unwrap();
    assert_eq!(
        moved
            .mods
            .iter()
            .map(|item| item.folder.as_str())
            .collect::<Vec<_>>(),
        vec!["B", "C", "A"]
    );
    assert_eq!(moved.find("C").unwrap().rank, 2);

    let groups = &manager.snapshot().conflicts;
    assert!(groups.iter().any(|group| group.path == "menu/shared.bin"));
    let winner = groups
        .iter()
        .find(|group| group.path == "menu/shared.bin")
        .unwrap()
        .winner
        .clone();
    assert_eq!(winner, "B");
}

#[test]
fn option_toggle_and_select_persist_to_mod_choices() {
    let root = temp_root("options");
    let folder = root.join("mods/UI");
    write(
        &folder.join("mod.json"),
        r#"{
            "name": "UI",
            "game": "3.0.1",
            "options": {
                "hd": {"type": "toggle", "default": true, "path": "layers/hd"},
                "style": {"type": "select", "default": "clean",
                    "values": {
                        "clean": {"label": "Clean", "path": "layers/clean"},
                        "vanilla": "layers/vanilla"
                    }}
            }
        }"#,
    );
    write(&folder.join("romfs/base.bin"), b"base");
    fs::create_dir_all(folder.join("layers/hd")).unwrap();
    fs::create_dir_all(folder.join("layers/clean")).unwrap();
    let manager = ModsManager::for_root(&root);

    let options = manager.options("UI").unwrap();
    let hd = options.iter().find(|option| option.key == "hd").unwrap();
    assert_eq!(hd.kind, OptionKind::Toggle);
    assert_eq!(hd.value, "true");
    let style = options.iter().find(|option| option.key == "style").unwrap();
    assert_eq!(style.kind, OptionKind::Select);
    assert_eq!(style.value, "clean");

    manager.set_option("UI", "hd", "false").unwrap();
    manager.set_option("UI", "style", "vanilla").unwrap();
    let saved = manager.options("UI").unwrap();
    assert_eq!(
        saved
            .iter()
            .find(|option| option.key == "hd")
            .unwrap()
            .value,
        "false"
    );
    assert_eq!(
        saved
            .iter()
            .find(|option| option.key == "style")
            .unwrap()
            .value,
        "vanilla"
    );
    let choices = fs::read_to_string(root.join("mods/.mod_choices.json")).unwrap();
    assert!(choices.contains("\"hd\": false"), "{choices}");
    assert!(choices.contains("\"style\": \"vanilla\""), "{choices}");

    assert!(manager.set_option("UI", "style", "missing").is_err());
    assert!(manager.set_option("UI", "nope", "x").is_err());
}

#[test]
fn cheat_toggle_writes_the_tsv_and_refreshes_snapshot() {
    let root = temp_root("cheats");
    let folder = root.join("mods/Cheats");
    write(&folder.join("romfs/menu/a.bin"), b"x");
    write(
        &folder.join("cheats").join(format!("{RETAIL_BUILD_ID}.txt")),
        "[Infinite HP]\n04000000 00001000 00000001\n\n[Speed]\n04000000 00002000 00000002\n",
    );
    let manager = ModsManager::for_root(&root);
    let snapshot = manager.snapshot();
    let item = snapshot.find("Cheats").unwrap();
    assert_eq!(item.cheats.len(), 2);
    assert_eq!(item.caps.cheats_memory, 2);

    let snapshot = manager.set_cheat("Cheats", "Infinite HP", true).unwrap();
    assert!(
        snapshot
            .find("Cheats")
            .unwrap()
            .cheats
            .iter()
            .find(|cheat| cheat.title == "Infinite HP")
            .unwrap()
            .enabled
    );
    let tsv = fs::read_to_string(root.join("mods/.cheats_enabled.tsv")).unwrap();
    assert!(tsv.contains("Cheats\tInfinite HP"), "{tsv}");

    let snapshot = manager.set_cheat("Cheats", "Infinite HP", false).unwrap();
    assert!(
        !snapshot
            .find("Cheats")
            .unwrap()
            .cheats
            .iter()
            .find(|cheat| cheat.title == "Infinite HP")
            .unwrap()
            .enabled
    );
    assert!(manager.set_cheat("Cheats", "Nope", true).is_err());
}

#[test]
fn romfs_overlap_reports_winner_and_loser() {
    let root = temp_root("romfs-conflict");
    add_romfs_mod(&root, "Top", "menu/a.bin");
    add_romfs_mod(&root, "Bottom", "menu/a.bin");
    let manager = ModsManager::for_root(&root);
    enable_all(&manager, &["Top", "Bottom"]);

    let snapshot = manager.snapshot();
    let group = snapshot
        .conflicts
        .iter()
        .find(|group| group.path == "menu/a.bin")
        .unwrap();
    assert_eq!(group.winner, "Top");
    assert_eq!(group.losers, vec!["Bottom"]);
    let bottom = snapshot.find("Bottom").unwrap();
    assert_eq!(bottom.conflict_count, 1);
    assert_eq!(bottom.health, ModHealth::Yellow);
    assert!(bottom
        .conflicts
        .iter()
        .any(|conflict| conflict.role == "loses"));
    assert_eq!(snapshot.find("Top").unwrap().health_reason, "active");
}

#[test]
fn ips_build_id_collision_is_an_exefs_conflict() {
    let root = temp_root("ips-conflict");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    for name in ["First", "Second"] {
        let folder = root.join("mods").join(name);
        write(
            &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
            ips_bytes(),
        );
    }
    let manager = ModsManager::for_root(&root);
    enable_all(&manager, &["First", "Second"]);
    let snapshot = manager.snapshot();
    let main = snapshot.find("First").unwrap();
    assert_eq!(main.caps.code_patches, 1);
    assert!(main.kinds.contains(&ModKind::CodePatch));
    assert!(snapshot
        .conflicts
        .iter()
        .any(|group| group.path == "exefs/main" && group.winner == "First"));
}

#[test]
fn invalid_pchtxt_is_ignored_and_mismatched_ips_is_unmatched() {
    let root = temp_root("patches");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let broken = root.join("mods/Broken");
    write(
        &broken.join("exefs/no-build-id.pchtxt"),
        "@enabled\n00100000 1\n",
    );
    let foreign = root.join("mods/Foreign");
    write(&foreign.join("exefs/deadbeefdeadbeef.ips"), ips_bytes());
    let valid = root.join("mods/Valid");
    write(
        &valid.join("exefs/patch.pchtxt"),
        "@nsobid-8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2\n@enabled\n04000000 00001000 00000001\n@stop\n",
    );
    let manager = ModsManager::for_root(&root);
    let snapshot = manager.snapshot();
    assert!(!snapshot
        .find("Broken")
        .unwrap()
        .kinds
        .contains(&ModKind::CodePatch));
    assert_eq!(snapshot.find("Foreign").unwrap().caps.unmatched_patches, 1);
    assert_eq!(snapshot.find("Valid").unwrap().caps.code_patches, 1);
}

#[test]
fn build_id_mismatch_of_the_main_nso_marks_code_patches_unmatched() {
    let root = temp_root("foreign-build");
    write_nso(
        &root.join("exefs/main"),
        "1111111111111111111111111111111111111111111111111111111111111111",
    );
    let folder = root.join("mods/Retail");
    write(
        &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes(),
    );
    let snapshot = compute_snapshot(&ModsPaths::for_root(&root));
    assert!(!snapshot.main_build_id_is_target());
    assert_eq!(snapshot.find("Retail").unwrap().caps.unmatched_patches, 1);
    assert_eq!(snapshot.find("Retail").unwrap().caps.code_patches, 0);
}

#[test]
fn safe_mode_plan_exports_the_runtime_escape_hatch() {
    let root = temp_root("safe-mode");
    let manager = ModsManager::for_root(&root);
    let plan = manager.safe_mode_plan();
    assert_eq!(
        plan.env.get("NXRT_FS_MODS").map(String::as_str),
        Some(SAFE_MODE_MODS)
    );
    assert_eq!(
        plan.env_pairs(),
        vec![("NXRT_FS_MODS".to_string(), SAFE_MODE_MODS.to_string())]
    );
    assert!(plan.note.contains("nxrt.ini"));
}

#[test]
fn rebuild_plan_invalidates_only_changed_modules() {
    let root = temp_root("rebuild");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/Patch");
    write(
        &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes(),
    );
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("Patch", true).unwrap();

    let plan = manager.rebuild_plan();
    assert!(plan.needs_rebuild());
    assert_eq!(plan.affected_modules, vec!["main"]);
    assert_eq!(plan.policy.unwrap().label(), "native");

    // Pretend Setup applied exactly the desired fingerprint: nothing is affected.
    let applied = json!({ "modules": plan.desired.clone() });
    write(
        &root.join("build/m3_applied.json"),
        serde_json::to_vec(&applied).unwrap(),
    );
    assert!(!manager.needs_rebuild());

    // A second patch changes the desired fingerprint again.
    write(
        &folder
            .join("exefs")
            .join(format!("{FULL_MAIN_BUILD_ID}.ips")),
        ips_bytes(),
    );
    assert!(manager.needs_rebuild());
}

#[test]
fn verified_link_promotes_the_rebuild_and_clears_pending_rebuild() {
    let root = temp_root("finalize-link");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/Patch");
    write(
        &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes(),
    );
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("Patch", true).unwrap();
    let plan = manager.rebuild_plan();
    assert!(plan.needs_rebuild());
    // The upstream patcher leaves the staged diff in m3_pending.json; Setup/link owns promotion.
    write(
        &root.join("build/m3_pending.json"),
        serde_json::to_vec(&json!({ "modules": plan.desired.clone() })).unwrap(),
    );
    let ini_before = fs::read_to_string(root.join("nxrt.ini")).unwrap();
    assert!(
        ini_before.contains("pending_rebuild = Patch"),
        "{ini_before}"
    );

    let report = crate::setup::finalize::finalize_link_state(&root).unwrap();
    assert!(report.promoted);
    assert!(report.pending_cleared);
    assert!(!root.join("build/m3_pending.json").exists());
    assert!(root.join("build/m3_applied.json").is_file());
    let snapshot = manager.snapshot();
    assert!(!snapshot.needs_rebuild, "{:?}", snapshot.rebuild_modules);
    assert_eq!(snapshot.pending_count(), 0);
    let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
    assert!(!ini.contains("pending_rebuild = Patch"), "{ini}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn completed_link_seeds_the_shared_applied_state_from_the_patched_exefs() {
    // Regression for the XB3 native link: `exefs_patch.py` writes only
    // `build/exefs-patched/m3_state.json`; no `m3_pending.json` is staged because no upstream
    // `prepare_patched_exefs` runs. Without the seed, `m3_applied.json` never exists, the
    // snapshot keeps reporting `main` as pending, and Play stays disabled after Setup completes.
    let root = temp_root("finalize-seed-patched");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/UNBURGER");
    write(
        &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes(),
    );
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("UNBURGER", true).unwrap();
    let plan = manager.rebuild_plan();
    assert!(plan.needs_rebuild());
    assert!(
        root.join("nxrt.ini").is_file()
            && fs::read_to_string(root.join("nxrt.ini"))
                .unwrap()
                .contains("pending_rebuild = UNBURGER")
    );
    // The patcher's own output, and nothing else: no pending document.
    write(
        &root.join("build/exefs-patched/m3_state.json"),
        serde_json::to_vec(&json!({
            "active": true,
            "modules": plan.desired.clone(),
            "applied": [],
            "unmatched": []
        }))
        .unwrap(),
    );
    assert!(
        manager.snapshot().needs_rebuild,
        "the fixture must start before the applied state exists"
    );

    let report = crate::setup::finalize::finalize_link_state(&root).unwrap();
    assert!(report.promoted, "{report:?}");
    assert!(report.pending_cleared, "{report:?}");
    assert!(root.join("build/m3_applied.json").is_file());
    let snapshot = manager.snapshot();
    assert!(!snapshot.needs_rebuild, "{:?}", snapshot.rebuild_modules);
    assert_eq!(snapshot.pending_count(), 0);
    assert!(
        !snapshot.m3.module_fingerprints.is_empty(),
        "the shared applied state must be visible: {snapshot:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn mark_rebuild_pending_writes_the_ini_key() {
    let root = temp_root("pending");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/Patch");
    write(
        &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes(),
    );
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("Patch", true).unwrap();
    manager.mark_rebuild_pending().unwrap();
    let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
    assert!(ini.contains("pending_rebuild = Patch"), "{ini}");
}

#[test]
fn refresh_rescans_folders_created_after_the_first_snapshot() {
    let root = temp_root("refresh");
    let manager = ModsManager::for_root(&root);
    assert!(manager.snapshot().mods.is_empty());
    let folder = root.join("mods/New");
    write(&folder.join("romfs/x.bin"), b"x");
    let snapshot = manager.refresh();
    assert_eq!(snapshot.mods.len(), 1);
    assert_eq!(snapshot.mods[0].folder, "New");
}

#[test]
fn delete_only_removes_the_named_mod_and_its_state() {
    let root = temp_root("delete");
    add_romfs_mod(&root, "Keep", "a.bin");
    write(&root.join("mods/Remove/romfs/b.bin"), b"b");
    write(&root.join("save/keep-me.sav"), b"save");
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("Remove", true).unwrap();

    assert!(manager.delete("../save").is_err());
    assert!(manager.delete("Keep").is_ok());
    assert!(!root.join("mods/Keep").exists());

    let result = manager.delete("Remove").unwrap();
    assert_eq!(result.deleted, "Remove");
    assert!(!root.join("mods/Remove").exists());
    assert_eq!(fs::read(root.join("save/keep-me.sav")).unwrap(), b"save");
}

#[test]
fn arh_ard_and_dlc_layeredfs_are_detected() {
    let root = temp_root("kinds");
    let archive = root.join("mods/Archive");
    fs::create_dir_all(archive.join("romfs/bf2.ard")).unwrap();
    write(&archive.join("romfs/bf2.ard/append.bin"), b"arc");
    let dlc = root.join("mods/Dlc");
    fs::create_dir_all(dlc.join("aoc/0100E95004039000/romfs")).unwrap();
    write(&dlc.join("aoc/0100E95004039000/romfs/extra.bin"), b"dlc");

    let snapshot = ModsManager::for_root(&root).snapshot();
    assert!(snapshot
        .find("Archive")
        .unwrap()
        .kinds
        .contains(&ModKind::Archive));
    assert!(snapshot
        .find("Archive")
        .unwrap()
        .kinds
        .contains(&ModKind::RomFs));
    assert!(snapshot
        .find("Dlc")
        .unwrap()
        .kinds
        .contains(&ModKind::DlcLayeredFs));
    assert!(snapshot.find("Dlc").unwrap().dlc_layeredfs);
}

#[test]
fn ns1_common_bdat_is_incompatible() {
    let root = temp_root("bdat");
    let folder = root.join("mods/Ns1");
    write(
        &folder.join("romfs/data/common.bdat"),
        count_first_bdat(844),
    );
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xc2).snapshot();
    let item = snapshot.find("Ns1").unwrap();
    let error = item.bdat_error.as_deref().unwrap_or_default();
    assert!(error.contains("844"), "{error}");
    assert!(error.contains("926"), "{error}");
    assert!(error.contains("XB2 3.0.1"), "{error}");
    assert_eq!(item.health, ModHealth::Red);
    assert_eq!(item.health_reason, "incompatible");
}

#[test]
fn xcx_switch2_data_containers_are_accepted_by_their_own_count() {
    let root = temp_root("xcx-bdat");
    let folder = root.join("mods/Translation");
    write(&folder.join("romfs/ub/common.bdat"), magic_first_bdat(704));
    write(
        &folder.join("romfs/ub/common_ms.bdat"),
        magic_first_bdat(154),
    );
    write(
        &folder.join("exefs/CECD404955035A51747C746CFA652E10D3EBBBB2.ips"),
        ips_bytes(),
    );
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xcx).snapshot();
    let item = snapshot.find("Translation").unwrap();
    assert_eq!(item.edition, crate::mods::compat::ModEdition::Switch2);
    assert_eq!(item.bdat_error, None);
    assert_ne!(item.health, ModHealth::Red);
}

#[test]
fn a_switch1_xcx_tree_is_incompatible_because_the_count_cannot_tell_them_apart() {
    let root = temp_root("xcx-sw1");
    let folder = root.join("mods/Switch1");
    write(
        &folder.join("romfs/mod/bdat/common.bdat"),
        magic_first_bdat(704),
    );
    write(&folder.join("exefs/subsdk9"), b"code");
    write(&folder.join("exefs/main.npdm"), b"npdm");
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xcx).snapshot();
    let item = snapshot.find("Switch1").unwrap();
    assert_eq!(item.edition, crate::mods::compat::ModEdition::Switch1);
    let error = item.bdat_error.as_deref().unwrap_or_default();
    assert!(error.contains("Switch 1"), "{error}");
    assert!(error.contains("XBX 2.0.0"), "{error}");
    assert_eq!(item.health, ModHealth::Red);
}

#[test]
fn an_xcx_emulator_layout_uses_the_xcx_application_id() {
    let root = temp_root("xcx-emulator");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/Managed");
    write(
        &folder.join("atmosphere/contents/0400453019AA8001/romfs/ub/a_ms.bdat"),
        b"payload",
    );
    write(
        &folder
            .join("atmosphere/contents/0400453019AA8001/exefs")
            .join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes(),
    );
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xcx).snapshot();
    let item = snapshot.find("Managed").unwrap();
    assert!(!item.dlc_layeredfs);
    assert!(item.kinds.contains(&ModKind::RomFs));
    assert!(item.kinds.contains(&ModKind::CodePatch));
    assert_eq!(item.caps.code_patches, 1);
    assert_eq!(item.caps.unmatched_patches, 0);
}

#[test]
fn a_base_application_tree_is_not_reported_as_dlc() {
    let root = temp_root("base-app");
    let folder = root.join("mods/Base");
    write(
        &folder.join("atmosphere/contents/0100E95004038000/romfs/a.bin"),
        b"a",
    );
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xc2).snapshot();
    assert!(!snapshot.find("Base").unwrap().dlc_layeredfs);
}

#[test]
fn a_generic_romfs_only_xcx_mod_needs_no_ips() {
    let root = temp_root("xcx-generic");
    let folder = root.join("mods/Model");
    write(&folder.join("romfs/menu/model.bin"), b"model");
    let manager = ModsManager::for_root_for(&root, GameKind::Xcx);
    manager.set_enabled("Model", true).unwrap();
    let item = manager.snapshot();
    let item = item.find("Model").unwrap();
    assert_eq!(item.bdat_error, None);
    assert_eq!(item.health, ModHealth::Green);
    assert_eq!(item.health_reason, "active");
    assert!(item.caps.code_patches == 0);
}

#[test]
fn game_version_mismatch_is_yellow_not_fatal() {
    let root = temp_root("version");
    write(
        &root.join("mods/Old/mod.json"),
        r#"{"name":"Old","game":"2.1.0"}"#,
    );
    write(&root.join("mods/Old/romfs/a.bin"), b"a");
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xc2).snapshot();
    let item = snapshot.find("Old").unwrap();
    assert!(item.version_mismatch);
    assert_eq!(item.health, ModHealth::Yellow);
    assert_eq!(item.health_reason, "version_mismatch");
}

#[test]
fn an_xcx_mod_declaring_the_xcx_version_is_not_a_mismatch() {
    let root = temp_root("xcx-version");
    write(
        &root.join("mods/Xcx/mod.json"),
        r#"{"name":"Xcx","game":"2.0.0"}"#,
    );
    write(&root.join("mods/Xcx/romfs/ub/a_ms.bdat"), b"payload");
    let snapshot = ModsManager::for_root_for(&root, GameKind::Xcx).snapshot();
    assert!(!snapshot.find("Xcx").unwrap().version_mismatch);
}

#[test]
fn empty_folder_is_reported_as_empty() {
    let root = temp_root("empty");
    fs::create_dir_all(root.join("mods/Empty")).unwrap();
    let snapshot = ModsManager::for_root(&root).snapshot();
    let item = snapshot.find("Empty").unwrap();
    assert!(item.empty);
    assert_eq!(item.health, ModHealth::Red);
    assert_eq!(item.health_reason, "empty");
    assert_eq!(item.kinds, vec![ModKind::Empty]);
}

#[test]
fn log_view_exposes_m3_state_applied_unmatched_and_setup_tail() {
    let root = temp_root("log");
    write(
        &root.join("build/exefs-patched/m3_state.json"),
        serde_json::to_vec(&json!({
            "active": true,
            "applied": [{"source": "Patch:a.ips"}],
            "unmatched": [{"source": "Patch:b.ips"}]
        }))
        .unwrap(),
    );
    write(
        &root.join("build/m3_pending.json"),
        serde_json::to_vec(&json!({
            "active": true,
            "modules": {"main": "abc123"}
        }))
        .unwrap(),
    );
    write(&root.join("work/setup.log"), "line1\nline2\n");
    write(
        &root.join("work/logs/play-1.log"),
        "info\n[mods] applied a.ips\ncheats: none\n",
    );
    let view = ModsManager::for_root(&root).log();
    assert!(view.m3.active);
    assert_eq!(view.m3.applied_sources, vec!["Patch:a.ips"]);
    assert_eq!(view.m3.unmatched_sources, vec!["Patch:b.ips"]);
    assert!(view.m3.pending_active);
    assert_eq!(
        view.m3.pending_modules.get("main").map(String::as_str),
        Some("abc123")
    );
    assert_eq!(view.setup_tail, vec!["line1", "line2"]);
    assert!(view
        .lines
        .iter()
        .any(|line| line.contains("[mods] applied")));
    assert!(view.total_matched >= 1);
}

#[test]
fn pending_rebuild_state_round_trips_through_the_ini() {
    let root = temp_root("state-file");
    let paths = ModsPaths::for_root(&root);
    write(
        &paths.config,
        "# header\n[system]\nlanguage = Japanese\n\n[mods]\norder = A,B\npending_rebuild = 1\n",
    );
    let state = super::state::read_mods_state(&paths.config);
    assert_eq!(state.order, vec!["A", "B"]);
    assert!(state.pending("anything"));
    assert!(state.enabled("A"));
    assert!(!state.enabled("C"));
}

#[test]
fn code_cheats_are_distinguished_from_memory_cheats() {
    let root = temp_root("cheat-kind");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/Cheats");
    write(
        &folder.join("cheats").join(format!("{RETAIL_BUILD_ID}.txt")),
        "[Text patch]\n04000000 00001000 00000001\n\n[Runtime]\n10000000 00000000 00000005\n",
    );
    let snapshot = ModsManager::for_root(&root).snapshot();
    let item = snapshot.find("Cheats").unwrap();
    let text = item
        .cheats
        .iter()
        .find(|cheat| cheat.title == "Text patch")
        .unwrap();
    let runtime = item
        .cheats
        .iter()
        .find(|cheat| cheat.title == "Runtime")
        .unwrap();
    assert_eq!(text.kind, CheatKind::Code);
    assert_eq!(runtime.kind, CheatKind::Memory);
    assert_eq!(item.caps.cheats_code, 1);
    assert_eq!(item.caps.cheats_memory, 1);
}

#[test]
fn disabled_mods_do_not_create_conflicts() {
    let root = temp_root("disabled-conflict");
    add_romfs_mod(&root, "A", "menu/x.bin");
    add_romfs_mod(&root, "B", "menu/x.bin");
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("A", true).unwrap();
    manager.set_enabled("B", true).unwrap();
    assert!(!manager.snapshot().conflicts.is_empty());
    manager.set_enabled("B", false).unwrap();
    assert!(manager.snapshot().conflicts.is_empty());
}

#[test]
fn enabled_count_and_pending_count_helpers() {
    let root = temp_root("counts");
    add_romfs_mod(&root, "A", "a.bin");
    add_romfs_mod(&root, "B", "b.bin");
    let manager = ModsManager::for_root(&root);
    enable_all(&manager, &["A", "B"]);
    manager.set_enabled("B", false).unwrap();
    let snapshot = manager.snapshot();
    assert_eq!(snapshot.enabled_count(), 1);
    assert_eq!(snapshot.disabled_count(), 1);
    assert_eq!(snapshot.pending_count(), 0);
    assert_eq!(snapshot.find("A").unwrap().rank, 1);
}

#[test]
fn choices_for_a_deleted_mod_are_pruned() {
    let root = temp_root("prune");
    let folder = root.join("mods/UI");
    write(
        &folder.join("mod.json"),
        r#"{"name":"UI","options":{"hd":{"type":"toggle","default":true,"path":"layers/hd"}}}"#,
    );
    write(&folder.join("romfs/a.bin"), b"a");
    fs::create_dir_all(folder.join("layers/hd")).unwrap();
    let manager = ModsManager::for_root(&root);
    manager.set_option("UI", "hd", "false").unwrap();
    assert!(fs::read_to_string(root.join("mods/.mod_choices.json"))
        .unwrap()
        .contains("UI"));
    manager.delete("UI").unwrap();
    let choices = fs::read_to_string(root.join("mods/.mod_choices.json")).unwrap();
    assert!(!choices.contains("UI"), "{choices}");
}

// ---------------------------------------------------------------------------------------------
// Shared M3 state across both backends (one rebuild-pending marker, not one per backend)
// ---------------------------------------------------------------------------------------------

fn ips_bytes_with(payload: [u8; 2]) -> Vec<u8> {
    let mut ips = b"PATCH".to_vec();
    ips.extend_from_slice(&[0x00, 0x10, 0x00]); // 3-byte offset 0x001000
    ips.extend_from_slice(&[0x00, 0x02]); // 2-byte size
    ips.extend_from_slice(&payload);
    ips.extend_from_slice(b"EOF");
    ips
}

fn code_patch_install(root: &Path, payload: Vec<u8>) {
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    let folder = root.join("mods/Patch");
    write(
        &folder.join("exefs").join(format!("{MAIN_BUILD_ID_40}.ips")),
        payload,
    );
}

fn layouts(root: &Path) -> [crate::storage::StorageLayout; 2] {
    [
        crate::storage::StorageLayout::proton_package(root, root.join("prefix")),
        crate::storage::StorageLayout::native_package(root),
    ]
}

fn promote_patch_state(root: &Path) -> crate::mods::inspect::RebuildPlan {
    let manager = ModsManager::for_root(root);
    manager.set_enabled("Patch", true).unwrap();
    let plan = manager.rebuild_plan();
    assert!(
        plan.needs_rebuild(),
        "the fixture must start with a pending diff"
    );
    write(
        &root.join("build/m3_pending.json"),
        serde_json::to_vec(&json!({
            "active": true,
            "modules": plan.desired.clone(),
            "applied": [],
            "unmatched": []
        }))
        .unwrap(),
    );
    let report = crate::setup::finalize::finalize_link_state(root).unwrap();
    assert!(report.promoted, "{report:?}");
    assert!(report.pending_cleared, "{report:?}");
    plan
}

#[test]
fn both_backends_read_the_same_shared_m3_state_after_a_verified_link() {
    let root = temp_root("shared-m3");
    code_patch_install(&root, ips_bytes());
    promote_patch_state(&root);

    let [proton_layout, native_layout] = layouts(&root);
    let proton = ModsManager::from_layout(&proton_layout, GameKind::Xc2).snapshot();
    let native = ModsManager::from_layout(&native_layout, GameKind::Xc2).snapshot();
    for snapshot in [&proton, &native] {
        assert!(
            !snapshot.needs_rebuild,
            "the shared applied state must satisfy the diff: {:?}",
            snapshot.rebuild_modules
        );
        assert_eq!(snapshot.pending_count(), 0);
        assert!(
            !snapshot.m3.module_fingerprints.is_empty(),
            "the shared m3_applied.json must be visible to {snapshot:?}"
        );
    }
    assert_eq!(
        proton.m3.module_fingerprints, native.m3.module_fingerprints,
        "both backends must read build/m3_applied.json, not a platform-local copy"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_stale_platform_local_m3_applied_never_overrides_the_shared_state() {
    let root = temp_root("stale-platform-m3");
    code_patch_install(&root, ips_bytes());
    promote_patch_state(&root);
    // The shared M3 state is the only source. A leftover document under build/native/ must never
    // be consulted.
    write(
        &root.join("build/native/m3_applied.json"),
        serde_json::to_vec(&json!({
            "modules": {
                "main": "platform-local-bogus",
                "sdk": "platform-local-bogus"
            }
        }))
        .unwrap(),
    );
    let [_, native_layout] = layouts(&root);
    let native = ModsManager::from_layout(&native_layout, GameKind::Xc2).snapshot();
    assert!(
        !native.needs_rebuild,
        "a platform-local m3_applied.json must not block the native backend: {:?}",
        native.rebuild_modules
    );
    assert_eq!(native.pending_count(), 0);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn changing_an_ips_marks_both_backends_pending_again() {
    let root = temp_root("ips-change-both");
    code_patch_install(&root, ips_bytes());
    promote_patch_state(&root);
    let [proton_layout, native_layout] = layouts(&root);
    assert!(
        !ModsManager::from_layout(&proton_layout, GameKind::Xc2)
            .snapshot()
            .needs_rebuild
    );
    assert!(
        !ModsManager::from_layout(&native_layout, GameKind::Xc2)
            .snapshot()
            .needs_rebuild
    );

    write(
        &root
            .join("mods/Patch/exefs")
            .join(format!("{MAIN_BUILD_ID_40}.ips")),
        ips_bytes_with([0x01, 0x02]),
    );
    for layout in [&proton_layout, &native_layout] {
        let snapshot = ModsManager::from_layout(layout, GameKind::Xc2).snapshot();
        assert!(
            snapshot.needs_rebuild,
            "a changed IPS is a shared code-patch change: {:?}",
            snapshot.rebuild_modules
        );
        assert!(snapshot.find("Patch").unwrap().pending_rebuild);
        assert_eq!(snapshot.pending_count(), 1);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_translation_only_mod_never_marks_a_code_module_pending() {
    let root = temp_root("translation-only");
    write_nso(&root.join("exefs/main"), FULL_MAIN_BUILD_ID);
    add_romfs_mod(&root, "Translation", "ub/qst201814_ms.bdat");
    let manager = ModsManager::for_root(&root);
    manager.set_enabled("Translation", true).unwrap();

    let [proton_layout, native_layout] = layouts(&root);
    for layout in [&proton_layout, &native_layout] {
        let snapshot = ModsManager::from_layout(layout, GameKind::Xc2).snapshot();
        assert!(
            !snapshot.needs_rebuild,
            "a RomFS/bdat-only translation is not a code patch: {:?}",
            snapshot.rebuild_modules
        );
        assert_eq!(snapshot.pending_count(), 0);
        assert!(snapshot.rebuild_modules.is_empty());
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn repeating_finalize_after_a_verified_link_is_idempotent() {
    let root = temp_root("finalize-idempotent");
    write(
        &root.join("nxrt.ini"),
        "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\npending_rebuild = 1\n",
    );
    code_patch_install(&root, ips_bytes());
    {
        let manager = ModsManager::for_root(&root);
        manager.set_enabled("Patch", true).unwrap();
    }
    let desired = ModsManager::for_root(&root).rebuild_plan().desired;
    write(
        &root.join("build/m3_pending.json"),
        serde_json::to_vec(&json!({"active": true, "modules": desired})).unwrap(),
    );

    let first = crate::setup::finalize::finalize_link_state(&root).unwrap();
    assert_eq!(
        first,
        crate::setup::finalize::FinalizeReport {
            promoted: true,
            pending_cleared: true
        }
    );
    let applied = fs::read(root.join("build/m3_applied.json")).unwrap();
    let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();

    let second = crate::setup::finalize::finalize_link_state(&root).unwrap();
    assert_eq!(
        second,
        crate::setup::finalize::FinalizeReport::default(),
        "a second link must not rewrite already-finalised state"
    );
    assert_eq!(
        fs::read(root.join("build/m3_applied.json")).unwrap(),
        applied
    );
    assert_eq!(fs::read_to_string(root.join("nxrt.ini")).unwrap(), ini);
    assert!(ini.contains("language = Japanese"));
    assert!(!ini.contains("pending_rebuild = 1"));
    let _ = fs::remove_dir_all(&root);
}
