// SPDX-License-Identifier: GPL-3.0-or-later
//! One authoritative installation readiness drives every Play control.
//!
//! Every fixture lives in the system temporary directory. No worker thread is started, no process
//! is spawned, no socket is opened, and the real install (if any) is never touched. A fake
//! execution backend is injected and locked so a rescan stays deterministic and hermetic.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use launcher_core::backend::{
    BackendError, BackendId, CapabilityReport, ExecutionBackend, LaunchPlan, LaunchRequest,
    LaunchTarget,
};
use launcher_core::config::install_config::{LauncherConfig, GAME_XC2};
use launcher_core::setup::{SetupRunState, SetupSnapshot, StepProgress};
use launcher_gui::app::{owner_conflict, update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{page_actions_with, InstallState, InstallationReadiness, StatusLevel};
use launcher_gui::nav::Tab;
use launcher_gui::services::GuiServices;

/// A backend that reports available and plans without spawning anything.
struct FakeBackend {
    available: bool,
}

impl ExecutionBackend for FakeBackend {
    fn id(&self) -> BackendId {
        BackendId::Proton
    }

    fn capability(&self, _target: &LaunchTarget) -> CapabilityReport {
        if self.available {
            CapabilityReport::available(BackendId::Proton, vec!["fake runner".into()])
        } else {
            CapabilityReport::unavailable(BackendId::Proton, "test runner is missing")
        }
    }

    fn plan(
        &self,
        _target: &LaunchTarget,
        _request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        Ok(LaunchPlan {
            backend: BackendId::Proton,
            program: "test-runner".into(),
            args: vec!["--exefs".into(), "/game/exefs".into()],
            cwd: PathBuf::from("/game"),
            env: BTreeMap::from([("NXRT_XC2_FPS".into(), "60".into())]),
            env_remove: vec![],
            notes: vec![],
        })
    }
}

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-readiness-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// The files a completed Setup leaves behind that the readiness probe reads: the executable,
/// a manifest with completed `link` and `lift` entries, every lift module, and one shader entry.
fn write_completed_install(root: &Path) {
    std::fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
    let build = root.join("build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(
        build.join("install-manifest.json"),
        r#"{"lift":{"main":"done"},"link":{"main":"done"}}"#,
    )
    .unwrap();
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        let dir = build.join("lift").join(module);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("module_{module}.cpp")), "// lifted").unwrap();
    }
    let spirv = root.join("shader_cache").join("spirv");
    std::fs::create_dir_all(&spirv).unwrap();
    std::fs::write(spirv.join("prefill.spv"), b"spirv").unwrap();
}

/// The v0.3.6 adapter records `link` as the SHA-256 **string** from `link_inputs_hash()`.
/// Readiness must treat that string as a completed link; an object-shaped fixture would pass
/// while a real Setup disabled Play.
fn write_completed_install_with_string_link(root: &Path) -> &'static str {
    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    write_completed_install(root);
    std::fs::write(
        root.join("build").join("install-manifest.json"),
        format!(r#"{{"version":1,"lift":{{"main":"done"}},"link":"{SHA}"}}"#),
    )
    .unwrap();
    SHA
}

/// A ready, consented App with an injected backend. `backend_locked` keeps the fake across a
/// rescan instead of re-discovering the host runner.
fn app(root: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    services.backend = Some(Arc::new(FakeBackend { available: true }));
    services.backend_locked = true;
    App::new(services)
}

fn terminal(state: SetupRunState) -> SetupSnapshot {
    SetupSnapshot {
        running: false,
        state,
        steps: Vec::new(),
        overall: StepProgress { done: 1, total: 1 },
        log_tail: Vec::new(),
        error: None,
        log_path: PathBuf::from("/tmp/xc2-setup.log"),
        jobs: 1,
    }
}

// ---------------------------------------------------------------------------------------------
// Refresh must re-derive services, not just re-plan them.
// ---------------------------------------------------------------------------------------------

#[test]
fn setup_checklist_reports_the_same_completed_artifacts_as_play() {
    let root = temp("checklist-consistency");
    write_completed_install(&root);
    let app = app(&root);
    assert!(app.play_availability().enabled);

    // Lift, link and shaders must be observed from the same contracts Play uses. A completed
    // install whose checklist still says "not observed" is the contradiction this test guards.
    for id in ["lift", "link", "shaders"] {
        let step = app
            .setup_steps
            .iter()
            .find(|step| step.id == id)
            .unwrap_or_else(|| panic!("{id} step must be present"));
        assert!(
            step.state.is_observed(),
            "{id} is not observed while Play is enabled: {}",
            step.state.label()
        );
    }

    // A bare `build/lift` directory without the recorded manifest entry is not evidence.
    let bare = temp("checklist-bare-lift");
    std::fs::create_dir_all(bare.join("build/lift/main")).unwrap();
    std::fs::write(bare.join("build/lift/main/module_main.cpp"), "// lifted").unwrap();
    let services = GuiServices::headless(bare.clone());
    let evidence = launcher_gui::model::SetupEvidence::from_layout(
        &services.layout,
        launcher_gui::model::StepState::Pending,
        launcher_gui::model::StepState::Pending,
        launcher_gui::model::GameKind::Xc2,
    );
    assert!(!evidence.lift, "a directory alone is not a completed lift");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&bare);
}

#[test]
fn installed_translation_stays_observed_when_the_provider_is_unavailable() {
    let root = temp("translation-offline");
    let mut app = app(&root);
    app.translation =
        launcher_gui::model::TranslationView::unavailable("the release index could not be reached");
    app.translation.installed_on_disk = Some("V0.9.4".into());
    app.translation.selection = launcher_gui::model::TranslationSelection::LatestCompatible;
    app.refresh_setup();

    let step = app
        .setup_steps
        .iter()
        .find(|step| step.id == "translation")
        .expect("an installed translation keeps its step present");
    assert!(
        step.state.is_observed(),
        "the installed mod must not be blocked by a provider failure: {}",
        step.state.label()
    );
    assert!(
        step.state.label().contains("V0.9.4"),
        "{}",
        step.state.label()
    );
    assert!(
        app.overview().translation.contains("V0.9.4"),
        "Overview must keep reporting the installed mod: {}",
        app.overview().translation
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn xb3_installed_translation_is_observed_without_a_model() {
    let root = temp("translation-xb3");
    let mut app = app(&root);
    app.selected_game = launcher_gui::model::GameKind::Xc3;
    app.translation = launcher_gui::model::TranslationView::for_xb3(
        Some(launcher_gui::model::Xb3InstalledView {
            version: "V0.5.0".into(),
            release_tag: "v0.5.0".into(),
            enabled: true,
            required_language: "Japanese".into(),
        }),
        true,
    );
    app.refresh_setup();

    let step = app
        .setup_steps
        .iter()
        .find(|step| step.id == "translation")
        .expect("the XB3 translation step must be present");
    assert!(
        step.state.is_observed(),
        "XB3 has no XB2 model but its installed record is authoritative: {}",
        step.state.label()
    );
    assert!(
        step.state.label().contains("V0.5.0"),
        "{}",
        step.state.label()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn windows_zig_is_not_probed_for_the_native_linux_target() {
    let root = temp("native-link-applicability");
    let mut app = app(&root);
    // Proton/Windows keeps the real Windows Zig probe.
    assert!(app.native_link.applicable);

    app.selected_backend = BackendId::NativeLinux;
    app.refresh_setup();
    assert!(
        !app.native_link.applicable,
        "the native ELF target links with clang, not Windows Zig"
    );
    assert!(
        app.native_link.reason.is_none(),
        "an inapplicable adapter must not report MissingZig: {:?}",
        app.native_link.reason
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn refresh_rediscovers_a_completed_install_and_enables_play_without_restart() {
    let root = temp("refresh");
    let mut app = app(&root);
    // Nothing is installed yet: the cached decision is negative.
    assert!(!app.play_availability().enabled);
    assert!(app.readiness.play_reason().is_some());

    // Setup (or an external run) writes the artifacts after `App::new` cached its services.
    write_completed_install(&root);

    let _ = update(&mut app, Message::RefreshPreview);
    assert!(
        app.play_availability().enabled,
        "refresh must enable Play without a restart: {:?}",
        app.readiness.play_reason()
    );
    assert_eq!(app.readiness.check("executable").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("manifest").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("lift").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("prefill").map(|c| c.ok), Some(true));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_upstream_string_link_enables_play_exactly_like_the_object_shape() {
    let root = temp("string-link");
    write_completed_install_with_string_link(&root);
    let app = app(&root);
    assert_eq!(
        app.readiness.check("manifest").map(|check| check.ok),
        Some(true),
        "readiness must accept the SHA string the adapter writes: {:?}",
        app.readiness.play_reason()
    );
    assert!(
        app.play_availability().enabled,
        "{:?}",
        app.readiness.play_reason()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn repeated_refresh_is_stable_and_never_rewrites_the_manifest() {
    let root = temp("refresh-stable");
    write_completed_install_with_string_link(&root);
    let manifest = root.join("build").join("install-manifest.json");
    let before = std::fs::read(&manifest).unwrap();
    let mut app = app(&root);
    // The headless fixture starts without a discovered compatibility selection; one Refresh
    // settles that read-only discovery so the following presses prove stability, not startup.
    let _ = update(&mut app, Message::RefreshPreview);
    let expected = app.readiness.clone();

    for press in 0..5 {
        let _ = update(&mut app, Message::RefreshPreview);
        assert_eq!(app.readiness, expected, "Refresh {press} changed readiness");
        assert_eq!(
            std::fs::read(&manifest).unwrap(),
            before,
            "Refresh {press} rewrote the manifest"
        );
        assert!(
            app.play_availability().enabled,
            "Refresh {press}: {:?}",
            app.readiness.play_reason()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn startup_and_explicit_refresh_agree_on_the_same_readiness_checks() {
    let root = temp("startup-refresh");
    write_completed_install_with_string_link(&root);
    let mut app = app(&root);
    let startup = app.readiness.checks.clone();
    assert!(app.play_availability().enabled);
    let _ = update(&mut app, Message::RefreshPreview);
    assert_eq!(startup, app.readiness.checks);
    assert!(app.play_availability().enabled);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn restart_after_setup_reads_the_same_completion_from_files() {
    let root = temp("restart-string-link");
    write_completed_install_with_string_link(&root);
    // A brand-new App is the restart path: no cached Setup snapshot, only on-disk evidence.
    let app = app(&root);
    assert!(
        app.play_availability().enabled,
        "{:?}",
        app.readiness.play_reason()
    );
    assert_eq!(
        app.readiness.check("manifest").map(|check| check.ok),
        Some(true)
    );
    assert_eq!(
        app.readiness.check("rebuild").map(|check| check.ok),
        Some(true)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn complete_setup_without_a_verified_link_is_reported_as_not_ready() {
    let root = temp("complete-without-link");
    write_completed_install(&root);
    std::fs::write(
        root.join("build").join("install-manifest.json"),
        r#"{"version":1,"lift":{"main":"done"}}"#,
    )
    .unwrap();
    let mut app = app(&root);
    assert!(!app.play_availability().enabled);

    let _ = update(
        &mut app,
        Message::SetupFinished(terminal(SetupRunState::Complete)),
    );
    let status = app.status.as_ref().expect("a status message is set");
    assert_eq!(status.level, StatusLevel::Error, "{}", status.text);
    assert!(
        !status.text.contains("Setup completed"),
        "a Complete snapshot alone must not be reported as success: {}",
        status.text
    );
    assert!(
        status.text.contains("Install manifest"),
        "the failing check must be named: {}",
        status.text
    );
    assert!(!app.play_availability().enabled);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn setup_completion_enables_play_without_restart() {
    let root = temp("setup-done");
    let mut app = app(&root);
    assert!(!app.play_availability().enabled);

    write_completed_install(&root);
    let _ = update(
        &mut app,
        Message::SetupFinished(terminal(SetupRunState::Complete)),
    );

    assert!(
        app.play_availability().enabled,
        "Setup completion must recompute readiness: {:?}",
        app.readiness.play_reason()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recompile_completion_enables_play_without_restart() {
    let root = temp("recompile-done");
    let mut app = app(&root);
    assert!(!app.play_availability().enabled);

    write_completed_install(&root);
    let _ = update(&mut app, Message::RecompileComplete);

    assert!(
        app.play_availability().enabled,
        "Recompile completion must recompute readiness: {:?}",
        app.readiness.play_reason()
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------------------------
// One decision for every Play control and every tab.
// ---------------------------------------------------------------------------------------------

#[test]
fn tab_switching_preserves_the_same_play_decision() {
    let root = temp("tabs");
    write_completed_install(&root);
    let mut app = app(&root);
    assert!(app.play_availability().enabled);

    for tab in Tab::ALL {
        let _ = update(&mut app, Message::TabSelected(tab));
        if !app.tab_available(tab) {
            assert_ne!(app.tab, tab, "{} is not offered", tab.label());
            continue;
        }
        assert_eq!(app.tab, tab);
        assert!(
            app.play_availability().enabled,
            "{} changed the Play decision",
            tab.label()
        );
        let availability = app.play_availability();
        let actions = page_actions_with(tab, &availability);
        if let Some(launch) = actions.iter().find(|action| action.id == "play.launch") {
            assert!(launch.is_enabled(), "{} disabled play.launch", tab.label());
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn runtime_settings_save_does_not_disable_play() {
    let root = temp("settings-runtime");
    write_completed_install(&root);
    std::fs::write(
        root.join("launcher.json"),
        "{\n  \"keep\": \"me\",\n  \"jobs\": 1\n}\n",
    )
    .unwrap();
    let mut app = app(&root);
    assert!(app.play_availability().enabled);

    let _ = update(
        &mut app,
        Message::SettingChanged("config.jobs".into(), "6".into()),
    );
    let _ = update(&mut app, Message::SettingsSave);

    assert_eq!(
        app.status.as_ref().map(|status| status.level),
        Some(StatusLevel::Info)
    );
    assert!(
        app.play_availability().enabled,
        "a save that cannot require a rebuild must keep Play enabled: {:?}",
        app.readiness.play_reason()
    );
    // And the value really was written (the test is not passing by refusing the save).
    assert!(!app.settings.is_dirty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_rebuild_required_save_marks_readiness_stale_without_destroying_facts() {
    let root = temp("settings-stale");
    write_completed_install(&root);
    let mut app = app(&root);
    assert!(app.play_availability().enabled);

    app.mark_readiness_stale("a saved setting requires a rebuild");
    assert!(!app.play_availability().enabled);
    assert!(app.readiness.stale);
    // The other facts survive; only the rebuild check fails.
    assert_eq!(app.readiness.check("executable").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("rebuild").map(|c| c.ok), Some(false));

    // A genuine rescan clears the stale flag once the rebuild is complete.
    app.refresh_readiness();
    assert!(app.play_availability().enabled);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------------------------
// Terminal operations recompute readiness from the current artifacts.
// ---------------------------------------------------------------------------------------------

#[test]
fn cancelled_setup_recomputes_readiness_from_the_current_artifacts() {
    let root = temp("cancel");
    write_completed_install(&root);
    let mut app = app(&root);
    assert!(app.play_availability().enabled);

    // A half-written tree would fail the probe...
    std::fs::remove_file(root.join("xc2_boot.exe")).unwrap();
    app.refresh_readiness();
    assert!(!app.play_availability().enabled);

    // ...and cancelling reports that same current evidence instead of restoring a stale answer.
    let _ = update(
        &mut app,
        Message::SetupFinished(terminal(SetupRunState::Cancelled)),
    );
    assert!(
        !app.play_availability().enabled,
        "cancel must not expose a tree whose executable is gone"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn failed_setup_recomputes_readiness_and_reports_the_error() {
    let root = temp("failed");
    write_completed_install(&root);
    let mut app = app(&root);
    assert!(app.play_availability().enabled);

    std::fs::remove_file(root.join("xc2_boot.exe")).unwrap();
    app.refresh_readiness();
    assert!(!app.play_availability().enabled);

    let mut snapshot = terminal(SetupRunState::Failed);
    snapshot.error = Some("link step failed".into());
    let _ = update(&mut app, Message::SetupFinished(snapshot));

    assert!(
        !app.play_availability().enabled,
        "failure must leave the current evidence, not a stale ready answer"
    );
    assert!(app
        .status
        .as_ref()
        .is_some_and(|status| status.level == StatusLevel::Error));
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------------------------
// Mutual exclusion and the Overview landing page.
// ---------------------------------------------------------------------------------------------

#[test]
fn setup_recompile_and_play_cannot_own_the_same_installation() {
    assert_eq!(owner_conflict(None, "Setup"), None);
    let reason = owner_conflict(Some("the game"), "Setup").unwrap();
    assert!(reason.contains("the game"));
    assert!(reason.contains("Setup"));

    let root = temp("overlap");
    let mut app = app(&root);

    // Setup has no source yet, so it refuses and starts no worker.
    let _ = update(&mut app, Message::SetupStart);
    assert!(app.setup_session.is_none());
    assert_eq!(
        app.status.as_ref().map(|status| status.level),
        Some(StatusLevel::Error)
    );

    // Play is not ready, so it refuses and starts no process.
    let _ = update(&mut app, Message::PlayStart);
    assert!(app.play_session.is_none());
    assert_eq!(
        app.status.as_ref().map(|status| status.level),
        Some(StatusLevel::Error)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_ready_installation_lands_on_overview_with_a_cached_summary() {
    let root = temp("overview");
    write_completed_install(&root);
    let app = app(&root);

    assert_eq!(app.tab, Tab::Overview);
    let overview = app.overview();
    assert_eq!(overview.install_root, root);
    assert!(overview.title.contains("Xenoblade"), "{}", overview.title);
    assert!(
        !overview.title.contains("Chronicles"),
        "the user-facing game title is 'Xenoblade': {}",
        overview.title
    );
    assert!(overview.readiness.play_enabled());
    assert_eq!(overview.ready_line(), "Ready to play.");
    assert!(overview.backend.contains("proton"), "{}", overview.backend);
    // The summary is cached state, not a filesystem probe: reading it twice is identical.
    assert_eq!(overview, app.overview());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_restored_config_lands_on_overview_after_async_validation() {
    let root = temp("restart");
    write_completed_install(&root);
    let config_path = root.join("launcher-config.json");
    let mut config = LauncherConfig::default();
    config.select(&root, GAME_XC2, "XC2", 0);
    config.save(&config_path).unwrap();

    // A fresh process reads the remembered root and validates it off the UI thread.
    let mut services = GuiServices::detect_with_config(config_path);
    assert!(matches!(
        services.install_state,
        InstallState::Locating { .. }
    ));
    services.backend = Some(Arc::new(FakeBackend { available: true }));
    services.backend_locked = true;
    let mut app = App::new(services);
    assert!(app.onboarding_visible());

    let _ = update(
        &mut app,
        Message::InstallRootValidated {
            path: root.clone(),
            state: InstallState::Ready(root.clone()),
        },
    );

    assert_eq!(
        app.tab,
        Tab::Overview,
        "a restored install lands on Overview, not Setup"
    );
    assert!(
        app.play_availability().enabled,
        "restart must recompute readiness: {:?}",
        app.readiness.play_reason()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn unknown_readiness_is_explicit_and_never_claims_to_be_playable() {
    let readiness = InstallationReadiness::unknown("not scanned yet");
    assert!(!readiness.play_enabled());
    assert!(!readiness.stale);
    let reason = readiness.play_reason().unwrap();
    assert!(reason.contains("not scanned yet"));
    assert!(readiness.summary().contains("needs attention"));
}
