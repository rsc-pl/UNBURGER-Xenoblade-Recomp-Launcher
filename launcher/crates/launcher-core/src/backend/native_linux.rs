// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Linux (ELF) execution backend.
//!
//! The native ELF target links one monolithic `xc2_boot` ELF at the install root. It has no
//! `xc2_rt.dll`, no Wine prefix and no Proton/UMU runner. This backend starts that ELF directly
//! with the same runtime contract the Proton backend uses:
//!
//! * the effective ExeFS is selected by the shared `m3_state.json` + `main` rule;
//! * `cwd` is `<install>/work/native` and `--exefs` is the bare name `exefs`. The unchanged
//!   upstream boot appends a literal backslash before the module name (`exefs\module`), so the
//!   build script's literal `work/native/exefs\<module>` links are the only shape that resolves
//!   on Linux. Passing an absolute POSIX directory here makes the boot look for one file named
//!   `<dir>\rtld`, fail, and `_Exit(2)` before a frame is drawn;
//! * `NXRT_FS_ROMFS` is `<install>/romfs`, the path the native boot reads (the Proton plan keeps
//!   `<install>/game/romfs-301`);
//! * the full retail switch set is present even when `launch.env` is absent or older;
//! * `launch.env` and user overrides are applied **after** the runtime base, then every
//!   Proton/Wine-only variable is removed. A stale `WINEPREFIX`/`STEAM_COMPAT_*` entry in a
//!   player's `launch.env` must never leak into a native process.
//!
//! `prepare` creates `<install>/work/native/state` (the backend's own state root) and repairs the
//! literal `exefs\<module>` links beside it. It never creates `compatdata/pfx` and never touches
//! the Windows manifest or DLLs.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::proton::read_launch_env;
use super::{
    effective_exefs_for, fps_environment, BackendError, BackendId, CapabilityReport,
    ExecutionBackend, GfxMode, InstallKind, LaunchPlan, LaunchRequest, LaunchTarget,
};

pub const BACKEND_ID: BackendId = BackendId::NativeLinux;

/// `<install>/build/native/install-manifest.json`, relative to the install root.
pub const NATIVE_MANIFEST_REL: &str = "build/native/install-manifest.json";

/// The build script's working folder, relative to the install root. It holds the literal
/// `exefs\<module>` links the unchanged boot opens.
pub const NATIVE_WORK_REL: &str = "work/native";

/// The `--exefs` value the native build uses. It is deliberately a bare name resolved from
/// `<install>/work/native`, not an absolute path: the boot appends `\module` to it.
pub const NATIVE_EXEFS_ARG: &str = "exefs";

/// The retail 3.0.1 launch set: `GAME_ENV` in the payload's
/// `engine/xc2_setup.py`, which the upstream `done` step writes to `<install>/launch.env`.
///
/// The native path cannot rely on that file existing. Setup runs the `shaders` step *before*
/// `done`, and a fresh native-only install therefore has no `launch.env` when the headless
/// prefill starts. Omitting the SDK values is not cosmetic:
///
/// * `XC2_301_BOOTPARAM` is load-bearing (the SDK aborts in `nn::lm::Initialize` without it);
/// * `NXRT_PROCESS_SYSTEM_RESOURCE_SIZE=0x6000000` is load-bearing for VAMM. `GetInfo(16)` must
///   be non-zero, otherwise `VammManager::InitializeIfEnabled` leaves the address-space
///   allocator at `manager+0x40` null and the first 60 GiB `AllocateAddressRegion` hands the game
///   a null region that faults on first use;
/// * `NXRT_MEMORY_LIMIT_GB`, the NVN pacing and render switches are part of the same retail set
///   (`docs/SETUP_PIPELINE.md`).
///
/// `launch.env` and explicit overrides still win; Play's `[xc2] fps` already wins because the
/// base entries are only inserted when absent.
pub const NATIVE_BASE_ENV: [(&str, &str); 15] = [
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
        concat!(
            "Japanese,BritishEnglish,French,German,Italian,Spanish,",
            "Chinese,Taiwanese,Korean,SimplifiedChinese,TraditionalChinese"
        ),
    ),
];

/// `/proc`-free ELF magic check. A PE (`MZ`) or a shell script is rejected.
pub fn is_elf(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0_u8; 4];
    file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

/// The manifest this backend reads. Kept as a function so readiness, diagnostics and the backend
/// cannot disagree about the path.
pub fn manifest_path(install_root: &Path) -> std::path::PathBuf {
    install_root.join(NATIVE_MANIFEST_REL)
}

/// True when the native manifest carries a completed `link` entry. The shared predicate accepts
/// both a SHA-256 string and a non-empty object; an empty/missing/number value is not evidence.
pub fn manifest_link_present(install_root: &Path) -> bool {
    crate::setup::manifest::link_present(&manifest_path(install_root))
}

/// `<install>/work/native`, where the literal `exefs\<module>` links live. Derived from the
/// native log root so the build script, the plan and the shim links cannot disagree.
fn native_work_dir(target: &LaunchTarget) -> PathBuf {
    target
        .logs_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| target.run_dir.join(NATIVE_WORK_REL))
}

/// `<install>/work/native`, the folder whose literal `exefs\<module>` links the boot opens.
pub fn native_work_dir_for(install_root: &Path) -> PathBuf {
    install_root.join(NATIVE_WORK_REL)
}

/// Recreate the literal `exefs\<module>` links the unchanged boot opens. The native build script
/// creates them next to `work/native`; both Play and the headless shader prefill repair them so a
/// moved/rebuilt ExeFS or a removed work folder cannot turn into the misleading
/// `module file not found: ...\rtld` exit 2.
pub fn ensure_native_exefs_links(exefs: &Path, work: &Path) -> Result<(), String> {
    for module in crate::setup::native_artifacts::MODULES {
        let link = work.join(format!("{NATIVE_EXEFS_ARG}\\{module}"));
        let source = exefs.join(module);
        if matches!(fs::read_link(&link), Ok(existing) if existing == source) {
            continue;
        }
        match fs::remove_file(&link) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not replace the native ExeFS link {}: {error}",
                    link.display()
                ))
            }
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &link).map_err(|error| {
            format!(
                "could not create the native ExeFS link {} -> {}: {error}",
                link.display(),
                source.display()
            )
        })?;
        #[cfg(not(unix))]
        return Err(format!(
            "the native Linux ELF target needs POSIX symlinks for {}",
            link.display()
        ));
    }
    Ok(())
}

fn ensure_exefs_links(target: &LaunchTarget, work: &Path) -> Result<(), BackendError> {
    let exefs = effective_exefs_for(target);
    ensure_native_exefs_links(&exefs.path, work).map_err(BackendError::Spawn)
}

/// Variables owned by Wine/Proton/UMU. They are removed from the final native environment even
/// when a player added them to `launch.env` or a runner override list.
pub fn is_proton_only_variable(key: &str) -> bool {
    matches!(
        key,
        "PROTONPATH"
            | "GAMEID"
            | "WINEPREFIX"
            | "WINEARCH"
            | "WINEDEBUG"
            | "WINEESYNC"
            | "WINEFSYNC"
            | "STEAM_COMPAT_DATA_PATH"
            | "STEAM_COMPAT_CLIENT_INSTALL_PATH"
            | "STEAM_COMPAT_MOUNTS"
            | "STEAM_COMPAT_TOOL_PATHS"
            | "UMU_ID"
            | "UMU_RUNTIME_UPDATE"
    ) || key.starts_with("STEAM_COMPAT_")
        || key.starts_with("PROTON_")
        || key.starts_with("WINE")
        || key.starts_with("UMU_")
}

#[derive(Clone, Debug, Default)]
pub struct NativeLinuxBackend {
    /// Optional capability details (for example the ELF build id). Never parsed.
    details: Vec<String>,
}

impl NativeLinuxBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_details(details: Vec<String>) -> Self {
        Self { details }
    }

    fn capability_error(&self, target: &LaunchTarget) -> Option<String> {
        if target.kind != InstallKind::Package {
            return Some(
                "the native ELF target is a package install; checkout mode is not supported".into(),
            );
        }
        if !target.executable.is_file() {
            return Some(format!(
                "native xc2_boot was not found at {}; run the native Setup/link step first",
                target.executable.display()
            ));
        }
        if !is_elf(&target.executable) {
            return Some(format!(
                "{} is not a native Linux ELF executable (magic 0x7fELF); a Windows xc2_boot.exe must run through the Proton backend",
                target.executable.display()
            ));
        }
        // The manifest's `link` entry alone is not evidence that this executable was the one
        // linked. A failed manifest write leaves the previous manifest beside a replacement ELF,
        // and a manifest can outlive the artifact it names. Play requires the recorded artifact
        // identity (size and SHA-256) to name the file on disk.
        if !crate::setup::native_build::native_ready(&target.run_dir) {
            return Some(format!(
                "{} has no completed native link for xc2_boot; run the native Setup/link step first",
                manifest_path(&target.run_dir).display()
            ));
        }
        None
    }
}

impl ExecutionBackend for NativeLinuxBackend {
    fn id(&self) -> BackendId {
        BACKEND_ID
    }

    fn capability(&self, target: &LaunchTarget) -> CapabilityReport {
        match self.capability_error(target) {
            Some(reason) => CapabilityReport::unavailable(BACKEND_ID, reason),
            None => {
                let mut details = self.details.clone();
                details.push(format!("native ELF: {}", target.executable.display()));
                details.push(format!(
                    "manifest: {}",
                    manifest_path(&target.run_dir).display()
                ));
                CapabilityReport::available(BACKEND_ID, details)
            }
        }
    }

    fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        if let Some(reason) = self.capability_error(target) {
            return Err(BackendError::Unavailable(reason));
        }

        let stamp = request.session_stamp.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0)
        });
        let log = target.logs_dir.join(format!("play-{stamp}.log"));

        let mut env = BTreeMap::new();
        env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
        env.insert(
            "NXRT_INI".into(),
            target.nxrt_ini.to_string_lossy().into_owned(),
        );
        if let Some(lang) = request
            .language
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            env.insert("NXRT_SYSTEM_LANGUAGE".into(), lang.clone());
        }
        let (fps, present_hz) = fps_environment(request.fps);
        env.insert("NXRT_XC2_FPS".into(), fps);
        env.insert("NXRT_NVN_PRESENT_INTERVAL_HZ".into(), present_hz);
        // The native boot reads RomFS from `<install>/romfs`. The Proton plan keeps the
        // `game/romfs-301` junction; the native ELF must not borrow that Proton-only path.
        env.insert(
            "NXRT_FS_ROMFS".into(),
            target.run_dir.join("romfs").to_string_lossy().into_owned(),
        );
        env.insert(
            "NXRT_FS_SAVE_DIR".into(),
            target.save_dir.to_string_lossy().into_owned(),
        );
        env.insert(
            "NXRT_NVN_SHADER_CACHE".into(),
            target.shader_cache.to_string_lossy().into_owned(),
        );
        env.insert(
            "NXRT_NVN_DUMP_MISSING".into(),
            target.missing_shaders.to_string_lossy().into_owned(),
        );
        env.insert(
            "NXRT_LAUNCHER_DIR".into(),
            target.launcher_dir.to_string_lossy().into_owned(),
        );
        // [nvn] ondemand: the native runtime translates a block the cache does not have, once,
        // with a bounded first-use wait, so a new area does not need a restart. Only the installed
        // native ELF harness is passed: the runtime starts it as a process and a wrapper/.exe is
        // not one. Without it the runtime keeps the old miss -> dump -> Setup path.
        if let Some(harness) =
            crate::setup::shader::play_ondemand_harness(None, &target.launcher_dir)
        {
            env.insert(
                "NXRT_NVN_SHADER_HARNESS".into(),
                harness.to_string_lossy().into_owned(),
            );
        }
        if let Some(aoc) = &target.aoc_dir {
            if aoc.is_dir() {
                env.insert("NXRT_AOC_DIR".into(), aoc.to_string_lossy().into_owned());
            }
        }
        // The runtime resolves `[fs] mods` (env `NXRT_FS_MODS`) against the process cwd when the
        // value is relative, and its default value is the bare name `mods`. The Proton plan runs
        // from the install root, where that default happens to name `<install>/mods`; the native
        // plan must run from `<install>/work/native` for the literal `exefs\<module>` links, so
        // the same default names `<install>/work/native/mods` and no mod ever loads (measured:
        // `mods: no folder at mods`, 0 of UNBURGER's 4565 files added). Pass the
        // shared mods root as an absolute path so both backends load the same folder.
        if request.safe_mode {
            // A non-existent path overrides [fs] mods, so RomFS mods and runtime cheats are
            // skipped without editing nxrt.ini. The native backend runs the same runtime code.
            env.insert("NXRT_FS_MODS".into(), "__safe_mode_no_mods__".into());
        } else {
            env.insert(
                "NXRT_FS_MODS".into(),
                target.run_dir.join("mods").to_string_lossy().into_owned(),
            );
        }
        // The runtime resolves `tools/pbr` for the optional workbench from `APPDIR`, the installed
        // share tree, a source checkout or `XC2_RUNTIME_NATIVE_DIR`. Pass the resolved source root
        // so an AppImage mount or source-tree build always finds the bundled scripts. `launch.env`
        // and explicit overrides below still win.
        if let Some(root) = crate::setup::native_build::resolve_runtime_native_root() {
            env.insert(
                "XC2_RUNTIME_NATIVE_DIR".into(),
                root.to_string_lossy().into_owned(),
            );
        }
        // Keep the measured retail switch set even on a fresh install whose `launch.env` has not
        // been written yet. A later `launch.env`/override entry still replaces the default.
        for (key, value) in NATIVE_BASE_ENV {
            env.entry(key.to_string())
                .or_insert_with(|| value.to_string());
        }
        crate::setup::host_env::HostEnvironment::apply_runtime_env(&mut env);

        let launch_env = if request.launch_env.is_empty() {
            target
                .launch_env
                .as_deref()
                .and_then(read_launch_env)
                .unwrap_or_default()
        } else {
            request.launch_env.clone()
        };
        for (key, value) in launch_env {
            env.insert(key, value);
        }
        env.extend(request.extra_env.clone());

        // The native runtime never sees a Wine/Proton switch, even if one leaked from a shared
        // `launch.env` or an advanced override.
        env.retain(|key, _| !is_proton_only_variable(key));
        env.remove("XC2_SHADER_HARNESS");

        // One rule for every consumer: patched only when `m3_state.json` and `main` both exist.
        // The absolute directory is recorded for diagnostics; the argv uses the bare `exefs`
        // name because the boot appends a literal `\module` and resolves it from `work/native`.
        let exefs = effective_exefs_for(target);
        let work = native_work_dir(target);
        let gfx = match request.gfx {
            GfxMode::Window => "window",
            GfxMode::Headless => "headless",
        };
        let args = vec![
            "--exefs".to_string(),
            NATIVE_EXEFS_ARG.to_string(),
            "--link".to_string(),
            "host".to_string(),
            "--gfx".to_string(),
            gfx.to_string(),
            "--log".to_string(),
            log.to_string_lossy().into_owned(),
        ];

        let program = target.executable.to_string_lossy().into_owned();
        let mut notes = self.details.clone();
        notes.push("native Linux ELF; no Proton, UMU or Wine process is involved".into());
        notes.push(format!(
            "exefs: {NATIVE_EXEFS_ARG}\\<module> -> {} ({})",
            exefs.path.display(),
            exefs.label()
        ));
        notes.push(format!("program: {program}"));
        notes.push(format!("args: {}", args.join(" ")));
        notes.push(format!("cwd: {}", work.display()));
        notes.push(format!("log: {}", log.display()));
        for (key, value) in &env {
            notes.push(format!("env: {key}={value}"));
        }

        Ok(LaunchPlan {
            backend: BACKEND_ID,
            program,
            args,
            cwd: work,
            env,
            env_remove: Vec::new(),
            notes,
        })
    }

    fn prepare(
        &self,
        target: &LaunchTarget,
    ) -> Result<Option<super::selection::PrefixLayoutState>, BackendError> {
        // The native backend has no Wine prefix. Its state root is
        // `<install>/work/native/state`, already named by the layout (`target.platform_root`).
        fs::create_dir_all(&target.platform_root).map_err(|error| {
            BackendError::Spawn(format!(
                "could not create the native state directory {}: {error}",
                target.platform_root.display()
            ))
        })?;
        // The unchanged boot opens `exefs\<module>`. Recreate those literal links here, before
        // spawn, so a work folder removed after the build cannot produce exit 2. No compatdata/pfx
        // is ever written.
        let work = native_work_dir(target);
        fs::create_dir_all(&work).map_err(|error| {
            BackendError::Spawn(format!(
                "could not create the native work directory {}: {error}",
                work.display()
            ))
        })?;
        ensure_exefs_links(target, &work)?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{GfxMode, InstallKind, LaunchRequest, LaunchTarget};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-native-backend-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn target(root: &Path) -> LaunchTarget {
        LaunchTarget {
            kind: InstallKind::Package,
            executable: root.join("xc2_boot"),
            run_dir: root.to_path_buf(),
            launcher_dir: root.to_path_buf(),
            exefs: root.join("exefs"),
            romfs: root.join("game/romfs-301"),
            save_dir: root.join("save"),
            shader_cache: root.join("shader_cache/spirv"),
            missing_shaders: root.join("work/native/missing"),
            logs_dir: root.join("work/native/logs"),
            nxrt_ini: root.join("nxrt.ini"),
            launch_env: Some(root.join("launch.env")),
            aoc_dir: None,
            checkout_script: None,
            platform_root: root.join("work/native/state"),
        }
    }

    fn elf(root: &Path) -> LaunchTarget {
        let mut target = target(root);
        let bytes = b"\x7fELF\x02\x01\x01\x00rest";
        fs::write(&target.executable, bytes).unwrap();
        fs::create_dir_all(manifest_path(root).parent().unwrap()).unwrap();
        // The manifest must name the executable it claims, or readiness treats the link as
        // unverified.
        let sha = crate::setup::native_artifacts::sha256_of_file(&target.executable);
        fs::write(
            manifest_path(root),
            format!(
                r#"{{"version":1,"lift":{{"main":"hash"}},"link":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","artifact":{{"size":{},"sha256":"{sha}"}}}}"#,
                bytes.len()
            ),
        )
        .unwrap();
        target.shader_cache = root.join("shader_cache/spirv");
        target
    }

    fn request() -> LaunchRequest {
        LaunchRequest {
            session_stamp: Some(42),
            ..Default::default()
        }
    }

    #[test]
    fn capability_requires_an_elf_and_a_native_link_manifest() {
        let root = temp("capability");
        let backend = NativeLinuxBackend::new();

        let missing = backend.capability(&target(&root));
        assert!(!missing.available);
        assert!(missing.reason.unwrap().contains("xc2_boot"));

        let t = target(&root);
        fs::write(&t.executable, b"MZ\x90\x00windows").unwrap();
        let pe = backend.capability(&t);
        assert!(!pe.available);
        assert!(pe.reason.unwrap().contains("not a native Linux ELF"));

        let t = elf(&root);
        assert!(backend.capability(&t).available);

        fs::write(manifest_path(&root), r#"{"link":""}"#).unwrap();
        let no_link = backend.capability(&t);
        assert!(!no_link.available);
        assert!(no_link.reason.unwrap().contains("link"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plan_runs_the_native_elf_without_a_runner_and_without_proton_variables() {
        let root = temp("plan");
        let t = elf(&root);
        fs::write(
            t.launch_env.as_ref().unwrap(),
            "XC2_301_BOOTPARAM=1\nWINEPREFIX=/stale/prefix\nWINEDLLOVERRIDES=d3d11=n\nUMU_FOO=1\nSTEAM_COMPAT_DATA_PATH=/stale\nPROTONPATH=/stale\nGAMEID=1\nXC2_SHADER_HARNESS=/stale/harness\n",
        )
        .unwrap();
        let backend = NativeLinuxBackend::new();
        let plan = backend.plan(&t, &request()).unwrap();

        assert_eq!(plan.backend, BackendId::NativeLinux);
        assert_eq!(plan.program, t.executable.to_string_lossy());
        // The native plan runs from `work/native` with the bare `exefs` name. An absolute ExeFS
        // path makes the boot look for `<dir>\rtld` and exit 2.
        assert_eq!(plan.cwd, root.join("work").join("native"));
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
                t.logs_dir
                    .join("play-42.log")
                    .to_string_lossy()
                    .into_owned(),
            ]
        );
        for (key, value) in NATIVE_BASE_ENV {
            assert_eq!(plan.env.get(key).map(String::as_str), Some(value), "{key}");
        }
        assert_eq!(
            plan.env.get("NXRT_FS_ROMFS").unwrap(),
            &root.join("romfs").to_string_lossy()
        );
        assert_eq!(
            plan.env.get("NXRT_LOG").unwrap(),
            &t.logs_dir.join("play-42.log").to_string_lossy()
        );
        assert_eq!(plan.env.get("NXRT_XC2_FPS").unwrap(), "60");
        assert!(!plan.env.contains_key("WINEPREFIX"));
        assert!(!plan.env.contains_key("PROTONPATH"));
        assert!(!plan.env.contains_key("GAMEID"));
        assert!(!plan.env.contains_key("STEAM_COMPAT_DATA_PATH"));
        assert!(!plan.env.contains_key("WINEDLLOVERRIDES"));
        assert!(!plan.env.contains_key("UMU_FOO"));
        assert!(!plan.env.contains_key("XC2_SHADER_HARNESS"));
        // No Wine/Proton/UMU word appears in the command.
        let command = format!("{} {}", plan.program, plan.args.join(" "));
        for forbidden in ["wine", "proton", "umu-run"] {
            assert!(
                !command.to_ascii_lowercase().contains(forbidden),
                "{command}"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plan_uses_the_patched_exefs_and_the_requested_gfx_mode() {
        let root = temp("patched");
        let t = elf(&root);
        let patched = root.join("build").join("exefs-patched");
        fs::create_dir_all(&patched).unwrap();
        fs::write(patched.join("m3_state.json"), b"{}").unwrap();
        fs::write(patched.join("main"), b"patched").unwrap();
        fs::write(patched.join("rtld"), b"patched-rtld").unwrap();
        let backend = NativeLinuxBackend::new();
        backend.prepare(&t).unwrap();
        let plan = backend
            .plan(
                &t,
                &LaunchRequest {
                    session_stamp: Some(7),
                    gfx: GfxMode::Headless,
                    safe_mode: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let exefs = plan.args.iter().position(|arg| arg == "--exefs").unwrap();
        assert_eq!(plan.args[exefs + 1], "exefs");
        assert_eq!(plan.cwd, root.join("work").join("native"));
        assert_eq!(
            fs::read_link(root.join("work").join("native").join("exefs\\rtld")).unwrap(),
            patched.join("rtld")
        );
        let gfx = plan.args.iter().position(|arg| arg == "--gfx").unwrap();
        assert_eq!(plan.args[gfx + 1], "headless");
        assert_eq!(
            plan.env.get("NXRT_FS_MODS").unwrap(),
            "__safe_mode_no_mods__"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plan_points_nxrt_fs_mods_at_the_absolute_install_mods_folder() {
        // The runtime default `[fs] mods` is the relative name `mods`, resolved against the
        // process cwd. The native cwd is `work/native` (the literal `exefs\<module>` links), so
        // an unset value names `work/native/mods` and no mod loads. Play must pass the shared
        // `<install>/mods` explicitly.
        let root = temp("mods");
        let t = elf(&root);
        let backend = NativeLinuxBackend::new();
        let plan = backend.plan(&t, &request()).unwrap();
        let mods = plan.env.get("NXRT_FS_MODS").expect("NXRT_FS_MODS is set");
        let expected = root.join("mods").to_string_lossy().into_owned();
        assert_eq!(mods.as_str(), expected.as_str());
        assert!(Path::new(mods).is_absolute(), "{mods}");
        assert_ne!(
            Path::new(mods),
            root.join("work").join("native").join("mods")
        );
        let _ = fs::remove_dir_all(root);
    }

    struct EnvRestore {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvRestore {
        fn set(key: &'static str, value: &Path) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn plan_exports_the_resolved_runtime_native_source_root() {
        let source = temp("runtime-source");
        let runtime_native = source.join("runtime-native");
        let script = runtime_native
            .join("targets")
            .join("xc2ns2")
            .join("native")
            .join("build_native_boot.sh");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, b"#!/bin/sh\n").unwrap();
        let pbr = runtime_native.join("tools").join("pbr");
        fs::create_dir_all(&pbr).unwrap();
        fs::write(pbr.join("workbench_server.py"), b"print('ok')\n").unwrap();

        let root = temp("runtime-source-plan");
        let t = elf(&root);
        let _restore = EnvRestore::set("XC2_NATIVE_BUILD_SCRIPT", &script);
        let backend = NativeLinuxBackend::new();
        let plan = backend.plan(&t, &request()).unwrap();
        let expected = runtime_native.to_string_lossy().into_owned();
        assert_eq!(
            plan.env.get("XC2_RUNTIME_NATIVE_DIR").map(String::as_str),
            Some(expected.as_str())
        );
        assert!(pbr.join("workbench_server.py").is_file());

        // launch.env remains the explicit override.
        fs::write(
            t.launch_env.as_ref().unwrap(),
            "XC2_RUNTIME_NATIVE_DIR=/custom/runtime-native\n",
        )
        .unwrap();
        let plan = backend.plan(&t, &request()).unwrap();
        assert_eq!(
            plan.env.get("XC2_RUNTIME_NATIVE_DIR").map(String::as_str),
            Some("/custom/runtime-native")
        );
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(source);
    }

    #[test]
    fn prepare_creates_the_state_root_and_the_literal_exefs_links() {
        let root = temp("prepare");
        let t = elf(&root);
        let backend = NativeLinuxBackend::new();
        assert!(backend.prepare(&t).unwrap().is_none());
        assert!(t.platform_root.is_dir());
        let work = root.join("work").join("native");
        for module in crate::setup::native_artifacts::MODULES {
            assert_eq!(
                fs::read_link(work.join(format!("exefs\\{module}"))).unwrap(),
                t.exefs.join(module),
                "{module}"
            );
        }
        assert!(!root.join("compatdata").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn checkout_mode_is_rejected() {
        let root = temp("checkout");
        let mut t = elf(&root);
        t.kind = InstallKind::Checkout;
        let backend = NativeLinuxBackend::new();
        let report = backend.capability(&t);
        assert!(!report.available);
        assert!(report.reason.unwrap().contains("checkout"));
        let _ = fs::remove_dir_all(root);
    }
}
