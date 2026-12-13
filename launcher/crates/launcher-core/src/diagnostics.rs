// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostics split. Shared diagnostics describe the install and the game session; platform
//! diagnostics describe a runner/prefix/target. The UI reads both, but an update or a backend
//! switch must not mix them.
//!
//! The module provides a read-only report collector, log tailing with filters, and a deliberately
//! narrow archive exporter:
//!
//! * [`collect_diagnostics`] never spawns a process and never writes to the install. It reads
//!   versions, backend capability, setup evidence, Proton/update/UNBURGER manifests, config
//!   validation, mod/voice status and a small OS/GPU fact sheet.
//! * [`read_log_tail`] streams a file and keeps only the last matching lines, so a multi-gigabyte
//!   game log does not have to fit in memory.
//! * [`export_zip`] / [`export_tar_gz`] write logs and manifests only. Player saves are included
//!   **only** when the caller explicitly opts in, and dumps (`romfs`/`exefs`) are never exported.
//!   Archive member names are normalised and cannot escape the archive root.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::json;
use zip::write::SimpleFileOptions;

use crate::backend::{BackendId, CapabilityReport, LaunchTarget};
use crate::config::model::{self as settings_model, SettingFile};
use crate::config::writer::{Ini, SettingsPaths};
use crate::game::GameKind;
use crate::mods::ModsManager;
use crate::proton_manager::manager::ProtonManifest;
use crate::storage::StorageLayout;
use crate::voice::VoiceManager;

/// Schema of `report.json` inside an exported archive.
pub const REPORT_SCHEMA: u32 = 1;
/// Default number of lines kept by the report/log viewer.
pub const DEFAULT_LOG_TAIL: usize = 200;
/// Hard cap for one exported log member. The full log stays on disk.
pub const MAX_EXPORTED_LOG_LINES: usize = 5_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticsLayout {
    /// `work/logs` in a package: session logs, shared because the game writes them.
    pub session_logs: PathBuf,
    /// Backend/target-specific setup and runner logs.
    pub platform_logs: PathBuf,
    /// `work/setup.log`-style engine log.
    pub setup_log: PathBuf,
    /// Update download/install log.
    pub update_log: PathBuf,
    /// Where a future CLI/UI export writes reports (`work/reports`).
    pub reports_dir: PathBuf,
    pub backend: BackendId,
}

impl DiagnosticsLayout {
    pub fn from_storage(s: &StorageLayout) -> Self {
        let work = s.shared.root.join("work");
        Self {
            session_logs: s.platform.logs_dir.clone(),
            platform_logs: s.platform.logs_dir.clone(),
            setup_log: work.join("setup.log"),
            update_log: work.join("updates").join("update.log"),
            reports_dir: work.join("reports"),
            backend: s.platform.backend,
        }
    }

    /// The log file for one play session, matching upstream's `play-<unix-seconds>.log`.
    pub fn play_log(&self, stamp: u64) -> PathBuf {
        self.session_logs.join(format!("play-{stamp}.log"))
    }

    pub fn play_stderr(&self, stamp: u64) -> PathBuf {
        self.session_logs.join(format!("play-{stamp}.err.txt"))
    }
}

/// A backend must be able to explain what it will do without starting anything. The GUI shows
/// these lines on the diagnostics page and in the Play confirmation.
///
/// The struct keeps the original `backend`/`available`/`lines` triple and adds the facts a support
/// report needs: the target it was asked about, the executable it resolved, and which
/// prerequisites are missing. `lines` remains the human-facing projection so existing callers do
/// not have to parse the structured fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendDiagnostic {
    pub backend: BackendId,
    pub available: bool,
    pub lines: Vec<String>,
    pub target: Option<String>,
    pub executable: Option<PathBuf>,
    pub missing: Vec<String>,
    pub reason: Option<String>,
}

impl BackendDiagnostic {
    pub fn from_capability(
        backend: BackendId,
        capability: &CapabilityReport,
        target: Option<&LaunchTarget>,
    ) -> Self {
        let executable = target.map(|t| t.executable.clone());
        let mut lines = Vec::new();
        lines.push(format!("backend: {backend}"));
        if let Some(target) = target {
            lines.push(format!(
                "target executable: {}",
                target.executable.display()
            ));
            lines.push(format!("run directory: {}", target.run_dir.display()));
            let exefs = crate::backend::effective_exefs_for(target);
            lines.push(format!(
                "effective exefs: {} ({})",
                exefs.path.display(),
                exefs.label()
            ));
            lines.push(format!(
                "runtime present: {}",
                if target.executable.is_file() {
                    "yes"
                } else {
                    "no"
                }
            ));
        }
        lines.push(format!(
            "capability: {}",
            if capability.available {
                "available"
            } else {
                "unavailable"
            }
        ));
        if let Some(reason) = &capability.reason {
            lines.push(format!("reason: {reason}"));
        }
        for detail in &capability.details {
            lines.push(format!("detail: {detail}"));
        }
        let missing = target
            .into_iter()
            .flat_map(|t| {
                [
                    ("executable", &t.executable),
                    ("ExeFS", &t.exefs),
                    ("RomFS", &t.romfs),
                ]
                .into_iter()
                .filter(|(_, path)| !path.exists())
                .map(|(name, path)| format!("{name} missing: {}", path.display()))
                .collect::<Vec<_>>()
            })
            .collect();
        Self {
            backend,
            available: capability.available,
            lines,
            target: target.map(|t| {
                format!(
                    "{} ({})",
                    t.executable.display(),
                    if t.kind == crate::backend::InstallKind::Package {
                        "package"
                    } else {
                        "checkout"
                    }
                )
            }),
            executable,
            missing,
            reason: capability.reason.clone(),
        }
    }

    /// A diagnostic for the case where no backend object exists at all (discovery failed).
    pub fn unavailable(backend: BackendId, reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            backend,
            available: false,
            lines: vec![format!("backend: {backend}"), format!("reason: {reason}")],
            target: None,
            executable: None,
            missing: vec![reason.clone()],
            reason: Some(reason),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionInfo {
    pub launcher: String,
    /// The upstream runtime payload (`PAYLOAD-VERSION` or the package's own version).
    pub upstream_runtime: String,
    /// Active managed GE-Proton version, when a Proton manifest is available.
    pub ge_proton: Option<String>,
    /// Required game content version for the selected title.
    pub game: String,
}

impl VersionInfo {
    pub fn lines(&self) -> Vec<String> {
        vec![
            format!("launcher: {}", self.launcher),
            format!("upstream runtime: {}", self.upstream_runtime),
            format!(
                "GE-Proton: {}",
                self.ge_proton.as_deref().unwrap_or("not configured")
            ),
            format!("required game version: {}", self.game),
        ]
    }
}

/// Read a one-line runtime version file such as a package's `PAYLOAD-VERSION`.
///
/// Never creates the file and never guesses: `None` means "unknown", which the report renders as
/// an explicit unknown rather than a fabricated version.
pub fn read_payload_version(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let value = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    if value.is_empty() || value.len() > 128 {
        return None;
    }
    Some(value.to_string())
}

// ---------------------------------------------------------------------------------------------
// OS / GPU facts (read-only, no process execution)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemInfo {
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub gpu: String,
    pub gpu_driver: Option<String>,
}

impl Default for SystemInfo {
    fn default() -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            kernel: String::new(),
            arch: std::env::consts::ARCH.to_string(),
            gpu: "not detected".into(),
            gpu_driver: None,
        }
    }
}

impl SystemInfo {
    pub fn lines(&self) -> Vec<String> {
        vec![
            format!("os: {}", self.os),
            format!("kernel: {}", self.kernel),
            format!("arch: {}", self.arch),
            format!("gpu: {}", self.gpu),
            format!(
                "gpu driver: {}",
                self.gpu_driver.as_deref().unwrap_or("unknown")
            ),
        ]
    }
}

/// File roots used by the OS/GPU probe. Tests point these at a fixture directory; the default
/// reads the real procfs/sysfs and never invokes `uname`, `lspci` or any other process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemProbe {
    pub os_release: PathBuf,
    pub kernel_release: PathBuf,
    pub drm: PathBuf,
}

impl Default for SystemProbe {
    fn default() -> Self {
        // These are Linux procfs/sysfs roots. On another host the paths are left empty so the
        // probe reports "not detected" instead of reading an unrelated file. Diagnostics stays
        // read-only; no `uname`/`lspci` process is ever started.
        #[cfg(target_os = "linux")]
        {
            Self {
                os_release: PathBuf::from("/etc/os-release"),
                kernel_release: PathBuf::from("/proc/sys/kernel/osrelease"),
                drm: PathBuf::from("/sys/class/drm"),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                os_release: PathBuf::new(),
                kernel_release: PathBuf::new(),
                drm: PathBuf::new(),
            }
        }
    }
}

impl SystemProbe {
    pub fn read(&self) -> SystemInfo {
        let mut info = SystemInfo {
            os: std::env::consts::OS.to_string(),
            kernel: String::new(),
            arch: std::env::consts::ARCH.to_string(),
            gpu: "not detected".into(),
            gpu_driver: None,
        };
        if let Ok(text) = fs::read_to_string(&self.os_release) {
            if let Some(pretty) = os_pretty_name(&text) {
                info.os = pretty;
            }
        }
        if let Ok(text) = fs::read_to_string(&self.kernel_release) {
            let kernel = text.trim();
            if !kernel.is_empty() {
                info.kernel = kernel.to_string();
            }
        }
        if let Some((gpu, driver)) = first_gpu(&self.drm) {
            info.gpu = gpu;
            info.gpu_driver = driver;
        }
        info
    }
}

fn os_pretty_name(text: &str) -> Option<String> {
    let mut fallback = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => return Some(value.to_string()),
            "NAME" => fallback = Some(value.to_string()),
            _ => {}
        }
    }
    fallback
}

fn first_gpu(drm: &Path) -> Option<(String, Option<String>)> {
    let entries = fs::read_dir(drm).ok()?;
    let mut cards: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("card") && name.len() > 4)
        })
        .collect();
    cards.sort();
    for card in cards {
        let uevent = card.join("device").join("uevent");
        let Ok(text) = fs::read_to_string(uevent) else {
            continue;
        };
        let mut pci_id = None;
        let mut driver = None;
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("PCI_ID=") {
                pci_id = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("DRIVER=") {
                driver = Some(value.trim().to_string());
            }
        }
        if let Some(pci_id) = pci_id {
            return Some((pci_id, driver));
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Log tailing
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    pub const ALL: [LogLevel; 4] = [
        LogLevel::Error,
        LogLevel::Warn,
        LogLevel::Info,
        LogLevel::Debug,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
        }
    }

    pub fn matches(self, line: &str) -> bool {
        classify_line(line) == self
    }
}

fn classify_line(line: &str) -> LogLevel {
    let lower = line.to_ascii_lowercase();
    if lower.contains("error")
        || lower.contains("fatal")
        || lower.contains("panic")
        || lower.contains("traceback")
    {
        LogLevel::Error
    } else if lower.contains("warn") {
        LogLevel::Warn
    } else if lower.contains("debug") || lower.contains("trace") {
        LogLevel::Debug
    } else {
        LogLevel::Info
    }
}

/// A UI filter. An empty `levels` list means "all levels"; `search` is a case-insensitive
/// substring. Keeping this pure makes the GUI filter testable without reading a file twice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogFilter {
    pub levels: Vec<LogLevel>,
    pub search: Option<String>,
}

impl LogFilter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn level(level: LogLevel) -> Self {
        Self {
            levels: vec![level],
            search: None,
        }
    }

    pub fn matches(&self, line: &str) -> bool {
        if !self.levels.is_empty() && !self.levels.iter().any(|level| level.matches(line)) {
            return false;
        }
        match &self.search {
            Some(query) if !query.trim().is_empty() => line
                .to_ascii_lowercase()
                .contains(&query.trim().to_ascii_lowercase()),
            _ => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogTail {
    pub path: PathBuf,
    pub lines: Vec<String>,
    /// Lines scanned in the file, not lines kept.
    pub total_lines: usize,
    pub matched_lines: usize,
    /// True when `matched_lines > lines.len()`.
    pub truncated: bool,
    /// A read/IO problem. The path is still reported so the user knows what was attempted.
    pub error: Option<String>,
}

impl LogTail {
    pub fn missing(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lines: Vec::new(),
            total_lines: 0,
            matched_lines: 0,
            truncated: false,
            error: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.error.is_none()
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// Stream `path` and return the last `max_lines` lines accepted by `filter`.
///
/// The whole file is never materialised: only the retained window is held in memory. Non-UTF-8
/// bytes are shown lossily so a broken game log still yields useful context. An unreadable path
/// (a directory, a permission error, a deleted file) produces a `LogTail` with `error` set; it is
/// not a panic and not an empty success.
pub fn read_log_tail(path: &Path, max_lines: usize, filter: &LogFilter) -> LogTail {
    read_log_tail_since(path, None, max_lines, filter)
}

/// Like [`read_log_tail`], but with every line before the last occurrence of `marker` discarded.
///
/// A setup log is appended across runs. Showing its global tail mixes the active run with an
/// unrelated earlier one; starting at the marker keeps the active session identifiable and never
/// hides its first lines behind a previous run's output.
pub fn read_log_tail_since(
    path: &Path,
    marker: Option<&str>,
    max_lines: usize,
    filter: &LogFilter,
) -> LogTail {
    let mut tail = LogTail::missing(path);
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                tail.error = Some(format!("could not read {}: {error}", path.display()));
            }
            return tail;
        }
    };
    let mut reader = BufReader::new(file);
    let mut buffer = Vec::new();
    let mut window: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => break,
            Ok(_) => {
                if buffer.last() == Some(&b'\n') {
                    buffer.pop();
                }
                if buffer.last() == Some(&b'\r') {
                    buffer.pop();
                }
                let line = String::from_utf8_lossy(&buffer).into_owned();
                if marker.is_some_and(|needle| line.contains(needle)) {
                    // A new run starts here: earlier runs stay in the file but not in this view.
                    window.clear();
                    tail.total_lines = 0;
                    tail.matched_lines = 0;
                }
                tail.total_lines += 1;
                if filter.matches(&line) {
                    tail.matched_lines += 1;
                    if max_lines == 0 {
                        continue;
                    }
                    if window.len() == max_lines {
                        window.pop_front();
                    }
                    window.push_back(line);
                }
            }
            Err(error) => {
                tail.error = Some(format!("could not read {}: {error}", path.display()));
                break;
            }
        }
    }
    tail.lines = window.into_iter().collect();
    tail.truncated = tail.matched_lines > tail.lines.len();
    tail
}

// ---------------------------------------------------------------------------------------------
// Report collection
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupReport {
    pub setup_log: LogTail,
    pub install_manifest: PathBuf,
    pub install_manifest_present: bool,
    pub exefs_present: bool,
    pub romfs_present: bool,
    pub executable_present: bool,
}

impl SetupReport {
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "install manifest: {}",
                if self.install_manifest_present {
                    "present"
                } else {
                    "missing"
                }
            ),
            format!("ExeFS: {}", presence(self.exefs_present)),
            format!("RomFS: {}", presence(self.romfs_present)),
            format!("executable: {}", presence(self.executable_present)),
        ];
        lines.push(format!(
            "setup log: {} line(s) scanned, {} shown",
            self.setup_log.total_lines,
            self.setup_log.lines.len()
        ));
        if let Some(error) = &self.setup_log.error {
            lines.push(format!("setup log error: {error}"));
        }
        lines
    }
}

fn presence(value: bool) -> &'static str {
    if value {
        "present"
    } else {
        "missing"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestReport {
    pub id: &'static str,
    pub path: PathBuf,
    pub present: bool,
    pub lines: Vec<String>,
    pub error: Option<String>,
}

impl ManifestReport {
    fn absent(id: &'static str, path: PathBuf, note: &str) -> Self {
        Self {
            id,
            path,
            present: false,
            lines: vec![note.to_string()],
            error: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ConfigValidation {
    pub checked: usize,
    pub invalid: Vec<String>,
    pub unmanaged_keys: Vec<String>,
    pub missing_files: Vec<PathBuf>,
    pub errors: Vec<String>,
}

impl ConfigValidation {
    pub fn is_clean(&self) -> bool {
        self.invalid.is_empty() && self.errors.is_empty()
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!("checked values: {}", self.checked)];
        if self.invalid.is_empty() {
            lines.push("invalid values: none".into());
        } else {
            lines.push(format!("invalid values: {}", self.invalid.len()));
            lines.extend(self.invalid.iter().map(|value| format!("invalid: {value}")));
        }
        if !self.unmanaged_keys.is_empty() {
            lines.push(format!(
                "keys not managed by the settings model: {}",
                self.unmanaged_keys.len()
            ));
            lines.extend(
                self.unmanaged_keys
                    .iter()
                    .take(12)
                    .map(|key| format!("unmanaged: {key}")),
            );
        }
        for path in &self.missing_files {
            lines.push(format!("missing config file: {}", path.display()));
        }
        for error in &self.errors {
            lines.push(format!("config error: {error}"));
        }
        lines
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ContentStatus {
    pub summary: String,
    pub total: usize,
    pub enabled: usize,
    pub invalid: usize,
    pub details: Vec<String>,
}

impl ContentStatus {
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.summary.clone()];
        lines.extend(self.details.iter().cloned());
        lines
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticSection {
    pub id: &'static str,
    pub title: &'static str,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticReport {
    pub schema: u32,
    pub generated_at: String,
    pub versions: VersionInfo,
    pub backend: BackendDiagnostic,
    pub system: SystemInfo,
    pub setup: SetupReport,
    pub manifests: Vec<ManifestReport>,
    pub config: ConfigValidation,
    pub mods: ContentStatus,
    pub voice: ContentStatus,
    pub logs: Vec<LogTail>,
    pub sections: Vec<DiagnosticSection>,
}

impl DiagnosticReport {
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "XC2 launcher diagnostics (schema {})\ngenerated: {}\n",
            self.schema, self.generated_at
        ));
        for section in &self.sections {
            out.push_str(&format!("\n## {}\n", section.title));
            for line in &section.lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    pub fn to_json(&self) -> String {
        let sections: Vec<_> = self
            .sections
            .iter()
            .map(|section| {
                json!({
                    "id": section.id,
                    "title": section.title,
                    "lines": section.lines,
                })
            })
            .collect();
        let manifests: Vec<_> = self
            .manifests
            .iter()
            .map(|manifest| {
                json!({
                    "id": manifest.id,
                    "path": manifest.path,
                    "present": manifest.present,
                    "lines": manifest.lines,
                    "error": manifest.error,
                })
            })
            .collect();
        let logs: Vec<_> = self
            .logs
            .iter()
            .map(|log| {
                json!({
                    "path": log.path,
                    "total_lines": log.total_lines,
                    "matched_lines": log.matched_lines,
                    "truncated": log.truncated,
                    "error": log.error,
                })
            })
            .collect();
        serde_json::to_string_pretty(&json!({
            "schema": self.schema,
            "generated_at": self.generated_at,
            "versions": {
                "launcher": self.versions.launcher,
                "upstream_runtime": self.versions.upstream_runtime,
                "ge_proton": self.versions.ge_proton,
                "game": self.versions.game,
            },
            "backend": {
                "id": self.backend.backend.as_str(),
                "available": self.backend.available,
                "target": self.backend.target,
                "executable": self.backend.executable,
                "missing": self.backend.missing,
                "reason": self.backend.reason,
                "lines": self.backend.lines,
            },
            "system": {
                "os": self.system.os,
                "kernel": self.system.kernel,
                "arch": self.system.arch,
                "gpu": self.system.gpu,
                "gpu_driver": self.system.gpu_driver,
            },
            "setup": {
                "install_manifest": self.setup.install_manifest,
                "install_manifest_present": self.setup.install_manifest_present,
                "exefs_present": self.setup.exefs_present,
                "romfs_present": self.setup.romfs_present,
                "executable_present": self.setup.executable_present,
                "setup_log": {
                    "path": self.setup.setup_log.path,
                    "total_lines": self.setup.setup_log.total_lines,
                    "shown": self.setup.setup_log.lines.len(),
                    "error": self.setup.setup_log.error,
                },
            },
            "manifests": manifests,
            "config": {
                "checked": self.config.checked,
                "invalid": self.config.invalid,
                "unmanaged_keys": self.config.unmanaged_keys,
                "missing_files": self.config.missing_files,
                "errors": self.config.errors,
            },
            "mods": {
                "summary": self.mods.summary,
                "total": self.mods.total,
                "enabled": self.mods.enabled,
                "invalid": self.mods.invalid,
            },
            "voice": {
                "summary": self.voice.summary,
                "total": self.voice.total,
                "enabled": self.voice.enabled,
                "invalid": self.voice.invalid,
            },
            "logs": logs,
            "sections": sections,
        }))
        .unwrap_or_else(|_| "{}".to_string())
    }
}

/// Everything collection needs. Paths are data so the GUI composition root supplies the real
/// Proton location and tests supply `/tmp` fixtures.
#[derive(Clone, Debug)]
pub struct DiagnosticRequest<'a> {
    pub layout: &'a StorageLayout,
    pub launcher_version: String,
    pub upstream_version: Option<String>,
    /// The selected title. The mod status uses it so a data comparison never borrows another
    /// title's expectations.
    pub game: GameKind,
    pub game_version: String,
    pub capability: Option<&'a CapabilityReport>,
    pub target: Option<&'a LaunchTarget>,
    pub proton_manifest: Option<PathBuf>,
    pub unburger_manifest: PathBuf,
    pub system: SystemInfo,
    pub log_tail_lines: usize,
}

impl<'a> DiagnosticRequest<'a> {
    /// Deterministic defaults for one selected title. Proton is only collected when the caller
    /// supplies the managed-runner manifest path; otherwise the section says so explicitly.
    pub fn for_layout(layout: &'a StorageLayout, game: GameKind) -> Self {
        Self {
            layout,
            launcher_version: crate::version::LAUNCHER_PRODUCT_VERSION.to_string(),
            upstream_version: None,
            game,
            game_version: game.profile().required_game_version().to_string(),
            capability: None,
            target: None,
            proton_manifest: None,
            unburger_manifest: layout.platform.manifest.clone(),
            system: SystemProbe::default().read(),
            log_tail_lines: DEFAULT_LOG_TAIL,
        }
    }

    pub fn with_capability(
        mut self,
        capability: &'a CapabilityReport,
        target: &'a LaunchTarget,
    ) -> Self {
        self.capability = Some(capability);
        self.target = Some(target);
        self
    }

    pub fn with_upstream_version(mut self, version: impl Into<String>) -> Self {
        self.upstream_version = Some(version.into());
        self
    }

    pub fn with_proton_manifest(mut self, path: impl Into<PathBuf>) -> Self {
        self.proton_manifest = Some(path.into());
        self
    }

    pub fn with_system(mut self, system: SystemInfo) -> Self {
        self.system = system;
        self
    }
}

fn now_rfc3339() -> String {
    crate::proton_manager::manager::now_rfc3339()
}

pub fn collect_diagnostics(request: &DiagnosticRequest<'_>) -> DiagnosticReport {
    let layout = request.layout;
    let backend = match (request.capability, request.target) {
        (Some(capability), target) => {
            BackendDiagnostic::from_capability(layout.platform.backend, capability, target)
        }
        _ => BackendDiagnostic::unavailable(
            layout.platform.backend,
            "no backend capability report was collected",
        ),
    };

    let (proton, ge_proton) = collect_proton_manifest(request.proton_manifest.as_deref());
    let unburger = collect_unburger_manifest(&request.unburger_manifest);
    let config = collect_config_validation(layout);
    let mods = collect_mods_status(layout, request.game);
    let voice = collect_voice_status(layout);
    let setup_log = read_log_tail_since(
        &DiagnosticsLayout::from_storage(layout).setup_log,
        Some(crate::setup::SETUP_LOG_RUN_MARKER),
        request.log_tail_lines,
        &LogFilter::all(),
    );
    let logs = collect_logs(layout, request.log_tail_lines);
    let setup = SetupReport {
        setup_log,
        install_manifest: layout.platform.manifest.clone(),
        install_manifest_present: layout.platform.manifest.is_file(),
        exefs_present: layout.shared.exefs.is_dir(),
        romfs_present: layout.shared.romfs_mount.is_dir() || layout.shared.romfs.is_dir(),
        executable_present: layout.platform.executable.is_file(),
    };
    let versions = VersionInfo {
        launcher: request.launcher_version.clone(),
        upstream_runtime: request
            .upstream_version
            .clone()
            .unwrap_or_else(|| "unknown".into()),
        ge_proton,
        game: request.game_version.clone(),
    };

    let mut report = DiagnosticReport {
        schema: REPORT_SCHEMA,
        generated_at: now_rfc3339(),
        versions,
        backend,
        system: request.system.clone(),
        setup,
        manifests: vec![proton, unburger],
        config,
        mods,
        voice,
        logs,
        sections: Vec::new(),
    };
    report.sections = build_sections(&report);
    report
}

fn build_sections(report: &DiagnosticReport) -> Vec<DiagnosticSection> {
    let mut sections = Vec::new();
    sections.push(DiagnosticSection {
        id: "versions",
        title: "Versions",
        lines: report.versions.lines(),
    });
    let mut backend_lines = report.backend.lines.clone();
    if !report.backend.missing.is_empty() {
        backend_lines.push(format!(
            "missing prerequisites: {}",
            report.backend.missing.join("; ")
        ));
    }
    sections.push(DiagnosticSection {
        id: "backend",
        title: "Execution backend",
        lines: backend_lines,
    });
    sections.push(DiagnosticSection {
        id: "setup",
        title: "Setup",
        lines: report.setup.lines(),
    });
    sections.push(DiagnosticSection {
        id: "config",
        title: "Configuration validation",
        lines: report.config.lines(),
    });
    sections.push(DiagnosticSection {
        id: "mods",
        title: "Mods",
        lines: report.mods.lines(),
    });
    sections.push(DiagnosticSection {
        id: "voice",
        title: "Voice packs",
        lines: report.voice.lines(),
    });
    for manifest in &report.manifests {
        let mut lines = manifest.lines.clone();
        if let Some(error) = &manifest.error {
            lines.push(format!("error: {error}"));
        }
        sections.push(DiagnosticSection {
            id: manifest.id,
            title: match manifest.id {
                "proton" => "Proton manifest",
                "unburger" => "UNBURGER manifest",
                _ => "Manifest",
            },
            lines,
        });
    }
    sections.push(DiagnosticSection {
        id: "system",
        title: "System",
        lines: report.system.lines(),
    });
    let mut log_lines = Vec::new();
    for log in &report.logs {
        log_lines.push(format!(
            "{}: {} line(s), {} shown{}",
            log.path.display(),
            log.total_lines,
            log.lines.len(),
            if log.truncated { " (tail)" } else { "" }
        ));
        if let Some(error) = &log.error {
            log_lines.push(format!("  error: {error}"));
        }
    }
    if log_lines.is_empty() {
        log_lines.push("no play/setup/update logs were found".into());
    }
    sections.push(DiagnosticSection {
        id: "logs",
        title: "Logs",
        lines: log_lines,
    });
    sections
}

fn collect_logs(layout: &StorageLayout, max_lines: usize) -> Vec<LogTail> {
    let diagnostics = DiagnosticsLayout::from_storage(layout);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(&diagnostics.session_logs) {
        let mut files: Vec<(u64, PathBuf)> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .map(|path| (modified_seconds(&path), path))
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));
        candidates.extend(files.into_iter().take(4).map(|(_, path)| path));
    }
    let setup_log = diagnostics.setup_log.clone();
    candidates.push(setup_log.clone());
    candidates.push(diagnostics.update_log);
    candidates
        .into_iter()
        .map(|path| {
            let marker = (path == setup_log).then_some(crate::setup::SETUP_LOG_RUN_MARKER);
            read_log_tail_since(&path, marker, max_lines, &LogFilter::all())
        })
        .collect()
}

fn modified_seconds(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn collect_proton_manifest(path: Option<&Path>) -> (ManifestReport, Option<String>) {
    let Some(path) = path else {
        return (
            ManifestReport::absent(
                "proton",
                PathBuf::from("(managed runner path not supplied)"),
                "not collected: no managed Proton manifest path was supplied",
            ),
            None,
        );
    };
    let mut report = ManifestReport {
        id: "proton",
        path: path.to_path_buf(),
        present: false,
        lines: Vec::new(),
        error: None,
    };
    let text = match fs::read_to_string(path) {
        Ok(text) => {
            report.present = true;
            text
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            report.lines = vec!["managed Proton manifest not present".into()];
            return (report, None);
        }
        Err(error) => {
            report.error = Some(format!("could not read {}: {error}", path.display()));
            return (report, None);
        }
    };
    match serde_json::from_str::<ProtonManifest>(&text) {
        Ok(manifest) => {
            let active = manifest.active.clone();
            report.lines = vec![
                format!("active: {}", active.as_deref().unwrap_or("none")),
                format!(
                    "previous: {}",
                    manifest.previous.as_deref().unwrap_or("none")
                ),
                format!("installed versions: {}", manifest.versions.len()),
                format!("manifest updated: {}", manifest.updated_at),
            ];
            (report, active)
        }
        Err(error) => {
            report.error = Some(format!("corrupt Proton manifest: {error}"));
            (report, None)
        }
    }
}

fn collect_unburger_manifest(path: &Path) -> ManifestReport {
    let mut report = ManifestReport {
        id: "unburger",
        path: path.to_path_buf(),
        present: false,
        lines: Vec::new(),
        error: None,
    };
    let text = match fs::read_to_string(path) {
        Ok(text) => {
            report.present = true;
            text
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            report.lines = vec!["build/install-manifest.json not present".into()];
            return report;
        }
        Err(error) => {
            report.error = Some(format!("could not read {}: {error}", path.display()));
            return report;
        }
    };
    let doc: serde_json::Value = match serde_json::from_str(&text) {
        Ok(doc) => doc,
        Err(error) => {
            report.error = Some(format!("corrupt install manifest: {error}"));
            return report;
        }
    };
    let Some(unburger) = doc.get("unburger") else {
        report.lines = vec!["UNBURGER is not installed (no `unburger` key)".into()];
        return report;
    };
    let installed = unburger.get("installed");
    let language = unburger
        .get("language")
        .and_then(|value| value.get("code"))
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let voice = unburger.get("voice").and_then(|value| value.get("code"));
    report.lines = vec![
        format!(
            "installed: {}",
            if installed.is_some() { "yes" } else { "no" }
        ),
        format!(
            "target: {} / {}",
            unburger
                .get("target_game_version")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown"),
            unburger
                .get("target_build_id")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown")
        ),
        format!("language: {language}"),
        format!(
            "voice pack: {}",
            voice.and_then(|value| value.as_str()).unwrap_or("none")
        ),
    ];
    report
}

fn collect_config_validation(layout: &StorageLayout) -> ConfigValidation {
    let paths = SettingsPaths::from_install_root(layout.shared.root.clone());
    let mut validation = ConfigValidation::default();
    for path in [&paths.nxrt_ini, &paths.controls_ini, &paths.launcher_json] {
        if !path.exists() {
            validation.missing_files.push(path.clone());
        }
    }
    let nxrt = read_ini(&paths.nxrt_ini, &mut validation);
    let controls = read_ini(&paths.controls_ini, &mut validation);
    let launcher = read_json(&paths.launcher_json, &mut validation);

    for def in settings_model::persisted() {
        let raw = match def.file {
            SettingFile::NxrtIni => nxrt.as_ref().and_then(|ini| ini.get(def.section, def.key)),
            SettingFile::ControlsIni => controls
                .as_ref()
                .and_then(|ini| ini.get(def.section, def.key)),
            SettingFile::LauncherJson => launcher
                .as_ref()
                .and_then(|value| value.get(def.key))
                .and_then(|value| match value {
                    serde_json::Value::String(text) => Some(text.clone()),
                    serde_json::Value::Number(number) => Some(number.to_string()),
                    serde_json::Value::Bool(flag) => Some(u8::from(*flag).to_string()),
                    _ => None,
                }),
            SettingFile::Latent => None,
        };
        let Some(raw) = raw else {
            continue;
        };
        validation.checked += 1;
        if let Err(reason) = def.validate(&raw) {
            validation
                .invalid
                .push(format!("{} = {raw:?}: {reason}", def.id));
        }
    }

    validation.unmanaged_keys = unmanaged_keys(&nxrt, &controls);
    validation
}

fn read_ini(path: &Path, validation: &mut ConfigValidation) -> Option<Ini> {
    match fs::read_to_string(path) {
        Ok(text) => Some(Ini::parse(&text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            validation
                .errors
                .push(format!("could not read {}: {error}", path.display()));
            None
        }
    }
}

fn read_json(path: &Path, validation: &mut ConfigValidation) -> Option<serde_json::Value> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            validation
                .errors
                .push(format!("could not read {}: {error}", path.display()));
            return None;
        }
    };
    match serde_json::from_str(&text) {
        Ok(value) => Some(value),
        Err(error) => {
            validation
                .errors
                .push(format!("corrupt {}: {error}", path.display()));
            None
        }
    }
}

fn unmanaged_keys(nxrt: &Option<Ini>, controls: &Option<Ini>) -> Vec<String> {
    let mut known: BTreeSet<String> = BTreeSet::new();
    for def in settings_model::persisted() {
        if matches!(def.file, SettingFile::NxrtIni | SettingFile::ControlsIni) {
            known.insert(format!(
                "{}.{}",
                def.section.to_ascii_lowercase(),
                def.key.to_ascii_lowercase()
            ));
        }
    }
    let mut out = Vec::new();
    for ini in [nxrt, controls].into_iter().flatten() {
        for (key, _) in ini.all() {
            if !known.contains(&key) && !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out.sort();
    out
}

fn collect_mods_status(layout: &StorageLayout, game: GameKind) -> ContentStatus {
    let snapshot = ModsManager::from_layout(layout, game).snapshot();
    let mut details = Vec::new();
    if snapshot.needs_rebuild {
        details.push(format!(
            "rebuild required for: {}",
            snapshot.rebuild_modules.join(", ")
        ));
    }
    if snapshot.conflict_count() > 0 {
        details.push(format!("conflicts: {}", snapshot.conflict_count()));
    }
    for item in snapshot.mods.iter().filter(|item| !item.enabled).take(8) {
        details.push(format!("disabled: {}", item.folder));
    }
    for item in snapshot
        .mods
        .iter()
        .filter(|item| item.meta_error.is_some() || item.bdat_error.is_some())
        .take(8)
    {
        if let Some(error) = item.bdat_error.as_ref() {
            details.push(format!("rejected: {}: {error}", item.folder));
        }
        if let Some(error) = item.meta_error.as_ref() {
            details.push(format!("metadata: {}: {error}", item.folder));
        }
    }
    ContentStatus {
        summary: format!(
            "{} mod(s): {} enabled, {} disabled, {} pending rebuild",
            snapshot.mods.len(),
            snapshot.enabled_count(),
            snapshot.disabled_count(),
            snapshot.pending_count()
        ),
        total: snapshot.mods.len(),
        enabled: snapshot.enabled_count(),
        invalid: snapshot
            .mods
            .iter()
            .filter(|item| item.meta_error.is_some() || item.bdat_error.is_some())
            .count(),
        details,
    }
}

fn collect_voice_status(layout: &StorageLayout) -> ContentStatus {
    let status = VoiceManager::from_layout(layout).status();
    let mut details = vec![
        format!("directory: {}", status.dir.display()),
        format!("voice_lang: {}", status.active_language),
    ];
    for pack in status.packs.iter().filter(|pack| !pack.valid).take(8) {
        details.push(format!("invalid: {}", pack.summary()));
    }
    ContentStatus {
        summary: status.summary(),
        total: status.installed_count(),
        enabled: status.packs.iter().filter(|pack| pack.valid).count(),
        invalid: status.invalid_count(),
        details,
    }
}

// ---------------------------------------------------------------------------------------------
// Export (logs + manifests only)
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum DiagnosticsError {
    Io { what: String, source: io::Error },
    OverwriteRefused(PathBuf),
    UnsafeEntry(String),
    Archive(String),
}

impl std::fmt::Display for DiagnosticsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiagnosticsError::Io { what, source } => write!(f, "{what}: {source}"),
            DiagnosticsError::OverwriteRefused(path) => write!(
                f,
                "refusing to overwrite an existing report at {}",
                path.display()
            ),
            DiagnosticsError::UnsafeEntry(name) => {
                write!(f, "refusing unsafe report entry name {name:?}")
            }
            DiagnosticsError::Archive(reason) => {
                write!(f, "could not write report archive: {reason}")
            }
        }
    }
}

impl std::error::Error for DiagnosticsError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOptions {
    /// Explicit consent to include `save/`. Off by default.
    pub include_saves: bool,
    /// Overwrite an existing destination archive. Off by default.
    pub overwrite: bool,
    /// Per-log line cap. The full log stays in the install.
    pub max_log_lines: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            include_saves: false,
            overwrite: false,
            max_log_lines: MAX_EXPORTED_LOG_LINES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportOutcome {
    pub archive: PathBuf,
    pub entries: Vec<String>,
    pub bytes: u64,
    pub skipped: Vec<String>,
}

/// Write a ZIP report. Contents: `report.json`, `report.txt`, log tails, raw manifests and, only
/// with [`ExportOptions::include_saves`], `player/save/**`. Dumps are always skipped.
pub fn export_zip(
    report: &DiagnosticReport,
    layout: &StorageLayout,
    destination: &Path,
    options: &ExportOptions,
) -> Result<ExportOutcome, DiagnosticsError> {
    let entries = collect_export_entries(report, layout, options);
    let bytes = write_zip(destination, &entries, options)?;
    Ok(outcome(destination, &entries, bytes, options))
}

/// Write a gzip-compressed POSIX tar report with the same contents and rules as [`export_zip`].
pub fn export_tar_gz(
    report: &DiagnosticReport,
    layout: &StorageLayout,
    destination: &Path,
    options: &ExportOptions,
) -> Result<ExportOutcome, DiagnosticsError> {
    let entries = collect_export_entries(report, layout, options);
    let bytes = write_tar_gz(destination, &entries, options)?;
    Ok(outcome(destination, &entries, bytes, options))
}

fn outcome(
    destination: &Path,
    entries: &[(String, Vec<u8>)],
    bytes: u64,
    options: &ExportOptions,
) -> ExportOutcome {
    let mut skipped = vec![
        "romfs/exefs dumps are never exported".to_string(),
        "game logs are truncated to the configured tail; the full files stay in work/logs"
            .to_string(),
    ];
    if !options.include_saves {
        skipped.push("player saves excluded (no consent)".into());
    }
    ExportOutcome {
        archive: destination.to_path_buf(),
        entries: entries.iter().map(|(name, _)| name.clone()).collect(),
        bytes,
        skipped,
    }
}

fn collect_export_entries(
    report: &DiagnosticReport,
    layout: &StorageLayout,
    options: &ExportOptions,
) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push(("report.json".into(), report.to_json().into_bytes()));
    entries.push(("report.txt".into(), report.plain_text().into_bytes()));

    let mut used: BTreeSet<String> = entries.iter().map(|(name, _)| name.clone()).collect();
    for (index, log) in report.logs.iter().enumerate() {
        if log.error.is_some() && log.lines.is_empty() {
            continue;
        }
        let tail = read_log_tail(&log.path, options.max_log_lines, &LogFilter::all());
        if tail.lines.is_empty() && tail.error.is_none() {
            continue;
        }
        let base = log
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("log-{index}"));
        let name = unique_name("logs", &sanitize_name(&base), &mut used);
        let mut text = tail.text();
        if let Some(error) = &tail.error {
            text.push_str(&format!("\n# diagnostic: {error}\n"));
        }
        entries.push((name, text.into_bytes()));
    }
    for manifest in &report.manifests {
        if !manifest.present || !manifest.path.is_file() {
            continue;
        }
        if is_protected_path(&manifest.path) {
            continue;
        }
        let Ok(bytes) = fs::read(&manifest.path) else {
            continue;
        };
        let base = manifest
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{}.json", manifest.id));
        let name = unique_name(
            "manifests",
            &format!("{}-{}", manifest.id, sanitize_name(&base)),
            &mut used,
        );
        entries.push((name, bytes));
    }
    if options.include_saves {
        collect_saves(layout, &mut entries, &mut used);
    }
    entries
}

fn collect_saves(
    layout: &StorageLayout,
    entries: &mut Vec<(String, Vec<u8>)>,
    used: &mut BTreeSet<String>,
) {
    let root = &layout.shared.save;
    let mut stack = vec![root.clone()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if seen >= 200 || !path.is_file() {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let name = format!("player/save/{}", safe_relative(relative));
            let name = unique_name("", &name, used);
            if let Ok(bytes) = fs::read(&path) {
                entries.push((name, bytes));
                seen += 1;
            }
        }
    }
}

fn safe_relative(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() {
        "entry".into()
    } else if cleaned.len() > 160 {
        cleaned[..160].to_string()
    } else {
        cleaned
    }
}

fn unique_name(dir: &str, name: &str, used: &mut BTreeSet<String>) -> String {
    let base = if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    };
    if used.insert(base.clone()) {
        return base;
    }
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    let extension = name.rsplit_once('.').map(|(_, ext)| ext);
    for index in 2.. {
        let candidate = match extension {
            Some(extension) => format!("{dir}/{stem}-{index}.{extension}"),
            None => format!("{dir}/{stem}-{index}"),
        };
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("an unused archive entry name always exists")
}

fn is_protected_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(part) => {
            let part = part.to_string_lossy().to_ascii_lowercase();
            matches!(part.as_ref(), "save" | "romfs" | "exefs" | "game" | "dump")
        }
        _ => false,
    })
}

fn write_zip(
    destination: &Path,
    entries: &[(String, Vec<u8>)],
    options: &ExportOptions,
) -> Result<u64, DiagnosticsError> {
    let temp = prepare_destination(destination, options)?;
    let file = File::create(&temp).map_err(|error| DiagnosticsError::Io {
        what: format!("could not create {}", temp.display()),
        source: error,
    })?;
    let mut writer = zip::ZipWriter::new(file);
    let zip_options =
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        validate_entry_name(name)?;
        writer
            .start_file(name.clone(), zip_options)
            .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
        writer
            .write_all(data)
            .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    }
    writer
        .finish()
        .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    commit_file(&temp, destination, options)
}

fn write_tar_gz(
    destination: &Path,
    entries: &[(String, Vec<u8>)],
    options: &ExportOptions,
) -> Result<u64, DiagnosticsError> {
    let temp = prepare_destination(destination, options)?;
    let file = File::create(&temp).map_err(|error| DiagnosticsError::Io {
        what: format!("could not create {}", temp.display()),
        source: error,
    })?;
    let mut encoder = GzEncoder::new(file, Compression::default());
    for (name, data) in entries {
        validate_entry_name(name)?;
        write_tar_entry(&mut encoder, name, data)?;
    }
    encoder
        .write_all(&[0u8; 1024])
        .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    encoder.finish().map_err(|error| DiagnosticsError::Io {
        what: format!("could not finish {}", temp.display()),
        source: error,
    })?;
    commit_file(&temp, destination, options)
}

fn prepare_destination(
    destination: &Path,
    options: &ExportOptions,
) -> Result<PathBuf, DiagnosticsError> {
    if destination.exists() && !options.overwrite {
        return Err(DiagnosticsError::OverwriteRefused(
            destination.to_path_buf(),
        ));
    }
    if destination.is_dir() {
        return Err(DiagnosticsError::Io {
            what: format!("{} is a directory", destination.display()),
            source: io::Error::other("destination is a directory"),
        });
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| DiagnosticsError::Io {
            what: format!("could not create {}", parent.display()),
            source: error,
        })?;
    }
    let temp = destination.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    Ok(temp)
}

fn commit_file(
    temp: &Path,
    destination: &Path,
    options: &ExportOptions,
) -> Result<u64, DiagnosticsError> {
    if destination.exists() && !options.overwrite {
        let _ = fs::remove_file(temp);
        return Err(DiagnosticsError::OverwriteRefused(
            destination.to_path_buf(),
        ));
    }
    fs::rename(temp, destination).map_err(|error| DiagnosticsError::Io {
        what: format!("could not move the report to {}", destination.display()),
        source: error,
    })?;
    fs::metadata(destination)
        .map(|meta| meta.len())
        .map_err(|error| DiagnosticsError::Io {
            what: format!("could not stat {}", destination.display()),
            source: error,
        })
}

/// Reject absolute paths, `..`, backslashes and empty names. Used before every archive write and
/// exposed so the negative tests can assert the rule directly.
pub fn validate_entry_name(name: &str) -> Result<(), DiagnosticsError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || Path::new(name)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(DiagnosticsError::UnsafeEntry(name.to_string()));
    }
    Ok(())
}

fn write_tar_entry<W: Write>(
    writer: &mut W,
    name: &str,
    data: &[u8],
) -> Result<(), DiagnosticsError> {
    let name_bytes = name.as_bytes();
    if name_bytes.len() > 100 {
        return Err(DiagnosticsError::UnsafeEntry(name.to_string()));
    }
    let mut header = [0u8; 512];
    header[..name_bytes.len()].copy_from_slice(name_bytes);
    write_octal(&mut header[100..108], 0o644);
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], data.len() as u64);
    write_octal(&mut header[136..148], 0);
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let checksum: u64 = header.iter().map(|byte| u64::from(*byte)).sum();
    let text = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(text.as_bytes());
    writer
        .write_all(&header)
        .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    writer
        .write_all(data)
        .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    let padding = (512 - data.len() % 512) % 512;
    if padding > 0 {
        writer
            .write_all(&vec![0u8; padding])
            .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    }
    Ok(())
}

fn write_octal(field: &mut [u8], value: u64) {
    let text = format!("{value:0width$o}\0", width = field.len() - 1);
    field.copy_from_slice(text.as_bytes());
}

/// Read a whole report archive back into `(name, bytes)`, used by tests and by a future viewer.
pub fn read_zip_entries(path: &Path) -> Result<Vec<(String, Vec<u8>)>, DiagnosticsError> {
    let file = File::open(path).map_err(|error| DiagnosticsError::Io {
        what: format!("could not open {}", path.display()),
        source: error,
    })?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let mut member = archive
            .by_index(index)
            .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
        let name = member.name().to_string();
        let mut data = Vec::new();
        member
            .read_to_end(&mut data)
            .map_err(|error| DiagnosticsError::Archive(error.to_string()))?;
        entries.push((name, data));
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::InstallKind;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-diag-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn layout(root: &Path) -> StorageLayout {
        StorageLayout::proton_package(root, root.join("prefix"))
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, text).expect("write fixture");
    }

    fn request<'a>(layout: &'a StorageLayout) -> DiagnosticRequest<'a> {
        DiagnosticRequest::for_layout(layout, GameKind::Xc2).with_system(SystemInfo {
            os: "TestOS 1".into(),
            kernel: "6.0-test".into(),
            arch: "x86_64".into(),
            gpu: "10de:2484".into(),
            gpu_driver: Some("nvidia".into()),
        })
    }

    fn target(layout: &StorageLayout) -> LaunchTarget {
        layout.launch_target(InstallKind::Package)
    }

    #[test]
    fn log_names_match_upstream_shape() {
        let s = StorageLayout::proton_package("/g", "/p");
        let d = DiagnosticsLayout::from_storage(&s);
        assert_eq!(d.play_log(42), PathBuf::from("/g/work/logs/play-42.log"));
        assert_eq!(
            d.play_stderr(42),
            PathBuf::from("/g/work/logs/play-42.err.txt")
        );
        assert_eq!(d.setup_log, PathBuf::from("/g/work/setup.log"));
        assert_eq!(d.reports_dir, PathBuf::from("/g/work/reports"));
    }

    #[test]
    fn version_report_includes_all_four_versions() {
        let temp = TempDir::new("versions");
        let s = layout(temp.path());
        let report = collect_diagnostics(
            &request(&s)
                .with_upstream_version("v0.3.6")
                .with_proton_manifest(temp.path().join("proton-manifest.json")),
        );
        assert_eq!(
            report.versions.launcher,
            crate::version::LAUNCHER_PRODUCT_VERSION
        );
        assert_eq!(report.versions.upstream_runtime, "v0.3.6");
        assert_eq!(report.versions.game, "3.0.1");
        assert_eq!(report.versions.ge_proton, None);
        assert!(report.versions.lines()[0].contains("launcher:"));
    }

    #[test]
    fn the_required_game_version_follows_the_selected_profile() {
        let temp = TempDir::new("versions-titles");
        let s = layout(temp.path());
        let xb2 = collect_diagnostics(&DiagnosticRequest::for_layout(&s, GameKind::Xc2));
        let xb3 = collect_diagnostics(&DiagnosticRequest::for_layout(&s, GameKind::Xc3));
        let xb1 = collect_diagnostics(&DiagnosticRequest::for_layout(&s, GameKind::Xc1));
        let xcx = collect_diagnostics(&DiagnosticRequest::for_layout(&s, GameKind::Xcx));
        assert_eq!(xb2.versions.game, "3.0.1");
        assert_eq!(xb3.versions.game, "3.0.0");
        assert_eq!(xb1.versions.game, "2.0.0");
        assert_eq!(xcx.versions.game, "2.0.0");
        assert!(xb3
            .versions
            .lines()
            .iter()
            .any(|line| line == "required game version: 3.0.0"));
        assert!(xcx
            .versions
            .lines()
            .iter()
            .any(|line| line == "required game version: 2.0.0"));
    }

    #[test]
    fn the_mod_status_names_the_selected_title_and_version() {
        let temp = TempDir::new("mod-status-title");
        let install = temp.path().join("install");
        let mods = install.join("mods/Switch1");
        fs::create_dir_all(mods.join("romfs/mod/bdat")).unwrap();
        fs::create_dir_all(mods.join("exefs")).unwrap();
        write(&mods.join("exefs/subsdk9"), "code");
        write(&mods.join("exefs/main.npdm"), "npdm");
        let layout = layout(&install);
        let status = collect_mods_status(&layout, GameKind::Xcx);
        assert_eq!(status.invalid, 1);
        let joined = status.details.join("\n");
        assert!(joined.contains("XBX 2.0.0"), "{joined}");
        assert!(joined.contains("Switch 1"), "{joined}");
    }

    #[test]
    fn payload_version_reader_never_invents_a_version() {
        let temp = TempDir::new("payload-version");
        assert_eq!(read_payload_version(&temp.path().join("missing")), None);
        write(
            &temp.path().join("PAYLOAD-VERSION"),
            "\n  v0.3.6  \nextra\n",
        );
        assert_eq!(
            read_payload_version(&temp.path().join("PAYLOAD-VERSION")).as_deref(),
            Some("v0.3.6")
        );
        write(&temp.path().join("empty"), "\n\n");
        assert_eq!(read_payload_version(&temp.path().join("empty")), None);
    }

    #[test]
    fn backend_capability_is_captured_with_missing_prerequisites() {
        let temp = TempDir::new("capability");
        let s = layout(temp.path());
        let target = target(&s);
        let capability = CapabilityReport::unavailable(BackendId::Proton, "umu-run was not found");
        let report = collect_diagnostics(&request(&s).with_capability(&capability, &target));
        assert!(!report.backend.available);
        assert_eq!(
            report.backend.reason.as_deref(),
            Some("umu-run was not found")
        );
        assert!(report
            .backend
            .lines
            .iter()
            .any(|line| line.contains("umu-run")));
        assert!(report
            .backend
            .missing
            .iter()
            .any(|line| line.contains("executable")));
        assert!(report
            .sections
            .iter()
            .any(|section| section.id == "backend"));
    }

    #[test]
    fn missing_backend_is_reported_not_panicked() {
        let temp = TempDir::new("no-backend");
        let s = layout(temp.path());
        let report = collect_diagnostics(&request(&s));
        assert!(!report.backend.available);
        assert!(report
            .backend
            .reason
            .as_deref()
            .unwrap_or_default()
            .contains("no backend capability"));
    }

    #[test]
    fn corrupt_proton_manifest_is_an_error_section_not_a_crash() {
        let temp = TempDir::new("corrupt-proton");
        let s = layout(temp.path());
        let manifest = temp.path().join("proton.json");
        write(&manifest, "{ this is not json");
        let report = collect_diagnostics(&request(&s).with_proton_manifest(&manifest));
        let proton = report
            .manifests
            .iter()
            .find(|manifest| manifest.id == "proton")
            .expect("proton section");
        assert!(proton.present);
        assert!(proton
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("corrupt"));
        assert_eq!(report.versions.ge_proton, None);
    }

    #[test]
    fn corrupt_unburger_manifest_and_missing_key_are_distinct() {
        let temp = TempDir::new("unburger");
        let s = layout(temp.path());
        write(&s.platform.manifest, "{ broken");
        let report = collect_diagnostics(&request(&s));
        assert!(report.manifests[1].error.is_some());

        write(&s.platform.manifest, r#"{"version":1}"#);
        let report = collect_diagnostics(&request(&s));
        assert!(report.manifests[1].lines[0].contains("not installed"));
    }

    #[test]
    fn valid_unburger_manifest_reports_target_language_and_voice() {
        let temp = TempDir::new("unburger-valid");
        let s = layout(temp.path());
        write(
            &s.platform.manifest,
            r#"{"version":1,"unburger":{"installed":{"version":"3.0.1"},"language":{"code":"zh_hans"},"voice":{"code":"zh_hans"},"target_game_version":"3.0.1","target_build_id":"8BEF68ED1EEBC24B"}}"#,
        );
        let report = collect_diagnostics(&request(&s));
        let unburger = &report.manifests[1];
        assert!(unburger.error.is_none());
        assert!(unburger
            .lines
            .iter()
            .any(|line| line.contains("installed: yes")));
        assert!(unburger.lines.iter().any(|line| line.contains("zh_hans")));
    }

    #[test]
    fn config_validation_reports_invalid_values_and_unmanaged_keys() {
        let temp = TempDir::new("config-invalid");
        let s = layout(temp.path());
        write(
            &s.shared.config,
            "[am]\nresolution = bogus\n[fps]\nfps = 999\n[custom]\nkeep_me = 1\n",
        );
        let report = collect_diagnostics(&request(&s));
        assert!(!report.config.is_clean());
        assert!(report
            .config
            .invalid
            .iter()
            .any(|line| line.contains("settings.resolution")));
        assert!(report
            .config
            .unmanaged_keys
            .iter()
            .any(|key| key == "custom.keep_me"));
        assert!(report.sections.iter().any(|section| section.id == "config"));
    }

    #[test]
    fn config_validation_accepts_missing_files_without_inventing_defaults() {
        let temp = TempDir::new("config-missing");
        let s = layout(temp.path());
        let report = collect_diagnostics(&request(&s));
        assert!(report.config.is_clean());
        assert!(report
            .config
            .missing_files
            .iter()
            .any(|path| path.ends_with("nxrt.ini")));
        assert_eq!(report.config.checked, 0);
    }

    #[test]
    fn mods_and_voice_status_are_read_without_mutation() {
        let temp = TempDir::new("content");
        let s = layout(temp.path());
        write(
            &s.shared.mods.join("Example").join("mod.json"),
            r#"{"name":"Example","version":"1.0","author":"tester"}"#,
        );
        write(
            &s.shared.voice_subtitles.join("en.json"),
            r#"{"format_version":1,"meta":{"language":"en"},"cues":[{"start":0.0,"end":1.0,"text":"Hi","speaker":"A"}]}"#,
        );
        let before = fs::read_dir(&s.shared.mods).unwrap().count();
        let report = collect_diagnostics(&request(&s));
        assert_eq!(report.mods.total, 1);
        assert_eq!(report.voice.total, 1);
        assert_eq!(before, fs::read_dir(&s.shared.mods).unwrap().count());
        assert!(report.sections.iter().any(|section| section.id == "mods"));
        assert!(report.sections.iter().any(|section| section.id == "voice"));
    }

    #[test]
    fn invalid_voice_pack_is_counted_not_hidden() {
        let temp = TempDir::new("voice-invalid");
        let s = layout(temp.path());
        write(&s.shared.voice_subtitles.join("broken.json"), "{bad");
        let report = collect_diagnostics(&request(&s));
        assert_eq!(report.voice.invalid, 1);
        assert!(report
            .voice
            .lines()
            .iter()
            .any(|line| line.contains("invalid")));
    }

    #[test]
    fn setup_evidence_reports_missing_and_present_artifacts() {
        let temp = TempDir::new("setup-evidence");
        let s = layout(temp.path());
        write(&s.platform.manifest, r#"{"version":1}"#);
        write(&s.platform.executable, "exe");
        let report = collect_diagnostics(&request(&s));
        assert!(report.setup.install_manifest_present);
        assert!(report.setup.executable_present);
        assert!(!report.setup.exefs_present);
        assert!(!report.setup.romfs_present);
    }

    #[test]
    fn setup_log_tail_keeps_only_the_tail() {
        let temp = TempDir::new("setup-tail");
        let s = layout(temp.path());
        let body = (0..50)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        write(&s.shared.root.join("work/setup.log"), &body);
        let mut request = request(&s);
        request.log_tail_lines = 5;
        let report = collect_diagnostics(&request);
        assert_eq!(report.setup.setup_log.lines.len(), 5);
        assert_eq!(report.setup.setup_log.lines[0], "line 45");
        assert!(report.setup.setup_log.truncated);
    }

    #[test]
    fn setup_log_tail_starts_at_the_active_run_marker() {
        let temp = TempDir::new("setup-session-tail");
        let s = layout(temp.path());
        write(
            &s.shared.root.join("work/setup.log"),
            "===== old setup run: broken =====\nold error\n===== new setup run: active =====\nnew line\n",
        );
        let report = collect_diagnostics(&request(&s));
        assert_eq!(report.setup.setup_log.lines.len(), 2);
        assert!(report.setup.setup_log.lines[0].contains("new setup run: active"));
        assert_eq!(report.setup.setup_log.lines[1], "new line");
        assert!(!report.setup.setup_log.truncated);
    }

    #[test]
    fn log_tail_filters_by_level_and_search_case_insensitively() {
        let temp = TempDir::new("log-filter");
        let path = temp.path().join("play.log");
        write(
            &path,
            "Info starting\nERROR vulkan failed\nwarning slow\nDebug details\ninfo Error handled\n",
        );
        let errors = read_log_tail(&path, 10, &LogFilter::level(LogLevel::Error));
        assert_eq!(errors.lines.len(), 2);
        assert!(errors
            .lines
            .iter()
            .all(|line| line.to_lowercase().contains("error")));
        let search = read_log_tail(
            &path,
            10,
            &LogFilter {
                levels: Vec::new(),
                search: Some("VULKAN".into()),
            },
        );
        assert_eq!(search.lines, vec!["ERROR vulkan failed"]);
        let max = read_log_tail(&path, 2, &LogFilter::all());
        assert_eq!(max.lines, vec!["Debug details", "info Error handled"]);
        assert!(max.truncated);
    }

    #[test]
    fn blocked_or_directory_log_is_an_error_not_an_empty_success() {
        let temp = TempDir::new("blocked-log");
        let tail = read_log_tail(temp.path(), 10, &LogFilter::all());
        assert!(tail.error.is_some());
        assert!(tail.lines.is_empty());
        assert!(!tail.truncated);
    }

    #[test]
    fn report_renders_text_and_json_with_sections() {
        let temp = TempDir::new("render");
        let s = layout(temp.path());
        let report = collect_diagnostics(&request(&s).with_upstream_version("v0.3.6"));
        let text = report.plain_text();
        assert!(text.contains("## Versions"));
        assert!(text.contains("upstream runtime: v0.3.6"));
        let json: serde_json::Value = serde_json::from_str(&report.to_json()).expect("valid json");
        assert_eq!(json["schema"], REPORT_SCHEMA);
        assert_eq!(json["versions"]["upstream_runtime"], "v0.3.6");
        assert!(json["sections"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()));
    }

    #[test]
    fn export_zip_contains_logs_and_manifests_but_not_dumps_or_saves() {
        let temp = TempDir::new("export-zip");
        let s = layout(temp.path());
        write(&s.shared.root.join("work/setup.log"), "setup ok\n");
        write(&s.shared.save.join("slot1.sav"), "save-data");
        write(&s.platform.manifest, r#"{"version":1,"unburger":null}"#);
        let report = collect_diagnostics(&request(&s).with_upstream_version("v0.3.6"));
        let destination = temp.path().join("work/reports/report.zip");
        let outcome =
            export_zip(&report, &s, &destination, &ExportOptions::default()).expect("zip export");
        assert!(outcome.bytes > 0);
        let entries = read_zip_entries(&destination).expect("read zip");
        let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
        assert!(names.contains(&"report.json"));
        assert!(names.contains(&"report.txt"));
        assert!(names.iter().any(|name| name.starts_with("logs/")));
        assert!(names.iter().any(|name| name.starts_with("manifests/")));
        assert!(!names.iter().any(|name| name.contains("save")));
        assert!(!names.iter().any(|name| name.contains("romfs")));
        assert!(!entries.iter().any(|(_, data)| data == b"save-data"));
    }

    #[test]
    fn export_includes_saves_only_with_explicit_consent() {
        let temp = TempDir::new("export-save-consent");
        let s = layout(temp.path());
        write(&s.shared.save.join("slot1.sav"), "save-data");
        let report = collect_diagnostics(&request(&s));
        let destination = temp.path().join("with-saves.zip");
        export_zip(
            &report,
            &s,
            &destination,
            &ExportOptions {
                include_saves: true,
                ..ExportOptions::default()
            },
        )
        .expect("zip export");
        let entries = read_zip_entries(&destination).expect("read zip");
        assert!(entries
            .iter()
            .any(|(name, _)| name.starts_with("player/save/")));
    }

    #[test]
    fn export_refuses_to_overwrite_without_consent() {
        let temp = TempDir::new("export-overwrite");
        let s = layout(temp.path());
        let report = collect_diagnostics(&request(&s));
        let destination = temp.path().join("report.zip");
        write(&destination, "existing");
        let error = export_zip(&report, &s, &destination, &ExportOptions::default())
            .expect_err("must refuse overwrite");
        assert!(matches!(error, DiagnosticsError::OverwriteRefused(_)));
        assert_eq!(fs::read_to_string(&destination).unwrap(), "existing");

        export_zip(
            &report,
            &s,
            &destination,
            &ExportOptions {
                overwrite: true,
                ..ExportOptions::default()
            },
        )
        .expect("explicit overwrite");
        assert!(fs::metadata(&destination).unwrap().len() > 0);
    }

    #[test]
    fn export_tar_gz_round_trips_the_same_logs_and_manifests() {
        let temp = TempDir::new("export-tar");
        let s = layout(temp.path());
        write(&s.shared.root.join("work/setup.log"), "setup ok\n");
        let report = collect_diagnostics(&request(&s));
        let destination = temp.path().join("report.tar.gz");
        let outcome = export_tar_gz(&report, &s, &destination, &ExportOptions::default())
            .expect("tar export");
        assert!(outcome.entries.contains(&"report.json".to_string()));
        let file = File::open(&destination).unwrap();
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut tar = Vec::new();
        decoder.read_to_end(&mut tar).unwrap();
        assert!(tar.len() > 1024);
        assert!(tar
            .windows(b"report.json".len())
            .any(|window| window == b"report.json"));
        assert_eq!(tar[257..262], *b"ustar");
    }

    #[test]
    fn unicode_and_space_paths_are_reported_and_exported() {
        let temp = TempDir::new("unicode path");
        let root = temp.path().join("Gry/XC2 — 中文");
        fs::create_dir_all(&root).unwrap();
        let s = layout(&root);
        write(&s.shared.root.join("work/setup.log"), "zażółć gęślą jaźń\n");
        let report = collect_diagnostics(&request(&s));
        assert!(report.setup.setup_log.lines[0].contains("zażółć"));
        let destination = temp.path().join("raport — 中文.zip");
        export_zip(&report, &s, &destination, &ExportOptions::default()).expect("unicode export");
        assert!(destination.is_file());
    }

    #[test]
    fn entry_names_reject_traversal_and_absolute_paths() {
        for bad in [
            "../escape",
            "/etc/passwd",
            "logs/../../escape",
            "a\\b",
            "",
            "logs//x",
            "C:/windows",
        ] {
            assert!(
                validate_entry_name(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert!(validate_entry_name("logs/play-1.log").is_ok());
        assert!(validate_entry_name("player/save/slot 1.sav").is_ok());
    }

    #[test]
    fn system_probe_reads_fixture_files_without_processes() {
        let temp = TempDir::new("system-probe");
        write(
            &temp.path().join("os-release"),
            "NAME=TestLinux\nPRETTY_NAME=\"Test Linux 42\"\n",
        );
        write(&temp.path().join("kernel"), "6.12.0-test\n");
        let card = temp.path().join("drm/card0/device");
        write(&card.join("uevent"), "DRIVER=nvidia\nPCI_ID=10DE:2484\n");
        let probe = SystemProbe {
            os_release: temp.path().join("os-release"),
            kernel_release: temp.path().join("kernel"),
            drm: temp.path().join("drm"),
        };
        let info = probe.read();
        assert_eq!(info.os, "Test Linux 42");
        assert_eq!(info.kernel, "6.12.0-test");
        assert_eq!(info.gpu, "10DE:2484");
        assert_eq!(info.gpu_driver.as_deref(), Some("nvidia"));
    }

    #[test]
    fn unknown_upstream_version_is_explicit_not_fabricated() {
        let temp = TempDir::new("unknown-upstream");
        let s = layout(temp.path());
        let report = collect_diagnostics(&request(&s));
        assert_eq!(report.versions.upstream_runtime, "unknown");
        assert!(report.plain_text().contains("upstream runtime: unknown"));
    }

    #[test]
    fn missing_install_manifest_is_not_a_success() {
        let temp = TempDir::new("missing-manifest");
        let s = layout(temp.path());
        let report = collect_diagnostics(&request(&s));
        assert!(!report.setup.install_manifest_present);
        assert!(report.setup.lines()[0].contains("missing"));
    }
}
