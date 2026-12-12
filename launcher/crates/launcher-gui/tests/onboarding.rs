// SPDX-License-Identifier: GPL-3.0-or-later
//! First-run UX tests: welcome/onboarding, neutral states, native picker results,
//! launcher-config persistence and the recovery path for an unavailable drive.
//!
//! Everything is hermetic: fixtures live under `/tmp`, the launcher config is redirected there,
//! and no test opens a socket or starts a process.

use std::fs;
use std::path::{Path, PathBuf};

use launcher_core::config::install_config::{config_path, LauncherConfig, GAME_XC2};
use launcher_core::proton_manager::XdgRoots;
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{tab_readiness, InstallState, OperationError, StatusLevel};
use launcher_gui::nav::Tab;
use launcher_gui::services::{evaluate_install_root, GuiServices};

fn temp(tag: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "xc2-onboarding-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn xdg(workspace: &Path) -> XdgRoots {
    XdgRoots::resolve(workspace, None, None, None, None)
}

fn unconfigured_app(workspace: &Path) -> (App, PathBuf) {
    let config = config_path(&xdg(workspace));
    let app = App::new(GuiServices::unconfigured_at(config.clone(), xdg(workspace)));
    (app, config)
}

fn apply(app: &mut App, root: &Path) {
    app.apply_install_root(root.to_path_buf(), false, true)
        .expect("a real directory must be accepted");
}

#[test]
fn first_launch_shows_welcome_without_an_error() {
    let workspace = temp("welcome");
    let config = config_path(&xdg(&workspace));
    let app = App::new(GuiServices::unconfigured_at(
        config.clone(),
        xdg(&workspace),
    ));

    assert!(
        app.onboarding_visible(),
        "the welcome screen is the first screen"
    );
    assert!(app.install_state.is_unconfigured());
    assert!(
        app.status.is_none(),
        "first launch must not raise a status error"
    );
    assert!(app
        .onboarding_description()
        .contains("No installation directory selected"));
    assert!(
        !config.exists(),
        "nothing is persisted before the player chooses"
    );
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn create_new_validates_and_persists_the_location() {
    let workspace = temp("create");
    let (mut app, config) = unconfigured_app(&workspace);
    let root = workspace.join("xc2-install");
    fs::create_dir_all(&root).unwrap();

    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: root.clone(),
            state: InstallState::Ready(root.clone()),
        },
    );

    assert!(
        !app.onboarding_visible(),
        "the normal shell replaces the welcome screen"
    );
    assert!(app.install_state.is_ready());
    assert!(
        app.install_root_explicit,
        "a picker choice is explicit consent"
    );
    assert_eq!(app.install_root, root);
    assert_eq!(app.tab, Tab::Setup, "onboarding continues on Setup");
    assert!(config.is_file(), "the chosen location is persisted");
    let saved = LauncherConfig::load(&config);
    assert_eq!(saved.config.selected_root(), Some(root.as_path()));
    assert_eq!(saved.config.installs.len(), 1);
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn import_existing_detects_the_payload_and_summarises_it() {
    let workspace = temp("import");
    let (mut app, _config) = unconfigured_app(&workspace);
    let root = workspace.join("existing");
    fs::create_dir_all(root.join("app").join("tools").join("setup")).unwrap();
    fs::write(
        root.join("app")
            .join("tools")
            .join("setup")
            .join("xc2_setup.py"),
        b"# fixture",
    )
    .unwrap();

    app.apply_install_root(root.clone(), true, true)
        .expect("an existing install folder is accepted");

    assert!(app.install_state.is_ready());
    assert!(
        app.existing_install.available,
        "the payload was detected by detect_existing_install"
    );
    let summary = app
        .onboarding_import_summary
        .as_deref()
        .expect("import produces a read-only summary");
    assert!(summary.contains(&root.display().to_string()));
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn cancelling_the_picker_changes_nothing() {
    let workspace = temp("cancel");
    let (mut app, config) = unconfigured_app(&workspace);

    let _ = update(
        &mut app,
        Message::InstallRootPicked {
            path: None,
            import: false,
        },
    );

    assert!(app.install_state.is_unconfigured());
    assert!(app.onboarding_visible());
    assert!(!config.exists());
    assert_eq!(
        app.status.as_ref().map(|status| status.level),
        Some(StatusLevel::Info)
    );
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn cancelling_import_leaves_the_welcome_screen_intact() {
    let workspace = temp("cancel-import");
    let (mut app, _config) = unconfigured_app(&workspace);

    let _ = update(
        &mut app,
        Message::InstallRootPicked {
            path: None,
            import: true,
        },
    );

    assert!(app.install_state.is_unconfigured());
    assert!(!app.pending_import);
    assert!(app
        .onboarding_notice
        .as_deref()
        .is_some_and(|notice| notice.to_lowercase().contains("cancelled")));
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn unavailable_drive_is_a_neutral_recovery_state() {
    let workspace = temp("unavailable");
    let (mut app, _config) = unconfigured_app(&workspace);
    let missing = workspace.join("not-mounted");

    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: missing.clone(),
            state: evaluate_install_root(&missing),
        },
    );

    assert!(matches!(
        app.install_state,
        InstallState::Unavailable { .. }
    ));
    assert!(app.onboarding_visible());
    assert!(
        app.status.is_none(),
        "an unavailable drive is not a startup error"
    );
    assert!(app.onboarding_description().contains("unavailable"));

    // Reconnecting the drive and retrying recovers without losing the remembered path.
    fs::create_dir_all(&missing).unwrap();
    app.install_state = InstallState::Locating {
        path: missing.clone(),
    };
    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: missing.clone(),
            state: evaluate_install_root(&missing),
        },
    );
    assert!(app.install_state.is_ready());
    assert_eq!(app.install_root, missing);
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn invalid_path_is_a_recovery_state_not_a_crash() {
    let workspace = temp("invalid");
    let (mut app, _config) = unconfigured_app(&workspace);
    let file = workspace.join("a-file");
    fs::write(&file, b"x").unwrap();

    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: file.clone(),
            state: evaluate_install_root(&file),
        },
    );

    assert!(matches!(app.install_state, InstallState::Invalid { .. }));
    assert!(app.onboarding_visible());
    assert!(app.status.is_none());
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn working_directory_and_executable_directory_are_never_the_root() {
    let workspace = temp("no-cwd");
    let config = config_path(&xdg(&workspace));
    let services = GuiServices::detect_with_config(config);

    assert!(services.install_state.is_unconfigured());
    assert!(services.install_root.is_absolute());
    assert_ne!(services.install_root, std::env::current_dir().unwrap());
    assert_ne!(
        services.install_root,
        std::env::current_exe().unwrap().parent().unwrap()
    );
    assert!(services
        .install_root
        .ends_with("xenoblade-launcher-unconfigured-no-install-root"));
    assert!(!services.install_root_explicit);
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn nothing_is_written_without_an_explicit_choice() {
    let workspace = temp("no-write");
    let (mut app, config) = unconfigured_app(&workspace);
    let untouched = workspace.join("never-created");

    let _ = update(&mut app, Message::SetupStart);

    assert!(
        !config.exists(),
        "no launcher config is written before consent"
    );
    assert!(!untouched.exists());
    assert!(app.setup_session.is_none());
    // The refusal is a real action error, not a startup error; the welcome state stays neutral.
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.level == StatusLevel::Error));
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn setup_steps_are_gated_until_a_validated_root_exists() {
    let workspace = temp("gated");
    let (mut app, _config) = unconfigured_app(&workspace);

    let gated = app.setup_availability();
    assert!(!gated.enabled);
    assert!(gated.reason.is_some());

    let root = workspace.join("install");
    fs::create_dir_all(&root).unwrap();
    apply(&mut app, &root);

    // A validated root is not enough: the source still has to be chosen.
    assert!(!app.setup_availability().enabled);
    let dump = workspace.join("dump");
    fs::create_dir_all(&dump).unwrap();
    app.setup_inputs.dump = Some(dump);
    assert!(
        app.setup_availability().enabled,
        "a ready root plus a dump unlocks Setup"
    );
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn every_tab_is_neutral_while_unconfigured() {
    let state = InstallState::Unconfigured;
    for tab in Tab::ALL {
        let readiness = tab_readiness(tab, &state);
        assert!(!readiness.available, "{} must wait for a root", tab.label());
        assert!(!readiness.hint.is_empty(), "{} needs guidance", tab.label());
        let lower = readiness.hint.to_lowercase();
        assert!(!lower.contains("error"), "{} hint is an error", tab.label());
        assert!(
            !lower.contains("failed"),
            "{} hint is a failure",
            tab.label()
        );
        assert!(
            !lower.contains("invalid"),
            "{} hint is invalid",
            tab.label()
        );
    }
    // A ready state makes the pages available again.
    for tab in Tab::ALL {
        assert!(tab_readiness(tab, &InstallState::Ready(PathBuf::from("/g"))).available);
    }
}

#[test]
fn persisted_config_restores_and_validates_asynchronously() {
    let workspace = temp("restore");
    let (mut app, config) = unconfigured_app(&workspace);
    let root = workspace.join("install");
    fs::create_dir_all(&root).unwrap();
    apply(&mut app, &root);

    // A fresh process reads the document: the location is restored as `Locating`, not as a
    // blocking filesystem check in `detect`.
    let restored = GuiServices::detect_with_config(config.clone());
    assert!(matches!(
        restored.install_state,
        InstallState::Locating { .. }
    ));
    let mut restarted = App::new(restored);
    assert!(restarted.onboarding_visible());

    restarted.finish_install_validation(&root, InstallState::Ready(root.clone()));
    assert!(restarted.install_state.is_ready());
    assert_eq!(restarted.install_root, root);
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn changing_the_location_keeps_recent_installs() {
    let workspace = temp("recent");
    let (mut app, config) = unconfigured_app(&workspace);
    let first = workspace.join("first");
    let second = workspace.join("second");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();

    apply(&mut app, &first);
    apply(&mut app, &second);

    let saved = LauncherConfig::load(&config);
    assert_eq!(saved.config.selected_root(), Some(second.as_path()));
    assert_eq!(saved.config.installs.len(), 2);
    assert!(saved
        .config
        .installs
        .iter()
        .any(|record| record.path == first && record.game == GAME_XC2));
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn config_schema_is_multi_game_ready() {
    let workspace = temp("multi-game");
    let config = workspace.join("launcher.json");
    let mut document = LauncherConfig::default();
    document.select(&workspace.join("xc2"), GAME_XC2, "XC2", 1);
    document.select(&workspace.join("xc3"), "xc3", "XC3", 2);
    document.save(&config).unwrap();

    let saved = LauncherConfig::load(&config);
    assert_eq!(saved.config.installs.len(), 2);
    assert!(saved
        .config
        .installs
        .iter()
        .any(|record| record.game == "xc3"));
    assert_ne!(saved.config.installs[0].id, saved.config.installs[1].id);
    let _ = fs::remove_dir_all(&workspace);
}

#[test]
fn operation_errors_describe_real_failures_only() {
    let error = OperationError::InvalidInstall {
        path: PathBuf::from("/nope"),
        reason: "missing".into(),
    };
    assert!(error.to_string().contains("/nope"));
    assert!(OperationError::Busy("Setup is running".into())
        .to_string()
        .contains("Setup"));
    // The neutral first-run state is not an error.
    assert!(!InstallState::Unconfigured.description().contains("Error"));
}
