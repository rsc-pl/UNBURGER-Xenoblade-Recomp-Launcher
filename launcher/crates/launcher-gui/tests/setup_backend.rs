// SPDX-License-Identifier: GPL-3.0-or-later
//! Setup backend selector, target dispatch and the target-aware link gate.
//!
//! These are view-model tests: no setup worker, no game process and no socket. The native-link
//! fixture probes the configured compiler identity so its manifest matches the production writer.
//! Each fixture is a fresh directory under `/tmp` and is removed at the end of the test.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::BackendId;
use launcher_core::runtime::BuildTarget;
use launcher_core::setup::{
    resume_completed_steps, BootstrapSource, GameInput, SetupMode, SetupRequest, SetupRunState,
    SetupSnapshot, StepProgress,
};
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::{existing_install_view, setup_sections, InstallState};
use launcher_gui::services::GuiServices;

fn temp(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "xc2-setup-gui-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Shared dump/lift/shaders/config evidence both targets read.
fn write_shared(root: &Path) {
    std::fs::create_dir_all(root.join("exefs")).unwrap();
    std::fs::write(root.join("exefs/main"), b"nso").unwrap();
    std::fs::create_dir_all(root.join("romfs")).unwrap();
    std::fs::write(root.join("romfs/bf2.ard"), b"archive").unwrap();
    std::fs::create_dir_all(root.join("mods")).unwrap();
    std::fs::create_dir_all(root.join("voice_subtitles")).unwrap();
    std::fs::create_dir_all(root.join("save")).unwrap();
    std::fs::write(root.join("nxrt.ini"), b"[xc2]\n").unwrap();
    std::fs::write(root.join("launch.env"), b"X=1\n").unwrap();
    for module in [
        "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
    ] {
        let dir = root.join("build").join("lift").join(module);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("module_{module}.cpp")), "// lifted").unwrap();
        // The native lift identity is recomputed from the patched ExeFS and the payload's sites
        // files, so the shared fixture carries the same inputs the engine's lift recorded.
        let exefs = root.join("build").join("exefs-patched");
        std::fs::create_dir_all(&exefs).unwrap();
        std::fs::write(exefs.join(module), format!("patched-{module}")).unwrap();
        let sites = root.join("app").join("xc2").join("sites");
        std::fs::create_dir_all(&sites).unwrap();
        std::fs::write(
            sites.join(format!("sites-{module}.txt")),
            format!("site-{module}"),
        )
        .unwrap();
    }
    std::fs::write(
        root.join("build/exefs-patched/m3_state.json"),
        br#"{"active":true}"#,
    )
    .unwrap();
    let spirv = root.join("shader_cache").join("spirv");
    std::fs::create_dir_all(&spirv).unwrap();
    std::fs::write(spirv.join("prefill.spv"), b"spirv").unwrap();
    // Every `.spv` needs its `results.tsv` row; a bare `.spv` is an orphan, not a translated
    // shader, and the artifact gate treats the cache as incomplete.
    std::fs::write(spirv.join("results.tsv"), b"hash\tresources\nprefill\t\n").unwrap();
    std::fs::write(
        root.join("build").join("prefilled"),
        b"native discovery complete\n",
    )
    .unwrap();
    // The native `shaders` step is complete only after the executable's pipeline preparation
    // wrote its marker; a translated cache with no `prepare.state` is stale work, not done.
    std::fs::write(
        root.join("shader_cache").join("prepare.state"),
        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\ncomplete: 1\n",
    )
    .unwrap();
}

fn current_lift(root: &Path) -> launcher_core::setup::native_artifacts::LiftInputs {
    launcher_core::setup::native_artifacts::lift_inputs_hash(
        &root.join("app"),
        &root.join("build/exefs-patched"),
        &root.join("app/xc2/sites"),
    )
}

fn write_windows_link(root: &Path) {
    std::fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
    std::fs::create_dir_all(root.join("build")).unwrap();
    std::fs::write(
        root.join("build/install-manifest.json"),
        serde_json::json!({"version": 1, "lift": current_lift(root), "link": "windows-link"})
            .to_string(),
    )
    .unwrap();
}

fn write_native_link(root: &Path) {
    let boot = root.join("xc2_boot");
    std::fs::write(&boot, b"\x7fELF\x02\x01\x01\x00native").unwrap();
    std::fs::create_dir_all(root.join("build/native")).unwrap();
    // The manifest must name the executable on disk, carry the current compiler identity and have
    // a lift matching the native build's recomputed lift, or link reuse rejects it.
    let fingerprint = launcher_core::setup::native_artifacts::file_fingerprint(&boot);
    let (size, artifact_sha) = fingerprint.split_once(':').unwrap();
    let compiler = launcher_core::setup::native_build::native_compiler_identity_from_env();
    std::fs::write(
        root.join("build/native/install-manifest.json"),
        serde_json::json!({
            "version": 1,
            "lift": current_lift(root),
            "link": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "compiler": compiler,
            "artifact": {"size": size.parse::<u64>().unwrap(), "sha256": artifact_sha},
        })
        .to_string(),
    )
    .unwrap();
    // Stamp the finished preparation the fixture's `prepare.state` names, so the GUI card reads
    // the same readiness the orchestrator would.
    launcher_core::setup::prepare_signature::write_signature(
        launcher_core::game::GameKind::Xc2,
        root,
        &root.join("xc2_boot"),
    )
    .unwrap();
}

fn minimal_pe(subsystem: u16, dll: bool) -> Vec<u8> {
    let mut bytes = vec![0_u8; 0x200];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    bytes[coff..coff + 2].copy_from_slice(&0x8664_u16.to_le_bytes());
    bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
    bytes[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
    let characteristics: u16 = if dll { 0x2000 | 0x0022 } else { 0x0022 };
    bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
    let optional = coff + 20;
    bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
    bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
    bytes[optional + 70..optional + 72].copy_from_slice(&0x8140_u16.to_le_bytes());
    bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
    let section = optional + 240;
    bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes
}

fn sha256(bytes: &[u8]) -> String {
    launcher_core::platform::toolchain::sha256_bytes(bytes)
}

fn nso_main(build_id_40: &str) -> Vec<u8> {
    let mut header = vec![0_u8; 0x60];
    header[..4].copy_from_slice(b"NSO0");
    for index in 0..20 {
        header[0x40 + index] =
            u8::from_str_radix(&build_id_40[index * 2..index * 2 + 2], 16).unwrap();
    }
    header
}

/// A complete native Windows Xenoblade 2 install with one enabled code-patch mod. The shared and
/// native manifests record the lift of the patched ExeFS, while `m3_applied.json` is absent and
/// `pending_rebuild` is set until the verified link finalizes the M3 state.
fn write_windows_native_patch_install(root: &Path) {
    write_shared(root);
    let profile = launcher_core::game::GameKind::Xc2.profile();
    fs(root, "exefs/main", &nso_main(profile.main_build_id()));
    fs(
        root,
        "build/exefs-patched/main",
        &nso_main(profile.main_build_id()),
    );
    fs(root, "romfs/bf2.ard", b"archive");

    let patch_dir = root.join("mods/Patch/exefs");
    std::fs::create_dir_all(&patch_dir).unwrap();
    std::fs::write(
        patch_dir.join("patch.pchtxt"),
        format!(
            "@nsobid-{}\n@enabled\n00100000 00000001\n@stop\n",
            profile.main_build_id()
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("nxrt.ini"),
        b"[xc2]\nfps = 60\n\n[mods]\norder = Patch\npending_rebuild = Patch\n",
    )
    .unwrap();

    let plan =
        launcher_core::mods::ModsManager::for_root_for(root, launcher_core::game::GameKind::Xc2)
            .rebuild_plan();
    assert!(
        plan.desired
            .get("main")
            .is_some_and(|fingerprint| !fingerprint.is_empty()),
        "the fixture mod must produce a main code-patch fingerprint: {:?}",
        plan.desired
    );
    std::fs::write(
        root.join("build/exefs-patched/m3_state.json"),
        serde_json::to_vec(&serde_json::json!({
            "active": true,
            "modules": plan.desired,
            "applied": [],
            "unmatched": [],
        }))
        .unwrap(),
    )
    .unwrap();

    let app = root.join("app");
    let sites = app.join("xc2/sites");
    let lift = launcher_core::setup::native_artifacts::lift_inputs_hash(
        &app,
        &root.join("build/exefs-patched"),
        &sites,
    );
    std::fs::write(
        root.join("build/install-manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "lift": lift,
            "link": "3".repeat(64),
        }))
        .unwrap(),
    )
    .unwrap();
    let exe = minimal_pe(3, false);
    let dll = minimal_pe(2, true);
    std::fs::write(root.join("xc2_boot.exe"), &exe).unwrap();
    std::fs::write(root.join("xc2_rt.dll"), &dll).unwrap();
    std::fs::create_dir_all(root.join("runtime")).unwrap();
    std::fs::write(root.join("runtime/xc2_rt.lib"), b"import-library").unwrap();
    std::fs::write(root.join("runtime/xc2_rt.map"), b"sanitized map").unwrap();
    let mut modules = serde_json::Map::new();
    for module in profile.modules {
        modules.insert(
            (*module).to_string(),
            serde_json::Value::String(lift.modules.get(*module).cloned().unwrap_or_default()),
        );
    }
    let manifest = serde_json::json!({
        "version": 1,
        "target": "native-windows",
        "game": "xb2",
        "lift": {"tool": lift.tool.clone(), "modules": modules},
        "link": "3".repeat(64),
        "abi": {
            "source": "nxrecomp_headers",
            "version": 3,
            "kAbiVersion": 3,
            "headers": {"nxrt/abi.h": "4".repeat(64)},
            "count": 1,
            "sha256": "7".repeat(64),
        },
        "cpu": "x86_64+cx16",
        "stub": "8".repeat(64),
        "closure": "9".repeat(64),
        "runtime": {
            "dll": {
                "path": "xc2_rt.dll",
                "size": dll.len() as u64,
                "sha256": sha256(&dll),
                "machine": "0x8664",
                "format": "PE32+",
                "exports_sha256": "a".repeat(64),
                "build_stamp": null,
            },
            "import_lib": {"path": "runtime/xc2_rt.lib", "sha256": sha256(b"import-library")},
            "map": {"path": "runtime/xc2_rt.map", "sha256": sha256(b"sanitized map"), "sanitized": true},
            "abi_version": 3,
            "runtime_dlls": ["xc2_rt.dll"],
            "exports": ["xc2_rt_set_modules", "xc2_rt_main", "xc2_rt_build_stamp"],
        },
        "artifact": {
            "path": "xc2_boot.exe",
            "format": "PE32+",
            "machine": "0x8664",
            "subsystem": "console",
            "high_entropy_va": false,
            "size": exe.len() as u64,
            "sha256": sha256(&exe),
        },
    });
    std::fs::create_dir_all(root.join("build/native-windows")).unwrap();
    std::fs::write(
        root.join("build/native-windows/install-manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let prepare = launcher_core::setup::native_windows::prepare_layout(
        root,
        launcher_core::game::GameKind::Xc2,
    );
    launcher_core::setup::prepare_signature::write_signature_with_layout(
        launcher_core::game::GameKind::Xc2,
        root,
        &root.join("xc2_boot.exe"),
        &prepare,
    )
    .unwrap();
}

fn fs(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, bytes).unwrap();
}

fn complete_snapshot() -> SetupSnapshot {
    SetupSnapshot {
        running: false,
        state: SetupRunState::Complete,
        steps: Vec::new(),
        overall: StepProgress { done: 1, total: 1 },
        log_tail: Vec::new(),
        error: None,
        log_path: PathBuf::from("/tmp/xc2-setup.log"),
        jobs: 1,
    }
}

fn app(root: &Path) -> App {
    let mut services = GuiServices::headless(root.to_path_buf());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.to_path_buf());
    App::new(services)
}

fn setup_request(root: &Path) -> SetupRequest {
    SetupRequest {
        python: PathBuf::new(),
        payload_root: root.to_path_buf(),
        install_root: root.to_path_buf(),
        input: GameInput::Dump(root.to_path_buf()),
        jobs: 0,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    }
}

#[test]
fn setup_has_a_prominent_backend_selector_before_compatibility_and_summary() {
    let proton = setup_sections(BackendId::Proton, false);
    let ids: Vec<&str> = proton.iter().map(|section| section.id).collect();
    assert_eq!(
        ids,
        [
            "location",
            "source",
            "backend",
            "version",
            "translation",
            "compatibility",
            "summary",
            "execution",
        ]
    );
    assert_eq!(proton[2].title, "Execution backend");
    assert_eq!(proton[2].number, 3);
    assert!(proton[2].number < proton[5].number, "before compatibility");
    assert!(proton[2].number < proton[6].number, "before summary");
    assert!(
        ids.iter().all(|id| *id != "advanced"),
        "a closed disclosure is not a numbered section"
    );
}

#[test]
fn native_hides_the_proton_section_and_numbers_without_a_gap() {
    let native = setup_sections(BackendId::NativeLinux, true);
    let ids: Vec<&str> = native.iter().map(|section| section.id).collect();
    assert_eq!(
        ids,
        [
            "location",
            "source",
            "backend",
            "version",
            "translation",
            "advanced",
            "summary",
            "execution",
        ]
    );
    assert!(
        !ids.contains(&"compatibility"),
        "the Proton/UMU card is hidden for native"
    );
    let numbers: Vec<usize> = native.iter().map(|section| section.number).collect();
    assert_eq!(numbers, (1..=native.len()).collect::<Vec<_>>());
    assert_eq!(
        native
            .iter()
            .find(|section| section.id == "summary")
            .map(|section| section.number),
        Some(7)
    );
}

#[test]
fn selecting_native_without_its_executable_is_allowed_and_persisted() {
    let root = temp("select-no-exe");
    write_shared(&root);
    write_windows_link(&root);
    let mut app = app(&root);
    assert_eq!(app.selected_backend, BackendId::Proton);
    assert!(!root.join("xc2_boot").exists());

    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));

    // Selection is not capability: the player chose the backend, so every page names it even
    // though the native ELF does not exist yet.
    assert_eq!(app.selected_backend, BackendId::NativeLinux);
    assert_eq!(app.backend.selected, Some(BackendId::NativeLinux));
    assert_eq!(app.readiness.backend, Some(BackendId::NativeLinux));
    assert!(
        app.readiness
            .backend_label
            .as_deref()
            .is_some_and(|label| label.contains("native-linux")),
        "{:?}",
        app.readiness.backend_label
    );
    assert!(app.overview().backend.contains("native-linux"));
    assert!(!app.play_availability().enabled);
    assert!(app
        .readiness
        .check("executable")
        .is_some_and(|check| !check.ok));

    let text = std::fs::read_to_string(&app.launcher_config_path).unwrap();
    assert!(text.contains("\"native-linux\""), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dispatch_is_target_specific_and_never_falls_back() {
    let root = temp("dispatch");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    let mut app = app(&root);

    let proton = app.setup_dispatch();
    assert_eq!(proton.backend, BackendId::Proton);
    assert_eq!(proton.program, root.join("xc2_boot.exe"));
    assert_eq!(proton.manifest, root.join("build/install-manifest.json"));
    assert!(proton.proton_section_visible);
    assert!(proton
        .link_step
        .contains("native ELF link is never substituted"));
    let options = app.setup_run_options(false, BootstrapSource::None);
    assert_eq!(options.build_target, BuildTarget::WindowsGnu);
    assert!(options.require_shader_harness);

    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));
    let native = app.setup_dispatch();
    assert_eq!(native.backend, BackendId::NativeLinux);
    assert_eq!(native.program, root.join("xc2_boot"));
    assert_eq!(
        native.manifest,
        root.join("build/native/install-manifest.json")
    );
    assert!(!native.proton_section_visible);
    assert!(native.link_step.contains("no Windows-Zig/Proton fallback"));
    let options = app.setup_run_options(false, BootstrapSource::None);
    assert_eq!(options.build_target, BuildTarget::LinuxGnu);
    assert!(
        !options.require_shader_harness,
        "the native target does not use the Windows shader harness"
    );
    assert!(
        !options.allow_proton_shader_fallback,
        "native must not fall back to Proton"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_windows_link_is_not_reused_for_native_and_a_stale_native_manifest_does_not_block() {
    let root = temp("stale-native");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    // The native manifest is stale: the artifact it names is gone.
    std::fs::remove_file(root.join("xc2_boot")).unwrap();
    let request = setup_request(&root);

    let windows = resume_completed_steps(
        &request,
        SetupMode::Package,
        false,
        BuildTarget::WindowsGnu,
        launcher_core::game::GameKind::Xc2,
        None,
        None,
        None,
        None,
    );
    assert!(
        windows.contains("link"),
        "the Windows link is real: {windows:?}"
    );
    let native = resume_completed_steps(
        &request,
        SetupMode::Package,
        false,
        BuildTarget::LinuxGnu,
        launcher_core::game::GameKind::Xc2,
        None,
        None,
        None,
        None,
    );
    assert!(
        !native.contains("link"),
        "a stale native manifest without xc2_boot must not resume link: {native:?}"
    );

    // Once the missing ELF exists, the native link is reusable.
    std::fs::write(root.join("xc2_boot"), b"\x7fELF\x02\x01\x01\x00native").unwrap();
    let native = resume_completed_steps(
        &request,
        SetupMode::Package,
        false,
        BuildTarget::LinuxGnu,
        launcher_core::game::GameKind::Xc2,
        None,
        None,
        None,
        None,
    );
    assert!(
        native.contains("link"),
        "a verified native link is reusable: {native:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_native_link_without_the_current_compiler_identity_is_not_reused() {
    let root = temp("compiler-identity");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    let request = setup_request(&root);
    let completed = || {
        resume_completed_steps(
            &request,
            SetupMode::Package,
            false,
            BuildTarget::LinuxGnu,
            launcher_core::game::GameKind::Xc2,
            None,
            None,
            None,
            None,
        )
    };
    assert!(completed().contains("link"));

    let manifest_path = root.join("build/native/install-manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();

    // A manifest from before the compiler identity existed has no proof of the toolchain.
    let mut missing = manifest.clone();
    missing.as_object_mut().unwrap().remove("compiler");
    std::fs::write(&manifest_path, serde_json::to_vec(&missing).unwrap()).unwrap();
    assert!(
        !completed().contains("link"),
        "a native manifest without a compiler identity must force a relink"
    );

    // A compiler change after the link invalidates the executable.
    let mut stale = manifest.clone();
    stale["compiler"]["identity"] = serde_json::json!("compiler-before-an-upgrade");
    std::fs::write(&manifest_path, serde_json::to_vec(&stale).unwrap()).unwrap();
    assert!(
        !completed().contains("link"),
        "a different compiler identity must force a relink"
    );

    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(completed().contains("link"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_manifest_link_without_its_executable_is_never_pass() {
    let root = temp("manifest-no-exe");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    std::fs::remove_file(root.join("xc2_boot")).unwrap();
    let mut app = app(&root);
    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));

    let manifest = app.readiness.check("manifest").expect("manifest check");
    assert!(!manifest.ok, "link evidence without the exe is not PASS");
    assert!(
        manifest.detail.contains("missing"),
        "the detail names the missing artifact: {}",
        manifest.detail
    );
    assert_eq!(
        app.readiness.check("executable").map(|check| check.ok),
        Some(false)
    );
    assert!(!app.play_availability().enabled);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn native_hides_the_proton_fact_and_summary_line() {
    let root = temp("hide-proton");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    let mut app = app(&root);
    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));

    assert!(app.overview().proton.is_none());
    assert!(app.readiness.proton_selected.is_none());
    assert!(app.overview().backend.contains("native-linux"));
    let lines = app.setup_summary_lines();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("x86_64-unknown-linux-gnu")),
        "the summary names the native compile target: {lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.starts_with("Proton:")),
        "{lines:?}"
    );
    let sections = setup_sections(app.selected_backend, app.setup_advanced_open);
    assert!(!sections.iter().any(|section| section.id == "compatibility"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn payload_version_is_read_from_the_app_payload() {
    let root = temp("payload-version");
    write_shared(&root);
    write_windows_link(&root);
    let app_root = root.join("app");
    std::fs::create_dir_all(app_root.join("engine")).unwrap();
    std::fs::create_dir_all(app_root.join("runtime")).unwrap();
    std::fs::create_dir_all(app_root.join("tools/python")).unwrap();
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/vendor/xc2/setup/xc2_setup.py"),
        app_root.join("engine/xc2_setup.py"),
    )
    .unwrap();
    std::fs::write(app_root.join("runtime/xc2_rt.lib"), b"lib").unwrap();
    std::fs::write(app_root.join("PAYLOAD-VERSION"), b"0.3.6\n").unwrap();

    let app = app(&root);
    assert_eq!(app.payload_version.as_deref(), Some("0.3.6"));
    assert_eq!(app.overview().version.as_deref(), Some("0.3.6"));

    // A marker alone is not identity: an unrecognised engine does not display its claimed
    // version, so Overview cannot contradict the bytes that would run.
    std::fs::write(app_root.join("engine/xc2_setup.py"), b"# unrecognised").unwrap();
    std::fs::write(app_root.join("PAYLOAD-VERSION"), b"0.4.0\n").unwrap();
    let mut services = GuiServices::headless(root.clone());
    services.install_root_explicit = true;
    services.install_state = InstallState::Ready(root.clone());
    let app = App::new(services);
    assert_eq!(app.payload_version, None);
    assert_eq!(
        app.overview().version,
        None,
        "an unverified marker must not be displayed as a payload version"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_proton_install_switching_to_native_reuses_shared_steps_but_requires_the_native_link() {
    let root = temp("existing-switch");
    write_shared(&root);
    write_windows_link(&root);

    let view = existing_install_view(
        &root,
        false,
        BuildTarget::LinuxGnu,
        launcher_core::game::GameKind::Xc2,
    );
    assert!(!view.importable_without_rebuild);
    assert_eq!(view.next_step, "link");
    assert!(view.verified_steps.contains(&"ingest"));
    assert!(view.verified_steps.contains(&"lift"));
    assert!(
        !view.verified_steps.contains(&"link"),
        "the Windows exe is not a native link: {:?}",
        view.verified_steps
    );

    write_native_link(&root);
    let view = existing_install_view(
        &root,
        false,
        BuildTarget::LinuxGnu,
        launcher_core::game::GameKind::Xc2,
    );
    assert!(view.importable_without_rebuild);
    assert_eq!(view.next_step, "done");
    assert!(view.verified_steps.contains(&"link"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn every_page_reads_one_selected_backend_state() {
    let root = temp("one-state");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    let mut app = app(&root);

    for id in [BackendId::NativeLinux, BackendId::Proton] {
        let _ = update(&mut app, Message::BackendSelected(id));
        assert_eq!(app.selected_backend, id);
        assert_eq!(app.backend.selected, Some(id));
        assert_eq!(app.readiness.backend, Some(id));
        assert_eq!(app.setup_dispatch().backend, id);
        assert!(
            app.overview().backend.contains(id.as_str()),
            "overview: {}",
            app.overview().backend
        );
        assert_eq!(
            app.setup_run_options(false, BootstrapSource::None)
                .build_target,
            id.build_target()
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------------------------
// The shared M3/rebuild gate must not be confused with a per-backend link
// ---------------------------------------------------------------------------------------------

#[test]
fn a_verified_native_link_is_ready_while_the_windows_link_is_missing() {
    let root = temp("native-ready-windows-missing");
    write_shared(&root);
    write_native_link(&root);
    let mut app = app(&root);

    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));
    assert_eq!(app.readiness.check("executable").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("manifest").map(|c| c.ok), Some(true));
    assert_eq!(
        app.readiness.check("rebuild").map(|c| c.ok),
        Some(true),
        "the missing Windows link is not a shared M3 rebuild: {:?}",
        app.readiness.play_reason()
    );
    if let Some(reason) = app.readiness.play_reason() {
        assert!(!reason.contains("Mod rebuild"), "{reason}");
    }

    // The same install cannot be played with the Proton backend until `xc2_boot.exe` and the
    // Windows `link` exist, but that absence is per-backend and must not fail the shared gate.
    let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
    assert_eq!(app.readiness.check("executable").map(|c| c.ok), Some(false));
    assert_eq!(app.readiness.check("manifest").map(|c| c.ok), Some(false));
    assert_eq!(app.readiness.check("rebuild").map(|c| c.ok), Some(true));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_stale_windows_executable_does_not_block_a_verified_native_link() {
    let root = temp("stale-windows-native-ok");
    write_shared(&root);
    write_windows_link(&root);
    write_native_link(&root);
    // The Windows manifest names an executable that is gone; the native pair is still valid.
    std::fs::remove_file(root.join("xc2_boot.exe")).unwrap();
    let mut app = app(&root);

    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeLinux));
    assert_eq!(app.readiness.check("executable").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("manifest").map(|c| c.ok), Some(true));
    assert_eq!(app.readiness.check("rebuild").map(|c| c.ok), Some(true));

    let _ = update(&mut app, Message::BackendSelected(BackendId::Proton));
    assert_eq!(app.readiness.check("executable").map(|c| c.ok), Some(false));
    assert_eq!(
        app.readiness.check("manifest").map(|c| c.ok),
        Some(false),
        "a stale Windows link must not be reported as PASS"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn windows_native_setup_completion_clears_the_pending_rebuild_and_enables_play() {
    let root = temp("windows-native-rebuild");
    write_windows_native_patch_install(&root);
    let mut app = app(&root);
    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeWindows));
    assert_eq!(app.selected_backend, BackendId::NativeWindows);

    // After the verified link but before M3 finalization the pending code patch still fails the
    // rebuild readiness check and disables Play.
    assert_eq!(
        app.readiness.check("rebuild").map(|check| check.ok),
        Some(false),
        "{:?}",
        app.readiness.play_reason()
    );
    assert!(!app.play_availability().enabled);
    let before =
        launcher_core::mods::ModsManager::for_root_for(&root, launcher_core::game::GameKind::Xc2)
            .snapshot();
    assert!(before.needs_rebuild);
    assert!(before.pending_count() > 0);

    // The Windows link step finalizes the verified M3 state; Setup then reports Complete and the
    // GUI rescans the install, so Play is enabled without a second Setup.
    launcher_core::setup::finalize::finalize_link_state_with(&root, true).unwrap();
    let _ = update(&mut app, Message::SetupFinished(complete_snapshot()));
    assert_eq!(
        app.readiness.check("rebuild").map(|check| check.ok),
        Some(true),
        "{:?}",
        app.readiness.play_reason()
    );
    assert!(
        app.play_availability().enabled,
        "complete Setup must enable Play: {:?}",
        app.readiness.play_reason()
    );
    let after =
        launcher_core::mods::ModsManager::for_root_for(&root, launcher_core::game::GameKind::Xc2)
            .snapshot();
    assert!(!after.needs_rebuild);
    assert_eq!(after.pending_count(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn windows_native_shader_growth_after_a_play_session_keeps_play_enabled() {
    let root = temp("windows-native-post-play");
    write_windows_native_patch_install(&root);
    launcher_core::setup::finalize::finalize_link_state_with(&root, true).unwrap();
    let mut app = app(&root);
    let _ = update(&mut app, Message::BackendSelected(BackendId::NativeWindows));
    assert!(
        app.play_availability().enabled,
        "baseline: {:?}",
        app.readiness.play_reason()
    );

    // A normal XB2 Play session appends a translated shader, programs and pipeline keys in the
    // Windows install-root working directory, and the runtime rewrites the marker for the same
    // GPU, driver and cache identity.
    std::fs::write(root.join("shader_cache/spirv/play.spv"), b"spirv").unwrap();
    let results = root.join("shader_cache/spirv/results.tsv");
    let mut text = std::fs::read_to_string(&results).unwrap();
    text.push_str("play\t.\tfragment\n");
    std::fs::write(&results, text).unwrap();
    std::fs::write(root.join("pipeline_keys.bin"), b"NXPKEYS2-play-growth").unwrap();
    std::fs::write(root.join("shader_cache/programs.bin"), b"MPRPRG01-play").unwrap();
    std::fs::write(
        root.join("shader_cache/prepare.state"),
        b"key: scheme=3 programs=5 rasters=2 keys=ffffffffffffffff keyrecords=9 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 5\nprepared: 5\nmissing: 0\nfailed: 0\ncomplete: 1\n",
    )
    .unwrap();

    app.refresh_readiness();
    let prefill = app.readiness.check("prefill").expect("a prefill check");
    assert!(prefill.ok, "{}", prefill.detail);
    assert!(prefill.detail.contains("on demand"), "{}", prefill.detail);
    assert!(
        app.play_availability().enabled,
        "{}",
        app.readiness.play_reason().unwrap_or_default()
    );
    assert!(app.maintenance_action().is_none());
    assert!(launcher_core::setup::native_windows::shaders_complete(
        &root,
        launcher_core::game::GameKind::Xc2
    ));
    let shaders = app
        .setup_steps
        .iter()
        .find(|step| step.id == "shaders")
        .expect("a shaders step");
    assert!(shaders.state.is_observed(), "{}", shaders.state.label());

    // A real compatibility change (the translator salt) still blocks Play and offers maintenance.
    let ini_path = root.join("nxrt.ini");
    let mut ini = std::fs::read_to_string(&ini_path).unwrap();
    ini.push_str("\n[nvn]\nprepare_cache = 1\nspirv_salt = changed\n");
    std::fs::write(&ini_path, ini).unwrap();
    app.refresh_readiness();
    let stale = app.readiness.check("prefill").expect("a prefill check");
    assert!(!stale.ok, "{}", stale.detail);
    assert!(stale.detail.contains("spirv_salt"), "{}", stale.detail);
    assert!(!app.play_availability().enabled);
    assert!(app.maintenance_action().is_some());
    let _ = std::fs::remove_dir_all(&root);
}
