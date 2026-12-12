// SPDX-License-Identifier: GPL-3.0-or-later
//! XB2 and XB3 context isolation.
//!
//! These are shell/service-level tests, not model-only tests. Every fixture is a synthetic tree
//! under `/tmp` with a real 0x60-byte NSO0 header so `identify_install_game` can prove a title from
//! the Build ID. No worker, process, socket or path outside the workspace is touched.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use launcher_core::backend::{
    BackendError, BackendId, CapabilityReport, ExecutionBackend, LaunchPlan, LaunchRequest,
    LaunchTarget,
};
use launcher_core::config::install_config::{LauncherConfig, GAME_XB2, GAME_XB3};
use launcher_core::proton_manager::XdgRoots;
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{GameKind, InstallState};
use launcher_gui::services::GuiServices;

const XB2_BUILD_ID: &str = "8BEF68ED1EEBC24BF7278040E63B83F6E417E2E2";
const XB3_BUILD_ID: &str = "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1";

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-isolation-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn xdg(workspace: &Path) -> XdgRoots {
    XdgRoots::resolve(workspace, None, None, None, None)
}

/// Write a minimal `main` NSO0 header whose Build ID identifies one title. This is the same
/// evidence the launcher reads from a real dump (0x60 bytes; Build ID at 0x40..0x60).
fn write_main(root: &Path, relative: &str, build_id: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut header = [0u8; 0x60];
    header[..4].copy_from_slice(b"NSO0");
    let bytes = build_id.as_bytes();
    assert_eq!(bytes.len(), 40);
    for index in 0..20 {
        let hi = (bytes[index * 2] as char).to_digit(16).unwrap() as u8;
        let lo = (bytes[index * 2 + 1] as char).to_digit(16).unwrap() as u8;
        header[0x40 + index] = (hi << 4) | lo;
    }
    std::fs::write(path, header).unwrap();
}

fn xb2_tree(tag: &str) -> PathBuf {
    let root = temp(tag);
    write_main(&root, "nup_dump/base/exefs/main", XB2_BUILD_ID);
    write_main(&root, "exefs/main", XB2_BUILD_ID);
    root
}

fn xb3_tree(tag: &str) -> PathBuf {
    let root = temp(tag);
    write_main(&root, "nup_dump/exefs/main", XB3_BUILD_ID);
    root
}

fn save_config(path: &Path, config: &LauncherConfig) {
    config.save(path).unwrap();
}

/// Sorted directory entry names, so a build that merely touches its own root's metadata is
/// distinguishable from a cross-profile write into the other game's tree.
fn entries(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn config_with(records: &[(&str, &Path)], active: Option<(&str, &Path)>) -> LauncherConfig {
    let mut config = LauncherConfig::default();
    for (game, root) in records {
        config.select_for_game(root, game, "", 1);
    }
    if let Some((game, root)) = active {
        config.set_active_game(game);
        config.install_root = Some(root.to_path_buf());
    }
    config
}

fn app_for(root: &Path, game: GameKind, config: &Path, workspace: &Path) -> App {
    let services = GuiServices::for_game_root_with_config(
        root.to_path_buf(),
        game,
        true,
        config.to_path_buf(),
        xdg(workspace),
    );
    App::new(services)
}

/// A backend that records the exact target context it was asked to plan for. It never spawns.
struct ContextBackend;

impl ExecutionBackend for ContextBackend {
    fn id(&self) -> BackendId {
        BackendId::Proton
    }

    fn capability(&self, _target: &LaunchTarget) -> CapabilityReport {
        CapabilityReport::available(BackendId::Proton, vec!["fake runner".into()])
    }

    fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        Ok(LaunchPlan {
            backend: BackendId::Proton,
            program: target.executable.display().to_string(),
            args: vec![
                "--root".into(),
                target.run_dir.display().to_string(),
                "--fps".into(),
                request.fps.unwrap_or_default().to_string(),
            ],
            cwd: target.run_dir.clone(),
            env: BTreeMap::from([("XC2_PLAN_ROOT".into(), target.run_dir.display().to_string())]),
            env_remove: Vec::new(),
            notes: vec![format!("planned for {}", target.run_dir.display())],
        })
    }
}

fn assert_paths_under(app: &App, root: &Path) {
    assert_eq!(app.install_root, root, "install root");
    assert_eq!(app.layout.shared.root, root, "shared layout root");
    assert_eq!(app.native_layout.shared.root, root, "native layout root");
    assert_eq!(app.target.run_dir, root, "launch run dir");
    assert_eq!(app.target.exefs, root.join("exefs"), "ExeFS");
    assert_eq!(app.target.romfs, root.join("game/romfs-301"), "RomFS mount");
    assert_eq!(app.target.save_dir, root.join("save"), "saves");
    assert_eq!(
        app.target.shader_cache,
        root.join("shader_cache/spirv"),
        "shaders"
    );
    assert!(app.target.logs_dir.starts_with(root), "logs");
    assert_eq!(app.target.nxrt_ini, root.join("nxrt.ini"), "runtime config");
    assert!(
        app.target.executable.starts_with(root),
        "executable {} escapes {}",
        app.target.executable.display(),
        root.display()
    );
}

#[test]
fn duplicate_record_is_repaired_from_build_ids_without_touching_either_tree() {
    let workspace = temp("record-repair");
    let xb2 = xb2_tree("record-xb2");
    let xb3 = xb3_tree("record-xb3");
    let config_path = workspace.join("launcher.json");
    // A legacy document with both correct records plus an xb2 label on the XB3 root, and the
    // legacy global root pointing at XB3. `select` (unlike `select_for_game`) does not populate
    // the newer per-game map, which is how this document shape is produced.
    let mut config = LauncherConfig::default();
    config.select(&xb2, GAME_XB2, "", 1);
    config.select(&xb3, GAME_XB3, "", 1);
    config.select(&xb3, GAME_XB2, "", 1);
    config.set_active_game(GAME_XB3);
    config.install_root = Some(xb3.clone());
    assert!(
        config.game_roots.is_empty(),
        "the legacy document must not already carry a repaired per-game map"
    );
    save_config(&config_path, &config);

    let sentinel2 = xb2.join("KEEP-SENTINEL-XB2");
    let sentinel3 = xb3.join("KEEP-SENTINEL-XB3");
    std::fs::write(&sentinel2, b"keep").unwrap();
    std::fs::write(&sentinel3, b"keep").unwrap();

    // This is the real production restore path: it repairs the launcher document in memory and
    // persists the repaired bindings to the launcher's XDG document, never to a game tree.
    let services = GuiServices::detect_with_config(config_path.clone());
    assert_eq!(services.selected_game, GameKind::Xc3);
    let mut app = App::new(services);
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(matches!(app.install_state, InstallState::Locating { .. }));

    // A profile switch to XB2 resolves XB2's own root, not the (misrecorded) XB3 tree.
    app.select_game(GameKind::Xc2);
    assert_eq!(app.selected_game, GameKind::Xc2);
    assert_eq!(app.install_root, xb2);
    assert_paths_under(&app, &xb2);

    // Back to XB3: still its own root.
    app.select_game(GameKind::Xc3);
    assert_eq!(app.install_root, xb3);
    assert_paths_under(&app, &xb3);

    let repaired = LauncherConfig::load(&config_path).config;
    assert_eq!(repaired.active_game.as_deref(), Some(GAME_XB3));
    assert_eq!(
        repaired.game_roots.get(GAME_XB2).map(PathBuf::as_path),
        Some(xb2.as_path())
    );
    assert_eq!(
        repaired.game_roots.get(GAME_XB3).map(PathBuf::as_path),
        Some(xb3.as_path())
    );
    assert_eq!(
        repaired.install_root.as_deref(),
        Some(xb3.as_path()),
        "the legacy mirror follows the active profile, not the stale duplicate"
    );
    assert!(
        !repaired
            .installs
            .iter()
            .any(|record| record.game == GAME_XB2 && record.path == xb3),
        "the mislabelled xb2 -> XB3 binding must be dropped"
    );

    assert_eq!(std::fs::read(&sentinel2).unwrap(), b"keep");
    assert_eq!(std::fs::read(&sentinel3).unwrap(), b"keep");
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn switching_swaps_every_path_and_back_without_cross_touching() {
    let workspace = temp("switch");
    let xb2 = xb2_tree("switch-xb2");
    let xb3 = xb3_tree("switch-xb3");
    let config_path = workspace.join("launcher.json");
    let config = config_with(
        &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)],
        Some((GAME_XB2, &xb2)),
    );
    save_config(&config_path, &config);

    let mut app = app_for(&xb2, GameKind::Xc2, &config_path, &workspace);
    assert_eq!(app.selected_game, GameKind::Xc2);
    assert!(app.install_state.is_ready());
    assert_paths_under(&app, &xb2);
    let before_switch_xb2 = entries(&xb2);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(app.install_state.is_ready());
    assert_paths_under(&app, &xb3);
    assert_eq!(
        app.setup_inputs.dump.as_deref(),
        Some(xb3.join("nup_dump").as_path()),
        "the XB3 dump path must not borrow XB2's"
    );
    assert_eq!(
        app.game_library()[0].install_root.as_deref(),
        Some(xb2.as_path())
    );
    assert_eq!(
        app.game_library()[1].install_root.as_deref(),
        Some(xb3.as_path())
    );
    assert_eq!(
        entries(&xb2),
        before_switch_xb2,
        "selecting XB3 must not create, move or delete anything under the XB2 root"
    );
    let before_switch_xb3 = entries(&xb3);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    assert_eq!(app.selected_game, GameKind::Xc2);
    assert_paths_under(&app, &xb2);
    assert_eq!(
        app.setup_inputs.dump.as_deref(),
        Some(xb2.join("nup_dump").as_path())
    );
    assert_eq!(
        entries(&xb3),
        before_switch_xb3,
        "returning to XB2 must not create, move or delete anything under the XB3 root"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn xb2_launch_plan_is_planned_from_the_xb2_context_only() {
    let workspace = temp("plan");
    let xb2 = xb2_tree("plan-xb2");
    let xb3 = xb3_tree("plan-xb3");
    let config_path = workspace.join("launcher.json");
    let config = config_with(
        &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)],
        Some((GAME_XB2, &xb2)),
    );
    save_config(&config_path, &config);

    let mut services = GuiServices::for_game_root_with_config(
        xb2.clone(),
        GameKind::Xc2,
        true,
        config_path.clone(),
        xdg(&workspace),
    );
    services.backend = Some(Arc::new(ContextBackend));
    services.backend_locked = true;
    let mut app = App::new(services);

    let plan = app
        .backend
        .plan
        .as_ref()
        .expect("the injected backend must plan");
    assert_eq!(plan.program, app.target.executable.display().to_string());
    assert!(plan.program.starts_with(xb2.to_str().unwrap()));
    assert_eq!(plan.cwd, xb2);
    assert!(plan
        .args
        .iter()
        .any(|arg| arg == &xb2.display().to_string()));
    assert_eq!(
        plan.env.get("XC2_PLAN_ROOT").map(String::as_str),
        Some(xb2.to_string_lossy().as_ref())
    );

    // The same plan after switching to XB3 names XB3's run dir and never XB2's executable.
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    let plan = app
        .backend
        .plan
        .as_ref()
        .expect("the locked backend is carried across the switch");
    assert_eq!(plan.cwd, xb3);
    assert!(plan.program.starts_with(xb3.to_str().unwrap()));
    assert!(!plan.program.starts_with(xb2.to_str().unwrap()));

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn switching_during_async_validation_ignores_the_stale_completion() {
    let workspace = temp("stale-validation");
    let xb2 = xb2_tree("stale-xb2");
    let xb3 = xb3_tree("stale-xb3");
    let config_path = workspace.join("launcher.json");
    let config = config_with(
        &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)],
        Some((GAME_XB2, &xb2)),
    );
    save_config(&config_path, &config);

    let mut app = app_for(&xb2, GameKind::Xc2, &config_path, &workspace);
    // Simulate the production restore: a validation for XB2's root is in flight.
    app.install_state = InstallState::Locating { path: xb2.clone() };
    let _task = app.startup_task();

    // The player switches to XB3 while that validation is still pending.
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.install_root, xb3);

    // The late XB2 answer must not rebuild the XB3 shell or restore the XB2 root.
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: xb2.clone(),
            state: InstallState::Ready(xb2.clone()),
        },
    );
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.install_root, xb3);
    assert_paths_under(&app, &xb3);

    // A -> B -> A also rejects the older generation even though the path and game match again.
    app.select_game(GameKind::Xc2);
    app.install_state = InstallState::Locating { path: xb2.clone() };
    let _task = app.startup_task();
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: xb2.clone(),
            state: InstallState::Ready(xb2.clone()),
        },
    );
    assert_eq!(app.selected_game, GameKind::Xc2);
    assert_eq!(app.install_root, xb2);
    assert_paths_under(&app, &xb2);

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn a_root_holding_another_title_is_rejected_even_with_no_config_record() {
    let workspace = temp("evidence-reject");
    let xb2 = xb2_tree("reject-xb2");
    let xb3 = xb3_tree("reject-xb3");
    let config_path = workspace.join("launcher.json");
    // No XB2 record at all: only filesystem evidence can catch the mismatch.
    let config = config_with(&[(GAME_XB3, &xb3)], Some((GAME_XB3, &xb3)));
    save_config(&config_path, &config);

    let mut app = app_for(&xb3, GameKind::Xc3, &config_path, &workspace);
    let error = app
        .apply_install_root(xb2.clone(), false, false)
        .expect_err("an XB2 tree must never become the XB3 root");
    let text = error.to_string();
    assert!(text.contains("XB2"), "{text}");
    assert!(text.to_lowercase().contains("xb3"), "{text}");
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.install_root, xb3);
    assert_paths_under(&app, &xb3);

    // The guard also exists as a shell-level predicate used by every mutating action.
    let mut xb2_app = app_for(&xb2, GameKind::Xc2, &config_path, &workspace);
    xb2_app.install_root = xb3.clone();
    assert!(xb2_app.install_identity_conflict().is_some());

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn config_persistence_is_per_game_and_restart_restores_both_roots() {
    let workspace = temp("persist");
    let xb2 = xb2_tree("persist-xb2");
    let xb3 = xb3_tree("persist-xb3");
    let config_path = workspace.join("launcher.json");
    let config = config_with(&[(GAME_XB2, &xb2)], Some((GAME_XB2, &xb2)));
    save_config(&config_path, &config);

    let mut app = app_for(&xb2, GameKind::Xc2, &config_path, &workspace);
    app.apply_install_root(xb2.clone(), false, true).unwrap();
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    app.apply_install_root(xb3.clone(), false, true).unwrap();

    let saved = LauncherConfig::load(&config_path).config;
    assert_eq!(
        saved.game_roots.get(GAME_XB2).map(PathBuf::as_path),
        Some(xb2.as_path())
    );
    assert_eq!(
        saved.game_roots.get(GAME_XB3).map(PathBuf::as_path),
        Some(xb3.as_path())
    );
    assert_eq!(saved.active_game.as_deref(), Some(GAME_XB3));
    assert_eq!(saved.install_root.as_deref(), Some(xb3.as_path()));

    // A real restart uses the same document. Both roots survive; the active profile is XB3.
    let restarted_services = GuiServices::detect_with_config(config_path.clone());
    assert_eq!(restarted_services.selected_game, GameKind::Xc3);
    let mut restarted = App::new(restarted_services);
    assert_eq!(
        restarted.game_library()[0].install_root.as_deref(),
        Some(xb2.as_path())
    );
    assert_eq!(
        restarted.game_library()[1].install_root.as_deref(),
        Some(xb3.as_path())
    );
    restarted.select_game(GameKind::Xc2);
    assert_eq!(restarted.install_root, xb2);
    assert_paths_under(&restarted, &xb2);
    restarted.select_game(GameKind::Xc3);
    assert_eq!(restarted.install_root, xb3);
    assert_paths_under(&restarted, &xb3);

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

/// Release smoke: the production composition root (`GuiServices::detect_with_config` ->
/// `App::new`), not a hand-built shell, must restore and switch two synthetic profiles.
///
/// Run explicitly in the release profile with:
/// `cargo test --release --offline --test game_isolation release_smoke`.
#[test]
fn release_smoke_switches_production_shell_between_two_roots() {
    let workspace = temp("release-smoke");
    let xb2 = xb2_tree("release-smoke-xb2");
    let xb3 = xb3_tree("release-smoke-xb3");
    let config_path = workspace.join("launcher.json");
    let config = config_with(
        &[(GAME_XB2, &xb2), (GAME_XB3, &xb3)],
        Some((GAME_XB2, &xb2)),
    );
    save_config(&config_path, &config);

    let mut app = App::new(GuiServices::detect_with_config(config_path.clone()));
    assert_eq!(app.selected_game, GameKind::Xc2);
    // Production boot defers the remembered root's validation; deliver the answer the
    // background task would have produced without starting a thread.
    assert!(matches!(app.install_state, InstallState::Locating { .. }));
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: xb2.clone(),
            state: InstallState::Ready(xb2.clone()),
        },
    );
    assert_eq!(app.install_root, xb2);
    assert_paths_under(&app, &xb2);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_paths_under(&app, &xb3);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc2));
    assert_paths_under(&app, &xb2);

    let saved = LauncherConfig::load(&config_path).config;
    assert_eq!(saved.active_game.as_deref(), Some(GAME_XB2));
    assert_eq!(
        saved.game_roots.get(GAME_XB3).map(PathBuf::as_path),
        Some(xb3.as_path())
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}

#[test]
fn a_corrupted_per_game_binding_is_dropped_and_never_resurrects_the_other_root() {
    let workspace = temp("corrupt-map");
    let xb2 = xb2_tree("corrupt-map-xb2");
    let xb3 = xb3_tree("corrupt-map-xb3");
    let config_path = workspace.join("launcher.json");
    let mut config = LauncherConfig::default();
    config.select(&xb2, GAME_XB2, "", 1);
    config.select(&xb3, GAME_XB3, "", 1);
    config.select(&xb3, GAME_XB2, "", 1);
    // Simulate a half-written newer document whose per-game map already points XB2 at XB3.
    config.game_roots.insert(GAME_XB2.into(), xb3.clone());
    config.game_roots.insert(GAME_XB3.into(), xb3.clone());
    config.set_active_game(GAME_XB2);
    config.install_root = Some(xb3.clone());
    save_config(&config_path, &config);

    let services = GuiServices::detect_with_config(config_path.clone());
    assert_eq!(services.selected_game, GameKind::Xc2);
    assert!(
        !matches!(
            services.install_state,
            InstallState::Ready(ref path) if path == &xb3
        ),
        "the XB3 root must not survive as XB2's context"
    );
    let mut app = App::new(services);
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: xb2.clone(),
            state: InstallState::Ready(xb2.clone()),
        },
    );
    assert_paths_under(&app, &xb2);

    app.select_game(GameKind::Xc3);
    assert_eq!(app.install_root, xb3);
    assert_paths_under(&app, &xb3);

    let saved = LauncherConfig::load(&config_path).config;
    assert_eq!(
        saved.game_roots.get(GAME_XB2).map(PathBuf::as_path),
        Some(xb2.as_path())
    );
    assert_eq!(
        saved.game_roots.get(GAME_XB3).map(PathBuf::as_path),
        Some(xb3.as_path())
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&xb2);
    let _ = std::fs::remove_dir_all(&xb3);
}
