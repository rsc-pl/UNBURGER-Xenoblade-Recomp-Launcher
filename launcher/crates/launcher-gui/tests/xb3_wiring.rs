// SPDX-License-Identifier: GPL-3.0-or-later
//! XB3 GUI wiring: Setup dispatch, translation view, backend selection and Play gating.
//!
//! Every fixture is a synthetic tree under `/tmp`; no worker is started, no socket is opened and
//! no process is spawned. `Xb3NativeBackend` is exercised through `capability`/`plan`, which only
//! read the fixture and never execute anything.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::{BackendId, ExecutionBackend, InstallKind};
use launcher_core::config::install_config::LauncherConfig;
use launcher_core::game::GameKind;
use launcher_core::setup::xb3;
use launcher_core::setup::{SetupRunState, SetupSnapshot, StepProgress};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{InstallState, SetupAvailability, TranslationSelection};
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-xb3-wiring-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// A `main` NSO0 header whose Build ID identifies XB3 (the launcher reads exactly this).
fn write_main(root: &Path, relative: &str) {
    const BUILD_ID: &str = "D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1";
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut header = [0u8; 0x60];
    header[..4].copy_from_slice(b"NSO0");
    for index in 0..20 {
        let hi = (BUILD_ID.as_bytes()[index * 2] as char)
            .to_digit(16)
            .unwrap() as u8;
        let lo = (BUILD_ID.as_bytes()[index * 2 + 1] as char)
            .to_digit(16)
            .unwrap() as u8;
        header[0x40 + index] = (hi << 4) | lo;
    }
    std::fs::write(path, header).unwrap();
}

/// A whole, ready XB3 install: Switch 2 dump, IPS staging, lift, `xc3_boot`, the native manifest,
/// translated shaders and the `nxrt.ini` the boot reads. Nothing is invented: every file here is
/// one of the artifacts the real install carries.
fn write_ready_xb3(root: &Path) {
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        write_main(root, &format!("exefs/{module}"));
    }
    let romfs = root.join("romfs");
    std::fs::create_dir_all(&romfs).unwrap();
    std::fs::write(romfs.join("bf3.ard"), b"bf3").unwrap();

    let patched = root.join("build").join("exefs-patched");
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join(module), format!("patched-{module}")).unwrap();
        let lift = root.join("build").join("lift").join(module);
        std::fs::create_dir_all(&lift).unwrap();
        std::fs::write(lift.join(format!("module_{module}.cpp")), b"// lifted").unwrap();
    }
    std::fs::write(patched.join("m3_state.json"), b"{}").unwrap();
    // The recorded lift must describe the current patched ExeFS and sites, not just exist.
    std::fs::create_dir_all(root.join("app").join("xc3").join("sites")).unwrap();
    std::fs::write(
        root.join("app")
            .join("xc3")
            .join("sites")
            .join("sites-main.txt"),
        b"main-sites",
    )
    .unwrap();
    let lift = launcher_core::setup::xb3::xb3_native_lift(root)
        .expect("the fixture XB3 lift inputs are complete");
    std::fs::write(
        root.join("build").join("lift-state.json"),
        serde_json::to_vec(&lift).unwrap(),
    )
    .unwrap();

    std::fs::write(root.join("xc3_boot"), b"\x7fELF\x02\x01\x01\x00native").unwrap();
    std::fs::create_dir_all(root.join("build/native")).unwrap();
    // The manifest must name the executable on disk, or readiness treats the link as unverified.
    let fingerprint =
        launcher_core::setup::native_artifacts::file_fingerprint(&root.join("xc3_boot"));
    let (size, artifact_sha) = fingerprint.split_once(':').unwrap();
    std::fs::write(
        root.join("build/native/install-manifest.json"),
        format!(
            r#"{{"version":1,"target":"xc3ns2","lift":{{"main":"done"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{size},"sha256":"{artifact_sha}"}}}}"#
        ),
    )
    .unwrap();

    let spirv = root.join("shader_cache").join("spirv");
    std::fs::create_dir_all(&spirv).unwrap();
    std::fs::write(spirv.join("prefill.spv"), b"spirv").unwrap();
    std::fs::write(spirv.join("results.tsv"), b"hash\tresources\nprefill\t\n").unwrap();
    std::fs::create_dir_all(root.join("build")).unwrap();
    std::fs::write(root.join("build/prefilled"), b"discovery done\n").unwrap();
    std::fs::write(
        root.join("shader_cache").join("prepare.state"),
        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\ncomplete: 1\n",
    )
    .unwrap();
    launcher_core::setup::prepare_signature::write_signature(
        launcher_core::game::GameKind::Xc3,
        root,
        &root.join("xc3_boot"),
    )
    .unwrap();

    std::fs::write(root.join("nxrt.ini"), b"[fs]\nmods = true\n").unwrap();
    for dir in ["mods", "save", "voice_subtitles"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
}

fn config_with(records: &[(&str, &Path)]) -> LauncherConfig {
    let mut config = LauncherConfig::default();
    for (game, root) in records {
        config.select(root, game, "", 1);
    }
    config
}

fn app_at(root: &Path, config: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    services.launcher_config_path = config.to_path_buf();
    let mut app = App::new(services);
    // Select the profile explicitly: the fixture config names XB3, but `headless` starts on XB2.
    let _ = update(&mut app, Message::GameSelected(GameKind::Xc3));
    app
}

#[test]
fn xb3_dispatch_uses_the_native_target_and_its_own_executable() {
    let root = temp("dispatch");
    let config = root.join("launcher.json");
    config_with(&[("xb3", &root)]).save(&config).unwrap();
    let app = app_at(&root, &config);

    assert_eq!(app.selected_game, GameKind::Xc3);
    let dispatch = app.setup_dispatch();
    assert_eq!(
        dispatch.backend,
        BackendId::NativeLinux,
        "XB3 has no Windows/Zig target"
    );
    assert!(
        dispatch.build_target.contains("xc3_boot"),
        "{}",
        dispatch.build_target
    );
    assert!(!dispatch.proton_section_visible);
    assert!(
        dispatch.program.ends_with("xc3_boot"),
        "{}",
        dispatch.program.display()
    );
}

#[test]
fn xb3_setup_is_enabled_and_names_no_borrowed_adapter() {
    let ready = SetupAvailability::for_game(GameKind::Xc3, true, false, true, false, false);
    assert!(ready.enabled, "{:?}", ready.reason);

    // The consent guard is shared; the reason names the root, not another title's runtime.
    let no_root = SetupAvailability::for_game(GameKind::Xc3, false, false, true, false, false);
    assert!(!no_root.enabled);
    let reason = no_root.reason.unwrap_or_default();
    assert!(
        reason.contains("Choose an installation folder before starting Setup"),
        "{reason}"
    );
    assert!(
        reason.contains("explicitly chosen install root"),
        "{reason}"
    );
    assert!(!reason.contains("unavailable"), "{reason}");
}

#[test]
fn xb3_translation_view_reports_the_wired_provider_and_its_selection() {
    let xb2 = temp("translation-xb2");
    let xb3 = temp("translation-xb3");
    let config = xb2.join("launcher.json");
    config_with(&[("xb2", &xb2), ("xb3", &xb3)])
        .save(&config)
        .unwrap();
    let mut app = app_at(&xb2, &config);

    assert_eq!(app.selected_game, GameKind::Xc3);
    assert!(app.translation.xb3_wired, "the XB3 provider is wired");
    assert!(app.translation.model.is_none(), "XB3 has no XB2 UI model");
    assert!(app.translation.unavailable.is_none());
    assert!(app.translation.selection.uses_translation());

    // The recorded release and a local archive are both real selectable choices.
    let _ = update(
        &mut app,
        Message::TranslationSelected(TranslationSelection::Release("v0.5.0".into())),
    );
    assert_eq!(
        app.translation.selection,
        TranslationSelection::Release("v0.5.0".into())
    );

    let archive = xb2.join("Xenoblade-3-Unburger-Switch2-0.5.0.zip");
    let _ = update(&mut app, Message::LocalArchivePicked(Some(archive.clone())));
    assert!(matches!(
        app.translation.selection,
        TranslationSelection::LocalArchive(ref path) if path == &archive
    ));
    // Selecting UNBURGER records the required Japanese slot, exactly like XB2; the ExeFS and
    // RomFS are never touched by a selection.
    let ini = std::fs::read_to_string(xb3.join("nxrt.ini")).unwrap_or_default();
    assert!(
        ini.to_ascii_lowercase().contains("japanese"),
        "the Japanese slot is recorded: {ini}"
    );
    assert!(
        !xb3.join("build").join("exefs-patched").exists(),
        "selecting UNBURGER never creates the patched ExeFS; only Setup does"
    );

    // The official voice pack is the XB2 pack: XB3 Setup must not run that stage.
    assert!(
        !app.setup_voice_enabled(),
        "XB3 must not run the XB2 voice-subtitle stage"
    );
    assert!(
        !xb3.join("voice_subtitles").exists(),
        "no voice pack is written into an XB3 root"
    );
    let summary = app.setup_summary_lines().join("\n");
    assert!(!summary.contains("Voice subtitles"), "{summary}");
    assert!(
        summary.contains("XB2 voice pack is never installed"),
        "{summary}"
    );
}

#[test]
fn xb3_cannot_select_the_windows_backend_and_reports_it() {
    let root = temp("backend");
    let config = root.join("launcher.json");
    config_with(&[("xb3", &root)]).save(&config).unwrap();
    let mut app = app_at(&root, &config);
    assert_eq!(app.selected_backend, BackendId::NativeLinux);

    let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
    assert_eq!(
        app.selected_backend,
        BackendId::NativeLinux,
        "proton is not an XB3 target"
    );
    let status = app.status.expect("a refusal status");
    assert!(
        status.text.contains("no Windows/Zig link"),
        "{}",
        status.text
    );
}

#[test]
fn xb3_play_is_gated_on_the_real_native_artifacts() {
    let root = temp("play-missing");
    let config = root.join("launcher.json");
    config_with(&[("xb3", &root)]).save(&config).unwrap();
    let app = app_at(&root, &config);

    // The profile is wired, so Play is refused by readiness, not by a blanket "no runtime".
    let play = app.play_availability();
    assert!(!play.enabled);
    let reason = play.reason.unwrap_or_default();
    assert!(reason.contains("xc3_boot"), "{reason}");
    assert!(!reason.contains("unavailable"), "{reason}");
    assert!(!reason.contains("no game process"), "{reason}");
}

#[test]
fn xb3_backend_plans_the_measured_boot_contract() {
    let root = temp("boot-plan");
    write_ready_xb3(&root);
    assert!(xb3::xb3_native_ready(&root));
    assert!(xb3::xb3_lift_complete(&root));

    let layout = launcher_core::storage::StorageLayout::native_package_for(GameKind::Xc3, &root);
    let target = layout.launch_target(InstallKind::Package);
    assert!(target.executable.ends_with("xc3_boot"));

    let backend = launcher_core::backend::xb3_native::Xb3NativeBackend::new();
    let capability = backend.capability(&target);
    assert!(capability.available, "{:?}", capability.reason);

    let plan = backend
        .plan(&target, &launcher_core::backend::LaunchRequest::default())
        .expect("the ready fixture must plan");
    assert_eq!(plan.backend, BackendId::NativeLinux);
    assert!(plan.program.ends_with("xc3_boot"), "{}", plan.program);
    assert_eq!(plan.cwd, root);
    // The absolute patched ExeFS and the retail launch set are the measured boot contract.
    let exefs_arg = plan.args.iter().position(|arg| arg == "--exefs").unwrap();
    assert_eq!(
        plan.args[exefs_arg + 1],
        root.join("build")
            .join("exefs-patched")
            .display()
            .to_string()
    );
    assert_eq!(
        plan.env.get("XC2_301_BOOTPARAM").map(String::as_str),
        Some("1")
    );
    assert_eq!(plan.env.get("XC2_301_VAMM").map(String::as_str), Some("1"));
    // The no-flip front face the reference render requires; the compiled default (1) culls XB3's
    // one-sided rock/terrain layer.
    assert_eq!(
        plan.env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
        Some("2")
    );
    assert_eq!(
        plan.env.get("NXRT_SYSTEM_LANGUAGE").map(String::as_str),
        Some("Japanese")
    );
    assert_eq!(
        plan.env.get("NXRT_FS_ROMFS").map(String::as_str),
        Some(root.join("romfs").display().to_string().as_str())
    );
    assert!(!plan
        .env
        .keys()
        .any(|key| launcher_core::backend::native_linux::is_proton_only_variable(key)));
}

#[test]
fn a_ready_xb3_install_reads_the_backend_capability_not_the_legacy_zig_probe() {
    let root = temp("compat-ready");
    write_ready_xb3(&root);
    assert!(xb3::xb3_native_ready(&root));

    // The old Compatibility card called `native_link_view`, which probes a native Zig and the
    // Windows `install-manifest.json` lift. A completed XB3 install has neither, so the card
    // reported `ManifestMismatch` even though `xc3_boot` was ready.
    let legacy =
        launcher_gui::model::native_link_view(true, &root, Some(&root.join("xc3_boot")), false);
    assert!(!legacy.available, "{legacy:?}");
    assert!(
        legacy
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("ManifestMismatch"),
        "{:?}",
        legacy.reason
    );

    // The Compatibility page now reads the same backend capability and readiness checks as
    // Play and Setup; both accept the install.
    let config = root.join("launcher.json");
    config_with(&[("xb3", &root)]).save(&config).unwrap();
    let app = app_at(&root, &config);
    let capability = app.backend.capability.as_ref().expect("backend capability");
    assert!(capability.available, "{:?}", capability.reason);
    assert_eq!(capability.backend, BackendId::NativeLinux);
    let failed: Vec<&str> = app
        .readiness
        .checks
        .iter()
        .filter(|check| !check.ok)
        .map(|check| check.id)
        .collect();
    assert!(
        failed.is_empty(),
        "the ready fixture must pass every readiness check: {failed:?} ({:?})",
        app.readiness.play_reason()
    );
}

#[test]
fn xb3_backend_refuses_an_install_without_a_completed_link() {
    let root = temp("boot-missing");
    let layout = launcher_core::storage::StorageLayout::native_package_for(GameKind::Xc3, &root);
    let target = layout.launch_target(InstallKind::Package);
    let backend = launcher_core::backend::xb3_native::Xb3NativeBackend::new();
    let capability = backend.capability(&target);
    assert!(!capability.available);
    let reason = capability.reason.unwrap_or_default();
    assert!(reason.contains("xc3_boot"), "{reason}");
    assert!(backend
        .plan(&target, &launcher_core::backend::LaunchRequest::default())
        .is_err());
}

#[test]
fn xb3_summary_is_its_own_plan_and_never_the_xb2_one() {
    let root = temp("summary");
    let config = root.join("launcher.json");
    config_with(&[("xb3", &root)]).save(&config).unwrap();
    let app = app_at(&root, &config);

    let lines = app.setup_summary_lines().join("\n");
    assert!(lines.contains("xc3_boot"), "{lines}");
    assert!(!lines.contains("xc2_boot"), "{lines}");
    assert!(!lines.contains("unavailable"), "{lines}");
    assert!(
        lines.contains("IPS-patched before the native link"),
        "{lines}"
    );
    assert!(!lines.contains("Voice subtitles"), "{lines}");
    assert!(
        lines.contains("XB2 voice pack is never installed"),
        "{lines}"
    );
    assert!(!lines.contains("Proton:"), "{lines}");
}

#[test]
fn xb3_and_xb2_readiness_are_computed_from_their_own_layout() {
    let xb2 = temp("readiness-xb2");
    let xb3 = temp("readiness-xb3");
    write_ready_xb3(&xb3);
    let config = xb2.join("launcher.json");
    config_with(&[("xb2", &xb2), ("xb3", &xb3)])
        .save(&config)
        .unwrap();

    let app = app_at(&xb2, &config);
    // XB3's ready tree satisfies every XB3-native check; the XB2 layout was never consulted.
    let failed = app.readiness.failed().map(|check| check.id);
    assert!(
        failed.is_none() || failed == Some("consent"),
        "unexpected failed check: {failed:?}"
    );
    let lift = app.readiness.check("lift").expect("a lift check");
    assert!(lift.ok, "{}", lift.detail);
    let manifest = app.readiness.check("manifest").expect("a manifest check");
    assert!(manifest.ok, "{}", manifest.detail);
    assert!(manifest
        .detail
        .contains("build/native/install-manifest.json"));
}
/// Acceptance: a completed XB3 Setup must enable Play.
///
/// The XB3 native link reads `build/exefs-patched/m3_state.json` directly and never stages
/// `build/m3_pending.json`. Before the shared finalise seeded the applied document from that
/// state, the mods snapshot compared a non-empty `desired` with an empty `applied` forever, and
/// `SetupFinished(Complete)` left Play disabled with "mods are pending a rebuild". The fixture
/// reproduces the real sequence: the patcher's state document exists, `m3_applied.json` does not,
/// one mod is enabled, then the verified-link finalise runs and the terminal snapshot arrives.
#[test]
fn completed_xb3_setup_seeds_the_applied_state_and_enables_play() {
    let root = temp("setup-finished-play");
    write_ready_xb3(&root);

    // One enabled UNBURGER IPS targeting the fixture `main` Build ID (`write_main` writes the
    // first 20 bytes and leaves the rest zero, the same 64-hex module ID an NSO0 header yields).
    let patch_dir = root.join("mods").join("UNBURGER").join("exefs");
    std::fs::create_dir_all(&patch_dir).unwrap();
    std::fs::write(
        patch_dir.join("D93B70BCB9347C11C815F29B6F18BDA0C4ACBEF1.ips"),
        b"PATCH\x00\x10\x00\x00\x02\xaa\xbbEOF",
    )
    .unwrap();
    std::fs::write(
        root.join("nxrt.ini"),
        b"[fs]\nmods = true\n\n[mods]\norder = UNBURGER\npending_rebuild = UNBURGER\n",
    )
    .unwrap();

    let config = root.join("launcher.json");
    config_with(&[("xb3", &root)]).save(&config).unwrap();
    let mut app = app_at(&root, &config);

    // Before the link is finalised the rebuild check refuses Play, with the player-visible reason.
    let play = app.play_availability();
    assert!(!play.enabled);
    let reason = play.reason.unwrap_or_default();
    assert!(reason.contains("Mod rebuild"), "{reason}");

    // The patcher's own state: `desired` is exactly what `exefs_patch.py` would record.
    let layout = launcher_core::storage::StorageLayout::native_package_for(GameKind::Xc3, &root);
    let plan = launcher_core::mods::inspect::rebuild_plan(
        &launcher_core::mods::inspect::ModsPaths::from_layout(&layout, GameKind::Xc3),
    );
    assert!(plan.needs_rebuild(), "{plan:?}");
    let modules = plan
        .desired
        .iter()
        .map(|(module, fingerprint)| format!("\"{module}\":\"{fingerprint}\""))
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(
        root.join("build/exefs-patched/m3_state.json"),
        format!("{{\"active\":true,\"modules\":{{{modules}}},\"applied\":[],\"unmatched\":[]}}"),
    )
    .unwrap();
    assert!(!root.join("build/m3_applied.json").exists());

    // What a verified XB3 link does before the terminal snapshot is published.
    launcher_core::setup::finalize::finalize_link_state(&root).unwrap();
    assert!(root.join("build/m3_applied.json").is_file());

    let snapshot = SetupSnapshot {
        running: false,
        state: SetupRunState::Complete,
        steps: Vec::new(),
        overall: StepProgress { done: 1, total: 1 },
        log_tail: Vec::new(),
        error: None,
        log_path: root.join("work/setup.log"),
        jobs: 1,
    };
    let _ = update(&mut app, Message::SetupFinished(snapshot));

    let play = app.play_availability();
    assert!(
        play.enabled,
        "a completed XB3 Setup must enable Play: {:?}",
        play.reason
    );
    let status = app.status.expect("a status line").text;
    assert!(status.contains("Setup completed"), "{status}");
}

#[test]
fn a_stored_proton_choice_never_routes_xb3_through_the_windows_target() {
    let root = temp("stored-backend");
    let config = root.join("launcher.json");
    let mut stored = config_with(&[("xb3", &root)]);
    stored.game_backends.insert("xb3".into(), "proton".into());
    stored.save(&config).unwrap();

    let app = app_at(&root, &config);
    assert_eq!(app.selected_game, GameKind::Xc3);
    assert_eq!(
        app.selected_backend,
        BackendId::NativeLinux,
        "a stored `proton` must not survive for XB3"
    );
    assert_eq!(
        app.setup_run_options(false, Default::default()).game,
        GameKind::Xc3
    );
    assert_eq!(
        app.setup_run_options(false, Default::default())
            .build_target,
        launcher_core::runtime::BuildTarget::LinuxGnu
    );
    assert!(app.setup_dispatch().program.ends_with("xc3_boot"));
}
