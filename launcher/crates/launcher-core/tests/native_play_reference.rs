// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Play plan contract: the native Play plan must be the working boot contract, not the
//! Wine-shaped prefill contract.
//!
//! The unchanged `xc2_boot` builds every module path as `exefs + "\" + module` and calls
//! `std::_Exit(2)` when the file is missing. On Linux that only resolves when the process runs
//! from `<install>/work/native` with `--exefs exefs` and the literal `exefs\<module>` links the
//! build script creates. This test pins the whole native plan (program, argv, cwd, env, links) so a
//! future edit cannot silently go back to an absolute POSIX `--exefs`.

use std::fs;
use std::path::PathBuf;

use launcher_core::backend::native_linux::NativeLinuxBackend;
use launcher_core::backend::{ExecutionBackend, InstallKind, LaunchRequest};
use launcher_core::setup::native_artifacts::MODULES;
use launcher_core::storage::StorageLayout;

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(tag: &str) -> TempRoot {
    let root =
        std::env::temp_dir().join(format!("xc2-native-reference-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    TempRoot(root)
}

/// ELF64 header + one SHT_NOTE section carrying a GNU build-id, so the fixture has the same
/// identity fields the native build script writes and `elf_identity` can read it.
fn elf_with_build_id(build_id: &[u8]) -> Vec<u8> {
    let note_namesz: u32 = 4;
    let note_descsz = build_id.len() as u32;
    let note_len = 12 + note_namesz as usize + note_descsz as usize;
    let note_offset = 64_usize;
    let sh_offset = note_offset + note_len;
    let mut data = vec![0_u8; sh_offset + 64];
    data[..4].copy_from_slice(b"\x7fELF");
    data[4] = 2;
    data[5] = 1;
    data[6] = 1;
    data[16..18].copy_from_slice(&2_u16.to_le_bytes());
    data[18..20].copy_from_slice(&62_u16.to_le_bytes());
    data[20..24].copy_from_slice(&1_u32.to_le_bytes());
    data[40..48].copy_from_slice(&(sh_offset as u64).to_le_bytes());
    data[52..54].copy_from_slice(&64_u16.to_le_bytes());
    data[58..60].copy_from_slice(&64_u16.to_le_bytes());
    data[60..62].copy_from_slice(&1_u16.to_le_bytes());

    let pos = note_offset;
    data[pos..pos + 4].copy_from_slice(&note_namesz.to_le_bytes());
    data[pos + 4..pos + 8].copy_from_slice(&note_descsz.to_le_bytes());
    data[pos + 8..pos + 12].copy_from_slice(&3_u32.to_le_bytes());
    data[pos + 12..pos + 16].copy_from_slice(b"GNU\0");
    let desc = pos + 12 + note_namesz as usize;
    data[desc..desc + build_id.len()].copy_from_slice(build_id);

    let sh = sh_offset;
    data[sh + 4..sh + 8].copy_from_slice(&7_u32.to_le_bytes());
    data[sh + 24..sh + 32].copy_from_slice(&(note_offset as u64).to_le_bytes());
    data[sh + 32..sh + 40].copy_from_slice(&(note_len as u64).to_le_bytes());
    data[sh + 40..sh + 48].copy_from_slice(&1_u64.to_le_bytes());
    data
}

/// Minimal native install: an ELF, the native link manifest, and a complete patched ExeFS. The
/// manifest must name the executable it claims, or native readiness treats the link as unverified.
fn native_install(tag: &str) -> TempRoot {
    let fixture = fixture(tag);
    let root = &fixture.0;
    let exe = root.join("xc2_boot");
    fs::write(&exe, elf_with_build_id(b"play")).unwrap();
    let artifact = launcher_core::setup::native_build::elf_identity(&exe).unwrap();
    let manifest = root
        .join("build")
        .join("native")
        .join("install-manifest.json");
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    fs::write(
        &manifest,
        format!(
            r#"{{"version":1,"lift":{{"main":"hash"}},"link":"945dab1770921833881771cd35e1559377585b684c73532c5a31044ef9ba9014","artifact":{}}}"#,
            serde_json::to_string(&artifact).unwrap()
        ),
    )
    .unwrap();
    let patched = root.join("build").join("exefs-patched");
    fs::create_dir_all(&patched).unwrap();
    for module in MODULES {
        fs::write(patched.join(module), format!("patched-{module}")).unwrap();
    }
    fs::write(patched.join("m3_state.json"), b"{}").unwrap();
    fixture
}

#[test]
fn native_play_plan_matches_the_accepted_boot_contract() {
    let fixture = native_install("plan");
    let root = &fixture.0;

    let layout = StorageLayout::native_package(root);
    let target = layout.launch_target(InstallKind::Package);
    let backend = NativeLinuxBackend::new();
    backend.prepare(&target).unwrap();

    let request = LaunchRequest {
        session_stamp: Some(1_700_000_000),
        ..Default::default()
    };
    let plan = backend.plan(&target, &request).unwrap();

    let work = root.join("work").join("native");
    let log = work.join("logs").join("play-1700000000.log");

    // The exact native command line: cwd = work/native, bare `exefs`, link host, window.
    assert_eq!(plan.program, root.join("xc2_boot").to_string_lossy());
    assert_eq!(plan.cwd, work);
    assert_ne!(plan.cwd, *root, "the install root is not the native cwd");
    assert_eq!(
        plan.args,
        vec![
            "--exefs".to_string(),
            "exefs".to_string(),
            "--link".to_string(),
            "host".to_string(),
            "--gfx".to_string(),
            "window".to_string(),
            "--log".to_string(),
            log.to_string_lossy().into_owned(),
        ]
    );

    // The literal `exefs\<module>` links resolve from the plan's cwd to the patched ExeFS.
    let patched = root.join("build").join("exefs-patched");
    for module in MODULES {
        let link = work.join(format!("exefs\\{module}"));
        assert_eq!(
            fs::read_link(&link).unwrap(),
            patched.join(module),
            "{module}"
        );
    }

    // The native environment: root RomFS, never the Proton `game/romfs-301` junction, plus the
    // retail switches that must survive a missing or older launch.env.
    let env = |key: &str| plan.env.get(key).map(String::as_str);
    assert_eq!(
        env("NXRT_FS_ROMFS"),
        Some(root.join("romfs").to_string_lossy().as_ref())
    );
    assert_ne!(
        env("NXRT_FS_ROMFS"),
        Some(
            root.join("game")
                .join("romfs-301")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        env("NXRT_FS_SAVE_DIR"),
        Some(root.join("save").to_string_lossy().as_ref())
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
    assert_eq!(
        env("NXRT_INI"),
        Some(root.join("nxrt.ini").to_string_lossy().as_ref())
    );
    assert_eq!(env("NXRT_LOG"), Some(log.to_string_lossy().as_ref()));
    // `[fs] mods` defaults to the relative name `mods`, which the runtime resolves against the
    // process cwd. The native cwd is `work/native`, so Play must pass the shared folder as an
    // absolute path or the mods (UNBURGER's `romfs/ub`) are never applied.
    assert_eq!(
        env("NXRT_FS_MODS"),
        Some(root.join("mods").to_string_lossy().as_ref())
    );
    assert_ne!(
        env("NXRT_FS_MODS"),
        Some(work.join("mods").to_string_lossy().as_ref())
    );
    // The full GAME_ENV set, not only the four `XC2_301_*` switches. Setup runs the `shaders`
    // step before `done` writes `launch.env`, so a fresh native install must not depend on that
    // file for the SDK values. `NXRT_PROCESS_SYSTEM_RESOURCE_SIZE` in particular makes GetInfo(16)
    // non-zero and keeps VAMM's allocator from handing the game a null region.
    for (key, value) in [
        ("XC2_301_BOOTPARAM", "1"),
        ("XC2_301_VAMM", "1"),
        ("XC2_301_OPUS", "1"),
        ("XC2_301_AUDIO", "1"),
        ("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE", "0x6000000"),
        ("NXRT_TITLE_DISPLAY_VERSION", "3.0.1"),
        ("NXRT_IPC_STUB_RESULT", "0"),
        ("NXRT_MEMORY_LIMIT_GB", "24"),
        ("NXRT_XC2_FPS", "60"),
        ("NXRT_NVN_PRESENT_INTERVAL_HZ", "60"),
        ("NXRT_NVN_QUAD_SPLIT", "16"),
        ("NXRT_NVN_EARLYZ_FS", "auto"),
        ("NXRT_NVN_EARLYZ_MASK", "1"),
        ("NXRT_NVN_FRONT_FACE_MODE", "2"),
        (
            "NXRT_TITLE_SUPPORTED_LANGUAGES",
            "Japanese,BritishEnglish,French,German,Italian,Spanish,\
Chinese,Taiwanese,Korean,SimplifiedChinese,TraditionalChinese",
        ),
    ] {
        assert_eq!(env(key), Some(value), "{key}");
    }
    for proton_only in [
        "WINEPREFIX",
        "STEAM_COMPAT_DATA_PATH",
        "PROTONPATH",
        "GAMEID",
    ] {
        assert!(!plan.env.contains_key(proton_only), "{proton_only}");
    }
}

#[test]
fn launch_env_still_overrides_the_measured_defaults() {
    let fixture = native_install("launch-env");
    let root = &fixture.0;
    fs::write(
        root.join("launch.env"),
        b"# player override\nNXRT_PROCESS_SYSTEM_RESOURCE_SIZE=0x1000\nNXRT_MEMORY_LIMIT_GB=8\nWINEPREFIX=/nope\n",
    )
    .unwrap();

    let layout = StorageLayout::native_package(root);
    let target = layout.launch_target(InstallKind::Package);
    let plan = NativeLinuxBackend::new()
        .plan(
            &target,
            &LaunchRequest {
                session_stamp: Some(1_700_000_000),
                ..Default::default()
            },
        )
        .unwrap();

    let env = |key: &str| plan.env.get(key).map(String::as_str);
    assert_eq!(env("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE"), Some("0x1000"));
    assert_eq!(env("NXRT_MEMORY_LIMIT_GB"), Some("8"));
    // A key the file does not mention keeps the measured default.
    assert_eq!(env("NXRT_NVN_FRONT_FACE_MODE"), Some("2"));
    assert!(!plan.env.contains_key("WINEPREFIX"));
}

// [nvn] ondemand: the Play plan names the translator only when an installed native ELF exists.
// Without one the runtime keeps the old miss -> dump -> Setup path, and the plan must not point
// it at a wrapper or at a stale path.
#[test]
fn native_play_names_the_ondemand_harness_only_when_it_is_installed() {
    let fixture = native_install("ondemand");
    let root = &fixture.0;
    let layout = StorageLayout::native_package(root);
    let target = layout.launch_target(InstallKind::Package);
    let backend = NativeLinuxBackend::new();
    let request = LaunchRequest {
        session_stamp: Some(1_700_000_000),
        ..Default::default()
    };

    let plan = backend.plan(&target, &request).unwrap();
    assert!(!plan.env.contains_key("NXRT_NVN_SHADER_HARNESS"));

    let harness = root.join("work/shader-harness/spirv_harness");
    fs::create_dir_all(harness.parent().unwrap()).unwrap();
    fs::write(&harness, b"\x7fELF\x02\x01\x01\x00").unwrap();
    let plan = backend.plan(&target, &request).unwrap();
    assert_eq!(
        plan.env.get("NXRT_NVN_SHADER_HARNESS"),
        Some(&harness.to_string_lossy().into_owned())
    );
    // The inbox the runtime dumps to and the cache folder stay the same; Setup drains both.
    assert_eq!(
        plan.env.get("NXRT_NVN_DUMP_MISSING"),
        Some(
            &root
                .join("work")
                .join("native")
                .join("missing")
                .to_string_lossy()
                .into_owned()
        )
    );
}
