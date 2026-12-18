// SPDX-License-Identifier: GPL-3.0-or-later
//! GUI readiness and Setup checklist package/target regression.
//!
//! One synthetic portable package and one synthetic native install per title exercise the cached
//! Play decision, the manifest diagnostic, Setup completion and the target-first predicate
//! selection on both the Windows-native and Native Linux code paths. The environment override is
//! process-local; this binary contains one test.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::native_linux::NativeLinuxBackend;
use launcher_core::backend::xb1_native::Xb1NativeBackend;
use launcher_core::backend::xb3_native::Xb3NativeBackend;
use launcher_core::backend::xcx_native::XcxNativeBackend;
use launcher_core::backend::{BackendId, ExecutionBackend, InstallKind};
use launcher_core::game::GameKind;
use launcher_core::platform::manifests::{
    PackageRuntimeTitle, WindowsInstallManifest, WindowsPackageManifest,
    NATIVE_WINDOWS_MANIFEST_REL,
};
use launcher_core::platform::native_windows::{NativeWindowsBackend, NativeWindowsLayout};
use launcher_core::platform::toolchain::sha256_bytes;
use launcher_core::proton_manager::XdgRoots;
use launcher_core::setup::native_artifacts::lift_inputs_hash;
use launcher_core::setup::native_windows::{
    package_identity, package_translator_identity, prepare_layout, shader_layout, title_prefix,
    WINDOWS_LINK_RECORD_REL,
};
use launcher_core::setup::{SetupRunState, SetupSnapshot, StepProgress};
use launcher_core::storage::StorageLayout;
use launcher_gui::app::{update, App};
use launcher_gui::message::Message;
use launcher_gui::model::StepState;
use launcher_gui::services::GuiServices;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-gui-package-readiness-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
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

fn package_example_bytes() -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../launcher-core/tests/data/platform-windows/windows-package-manifest.example.json");
    fs::read(path).unwrap()
}

fn manifest_game_name(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xb2",
        GameKind::Xc3 => "xb3",
        GameKind::Xc1 => "xb1",
        GameKind::Xcx => "xbx",
    }
}

fn exe_name(game: GameKind) -> String {
    format!("{}.exe", game.profile().executable)
}

struct Fixture {
    root: PathBuf,
    install: PathBuf,
    package_root: PathBuf,
    manifest: WindowsInstallManifest,
    package: WindowsPackageManifest,
    game: GameKind,
}

fn build_fixture(tag: &str, game: GameKind) -> Fixture {
    let root = temp(tag);
    let install = root.join("install");
    let package_root = root.join("package");
    fs::create_dir_all(&install).unwrap();
    fs::create_dir_all(package_root.join("share/python-payload")).unwrap();
    let profile = game.profile();
    let prefix = title_prefix(game);
    let app = install.join("app");
    let sites = app.join("xc2/sites");
    for module in profile.modules {
        write(
            &install.join("exefs").join(module),
            format!("module-{module}"),
        );
        write(
            &sites.join(format!("sites-{module}.txt")),
            format!("0x1000 {module}\n"),
        );
        let lift_dir = install.join("build/lift").join(module);
        write(
            &lift_dir.join(format!("module_{module}.cpp")),
            format!("// lifted {module}\n"),
        );
    }
    write(
        &app.join("tools/python/Lib/site-packages/nxrecomp/__init__.py"),
        b"# nxrecomp\n",
    );
    match game {
        GameKind::Xc1 => write(&install.join("romfs/data.bin"), b"xb1"),
        GameKind::Xcx => write(&install.join("romfs/sts.ard"), b"xbx"),
        _ => write(
            &install
                .join("romfs")
                .join(profile.romfs_archive.unwrap_or("archive.ard")),
            b"archive",
        ),
    }
    let exe = minimal_pe(3, false);
    let dll = minimal_pe(2, true);
    let lib = b"import-library";
    let map = b"sanitized map";
    let exe_file = exe_name(game);
    write(&install.join(&exe_file), &exe);
    write(&install.join(format!("{prefix}_rt.dll")), &dll);
    write(&install.join(format!("runtime/{prefix}_rt.lib")), lib);
    write(&install.join(format!("runtime/{prefix}_rt.map")), map);
    write(&install.join("nxrt.ini"), b"[xc2]\nfps = 60\n");
    write(&install.join("launch.env"), b"X=1\n");
    let lift = lift_inputs_hash(&app, &install.join("exefs"), &sites);
    write(
        &install.join("build/install-manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "lift": lift,
            "link": "3".repeat(64),
        }))
        .unwrap(),
    );
    let modules = profile
        .modules
        .iter()
        .filter_map(|module| {
            lift.modules
                .get(*module)
                .map(|hash| ((*module).to_string(), hash.clone()))
        })
        .collect();
    let exports = vec![
        format!("{prefix}_rt_set_modules"),
        format!("{prefix}_rt_main"),
        format!("{prefix}_rt_build_stamp"),
    ];
    let manifest = WindowsInstallManifest {
        version: 1,
        target: "native-windows".into(),
        game: manifest_game_name(game).into(),
        lift: launcher_core::platform::manifests::LiftSection {
            tool: lift.tool.clone(),
            modules,
        },
        link: "3".repeat(64),
        abi: launcher_core::platform::manifests::AbiSection {
            source: "nxrecomp_headers".into(),
            version: 3,
            k_abi_version: 3,
            headers: BTreeMap::from([("nxrt/abi.h".to_string(), "4".repeat(64))]),
            count: 1,
            sha256: "7".repeat(64),
        },
        cpu: "x86_64+cx16".into(),
        stub: "8".repeat(64),
        closure: "9".repeat(64),
        runtime: launcher_core::platform::manifests::RuntimeSection {
            dll: launcher_core::platform::manifests::RuntimeDll {
                path: format!("{prefix}_rt.dll"),
                size: dll.len() as u64,
                sha256: sha256_bytes(&dll),
                machine: "0x8664".into(),
                format: "PE32+".into(),
                exports_sha256: sha256_bytes(exports.join("\n").as_bytes()),
                build_stamp: None,
            },
            import_lib: launcher_core::platform::manifests::RuntimeImportLib {
                path: format!("runtime/{prefix}_rt.lib"),
                sha256: sha256_bytes(lib),
            },
            map: Some(launcher_core::platform::manifests::RuntimeMap {
                path: format!("runtime/{prefix}_rt.map"),
                sha256: sha256_bytes(map),
                sanitized: true,
            }),
            abi_version: 3,
            runtime_dlls: vec![format!("{prefix}_rt.dll")],
            exports,
        },
        artifact: launcher_core::platform::manifests::ArtifactSection {
            path: exe_file.clone(),
            format: "PE32+".into(),
            machine: "0x8664".into(),
            subsystem: "console".into(),
            high_entropy_va: false,
            size: exe.len() as u64,
            sha256: sha256_bytes(&exe),
        },
        lift_reused_from: None,
        executable_link: Some("5".repeat(64)),
        package: None,
    };
    let mut package: WindowsPackageManifest =
        serde_json::from_slice(&package_example_bytes()).unwrap();
    let title = PackageRuntimeTitle {
        dll: format!("share/windows-runtime/{prefix}_rt.dll"),
        import_lib: format!("share/windows-runtime/{prefix}_rt.lib"),
        map: format!("share/windows-runtime/{prefix}_rt.map"),
        dll_sha256: sha256_bytes(&dll),
        import_lib_sha256: sha256_bytes(lib),
        map_sha256: sha256_bytes(map),
    };
    package.windows_runtime.titles.insert(prefix.into(), title);
    package.validate().unwrap();
    write(
        &package_root.join("manifest.json"),
        serde_json::to_vec_pretty(&package).unwrap(),
    );
    // The synthetic install carries no package site directory; the package identity falls back
    // to the installed sites, matching the production layout's staged copy.
    let identity = package_identity(&package_root, &package, game, &install).unwrap();
    let mut manifest = manifest;
    manifest.package = Some(identity);
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    write(&install.join(NATIVE_WINDOWS_MANIFEST_REL), &manifest_bytes);
    write(&install.join(WINDOWS_LINK_RECORD_REL), &manifest_bytes);
    let shared_path = install.join("build/install-manifest.json");
    let mut shared: serde_json::Value =
        serde_json::from_slice(&fs::read(&shared_path).unwrap()).unwrap();
    shared["executable_link"] = serde_json::json!("5".repeat(64));
    shared["windows_native_manifest"] = serde_json::to_value(&manifest).unwrap();
    write(&shared_path, serde_json::to_vec_pretty(&shared).unwrap());
    // Shader package state and translator stamp for the package translator.
    let (harness_identity, scripts_identity) = package_translator_identity(&package_root, &package);
    write(
        &install.join("work/native-windows/state/shader-package.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "shader_harness": harness_identity,
            "scripts": scripts_identity,
        }))
        .unwrap(),
    );
    write(
        &install.join("work/native-windows/harness/manifest.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": 1,
            "contract": package.shader_harness.contract,
            "version": package.shader_harness.version,
            "source_digest": package.shader_harness.source_digest,
            "runtime_identifier": package.shader_harness.runtime_identifier,
            "executable": package.shader_harness.executable,
            "executable_sha256": "b".repeat(64),
            "files": [{
                "path": package.shader_harness.executable,
                "size": 1,
                "sha256": "b".repeat(64)
            }]
        }))
        .unwrap(),
    );
    let layout = shader_layout(&install, game).unwrap();
    let stamp = launcher_core::setup::archive_shaders::ShaderStamp {
        version: launcher_core::setup::archive_shaders::SHADER_STAMP_VERSION,
        harness: format!(
            "{}:{}",
            package.shader_harness.contract, package.shader_harness.source_digest
        ),
        archive: profile.romfs_archive.unwrap_or("").into(),
        archive_size: 7,
        archive_mtime_ns: 0,
        scripts: scripts_identity,
        harness_file_identity: String::new(),
    };
    launcher_core::setup::archive_shaders::write_stamp(&layout.stamp, &stamp).unwrap();
    write(&install.join("shader_cache/spirv/archive.spv"), b"spv");
    write(
        &install.join("shader_cache/spirv/results.tsv"),
        b"hash\tresources\narchive\t\n",
    );
    write(&install.join("build/prefilled"), b"fixture\n");
    write(
        &install.join("shader_cache/prepare.state"),
        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
    );
    launcher_core::setup::prepare_signature::write_signature_with_layout(
        game,
        &install,
        &install.join(&exe_file),
        &prepare_layout(&install, game),
    )
    .unwrap();
    Fixture {
        root,
        install,
        package_root,
        manifest,
        package,
        game,
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::env::remove_var("XC2_WINDOWS_PACKAGE_ROOT");
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn app_for(fixture: &Fixture) -> App {
    let xdg = XdgRoots::resolve(&fixture.root, None, None, None, None);
    let services = GuiServices::for_game_root_with_config(
        fixture.install.clone(),
        fixture.game,
        true,
        fixture.root.join("launcher-config.json"),
        xdg,
    );
    App::new(services)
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

fn build_linux_link_fixture(root: &Path, game: GameKind) {
    let profile = game.profile();
    for module in profile.modules {
        write(&root.join("exefs").join(module), format!("module-{module}"));
    }
    match game {
        GameKind::Xc1 => write(&root.join("romfs/data.bin"), b"xb1"),
        GameKind::Xcx => write(&root.join("romfs/sts.ard"), b"xbx"),
        _ => write(
            &root
                .join("romfs")
                .join(profile.romfs_archive.unwrap_or("archive.ard")),
            b"archive",
        ),
    }
    let elf = b"\x7fELF\x02\x01\x01\x00native";
    write(&root.join(profile.executable), elf);
    write(
        &root.join("build/native/install-manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "lift": {"main": "done"},
            "link": "3".repeat(64),
            "artifact": {
                "path": profile.executable,
                "size": elf.len(),
                "sha256": sha256_bytes(elf),
            },
        }))
        .unwrap(),
    );
}

#[test]
fn gui_readiness_and_checklist_follow_the_package_and_target() {
    // ---------------------------------------------------------------------------------------
    // All four titles on the Windows-native path: successful published link + manifests pass
    // the GUI manifest check, Setup Complete leaves no failed mandatory check, Play capability
    // agrees, and SetupEvidence link/done agree.
    // ---------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let fixture = build_fixture(&format!("win-{}", game.profile().label), game);
        let original_native = fs::read(fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL)).unwrap();
        let original_shared =
            fs::read(fixture.install.join("build/install-manifest.json")).unwrap();
        std::env::set_var("XC2_WINDOWS_PACKAGE_ROOT", &fixture.package_root);

        let mut gui = app_for(&fixture);
        let _ = update(&mut gui, Message::BackendSelected(BackendId::NativeWindows));
        gui.refresh_readiness();
        gui.refresh_setup();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(
            manifest_check.ok,
            "{game}: native Windows manifest check must pass: {}",
            manifest_check.detail
        );
        assert!(
            manifest_check
                .detail
                .contains("build/native-windows/install-manifest.json"),
            "{game}: {}",
            manifest_check.detail
        );
        assert!(
            manifest_check.detail.contains(&exe_name(game)),
            "{game}: {}",
            manifest_check.detail
        );
        assert!(
            gui.readiness.failed().is_none(),
            "{game}: no failed mandatory check: {:?}",
            gui.readiness.failed().map(|check| check.label.as_str())
        );
        assert!(
            gui.play_availability().enabled,
            "{game}: Play enabled: {:?}",
            gui.readiness.play_reason()
        );
        let evidence = launcher_gui::model::SetupEvidence::from_layout(
            &gui.layout,
            StepState::Pending,
            StepState::Pending,
            game,
        );
        assert!(evidence.link, "{game}: SetupEvidence link agrees");
        assert!(evidence.done, "{game}: SetupEvidence done agrees");
        let windows_layout = NativeWindowsLayout::for_game(game, &fixture.install);
        let capability = NativeWindowsBackend::new().capability(&windows_layout.launch_target());
        assert!(
            capability.available,
            "{game}: native Windows backend capability must agree: {:?}",
            capability.reason
        );

        // A completed Setup must leave Play enabled when all mandatory readiness checks pass.
        let _ = update(&mut gui, Message::SetupFinished(complete_snapshot()));
        let status = gui.status.as_ref().expect("setup completion status");
        assert!(
            status.text.contains("Setup completed"),
            "{game}: {}",
            status.text
        );
        assert!(
            !status.text.contains("is not ready"),
            "{game}: {}",
            status.text
        );
        assert!(gui.readiness.failed().is_none(), "{game}");
        assert!(gui.play_availability().enabled, "{game}");

        // Package runtime identity change makes the same manifest check fail with the package
        // reason (the manifest itself still parses, so a stale package is never silently reused).
        let mut changed = fixture.package.clone();
        changed
            .windows_runtime
            .titles
            .get_mut(title_prefix(game))
            .unwrap()
            .dll_sha256 = "c".repeat(64);
        write(
            &fixture.package_root.join("manifest.json"),
            serde_json::to_vec_pretty(&changed).unwrap(),
        );
        gui.refresh_readiness();
        gui.refresh_setup();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(!manifest_check.ok, "{game}");
        assert!(
            manifest_check.detail.contains("runtime DLL"),
            "{game}: {}",
            manifest_check.detail
        );
        assert!(!gui.play_availability().enabled, "{game}");
        let evidence = launcher_gui::model::SetupEvidence::from_layout(
            &gui.layout,
            StepState::Pending,
            StepState::Pending,
            game,
        );
        assert!(!evidence.link, "{game}: package-stale link is not observed");
        assert!(
            !evidence.done,
            "{game}: package-stale completion is not observed"
        );
        write(
            &fixture.package_root.join("manifest.json"),
            serde_json::to_vec_pretty(&fixture.package).unwrap(),
        );

        // Missing native manifest with valid artifacts: readiness requires Setup to record the
        // repair, names the recoverable state and does not claim Play is ready yet.
        fs::remove_file(fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL)).unwrap();
        gui.refresh_readiness();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(!manifest_check.ok, "{game}");
        assert!(
            manifest_check
                .detail
                .contains("repair the record without recompiling"),
            "{game}: {}",
            manifest_check.detail
        );
        assert!(!gui.play_availability().enabled, "{game}");
        write(
            &fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL),
            &original_native,
        );

        // Legacy record without package identity is stale once with a package present.
        let mut legacy = fixture.manifest.clone();
        legacy.package = None;
        legacy.executable_link = None;
        write(
            &fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        );
        fs::write(
            fixture.install.join("build/install-manifest.json"),
            &original_shared,
        )
        .unwrap();
        gui.refresh_readiness();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(!manifest_check.ok, "{game}");
        assert!(
            manifest_check
                .detail
                .contains("predates the package identity"),
            "{game}: {}",
            manifest_check.detail
        );
        assert!(!gui.play_availability().enabled, "{game}");
        write(
            &fixture.install.join(NATIVE_WINDOWS_MANIFEST_REL),
            &original_native,
        );
        gui.refresh_readiness();
        assert!(gui.play_availability().enabled, "{game}");

        // Selecting Native Linux on the same Windows-native tree must not accept the PE or
        // Windows manifest: the target-first predicate rejects it and names the ELF contract.
        let _ = update(&mut gui, Message::BackendSelected(BackendId::NativeLinux));
        gui.refresh_readiness();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(
            !manifest_check.ok,
            "{game}: the ELF manifest predicate must reject the Windows artifacts"
        );
        assert!(
            manifest_check
                .detail
                .contains("build/native/install-manifest.json"),
            "{game}: {}",
            manifest_check.detail
        );
    }

    // ---------------------------------------------------------------------------------------
    // Native Linux code paths for all four titles: the manifest check uses the title's own ELF
    // predicate and does not accept a Windows manifest/executable.
    // ---------------------------------------------------------------------------------------
    for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let root = temp(&format!("linux-{}", game.profile().label));
        build_linux_link_fixture(&root, game);
        let xdg = XdgRoots::resolve(&root, None, None, None, None);
        let services = GuiServices::for_game_root_with_config(
            root.clone(),
            game,
            true,
            root.join("launcher-config.json"),
            xdg,
        );
        let mut gui = App::new(services);
        let _ = update(&mut gui, Message::BackendSelected(BackendId::NativeLinux));
        gui.refresh_readiness();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(
            manifest_check.ok,
            "{game}: native ELF manifest check must pass: {}",
            manifest_check.detail
        );
        assert!(
            manifest_check
                .detail
                .contains("build/native/install-manifest.json"),
            "{game}: {}",
            manifest_check.detail
        );
        assert!(
            manifest_check.detail.contains(game.profile().executable),
            "{game}: {}",
            manifest_check.detail
        );
        let layout = StorageLayout::native_package_for(game, &root);
        let target = layout.launch_target(InstallKind::Package);
        let capability = match game {
            GameKind::Xc2 => NativeLinuxBackend::new().capability(&target),
            GameKind::Xc3 => Xb3NativeBackend::new().capability(&target),
            GameKind::Xc1 => Xb1NativeBackend::new().capability(&target),
            GameKind::Xcx => XcxNativeBackend::new().capability(&target),
        };
        assert!(
            capability.available,
            "{game}: native ELF backend capability must agree: {:?}",
            capability.reason
        );
        let _ = update(&mut gui, Message::BackendSelected(BackendId::NativeWindows));
        gui.refresh_readiness();
        let manifest_check = gui.readiness.check("manifest").expect("manifest check");
        assert!(
            !manifest_check.ok,
            "{game}: the native Windows predicate must reject ELF artifacts"
        );
        let _ = fs::remove_dir_all(root);
    }

    // Without a discoverable package the installed-only contract stays authoritative.
    let fixture = build_fixture("no-package", GameKind::Xc2);
    std::env::remove_var("XC2_WINDOWS_PACKAGE_ROOT");
    let mut gui = app_for(&fixture);
    let _ = update(&mut gui, Message::BackendSelected(BackendId::NativeWindows));
    gui.refresh_readiness();
    assert!(
        gui.play_availability().enabled,
        "no package root preserves installed-only readiness: {:?}",
        gui.readiness.play_reason()
    );
}
