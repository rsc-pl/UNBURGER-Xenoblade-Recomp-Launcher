// SPDX-License-Identifier: GPL-3.0-or-later
//! Effective per-title launch environment and precedence on the native Linux and Windows targets.
//!
//! The native plans for all four titles must apply the shared retail base switches while leaving each
//! title's own control-data facts to its runtime profile. Xenoblade 1 Definitive Edition enforces its
//! 2.0.0 display version against its add-on's `dlcver.bin`; injecting Xenoblade 2's 3.0.1 value or
//! language mask makes it fail with 2162-0102. The Xenoblade 2 Switch 2 upgrade pack is never offered
//! as ordinary add-on content. `launch.env` and explicit overrides still win in the same order on both
//! targets, and Wine/Proton or POSIX loader variables never reach a native process.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::native_linux::NativeLinuxBackend;
use launcher_core::backend::xb1_native::Xb1NativeBackend;
use launcher_core::backend::xb3_native::Xb3NativeBackend;
use launcher_core::backend::xcx_native::XcxNativeBackend;
use launcher_core::backend::{
    BackendId, ExecutionBackend, GfxMode, InstallKind, LaunchPlan, LaunchRequest,
};
use launcher_core::game::GameKind;
use launcher_core::platform::fs::SystemHostFs;
use launcher_core::platform::manifests::{
    AbiSection, ArtifactSection, LiftSection, RuntimeDll, RuntimeImportLib, RuntimeMap,
    RuntimeSection, WindowsInstallManifest,
};
use launcher_core::platform::native_windows::{NativeWindowsBackend, NativeWindowsLayout};
use launcher_core::platform::persistence::persist_windows_install_manifest;
use launcher_core::platform::toolchain::sha256_bytes;
use launcher_core::setup::{archive_shaders, native_artifacts, xb1, xb3, xcx};
use launcher_core::storage::StorageLayout;

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-window-profiles-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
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

fn title_prefix(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xc2",
        GameKind::Xc3 => "xc3",
        GameKind::Xc1 => "xc1",
        GameKind::Xcx => "xcx",
    }
}

/// A ready native Windows install: modules, RomFS, patched ExeFS input, lift evidence, shared
/// manifest and the per-title native artifact identity the backend checks before planning.
fn ready_windows_install_for(root: &Path, game: GameKind) -> NativeWindowsLayout {
    let profile = game.profile();
    let prefix = title_prefix(game);
    let layout = NativeWindowsLayout::for_game(game, root);
    fs::create_dir_all(&layout.exefs).unwrap();
    for module in profile.modules {
        fs::write(layout.exefs.join(module), format!("module-{module}")).unwrap();
    }
    fs::create_dir_all(&layout.romfs).unwrap();
    match profile.romfs_archive {
        Some(archive) => fs::write(layout.romfs.join(archive), b"archive").unwrap(),
        None => {
            fs::create_dir_all(layout.romfs.join("map")).unwrap();
            fs::write(layout.romfs.join("map").join("ma01a.wilay"), b"map").unwrap();
        }
    }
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
    let lift = native_artifacts::lift_inputs_hash(&root.join("app"), &layout.exefs, &sites);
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

fn windows_plan(
    game: GameKind,
    root: &Path,
    request: LaunchRequest,
) -> (NativeWindowsLayout, LaunchPlan) {
    let layout = ready_windows_install_for(root, game);
    let target = layout.launch_target();
    let native = NativeWindowsBackend::new().plan(&target, &request).unwrap();
    let plan = LaunchPlan {
        backend: BackendId::NativeWindows,
        program: native.program,
        args: native.args,
        cwd: native.cwd,
        env: native.env,
        env_remove: native.env_remove,
        notes: native.notes,
    };
    (layout, plan)
}

/// A ready native Linux install for the per-title backends. Each title uses its own executable,
/// manifest path, ExeFS staging tree and RomFS archive.
fn ready_linux_install_for(root: &Path, game: GameKind) {
    let profile = game.profile();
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
    match game {
        GameKind::Xc3 => fs::write(root.join("romfs").join("bf3.ard"), b"bf3").unwrap(),
        GameKind::Xc2 => fs::write(root.join("romfs").join("bf2.ard"), b"bf2").unwrap(),
        GameKind::Xcx => fs::write(root.join("romfs").join("sts.ard"), b"sts").unwrap(),
        GameKind::Xc1 => {
            fs::create_dir_all(root.join("romfs").join("map")).unwrap();
            fs::write(root.join("romfs").join("map").join("ma01a.wilay"), b"map").unwrap();
        }
    }
    let boot = b"\x7fELF\x02\x01\x01\x00native";
    let executable = root.join(profile.executable);
    fs::write(&executable, boot).unwrap();
    let manifest_rel = match game {
        GameKind::Xc2 => "build/native/install-manifest.json",
        GameKind::Xc3 => xb3::XB3_NATIVE_MANIFEST_REL,
        GameKind::Xc1 => xb1::XB1_NATIVE_MANIFEST_REL,
        GameKind::Xcx => xcx::XCX_NATIVE_MANIFEST_REL,
    };
    let manifest = root.join(manifest_rel);
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        format!(
            r#"{{"version":1,"lift":{{"main":"done"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{},"sha256":"{}"}}}}"#,
            boot.len(),
            sha256_bytes(boot)
        ),
    )
    .unwrap();
}

fn linux_plan(game: GameKind, root: &Path, request: LaunchRequest) -> (PathBuf, LaunchPlan) {
    ready_linux_install_for(root, game);
    let layout = StorageLayout::native_package_for(game, root);
    let target = layout.launch_target(InstallKind::Package);
    let plan = match game {
        GameKind::Xc2 => {
            let backend = NativeLinuxBackend::new();
            backend.prepare(&target).unwrap();
            backend.plan(&target, &request).unwrap()
        }
        GameKind::Xc3 => Xb3NativeBackend::new().plan(&target, &request).unwrap(),
        GameKind::Xc1 => Xb1NativeBackend::new().plan(&target, &request).unwrap(),
        GameKind::Xcx => XcxNativeBackend::new().plan(&target, &request).unwrap(),
    };
    (root.to_path_buf(), plan)
}

fn add_title_dlc(root: &Path, game: GameKind) -> PathBuf {
    match game {
        GameKind::Xc2 => {
            // The normalized view holds one direct add-on. The raw folder also carries the
            // Switch 2 upgrade pack, which is part of the base game data and must not be offered
            // as a separate add-on.
            let normalized = root.join("game/dlc-301");
            let direct = normalized.join("0100e95004038000/romfs");
            fs::create_dir_all(&direct).unwrap();
            fs::write(direct.join("bf2.ard"), b"dlc").unwrap();
            let raw_upgrade = root.join("nup_dump/dlc/0100e95004039062/romfs");
            fs::create_dir_all(&raw_upgrade).unwrap();
            fs::write(raw_upgrade.join("bf2.ard"), b"upgrade").unwrap();
            let raw_direct = root.join("nup_dump/dlc/0100e95004038000/romfs");
            fs::create_dir_all(&raw_direct).unwrap();
            fs::write(raw_direct.join("bf2.ard"), b"dlc").unwrap();
            normalized
        }
        GameKind::Xc3 => {
            let dlc = root.join("dump/dlc/010074f013262002/romfs");
            fs::create_dir_all(&dlc).unwrap();
            fs::write(dlc.join("bf3.ard"), b"dlc").unwrap();
            root.join("dump/dlc")
        }
        GameKind::Xc1 => {
            let dlc = root.join("nup_dump/dlc/0100ff500e34b001/romfs");
            fs::create_dir_all(&dlc).unwrap();
            fs::write(dlc.join("dlcver.bin"), b"DLC").unwrap();
            root.join("nup_dump/dlc")
        }
        GameKind::Xcx => {
            let dlc = root.join("dump/dlc/0100453019aaa002/romfs");
            fs::create_dir_all(&dlc).unwrap();
            fs::write(dlc.join("sts.ard"), b"dlc").unwrap();
            root.join("dump/dlc")
        }
    }
}

fn request() -> LaunchRequest {
    LaunchRequest {
        session_stamp: Some(101),
        language: Some("Japanese".into()),
        gfx: GfxMode::Window,
        ..LaunchRequest::default()
    }
}

const XC2_DISPLAY_VERSION: &str = "3.0.1";
const XC2_LANGUAGE_MASK: &str =
    "Japanese,BritishEnglish,French,German,Italian,Spanish,Chinese,Taiwanese,Korean,SimplifiedChinese,TraditionalChinese";

#[test]
fn effective_title_profile_matrix_keeps_title_facts_and_dlc_per_title() {
    for game in GameKind::ALL {
        let windows_root = temp_dir(&format!("windows-matrix-{game}"));
        let linux_root = temp_dir(&format!("linux-matrix-{game}"));
        let windows_dlc = add_title_dlc(&windows_root, game);
        let linux_dlc = add_title_dlc(&linux_root, game);

        let (_, windows) = windows_plan(game, &windows_root, request());
        let (_, linux) = linux_plan(game, &linux_root, request());

        for (platform, plan) in [("windows", &windows), ("linux", &linux)] {
            let env = &plan.env;
            if game == GameKind::Xc2 {
                assert_eq!(
                    env.get("NXRT_TITLE_DISPLAY_VERSION").map(String::as_str),
                    Some(XC2_DISPLAY_VERSION),
                    "{platform} {game} keeps the Xenoblade 2 display version"
                );
                assert_eq!(
                    env.get("NXRT_TITLE_SUPPORTED_LANGUAGES")
                        .map(String::as_str),
                    Some(XC2_LANGUAGE_MASK),
                    "{platform} {game} keeps the Xenoblade 2 language mask"
                );
            } else {
                assert!(
                    !env.contains_key("NXRT_TITLE_DISPLAY_VERSION"),
                    "{platform} {game} must leave the display version to its runtime title profile"
                );
                assert!(
                    !env.contains_key("NXRT_TITLE_SUPPORTED_LANGUAGES"),
                    "{platform} {game} must leave the language mask to its runtime title profile"
                );
            }
            assert_eq!(
                env.get("NXRT_SYSTEM_LANGUAGE").map(String::as_str),
                Some("Japanese"),
                "{platform} {game} uses the Japanese language slot"
            );
            let aoc = env
                .get("NXRT_AOC_DIR")
                .unwrap_or_else(|| panic!("{platform} {game} must point at its add-on root"));
            let expected = if platform == "windows" {
                &windows_dlc
            } else {
                &linux_dlc
            };
            assert_eq!(
                Path::new(aoc),
                expected.as_path(),
                "{platform} {game} add-on root"
            );
            if game == GameKind::Xc2 {
                assert!(
                    !aoc.contains("0100e95004039062"),
                    "{platform} {game} must not select the Switch 2 upgrade pack as add-on content"
                );
            }
        }

        // The Windows shared base set keeps the no-flip front face for Xenoblade 3 and Xenoblade 1.
        // Xenoblade X leaves the value to its own title defaults on Linux; if Windows supplies it,
        // it must be the same no-flip value.
        if let Some(value) = windows.env.get("NXRT_NVN_FRONT_FACE_MODE") {
            assert_eq!(value, "2", "windows {game} front-face mode");
        }
        if matches!(game, GameKind::Xc2 | GameKind::Xc3 | GameKind::Xc1) {
            assert_eq!(
                linux
                    .env
                    .get("NXRT_NVN_FRONT_FACE_MODE")
                    .map(String::as_str),
                Some("2"),
                "linux {game} front-face mode"
            );
        }
    }
}

#[test]
fn launch_env_and_extra_env_override_in_the_same_order_on_both_targets() {
    for game in GameKind::ALL {
        let windows_root = temp_dir(&format!("windows-precedence-{game}"));
        let linux_root = temp_dir(&format!("linux-precedence-{game}"));

        // The config bridge hands the plan the entries it read from launch.env. Extra runner
        // overrides are applied after both the base set and launch.env.
        let mut launch_env = BTreeMap::new();
        launch_env.insert(
            "NXRT_PROCESS_SYSTEM_RESOURCE_SIZE".to_string(),
            "0x1000".to_string(),
        );
        launch_env.insert("NXRT_NVN_FRONT_FACE_MODE".to_string(), "1".to_string());
        launch_env.insert("WINEPREFIX".to_string(), "/stale/prefix".to_string());
        launch_env.insert("LD_PRELOAD".to_string(), "/stale/lib.so".to_string());
        launch_env.insert(
            "NXRT_TITLE_DISPLAY_VERSION".to_string(),
            "2.0.0".to_string(),
        );
        let mut extra_env = BTreeMap::new();
        extra_env.insert("NXRT_MEMORY_LIMIT_GB".to_string(), "12".to_string());
        extra_env.insert("LD_LIBRARY_PATH".to_string(), "/stale/lib".to_string());
        let mut req = request();
        req.launch_env = launch_env;
        req.extra_env = extra_env;

        let (_, windows) = windows_plan(game, &windows_root, req.clone());
        let (_, linux) = linux_plan(game, &linux_root, req);

        for (platform, plan) in [("windows", &windows), ("linux", &linux)] {
            let env = &plan.env;
            assert_eq!(
                env.get("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE")
                    .map(String::as_str),
                Some("0x1000"),
                "{platform} {game}: launch.env overrides the base resource size"
            );
            assert_eq!(
                env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
                Some("1"),
                "{platform} {game}: launch.env overrides the front-face default"
            );
            assert_eq!(
                env.get("NXRT_MEMORY_LIMIT_GB").map(String::as_str),
                Some("12"),
                "{platform} {game}: explicit overrides beat launch.env"
            );
            assert_eq!(
                env.get("NXRT_TITLE_DISPLAY_VERSION").map(String::as_str),
                Some("2.0.0"),
                "{platform} {game}: an explicit launch.env value is respected"
            );
            assert!(!env.contains_key("WINEPREFIX"), "{platform} {game}");
            assert!(!env.contains_key("XC2_SHADER_HARNESS"), "{platform} {game}");
        }
        // The Windows plan removes POSIX loader variables even when launch.env or an override
        // carries them; the Linux plan keeps its own loader environment.
        assert!(!windows.env.contains_key("LD_PRELOAD"));
        assert!(!windows.env.contains_key("LD_LIBRARY_PATH"));
        assert!(!windows.env.contains_key("LD_AUDIT"));
        let _ = fs::remove_dir_all(windows_root);
        let _ = fs::remove_dir_all(linux_root);
    }
}

#[test]
fn windows_plan_keeps_xc2_title_facts_on_xc2_only_when_no_launch_env_overrides_them() {
    let root = temp_dir("windows-title-facts");
    for game in GameKind::ALL {
        let install = root.join(game.id());
        let (_, plan) = windows_plan(game, &install, request());
        match game {
            GameKind::Xc2 => {
                assert_eq!(
                    plan.env
                        .get("NXRT_TITLE_DISPLAY_VERSION")
                        .map(String::as_str),
                    Some(XC2_DISPLAY_VERSION)
                );
                assert_eq!(
                    plan.env
                        .get("NXRT_TITLE_SUPPORTED_LANGUAGES")
                        .map(String::as_str),
                    Some(XC2_LANGUAGE_MASK)
                );
            }
            _ => {
                assert!(!plan.env.contains_key("NXRT_TITLE_DISPLAY_VERSION"));
                assert!(!plan.env.contains_key("NXRT_TITLE_SUPPORTED_LANGUAGES"));
            }
        }
        assert!(!plan.env.keys().any(|key| key.starts_with("PROTON_")
            || key.starts_with("WINE")
            || key.starts_with("STEAM_COMPAT_")));
        assert!(!plan.env.contains_key("LD_AUDIT"));
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn headless_prepare_commands_keep_each_title_profile_and_front_face_policy() {
    let root = temp_dir("prepare-env");
    for game in GameKind::ALL {
        let install = root.join(game.id());
        ready_linux_install_for(&install, game);
        let exe = install.join(game.profile().executable);
        let log = install.join("work/native/logs/prepare.log");
        let command = match game {
            GameKind::Xc2 => archive_shaders::native_prepare_command(&install, &exe, &log, false),
            GameKind::Xc3 => archive_shaders::xb3_prepare_command(&install, &exe, &log, false),
            GameKind::Xc1 => xb1::xb1_prepare_command(&install, &exe, &log, false),
            GameKind::Xcx => xcx::xcx_prepare_command(&install, &exe, &log, false),
        };
        assert!(command.args.iter().any(|arg| arg == "--prepare-shaders"));
        let env: BTreeMap<&str, &str> = command
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        if game == GameKind::Xc2 {
            assert_eq!(
                env.get("NXRT_TITLE_DISPLAY_VERSION").copied(),
                Some(XC2_DISPLAY_VERSION)
            );
            assert_eq!(
                env.get("NXRT_TITLE_SUPPORTED_LANGUAGES").copied(),
                Some(XC2_LANGUAGE_MASK)
            );
        } else {
            assert!(
                !env.contains_key("NXRT_TITLE_DISPLAY_VERSION"),
                "{game} prepare must not inject Xenoblade 2's display version"
            );
            assert!(
                !env.contains_key("NXRT_TITLE_SUPPORTED_LANGUAGES"),
                "{game} prepare must not inject Xenoblade 2's language mask"
            );
        }
        match game {
            GameKind::Xc2 | GameKind::Xc3 | GameKind::Xc1 => {
                assert_eq!(env.get("NXRT_NVN_FRONT_FACE_MODE").copied(), Some("2"))
            }
            GameKind::Xcx => {
                assert!(!env.contains_key("NXRT_NVN_FRONT_FACE_MODE"));
            }
        }
        assert!(!env
            .keys()
            .any(|key| key.starts_with("WINE") || key.starts_with("PROTON")));
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn xb2_upgrade_pack_alone_is_not_exposed_as_add_on_content() {
    // A raw DLC tree holding only the Switch 2 upgrade pack has no direct add-on.
    let root = temp_dir("xb2-upgrade-only");
    let upgrade = root.join("nup_dump/dlc/0100e95004039062/romfs");
    fs::create_dir_all(&upgrade).unwrap();
    fs::write(upgrade.join("bf2.ard"), b"upgrade").unwrap();
    assert_eq!(
        launcher_core::platform::native_windows::windows_aoc_dir(&root, GameKind::Xc2),
        None
    );
    // The same tree with a direct add-on exposes the raw folder, never the upgrade pack alone.
    let direct = root.join("nup_dump/dlc/0100e95004038000/romfs");
    fs::create_dir_all(&direct).unwrap();
    fs::write(direct.join("bf2.ard"), b"dlc").unwrap();
    assert_eq!(
        launcher_core::platform::native_windows::windows_aoc_dir(&root, GameKind::Xc2),
        Some(root.join("nup_dump/dlc"))
    );
    let _ = fs::remove_dir_all(root);
}
