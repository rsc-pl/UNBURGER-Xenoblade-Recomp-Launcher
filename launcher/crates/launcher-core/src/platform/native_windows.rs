// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Windows target layout, capability check and launch planner.
//!
//! This is the launcher-side Windows-native target: `<install>/<title>_boot.exe` beside its
//! runtime DLLs, target-isolated artifacts under `build/native-windows/`, objects and state under
//! `work/native-windows/`. The planner validates a PE32+ x86-64 artifact, its manifest, the
//! current lift, the effective ExeFS modules and the `<install>/romfs` content before building the
//! shared `NXRT_*` environment without any Proton/Wine variable or POSIX loader path. It returns a
//! direct argv (never a shell string). Play reaches it through
//! [`crate::backend::native_windows`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend::native_linux::{is_proton_only_variable, NATIVE_BASE_ENV};
use crate::backend::proton::read_launch_env;
use crate::backend::{
    fps_environment, BackendError, ExefsResolution, GfxMode, InstallKind, LaunchRequest,
    LaunchTarget,
};
use crate::game::GameKind;

use super::fs::{HostFs, SystemHostFs};
use super::manifests::{WindowsInstallManifest, NATIVE_WINDOWS_MANIFEST_REL};
use super::text::path_to_utf8_strict;
use super::toolchain::verify_harness_directory;

pub const BACKEND_ID_STR: &str = "native-windows";
pub const TARGET_ID_STR: &str = "x86_64-pc-windows-native";
pub const COMPILER_TARGET: &str = "x86_64-windows-gnu";
pub const NATIVE_WINDOWS_WORK_REL: &str = "work/native-windows";
pub const NATIVE_WINDOWS_OBJECTS_REL: &str = "work/native-windows/obj";
pub const NATIVE_WINDOWS_STATE_REL: &str = "work/native-windows/state";
pub const NATIVE_WINDOWS_MISSING_REL: &str = "work/native-windows/missing";
pub const NATIVE_WINDOWS_LOGS_REL: &str = "work/native-windows/logs";
/// The verified win-x64 shader harness extracted by the Windows Setup shader step.
pub const NATIVE_WINDOWS_HARNESS_REL: &str = "work/native-windows/harness";
/// The Xenoblade 2 Switch 2 upgrade pack is not add-on content.
const XB2_NS2_UPGRADE_PACK_ID: &str = "0100e95004039062";
/// The shared base set carries Xenoblade 2's own control-data facts. Another title's runtime
/// profile supplies its display version and supported-language mask; injecting these keys would
/// replace those facts. Xenoblade 1 Definitive Edition enforces display version 2.0.0 against
/// its add-on's `dlcver.bin` and raises 2162-0102 when `GetDisplayVersion` disagrees.
const XC2_TITLE_BASE_ENV_KEYS: [&str; 2] = [
    "NXRT_TITLE_DISPLAY_VERSION",
    "NXRT_TITLE_SUPPORTED_LANGUAGES",
];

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
            romfs: self.romfs.clone(),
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

/// Variables that only a POSIX dynamic loader reads. The Windows plan removes them even when a
/// shared `launch.env` or a runner override carries them.
pub fn is_posix_loader_variable(key: &str) -> bool {
    matches!(key, "LD_LIBRARY_PATH" | "LD_PRELOAD" | "LD_AUDIT")
}

/// The title named by one native Windows install manifest (`xb2`, `xb3`, `xb1` or `xbx`).
fn game_from_manifest_name(name: &str) -> Option<GameKind> {
    match name {
        "xb2" => Some(GameKind::Xc2),
        "xb3" => Some(GameKind::Xc3),
        "xb1" => Some(GameKind::Xc1),
        "xbx" => Some(GameKind::Xcx),
        _ => None,
    }
}

/// True when the native Windows manifest's recorded `lift`, `link` and embedded manifest copy
/// agree with the shared `build/install-manifest.json` for the title's profile modules.
fn manifest_lift_matches_shared(
    install_root: &Path,
    game: GameKind,
    manifest: &WindowsInstallManifest,
) -> Result<(), String> {
    let shared_path = install_root.join("build").join("install-manifest.json");
    let bytes = std::fs::read(&shared_path)
        .map_err(|error| format!("shared manifest {}: {error}", shared_path.display()))?;
    let shared_value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "shared manifest {} is not valid JSON: {error}",
            shared_path.display()
        )
    })?;
    let shared_lift = shared_value
        .get("lift")
        .cloned()
        .ok_or_else(|| "shared manifest has no lift entry".to_string())?;
    let shared: crate::setup::native_artifacts::LiftInputs = serde_json::from_value(shared_lift)
        .map_err(|error| format!("shared lift record is not a LiftInputs document: {error}"))?;
    if manifest.lift.tool != shared.tool {
        return Err(format!(
            "manifest lift tool {} does not match shared lift tool {}",
            manifest.lift.tool, shared.tool
        ));
    }
    for module in game.profile().modules {
        let native = manifest.lift.modules.get(*module);
        let recorded = shared.modules.get(*module);
        match (native, recorded) {
            (Some(native), Some(recorded)) if native == recorded => {}
            _ => {
                return Err(format!(
                    "manifest lift for module {module} does not match the shared lift record"
                ))
            }
        }
    }
    let shared_link = shared_value
        .get("link")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "shared manifest has no completed link entry".to_string())?;
    if !manifest.link.eq_ignore_ascii_case(shared_link) {
        return Err(
            "manifest link does not match the shared manifest link entry; rerun the link step"
                .into(),
        );
    }
    if let Some(shared_executable_link) = shared_value
        .get("executable_link")
        .and_then(serde_json::Value::as_str)
    {
        if manifest.executable_link.as_deref() != Some(shared_executable_link) {
            return Err(
                "manifest executable link does not match the shared manifest executable_link"
                    .into(),
            );
        }
    }
    if let Some(embedded) = shared_value.get("windows_native_manifest") {
        let parsed: WindowsInstallManifest = serde_json::from_value(embedded.clone())
            .map_err(|error| format!("shared embedded native manifest is invalid: {error}"))?;
        parsed
            .validate()
            .map_err(|error| format!("shared embedded native manifest is invalid: {error}"))?;
        let expected = serde_json::to_value(manifest).map_err(|error| error.to_string())?;
        if serde_json::to_value(&parsed).map_err(|error| error.to_string())? != expected {
            return Err(
                "shared manifest embeds a different native Windows manifest; rerun the link step"
                    .into(),
            );
        }
    }
    Ok(())
}

fn verify_executable_identity(target: &LaunchTarget) -> Result<(), String> {
    if !target.executable.is_file() {
        return Err(format!(
            "native Windows executable was not found at {}; run the native Windows Setup/link step first",
            target.executable.display()
        ));
    }
    let host = SystemHostFs;
    let identity = host.pe_identity(&target.executable).map_err(|error| {
        format!(
            "{} is not a valid Windows PE executable: {error}",
            target.executable.display()
        )
    })?;
    if !identity.is_pe32_plus_x64() {
        return Err(format!(
            "{} is {:?} machine {}, not PE32+ x86-64",
            target.executable.display(),
            identity.format,
            identity.machine_hex()
        ));
    }
    if !matches!(identity.subsystem, 2 | 3) {
        return Err(format!(
            "{} has subsystem {} ({}) which is not a console or GUI executable",
            target.executable.display(),
            identity.subsystem,
            identity.subsystem_name()
        ));
    }
    Ok(())
}

fn verify_exefs_input(target: &LaunchTarget, game: GameKind) -> Result<ExefsResolution, String> {
    let modules = game.profile().modules;
    let resolved = crate::setup::exefs_input::resolve_with(&target.run_dir, modules)
        .map_err(|error| format!("{error}; run the Setup ingest step"))?;
    let path = if resolved.patched() {
        resolved.path.clone()
    } else {
        target.exefs.clone()
    };
    let missing: Vec<&str> = modules
        .iter()
        .copied()
        .filter(|module| !path.join(module).is_file())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "native Windows ExeFS {} is missing module(s): {}; run the Setup ingest step",
            path.display(),
            missing.join(", ")
        ));
    }
    Ok(ExefsResolution {
        path,
        patched: resolved.patched(),
    })
}

fn verify_romfs_content(target: &LaunchTarget, game: GameKind) -> Result<PathBuf, String> {
    let romfs = target.run_dir.join("romfs");
    if !romfs.is_dir() {
        return Err(format!(
            "native Windows RomFS folder {} was not found; run the Setup ingest step",
            romfs.display()
        ));
    }
    match game.profile().romfs_archive {
        Some(archive) => {
            let archive_path = romfs.join(archive);
            if !archive_path.is_file() {
                return Err(format!(
                    "native Windows RomFS archive {} is missing; run the Setup ingest step",
                    archive_path.display()
                ));
            }
        }
        None => {
            let nonempty = std::fs::read_dir(&romfs)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
            if !nonempty {
                return Err(format!(
                    "native Windows RomFS folder {} is empty; run the Setup ingest step",
                    romfs.display()
                ));
            }
        }
    }
    Ok(romfs)
}

struct VerifiedTarget {
    game: GameKind,
    exefs: ExefsResolution,
    romfs: PathBuf,
}

/// True when this install root carries a linked native Windows artifact: the PE named by the
/// install manifest exists, every identity the manifest records still matches on disk, and the
/// manifest's lift record equals the shared install manifest's lift. Play and the GUI use one
/// predicate so neither can claim a completed link for a stale artifact or an older lift.
pub fn native_ready(install_root: &Path, game: GameKind) -> bool {
    let executable = install_root.join(format!("{}.exe", game.profile().executable));
    if !executable.is_file() {
        return false;
    }
    match crate::platform::persistence::read_windows_install_manifest(install_root) {
        Ok(manifest) => {
            manifest.game == crate::setup::native_windows::manifest_game(game)
                && install_root.join(&manifest.artifact.path) == executable
                && manifest.verify_on_disk(install_root).is_ok()
                && manifest_lift_matches_shared(install_root, game, &manifest).is_ok()
                && crate::setup::native_windows::package_stale_detail(install_root, game).is_none()
        }
        Err(_) => false,
    }
}

/// True when a title's directory holds at least one direct `<16-hex>/romfs` add-on, excluding the
/// Switch 2 upgrade pack.
fn xb2_direct_dlc_valid(directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        is_xb2_title_id(name)
            && !name.eq_ignore_ascii_case(XB2_NS2_UPGRADE_PACK_ID)
            && entry.path().join("romfs").is_dir()
    })
}

fn is_xb2_title_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// One add-on root for a title. Xenoblade 2 accepts its normalized `game/dlc-301` view or a raw
/// DLC folder that carries at least one direct `<16-hex>/romfs` add-on, never the NS2 upgrade
/// pack. Xenoblade 3, Xenoblade 1 Definitive Edition and Xenoblade X Definitive Edition use the
/// same title helpers as Native Linux.
pub fn windows_aoc_dir(install_root: &Path, game: GameKind) -> Option<PathBuf> {
    match game {
        GameKind::Xc2 => {
            let normalized = install_root.join("game").join("dlc-301");
            if xb2_direct_dlc_valid(&normalized) {
                return Some(normalized);
            }
            [
                install_root.join("nup_dump").join("dlc"),
                install_root.join("dump").join("dlc"),
                install_root.join("dlc"),
            ]
            .into_iter()
            .find(|candidate| xb2_direct_dlc_valid(candidate))
        }
        GameKind::Xc3 => crate::setup::xb3::Xb3Paths::new(install_root).aoc_dir(),
        GameKind::Xc1 => crate::setup::xb1::Xb1Paths::new(install_root).aoc_dir(),
        GameKind::Xcx => crate::setup::xcx::XcxPaths::new(install_root).aoc_dir(),
    }
}

impl NativeWindowsBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_details(details: Vec<String>) -> Self {
        Self { details }
    }

    fn verify_target(&self, target: &LaunchTarget) -> Result<VerifiedTarget, String> {
        if target.kind != InstallKind::Package {
            return Err(
                "the native Windows target is a package install; checkout mode is not supported"
                    .into(),
            );
        }
        verify_executable_identity(target)?;
        let manifest_path = target
            .run_dir
            .join("build")
            .join("native-windows")
            .join("install-manifest.json");
        let bytes = std::fs::read(&manifest_path).map_err(|error| {
            format!(
                "native Windows manifest {} is missing: {error}",
                manifest_path.display()
            )
        })?;
        let manifest = WindowsInstallManifest::parse(&bytes).map_err(|error| {
            format!(
                "native Windows manifest {} is invalid: {error}",
                manifest_path.display()
            )
        })?;
        let game = game_from_manifest_name(&manifest.game).ok_or_else(|| {
            format!(
                "native Windows manifest {} names unknown game {:?}",
                manifest_path.display(),
                manifest.game
            )
        })?;
        let expected_artifact = format!("{}.exe", game.profile().executable);
        if manifest.artifact.path != expected_artifact {
            return Err(format!(
                "native Windows manifest {} records game {} but its artifact {} is not {}; the manifest, game and executable do not match",
                manifest_path.display(),
                manifest.game,
                manifest.artifact.path,
                expected_artifact
            ));
        }
        let artifact_path = target.run_dir.join(&manifest.artifact.path);
        if artifact_path != target.executable {
            return Err(format!(
                "manifest artifact {} does not name the selected executable {}; the manifest, game and executable do not match",
                artifact_path.display(),
                target.executable.display()
            ));
        }
        manifest.verify_on_disk(&target.run_dir).map_err(|error| {
            format!(
                "native Windows artifact verification failed for {}: {error}",
                target.executable.display()
            )
        })?;
        let exefs = verify_exefs_input(target, game)?;
        let romfs = verify_romfs_content(target, game)?;
        manifest_lift_matches_shared(&target.run_dir, game, &manifest).map_err(|error| {
            format!(
                "native Windows manifest {} does not match build/install-manifest.json: {error}; rerun the Setup link step",
                manifest_path.display()
            )
        })?;
        if !crate::setup::native_windows::lift_recorded_current(&target.run_dir, game) {
            return Err(format!(
                "the native Windows lift recorded in {} is not current for {}; rerun the Setup lift and link steps",
                manifest_path.display(),
                game
            ));
        }
        if let Some(detail) =
            crate::setup::native_windows::package_stale_detail(&target.run_dir, game)
        {
            return Err(format!(
                "the installed native Windows artifacts do not match the current package ({detail}); run Setup to refresh the installation"
            ));
        }
        // The link-step gate and Play read the same complete predicate: verified manifest,
        // current lift, shared manifest agreement and package freshness.
        if !crate::setup::native_windows::link_current(&target.run_dir, game) {
            return Err(format!(
                "the native Windows link, lift or shared manifest for {} is not current; rerun Setup to repair or relink",
                target.executable.display()
            ));
        }
        // When the portable package is discoverable, a shader update or interrupted shader step
        // that left the translated cache or preparation incomplete is not playable either. The
        // installed-only contract used by source-free deployments keeps its existing checks.
        if crate::setup::native_windows::discover_package_context().is_some() {
            let readiness = crate::setup::native_windows::shader_readiness(&target.run_dir, game);
            if !readiness.playable() {
                return Err(format!(
                    "the native Windows shader cache or pipeline preparation is not ready for Play ({readiness}); run Setup to finish the shader step"
                ));
            }
        }
        Ok(VerifiedTarget { game, exefs, romfs })
    }

    fn capability_error(&self, target: &LaunchTarget) -> Option<String> {
        self.verify_target(target).err()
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
        let verified = self
            .verify_target(target)
            .map_err(BackendError::Unavailable)?;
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
        let romfs_text = path_to_utf8_strict(&verified.romfs)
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
        let exefs = &verified.exefs;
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
        // The native Windows content root is `<install>/romfs` for every title, the same path
        // ingest, nxrt.ini, shader preparation and Setup use. The Proton `game/romfs-301` mount
        // is not served here.
        env.insert("NXRT_FS_ROMFS".into(), romfs_text);
        env.insert("NXRT_FS_SAVE_DIR".into(), save_text);
        env.insert("NXRT_NVN_SHADER_CACHE".into(), shader_text);
        env.insert("NXRT_NVN_DUMP_MISSING".into(), missing_text);
        env.insert("NXRT_LAUNCHER_DIR".into(), launcher_text);
        env.insert("NXRT_FS_MODS".into(), mods_text);
        if let Some(aoc) = windows_aoc_dir(&target.run_dir, verified.game) {
            if let Ok(text) = path_to_utf8_strict(&aoc) {
                env.insert("NXRT_AOC_DIR".into(), text);
            }
        }
        if let Some(harness) = find_play_harness(&target.run_dir, &target.launcher_dir) {
            if let Ok(text) = path_to_utf8_strict(&harness) {
                env.insert("NXRT_NVN_SHADER_HARNESS".into(), text);
            }
        }
        for (key, value) in NATIVE_BASE_ENV {
            if verified.game != GameKind::Xc2 && XC2_TITLE_BASE_ENV_KEYS.contains(&key) {
                continue;
            }
            env.entry(key.to_string())
                .or_insert_with(|| value.to_string());
        }
        // A Windows process needs no POSIX loader path. A `launch.env` shared with the Linux
        // install, or a shell that started the launcher through an interop layer, must not inject
        // one into the game process. The Linux plan keeps its Homebrew-derived `LD_LIBRARY_PATH`
        // exactly as before; this branch never calls `HostEnvironment::apply_runtime_env`.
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
        env.retain(|key, _| !is_proton_only_variable(key) && !is_posix_loader_variable(key));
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
            // The inherited process environment is the Windows host's own. These two names only
            // matter on a POSIX host and are removed so an interop shell cannot leak them.
            env_remove: vec!["LD_LIBRARY_PATH".into(), "LD_PRELOAD".into()],
            notes,
        })
    }
}

fn verified_harness_in(directory: &Path) -> Option<PathBuf> {
    let executable = verify_harness_directory(directory).ok()?;
    executable.is_file().then_some(executable)
}

/// Locate a verified win-x64 harness shipped in the portable package.
pub fn find_verified_harness(launcher_dir: &Path) -> Option<PathBuf> {
    verified_harness_in(&launcher_dir.join("share").join("shader-harness"))
}

/// Resolve the verified win-x64 translator for a Play session.
///
/// The Setup-provisioned harness under the install root wins, followed by the launcher bundle
/// beside the launcher directory and a verified package-root bundle. An unverified or tampered
/// tree is ignored, so a missing harness leaves Play running with on-demand translation off.
pub fn find_play_harness(install_root: &Path, launcher_dir: &Path) -> Option<PathBuf> {
    let installed = install_root.join(NATIVE_WINDOWS_HARNESS_REL);
    if let Some(executable) = verified_harness_in(&installed) {
        return Some(executable);
    }
    let launcher_bundle = launcher_dir.join("share").join("shader-harness");
    if let Some(executable) = verified_harness_in(&launcher_bundle) {
        return Some(executable);
    }
    if let Ok(package_root) = crate::setup::native_windows::locate_package_root() {
        let package_bundle = package_root.join("share").join("shader-harness");
        if package_bundle != launcher_bundle {
            if let Some(executable) = verified_harness_in(&package_bundle) {
                return Some(executable);
            }
        }
    }
    None
}
