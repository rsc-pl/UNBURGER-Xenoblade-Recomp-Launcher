// SPDX-License-Identifier: GPL-3.0-or-later
//! Xenoblade 3 cross-platform scene quality, shader repair readiness and boot-source parity.
//!
//! These tests pin the production contracts that make the native Windows target behave like the
//! native Linux target:
//!
//! * the Windows runtime DLL compiles the maintained XB3 boot source, with the play start order
//!   after module mapping so the scene hooks can verify the guest image;
//! * Setup and Play resolve the same shader cache, metadata and working-directory paths for the
//!   pipeline preparation, with the Windows runtime inbox as the one intentional path difference;
//! * the one-time XB3 shader repair policy gates Play readiness until Setup writes the current
//!   translator identity, then permits reuse including ordinary Play growth;
//! * a missing persisted pipeline cache invalidates readiness and asks for a forced prepare.
//!
//! No Windows host, game data, retail input or GPU is required.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use launcher_core::backend::xb3_native::Xb3NativeBackend;
use launcher_core::backend::{ExecutionBackend, GfxMode, InstallKind, LaunchRequest};
use launcher_core::game::GameKind;
use launcher_core::platform::fs::SystemHostFs;
use launcher_core::platform::manifests::{
    AbiSection, ArtifactSection, LiftSection, NoticedDigest, NoticedPath, PackageHarness,
    PackageIdentitySection, PackageLauncher, PackageNotices, PackageRuntimeSources,
    PackageRuntimeTitle, PackageWindowsRuntime, RuntimeDll, RuntimeImportLib, RuntimeMap,
    RuntimeNativeNotices, RuntimeSection, WindowsInstallManifest, WindowsPackageManifest,
};
use launcher_core::platform::native_windows::{NativeWindowsBackend, NativeWindowsLayout};
use launcher_core::platform::persistence::persist_windows_install_manifest;
use launcher_core::platform::toolchain::sha256_bytes;
use launcher_core::setup::archive_shaders::{
    self, ArchiveShaderLayout, ShaderStamp, SHADER_STAMP_VERSION,
};
use launcher_core::setup::native_windows::{
    self, package_translator_identity, prepare_layout, shader_harness_identity, shader_layout,
    shader_readiness, shaders_complete, title_prefix, WINDOWS_HARNESS_REL,
    WINDOWS_SHADER_PACKAGE_REL,
};
use launcher_core::setup::prepare_signature::{self, PrepareLayout, PrepareReadiness};
use launcher_core::storage::StorageLayout;
use launcher_core::version::LAUNCHER_PRODUCT_VERSION;

static NEXT: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-windows-xb3-quality-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("the crate lives below the repository root")
        .to_path_buf()
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    previous: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn empty() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("XC2_WINDOWS_PACKAGE_ROOT");
        std::env::remove_var("XC2_WINDOWS_PACKAGE_ROOT");
        Self {
            _lock: lock,
            previous,
        }
    }

    fn package(root: &Path) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::env::var_os("XC2_WINDOWS_PACKAGE_ROOT");
        std::env::set_var("XC2_WINDOWS_PACKAGE_ROOT", root);
        Self {
            _lock: lock,
            previous,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("XC2_WINDOWS_PACKAGE_ROOT", value),
            None => std::env::remove_var("XC2_WINDOWS_PACKAGE_ROOT"),
        }
    }
}

fn minimal_pe(machine: u16, subsystem: u16, dll_char: u16, dll: bool) -> Vec<u8> {
    let mut bytes = vec![0_u8; 0x200];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
    bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
    let coff = 0x84;
    bytes[coff..coff + 2].copy_from_slice(&machine.to_le_bytes());
    bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
    bytes[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
    let characteristics: u16 = if dll { 0x2000 | 0x0022 } else { 0x0022 };
    bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
    let optional = coff + 20;
    bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
    bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
    bytes[optional + 70..optional + 72].copy_from_slice(&dll_char.to_le_bytes());
    bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
    let section = optional + 240;
    bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
    bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
    bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
    bytes
}

fn manifest_game_name(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xb2",
        GameKind::Xc3 => "xb3",
        GameKind::Xc1 => "xb1",
        GameKind::Xcx => "xbx",
    }
}

/// A ready native Windows XB3 install for the production Play planner.
fn ready_windows_xb3(root: &Path) -> NativeWindowsLayout {
    let game = GameKind::Xc3;
    let profile = game.profile();
    let prefix = title_prefix(game);
    let layout = NativeWindowsLayout::for_game(game, root);
    fs::create_dir_all(&layout.exefs).unwrap();
    for module in profile.modules {
        fs::write(layout.exefs.join(module), format!("module-{module}")).unwrap();
    }
    fs::create_dir_all(&layout.romfs).unwrap();
    fs::write(layout.romfs.join("bf3.ard"), b"archive").unwrap();
    let sites = root.join("app").join("xc2").join("sites");
    fs::create_dir_all(&sites).unwrap();
    for module in profile.modules {
        fs::write(
            sites.join(format!("sites-{module}.txt")),
            format!("{module}-sites"),
        )
        .unwrap();
    }
    fs::create_dir_all(root.join("app/tools/python/Lib/site-packages/nxrecomp")).unwrap();
    fs::write(
        root.join("app/tools/python/Lib/site-packages/nxrecomp/__init__.py"),
        b"# nxrecomp\n",
    )
    .unwrap();
    let lift = launcher_core::setup::native_artifacts::lift_inputs_hash(
        &root.join("app"),
        &layout.exefs,
        &sites,
    );
    let lift_root = root.join("build").join("lift");
    for module in profile.modules {
        let dir = lift_root.join(module);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("module_{module}.cpp")), b"// lifted\n").unwrap();
    }
    fs::create_dir_all(&layout.build_dir).unwrap();
    fs::write(
        root.join("build").join("install-manifest.json"),
        serde_json::json!({"version": 1, "lift": lift, "link": "3".repeat(64)}).to_string(),
    )
    .unwrap();

    let executable_bytes = minimal_pe(0x8664, 3, 0, false);
    fs::write(&layout.executable, &executable_bytes).unwrap();
    let dll_bytes = minimal_pe(0x8664, 2, 0, true);
    fs::write(root.join(format!("{prefix}_rt.dll")), &dll_bytes).unwrap();
    let lib_bytes = b"import-library";
    let map_bytes = b"sanitized map";
    fs::create_dir_all(root.join("runtime")).unwrap();
    fs::write(root.join(format!("runtime/{prefix}_rt.lib")), lib_bytes).unwrap();
    fs::write(root.join(format!("runtime/{prefix}_rt.map")), map_bytes).unwrap();

    let mut modules = BTreeMap::new();
    for module in profile.modules {
        modules.insert(
            (*module).to_string(),
            lift.modules.get(*module).cloned().unwrap_or_default(),
        );
    }
    let manifest = WindowsInstallManifest {
        version: 1,
        target: "native-windows".into(),
        game: manifest_game_name(game).into(),
        lift: LiftSection {
            tool: lift.tool.clone(),
            modules,
        },
        link: "3".repeat(64),
        abi: AbiSection {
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
        runtime: RuntimeSection {
            dll: RuntimeDll {
                path: format!("{prefix}_rt.dll"),
                size: dll_bytes.len() as u64,
                sha256: sha256_bytes(&dll_bytes),
                machine: "0x8664".into(),
                format: "PE32+".into(),
                exports_sha256: "a".repeat(64),
                build_stamp: Some("test-stamp".into()),
            },
            import_lib: RuntimeImportLib {
                path: format!("runtime/{prefix}_rt.lib"),
                sha256: sha256_bytes(lib_bytes),
            },
            map: Some(RuntimeMap {
                path: format!("runtime/{prefix}_rt.map"),
                sha256: sha256_bytes(map_bytes),
                sanitized: true,
            }),
            abi_version: 3,
            runtime_dlls: vec![format!("{prefix}_rt.dll")],
            exports: vec![
                format!("{prefix}_rt_set_modules"),
                format!("{prefix}_rt_main"),
                format!("{prefix}_rt_build_stamp"),
            ],
        },
        artifact: ArtifactSection {
            path: format!("{}.exe", profile.executable),
            format: "PE32+".into(),
            machine: "0x8664".into(),
            subsystem: "console".into(),
            high_entropy_va: false,
            size: executable_bytes.len() as u64,
            sha256: sha256_bytes(&executable_bytes),
        },
        lift_reused_from: Some("build/install-manifest.json".into()),
        executable_link: None,
        package: None,
    };
    persist_windows_install_manifest(&SystemHostFs, root, &manifest).unwrap();
    layout
}

/// A ready native Linux XB3 install for the production Linux Play planner.
fn ready_linux_xb3(root: &Path) {
    let profile = GameKind::Xc3.profile();
    fs::create_dir_all(root.join("exefs")).unwrap();
    fs::create_dir_all(root.join("romfs")).unwrap();
    let patched = root.join("build").join("exefs-patched");
    fs::create_dir_all(&patched).unwrap();
    for module in profile.modules {
        fs::write(root.join("exefs").join(module), format!("exefs-{module}")).unwrap();
        fs::write(patched.join(module), format!("patched-{module}")).unwrap();
        let lift = root.join("build").join("lift").join(module);
        fs::create_dir_all(&lift).unwrap();
        fs::write(lift.join(format!("module_{module}.cpp")), b"// lifted\n").unwrap();
    }
    fs::write(patched.join("m3_state.json"), b"{}").unwrap();
    fs::write(root.join("romfs").join("bf3.ard"), b"bf3").unwrap();
    let boot = b"\x7fELF\x02\x01\x01\x00native";
    fs::write(root.join("xc3_boot"), boot).unwrap();
    let manifest = root.join(launcher_core::setup::xb3::XB3_NATIVE_MANIFEST_REL);
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        manifest,
        format!(
            r#"{{"version":1,"lift":{{"main":"done"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{},"sha256":"{}"}}}}"#,
            boot.len(),
            sha256_bytes(boot)
        ),
    )
    .unwrap();
}

fn synthetic_package(root: &Path) -> WindowsPackageManifest {
    fs::create_dir_all(root.join("share/python-payload")).unwrap();
    let harness = PackageHarness {
        version: "0.3.6-p18".into(),
        contract: 1,
        archive: "share/shader-harness/spirv-harness-win-x64-0.3.6-p18.zip".into(),
        archive_sha256: "a".repeat(64),
        manifest: "share/shader-harness/manifest.json".into(),
        manifest_sha256: "b".repeat(64),
        source_digest: "c".repeat(64),
        runtime_identifier: "win-x64".into(),
        executable: "spirv_harness.exe".into(),
    };
    // The synthetic package names the same fixture runtime bytes the ready install writes, so the
    // public Play planner can verify both the install manifest and the package identity.
    let dll_hash = sha256_bytes(&minimal_pe(0x8664, 2, 0, true));
    let lib_hash = sha256_bytes(b"import-library");
    let map_hash = sha256_bytes(b"sanitized map");
    let mut titles = BTreeMap::new();
    for prefix in ["xc2", "xc3", "xc1", "xcx"] {
        titles.insert(
            prefix.to_string(),
            PackageRuntimeTitle {
                dll: format!("share/windows-runtime/{prefix}_rt.dll"),
                import_lib: format!("share/windows-runtime/{prefix}_rt.lib"),
                map: format!("share/windows-runtime/{prefix}_rt.map"),
                dll_sha256: dll_hash.clone(),
                import_lib_sha256: lib_hash.clone(),
                map_sha256: map_hash.clone(),
            },
        );
    }
    let package = WindowsPackageManifest {
        schema: 1,
        version: LAUNCHER_PRODUCT_VERSION.into(),
        platform: "windows-x86_64".into(),
        launcher: PackageLauncher {
            path: "xenoblade-launcher.exe".into(),
            sha256: "2".repeat(64),
        },
        shader_harness: harness,
        runtime_sources: PackageRuntimeSources {
            path: "share/runtime-native".into(),
            digest: "d".repeat(64),
        },
        windows_runtime: PackageWindowsRuntime {
            abi_version: 3,
            titles,
        },
        notices: PackageNotices {
            license: NoticedPath {
                path: "licenses/LICENSE".into(),
                sha256: "3".repeat(64),
            },
            third_party: NoticedPath {
                path: "licenses/THIRD_PARTY_NOTICES.md".into(),
                sha256: "4".repeat(64),
            },
            shader_harness_licenses: NoticedDigest {
                path: "licenses/shader-harness".into(),
                digest: "5".repeat(64),
            },
            runtime_native: RuntimeNativeNotices {
                license: "licenses/runtime-native/LICENSE".into(),
                third_party: "licenses/runtime-native/THIRD_PARTY_NOTICES.md".into(),
                codec_notices: "licenses/runtime-native/CODECS_NOTE.md".into(),
            },
        },
        python_payload: None,
        toolchain: None,
    };
    package.validate().unwrap();
    write(
        &root.join("manifest.json"),
        serde_json::to_vec_pretty(&package).unwrap(),
    );
    package
}

fn write_shader_install_manifest(
    install: &Path,
    package_root: &Path,
    package: &WindowsPackageManifest,
) -> PackageIdentitySection {
    fs::create_dir_all(install.join("app/xc2/sites")).unwrap();
    let identity = launcher_core::setup::native_windows::package_identity(
        package_root,
        package,
        GameKind::Xc3,
        install,
    )
    .unwrap();
    let manifest = WindowsInstallManifest {
        version: 1,
        target: "native-windows".into(),
        game: "xb3".into(),
        lift: LiftSection {
            tool: "1".repeat(64),
            modules: BTreeMap::from([("main".into(), "2".repeat(64))]),
        },
        link: "3".repeat(64),
        abi: AbiSection {
            source: "headers".into(),
            version: 3,
            k_abi_version: 3,
            headers: BTreeMap::from([("nxrt/abi.h".into(), "4".repeat(64))]),
            count: 1,
            sha256: "5".repeat(64),
        },
        cpu: "x86_64+cx16".into(),
        stub: "6".repeat(64),
        closure: "7".repeat(64),
        runtime: RuntimeSection {
            dll: RuntimeDll {
                path: "xc3_rt.dll".into(),
                size: 1,
                sha256: identity.runtime_dll_sha256.clone(),
                machine: "0x8664".into(),
                format: "PE32+".into(),
                exports_sha256: "8".repeat(64),
                build_stamp: None,
            },
            import_lib: RuntimeImportLib {
                path: "runtime/xc3_rt.lib".into(),
                sha256: identity.runtime_import_lib_sha256.clone(),
            },
            map: Some(RuntimeMap {
                path: "runtime/xc3_rt.map".into(),
                sha256: identity.runtime_map_sha256.clone(),
                sanitized: true,
            }),
            abi_version: 3,
            runtime_dlls: vec!["xc3_rt.dll".into()],
            exports: vec![
                "xc3_rt_set_modules".into(),
                "xc3_rt_main".into(),
                "xc3_rt_build_stamp".into(),
            ],
        },
        artifact: ArtifactSection {
            path: "xc3_boot.exe".into(),
            format: "PE32+".into(),
            machine: "0x8664".into(),
            subsystem: "console".into(),
            high_entropy_va: false,
            size: 1,
            sha256: "9".repeat(64),
        },
        lift_reused_from: None,
        executable_link: Some("a".repeat(64)),
        package: Some(identity.clone()),
    };
    persist_windows_install_manifest(&SystemHostFs, install, &manifest).unwrap();
    identity
}

fn write_repair_readiness_install(
    install: &Path,
    package_root: &Path,
    package: &WindowsPackageManifest,
) {
    fs::create_dir_all(install.join("romfs")).unwrap();
    fs::write(install.join("romfs/bf3.ard"), b"archive").unwrap();
    let layout = shader_layout(install, GameKind::Xc3).unwrap();
    write(&layout.cache.join("archive.spv"), b"spv");
    write(
        &layout.cache.join("results.tsv"),
        b"hash\tresources\narchive\t\n",
    );
    archive_shaders::write_prefilled(install, "complete").unwrap();
    write(
        &layout.programs,
        b"MPRPRG01\x00\x00\x00\x00\x00\x00\x00\x00",
    );
    write(&install.join("pipeline_keys.bin"), b"keys-0123456789");
    write(&install.join("pipeline_cache.bin"), b"cache");
    write(&install.join("xc3_boot.exe"), b"\x7fELFfixture-xc3-boot");

    write_shader_install_manifest(install, package_root, package);

    let harness_dir = install.join(WINDOWS_HARNESS_REL);
    write(
        &harness_dir.join("manifest.json"),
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
                "sha256": "b".repeat(64),
            }],
        }))
        .unwrap(),
    );

    let (_, scripts) = package_translator_identity(package_root, package);
    let stamp_harness = format!(
        "{}:{}",
        package.shader_harness.contract, package.shader_harness.source_digest
    );
    archive_shaders::write_stamp(
        &layout.stamp,
        &ShaderStamp {
            version: SHADER_STAMP_VERSION,
            harness: stamp_harness,
            archive: "bf3.ard".into(),
            archive_size: 7,
            archive_mtime_ns: 0,
            scripts,
            harness_file_identity: String::new(),
        },
    )
    .unwrap();

    write(
        &launcher_core::setup::prepare_signature::prepare_state_path(install),
        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
    );
    prepare_signature::write_signature_with_layout(
        GameKind::Xc3,
        install,
        &native_windows::native_executable(install, GameKind::Xc3),
        &prepare_layout(install, GameKind::Xc3),
    )
    .unwrap();
}

fn write_shader_package_state(
    install: &Path,
    package_root: &Path,
    package: &WindowsPackageManifest,
    current: bool,
) {
    let (harness, scripts) = package_translator_identity(package_root, package);
    let state_harness = if current {
        harness
    } else {
        // The state an earlier launcher wrote before the repair policy schema was part of the
        // identity.
        shader_harness_identity(&package.shader_harness)
    };
    write(
        &install.join(WINDOWS_SHADER_PACKAGE_REL),
        serde_json::to_vec_pretty(&serde_json::json!({
            "shader_harness": state_harness,
            "scripts": scripts,
        }))
        .unwrap(),
    );
}

fn attach_package_identity(install: &Path, package_root: &Path, package: &WindowsPackageManifest) {
    let mut manifest =
        launcher_core::platform::persistence::read_windows_install_manifest(install).unwrap();
    manifest.package = Some(
        native_windows::package_identity(package_root, package, GameKind::Xc3, install).unwrap(),
    );
    persist_windows_install_manifest(&SystemHostFs, install, &manifest).unwrap();
}

/// Add the complete translated shader cache, verified harness and preparation signature to an
/// already ready Windows XB3 install.
fn write_ready_shader_state(install: &Path, package_root: &Path, package: &WindowsPackageManifest) {
    let layout = shader_layout(install, GameKind::Xc3).unwrap();
    write(&layout.cache.join("archive.spv"), b"spv");
    write(
        &layout.cache.join("results.tsv"),
        b"hash\tresources\narchive\t\n",
    );
    archive_shaders::write_prefilled(install, "complete").unwrap();
    write(
        &layout.programs,
        b"MPRPRG01\x00\x00\x00\x00\x00\x00\x00\x00",
    );
    write(&install.join("pipeline_keys.bin"), b"keys-0123456789");
    write(&install.join("pipeline_cache.bin"), b"cache");

    let harness_dir = install.join(WINDOWS_HARNESS_REL);
    let harness_bytes = minimal_pe(0x8664, 2, 0, true);
    fs::create_dir_all(&harness_dir).unwrap();
    fs::write(
        harness_dir.join(&package.shader_harness.executable),
        &harness_bytes,
    )
    .unwrap();
    let harness_sha = sha256_bytes(&harness_bytes);
    write(
        &harness_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": 1,
            "contract": package.shader_harness.contract,
            "version": package.shader_harness.version,
            "source_digest": package.shader_harness.source_digest,
            "runtime_identifier": package.shader_harness.runtime_identifier,
            "executable": package.shader_harness.executable,
            "executable_sha256": harness_sha,
            "files": [{
                "path": package.shader_harness.executable,
                "size": harness_bytes.len(),
                "sha256": harness_sha,
            }],
        }))
        .unwrap(),
    );

    let (_, scripts) = package_translator_identity(package_root, package);
    let stamp_harness = format!(
        "{}:{}",
        package.shader_harness.contract, package.shader_harness.source_digest
    );
    archive_shaders::write_stamp(
        &layout.stamp,
        &ShaderStamp {
            version: SHADER_STAMP_VERSION,
            harness: stamp_harness,
            archive: "bf3.ard".into(),
            archive_size: 7,
            archive_mtime_ns: 0,
            scripts,
            harness_file_identity: String::new(),
        },
    )
    .unwrap();

    write(
        &launcher_core::setup::prepare_signature::prepare_state_path(install),
        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
    );
    prepare_signature::write_signature_with_layout(
        GameKind::Xc3,
        install,
        &native_windows::native_executable(install, GameKind::Xc3),
        &prepare_layout(install, GameKind::Xc3),
    )
    .unwrap();
}

#[test]
fn windows_xb3_boot_source_wiring_keeps_scene_hook_order_and_mouse_parity() {
    let _env = EnvGuard::empty();
    let root = repo_root();
    let cmake = fs::read_to_string(root.join("runtime-native/CMakeLists.txt")).unwrap();
    let xc3_block = {
        let start = cmake
            .find("if(\"xc3ns2\" IN_LIST NXRT_GAMES)")
            .expect("Windows XB3 runtime DLL block");
        let end = cmake[start..]
            .find("\n    endif()")
            .map(|offset| start + offset)
            .expect("Windows XB3 runtime DLL block end");
        &cmake[start..end]
    };
    assert!(
        xc3_block.contains("nxrt_xc3_boot_source(_nxrt_xc3_boot)"),
        "the Windows XB3 DLL must call the maintained boot source helper"
    );
    assert!(
        xc3_block.contains("\"${_nxrt_xc3_boot}\""),
        "the xc3_rt target must compile the generated patched boot source"
    );
    assert!(
        !xc3_block.contains("vendor/xc3/src/xc3_boot.cpp"),
        "the xc3_rt target must not compile the unpatched vendored boot body directly"
    );

    let dll_cmake =
        fs::read_to_string(root.join("runtime-native/cmake/windows_dll.cmake")).unwrap();
    assert!(dll_cmake.contains("function(nxrt_xc3_boot_source out)"));
    assert!(dll_cmake.contains("find_package(Python3 COMPONENTS Interpreter REQUIRED)"));
    let shot = dll_cmake
        .find("xc3_boot-shared-screenshot.diff")
        .expect("shared-screenshot patch name");
    let mouse = dll_cmake
        .find("xc3_boot-binding-engine-mouse.diff")
        .expect("binding-engine-mouse patch name");
    assert!(
        shot < mouse,
        "Windows must apply shared-screenshot before binding-engine-mouse"
    );
    assert!(
        dll_cmake.contains("--source \"${_shot_generated}\"")
            && dll_cmake.contains("--patch \"${_mouse_patch}\""),
        "the second patch must consume the first patch output in order"
    );

    let linux_build =
        fs::read_to_string(root.join("runtime-native/targets/xc3ns2/native/build_native_boot.sh"))
            .unwrap();
    let linux_shot = linux_build
        .find("xc3_boot-shared-screenshot.diff")
        .expect("Linux shared-screenshot patch");
    let linux_mouse = linux_build
        .find("xc3_boot-binding-engine-mouse.diff")
        .expect("Linux mouse patch");
    assert!(linux_shot < linux_mouse);

    // The vendored body still starts play mode before module mapping; the maintained patch moves
    // play::start after the module table loop. That ordering is what lets the XB3 scene hooks verify
    // the mapped guest main image and publish the fixed scene size.
    let vendor =
        fs::read_to_string(root.join("runtime-native/vendor/xc3/src/xc3_boot.cpp")).unwrap();
    let old_play_start = vendor
        .find("nxrt::play::start(po);")
        .expect("vendored play start");
    let module_loop = vendor
        .find("for (const ModEntry &g : module_table())")
        .expect("vendored module loop");
    assert!(
        old_play_start < module_loop,
        "the vendored source keeps the old pre-mapping play start that the patch corrects"
    );
    let shot_patch = fs::read_to_string(
        root.join("runtime-native/targets/xc3ns2/native/patches/xc3_boot-shared-screenshot.diff"),
    )
    .unwrap();
    assert!(shot_patch.contains("-nxrt::gfx::Renderer *g_renderer = nullptr;"));
    let mouse_patch =
        fs::read_to_string(root.join(
            "runtime-native/targets/xc3ns2/native/patches/xc3_boot-binding-engine-mouse.diff",
        ))
        .unwrap();
    assert!(mouse_patch.contains("-        nxrt::play::start(po);"));
    assert!(mouse_patch.contains("+        nxrt::play::start(po);"));
    assert!(mouse_patch.contains("play::start used to run before the module loop above"));
    assert!(mouse_patch.contains("nxrt::play::binding_output"));
    assert!(mouse_patch.contains("MouseCamera"));
}

#[test]
fn windows_and_linux_xb3_plans_share_the_shader_paths_and_boot_contract() {
    let _env = EnvGuard::empty();
    let windows_root = temp_dir("windows-xb3-plan");
    let linux_root = temp_dir("linux-xb3-plan");
    let windows_layout = ready_windows_xb3(&windows_root);
    let target = windows_layout.launch_target();
    let request = LaunchRequest {
        session_stamp: Some(301),
        language: Some("Japanese".into()),
        gfx: GfxMode::Window,
        ..LaunchRequest::default()
    };
    let windows_plan = NativeWindowsBackend::new().plan(&target, &request).unwrap();

    ready_linux_xb3(&linux_root);
    let linux_storage = StorageLayout::native_package_for(GameKind::Xc3, &linux_root);
    let linux_target = linux_storage.launch_target(InstallKind::Package);
    let linux_plan = Xb3NativeBackend::new()
        .plan(&linux_target, &request)
        .unwrap();

    // Both titles run from the install root and take the same content and shader cache paths.
    assert_eq!(windows_plan.cwd, windows_root);
    assert_eq!(linux_plan.cwd, linux_root);
    for (env_map, cwd, root) in [
        (&windows_plan.env, &windows_plan.cwd, &windows_root),
        (&linux_plan.env, &linux_plan.cwd, &linux_root),
    ] {
        assert_eq!(cwd, root);
        let env = |key: &str| env_map.get(key).map(String::as_str);
        assert_eq!(
            env("NXRT_FS_ROMFS"),
            Some(root.join("romfs").to_string_lossy().as_ref())
        );
        assert_eq!(
            env("NXRT_NVN_SHADER_CACHE"),
            Some(
                root.join("shader_cache")
                    .join("spirv")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(env("NXRT_NVN_FRONT_FACE_MODE"), Some("2"));
        assert_eq!(env("NXRT_SYSTEM_LANGUAGE"), Some("Japanese"));
        assert_eq!(env("XC2_301_BOOTPARAM"), Some("1"));
        assert_eq!(env("XC2_301_VAMM"), Some("1"));
        assert_eq!(env("NXRT_TITLE_DISPLAY_VERSION"), None);
        assert_eq!(env("NXRT_TITLE_SUPPORTED_LANGUAGES"), None);
        assert!(!env_map.contains_key("NXRT_AM_RESOLUTION"));
        assert!(!env_map.contains_key("NXRT_GFX_RENDER_SCALE"));
    }

    // The Windows Play plan, Windows Setup layout and Linux layout all point at the same cache;
    // only the runtime-discovered block inbox is platform-specific.
    let windows_shader = shader_layout(&windows_root, GameKind::Xc3).unwrap();
    let linux_shader = ArchiveShaderLayout::resolve_for(GameKind::Xc3, &linux_root).unwrap();
    assert_eq!(
        windows_shader.cache,
        windows_root.join("shader_cache/spirv")
    );
    assert_eq!(linux_shader.cache, linux_root.join("shader_cache/spirv"));
    assert_eq!(
        windows_plan
            .env
            .get("NXRT_NVN_SHADER_CACHE")
            .map(String::as_str),
        Some(windows_shader.cache.to_string_lossy().as_ref())
    );
    assert_eq!(
        windows_plan
            .env
            .get("NXRT_NVN_DUMP_MISSING")
            .map(String::as_str),
        Some(windows_shader.missing.to_string_lossy().as_ref())
    );
    assert_eq!(
        windows_shader.missing,
        windows_root.join(native_windows::WINDOWS_SHADER_MISSING_REL)
    );
    assert_eq!(
        linux_plan
            .env
            .get("NXRT_NVN_DUMP_MISSING")
            .map(String::as_str),
        Some(linux_shader.missing.to_string_lossy().as_ref())
    );
    assert_ne!(
        windows_shader.missing.strip_prefix(&windows_root).unwrap(),
        linux_shader.missing.strip_prefix(&linux_root).unwrap(),
        "the Windows runtime inbox is the intentional platform path difference"
    );

    // The preparation working directory is the Play working directory on both targets, so the
    // launcher readiness check and the runtime resolve the same pipeline_keys.bin and cache.
    let windows_prepare = prepare_layout(&windows_root, GameKind::Xc3);
    assert_eq!(windows_prepare.work_dir, windows_plan.cwd);
    assert!(windows_prepare.runtime_library.is_some());
    let linux_prepare = PrepareLayout::for_work_dir(prepare_signature::runtime_work_dir(
        GameKind::Xc3,
        &linux_root,
    ));
    assert_eq!(linux_prepare.work_dir, linux_plan.cwd);
    assert!(linux_prepare.runtime_library.is_none());
    for (work, root) in [
        (&windows_prepare.work_dir, &windows_root),
        (&linux_prepare.work_dir, &linux_root),
    ] {
        let (keys, cache) = prepare_signature::prepare_paths_with_work_dir(work, root);
        assert_eq!(keys, root.join("pipeline_keys.bin"));
        assert_eq!(cache, root.join("pipeline_cache.bin"));
    }
}

#[test]
fn windows_xb3_play_plan_gates_the_package_repair_state_and_persisted_cache() {
    let root = temp_dir("xb3-plan-readiness");
    let package_root = root.join("pkg");
    let install = root.join("install");
    let package = synthetic_package(&package_root);
    let layout = ready_windows_xb3(&install);
    attach_package_identity(&install, &package_root, &package);
    write_ready_shader_state(&install, &package_root, &package);

    let target = layout.launch_target();
    let request = LaunchRequest {
        session_stamp: Some(307),
        language: Some("Japanese".into()),
        gfx: GfxMode::Window,
        ..LaunchRequest::default()
    };
    let _env = EnvGuard::package(&package_root);

    // A Play plan with a discoverable package must use the public readiness predicate and refuse
    // an installation whose one-time shader repair policy has not run.
    write_shader_package_state(&install, &package_root, &package, false);
    let stale = NativeWindowsBackend::new()
        .plan(&target, &request)
        .expect_err("a stale shader repair record must block Play");
    let stale = stale.to_string();
    assert!(stale.contains("not ready for Play"), "{stale}");
    assert!(stale.contains("shader repair policy"), "{stale}");

    // After the shader step records the current repair identity the same plan succeeds and finds
    // the verified harness beside the executable.
    write_shader_package_state(&install, &package_root, &package, true);
    let plan = NativeWindowsBackend::new().plan(&target, &request).unwrap();
    assert_eq!(
        plan.env.get("NXRT_NVN_SHADER_CACHE").map(String::as_str),
        Some(
            install
                .join("shader_cache/spirv")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        plan.env.get("NXRT_NVN_SHADER_HARNESS").map(String::as_str),
        Some(
            install
                .join(WINDOWS_HARNESS_REL)
                .join(&package.shader_harness.executable)
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        plan.env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
        Some("2")
    );

    // A missing persisted pipeline cache is not playable maintenance; the public plan asks for
    // Setup instead of letting Play rebuild the prepared pipelines on demand.
    let cache_path = install.join("pipeline_cache.bin");
    let cache_bytes = fs::read(&cache_path).unwrap();
    fs::remove_file(&cache_path).unwrap();
    let missing = NativeWindowsBackend::new()
        .plan(&target, &request)
        .expect_err("a missing persisted pipeline cache must block Play");
    let missing = missing.to_string();
    assert!(missing.contains("pipeline_cache.bin"), "{missing}");
    fs::write(&cache_path, cache_bytes).unwrap();
    assert!(NativeWindowsBackend::new().plan(&target, &request).is_ok());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn windows_xb3_repair_policy_gates_play_once_and_then_reuses_the_prepared_cache() {
    let root = temp_dir("xb3-repair-readiness");
    let package_root = root.join("pkg");
    let install = root.join("install");
    let package = synthetic_package(&package_root);
    write_repair_readiness_install(&install, &package_root, &package);

    let _env = EnvGuard::package(&package_root);
    let expected = package_translator_identity(&package_root, &package);
    assert!(
        expected.0.starts_with("repair=1|"),
        "the translator identity carries the current repair policy schema"
    );

    write_shader_package_state(&install, &package_root, &package, false);
    let stale = shader_readiness(&install, GameKind::Xc3);
    assert!(
        matches!(&stale, PrepareReadiness::Stale(detail) if detail.contains("shader repair policy")),
        "an installation from the previous repair policy must require one shader step run: {stale:?}"
    );
    assert!(!shaders_complete(&install, GameKind::Xc3));

    write_shader_package_state(&install, &package_root, &package, true);
    let state_path = install.join(WINDOWS_SHADER_PACKAGE_REL);
    let state_before = fs::read(&state_path).unwrap();
    assert_eq!(
        shader_readiness(&install, GameKind::Xc3),
        PrepareReadiness::Ready
    );
    assert!(shaders_complete(&install, GameKind::Xc3));
    assert_eq!(
        shader_readiness(&install, GameKind::Xc3),
        PrepareReadiness::Ready,
        "the current repair policy identity is reusable on the next Play"
    );
    assert_eq!(
        fs::read(&state_path).unwrap(),
        state_before,
        "a readiness query never rewrites the one-time repair state"
    );

    // Play growth of the recorded pipeline keys is maintenance, not a stale installation; the
    // runtime prepares the new entries during the next launch.
    use std::io::Write as _;
    let keys_path = install.join("pipeline_keys.bin");
    let keys_before = fs::read(&keys_path).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&keys_path)
        .unwrap()
        .write_all(b"new-key")
        .unwrap();
    let growth = shader_readiness(&install, GameKind::Xc3);
    assert!(
        matches!(&growth, PrepareReadiness::Maintenance(_)),
        "Play-added pipeline keys must stay playable: {growth:?}"
    );
    assert!(growth.playable());
    assert!(shaders_complete(&install, GameKind::Xc3));

    // A disappeared persisted pipeline cache is not playable maintenance: it asks for a forced
    // prepare instead of silently recompiling the prepared pipelines during Play.
    let cache_path = install.join("pipeline_cache.bin");
    let cache_bytes = fs::read(&cache_path).unwrap();
    fs::remove_file(&cache_path).unwrap();
    let missing = shader_readiness(&install, GameKind::Xc3);
    assert!(
        matches!(&missing, PrepareReadiness::Stale(detail) if detail.contains("pipeline_cache.bin")),
        "a missing persisted pipeline cache must invalidate readiness: {missing:?}"
    );
    assert!(!missing.playable());
    assert!(prepare_signature::pipeline_cache_missing_with_layout(
        GameKind::Xc3,
        &install,
        &prepare_layout(&install, GameKind::Xc3)
    ));
    fs::write(&cache_path, cache_bytes).unwrap();
    fs::write(&keys_path, keys_before).unwrap();
    assert_eq!(
        shader_readiness(&install, GameKind::Xc3),
        PrepareReadiness::Ready
    );
    let _ = fs::remove_dir_all(root);
}
