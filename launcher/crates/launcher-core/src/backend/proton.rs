// SPDX-License-Identifier: GPL-3.0-or-later
//! Proton/UMU/Wine execution backend.
//!
//! This backend preserves the upstream launch contract (working directory,
//! `--exefs/--link/--gfx/--log`, `NXRT_*` environment, `launch.env`, safe mode) while making the
//! process construction explicit and testable.
//!
//! Runner selection follows [`super::selection::resolve`]:
//!   1. the launcher-managed runner recorded as `active` in the Proton manifest,
//!   2. an explicit `runner` setting or an explicit `PROTON_DIR` build,
//!   3. an explicit UMU `PROTONPATH`, else UMU's default (`umu-run` present),
//!   4. Steam Proton only when selected explicitly,
//!   5. a plain `wine` fallback.
//!
//! Every plan sets `NXRT_NVN_ONDEMAND=0`: the Wine-hosted Windows executable cannot start the
//! native Linux shader harness, so shader misses go to the Setup inbox instead. The resolved
//! runner words are always prepended to the game executable.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    container_mounts, effective_exefs_for, fps_environment, is_umu, BackendError, BackendId,
    CapabilityReport, ExecutionBackend, InstallKind, LaunchPlan, LaunchRequest, LaunchTarget,
};

#[derive(Clone, Debug, Default)]
pub struct ProtonOptions {
    /// The launcher's `runner` setting. Empty/None means auto-detect.
    pub runner: Option<String>,
    /// `PROTON_DIR` override: a folder containing `proton`.
    pub proton_dir: Option<PathBuf>,
    /// UMU `PROTONPATH` (usually a GE-Proton folder).
    pub proton_path: Option<PathBuf>,
    /// Steam root override (tests / non-standard installs).
    pub steam_root: Option<PathBuf>,
    /// `umu-run` override.
    pub umu_run: Option<PathBuf>,
    /// `wine` override.
    pub wine: Option<PathBuf>,
    /// `STEAM_COMPAT_DATA_PATH` override. Ignored by [`super::selection`]: the compat data root
    /// is derived from the effective prefix (`<install>/compatdata`, or the custom prefix's
    /// parent) so the two paths cannot disagree.
    pub compat_data_path: Option<PathBuf>,
    /// Explicit `WINEPREFIX` (the Advanced custom-prefix override). `None` uses the per-install
    /// `<install>/compatdata/pfx`.
    pub wine_prefix: Option<PathBuf>,
    /// `GAMEID` override. Upstream uses "0" for a generic Proton fix.
    pub game_id: Option<String>,
    pub home: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    /// Explicit managed-runner root. `None` resolves `$XDG_DATA_HOME/xenoblade-launcher/proton`
    /// (or `~/.local/share/xenoblade-launcher/proton`).
    pub managed_proton_root: Option<PathBuf>,
    /// The install root whose per-install prefix this backend uses. `None` uses
    /// `target.run_dir` (the package layout keeps the install root there).
    pub install_root: Option<PathBuf>,
    /// True only when the player explicitly selected the Steam backend. Steam is never a silent
    /// fallback; the default is the managed GE-Proton runner.
    pub steam_explicit: bool,
}

impl ProtonOptions {
    /// The single mapping from backend options to the authoritative selection inputs. Used by
    /// [`ProtonBackend::discover`] and by the GUI when it needs the effective prefix for display.
    pub fn selection_inputs(
        &self,
        fallback_install_root: &Path,
    ) -> super::selection::SelectionInputs {
        super::selection::SelectionInputs {
            install_root: self
                .install_root
                .clone()
                .unwrap_or_else(|| fallback_install_root.to_path_buf()),
            managed_root: self.managed_proton_root.clone(),
            xdg_data_home: self.xdg_data_home.clone(),
            runner: self.runner.clone(),
            proton_path: self.proton_path.clone(),
            proton_dir: self.proton_dir.clone(),
            custom_prefix: self.wine_prefix.clone(),
            game_id: self.game_id.clone(),
            steam_root: self.steam_root.clone(),
            steam_explicit: self.steam_explicit,
            home: self
                .home
                .clone()
                .or_else(|| env::var_os("HOME").map(PathBuf::from)),
            umu_run: self.umu_run.clone(),
            wine: self.wine.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Runner {
    Custom(Vec<String>),
    /// A runner resolved by [`super::selection::resolve`]: the process words plus whether this is
    /// a container (Proton/UMU) that needs `STEAM_COMPAT_MOUNTS`.
    Selected {
        words: Vec<String>,
        container: bool,
    },
}

#[derive(Clone, Debug)]
pub struct ProtonBackend {
    runner: Runner,
    /// Environment that belongs to the runner (Steam compat paths, GAMEID, ...).
    runner_env: BTreeMap<String, String>,
    details: Vec<String>,
    /// The single resolved selection, kept for `prepare`/logs. `from_words` has none.
    selection: Option<super::selection::CompatSelection>,
}

impl ProtonBackend {
    /// Detect the single authoritative compatibility configuration for `target` on this host.
    ///
    /// This delegates to [`super::selection::resolve`], so Play, Setup, the headless prefill and
    /// safe mode all use the same managed/UMU/Steam choice and the same per-install prefix. Steam
    /// is only considered when `options.steam_explicit` is set.
    pub fn discover(options: &ProtonOptions, target: &LaunchTarget) -> Result<Self, BackendError> {
        let inputs = options.selection_inputs(&target.run_dir);
        let selection = super::selection::resolve(&inputs)
            .map_err(|error| BackendError::Unavailable(error.0))?;
        let container = selection.is_container();
        let mut details = selection.details.clone();
        details.push(selection.summary());
        Ok(Self {
            runner: Runner::Selected {
                words: selection.words.clone(),
                container,
            },
            runner_env: selection.env.clone(),
            details,
            selection: Some(selection),
        })
    }

    /// The single resolved selection, if this backend was built by [`Self::discover`].
    pub fn selection(&self) -> Option<&super::selection::CompatSelection> {
        self.selection.as_ref()
    }

    /// Build a backend from an explicit runner word list. Useful for tests and for a runner
    /// setting that the caller has already parsed.
    pub fn from_words(words: Vec<String>) -> Result<Self, BackendError> {
        if words.is_empty() {
            return Err(BackendError::Unavailable(
                "the runner word list is empty".into(),
            ));
        }
        Ok(Self {
            runner: Runner::Custom(words.clone()),
            runner_env: BTreeMap::new(),
            details: vec![format!("custom runner: {}", words.join(" "))],
            selection: None,
        })
    }

    fn words(&self) -> &[String] {
        match &self.runner {
            Runner::Custom(w) | Runner::Selected { words: w, .. } => w,
        }
    }

    fn is_container_runner(&self) -> bool {
        match &self.runner {
            Runner::Selected { container, .. } => *container,
            Runner::Custom(words) => is_umu(words),
        }
    }
}

impl ExecutionBackend for ProtonBackend {
    fn id(&self) -> BackendId {
        BackendId::Proton
    }

    fn capability(&self, target: &LaunchTarget) -> CapabilityReport {
        match target.kind {
            InstallKind::Package => {
                if !target.executable.is_file() {
                    return CapabilityReport::unavailable(
                        BackendId::Proton,
                        format!(
                            "xc2_boot.exe was not found at {}; run Setup first",
                            target.executable.display()
                        ),
                    );
                }
            }
            InstallKind::Checkout => {
                let Some(script) = &target.checkout_script else {
                    return CapabilityReport::unavailable(
                        BackendId::Proton,
                        "checkout mode requires the developer launch script",
                    );
                };
                if !script.is_file() {
                    return CapabilityReport::unavailable(
                        BackendId::Proton,
                        format!(
                            "checkout launch script was not found at {}",
                            script.display()
                        ),
                    );
                }
            }
        }
        CapabilityReport::available(BackendId::Proton, self.details.clone())
    }

    fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError> {
        let cap = self.capability(target);
        if !cap.available {
            return Err(BackendError::Unavailable(
                cap.reason.unwrap_or_else(|| "Proton is unavailable".into()),
            ));
        }

        let stamp = request.session_stamp.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
        let log = target.logs_dir.join(format!("play-{stamp}.log"));

        let mut env = BTreeMap::new();
        env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
        env.insert(
            "NXRT_INI".into(),
            target.nxrt_ini.to_string_lossy().into_owned(),
        );
        if let Some(lang) = request.language.as_ref().filter(|s| !s.trim().is_empty()) {
            env.insert("NXRT_SYSTEM_LANGUAGE".into(), lang.clone());
        }
        let (fps, present_hz) = fps_environment(request.fps);
        env.insert("NXRT_XC2_FPS".into(), fps);
        env.insert("NXRT_NVN_PRESENT_INTERVAL_HZ".into(), present_hz.clone());
        env.insert(
            "NXRT_FS_ROMFS".into(),
            target.romfs.to_string_lossy().into_owned(),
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
        // [nvn] ondemand runs the harness as a child of the game process. This backend starts a
        // Windows PE under Wine, which cannot spawn the native Linux ELF harness, and there is no
        // Wine-runnable harness in the install; keep the managed-Proton session's service off so a
        // miss is dumped into the inbox for Setup instead of attempting a start that cannot work.
        // The native backend turns it on when the installed ELF exists.
        env.insert("NXRT_NVN_ONDEMAND".into(), "0".into());
        if let Some(aoc) = &target.aoc_dir {
            if aoc.is_dir() {
                env.insert("NXRT_AOC_DIR".into(), aoc.to_string_lossy().into_owned());
            }
        }
        if request.safe_mode {
            // A non-existent path overrides [fs] mods, so RomFS mods and runtime cheats are
            // skipped without editing nxrt.ini. ExeFS code patches already compiled still apply.
            env.insert("NXRT_FS_MODS".into(), "__safe_mode_no_mods__".into());
        }

        let launch_env = if request.launch_env.is_empty() {
            target
                .launch_env
                .as_deref()
                .and_then(read_launch_env)
                .unwrap_or_default()
        } else {
            request.launch_env.clone()
        };
        for (k, v) in launch_env {
            env.insert(k, v);
        }

        env.extend(self.runner_env.clone());
        env.extend(request.extra_env.clone());

        // One rule for every consumer: patched only when `m3_state.json` and `main` both exist,
        // otherwise vanilla (upstream `play.rs:253-258`). The container sees the selected folder
        // even when the install root itself is not mounted.
        let exefs = effective_exefs_for(target);

        if self.is_container_runner() && !env.contains_key("STEAM_COMPAT_MOUNTS") {
            let home = env::var_os("HOME").map(PathBuf::from);
            let dirs = vec![
                target.run_dir.clone(),
                target.romfs.clone(),
                exefs.path.clone(),
                target.save_dir.clone(),
                target.shader_cache.clone(),
                target.launcher_dir.clone(),
            ];
            if let Some(mounts) = container_mounts(&dirs, home.as_deref()) {
                env.insert("STEAM_COMPAT_MOUNTS".into(), mounts);
            }
        }

        // UMU wants a game id even when the caller passed no explicit env; keep "0" unless the
        // user overrode it above.
        if is_umu(self.words()) && !env.contains_key("GAMEID") {
            env.insert("GAMEID".into(), "0".into());
        }

        let mut args = self.words()[1..].to_vec();
        let program = self.words()[0].clone();
        let mut notes = self.details.clone();
        match target.kind {
            InstallKind::Package => {
                args.push(target.executable.to_string_lossy().into_owned());
                args.extend([
                    "--exefs".into(),
                    exefs.path.to_string_lossy().into_owned(),
                    "--link".into(),
                    "host".into(),
                    "--gfx".into(),
                    "window".into(),
                    "--log".into(),
                    log.to_string_lossy().into_owned(),
                ]);
                notes.push(format!(
                    "exefs: {} ({})",
                    exefs.path.display(),
                    exefs.label()
                ));
                notes.push(format!("cwd: {}", target.run_dir.display()));
                notes.push(format!("log: {}", log.display()));
            }
            InstallKind::Checkout => {
                let script = target.checkout_script.as_ref().ok_or_else(|| {
                    BackendError::InvalidTarget("checkout script is missing".into())
                })?;
                let flag = if present_hz == "30" { "-30" } else { "-60" };
                args.push(script.to_string_lossy().into_owned());
                args.push(flag.into());
                notes.push("checkout mode: developer launch script".into());
            }
        }

        // Resolved launch facts, in every note set. The Play/service log writes the same values so
        // a report always shows which backend, executable, prefix and environment were used.
        notes.push(format!("program: {program}"));
        notes.push(format!("args: {}", args.join(" ")));
        notes.push(format!("cwd: {}", target.run_dir.display()));
        for (key, value) in &env {
            notes.push(format!("env: {key}={value}"));
        }

        Ok(LaunchPlan {
            backend: BackendId::Proton,
            program,
            args,
            cwd: target.run_dir.clone(),
            env,
            env_remove: Vec::new(),
            notes,
        })
    }

    fn prepare(
        &self,
        _target: &LaunchTarget,
    ) -> Result<Option<super::selection::PrefixLayoutState>, BackendError> {
        let Some(selection) = &self.selection else {
            return Ok(None);
        };
        selection
            .ensure_layout()
            .map(Some)
            .map_err(|error| BackendError::Unavailable(error.to_string()))
    }
}

pub(crate) fn read_launch_env(path: &Path) -> Option<BTreeMap<String, String>> {
    let text = fs::read_to_string(path).ok()?;
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    Some(out)
}

pub(crate) fn find_steam_proton(
    options: &ProtonOptions,
    home: Option<&Path>,
) -> Option<(String, PathBuf, PathBuf, Vec<PathBuf>)> {
    if let Some(dir) = &options.proton_dir {
        if dir.join("proton").is_file() {
            let root = options
                .steam_root
                .clone()
                .or_else(|| find_steam_root(options, home))?;
            let libraries = steam_libraries(&root);
            return Some((dir_name(dir), dir.clone(), root, libraries));
        }
    }
    let root = find_steam_root(options, home)?;
    let libraries = steam_libraries(&root);
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for lib in &libraries {
        let common = lib.join("steamapps/common");
        if let Ok(rd) = fs::read_dir(&common) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("Proton") && e.path().join("proton").is_file() {
                    found.push((name, e.path()));
                }
            }
        }
    }
    let (name, path) = found.into_iter().max_by_key(|(n, _)| proton_rank(n))?;
    Some((name, path, root, libraries))
}

fn proton_rank(name: &str) -> (u8, Vec<u32>) {
    if name.contains("Experimental") {
        return (2, Vec::new());
    }
    let nums: Vec<u32> = name
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|x| x.parse().ok())
        .collect();
    (u8::from(!nums.is_empty()), nums)
}

pub(crate) fn dir_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn find_steam_root(options: &ProtonOptions, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(root) = &options.steam_root {
        return Some(root.clone());
    }
    let home = home?;
    for rel in [
        ".local/share/Steam",
        ".steam/steam",
        ".steam/root",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam",
    ] {
        let cand = home.join(rel);
        if cand.join("steamapps/libraryfolders.vdf").is_file() {
            return Some(cand);
        }
    }
    None
}

fn steam_libraries(root: &Path) -> Vec<PathBuf> {
    let mut libs = Vec::new();
    if root.join("steamapps").is_dir() {
        libs.push(root.to_path_buf());
    }
    if let Ok(text) = fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
        for raw in vdf_values(&text, "path") {
            let p = PathBuf::from(raw);
            if p.join("steamapps").is_dir() && !libs.contains(&p) {
                libs.push(p);
            }
        }
    }
    libs
}

fn vdf_values(text: &str, key: &str) -> Vec<String> {
    let quoted = format!("\"{key}\"");
    text.lines()
        .filter_map(|l| l.trim().strip_prefix(quoted.as_str()))
        .filter_map(|rest| {
            rest.trim()
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
        })
        .map(|v| v.replace("\\\\", "\\"))
        .collect()
}

pub(crate) fn find_steam_runtime_entry(proton: &Path, libraries: &[PathBuf]) -> Option<PathBuf> {
    let manifest = fs::read_to_string(proton.join("toolmanifest.vdf")).ok()?;
    let appid = vdf_values(&manifest, "require_tool_appid")
        .into_iter()
        .next()?;
    for lib in libraries {
        let acf = fs::read_to_string(lib.join(format!("steamapps/appmanifest_{appid}.acf"))).ok();
        let Some(dir) = acf.and_then(|t| vdf_values(&t, "installdir").into_iter().next()) else {
            continue;
        };
        let entry = lib
            .join("steamapps/common")
            .join(dir)
            .join("_v2-entry-point");
        if entry.is_file() {
            return Some(entry);
        }
    }
    None
}

/// Resolve the launcher-managed runner directory from the manifest, if any.
///
/// Kept as a unit-test helper: production resolution goes through
/// [`crate::backend::selection::resolve`].
#[cfg(test)]
fn find_managed_proton(options: &ProtonOptions, home: Option<&Path>) -> Option<PathBuf> {
    let root = options.managed_proton_root.clone().or_else(|| {
        let data = options
            .xdg_data_home
            .clone()
            .or_else(|| env::var_os("XDG_DATA_HOME").map(PathBuf::from))
            .filter(|p| p.is_absolute())
            .or_else(|| home.map(|h| h.join(".local/share")))?;
        Some(
            data.join(crate::proton_manager::LAUNCHER_DIR)
                .join("proton"),
        )
    })?;
    let proton = crate::proton_manager::active_runner_from_root(&root)?;
    proton.parent().map(Path::to_path_buf)
}

pub(crate) fn find_ge_proton(home: Option<&Path>) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(h) = home {
        roots.push(h.join(".local/share/Steam/compatibilitytools.d"));
        roots.push(h.join(".steam/root/compatibilitytools.d"));
    }
    // Linux system-wide Steam compatibility tools. Other hosts have no such path; keep the
    // user-scoped roots above and do not probe a foreign package directory.
    #[cfg(target_os = "linux")]
    {
        roots.push(PathBuf::from("/usr/share/steam/compatibilitytools.d"));
        roots.push(PathBuf::from("/usr/local/share/steam/compatibilitytools.d"));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for root in roots {
        if let Ok(rd) = fs::read_dir(&root) {
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("GE-Proton") && p.join("proton").is_file() {
                    found.push(p);
                }
            }
        }
    }
    found.into_iter().max_by_key(|p| dir_name(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{InstallKind, LaunchRequest, LaunchTarget};

    fn target(kind: InstallKind) -> LaunchTarget {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from(format!(
            "/tmp/xc2-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        LaunchTarget {
            kind,
            executable: root.join("xc2_boot.exe"),
            run_dir: root.clone(),
            launcher_dir: root.clone(),
            exefs: root.join("game/exefs"),
            romfs: root.join("game/romfs-301"),
            save_dir: root.join("save"),
            shader_cache: root.join("shader_cache/spirv"),
            missing_shaders: root.join("work/missing"),
            logs_dir: root.join("work/logs"),
            nxrt_ini: root.join("nxrt.ini"),
            launch_env: Some(root.join("launch.env")),
            aoc_dir: None,
            checkout_script: None,
            platform_root: root.join("state/proton"),
        }
    }

    fn write_exe(t: &LaunchTarget) {
        let parent = t.executable.parent().unwrap();
        std::fs::create_dir_all(parent).unwrap();
        std::fs::write(&t.executable, b"MZ").unwrap();
    }

    /// A real `umu-run` file, so selection never depends on the host's `PATH`. Hermetic tests
    /// must not pass `/usr/bin/umu-run`: a clean machine may not have UMU installed.
    fn temp_umu(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from(format!(
            "/tmp/xc2-umu-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("umu-run");
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        path
    }

    #[test]
    fn custom_runner_is_prepended_and_cwd_is_run_dir() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let b = ProtonBackend::from_words(vec!["/usr/bin/umu-run".into()]).unwrap();
        let plan = b
            .plan(
                &t,
                &LaunchRequest {
                    session_stamp: Some(42),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(plan.program, "/usr/bin/umu-run");
        assert_eq!(plan.args[0], t.executable.to_string_lossy());
        assert_eq!(plan.cwd, t.run_dir);
        assert!(plan.args.contains(&"--exefs".to_string()));
        assert_eq!(
            plan.env.get("NXRT_INI").unwrap(),
            &t.nxrt_ini.to_string_lossy()
        );
        assert_eq!(
            plan.env.get("NXRT_LOG").unwrap(),
            &t.logs_dir.join("play-42.log").to_string_lossy()
        );
        assert_eq!(plan.env.get("NXRT_XC2_FPS").unwrap(), "60");
        assert_eq!(plan.env.get("NXRT_NVN_PRESENT_INTERVAL_HZ").unwrap(), "60");
    }

    #[test]
    fn package_plan_passes_the_patched_exefs_when_state_and_main_exist() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let patched = t.run_dir.join("build").join("exefs-patched");
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join("m3_state.json"), b"{}").unwrap();
        std::fs::write(patched.join("main"), b"patched").unwrap();
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let plan = b.plan(&t, &LaunchRequest::default()).unwrap();
        let exefs = plan.args.iter().position(|arg| arg == "--exefs").unwrap();
        assert_eq!(plan.args[exefs + 1], patched.to_string_lossy());
        assert!(plan
            .notes
            .iter()
            .any(|note| note == &format!("exefs: {} (patched)", patched.display())));
        let _ = std::fs::remove_dir_all(&t.run_dir);
    }

    #[test]
    fn package_plan_keeps_the_vanilla_exefs_without_a_complete_patch() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let patched = t.run_dir.join("build").join("exefs-patched");
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join("m3_state.json"), b"{}").unwrap();
        // No `main`: upstream treats the patch as incomplete and launches vanilla.
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let plan = b.plan(&t, &LaunchRequest::default()).unwrap();
        let exefs = plan.args.iter().position(|arg| arg == "--exefs").unwrap();
        assert_eq!(plan.args[exefs + 1], t.exefs.to_string_lossy());
        assert!(plan
            .notes
            .iter()
            .any(|note| note == &format!("exefs: {} (vanilla)", t.exefs.display())));
        let _ = std::fs::remove_dir_all(&t.run_dir);
    }

    #[test]
    fn safe_mode_overrides_mods_and_language_is_exported() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let plan = b
            .plan(
                &t,
                &LaunchRequest {
                    safe_mode: true,
                    language: Some("Japanese".into()),
                    fps: Some(120),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            plan.env.get("NXRT_FS_MODS").unwrap(),
            "__safe_mode_no_mods__"
        );
        assert_eq!(plan.env.get("NXRT_SYSTEM_LANGUAGE").unwrap(), "Japanese");
        assert_eq!(plan.env.get("NXRT_XC2_FPS").unwrap(), "120");
        assert_eq!(plan.env.get("NXRT_NVN_PRESENT_INTERVAL_HZ").unwrap(), "120");
    }

    #[test]
    fn launch_env_is_loaded_from_file_when_not_supplied() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        std::fs::create_dir_all(&t.run_dir).unwrap();
        std::fs::write(
            t.launch_env.as_ref().unwrap(),
            "# comment\nXC2_301_BOOTPARAM=1\nNXRT_MEMORY_LIMIT_GB=24\n",
        )
        .unwrap();
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let plan = b.plan(&t, &LaunchRequest::default()).unwrap();
        assert_eq!(plan.env.get("XC2_301_BOOTPARAM").unwrap(), "1");
        assert_eq!(plan.env.get("NXRT_MEMORY_LIMIT_GB").unwrap(), "24");
    }

    #[test]
    fn umu_runner_sets_game_id_proton_path_and_prefix() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let umu = temp_umu("umu-env");
        let options = ProtonOptions {
            umu_run: Some(umu.clone()),
            proton_path: Some(PathBuf::from("/games/GE-Proton9-20")),
            wine_prefix: Some(PathBuf::from("/games/prefix")),
            home: Some(PathBuf::from("/home/nobody")),
            ..Default::default()
        };
        let b = ProtonBackend::discover(&options, &t).unwrap();
        assert_eq!(b.id(), BackendId::Proton);
        assert!(is_umu(b.words()));
        let plan = b.plan(&t, &LaunchRequest::default()).unwrap();
        assert_eq!(plan.env.get("GAMEID").unwrap(), "0");
        assert_eq!(plan.env.get("PROTONPATH").unwrap(), "/games/GE-Proton9-20");
        assert_eq!(plan.env.get("WINEPREFIX").unwrap(), "/games/prefix");
        let _ = std::fs::remove_dir_all(umu.parent().unwrap());
    }

    #[test]
    fn discover_uses_the_per_install_prefix_and_never_the_home_prefix() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let install = t.run_dir.clone();
        let managed = managed_runner_fixture(&install.join("managed"), "GE-Proton11-17");
        let umu = install.join("umu-run");
        std::fs::write(&umu, b"#!/bin/sh\nexit 0\n").unwrap();
        let options = ProtonOptions {
            umu_run: Some(umu.clone()),
            managed_proton_root: Some(install.join("managed")),
            install_root: Some(install.clone()),
            home: Some(PathBuf::from("/home/nobody")),
            ..Default::default()
        };
        let backend = ProtonBackend::discover(&options, &t).unwrap();
        let selection = backend.selection().expect("discover keeps the selection");
        assert_eq!(selection.version, "GE-Proton11-17");
        assert_eq!(
            selection.wine_prefix,
            install.join("compatdata").join("pfx")
        );
        assert_eq!(selection.compat_data_path, install.join("compatdata"));
        let plan = backend.plan(&t, &LaunchRequest::default()).unwrap();
        assert_eq!(
            plan.env.get("WINEPREFIX").map(String::as_str),
            Some(selection.wine_prefix.to_string_lossy().as_ref())
        );
        assert_eq!(
            plan.env.get("STEAM_COMPAT_DATA_PATH").map(String::as_str),
            Some(selection.compat_data_path.to_string_lossy().as_ref())
        );
        assert_eq!(plan.env.get("GAMEID").map(String::as_str), Some("0"));
        assert_eq!(
            plan.env.get("PROTONPATH").map(String::as_str),
            Some(managed.to_string_lossy().as_ref())
        );
        assert!(plan.notes.iter().any(|n| n.contains("WINEPREFIX")));
        assert!(plan.notes.iter().any(|n| n.starts_with("args:")));

        let state = backend.prepare(&t).unwrap().unwrap();
        assert!(state.prefix.is_dir());
        assert!(state.compat_data_path.is_dir());
        assert!(!state.initialised);

        let _ = std::fs::remove_dir_all(&install);
    }

    #[test]
    fn capability_rejects_missing_package_executable() {
        let t = target(InstallKind::Package);
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let report = b.capability(&t);
        assert!(!report.available);
        assert!(report.reason.unwrap().contains("xc2_boot.exe"));
    }

    #[test]
    fn capability_accepts_existing_package_executable() {
        let t = target(InstallKind::Package);
        write_exe(&t);
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        assert!(b.capability(&t).available);
    }

    #[test]
    fn checkout_uses_script_and_fps_flag() {
        let mut t = target(InstallKind::Checkout);
        let script = t.run_dir.join("play-301.cmd");
        std::fs::create_dir_all(&t.run_dir).unwrap();
        std::fs::write(&script, b"@echo off\n").unwrap();
        t.checkout_script = Some(script.clone());
        let b = ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let plan = b
            .plan(
                &t,
                &LaunchRequest {
                    fps: Some(30),
                    session_stamp: Some(7),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(plan.args[0], script.to_string_lossy());
        assert_eq!(plan.args[1], "-30");
        assert_eq!(plan.env.get("NXRT_XC2_FPS").unwrap(), "0");
    }
    fn managed_runner_fixture(root: &Path, version: &str) -> PathBuf {
        let runner = root.join("runners").join(version);
        std::fs::create_dir_all(&runner).unwrap();
        std::fs::write(runner.join("proton"), b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(runner.join("version"), version).unwrap();
        let manifest = serde_json::json!({
            "schema": 1,
            "active": version,
            "previous": null,
            "updated_at": "2026-01-01T00:00:00Z",
            "versions": [{
                "version": version,
                "folder": version,
                "url": "https://example.invalid/archive.tar.gz",
                "sha512": "a".repeat(128),
                "installed_at": "2026-01-01T00:00:00Z",
                "source": "github:GloriousEggroll/proton-ge-custom",
                "size": 1,
                "archive_name": "archive.tar.gz",
                "release_notes": null
            }]
        });
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        runner
    }

    #[test]
    fn managed_proton_root_is_resolved_from_the_manifest() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from(format!(
            "/tmp/xc2-managed-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let runner = managed_runner_fixture(&root, "GE-Proton9-25");
        let options = ProtonOptions {
            managed_proton_root: Some(root.clone()),
            ..Default::default()
        };
        assert_eq!(find_managed_proton(&options, None), Some(runner.clone()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn umu_uses_the_managed_runner_before_an_external_ge_proton() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = PathBuf::from(format!(
            "/tmp/xc2-managed-umu-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let runner = managed_runner_fixture(&root, "GE-Proton9-25");
        let t = target(InstallKind::Package);
        write_exe(&t);
        let umu = temp_umu("managed");
        let options = ProtonOptions {
            umu_run: Some(umu.clone()),
            managed_proton_root: Some(root.clone()),
            home: Some(PathBuf::from("/nonexistent-home-for-managed-test")),
            ..Default::default()
        };
        let backend = ProtonBackend::discover(&options, &t).unwrap();
        assert!(is_umu(backend.words()));
        let plan = backend.plan(&t, &LaunchRequest::default()).unwrap();
        assert_eq!(
            plan.env.get("PROTONPATH").map(String::as_str),
            Some(runner.to_string_lossy().as_ref())
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(umu.parent().unwrap());
    }
}
