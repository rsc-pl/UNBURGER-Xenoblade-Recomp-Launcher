// SPDX-License-Identifier: GPL-3.0-or-later
//! Execution-backend boundary.
//!
//! Defines the execution plans used by Play and Setup: Proton for the supported Linux
//! compatibility route, native Linux ELF, and native Windows PE. A caller selects the backend
//! explicitly.
//!
//! The GUI and the setup/config/mods/voice/update/diagnostics code never construct a game
//! process themselves. They ask [`select_backend`] for an [`ExecutionBackend`] and submit a
//! [`LaunchTarget`] plus a [`LaunchRequest`]. [`proton::ProtonBackend`],
//! [`native_linux::NativeLinuxBackend`] and [`native_windows::NativeWindowsBackend`] implement
//! the same [`ExecutionBackend`] contract.

pub mod native_linux;
pub mod native_windows;
pub mod proton;
pub mod selection;
pub mod xb1_native;
pub mod xb3_native;
pub mod xcx_native;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Stable identifier used in logs, manifests, capability reports and on-disk artifact folders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendId {
    Proton,
    NativeLinux,
    /// A native Windows PE executed directly by the Windows host, without Proton, UMU or Wine.
    NativeWindows,
}

impl BackendId {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendId::Proton => "proton",
            BackendId::NativeLinux => "native-linux",
            BackendId::NativeWindows => crate::platform::native_windows::BACKEND_ID_STR,
        }
    }

    /// True when the game executable runs directly on the host without Proton, UMU or Wine.
    pub const fn is_native(self) -> bool {
        matches!(self, BackendId::NativeLinux | BackendId::NativeWindows)
    }

    /// Accept the names used by the launcher config, environment and command line. Unknown
    /// values are `None`; the caller keeps its default instead of guessing a backend.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "proton" | "windows" | "windows-gnu" | "wine" => Some(BackendId::Proton),
            "native" | "native-linux" | "native_linux" | "linux" | "linux-gnu" | "elf" => {
                Some(BackendId::NativeLinux)
            }
            "native-windows" | "native_windows" | "windows-native" | "windows_native"
            | "native-windows-x64" => Some(BackendId::NativeWindows),
            _ => None,
        }
    }

    /// The compile target this backend consumes. Used by Setup so the doctor and the `link` step
    /// agree with the selected backend.
    pub const fn build_target(self) -> crate::runtime::BuildTarget {
        match self {
            BackendId::Proton => crate::runtime::BuildTarget::WindowsGnu,
            BackendId::NativeLinux => crate::runtime::BuildTarget::LinuxGnu,
            BackendId::NativeWindows => crate::runtime::BuildTarget::WindowsNative,
        }
    }
}

impl std::str::FromStr for BackendId {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or(())
    }
}

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the installation was produced. The package layout is the release path; checkout is kept
/// for development because upstream's checkout setup produces a different executable/script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    Package,
    Checkout,
}

/// Concrete paths the backend needs. These are data; the GUI/setup layer decides where the
/// shared and platform-specific roots live.
#[derive(Clone, Debug)]
pub struct LaunchTarget {
    pub kind: InstallKind,
    /// Executable to start (for example `xc2_boot.exe` or a native title executable). For checkout
    /// mode this is the game exe used by the developer script; it is still passed for
    /// logging/validation.
    pub executable: PathBuf,
    /// Folder the game runs in and resolves relative ini paths against.
    pub run_dir: PathBuf,
    /// Folder holding `upscalers/`, `fonts/` and other launcher-level assets.
    pub launcher_dir: PathBuf,
    pub exefs: PathBuf,
    pub romfs: PathBuf,
    pub save_dir: PathBuf,
    pub shader_cache: PathBuf,
    pub missing_shaders: PathBuf,
    pub logs_dir: PathBuf,
    pub nxrt_ini: PathBuf,
    /// Package engine's `launch.env`; absent in checkout mode.
    pub launch_env: Option<PathBuf>,
    pub aoc_dir: Option<PathBuf>,
    /// Checkout mode only: the developer `play-301.cmd` equivalent.
    pub checkout_script: Option<PathBuf>,
    /// Platform-specific prefix/state root for this backend.
    pub platform_root: PathBuf,
}

/// The ExeFS directory the engine must read.
///
/// Upstream has exactly one rule (`play.rs:253-258`; `xc2_setup.py:1343-1344,2327-2334`):
/// `build/exefs-patched` is selected **only** when `m3_state.json` exists and does not record
/// `active: false`, and `main` exists there; otherwise the vanilla `exefs` directory is used. A
/// half-written patch directory (a module without state, or state without a module) therefore
/// never becomes a launch input, and a staging copy left behind by an earlier install is ignored
/// while the patch state is Original.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExefsResolution {
    /// Directory to pass as `--exefs`.
    pub path: PathBuf,
    /// True when the patched copy was selected.
    pub patched: bool,
}

impl ExefsResolution {
    /// Stable label for logs and diagnostics: `patched` or `vanilla`.
    pub fn label(&self) -> &'static str {
        if self.patched {
            "patched"
        } else {
            "vanilla"
        }
    }
}

/// Resolve the ExeFS directory from an install root. This is a pure probe: it only checks
/// `is_file` and never creates, copies or guesses. It uses the same patch-state rule as the lift
/// and link ([`crate::setup::exefs_input`]): an active state selects `build/exefs-patched`,
/// anything else keeps `install/exefs`.
pub fn effective_exefs(install_root: &Path) -> ExefsResolution {
    let patched = install_root.join("build").join("exefs-patched");
    if crate::setup::exefs_input::staged_patch_is_active(install_root)
        && patched.join("main").is_file()
    {
        ExefsResolution {
            path: patched,
            patched: true,
        }
    } else {
        ExefsResolution {
            path: install_root.join("exefs"),
            patched: false,
        }
    }
}

/// Resolve the ExeFS directory for a concrete [`LaunchTarget`].
///
/// The patched copy always lives under the install root (`target.run_dir/build/exefs-patched`).
/// When it is not selected, the target's configured vanilla ExeFS path is kept instead of the
/// conventional `install_root/exefs`, so a custom layout still launches the folder it declared.
pub fn effective_exefs_for(target: &LaunchTarget) -> ExefsResolution {
    let mut resolution = effective_exefs(&target.run_dir);
    if !resolution.patched {
        resolution.path = target.exefs.clone();
    }
    resolution
}

/// How the runtime presents the game. Proton, the native Linux ELF and the native Windows PE
/// accept `--gfx window|headless`, so this is a backend-neutral request field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GfxMode {
    #[default]
    Window,
    Headless,
}

impl GfxMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            GfxMode::Window => "window",
            GfxMode::Headless => "headless",
        }
    }
}

/// User choices shared across backends. Values are already validated by config code.
#[derive(Clone, Debug, Default)]
pub struct LaunchRequest {
    pub safe_mode: bool,
    /// `[xc2] fps`, if already read. `None` keeps the 60/60 default.
    pub fps: Option<u32>,
    /// `[system] language`, if already read.
    pub language: Option<String>,
    /// `launch.env`, if already read.
    pub launch_env: BTreeMap<String, String>,
    /// Environment overrides from the user's runner settings.
    pub extra_env: BTreeMap<String, String>,
    /// Deterministic session stamp for log names/tests. `None` uses wall-clock seconds.
    pub session_stamp: Option<u64>,
    /// Windowed (default) or headless presentation. All backends consume it.
    pub gfx: GfxMode,
    /// Per-game CPU scheduling policy from the launcher document. The plan service resolves it
    /// against the live topology and the runtime's own advanced override before spawn.
    pub sched: crate::sched::SchedPolicy,
}

/// A fully resolved process invocation. `program` is never a shell string; `args` are separate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    pub backend: BackendId,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Variables inherited from the host that must be removed (AppImage leakage, etc.).
    pub env_remove: Vec<String>,
    /// Human-readable explanation for diagnostics; never parsed.
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityReport {
    pub backend: BackendId,
    pub available: bool,
    pub reason: Option<String>,
    /// Non-fatal facts (selected Proton version, prefix path, missing optional assets).
    pub details: Vec<String>,
}

impl CapabilityReport {
    pub fn available(backend: BackendId, details: Vec<String>) -> Self {
        Self {
            backend,
            available: true,
            reason: None,
            details,
        }
    }

    pub fn unavailable(backend: BackendId, reason: impl Into<String>) -> Self {
        Self {
            backend,
            available: false,
            reason: Some(reason.into()),
            details: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub enum BackendError {
    Unavailable(String),
    InvalidTarget(String),
    Spawn(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendError::Unavailable(s) => write!(f, "no execution backend is available: {s}"),
            BackendError::InvalidTarget(s) => write!(f, "invalid launch target: {s}"),
            BackendError::Spawn(s) => write!(f, "could not start the game: {s}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// The one interface the GUI/orchestrator sees. Implementations must be pure with respect to
/// planning: `plan` may probe the filesystem but must not spawn the game or mutate the install.
pub trait ExecutionBackend: Send + Sync {
    fn id(&self) -> BackendId;

    /// Can this backend run this target on this host right now?
    fn capability(&self, target: &LaunchTarget) -> CapabilityReport;

    /// Resolve the process command, environment and working directory. No side effects.
    fn plan(
        &self,
        target: &LaunchTarget,
        request: &LaunchRequest,
    ) -> Result<LaunchPlan, BackendError>;

    /// Prepare per-install state, such as a compatibility prefix, before spawning the first
    /// process. Backends without preparation requirements use the default implementation.
    ///
    /// This is a service-layer side effect, not planning: `plan` stays pure.
    fn prepare(
        &self,
        _target: &LaunchTarget,
    ) -> Result<Option<selection::PrefixLayoutState>, BackendError> {
        Ok(None)
    }
}

/// Ask each supplied backend in priority order and return the first available one.
///
/// Backend priority is determined by the order of the supplied slice. When none is available,
/// the error includes the capability report for each backend.
pub fn select_backend<'a>(
    target: &LaunchTarget,
    backends: &[&'a dyn ExecutionBackend],
) -> Result<&'a dyn ExecutionBackend, BackendError> {
    let mut reasons = Vec::new();
    for backend in backends {
        let report = backend.capability(target);
        if report.available {
            return Ok(*backend);
        }
        reasons.push(format!(
            "{}: {}",
            backend.id(),
            report
                .reason
                .unwrap_or_else(|| "unavailable for an unknown reason".into())
        ));
    }
    if reasons.is_empty() {
        reasons.push("no execution backend was registered".into());
    }
    Err(BackendError::Unavailable(reasons.join("; ")))
}

/// Split a runner setting the way the upstream launcher does: spaces separate words, single and
/// double quotes group them, and a backslash escapes the next character.
pub fn split_runner_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut any = false;
    let mut quote: Option<char> = None;
    let mut it = input.chars();
    while let Some(c) = it.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => cur.push(c),
            (q, '\\') => match it.next() {
                Some(n) if q.is_none() || matches!(n, '"' | '\\' | '$' | '`') => cur.push(n),
                Some(n) => {
                    cur.push('\\');
                    cur.push(n);
                }
                None => cur.push('\\'),
            },
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// `[xc2] fps` -> `(NXRT_XC2_FPS, NXRT_NVN_PRESENT_INTERVAL_HZ)`.
pub fn fps_environment(fps: Option<u32>) -> (String, String) {
    match fps {
        Some(0) | Some(30) => ("0".into(), "30".into()),
        Some(n) if (31..=240).contains(&n) => (n.to_string(), n.to_string()),
        _ => ("60".into(), "60".into()),
    }
}

/// Folders a Steam Linux Runtime container cannot see by itself, or `None`.
pub fn container_mounts(dirs: &[PathBuf], home: Option<&Path>) -> Option<String> {
    let shared = ["/mnt", "/media", "/run/media"];
    let mut out: Vec<&Path> = Vec::new();
    for d in dirs {
        let s = d.to_string_lossy();
        if !s.starts_with('/')
            || s.contains(':')
            || shared.iter().any(|p| d.starts_with(p))
            || home.is_some_and(|h| d.starts_with(h))
        {
            continue;
        }
        if !out.iter().any(|k| d.starts_with(k)) {
            out.retain(|k| !k.starts_with(d));
            out.push(d);
        }
    }
    (!out.is_empty()).then(|| {
        out.iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":")
    })
}

/// True when the runner vector names `umu-run` (also behind `env VAR=...`).
pub fn is_umu(runner: &[String]) -> bool {
    let mut it = runner.iter();
    let mut in_env = false;
    while let Some(w) = it.next() {
        if !in_env && w == "env" {
            in_env = true;
        } else if in_env && (w == "-u" || w == "--unset") {
            it.next();
        } else if !(w.contains('=') || (in_env && w.starts_with('-'))) {
            return Path::new(w).file_name().is_some_and(|n| n == "umu-run");
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_runner_setting_like_a_shell() {
        assert_eq!(
            split_runner_words(r#""/path/Proton - Experimental/proton" run"#),
            vec!["/path/Proton - Experimental/proton", "run"]
        );
        assert_eq!(
            split_runner_words("env GAMEID=1 umu-run"),
            vec!["env", "GAMEID=1", "umu-run"]
        );
        assert_eq!(
            split_runner_words(r#""C:\games" "a\"b""#),
            vec![r"C:\games", r#"a"b"#]
        );
    }

    #[test]
    fn maps_fps_to_runtime_environment() {
        assert_eq!(fps_environment(Some(0)), ("0".into(), "30".into()));
        assert_eq!(fps_environment(Some(30)), ("0".into(), "30".into()));
        assert_eq!(fps_environment(Some(60)), ("60".into(), "60".into()));
        assert_eq!(fps_environment(Some(120)), ("120".into(), "120".into()));
        assert_eq!(fps_environment(Some(500)), ("60".into(), "60".into()));
        assert_eq!(fps_environment(None), ("60".into(), "60".into()));
    }

    fn exefs_fixture(name: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "xc2-exefs-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn effective_exefs_selects_the_patched_copy_when_state_and_main_exist() {
        let root = exefs_fixture("patched");
        let patched = root.join("build").join("exefs-patched");
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join("m3_state.json"), b"{}").unwrap();
        std::fs::write(patched.join("main"), b"patched").unwrap();
        let resolution = effective_exefs(&root);
        assert!(resolution.patched);
        assert_eq!(resolution.path, patched);
        assert_eq!(resolution.label(), "patched");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn effective_exefs_falls_back_to_vanilla_when_the_patch_is_absent() {
        let root = exefs_fixture("absent");
        let resolution = effective_exefs(&root);
        assert!(!resolution.patched);
        assert_eq!(resolution.path, root.join("exefs"));
        assert_eq!(resolution.label(), "vanilla");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn effective_exefs_rejects_a_metadata_only_patch() {
        let root = exefs_fixture("no-main");
        let patched = root.join("build").join("exefs-patched");
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join("m3_state.json"), b"{}").unwrap();
        let resolution = effective_exefs(&root);
        assert!(!resolution.patched);
        assert_eq!(resolution.path, root.join("exefs"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn effective_exefs_rejects_a_main_only_patch() {
        let root = exefs_fixture("no-state");
        let patched = root.join("build").join("exefs-patched");
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join("main"), b"patched").unwrap();
        let resolution = effective_exefs(&root);
        assert!(!resolution.patched);
        assert_eq!(resolution.path, root.join("exefs"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn effective_exefs_ignores_an_inactive_state_and_its_stale_modules() {
        let root = exefs_fixture("inactive");
        let patched = root.join("build").join("exefs-patched");
        std::fs::create_dir_all(&patched).unwrap();
        std::fs::write(patched.join("m3_state.json"), br#"{"active":false}"#).unwrap();
        std::fs::write(patched.join("main"), b"stale").unwrap();
        let resolution = effective_exefs(&root);
        assert!(!resolution.patched);
        assert_eq!(resolution.path, root.join("exefs"));
        assert_eq!(resolution.label(), "vanilla");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn effective_exefs_keeps_the_original_tree_after_the_patch_is_removed() {
        let root = exefs_fixture("removed");
        std::fs::create_dir_all(root.join("exefs")).unwrap();
        std::fs::write(root.join("exefs").join("main"), b"original").unwrap();
        let resolution = effective_exefs(&root);
        assert!(!resolution.patched);
        assert_eq!(resolution.path, root.join("exefs"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mounts_only_folders_a_container_cannot_see() {
        let p = |s: &str| PathBuf::from(s);
        let home = p("/home/me");
        let dirs = [
            p("/home/me/game"),
            p("/cracks/ROMs/FEFW/romfs"),
            p("/cracks/ROMs/FEFW/exefs"),
            p("/cracks/ROMs"),
            p("/mnt/sd/x"),
            p("/run/media/me/sd"),
        ];
        assert_eq!(
            container_mounts(&dirs, Some(&home)).as_deref(),
            Some("/cracks/ROMs")
        );
        assert_eq!(
            container_mounts(&[p("/home/me/a"), p("/media/b"), p("/a:b")], Some(&home)),
            None
        );
    }

    #[test]
    fn recognises_umu_through_env() {
        let w = |s: &str| split_runner_words(s);
        assert!(is_umu(&w("umu-run")));
        assert!(is_umu(&w("env GAMEID=1 /usr/bin/umu-run")));
        assert!(!is_umu(&w("wine")));
    }

    struct AlwaysAvailable(BackendId);

    impl ExecutionBackend for AlwaysAvailable {
        fn id(&self) -> BackendId {
            self.0
        }
        fn capability(&self, _target: &LaunchTarget) -> CapabilityReport {
            CapabilityReport::available(self.0, vec![])
        }
        fn plan(
            &self,
            _target: &LaunchTarget,
            _request: &LaunchRequest,
        ) -> Result<LaunchPlan, BackendError> {
            Err(BackendError::Unavailable(
                "test backend does not plan".into(),
            ))
        }
    }

    #[test]
    fn selection_is_backend_agnostic_and_ordered() {
        let target = LaunchTarget {
            kind: InstallKind::Package,
            executable: PathBuf::from("/nonexistent/xc2_boot.exe"),
            run_dir: PathBuf::from("/tmp"),
            launcher_dir: PathBuf::from("/tmp"),
            exefs: PathBuf::from("/tmp/exefs"),
            romfs: PathBuf::from("/tmp/romfs"),
            save_dir: PathBuf::from("/tmp/save"),
            shader_cache: PathBuf::from("/tmp/shader"),
            missing_shaders: PathBuf::from("/tmp/missing"),
            logs_dir: PathBuf::from("/tmp/logs"),
            nxrt_ini: PathBuf::from("/tmp/nxrt.ini"),
            launch_env: None,
            aoc_dir: None,
            checkout_script: None,
            platform_root: PathBuf::from("/tmp/platform"),
        };
        let proton = proton::ProtonBackend::from_words(vec!["wine".into()]).unwrap();
        let native = AlwaysAvailable(BackendId::NativeLinux);
        let order: [&dyn ExecutionBackend; 2] = [&proton, &native];
        let picked = select_backend(&target, &order).unwrap();
        // Proton rejects the missing exe; the next registered backend is selected.
        assert_eq!(picked.id(), BackendId::NativeLinux);
        let none: [&dyn ExecutionBackend; 0] = [];
        let err = match select_backend(&target, &none) {
            Ok(_) => panic!("an empty backend list cannot select anything"),
            Err(err) => err,
        };
        assert!(err
            .to_string()
            .contains("no execution backend was registered"));
    }
}
