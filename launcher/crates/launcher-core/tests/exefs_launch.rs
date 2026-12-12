// SPDX-License-Identifier: GPL-3.0-or-later
//! The Play plan must pass the same ExeFS the official launcher passes.
//!
//! Upstream (`play.rs:253-258`) selects `build/exefs-patched` only when both `m3_state.json` and
//! `main` exist there; otherwise it passes the vanilla `exefs` directory. The plan must do the
//! same: a vanilla folder leaves the 64 applied IPS records out of the game, which then boots in
//! Japanese even though the patch is complete.
//!
//! These tests build a throwaway install under `/tmp`; no game data, no process, no network.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::proton::ProtonBackend;
use launcher_core::backend::{ExecutionBackend, InstallKind, LaunchRequest, LaunchTarget};

fn fixture(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-exefs-launch-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn target(root: &Path) -> LaunchTarget {
    LaunchTarget {
        kind: InstallKind::Package,
        executable: root.join("xc2_boot.exe"),
        run_dir: root.to_path_buf(),
        launcher_dir: root.to_path_buf(),
        exefs: root.join("exefs"),
        romfs: root.join("game/romfs-301"),
        save_dir: root.join("save"),
        shader_cache: root.join("shader_cache/spirv"),
        missing_shaders: root.join("work/missing"),
        logs_dir: root.join("work/logs"),
        nxrt_ini: root.join("nxrt.ini"),
        launch_env: None,
        aoc_dir: None,
        checkout_script: None,
        platform_root: root.join("state/proton"),
    }
}

fn planned_exefs(plan: &launcher_core::backend::LaunchPlan) -> String {
    let index = plan
        .args
        .iter()
        .position(|arg| arg == "--exefs")
        .expect("every package plan has --exefs");
    plan.args[index + 1].clone()
}

#[test]
fn plan_uses_patched_exefs_when_m3_state_and_main_exist() {
    let root = fixture("patched");
    let target = target(&root);
    fs::write(&target.executable, b"MZ").unwrap();
    let patched = root.join("build").join("exefs-patched");
    fs::create_dir_all(&patched).unwrap();
    fs::write(patched.join("m3_state.json"), b"{}").unwrap();
    fs::write(patched.join("main"), b"patched").unwrap();

    let backend = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
    let plan = backend.plan(&target, &LaunchRequest::default()).unwrap();

    assert_eq!(planned_exefs(&plan), patched.to_string_lossy());
    assert!(plan.notes.iter().any(|note| note.contains("(patched)")));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn plan_uses_vanilla_exefs_without_a_complete_patch() {
    let root = fixture("vanilla");
    let target = target(&root);
    fs::write(&target.executable, b"MZ").unwrap();
    // `m3_state.json` without `main` is exactly the incomplete state upstream refuses to launch.
    let patched = root.join("build").join("exefs-patched");
    fs::create_dir_all(&patched).unwrap();
    fs::write(patched.join("m3_state.json"), b"{}").unwrap();

    let backend = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
    let plan = backend.plan(&target, &LaunchRequest::default()).unwrap();

    assert_eq!(planned_exefs(&plan), target.exefs.to_string_lossy());
    assert!(plan.notes.iter().any(|note| note.contains("(vanilla)")));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn plan_uses_vanilla_exefs_when_the_patch_directory_is_absent() {
    let root = fixture("absent");
    let target = target(&root);
    fs::write(&target.executable, b"MZ").unwrap();

    let backend = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
    let plan = backend.plan(&target, &LaunchRequest::default()).unwrap();

    assert_eq!(planned_exefs(&plan), target.exefs.to_string_lossy());
    let _ = fs::remove_dir_all(root);
}
