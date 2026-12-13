// SPDX-License-Identifier: GPL-3.0-or-later
//! Fresh Setup execution-mode defaults, stored choices, profile switching and plan consistency.
//!
//! Every fixture is a `/tmp` directory. No worker, process or socket is started.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::selection::{CompatKind, CompatSelection};
use launcher_core::backend::BackendId;
use launcher_core::config::install_config::{
    config_path, LauncherConfig, GAME_XB1DE, GAME_XB2, GAME_XB3,
};
use launcher_core::game::GameKind;
use launcher_core::proton_manager::XdgRoots;
use launcher_core::runtime::BuildTarget;
use launcher_core::setup::{BootstrapSource, SetupRunState, SetupSnapshot, StepProgress};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::InstallState;
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-execution-mode-{}-{tag}-{}",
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

fn fresh_profile(game: GameKind, workspace: &Path) -> App {
    let xdg = roots(workspace);
    let config = config_path(&xdg);
    App::new(GuiServices::unconfigured_for_game_at(game, config, xdg))
}

fn installed_profile(game: GameKind, workspace: &Path) -> (App, PathBuf) {
    let root = workspace.join(game.id());
    std::fs::create_dir_all(&root).unwrap();
    let xdg = roots(workspace);
    let config = config_path(&xdg);
    let mut services =
        GuiServices::for_game_root_with_config(root.clone(), game, true, config, xdg);
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.clone());
    (App::new(services), root)
}

fn saved_config(
    workspace: &Path,
    game: GameKind,
    mode: Option<&str>,
    global: Option<&str>,
) -> PathBuf {
    let xdg = roots(workspace);
    let path = config_path(&xdg);
    let mut config = LauncherConfig::default();
    if let Some(mode) = mode {
        config
            .game_backends
            .insert(game.id().to_string(), mode.to_string());
    }
    config.backend = global.map(str::to_string);
    config.save(&path).unwrap();
    path
}

fn app_with_config(game: GameKind, workspace: &Path, config: PathBuf) -> App {
    let root = workspace.join(game.id());
    std::fs::create_dir_all(&root).unwrap();
    let xdg = roots(workspace);
    let mut services =
        GuiServices::for_game_root_with_config(root.clone(), game, true, config, xdg);
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root);
    App::new(services)
}

fn cancelled() -> SetupSnapshot {
    SetupSnapshot {
        running: false,
        state: SetupRunState::Cancelled,
        steps: Vec::new(),
        overall: StepProgress { done: 1, total: 1 },
        log_tail: Vec::new(),
        error: None,
        log_path: PathBuf::from("/tmp/xc2-execution-mode-setup.log"),
        jobs: 1,
    }
}

fn assert_native_plan(app: &App, game: GameKind) {
    let dispatch = app.setup_dispatch();
    assert_eq!(dispatch.backend, BackendId::NativeLinux, "{game}");
    assert!(
        dispatch.program.ends_with(game.profile().executable),
        "{game}: {}",
        dispatch.program.display()
    );
    assert!(!dispatch.proton_section_visible, "{game}");
    let options = app.setup_run_options(false, BootstrapSource::None);
    assert_eq!(options.build_target, BuildTarget::LinuxGnu, "{game}");
    assert!(!options.require_shader_harness, "{game}");
    assert!(!options.allow_proton_shader_fallback, "{game}");
    assert!(options.proton_path.is_none(), "{game}");
    assert!(options.umu_run.is_none(), "{game}");
    assert!(options.custom_prefix.is_none(), "{game}");
}

#[test]
fn a_fresh_linux_profile_and_install_default_every_title_to_native() {
    for game in GameKind::ALL {
        let workspace = temp(&format!("fresh-{}", game.id()));
        let app = fresh_profile(game, &workspace);
        assert_eq!(app.selected_backend, BackendId::NativeLinux, "{game}");
        assert_eq!(
            app.readiness.backend,
            Some(BackendId::NativeLinux),
            "{game}"
        );
        assert_native_plan(&app, game);

        let (installed, _root) = installed_profile(game, &workspace);
        assert_eq!(
            installed.selected_backend,
            BackendId::NativeLinux,
            "{game}: a new install folder"
        );
        assert_native_plan(&installed, game);
    }
}

#[test]
fn adding_another_game_uses_native_without_persisting_a_default_as_a_choice() {
    let workspace = temp("add-game");
    let xdg = roots(&workspace);
    let config = config_path(&xdg);
    let mut document = LauncherConfig::default();
    document.select_for_game(&workspace.join("xb2"), GAME_XB2, "XB2", 1);
    document.save(&config).unwrap();

    let (mut app, _root) = installed_profile(GameKind::Xc2, &workspace);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    assert_native_plan(&app, GameKind::Xc2);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    assert_native_plan(&app, GameKind::Xc3);

    let _ = update(&mut app, Message::GameSelected(GameKind::Xc1));
    assert_eq!(app.selected_game, GameKind::Xc1);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    assert_native_plan(&app, GameKind::Xc1);

    let saved = LauncherConfig::load(&config).config;
    assert!(
        saved.backend.is_none(),
        "the default is not an explicit choice"
    );
    assert!(saved.game_backends.is_empty(), "{:?}", saved.game_backends);
}

#[test]
fn explicit_native_and_proton_choices_survive_a_restart() {
    for (game, mode, expected) in [
        (GameKind::Xc2, "native-linux", BackendId::NativeLinux),
        (GameKind::Xc2, "proton", BackendId::Proton),
        (GameKind::Xc3, "native-linux", BackendId::NativeLinux),
        (GameKind::Xc1, "native-linux", BackendId::NativeLinux),
    ] {
        let workspace = temp(&format!("explicit-{}-{mode}", game.id()));
        let config = saved_config(&workspace, game, Some(mode), Some(mode));
        let app = app_with_config(game, &workspace, config.clone());
        assert_eq!(app.selected_backend, expected, "{game} {mode}");
        let restarted = app_with_config(game, &workspace, config);
        assert_eq!(
            restarted.selected_backend, expected,
            "{game} {mode} restart"
        );
        if expected == BackendId::NativeLinux {
            assert_native_plan(&restarted, game);
        } else {
            let dispatch = restarted.setup_dispatch();
            assert_eq!(dispatch.backend, BackendId::Proton);
            assert!(dispatch.program.ends_with("xc2_boot.exe"));
            assert!(dispatch.proton_section_visible);
            let options = restarted.setup_run_options(false, BootstrapSource::None);
            assert_eq!(options.build_target, BuildTarget::WindowsGnu);
            assert!(options.require_shader_harness);
        }
    }
}

#[test]
fn a_cancelled_setup_does_not_change_the_selected_or_stored_mode() {
    for game in GameKind::ALL {
        let workspace = temp(&format!("cancelled-{}", game.id()));
        let xdg = roots(&workspace);
        let config = config_path(&xdg);
        let (mut app, _root) = installed_profile(game, &workspace);
        assert_eq!(app.selected_backend, BackendId::NativeLinux, "{game}");
        app.apply_setup_finished(&cancelled());
        assert_eq!(app.selected_backend, BackendId::NativeLinux, "{game}");
        assert_native_plan(&app, game);
        assert!(
            !config.exists(),
            "{game}: cancelling writes no backend choice"
        );

        let resumed = app_with_config(game, &workspace, config.clone());
        assert_eq!(resumed.selected_backend, BackendId::NativeLinux, "{game}");
        assert_native_plan(&resumed, game);
    }
}

#[test]
fn an_invalid_stored_mode_falls_back_to_native() {
    for game in GameKind::ALL {
        let workspace = temp(&format!("invalid-{}", game.id()));
        let config = saved_config(&workspace, game, Some("not-a-mode"), None);
        let app = app_with_config(game, &workspace, config);
        assert_eq!(app.selected_backend, BackendId::NativeLinux, "{game}");
        assert_native_plan(&app, game);
    }
}

#[test]
fn an_ambiguous_legacy_choice_is_preserved() {
    let workspace = temp("legacy");
    let config = saved_config(&workspace, GameKind::Xc2, None, Some("proton"));
    let app = app_with_config(GameKind::Xc2, &workspace, config);
    assert_eq!(
        app.selected_backend,
        BackendId::Proton,
        "an old launcher-wide proton key cannot be told apart from the old implicit default"
    );
    assert_eq!(app.setup_dispatch().backend, BackendId::Proton);
}

#[test]
fn unavailable_native_reports_the_reason_and_allows_an_explicit_proton_choice() {
    let workspace = temp("unavailable");
    let xdg = roots(&workspace);
    let config = config_path(&xdg);
    let (mut app, root) = installed_profile(GameKind::Xc2, &workspace);
    assert!(!root.join("xc2_boot").exists());
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    let backend = app.readiness.check("backend").expect("backend check");
    assert!(!backend.ok);
    assert!(
        backend.detail.contains("xc2_boot"),
        "the reason names the missing artifact: {}",
        backend.detail
    );

    let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
    assert_eq!(app.selected_backend, BackendId::Proton);
    assert_eq!(app.setup_dispatch().backend, BackendId::Proton);
    let saved = LauncherConfig::load(&config).config;
    assert_eq!(
        saved.game_backends.get(GAME_XB2).map(String::as_str),
        Some("proton")
    );

    let restarted = app_with_config(GameKind::Xc2, &workspace, config);
    assert_eq!(restarted.selected_backend, BackendId::Proton);
}

#[test]
fn proton_is_refused_for_titles_without_a_windows_target() {
    for game in [GameKind::Xc3, GameKind::Xc1] {
        let workspace = temp(&format!("refuse-{}", game.id()));
        let config = saved_config(&workspace, game, Some("proton"), None);
        let mut app = app_with_config(game, &workspace, config.clone());
        assert_eq!(app.selected_backend, BackendId::NativeLinux, "{game}");
        let backend = app.readiness.check("backend").expect("backend check");
        assert!(!backend.ok, "{game}");
        assert!(
            backend.detail.contains(game.profile().executable),
            "{game}: the unavailable reason is specific: {}",
            backend.detail
        );
        let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
        assert_eq!(app.selected_backend, BackendId::NativeLinux, "{game}");
        assert_native_plan(&app, game);
        let saved = LauncherConfig::load(&config).config;
        assert_eq!(
            saved.game_backends.get(game.id()).map(String::as_str),
            Some("proton"),
            "the stored unsupported value is not rewritten by merely opening the profile"
        );
    }
}

#[test]
fn a_native_plan_ignores_a_resolved_proton_selection() {
    let workspace = temp("native-no-proton");
    let (mut app, root) = installed_profile(GameKind::Xc2, &workspace);
    app.compat = Some(CompatSelection {
        kind: CompatKind::Managed,
        words: vec!["umu-run".into()],
        env: Default::default(),
        details: Vec::new(),
        proton_dir: Some(root.join("runner")),
        umu_run: Some(root.join("umu-run")),
        wine_prefix: root.join("compatdata/pfx"),
        compat_data_path: root.join("compatdata"),
        install_root: root.clone(),
        custom_prefix: Some(root.join("custom-prefix")),
        version: "GE-Proton-test".into(),
    });
    assert_native_plan(&app, GameKind::Xc2);
}

#[test]
fn every_title_keeps_its_own_not_the_other_profiles_choice() {
    let workspace = temp("per-game");
    let xdg = roots(&workspace);
    let config = config_path(&xdg);
    let mut document = LauncherConfig::default();
    document.select_for_game(&workspace.join(GAME_XB2), GAME_XB2, "XB2", 1);
    document
        .game_backends
        .insert(GAME_XB2.to_string(), "proton".into());
    document.select_for_game(&workspace.join(GAME_XB3), GAME_XB3, "XB3", 2);
    document.save(&config).unwrap();

    let xb2 = app_with_config(GameKind::Xc2, &workspace, config.clone());
    assert_eq!(xb2.selected_backend, BackendId::Proton);
    let xb3 = app_with_config(GameKind::Xc3, &workspace, config.clone());
    assert_eq!(xb3.selected_backend, BackendId::NativeLinux);
    let xb1 = app_with_config(GameKind::Xc1, &workspace, config);
    assert_eq!(xb1.selected_backend, BackendId::NativeLinux);
    assert_eq!(GAME_XB1DE, "xb1de");
}
