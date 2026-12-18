// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows XB1 startup contract: each title keeps its own control-data facts.
//!
//! The shared native Windows base environment is the measured Xenoblade 2 retail set. Its
//! title-profile entries (`NXRT_TITLE_DISPLAY_VERSION` and `NXRT_TITLE_SUPPORTED_LANGUAGES`)
//! must not replace another title's own facts. Xenoblade 1 Definitive Edition enforces display
//! version `2.0.0`: the add-on's `dlcver.bin` carries `2.0.0`, and the game raises
//! `ShowUnacceptableAddOnContentForUpgradeVersionError` (2162-0102, result `0xcca2`) when
//! `GetDisplayVersion` disagrees.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::backend::{GfxMode, LaunchRequest};
use launcher_core::game::GameKind;
use launcher_core::platform::fs::SystemHostFs;
use launcher_core::platform::manifests::{
    AbiSection, ArtifactSection, LiftSection, RuntimeDll, RuntimeImportLib, RuntimeMap,
    RuntimeSection, WindowsInstallManifest,
};
use launcher_core::platform::native_windows::{
    NativeWindowsBackend, NativeWindowsLayout, NativeWindowsPlan,
};
use launcher_core::platform::persistence::persist_windows_install_manifest;
use launcher_core::platform::toolchain::sha256_bytes;
use launcher_core::setup::xb1::{self, Xb1Gfx};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-windows-xb1-startup-{}-{tag}-{}",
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

fn ready_windows_install_for(
    root: &Path,
    game: GameKind,
) -> (NativeWindowsLayout, WindowsInstallManifest) {
    let profile = game.profile();
    let prefix = title_prefix(game);
    let layout = NativeWindowsLayout::for_game(game, root);
    fs::create_dir_all(&layout.exefs).unwrap();
    for module in profile.modules {
        fs::write(layout.exefs.join(module), format!("module-{module}")).unwrap();
    }
    fs::create_dir_all(&layout.romfs).unwrap();
    match profile.romfs_archive {
        Some(archive) => {
            fs::write(layout.romfs.join(archive), b"archive").unwrap();
        }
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
    (layout, manifest)
}

fn plan_for(game: GameKind, root: &Path, request: LaunchRequest) -> NativeWindowsPlan {
    let (layout, manifest) = ready_windows_install_for(root, game);
    persist_windows_install_manifest(&SystemHostFs, root, &manifest).unwrap();
    let target = layout.launch_target();
    NativeWindowsBackend::new().plan(&target, &request).unwrap()
}

#[test]
fn windows_xb1_plan_leaves_display_version_to_the_title_profile() {
    let root = temp_dir("xb1-plan");
    let plan = plan_for(
        GameKind::Xc1,
        &root,
        LaunchRequest {
            session_stamp: Some(23),
            gfx: GfxMode::Window,
            language: Some("Japanese".into()),
            ..LaunchRequest::default()
        },
    );
    let env = &plan.env;
    assert_eq!(
        env.get("NXRT_SYSTEM_LANGUAGE").map(String::as_str),
        Some("Japanese")
    );
    assert_eq!(
        env.get("NXRT_FS_ROMFS").map(String::as_str),
        Some(root.join("romfs").to_string_lossy().as_ref())
    );
    // The XB1 runtime registers display version 2.0.0 and its nine-language mask in its own
    // title facts. The XC2 base set must not replace either value with 3.0.1 or the 12-language
    // mask: GetDisplayVersion would then disagree with dlcver.bin and the game would raise
    // 2162-0102.
    assert!(
        !env.contains_key("NXRT_TITLE_DISPLAY_VERSION"),
        "the Windows XB1 plan must not override the title display version: {:?}",
        env.get("NXRT_TITLE_DISPLAY_VERSION")
    );
    assert!(
        !env.contains_key("NXRT_TITLE_SUPPORTED_LANGUAGES"),
        "the Windows XB1 plan must not override the title language mask"
    );
    // The shared measured base switches remain present.
    assert_eq!(
        env.get("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE")
            .map(String::as_str),
        Some("0x6000000")
    );
    assert_eq!(
        env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
        Some("2")
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn windows_plans_keep_xc2_title_facts_on_xc2_only() {
    let root = temp_dir("xc2-plan");
    let plan = plan_for(
        GameKind::Xc2,
        &root,
        LaunchRequest {
            session_stamp: Some(24),
            ..LaunchRequest::default()
        },
    );
    assert_eq!(
        plan.env
            .get("NXRT_TITLE_DISPLAY_VERSION")
            .map(String::as_str),
        Some("3.0.1"),
        "XC2 keeps its measured display version"
    );
    assert!(plan
        .env
        .get("NXRT_TITLE_SUPPORTED_LANGUAGES")
        .is_some_and(|value| value.contains("BritishEnglish")));
    let _ = fs::remove_dir_all(root);

    for game in [GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
        let root = temp_dir(&format!("title-facts-{game}"));
        let plan = plan_for(
            game,
            &root,
            LaunchRequest {
                session_stamp: Some(25),
                ..LaunchRequest::default()
            },
        );
        assert!(
            !plan.env.contains_key("NXRT_TITLE_DISPLAY_VERSION"),
            "{game} must not inherit XC2's display version"
        );
        assert!(
            !plan.env.contains_key("NXRT_TITLE_SUPPORTED_LANGUAGES"),
            "{game} must not inherit XC2's language mask"
        );
        assert_eq!(
            plan.env
                .get("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE")
                .map(String::as_str),
            Some("0x6000000"),
            "{game} keeps the shared base environment"
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn windows_xb1_explicit_launch_env_still_wins() {
    let root = temp_dir("xb1-launch-env");
    fs::write(
        root.join("launch.env"),
        b"NXRT_TITLE_DISPLAY_VERSION=2.0.0\n",
    )
    .unwrap();
    let plan = plan_for(
        GameKind::Xc1,
        &root,
        LaunchRequest {
            session_stamp: Some(26),
            ..LaunchRequest::default()
        },
    );
    assert_eq!(
        plan.env
            .get("NXRT_TITLE_DISPLAY_VERSION")
            .map(String::as_str),
        Some("2.0.0")
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn xb1_setup_ini_and_native_plan_do_not_pin_the_xc2_display_version() {
    let root = temp_dir("xb1-ini-plan");
    let ini = xb1::ensure_xb1_nxrt_ini(&root)
        .unwrap()
        .expect("ini written");
    assert_eq!(ini, root.join("nxrt.ini"));
    let text = fs::read_to_string(&ini).unwrap();
    assert!(text.contains("language = Japanese"), "{text}");
    assert!(!text.contains("display_version"), "{text}");

    // The Linux XB1 plan, reused for the Windows shader preparation command, carries neither
    // XC2 title fact: the runtime title facts own both values.
    let patched = root.join(xb1::XB1_PATCHED_EXEFS_REL);
    fs::create_dir_all(&patched).unwrap();
    for module in GameKind::Xc1.profile().modules {
        fs::write(patched.join(module), b"patched").unwrap();
    }
    fs::write(
        root.join(xb1::XB1_EXECUTABLE),
        b"\x7fELF\x02\x01\x01\x00native",
    )
    .unwrap();
    let manifest = root.join(xb1::XB1_NATIVE_MANIFEST_REL);
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(&manifest, br#"{"version":1,"link":"0123456789abcdef"}"#).unwrap();
    let plan = xb1::boot_plan(&root, Xb1Gfx::Window, 27);
    assert!(plan.ready(), "{:?}", plan.missing);
    assert!(!plan.env.contains_key("NXRT_TITLE_DISPLAY_VERSION"));
    assert!(!plan.env.contains_key("NXRT_TITLE_SUPPORTED_LANGUAGES"));
    assert_eq!(
        plan.env.get("NXRT_SYSTEM_LANGUAGE").map(String::as_str),
        Some("Japanese")
    );
    let _ = fs::remove_dir_all(root);
}
