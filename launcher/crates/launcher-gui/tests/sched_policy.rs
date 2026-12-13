// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-game CPU scheduling policy persistence and request wiring.
//!
//! Topology detection itself is covered by `launcher-core` fixtures with synthetic sysfs trees.
//! These tests use the real host only to build the view and assert the persisted selection, the
//! advanced-override report and the launch request.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::config::install_config::{config_path, LauncherConfig, GAME_XB2, GAME_XB3};
use launcher_core::game::GameKind;
use launcher_core::proton_manager::XdgRoots;
use launcher_core::sched::SchedPolicy;
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::InstallState;
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-sched-gui-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn roots(workspace: &Path) -> XdgRoots {
    XdgRoots::resolve(workspace, None, None, None, None)
}

fn installed(game: GameKind, workspace: &Path, config: PathBuf) -> (App, PathBuf) {
    let root = workspace.join(game.id());
    std::fs::create_dir_all(&root).unwrap();
    let xdg = roots(workspace);
    let mut services =
        GuiServices::for_game_root_with_config(root.clone(), game, true, config, xdg);
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.clone());
    (App::new(services), root)
}

fn saved(workspace: &Path, entries: &[(&str, SchedPolicy)]) -> PathBuf {
    let path = config_path(&roots(workspace));
    let mut config = LauncherConfig::default();
    for (game, policy) in entries {
        config.set_sched_policy(game, *policy);
    }
    config.save(&path).unwrap();
    path
}

fn saved_map(path: &Path) -> LauncherConfig {
    LauncherConfig::load(path).config
}

#[test]
fn a_saved_policy_reaches_the_play_request_for_that_game_only() {
    let workspace = temp("request");
    let path = saved(
        &workspace,
        &[
            (GAME_XB2, SchedPolicy::CacheRich),
            (GAME_XB3, SchedPolicy::Standard),
        ],
    );
    let (app, _root) = installed(GameKind::Xc2, &workspace, path.clone());
    assert_eq!(app.sched.policy, SchedPolicy::CacheRich);
    assert_eq!(app.request.sched, SchedPolicy::CacheRich);

    let (app, _root) = installed(GameKind::Xc3, &workspace, path);
    assert_eq!(app.sched.policy, SchedPolicy::Standard);
    assert_eq!(app.request.sched, SchedPolicy::Standard);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn selecting_default_removes_only_that_games_entry() {
    let workspace = temp("default");
    let path = saved(
        &workspace,
        &[
            (GAME_XB2, SchedPolicy::CacheRich),
            (GAME_XB3, SchedPolicy::Standard),
        ],
    );
    let (mut app, _root) = installed(GameKind::Xc2, &workspace, path.clone());
    let _ = update(&mut app, Message::SchedPolicySelected(SchedPolicy::Default));

    let config = saved_map(&path);
    assert!(!config.game_sched.contains_key(GAME_XB2));
    assert_eq!(
        config.sched_policy_for(GAME_XB3),
        SchedPolicy::Standard,
        "the other game's selection must survive"
    );
    assert_eq!(app.request.sched, SchedPolicy::Default);
    assert_eq!(app.sched.policy, SchedPolicy::Default);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn an_explicit_host_cpus_override_is_reported_and_left_untouched() {
    let workspace = temp("override");
    let path = saved(&workspace, &[(GAME_XB2, SchedPolicy::CacheRich)]);
    let (_app, root) = installed(GameKind::Xc2, &workspace, path.clone());
    let ini = root.join("nxrt.ini");
    let original = "[sched]\nhost_cpus = 5\naffinity = soft\n";
    std::fs::write(&ini, original).unwrap();

    let view = launcher_gui::model::SchedView::detect(
        SchedPolicy::CacheRich,
        &ini,
        &root.join("launch.env"),
    );
    assert_eq!(
        view.override_reason().as_deref(),
        Some("nxrt.ini [sched] host_cpus = 5")
    );
    let preview = view.effective_preview();
    assert!(matches!(
        preview.state,
        launcher_core::sched::SchedState::Overridden { .. }
    ));
    assert_eq!(std::fs::read_to_string(&ini).unwrap(), original);

    let (app, _root) = installed(GameKind::Xc2, &workspace, path);
    assert_eq!(
        app.sched.override_reason().as_deref(),
        Some("nxrt.ini [sched] host_cpus = 5")
    );
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn selecting_default_does_not_create_or_change_nxrt_ini() {
    let workspace = temp("no-ini");
    let path = saved(&workspace, &[(GAME_XB2, SchedPolicy::CacheRich)]);
    let (mut app, root) = installed(GameKind::Xc2, &workspace, path);
    let before = std::fs::read_to_string(root.join("nxrt.ini")).unwrap_or_default();
    let _ = update(&mut app, Message::SchedPolicySelected(SchedPolicy::Default));
    let after = std::fs::read_to_string(root.join("nxrt.ini")).unwrap_or_default();
    assert_eq!(before, after, "the launcher policy never touches nxrt.ini");
    assert!(
        !after.contains("[sched]"),
        "no launcher-owned sched key is written"
    );
    assert!(!after.contains("host_cpus"), "no host_cpus key is written");
    let _ = std::fs::remove_dir_all(&workspace);
}
