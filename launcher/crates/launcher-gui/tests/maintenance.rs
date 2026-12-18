// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct maintenance actions and the restored installation input.
//!
//! Every fixture is a synthetic tree under the process temporary directory. No worker, command,
//! socket or real installation is touched; the injected headless services only stat the fixture.
//!
//! The tests cover the three decisions the UI depends on:
//!
//! * a validated install restores its own ExeFS/RomFS input, so Setup and maintenance do not ask
//!   the player to import the game again;
//! * a partial or absent install still requires an explicit choice, and a maintenance action moves
//!   to Setup instead of starting a run that cannot ingest;
//! * a failed readiness check maps to exactly one direct action, with the shader/relink/resume
//!   scope that the orchestrator already implements.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::BackendId;
use launcher_core::game::GameKind;
use launcher_core::setup::prepare_signature::{invalidate, write_failure, write_signature};
use launcher_core::setup::{BootstrapSource, InstallInputState, MaintenanceScope};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{InstallState, InstallationReadiness, ReadinessCheck, StatusLevel};
use launcher_gui::nav::Tab;
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-maintenance-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The exact ingest evidence the shared validation reads for this profile.
fn write_input(root: &Path, game: GameKind) {
    let profile = game.profile();
    for module in profile.modules {
        write(&root.join("exefs").join(module), b"module");
    }
    write(
        &root.join("romfs").join(profile.romfs_archive.unwrap()),
        b"archive",
    );
}

fn app_for(root: &Path, game: GameKind) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    services.selected_game = game;
    App::new(services)
}

#[test]
fn a_validated_install_restores_its_input_for_both_games() {
    for game in [GameKind::Xc2, GameKind::Xc3] {
        let root = temp("valid");
        write_input(&root, game);
        let app = app_for(&root, game);

        assert!(
            matches!(app.install_input, InstallInputState::ValidImported(_)),
            "{game}: {:?}",
            app.install_input
        );
        let availability = app.setup_availability();
        assert!(availability.enabled, "{game}: {:?}", availability.reason);
        // Restoration is derived from the installation, not from a remembered import consent.
        assert!(!app.import_accepted, "{game}");
    }
}

#[test]
fn a_partial_install_needs_attention_and_maintenance_does_not_start_a_run() {
    let root = temp("partial");
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::create_dir_all(root.join("exefs")).unwrap();
    let mut app = app_for(&root, GameKind::Xc3);

    assert!(
        matches!(app.install_input, InstallInputState::NeedsAttention(_)),
        "{:?}",
        app.install_input
    );
    let _ = update(
        &mut app,
        Message::MaintenanceStart(MaintenanceScope::ShaderCache),
    );
    assert!(
        app.setup_session.is_none(),
        "no run may start without input"
    );
    assert_eq!(app.tab, Tab::Setup);
    assert_eq!(
        app.status.as_ref().map(|status| status.level),
        Some(StatusLevel::Error)
    );
}

#[test]
fn an_absent_install_needs_input_and_maintenance_does_not_start_a_run() {
    let root = temp("absent");
    let mut app = app_for(&root, GameKind::Xc2);

    assert_eq!(app.install_input, InstallInputState::NewNeedsInput);
    assert!(!app.setup_availability().enabled);
    let _ = update(&mut app, Message::MaintenanceStart(MaintenanceScope::Game));
    assert!(app.setup_session.is_none());
    assert_eq!(app.tab, Tab::Setup);
    assert_eq!(
        app.status.as_ref().map(|status| status.level),
        Some(StatusLevel::Error)
    );
}

/// A native XB2 installation whose shader preparation was complete at Setup: the translated
/// cache, the pipeline records and the signed preparation marker all agree.
fn native_install_prepared(root: &Path) {
    let exe = root.join("xc2_boot");
    write(&exe, b"\x7fELFfixture");
    write(&root.join("romfs/bf2.ard"), b"archive");
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        write(
            &root
                .join("build/lift")
                .join(module)
                .join(format!("module_{module}.cpp")),
            b"// lifted",
        );
    }
    let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    // The native link consumes these lifted modules, so the recorded lift must describe the
    // patched ExeFS this fixture links.
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        write(&root.join("build/exefs-patched").join(module), b"module");
    }
    write(
        &root.join("build/exefs-patched/m3_state.json"),
        br#"{"active":true}"#,
    );
    let lift = launcher_core::setup::native_build::native_lift(root)
        .expect("the fixture lift inputs are complete");
    let manifest = format!(
        r#"{{"lift":{},"link":"{sha}"}}"#,
        serde_json::to_string(&lift).unwrap()
    );
    write(
        &root.join("build/install-manifest.json"),
        manifest.as_bytes(),
    );
    // The native manifest must name the executable on disk; a link entry alone would leave an
    // unverified replacement executable playable.
    let fingerprint = launcher_core::setup::native_artifacts::file_fingerprint(&exe);
    let (size, artifact_sha) = fingerprint.split_once(':').unwrap();
    write(
        &root.join("build/native/install-manifest.json"),
        format!(
            r#"{{"version":1,"lift":{{"main":"h"}},"link":"{sha}","artifact":{{"size":{size},"sha256":"{artifact_sha}"}}}}"#
        )
        .as_bytes(),
    );
    write(&root.join("shader_cache/spirv/aaaa.spv"), b"spv");
    write(
        &root.join("shader_cache/spirv/results.tsv"),
        b"hash\tstage\naaaa\tfragment\n",
    );
    write(&root.join("build/prefilled"), b"0 collected");
    write(&root.join("nxrt.ini"), b"[nvn]\nprepare_cache = 1\n");
    write(&root.join("shader_cache/programs.bin"), b"MPRPRG01-setup");
    write(
        &root.join("work/native/pipeline_keys.bin"),
        b"NXPKEYS2-setup",
    );
    write(&root.join("work/native/pipeline_cache.bin"), b"cache");

    let before = "key: scheme=4 programs=2 rasters=2 keys=0123456789abcdef keyrecords=7 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 2\nprepared: 2\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n";
    write(&root.join("shader_cache/prepare.state"), before.as_bytes());
    write_signature(GameKind::Xc2, root, &exe).expect("the fixture preparation is complete");
}

/// The same installation after a Play session prepared more programs and a new key set on the
/// same GPU, driver and pipeline-cache identity.
fn grow_after_play(root: &Path) {
    let after = "key: scheme=4 programs=5 rasters=2 keys=ffffffffffffffff keyrecords=9 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 5\nprepared: 5\nmissing: 0\nfailed: 0\nseconds: 0.2\ncomplete: 1\n";
    write(&root.join("shader_cache/prepare.state"), after.as_bytes());
    write(&root.join("shader_cache/programs.bin"), b"MPRPRG01-play");
    write(
        &root.join("work/native/pipeline_keys.bin"),
        b"NXPKEYS2-play",
    );
}

fn native_app(root: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    services.selected_game = GameKind::Xc2;
    services.preferred_backend = BackendId::NativeLinux;
    App::new(services)
}

#[test]
fn shader_growth_after_a_play_session_keeps_play_enabled() {
    let root = temp("post-play");
    native_install_prepared(&root);
    let short = |root: &Path| {
        (
            launcher_core::setup::archive_shaders::native_shaders_complete(root),
            launcher_core::setup::archive_shaders::native_shaders_playable(root),
        )
    };
    assert_eq!(
        short(&root),
        (true, true),
        "a prepared install is complete here"
    );

    grow_after_play(&root);

    // The strict Setup gate stays closed, so a resume drains the new programs and keys, while
    // Play stays enabled: the runtime prepares only the new entries during the next launch.
    assert_eq!(short(&root), (false, true));

    let app = native_app(&root);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    let prefill = app.readiness.check("prefill").expect("a prefill check");
    assert!(prefill.ok, "{}", prefill.detail);
    assert!(prefill.detail.contains("on demand"), "{}", prefill.detail);
    assert!(
        app.play_availability().enabled,
        "{:?}",
        app.play_availability().reason
    );
    // Nothing here asks for a maintenance run: the runtime prepares the new entries itself.
    assert!(app.maintenance_action().is_none());
}

#[test]
fn a_failed_optional_prewarm_keeps_play_enabled_and_reports_pending() {
    let root = temp("prewarm-pending");
    native_install_prepared(&root);
    let exe = root.join("xc2_boot");
    // A crashed or timed-out prewarm leaves no current marker. The launcher records the attempt
    // instead of turning a playable translation into a permanent Setup blocker.
    invalidate(&root).expect("the fixture marker can be discarded");
    write_failure(
        GameKind::Xc2,
        &root,
        &exe,
        "the optional prewarm exited -11",
    )
    .expect("the failed attempt is recorded");

    let app = native_app(&root);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    let prefill = app.readiness.check("prefill").expect("a prefill check");
    assert!(prefill.ok, "{}", prefill.detail);
    assert!(
        prefill
            .detail
            .contains("optional pipeline prewarm has not finished"),
        "{}",
        prefill.detail
    );
    assert!(
        app.play_availability().enabled,
        "{:?}",
        app.play_availability().reason
    );
    // Play is allowed, so no maintenance action is forced here; the runtime retries the same
    // prewarm on launch.
    assert!(app.maintenance_action().is_none());
}

#[test]
fn an_interrupted_lift_after_the_link_is_not_reported_ready() {
    let root = temp("stale-lift");
    native_install_prepared(&root);
    let app = native_app(&root);
    assert_eq!(
        app.readiness.check("lift").map(|check| check.ok),
        Some(true),
        "{:?}",
        app.readiness.play_reason()
    );

    // A re-lift changed the patched ExeFS and stopped before the native link rewrote its manifest.
    // The lifted C++ and the previous executable are still on disk, but neither describes the
    // current inputs, so both the checklist and Play must stop reporting the lift as ready.
    write(&root.join("build/exefs-patched/main"), b"re-lifted");

    let app = native_app(&root);
    let lift = app.readiness.check("lift").expect("a lift check");
    assert!(!lift.ok, "{}", lift.detail);
    assert!(!app.play_availability().enabled);
    let step = app
        .setup_steps
        .iter()
        .find(|step| step.id == "lift")
        .expect("a lift step");
    assert!(
        !step.state.is_observed(),
        "the checklist still reports the stale lift: {}",
        step.state.label()
    );
}

#[test]
fn a_changed_executable_still_requires_preparation() {
    let root = temp("changed-exe");
    native_install_prepared(&root);
    grow_after_play(&root);
    let exe = root.join("xc2_boot");
    let mut bytes = std::fs::read(&exe).unwrap();
    // Keep the `0x7fELF` magic so the backend capability still passes; the content still differs.
    bytes[8] ^= 0xff;
    write(&exe, &bytes);
    // The link writer would bind the new executable. The preparation signature still remembers
    // the previous bytes, so only the shader preparation is stale here.
    let fingerprint = launcher_core::setup::native_artifacts::file_fingerprint(&exe);
    let (size, artifact_sha) = fingerprint.split_once(':').unwrap();
    write(
        &root.join("build/native/install-manifest.json"),
        format!(
            r#"{{"version":1,"lift":{{"main":"h"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{size},"sha256":"{artifact_sha}"}}}}"#
        )
        .as_bytes(),
    );

    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.clone());
    services.selected_game = GameKind::Xc2;
    services.preferred_backend = BackendId::NativeLinux;
    let app = App::new(services);

    let prefill = app.readiness.check("prefill").expect("a prefill check");
    assert!(!prefill.ok, "{}", prefill.detail);
    assert!(prefill.detail.contains("executable"), "{}", prefill.detail);
    assert!(!app.play_availability().enabled);
    let action = app
        .maintenance_action()
        .expect("a stale preparation is repairable");
    assert_eq!(action.scope, MaintenanceScope::ShaderCache);
}

#[test]
fn the_maintenance_force_reaches_the_setup_options() {
    let root = temp("force-options");
    write_input(&root, GameKind::Xc3);
    let mut app = app_for(&root, GameKind::Xc3);
    app.maintenance_force = vec!["shaders"];
    let options = app.setup_run_options(false, BootstrapSource::None);
    assert_eq!(options.force, ["shaders"]);
    assert!(
        options.resume,
        "a maintenance run resumes from the completed artifacts"
    );
}

#[test]
fn a_failed_check_maps_to_its_direct_action() {
    let readiness = |id: &'static str, detail: &str| {
        InstallationReadiness::evaluate(
            vec![ReadinessCheck::failed(id, "check", detail)],
            None,
            None,
            None,
            false,
        )
    };

    let shader = readiness("prefill", "the translated shader cache is incomplete")
        .maintenance()
        .expect("shader failure has a direct action");
    assert_eq!(shader.scope, MaintenanceScope::ShaderCache);
    assert_eq!(shader.label, "Rebuild Shader Cache");
    assert!(shader.detail.contains("Discards the translated shaders"));

    let game = readiness("rebuild", "mods are pending a rebuild")
        .maintenance()
        .expect("pending relink has a direct action");
    assert_eq!(game.scope, MaintenanceScope::Game);
    assert_eq!(game.label, "Rebuild Game");
    assert!(game.detail.contains("shader cache is kept"));

    let resume = readiness("executable", "xc2_boot was not found")
        .maintenance()
        .expect("a missing link artifact resumes Setup");
    assert_eq!(resume.scope, MaintenanceScope::Resume);
    assert_eq!(resume.label, "Resume Setup");

    for id in ["consent", "game", "backend", "install"] {
        assert!(
            readiness(id, "not available").maintenance().is_none(),
            "{id}"
        );
    }

    // When several checks fail, one run fixes the most upstream work: the relink runs before a
    // shader-only rebuild, and a missing executable (resume) outranks both.
    let both = InstallationReadiness::evaluate(
        vec![
            ReadinessCheck::failed("prefill", "shader prefill", "incomplete"),
            ReadinessCheck::failed("rebuild", "mod rebuild", "mods are pending a rebuild"),
        ],
        None,
        None,
        None,
        false,
    );
    assert_eq!(
        both.maintenance().map(|action| action.scope),
        Some(MaintenanceScope::Game)
    );
    let missing = InstallationReadiness::evaluate(
        vec![
            ReadinessCheck::failed("prefill", "shader prefill", "incomplete"),
            ReadinessCheck::failed("executable", "game executable", "xc2_boot was not found"),
        ],
        None,
        None,
        None,
        false,
    );
    assert_eq!(
        missing.maintenance().map(|action| action.scope),
        Some(MaintenanceScope::Resume)
    );
}
