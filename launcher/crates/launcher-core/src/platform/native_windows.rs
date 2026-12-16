// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Windows target layout, capability check and launch planner.
//!
//! This is the launcher-side Windows-native target: `<install>/<title>_boot.exe` beside its
//! runtime DLLs, target-isolated artifacts under `build/native-windows/`, objects and state under
//! `work/native-windows/`. The planner validates a PE32+ x86-64 artifact and its manifest, builds
//! the shared `NXRT_*` environment without any Proton/Wine variables, and returns a direct argv
//! (never a shell string). The native Windows planner is not yet connected to the public
//! Setup and Play backend selection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend::native_linux::{is_proton_only_variable, NATIVE_BASE_ENV};
use crate::backend::proton::read_launch_env;
use crate::backend::{
    effective_exefs_for, fps_environment, BackendError, GfxMode, InstallKind, LaunchRequest,
    LaunchTarget,
};
use crate::game::GameKind;

use super::fs::{HostFs, SystemHostFs};
use super::manifests::{WindowsInstallManifest, NATIVE_WINDOWS_MANIFEST_REL};
use super::text::path_to_utf8_strict;
use super::toolchain::{HarnessManifestView, HostOs};

pub const BACKEND_ID_STR: &str = "native-windows";
pub const TARGET_ID_STR: &str = "x86_64-pc-windows-native";
pub const COMPILER_TARGET: &str = "x86_64-windows-gnu";
pub const NATIVE_WINDOWS_WORK_REL: &str = "work/native-windows";
pub const NATIVE_WINDOWS_OBJECTS_REL: &str = "work/native-windows/obj";
pub const NATIVE_WINDOWS_STATE_REL: &str = "work/native-windows/state";
pub const NATIVE_WINDOWS_MISSING_REL: &str = "work/native-windows/missing";
pub const NATIVE_WINDOWS_LOGS_REL: &str = "work/native-windows/logs";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeWindowsLayout {
    pub install_root: PathBuf,
    pub exefs: PathBuf,
    pub romfs: PathBuf,
    pub romfs_mount: PathBuf,
    pub dlc_root: PathBuf,
    pub mods: PathBuf,
    pub voice_subtitles: PathBuf,
    pub save: PathBuf,
    pub config: PathBuf,
    pub launch_env: PathBuf,
    pub launcher_dir: PathBuf,
    pub platform_root: PathBuf,
    pub runtime_dir: PathBuf,
    pub executable: PathBuf,
    pub build_dir: PathBuf,
    pub shader_cache: PathBuf,
    pub missing_shaders: PathBuf,
    pub logs_dir: PathBuf,
    pub manifest: PathBuf,
    pub objects: PathBuf,
}

impl NativeWindowsLayout {
    pub fn for_game(game: GameKind, install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        let manifest = root.join(NATIVE_WINDOWS_MANIFEST_REL);
        Self {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            romfs_mount: root.join("game").join("romfs-301"),
            dlc_root: root.join("game").join("dlc-301"),
            mods: root.join("mods"),
            voice_subtitles: root.join("voice_subtitles"),
            save: root.join("save"),
            config: root.join("nxrt.ini"),
            launch_env: root.join("launch.env"),
            launcher_dir: root.clone(),
            platform_root: root.join(NATIVE_WINDOWS_STATE_REL),
            runtime_dir: root.clone(),
            executable: root.join(format!("{}.exe", game.profile().executable)),
            build_dir: root.join("build").join("native-windows"),
            shader_cache: root.join("shader_cache").join("spirv"),
            missing_shaders: root.join(NATIVE_WINDOWS_MISSING_REL),
            logs_dir: root.join(NATIVE_WINDOWS_LOGS_REL),
            manifest,
            objects: root.join(NATIVE_WINDOWS_OBJECTS_REL),
            install_root: root,
        }
    }

    pub fn launch_target(&self) -> LaunchTarget {
        LaunchTarget {
            kind: InstallKind::Package,
            executable: self.executable.clone(),
            run_dir: self.install_root.clone(),
            launcher_dir: self.launcher_dir.clone(),
            exefs: self.exefs.clone(),
            romfs: self.romfs_mount.clone(),
            save_dir: self.save.clone(),
            shader_cache: self.shader_cache.clone(),
            missing_shaders: self.missing_shaders.clone(),
            logs_dir: self.logs_dir.clone(),
            nxrt_ini: self.config.clone(),
            launch_env: Some(self.launch_env.clone()),
            aoc_dir: Some(self.dlc_root.clone()),
            checkout_script: None,
            platform_root: self.platform_root.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeWindowsCapability {
    pub available: bool,
    pub reason: Option<String>,
    pub details: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeWindowsPlan {
    pub backend: &'static str,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub env_remove: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct NativeWindowsBackend {
    details: Vec<String>,
}

impl NativeWindowsBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_details(details: Vec<String>) -> Self {
        Self { details }
    }

    fn capability_error(&self, target: &LaunchTarget) -> Option<String> {
        if target.kind != InstallKind::Package {
            return Some(
                "the native Windows target is a package install; checkout mode is not supported"
                    .into(),
            );
        }
        if !target.executable.is_file() {
            return Some(format!(
                "native Windows executable was not found at {}; run the native Windows Setup/link step first",
                target.executable.display()
            ));
        }
        let host = SystemHostFs;
        let identity = match host.pe_identity(&target.executable) {
            Ok(identity) => identity,
            Err(error) => {
                return Some(format!(
                    "{} is not a valid Windows PE executable: {error}",
                    target.executable.display()
                ))
            }
        };
        if !identity.is_pe32_plus_x64() {
            return Some(format!(
                "{} is {:?} machine {}, not PE32+ x86-64",
                target.executable.display(),
                identity.format,
                identity.machine_hex()
            ));
        }
        if !matches!(identity.subsystem, 2 | 3) {
            return Some(format!(
                "{} has subsystem {} ({}) which is not a console or GUI executable",
                target.executable.display(),
                identity.subsystem,
                identity.subsystem_name()
            ));
        }
        let manifest_path = target
            .run_dir
            .join("build")
            .join("native-windows")
            .join("install-manifest.json");
        let bytes = match std::fs::read(&manifest_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Some(format!(
                    "native Windows manifest {} is missing: {error}",
                    manifest_path.display()
                ))
            }
        };
        let manifest = match WindowsInstallManifest::parse(&bytes) {
            Ok(manifest) => manifest,
            Err(error) => {
                return Some(format!(
                    "native Windows manifest {} is invalid: {error}",
                    manifest_path.display()
                ))
            }
        };
        let artifact_path = target.run_dir.join(&manifest.artifact.path);
        if artifact_path != target.executable {
            return Some(format!(
                "manifest artifact {} does not name the selected executable {}",
                artifact_path.display(),
                target.executable.display()
            ));
        }
        if let Err(error) = manifest.verify_on_disk(&target.run_dir) {
            return Some(format!(
                "native Windows artifact verification failed: {error}"
            ));
        }
        if !crate::setup::native_build::native_lift_current(&target.run_dir) {
            return Some(format!(
                "the native Windows lift recorded in {} is not current; rerun Setup",
                manifest_path.display()
            ));
        }
        None
    }

    pub fn capability(&self, target: &LaunchTarget) -> NativeWindowsCapability {
        match self.capability_error(target) {
            Some(reason) => NativeWindowsCapability {
                available: false,
                reason: Some(reason),
                details: Vec::new(),
            },
            None => {
                let mut details = self.details.clone();
                details.push(format!(
                    "native Windows PE: {}",
                    target.executable.display()
                ));
                details.push(format!(
                    "manifest: {}",
                    target
                        .run_dir
                        .join("build/native-windows/install-manifest.json")
                        .display()
                ));
                NativeWindowsCapability {
                    available: true,
                    reason: None,
                    details,
                }
            }
        }
    }

    pub fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<NativeWindowsPlan, BackendError> {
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
        let program = path_to_utf8_strict(&target.executable)
            .map_err(|error| BackendError::InvalidTarget(format!("executable path: {error}")))?;
        let log_text = path_to_utf8_strict(&log)
            .map_err(|error| BackendError::InvalidTarget(format!("log path: {error}")))?;
        let ini_text = path_to_utf8_strict(&target.nxrt_ini)
            .map_err(|error| BackendError::InvalidTarget(format!("ini path: {error}")))?;
        let romfs_text = path_to_utf8_strict(&target.run_dir.join("romfs"))
            .map_err(|error| BackendError::InvalidTarget(format!("romfs path: {error}")))?;
        let save_text = path_to_utf8_strict(&target.save_dir)
            .map_err(|error| BackendError::InvalidTarget(format!("save path: {error}")))?;
        let shader_text = path_to_utf8_strict(&target.shader_cache)
            .map_err(|error| BackendError::InvalidTarget(format!("shader cache path: {error}")))?;
        let missing_text = path_to_utf8_strict(&target.missing_shaders).map_err(|error| {
            BackendError::InvalidTarget(format!("missing-shader path: {error}"))
        })?;
        let launcher_text = path_to_utf8_strict(&target.launcher_dir)
            .map_err(|error| BackendError::InvalidTarget(format!("launcher dir: {error}")))?;
        let mods_text = if request.safe_mode {
            "__safe_mode_no_mods__".to_string()
        } else {
            path_to_utf8_strict(&target.run_dir.join("mods"))
                .map_err(|error| BackendError::InvalidTarget(format!("mods path: {error}")))?
        };
        let exefs = effective_exefs_for(target);
        let exefs_text = path_to_utf8_strict(&exefs.path)
            .map_err(|error| BackendError::InvalidTarget(format!("exefs path: {error}")))?;

        env.insert("NXRT_LOG".into(), log_text.clone());
        env.insert("NXRT_INI".into(), ini_text);
        if let Some(language) = request
            .language
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            env.insert("NXRT_SYSTEM_LANGUAGE".into(), language.clone());
        }
        let (fps, present_hz) = fps_environment(request.fps);
        env.insert("NXRT_XC2_FPS".into(), fps);
        env.insert("NXRT_NVN_PRESENT_INTERVAL_HZ".into(), present_hz);
        env.insert("NXRT_FS_ROMFS".into(), romfs_text);
        env.insert("NXRT_FS_SAVE_DIR".into(), save_text);
        env.insert("NXRT_NVN_SHADER_CACHE".into(), shader_text);
        env.insert("NXRT_NVN_DUMP_MISSING".into(), missing_text);
        env.insert("NXRT_LAUNCHER_DIR".into(), launcher_text);
        env.insert("NXRT_FS_MODS".into(), mods_text);
        if let Some(aoc) = &target.aoc_dir {
            if aoc.is_dir() {
                if let Ok(text) = path_to_utf8_strict(aoc) {
                    env.insert("NXRT_AOC_DIR".into(), text);
                }
            }
        }
        if let Some(harness) = find_verified_harness(&target.launcher_dir) {
            if let Ok(text) = path_to_utf8_strict(&harness) {
                env.insert("NXRT_NVN_SHADER_HARNESS".into(), text);
            }
        }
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
        for (key, value) in &request.extra_env {
            env.insert(key.clone(), value.clone());
        }
        env.retain(|key, _| !is_proton_only_variable(key));
        env.remove("XC2_SHADER_HARNESS");

        let gfx = match request.gfx {
            GfxMode::Window => "window",
            GfxMode::Headless => "headless",
        };
        let args = vec![
            "--exefs".to_string(),
            exefs_text,
            "--link".to_string(),
            "host".to_string(),
            "--gfx".to_string(),
            gfx.to_string(),
            "--log".to_string(),
            log_text,
        ];
        let mut notes = self.details.clone();
        notes.push("native Windows PE; no Proton, UMU or Wine process is involved".into());
        notes.push(format!(
            "exefs: {} ({})",
            exefs.path.display(),
            exefs.label()
        ));
        notes.push(format!("program: {program}"));
        notes.push(format!("args: {}", args.join(" ")));
        notes.push(format!("cwd: {}", target.run_dir.display()));
        notes.push(format!("log: {}", log.display()));
        for (key, value) in &env {
            notes.push(format!("env: {key}={value}"));
        }
        Ok(NativeWindowsPlan {
            backend: BACKEND_ID_STR,
            program,
            args,
            cwd: target.run_dir.clone(),
            env,
            env_remove: Vec::new(),
            notes,
        })
    }
}

/// Locate a verified win-x64 harness shipped in the portable package.
pub fn find_verified_harness(launcher_dir: &Path) -> Option<PathBuf> {
    let root = launcher_dir.join("share").join("shader-harness");
    let manifest_path = root.join("manifest.json");
    let bytes = std::fs::read(&manifest_path).ok()?;
    let manifest = HarnessManifestView::parse(&bytes).ok()?;
    manifest.validate_for_host(HostOs::Windows).ok()?;
    let executable = root.join(&manifest.executable);
    if !executable.is_file() {
        return None;
    }
    manifest.verify_directory(&root, HostOs::Windows).ok()?;
    Some(executable)
}
