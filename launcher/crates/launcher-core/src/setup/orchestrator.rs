// SPDX-License-Identifier: GPL-3.0-or-later
//! Setup orchestrator.
//!
//! Rust owns the process, the order, cancellation, progress, logging and the manifest/status
//! documents. The engine still owns compilation:
//!
//! ```text
//! doctor → ingest → [translation] → lift → link → shaders → done      (package)
//! doctor → sources → runtime → ingest → [translation] → lift → link → done (checkout)
//! ```
//!
//! Every non-`link` step is an [`UpstreamPythonSetup`] invocation with every other step listed in
//! `--skip`; `link` is the pinned native adapter ([`NativeLinuxSetup`]). Both go through the same
//! [`CommandRunner`], so the tests use a fake and production uses [`SystemRunner`].
//!
//! Guarantees encoded here:
//!
//! * a step is only marked done after its artifact is observed; `@progress` lines are parsed into
//!   the checklist, with unit 1/every 10/last retained for `lift`/`link`;
//! * cancellation is checked between steps and while a real process runs; a cancelled run is
//!   reported as [`SetupFailure::Interrupted`], never as success;
//! * resume reads `setup/status.json` and `build/install-manifest.json`, then re-verifies the
//!   artifact before skipping;
//! * the native link reason is checked before the runner is touched, and the upstream `link`
//!   step is never invoked. There is no Windows-Zig-under-Proton fallback;
//! * `install-manifest.json` is updated after every step under a namespaced `launcher_setup` key,
//!   preserving upstream keys (`lift`, `link`, `shaders`, `unburger`, ...).

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::bootstrap::{
    bootstrap_payload, install_payload_identity, BootstrapObserver, BootstrapOptions,
    BootstrapProgress, BootstrapSource, InstallLayout, PayloadIdentity, BOOTSTRAP_VERSION,
};
use super::cache::lift_is_reusable;
use super::doctor::{
    evaluate_doctor, find_native_python, DoctorCheck, DoctorInputs, DoctorReport, MIN_FREE_BYTES,
};
use super::native_link::{
    base_script_path, link_command, prepare_adapter, probe_native_link, AdapterCommand,
    AdapterError, CommandOutput, CommandRunner, NativeLinkProbe, NativeLinuxSetup,
};
use super::venv::{
    ensure_venv, managed_payload_python_path, managed_payload_roots, VenvError, VenvLayout,
    VenvOptions, VenvSource,
};
use super::{
    pipeline_steps, setup_log_path, setup_status_path, upstream_steps, CancelToken, GameInput,
    SetupEngine, SetupMode, SetupRequest, SetupStepSpec, UpstreamPythonSetup, BOOTSTRAP_STEP,
};
use crate::toolchain::{detect as detect_toolchain, ToolchainInputs};

/// Every user-visible failure reason. The seven core reasons are first; the rest are specific
/// cases that must still name the step instead of collapsing into a generic process failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupFailure {
    MissingZig,
    NotElf,
    IncompleteLift,
    ManifestMismatch,
    DumpInvalid,
    DiskSpace,
    Interrupted,
    PythonMissing,
    /// A native interpreter exists but its version, ABI, architecture or venv support is not usable.
    PythonUnsupported,
    /// Creating the managed virtual environment failed.
    VenvCreateFailed,
    /// Installing the pinned dependencies into the managed virtual environment failed.
    VenvDependencyFailed,
    /// The managed virtual environment was created but its imports failed.
    VenvImportFailed,
    /// A bundled Python payload directory exists but carries no manifest.
    PythonPayloadMissing,
    /// A bundled upstream or managed Python payload failed validation or is unusable.
    PythonPayloadInvalid,
    UnsupportedHost,
    ConsentRequired,
    TranslationUnavailable,
    ProcessFailed,
    Adapter,
    Io,
    /// `<install>/app` has no usable upstream payload and no package source was configured.
    MissingUpstreamPackage,
    /// The upstream package download/extract/verify step failed.
    BootstrapFailed,
    /// The resolved `app/`/payload layout is not usable after bootstrap.
    InvalidLayout,
    /// A helper process (e.g. the upstream engine) could not be spawned at all.
    SpawnFailed,
    /// The upstream engine ran but reported a non-zero exit or an unusable manifest.
    UpstreamFailed,
    /// The upstream child ran a pipeline step the launcher did not ask for.
    UnexpectedStage,
    /// No native shader harness and no explicitly allowed managed-Proton fallback.
    ShaderHarness,
    /// The native ELF build/link prerequisites or the build script failed.
    NativeBuild,
}

impl SetupFailure {
    pub const fn as_str(self) -> &'static str {
        match self {
            SetupFailure::MissingZig => "MissingZig",
            SetupFailure::NotElf => "NotElf",
            SetupFailure::IncompleteLift => "IncompleteLift",
            SetupFailure::ManifestMismatch => "ManifestMismatch",
            SetupFailure::DumpInvalid => "DumpInvalid",
            SetupFailure::DiskSpace => "DiskSpace",
            SetupFailure::Interrupted => "Interrupted",
            SetupFailure::PythonMissing => "PythonMissing",
            SetupFailure::PythonUnsupported => "PythonUnsupported",
            SetupFailure::VenvCreateFailed => "VenvCreateFailed",
            SetupFailure::VenvDependencyFailed => "VenvDependencyFailed",
            SetupFailure::VenvImportFailed => "VenvImportFailed",
            SetupFailure::PythonPayloadMissing => "PythonPayloadMissing",
            SetupFailure::PythonPayloadInvalid => "PythonPayloadInvalid",
            SetupFailure::UnsupportedHost => "UnsupportedHost",
            SetupFailure::ConsentRequired => "ConsentRequired",
            SetupFailure::TranslationUnavailable => "TranslationUnavailable",
            SetupFailure::ProcessFailed => "ProcessFailed",
            SetupFailure::Adapter => "Adapter",
            SetupFailure::Io => "Io",
            SetupFailure::MissingUpstreamPackage => "MissingUpstreamPackage",
            SetupFailure::BootstrapFailed => "BootstrapFailed",
            SetupFailure::InvalidLayout => "InvalidLayout",
            SetupFailure::SpawnFailed => "SpawnFailed",
            SetupFailure::UpstreamFailed => "UpstreamFailed",
            SetupFailure::UnexpectedStage => "UnexpectedStage",
            SetupFailure::ShaderHarness => "ShaderHarness",
            SetupFailure::NativeBuild => "NativeBuild",
        }
    }
}

impl fmt::Display for SetupFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupError {
    /// The pipeline step that failed (`doctor`, `ingest`, `translation`, `lift`, `link`, ...).
    pub step: &'static str,
    pub reason: SetupFailure,
    pub detail: String,
    pub log_path: PathBuf,
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failed ({}) at {}: {}",
            self.step,
            self.reason,
            self.log_path.display(),
            self.detail
        )
    }
}

impl std::error::Error for SetupError {}

/// The upstream child ran a pipeline step the launcher did not ask for.
///
/// This is the structured form of that failure: the orchestrator asked for `doctor`, the
/// engine answered `STEP: link done/FAILED ...` (or any other step) and the process then failed
/// with a technical message such as "nothing was lifted". The fields are kept separate so the
/// report, the log and the GUI can name the intended step, the unexpected step, the exact
/// command that was run and the recovery action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrchestrationError {
    /// The step the orchestrator invoked (e.g. `doctor`).
    pub intended: &'static str,
    /// The unexpected upstream step name (e.g. `link`).
    pub unexpected: String,
    /// The command line written to `work/setup.log` (program + args, env shown).
    pub command: String,
    /// The exact argv of the child process.
    pub args: Vec<String>,
    /// What the player should do next.
    pub recovery: String,
}

impl fmt::Display for OrchestrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the upstream engine ran an unexpected step `{}` while the launcher asked only for `{}`; command: {}; recovery: {}",
            self.unexpected, self.intended, self.command, self.recovery
        )
    }
}

impl std::error::Error for OrchestrationError {}

impl OrchestrationError {
    fn into_setup_error(self, log_path: &Path) -> SetupError {
        SetupError {
            step: self.intended,
            reason: SetupFailure::UnexpectedStage,
            detail: self.to_string(),
            log_path: log_path.to_path_buf(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepRunState {
    Pending,
    Running,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

impl StepRunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            StepRunState::Pending => "pending",
            StepRunState::Running => "running",
            StepRunState::Done => "done",
            StepRunState::Skipped => "skipped",
            StepRunState::Failed => "failed",
            StepRunState::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepProgress {
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepRun {
    pub id: &'static str,
    pub title: &'static str,
    pub state: StepRunState,
    pub progress: Option<StepProgress>,
    /// Unit 1, every tenth unit and the last unit, as the reference logs them.
    pub checkpoints: Vec<StepProgress>,
    pub detail: String,
}

impl StepRun {
    fn pending(spec: &SetupStepSpec) -> Self {
        Self {
            id: spec.id,
            title: spec.title,
            state: StepRunState::Pending,
            progress: None,
            checkpoints: Vec::new(),
            detail: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupRunState {
    Running,
    Complete,
    Failed,
    Cancelled,
}

impl SetupRunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            SetupRunState::Running => "running",
            SetupRunState::Complete => "done",
            SetupRunState::Failed => "error",
            SetupRunState::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupSnapshot {
    pub state: SetupRunState,
    pub steps: Vec<StepRun>,
    pub overall: StepProgress,
    pub log_tail: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupRunReport {
    pub steps: Vec<StepRun>,
    pub overall: StepProgress,
    pub state: SetupRunState,
    pub error: Option<SetupError>,
    pub log_path: PathBuf,
    pub jobs: u32,
    pub doctor: Option<DoctorReport>,
    /// Effective host-tool status for this run. `None` before the doctor runs.
    pub toolchain: Option<crate::toolchain::ToolchainReport>,
}

impl SetupRunReport {
    pub fn completed(&self) -> bool {
        self.state == SetupRunState::Complete
    }

    pub fn step(&self, id: &str) -> Option<&StepRun> {
        self.steps.iter().find(|step| step.id == id)
    }
}

/// Parsed progress. `Overall` is `@progress setup D T`; `Step` is a named build counter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupProgressEvent {
    Overall(StepProgress),
    Step {
        step: String,
        progress: StepProgress,
    },
}

fn parse_pair(text: &str) -> Option<(usize, usize)> {
    let (done, total) = text.split_once('/')?;
    let total = total.split_whitespace().next()?;
    Some((done.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// Parse the formats the upstream engine and the native adapter actually print:
///
/// * `@progress setup 3 7`
/// * `@progress lift 2 7 message`
/// * `[12/345] ...` (ninja, emitted by cmake/ninja for runtime and the Windows lift)
/// * `native compile 10/109`
/// * `lift main (3/7)`
/// * `runtime 12/345`
/// * `scan: 1234 5678`
pub fn parse_progress_line(line: &str) -> Option<SetupProgressEvent> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix("@progress ") {
        let mut parts = rest.split_whitespace();
        let first = parts.next()?;
        if first == "setup" {
            let done = parts.next()?.parse().ok()?;
            let total = parts.next()?.parse().ok()?;
            return Some(SetupProgressEvent::Overall(StepProgress { done, total }));
        }
        // `@progress <step> done total [message]`, or the upstream tool form
        // `@progress <label> D T message` where label is the step being run.
        let done = parts.next()?.parse().ok()?;
        let total = parts.next()?.parse().ok()?;
        return Some(SetupProgressEvent::Step {
            step: first.to_string(),
            progress: StepProgress { done, total },
        });
    }
    if let Some(rest) = line.strip_prefix('[') {
        if let Some((numbers, _)) = rest.split_once(']') {
            if let Some((done, total)) = parse_pair(&numbers.replace(' ', "")) {
                return Some(SetupProgressEvent::Step {
                    step: "build".into(),
                    progress: StepProgress { done, total },
                });
            }
        }
    }
    if let Some(rest) = line.strip_prefix("native compile ") {
        if let Some((done, total)) = parse_pair(rest) {
            return Some(SetupProgressEvent::Step {
                step: "link".into(),
                progress: StepProgress { done, total },
            });
        }
    }
    if let Some(rest) = line.strip_prefix("lift ") {
        if let Some(open) = rest.rfind('(') {
            let inside = rest.get(open + 1..)?.trim_end_matches(')');
            if let Some((done, total)) = parse_pair(inside) {
                return Some(SetupProgressEvent::Step {
                    step: "lift".into(),
                    progress: StepProgress { done, total },
                });
            }
        }
    }
    if let Some(rest) = line.strip_prefix("runtime ") {
        if let Some((done, total)) = parse_pair(rest) {
            return Some(SetupProgressEvent::Step {
                step: "runtime".into(),
                progress: StepProgress { done, total },
            });
        }
    }
    if let Some(rest) = line.strip_prefix("scan: ") {
        let mut parts = rest.split_whitespace();
        let done = parts.next()?.parse().ok()?;
        let total = parts.next()?.parse().ok()?;
        return Some(SetupProgressEvent::Step {
            step: "shaders".into(),
            progress: StepProgress { done, total },
        });
    }
    None
}

fn record_checkpoint(done: usize, total: usize) -> bool {
    total > 0 && (done == 1 || done.is_multiple_of(10) || done >= total)
}

/// The free-form message after `@progress <step> <done> <total>`.
fn progress_message(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("@progress ")?;
    let mut tokens = rest.split_whitespace();
    let _step = tokens.next()?;
    let _done = tokens.next()?;
    let _total = tokens.next()?;
    let message = tokens.collect::<Vec<_>>().join(" ");
    if message.is_empty() {
        None
    } else {
        Some(message)
    }
}

#[derive(Debug, Default)]
struct ProgressTracker {
    overall: Option<StepProgress>,
    steps: HashMap<String, Vec<StepProgress>>,
}

impl ProgressTracker {
    fn ingest(&mut self, line: &str) {
        match parse_progress_line(line) {
            Some(SetupProgressEvent::Overall(progress)) => self.overall = Some(progress),
            Some(SetupProgressEvent::Step { step, progress }) => {
                if record_checkpoint(progress.done, progress.total) {
                    let entry = self.steps.entry(step).or_default();
                    if entry.last() != Some(&progress) {
                        entry.push(progress);
                    }
                }
            }
            None => {}
        }
    }

    fn for_step(&self, id: &str) -> (Option<StepProgress>, Vec<StepProgress>) {
        let checkpoints = self.steps.get(id).cloned().unwrap_or_default();
        (checkpoints.last().copied(), checkpoints)
    }
}

/// The optional translation stage. `launcher-core` cannot depend on `launcher-unburger`, so the
/// GUI/service layer supplies the provider through this trait. `prepare_before_lift` must run
/// *after* ingest and *before* lift, exactly as `UnburgerProvider` documents.
pub trait TranslationHook: Send + Sync {
    /// Read-only check used by resume. The default trusts the upstream patch-state file.
    fn is_prepared(&self, request: &SetupRequest) -> bool {
        request
            .install_root
            .join("build")
            .join("exefs-patched")
            .join("m3_state.json")
            .is_file()
    }

    fn prepare_before_lift(
        &self,
        request: &SetupRequest,
        log: &mut dyn Write,
    ) -> Result<(), String>;
}

pub trait SetupObserver: Send + Sync {
    fn publish(&self, snapshot: SetupSnapshot);
}

#[derive(Clone, Debug)]
pub struct SetupRunOptions {
    pub mode: SetupMode,
    /// Which title this run installs. The native link/shader steps are parameterised by it: XB2
    /// uses `xc2_boot` and the shared XB2 lift, XB3 uses `xc3_boot`, the XB3 sites and the
    /// launcher-owned lift record. The planner/reporter never guesses it.
    pub game: crate::game::GameKind,
    /// Which artifact the `link` step produces. WindowsGnu keeps the pinned Zig adapter; LinuxGnu
    /// runs the native ELF build script and writes `build/native/install-manifest.json`.
    pub build_target: crate::runtime::BuildTarget,
    /// Explicit native build script. `None` resolves `NATIVE_BUILD_SCRIPT_REL` from the launcher
    /// source tree; no Windows fallback is attempted.
    pub native_build_script: Option<PathBuf>,
    /// Explicit `runtime-native` root for the ABI headers. `None` derives it from the script.
    pub native_runtime_root: Option<PathBuf>,
    /// Explicit upstream `xc2` source root for the stub hash. `None` derives it from the script.
    pub native_upstream_root: Option<PathBuf>,
    pub translation: bool,
    pub resume: bool,
    /// Steps a direct maintenance action asked to re-evaluate even when their cheap artifact
    /// gate passes. Empty for a normal Start. The live revalidation still runs, so forcing
    /// `shaders` never repeats ingest, lift or link, and forcing `link` keeps the shader cache
    /// and the lift.
    pub force: Vec<&'static str>,
    /// `0` uses the doctor's auto value (CPU count minus one).
    pub jobs: u32,
    /// A run may only start when the player explicitly chose the install root. The GUI sets it
    /// from `XC2_INSTALL_ROOT` or a folder picker.
    pub install_root_explicit: bool,
    pub run_upstream_doctor: bool,
    pub free_data_bytes_override: Option<u64>,
    pub free_cache_bytes_override: Option<u64>,
    pub available_memory_override: Option<u64>,
    pub min_free_bytes: u64,
    pub memory_limit_gb: Option<u64>,
    pub data_dir: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    /// Where `<install>/app` comes from when it is missing. `None` means "already installed or
    /// fail with `MissingUpstreamPackage`"; the GUI sets `Official` (or an offline archive).
    pub bootstrap: BootstrapSource,
    /// Overrides the pinned SHA-256 for a local bootstrap archive.
    pub bootstrap_expected_sha256: Option<String>,
    /// Provision and use the managed native Python venv at `<install>/work/python-venv` for the
    /// **package** payload. Production runs set this; hermetic tests disable it so `cargo test`
    /// never calls pip. Checkout mode ignores it and keeps the host interpreter.
    pub managed_venv: bool,
    /// Explicit launcher-bundled managed Python payload root. `None` resolves the payload beside
    /// the launcher resources (`<exe_dir>/../share/xenoblade-launcher/python-payload`).
    pub managed_python_payload: Option<PathBuf>,
    /// Shared, versioned tools root. `None` derives it from XDG data.
    pub tools_root: Option<PathBuf>,
    /// Explicit native shader-harness override (an ELF). `None` uses the install/tools paths.
    pub shader_harness: Option<PathBuf>,
    /// The player explicitly selected the managed-Proton shader fallback. Never inferred.
    pub allow_proton_shader_fallback: bool,
    /// `umu-run` override for the explicit fallback and the headless prefill.
    pub umu_run: Option<PathBuf>,
    /// Selected GE-Proton build (directory) for the explicit fallback and the prefill.
    pub proton_path: Option<PathBuf>,
    /// Advanced custom `WINEPREFIX` override. `None` uses `<install>/compatdata/pfx`, the same
    /// per-install prefix Play uses.
    pub custom_prefix: Option<PathBuf>,
    /// Make the doctor reject a missing harness. Off by default so status-only/unit runs can
    /// report the gap; the production GUI sets it before starting a real Setup.
    pub require_shader_harness: bool,
}

impl Default for SetupRunOptions {
    fn default() -> Self {
        Self {
            mode: SetupMode::Package,
            game: crate::game::GameKind::Xc2,
            build_target: crate::runtime::BuildTarget::WindowsGnu,
            native_build_script: None,
            native_runtime_root: None,
            native_upstream_root: None,
            translation: false,
            resume: true,
            force: Vec::new(),
            jobs: 0,
            install_root_explicit: false,
            run_upstream_doctor: true,
            free_data_bytes_override: None,
            free_cache_bytes_override: None,
            available_memory_override: None,
            min_free_bytes: MIN_FREE_BYTES,
            memory_limit_gb: Some(24),
            data_dir: None,
            cache_dir: None,
            bootstrap: BootstrapSource::None,
            bootstrap_expected_sha256: None,
            managed_venv: true,
            managed_python_payload: None,
            tools_root: None,
            shader_harness: None,
            allow_proton_shader_fallback: false,
            umu_run: None,
            proton_path: None,
            custom_prefix: None,
            require_shader_harness: false,
        }
    }
}

/// The venv exists only for the **package** payload, which ships the Windows `python.exe` that
/// must not be executed. Checkout mode has no bundled interpreter and fetches `nxrecomp` into
/// `third_party/` in its own `sources` step, so it keeps the host interpreter.
fn venv_for(mode: SetupMode, managed_venv: bool) -> bool {
    managed_venv && mode == SetupMode::Package
}

fn venv_failure(error: &VenvError) -> SetupFailure {
    match error {
        VenvError::InterpreterMissing(_) => SetupFailure::PythonMissing,
        VenvError::NotNative { .. }
        | VenvError::ProbeFailed { .. }
        | VenvError::UnsupportedInterpreter { .. } => SetupFailure::PythonUnsupported,
        VenvError::CreateFailed(_) | VenvError::MissingSitePackages(_) | VenvError::Io(_) => {
            SetupFailure::VenvCreateFailed
        }
        VenvError::MissingGameConfig(_) => SetupFailure::InvalidLayout,
        VenvError::PipFailed(_) => SetupFailure::VenvDependencyFailed,
        VenvError::ValidationFailed(_) | VenvError::PayloadImportsFailed { .. } => {
            SetupFailure::VenvImportFailed
        }
        VenvError::PayloadMissing(_) => SetupFailure::PythonPayloadMissing,
        VenvError::PayloadInvalid { .. }
        | VenvError::PayloadLicenseMissing(_)
        | VenvError::PayloadGlibcTooNew { .. } => SetupFailure::PythonPayloadInvalid,
        VenvError::ProvisioningDisabled => SetupFailure::ProcessFailed,
    }
}

fn xdg_dir(env: &str, home_suffix: &[&str]) -> PathBuf {
    if let Some(value) = std::env::var_os(env) {
        return PathBuf::from(value);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut path = home;
    for part in home_suffix {
        path = path.join(part);
    }
    path
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// UTC ISO-8601 without a chrono dependency, matching upstream's `datetime.isoformat` shape.
fn utc_iso8601(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rem = seconds % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((if m <= 2 { y + 1 } else { y }) as i32, m as u32, d as u32)
}

/// Tail of `work/setup.log` for the GUI. Read-only; never writes.
pub fn read_log_tail(path: &Path, max_lines: usize) -> Vec<String> {
    const MAX_BYTES: u64 = 512 * 1024;
    let Ok(metadata) = fs::metadata(path) else {
        return Vec::new();
    };
    let mut text = String::new();
    if metadata.len() > MAX_BYTES {
        use std::io::{Read, Seek, SeekFrom};
        if let Ok(mut file) = fs::File::open(path) {
            if file.seek(SeekFrom::End(-(MAX_BYTES as i64))).is_ok() {
                let _ = file.read_to_string(&mut text);
            }
        }
    } else if let Ok(read) = fs::read_to_string(path) {
        text = read;
    }
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    // The setup log is appended across runs. Show the active session, not an unrelated earlier
    // run whose tail happens to survive the line limit.
    if let Some(start) = lines
        .iter()
        .rposition(|line| line.contains(crate::setup::SETUP_LOG_RUN_MARKER))
    {
        lines.drain(..start);
    }
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
    }
    lines
}

/// Read the steps recorded as done by either `setup/status.json` or `install-manifest.json`,
/// then keep only those whose artifact is still present. A status file alone is not trusted.
///
/// `build_target` is part of the identity of the `link` step: the Windows target writes
/// `xc2_boot.exe` into the shared manifest, while the native target writes `xc2_boot` into
/// `build/native/install-manifest.json`. Reusing a Windows `link` for a native run (or the
/// reverse) would skip the link that is actually missing, so the artifact gate is target-aware.
#[allow(clippy::too_many_arguments)]
pub fn resume_completed_steps(
    request: &SetupRequest,
    mode: SetupMode,
    translation: bool,
    build_target: crate::runtime::BuildTarget,
    game: crate::game::GameKind,
    current_xb3_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xb3::Xb3LinkIdentity>,
    >,
    current_xb2_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::native_build::Xb2LinkIdentity>,
    >,
    current_xb1_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xb1::Xb1LinkIdentity>,
    >,
    current_xcx_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xcx::XcxLinkIdentity>,
    >,
) -> BTreeSet<&'static str> {
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    if let Ok(bytes) = fs::read(setup_status_path(&request.install_root)) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(steps) = value.get("steps").and_then(|s| s.as_array()) {
                for row in steps {
                    if row.get("state").and_then(|s| s.as_str()) == Some("done") {
                        if let Some(name) = row.get("name").and_then(|s| s.as_str()) {
                            claimed.insert(name.to_string());
                        }
                    }
                }
            }
        }
    }
    if let Ok(bytes) = fs::read(
        request
            .install_root
            .join("build")
            .join("install-manifest.json"),
    ) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(steps) = value
                .get("launcher_setup")
                .and_then(|s| s.get("steps"))
                .and_then(|s| s.as_object())
            {
                for (name, row) in steps {
                    if row.get("state").and_then(|s| s.as_str()) == Some("done") {
                        claimed.insert(name.clone());
                    }
                }
            }
            // Upstream keys are the evidence an imported build already has: `lift` and `link`
            // are written by the reference engine, not only by this orchestrator. They are still
            // re-verified by `step_artifact_complete` before being reused.
            for key in ["lift", "link"] {
                if value.get(key).is_some_and(manifest_entry_has_value) {
                    claimed.insert(key.to_string());
                }
            }
        }
    }
    // The native manifest is independent: a native link is never recorded in the Windows
    // manifest's `link` key. Claim it separately so a completed native link is reusable, while
    // a stale native manifest without `xc2_boot` is still rejected by the artifact gate.
    if build_target == crate::runtime::BuildTarget::LinuxGnu {
        if let Ok(bytes) = fs::read(
            request
                .install_root
                .join("build")
                .join("native")
                .join("install-manifest.json"),
        ) {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                for key in ["lift", "link"] {
                    if value.get(key).is_some_and(manifest_entry_has_value) {
                        claimed.insert(key.to_string());
                    }
                }
            }
        }
    }
    // An existing install can already carry the ingest output without either status file (for
    // example after a manual package migration). The artifact check below is the authority.
    if ingest_complete(&request.install_root, game) {
        claimed.insert("ingest".to_string());
    }

    let mut completed = BTreeSet::new();
    for spec in pipeline_steps(mode, translation) {
        if claimed.contains(spec.id)
            && completed_step_reusable(
                request,
                spec.id,
                build_target,
                game,
                current_xb3_identity,
                current_xb2_identity,
                current_xb1_identity,
                current_xcx_identity,
            )
        {
            completed.insert(spec.id);
        }
    }
    completed
}

/// Whether a step that a status file claims is still complete *right now*. The caller must ask
/// again immediately before skipping a step, because an earlier step in the same run may have
/// invalidated its artifact: a relink rewrites the executable, so the shader preparation the old
/// executable wrote is no longer current even though the shader cache itself is reusable.
#[allow(clippy::too_many_arguments)]
fn completed_step_reusable(
    request: &SetupRequest,
    id: &'static str,
    build_target: crate::runtime::BuildTarget,
    game: crate::game::GameKind,
    current_xb3_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xb3::Xb3LinkIdentity>,
    >,
    current_xb2_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::native_build::Xb2LinkIdentity>,
    >,
    current_xb1_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xb1::Xb1LinkIdentity>,
    >,
    current_xcx_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xcx::XcxLinkIdentity>,
    >,
) -> bool {
    step_artifact_complete(
        &request.install_root,
        &request.payload_root,
        id,
        build_target,
        game,
        current_xb3_identity,
        current_xb2_identity,
        current_xb1_identity,
        current_xcx_identity,
    )
    // A complete cache is not the whole shader step when Play has since dumped blocks the
    // cache cannot translate: those must be drained by a shaders run, never skipped.
    && !(id == "shaders"
        && if build_target == crate::runtime::BuildTarget::WindowsNative {
            match crate::setup::native_windows::shader_layout(&request.install_root, game) {
                Ok(layout) => {
                    crate::setup::archive_shaders::shaders_pending_with_layout(&layout, game)
                }
                Err(_) => false,
            }
        } else {
            crate::setup::archive_shaders::shaders_pending(&request.install_root, game)
        })
}

/// A prepared runtime that was compiled without NGX while the SDK is installed cannot be reused:
/// installing the SDK after the last link is exactly the unavailable-to-available change that has
/// to rebuild the runtime archives and relink the boot. The game is not lifted again. The check is
/// kept out of [`step_artifact_complete`]'s identity predicates so those stay a pure comparison of
/// recorded inputs, and it never turns a packaged deploy without launcher sources into a relink.
fn ngx_link_ready() -> bool {
    !crate::upscaler::ngx_rebuild_required(
        crate::setup::native_runtime::runtime_build_dir().as_deref(),
    )
}

/// The provider payload that XB1 and XBX stage before lift: a loose bdat RomFS override and at
/// least one ExeFS IPS under `mods/UNBURGER`. The lift step consumes it; `m3_state.json` is written
/// later by the shared ExeFS patcher.
fn staged_translation_payload_complete(install_root: &Path) -> bool {
    let payload = install_root.join("mods").join("UNBURGER");
    let bdat = fs::read_dir(payload.join("romfs").join("ub"))
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("bdat"))
            })
        })
        .unwrap_or(false);
    let ips = fs::read_dir(payload.join("exefs"))
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("ips"))
            })
        })
        .unwrap_or(false);
    bdat && ips
}

/// True when the current enabled ExeFS code patches still match the applied patch set. A changed
/// mod order, a disabled patch or a removed code patch makes the lift input different even though
/// the old staging copy and its lift are still on disk. The comparison is read-only and uses the
/// same scanner the Mods page reports.
fn xb2_patch_set_current(install_root: &Path) -> bool {
    let paths = crate::mods::ModsPaths::for_root_for(install_root, crate::game::GameKind::Xc2);
    !crate::mods::rebuild_plan(&paths).needs_rebuild()
}

#[allow(clippy::too_many_arguments)]
fn step_artifact_complete(
    install_root: &Path,
    payload_root: &Path,
    id: &str,
    build_target: crate::runtime::BuildTarget,
    game: crate::game::GameKind,
    current_xb3_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xb3::Xb3LinkIdentity>,
    >,
    current_xb2_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::native_build::Xb2LinkIdentity>,
    >,
    current_xb1_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xb1::Xb1LinkIdentity>,
    >,
    current_xcx_identity: Option<
        &crate::setup::native_build::LinkIdentityState<crate::setup::xcx::XcxLinkIdentity>,
    >,
) -> bool {
    // The launcher-hosted native Windows Setup owns every artifact of its target. Asking the
    // Linux and pinned-adapter predicates would answer for the wrong toolchain and the wrong
    // manifest.
    if build_target == crate::runtime::BuildTarget::WindowsNative {
        return match id {
            "doctor" | "bootstrap" => true,
            "ingest" => ingest_complete(install_root, game),
            "translation" => match game {
                crate::game::GameKind::Xc1 | crate::game::GameKind::Xcx => {
                    staged_translation_payload_complete(install_root)
                }
                _ => install_root
                    .join("build")
                    .join("exefs-patched")
                    .join("m3_state.json")
                    .is_file(),
            },
            "lift" => crate::setup::native_windows::lift_complete(install_root, game),
            "link" => crate::setup::native_windows::link_current(install_root, game),
            // The translated cache plus a playable pipeline preparation; a translation alone does
            // not certify the step, and a relink makes the preparation stale.
            "shaders" => crate::setup::native_windows::shaders_complete(install_root, game),
            "done" => crate::setup::native_windows::done_complete(install_root, game),
            _ => false,
        };
    }
    match id {
        "doctor" => true,
        // Checkout-only steps: the payload is the source checkout, so their output lives under
        // it, not under the install root.
        "sources" => payload_root.join("third_party").join("nxrecomp").is_dir(),
        "runtime" => payload_root
            .join("third_party")
            .join("fefw-recomp")
            .join("build")
            .join("runtime-gfx")
            .is_dir(),
        "ingest" => ingest_complete(install_root, game),
        "translation" => match game {
            // XB1 and XBX stage the provider payload first; the lift step applies the IPS and
            // writes the patch state. Their translation evidence is the staged payload.
            crate::game::GameKind::Xc1 | crate::game::GameKind::Xcx => {
                staged_translation_payload_complete(install_root)
            }
            _ => install_root
                .join("build")
                .join("exefs-patched")
                .join("m3_state.json")
                .is_file(),
        },
        // XB3 keeps its reuse evidence in the launcher-owned `build/lift-state.json` (the Switch 2
        // import never writes a Windows manifest), and its native artifacts are `xc3_boot` +
        // `build/native/install-manifest.json`. The XB2 target keeps the shared rules unchanged.
        "lift" => match game {
            crate::game::GameKind::Xc3 => match build_target {
                crate::runtime::BuildTarget::LinuxGnu => {
                    crate::setup::xb3::xb3_lift_complete(install_root)
                        && crate::setup::xb3::xb3_lift_current(install_root)
                }
                crate::runtime::BuildTarget::WindowsGnu => {
                    crate::setup::xb3::xb3_lift_complete(install_root)
                }
                // The native Windows Setup engine is not part of this launcher yet, so no step
                // can claim completion for its target.
                crate::runtime::BuildTarget::WindowsNative => false,
            },
            crate::game::GameKind::Xc2 => match build_target {
                crate::runtime::BuildTarget::LinuxGnu => {
                    // The native build script reads the installed payload from `<install>/app`;
                    // comparing against any other root would mark a correct manifest stale.
                    // A changed enabled patch set reruns the lift even while the previous
                    // staging copy and its fingerprints are still present.
                    lift_is_reusable(install_root)
                        && crate::setup::native_build::native_lift_current(install_root)
                        && xb2_patch_set_current(install_root)
                }
                crate::runtime::BuildTarget::WindowsGnu => lift_is_reusable(install_root),
                crate::runtime::BuildTarget::WindowsNative => false,
            },
            // XB1 lifts inside its own build script (the link step), so the lift row artifact is
            // the staging ExeFS that script reads; the link gate proves the lifted C++ matches it.
            crate::game::GameKind::Xc1 => match build_target {
                crate::runtime::BuildTarget::LinuxGnu => {
                    crate::setup::xb1::xb1_patched_exefs_complete(install_root)
                }
                crate::runtime::BuildTarget::WindowsGnu => false,
                crate::runtime::BuildTarget::WindowsNative => false,
            },
            // XBX also lifts inside its native build script; the same staging-ExeFS evidence is
            // the lift row artifact.
            crate::game::GameKind::Xcx => match build_target {
                crate::runtime::BuildTarget::LinuxGnu => {
                    crate::setup::xcx::xcx_patched_exefs_complete(install_root)
                }
                crate::runtime::BuildTarget::WindowsGnu => false,
                crate::runtime::BuildTarget::WindowsNative => false,
            },
        },
        "link" => match (build_target, game) {
            (crate::runtime::BuildTarget::LinuxGnu, crate::game::GameKind::Xc3) => {
                // A native link is reusable only while the patched ExeFS it was built from is
                // still the current one AND the stub sources (module table, adapter header and
                // play-defaults table) still hash to the recorded value. A patch enabled after
                // the last link, or a table-only play-defaults revision, must force a relink,
                // never let Setup skip it and then claim the install is complete.
                match current_xb3_identity {
                    Some(state) => {
                        ngx_link_ready()
                            && crate::setup::xb3::xb3_native_link_reusable_with(install_root, state)
                    }
                    None => crate::setup::xb3::xb3_native_link_reusable_with(
                        install_root,
                        &crate::setup::native_build::LinkIdentityState::Unavailable(
                            "the caller did not recompute the XB3 link identity".into(),
                        ),
                    ),
                }
            }
            (crate::runtime::BuildTarget::LinuxGnu, crate::game::GameKind::Xc2) => {
                // A native link is reusable only while the executable and its `link` entry exist
                // AND the recorded runtime closure still matches the current shared runtime,
                // boot/adapter sources, maintained patch and linked archives. An ELF that exists
                // is not evidence that it was linked from the current runtime.
                match current_xb2_identity {
                    Some(state) => {
                        ngx_link_ready()
                            && xb2_patch_set_current(install_root)
                            && crate::setup::native_build::native_link_reusable_with(
                                install_root,
                                state,
                            )
                    }
                    None => {
                        xb2_patch_set_current(install_root)
                            && crate::setup::native_build::native_link_reusable_with(
                                install_root,
                                &crate::setup::native_build::LinkIdentityState::Unavailable(
                                    "the caller did not recompute the XB2 link identity".into(),
                                ),
                            )
                    }
                }
            }
            (crate::runtime::BuildTarget::LinuxGnu, crate::game::GameKind::Xc1) => {
                // The XB1 executable is reusable only while the lift driver still records the
                // patched ExeFS it was lifted from AND the boot sources, game identity and
                // shared runtime archives still hash to the recorded values.
                match current_xb1_identity {
                    Some(state) => {
                        ngx_link_ready()
                            && crate::setup::xb1::xb1_native_link_reusable_with(install_root, state)
                    }
                    None => crate::setup::xb1::xb1_native_link_reusable_with(
                        install_root,
                        &crate::setup::native_build::LinkIdentityState::Unavailable(
                            "the caller did not recompute the XB1 link identity".into(),
                        ),
                    ),
                }
            }
            (crate::runtime::BuildTarget::LinuxGnu, crate::game::GameKind::Xcx) => {
                // The XBX executable is reusable only while the lift still matches the patched
                // ExeFS the build script consumed and the boot/adapter closure still hashes to
                // the recorded value.
                match current_xcx_identity {
                    Some(state) => {
                        ngx_link_ready()
                            && crate::setup::xcx::xcx_native_link_reusable_with(install_root, state)
                    }
                    None => crate::setup::xcx::xcx_native_link_reusable_with(
                        install_root,
                        &crate::setup::native_build::LinkIdentityState::Unavailable(
                            "the caller did not recompute the XBX link identity".into(),
                        ),
                    ),
                }
            }
            (crate::runtime::BuildTarget::WindowsGnu, _) => {
                install_root.join("xc2_boot.exe").is_file()
                    && manifest_entry_non_empty(install_root, "link")
            }
            // The native Windows link is reusable only while its verified PE, complete lift and
            // native-manifest lift all match the current ExeFS, sites and lifter.
            (crate::runtime::BuildTarget::WindowsNative, _) => {
                crate::setup::native_windows::link_current(install_root, game)
            }
        },
        // The native step is complete only with translated shaders, their result rows, the
        // runtime-generated prefill marker and a preparation the launcher can prove is current.
        // A directory alone (the old gate) let a failed/empty run resume as finished. The Proton
        // target keeps its existing artifact contract.
        "shaders" => match build_target {
            crate::runtime::BuildTarget::LinuxGnu => {
                crate::setup::archive_shaders::native_shaders_step_complete(game, install_root)
            }
            crate::runtime::BuildTarget::WindowsGnu => {
                install_root.join("shader_cache").join("spirv").is_dir()
            }
            crate::runtime::BuildTarget::WindowsNative => {
                install_root.join("shader_cache").join("spirv").is_dir()
            }
        },
        // XB3 does not need the Windows `launch.env`; its boot environment is produced by the
        // planner. The `done` artifact is `nxrt.ini` plus a ready native boot.
        "done" => match game {
            crate::game::GameKind::Xc3 => {
                install_root.join("nxrt.ini").is_file()
                    && match current_xb3_identity {
                        Some(state) => {
                            ngx_link_ready()
                                && crate::setup::xb3::xb3_native_link_reusable_with(
                                    install_root,
                                    state,
                                )
                        }
                        None => crate::setup::xb3::xb3_native_link_reusable_with(
                            install_root,
                            &crate::setup::native_build::LinkIdentityState::Unavailable(
                                "the caller did not recompute the XB3 link identity".into(),
                            ),
                        ),
                    }
            }
            crate::game::GameKind::Xc2 => {
                install_root.join("nxrt.ini").is_file() && install_root.join("launch.env").is_file()
            }
            // XB1 has no Windows `launch.env`; the planner builds its boot environment, so the
            // `done` artifact is `nxrt.ini` plus a ready `xc1_boot` and native manifest.
            crate::game::GameKind::Xc1 => {
                install_root.join("nxrt.ini").is_file()
                    && match current_xb1_identity {
                        Some(state) => {
                            ngx_link_ready()
                                && crate::setup::xb1::xb1_native_link_reusable_with(
                                    install_root,
                                    state,
                                )
                        }
                        None => crate::setup::xb1::xb1_native_link_reusable_with(
                            install_root,
                            &crate::setup::native_build::LinkIdentityState::Unavailable(
                                "the caller did not recompute the XB1 link identity".into(),
                            ),
                        ),
                    }
            }
            // XBX has the same shape as XB1: the planner owns the boot environment, so `done` is
            // `nxrt.ini` plus a ready `xcx_boot` and native manifest.
            crate::game::GameKind::Xcx => {
                install_root.join("nxrt.ini").is_file()
                    && match current_xcx_identity {
                        Some(state) => {
                            ngx_link_ready()
                                && crate::setup::xcx::xcx_native_link_reusable_with(
                                    install_root,
                                    state,
                                )
                        }
                        None => crate::setup::xcx::xcx_native_link_reusable_with(
                            install_root,
                            &crate::setup::native_build::LinkIdentityState::Unavailable(
                                "the caller did not recompute the XBX link identity".into(),
                            ),
                        ),
                    }
            }
        },
        _ => false,
    }
}

/// The final gate: every mandatory step must have left its artifact behind before the run may be
/// reported `Complete`. Each step already checks its own output; this makes a status row or a
/// successful child process alone insufficient. `doctor` has no artifact and `bootstrap` is a
/// precondition, not a pipeline artifact.
fn missing_mandatory_artifact(
    request: &SetupRequest,
    options: &SetupRunOptions,
) -> Option<(&'static str, SetupFailure, String)> {
    for spec in pipeline_steps(options.mode, options.translation) {
        if spec.id == "doctor" || spec.id == "bootstrap" {
            continue;
        }
        if step_artifact_complete(
            &request.install_root,
            &request.payload_root,
            spec.id,
            options.build_target,
            options.game,
            xb3_current_identity(options).as_ref(),
            xb2_current_identity(options).as_ref(),
            xb1_current_identity(options).as_ref(),
            xcx_current_identity(options).as_ref(),
        ) {
            continue;
        }
        let reason = match spec.id {
            "ingest" => SetupFailure::DumpInvalid,
            "translation" => SetupFailure::ProcessFailed,
            "lift" => SetupFailure::IncompleteLift,
            "link" => SetupFailure::ManifestMismatch,
            _ => SetupFailure::ProcessFailed,
        };
        let detail = if spec.id == "shaders"
            && options.build_target == crate::runtime::BuildTarget::LinuxGnu
        {
            shader_artifact_detail(&request.install_root, options.game)
        } else if spec.id == "shaders"
            && options.build_target == crate::runtime::BuildTarget::WindowsNative
        {
            windows_shader_artifact_detail(&request.install_root, options.game)
        } else if options.build_target == crate::runtime::BuildTarget::WindowsNative {
            match crate::setup::native_windows::package_stale_detail(
                &request.install_root,
                options.game,
            ) {
                Some(package_detail) => format!(
                    "the {} step finished but its artifact is not current for the package: {package_detail}",
                    spec.id
                ),
                None => format!(
                    "the {} step finished but its required artifact is missing; Setup is not complete",
                    spec.id
                ),
            }
        } else {
            format!(
                "the {} step finished but its required artifact is missing; Setup is not complete",
                spec.id
            )
        };
        return Some((spec.id, reason, detail));
    }
    None
}

/// The translated cache and the pipeline preparation are separate contracts: a relink
/// invalidates only the latter, and reporting that as "the required artifact is missing" hides
/// the real instruction. Name the part that is actually missing, in product terms.
fn shader_artifact_detail(install_root: &Path, game: crate::game::GameKind) -> String {
    let cache_complete = crate::setup::archive_shaders::scan(install_root).native_complete();
    let readiness = crate::setup::archive_shaders::native_shaders_ready(game, install_root);
    if cache_complete {
        format!(
            "the shaders step finished but the pipeline preparation is not current: {readiness}; run Setup again to finish the preparation the new executable needs"
        )
    } else {
        format!(
            "the shaders step finished but the translated shader cache is incomplete: {readiness}; run Setup again to resume the translation"
        )
    }
}

/// The native Windows shader gate names the part that is actually missing, in product terms.
fn windows_shader_artifact_detail(install_root: &Path, game: crate::game::GameKind) -> String {
    let cache_complete = crate::setup::native_windows::shader_layout(install_root, game)
        .map(|layout| crate::setup::archive_shaders::scan_layout(&layout).native_complete())
        .unwrap_or(false);
    let readiness = crate::setup::native_windows::shader_readiness(install_root, game);
    if cache_complete {
        format!(
            "the shaders step finished but the pipeline preparation is not current: {readiness}; run Setup again to finish the preparation the new executable needs"
        )
    } else {
        format!(
            "the shaders step finished but the translated shader cache is incomplete: {readiness}; run Setup again to resume the translation"
        )
    }
}

/// Whether the installation already carries the ingested game input for `game`. The restore path
/// and the `ingest` step share this one check so the GUI never offers an input the pipeline would
/// reject, or asks for an import the pipeline would skip.
pub(crate) fn ingest_complete(install_root: &Path, game: crate::game::GameKind) -> bool {
    match game {
        // XB3 is profile-driven: the Switch 2 `--dlc` import writes `nup_dump/exefs` +
        // `nup_dump/romfs`, and its ingest step exposes them at the install root. The gate must
        // look for `bf3.ard`, not XC2's `bf2.ard`, and must not accept an unrelated title.
        crate::game::GameKind::Xc3 => crate::setup::xb3::xb3_ingest_complete(install_root),
        crate::game::GameKind::Xc2 => {
            let exefs = install_root.join("exefs");
            let romfs = install_root.join("romfs");
            let exefs_ok = exefs.join("main").is_file()
                || fs::symlink_metadata(&exefs)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(false)
                || lift_is_reusable(install_root);
            exefs_ok && (romfs.is_dir() || install_root.join("game").join("romfs-301").exists())
        }
        // XB1 carries the game RomFS on program index 0, which the import extracts to `romfs/`.
        // There is no `bf1.ard` fact, so the module set plus a non-empty RomFS root is the gate.
        crate::game::GameKind::Xc1 => crate::setup::xb1::xb1_ingest_complete(install_root),
        // XBX proves the RomFS with `sts.ard`; the import links the dump at the install root.
        crate::game::GameKind::Xcx => crate::setup::xcx::xcx_ingest_complete(install_root),
    }
}

/// Whether an upstream manifest entry carries real evidence. `lift` is an object
/// (`{"tool":…,"modules":…}`) but `link` is the SHA-256 string returned by `link_inputs_hash()`
/// (`xc2_setup.py:1190-1206,1864-1867`), so an object-only test would reject a completed upstream
/// link. The one schema lives in [`crate::setup::manifest`].
fn manifest_entry_has_value(entry: &serde_json::Value) -> bool {
    crate::setup::manifest::manifest_entry_has_value(entry)
}

fn manifest_entry_non_empty(install_root: &Path, key: &str) -> bool {
    crate::setup::manifest::manifest_entry_present(
        &install_root.join("build").join("install-manifest.json"),
        key,
    )
}

/// Update `build/install-manifest.json` after a step. Unknown/upstream keys are preserved; the
/// orchestrator's state lives under `launcher_setup`.
pub fn run_manifest_update(
    install_root: &Path,
    step: &str,
    state: &str,
    detail: &str,
) -> Result<(), String> {
    let path = install_root.join("build").join("install-manifest.json");
    let mut value = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .unwrap_or_else(|_| serde_json::json!({})),
        Err(_) => serde_json::json!({}),
    };
    if !value.is_object() {
        value = serde_json::json!({});
    }
    let object = value.as_object_mut().expect("checked object");
    // Upstream `load_install_manifest()` returns `{}` when `version` is absent (`xc2_setup.py:899-907`).
    // Keep the schema key present whenever the launcher rewrites the document; never downgrade a
    // newer writer's value.
    object
        .entry("version")
        .or_insert_with(|| serde_json::json!(crate::setup::manifest::MANIFEST_VERSION));
    let setup = object
        .entry("launcher_setup")
        .or_insert_with(|| serde_json::json!({"schema": 1, "steps": {}}));
    if !setup.is_object() {
        *setup = serde_json::json!({"schema": 1, "steps": {}});
    }
    let setup = setup.as_object_mut().expect("checked object");
    setup.insert("schema".into(), serde_json::json!(1));
    setup.insert("updated_at".into(), serde_json::json!(timestamp()));
    let steps = setup
        .entry("steps")
        .or_insert_with(|| serde_json::json!({}));
    if !steps.is_object() {
        *steps = serde_json::json!({});
    }
    steps.as_object_mut().expect("checked object").insert(
        step.to_string(),
        serde_json::json!({
            "state": state,
            "detail": detail,
            "at": timestamp(),
        }),
    );

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let temp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(&value)
        .map_err(|e| format!("could not serialize install-manifest.json: {e}"))?;
    fs::write(&temp, format!("{text}\n"))
        .map_err(|e| format!("could not write {}: {e}", temp.display()))?;
    fs::rename(&temp, &path).map_err(|e| {
        format!(
            "could not replace {} with {}: {e}",
            path.display(),
            temp.display()
        )
    })
}

fn write_status(
    install_root: &Path,
    state: SetupRunState,
    step: &str,
    steps: &[StepRun],
    overall: StepProgress,
    note: &str,
) -> Result<(), String> {
    let path = setup_status_path(install_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let rows: Vec<serde_json::Value> = steps
        .iter()
        .map(|run| {
            serde_json::json!({
                "name": run.id,
                "state": match run.state {
                    StepRunState::Pending => "todo",
                    StepRunState::Running => "running",
                    StepRunState::Done | StepRunState::Skipped => "done",
                    StepRunState::Failed => "failed",
                    StepRunState::Cancelled => "cancelled",
                },
                "note": run.detail,
                "seconds": 0,
            })
        })
        .collect();
    let value = serde_json::json!({
        "state": state.as_str(),
        "step": step,
        "note": note,
        "updated_at": utc_iso8601(timestamp()),
        "progress": {"done": overall.done, "total": overall.total},
        "steps": rows,
    });
    let temp = path.with_extension("tmp");
    fs::write(
        &temp,
        serde_json::to_string_pretty(&value).map_err(|e| e.to_string())? + "\n",
    )
    .map_err(|e| format!("could not write {}: {e}", temp.display()))?;
    fs::rename(&temp, &path).map_err(|e| format!("could not replace {}: {e}", path.display()))
}

struct Resolved {
    python: PathBuf,
    jobs: u32,
    doctor: DoctorReport,
    toolchain: crate::toolchain::ToolchainReport,
}

/// Publishes bootstrap phase/byte progress into the same `SetupSnapshot` the GUI already polls.
/// The bootstrap step is the first entry of `steps` while it runs.
struct BootstrapBridge<'a> {
    observer: Option<&'a dyn SetupObserver>,
    steps: Vec<StepRun>,
    overall: StepProgress,
    log_path: PathBuf,
}

impl BootstrapObserver for BootstrapBridge<'_> {
    fn publish(&self, progress: BootstrapProgress) {
        let Some(observer) = self.observer else {
            return;
        };
        let mut steps = self.steps.clone();
        if let Some(step) = steps.first_mut() {
            step.detail = match (progress.files_done, progress.files_total) {
                (Some(done), Some(total)) if total > 0 => {
                    format!("{} ({done}/{total} files)", progress.operation())
                }
                _ => progress.operation(),
            };
            if let (Some(done), Some(total)) = (progress.bytes_done, progress.bytes_total) {
                step.progress = Some(StepProgress {
                    done: done.min(usize::MAX as u64) as usize,
                    total: total.min(usize::MAX as u64) as usize,
                });
            }
        }
        observer.publish(SetupSnapshot {
            state: SetupRunState::Running,
            steps,
            overall: self.overall,
            log_tail: read_log_tail(&self.log_path, 40),
            error: None,
        });
    }
}

pub struct SetupOrchestrator<'a> {
    pub runner: &'a dyn CommandRunner,
    pub native: NativeLinuxSetup,
    pub translation: Option<&'a dyn TranslationHook>,
    pub observer: Option<&'a dyn SetupObserver>,
    /// HTTP transport for the official bootstrap download. `None` makes an `Official` source a
    /// `BootstrapFailed` instead of silently skipping verification.
    pub bootstrap_http: Option<&'a dyn crate::proton_manager::HttpTransport>,
}

impl SetupOrchestrator<'_> {
    /// Run the complete pipeline. The returned report is also written to
    /// `<install>/setup/status.json`; the log is `<install>/work/setup.log`.
    pub fn run(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
    ) -> SetupRunReport {
        let log_path = setup_log_path(&request.install_root);
        let mut specs = pipeline_steps(options.mode, options.translation);
        let installed_identity = install_payload_identity(&request.install_root, options.mode);
        // A checkout is explicit: it is not a release payload and must never be replaced by a
        // package download. A verified pinned payload is reused. Older, unknown and incomplete
        // payloads bootstrap so the normal Setup run migrates them.
        let bootstrap_active = if options.build_target == crate::runtime::BuildTarget::WindowsNative
        {
            // The native Windows Setup provisions its own managed payload from the portable
            // package; `<install>/app` is not the upstream engine payload this bootstrap step
            // installs, so the step never belongs in this target's pipeline.
            false
        } else {
            match &options.bootstrap {
                _ if installed_identity == PayloadIdentity::DevelopmentCheckout => false,
                BootstrapSource::None => {
                    options.run_upstream_doctor && !installed_identity.is_usable()
                }
                _ => !installed_identity.is_current(),
            }
        };
        if bootstrap_active {
            specs.insert(0, BOOTSTRAP_STEP);
        }
        let mut steps: Vec<StepRun> = specs.iter().map(StepRun::pending).collect();
        let total = steps.len();
        let mut overall = StepProgress { done: 0, total };
        let mut tracker = ProgressTracker::default();
        let mut error: Option<SetupError> = None;
        let mut state = SetupRunState::Running;
        let mut doctor: Option<DoctorReport> = None;
        let mut toolchain_report: Option<crate::toolchain::ToolchainReport> = None;
        let mut jobs = if options.jobs > 0 { options.jobs } else { 1 };

        let mut log = match open_log(&log_path) {
            Ok(log) => log,
            Err(error) => {
                let error = SetupError {
                    step: "doctor",
                    reason: SetupFailure::Io,
                    detail: error,
                    log_path: log_path.clone(),
                };
                return SetupRunReport {
                    steps,
                    overall,
                    state: SetupRunState::Failed,
                    error: Some(error),
                    log_path,
                    jobs,
                    doctor: None,
                    toolchain: None,
                };
            }
        };
        let _ = writeln!(
            log,
            "===== {} setup run: {} mode, translation={} =====",
            utc_iso8601(timestamp()),
            options.mode.as_str(),
            options.translation
        );
        let _ = writeln!(
            log,
            "repo={} install={} input={}",
            request.payload_root.display(),
            request.install_root.display(),
            describe_input(&request.input)
        );

        // One per-install prefix for Setup, prefill, pipeline and Play. The first real Proton/UMU
        // run initialises the registry; a legacy `<install>/prefix` is copied once and kept.
        //
        // The native ELF target has no Wine prefix. It must never create `compatdata/pfx`, so the
        // entire prefix branch is skipped and only the backend's own state root is created.
        if options.build_target == crate::runtime::BuildTarget::LinuxGnu {
            let state = crate::storage::StorageLayout::native_package(&request.install_root)
                .platform
                .platform_root;
            if let Err(error) = fs::create_dir_all(&state) {
                let _ = writeln!(
                    log,
                    "warning: could not create the native state root {}: {error}",
                    state.display()
                );
            } else {
                let _ = writeln!(log, "native state: {} (no Wine prefix)", state.display());
            }
        } else {
            let prefix = crate::backend::selection::prefix_path(
                &request.install_root,
                options.custom_prefix.as_deref(),
            );
            let compat = crate::backend::selection::compat_data_path(
                &request.install_root,
                options.custom_prefix.as_deref(),
            );
            let migration = crate::backend::selection::migrate_legacy_prefix(
                &request.install_root,
                options.custom_prefix.as_deref(),
            );
            match migration {
                Ok(outcome) => {
                    let _ = writeln!(
                        log,
                        "prefix: {} (compat {}) migration={outcome:?}",
                        prefix.display(),
                        compat.display()
                    );
                }
                Err(error) => {
                    let _ = writeln!(log, "warning: prefix migration failed: {error}");
                }
            }
            if let Err(error) =
                fs::create_dir_all(&prefix).and_then(|_| fs::create_dir_all(&compat))
            {
                let _ = writeln!(
                    log,
                    "warning: could not create the per-install prefix: {error}"
                );
            }
        }

        if !options.install_root_explicit {
            error = Some(SetupError {
                step: "doctor",
                reason: SetupFailure::ConsentRequired,
                detail: format!(
                    "Setup needs an explicitly chosen install root. Select a folder or set XC2_INSTALL_ROOT; the current directory ({}) is not selected automatically.",
                    request.install_root.display()
                ),
                log_path: log_path.clone(),
            });
            state = SetupRunState::Failed;
            let _ = writeln!(log, "refused: {}", error.as_ref().unwrap().detail);
            let _ = write_status(
                &request.install_root,
                state,
                "doctor",
                &steps,
                overall,
                &error.as_ref().unwrap().detail,
            );
            return SetupRunReport {
                steps,
                overall,
                state,
                error,
                log_path,
                jobs,
                doctor,
                toolchain: toolchain_report.clone(),
            };
        }

        let current_xb3_identity = if options.resume {
            xb3_current_identity(options)
        } else {
            None
        };
        let current_xb2_identity = if options.resume {
            xb2_current_identity(options)
        } else {
            None
        };
        let current_xb1_identity = if options.resume {
            xb1_current_identity(options)
        } else {
            None
        };
        let current_xcx_identity = if options.resume {
            xcx_current_identity(options)
        } else {
            None
        };
        let completed = if options.resume {
            resume_completed_steps(
                request,
                options.mode,
                options.translation,
                options.build_target,
                options.game,
                current_xb3_identity.as_ref(),
                current_xb2_identity.as_ref(),
                current_xb1_identity.as_ref(),
                current_xcx_identity.as_ref(),
            )
        } else {
            BTreeSet::new()
        };
        if !completed.is_empty() {
            let _ = writeln!(
                log,
                "resume: reusing completed steps {}",
                completed.iter().copied().collect::<Vec<_>>().join(", ")
            );
        }

        let mut effective = request.clone();
        for index in 0..steps.len() {
            let id = specs[index].id;
            if cancel.is_cancelled() {
                steps[index].state = StepRunState::Cancelled;
                steps[index].detail = "cancelled before the step started".into();
                error = Some(SetupError {
                    step: specs[index].id,
                    reason: SetupFailure::Interrupted,
                    detail: "the run was cancelled; completed steps stay reusable".into(),
                    log_path: log_path.clone(),
                });
                state = SetupRunState::Cancelled;
                let _ = write_status(
                    &request.install_root,
                    state,
                    specs[index].id,
                    &steps,
                    overall,
                    "cancelled before the step started",
                );
                break;
            }

            // A direct maintenance action asks for one step even when its cheap gate passes.
            // Everything before it is still revalidated and skipped when current.
            let forced = options.force.contains(&id);
            // The doctor always re-validates the native host (Zig can disappear between runs),
            // even on resume. Expensive steps are skipped only while their artifact is still
            // current: a preceding step in this same run may have invalidated it (a relink
            // rewrites the executable and therefore the pipeline-preparation signature).
            if id != "doctor" && !forced && completed.contains(id) {
                if completed_step_reusable(
                    request,
                    id,
                    options.build_target,
                    options.game,
                    current_xb3_identity.as_ref(),
                    current_xb2_identity.as_ref(),
                    current_xb1_identity.as_ref(),
                    current_xcx_identity.as_ref(),
                ) {
                    steps[index].state = StepRunState::Skipped;
                    steps[index].detail = "already complete; reused without running".into();
                    let _ = writeln!(log, "STEP: {id} skipped (up to date)");
                    let _ = run_manifest_update(
                        &request.install_root,
                        id,
                        "done",
                        &steps[index].detail,
                    );
                    if id == "link" {
                        // `completed` was filtered through `step_artifact_complete`, so the
                        // executable and the manifest `link` entry are verified. A reused link
                        // still owns the deferred M3 promotion; without it `pending_rebuild`
                        // would survive forever. The XB3 native `link` gate also proves the
                        // recorded lift still matches the current patched ExeFS, and the native
                        // Windows link gate proves the lift current, so both paths may reconcile a
                        // stale applied document.
                        match finalize_reused_link(
                            &request.install_root,
                            options.game,
                            options.build_target,
                        ) {
                            Ok(finalize) => {
                                let _ = writeln!(
                                    log,
                                    "link: reused verified link; m3_applied promoted={} pending_rebuild cleared={}",
                                    finalize.promoted, finalize.pending_cleared
                                );
                            }
                            Err(detail) => {
                                let failure = SetupError {
                                    step: "link",
                                    reason: SetupFailure::Io,
                                    detail,
                                    log_path: setup_log_path(&request.install_root),
                                };
                                steps[index].state = StepRunState::Failed;
                                steps[index].detail =
                                    format!("{}: {}", failure.reason, failure.detail);
                                let _ = writeln!(
                                    log,
                                    "STEP: link FAILED [{}] {}",
                                    failure.reason, failure.detail
                                );
                                let _ = write_status(
                                    &request.install_root,
                                    SetupRunState::Failed,
                                    "link",
                                    &steps,
                                    overall,
                                    &failure.detail,
                                );
                                state = SetupRunState::Failed;
                                error = Some(failure);
                                self.publish(state, &steps, overall, None, &log_path);
                                break;
                            }
                        }
                    }
                    overall.done += 1;
                    let _ = write_status(
                        &request.install_root,
                        state,
                        id,
                        &steps,
                        overall,
                        "resume skipped a completed step",
                    );
                    self.publish(state, &steps, overall, None, &log_path);
                    continue;
                }
                let reason = if id == "shaders" {
                    if options.build_target == crate::runtime::BuildTarget::WindowsNative {
                        crate::setup::native_windows::shader_readiness(
                            &request.install_root,
                            options.game,
                        )
                        .to_string()
                    } else {
                        crate::setup::archive_shaders::native_shaders_ready(
                            options.game,
                            &request.install_root,
                        )
                        .to_string()
                    }
                } else if options.build_target == crate::runtime::BuildTarget::WindowsNative {
                    crate::setup::native_windows::package_stale_detail(
                        &request.install_root,
                        options.game,
                    )
                    .unwrap_or_else(|| "its artifact is no longer current".to_string())
                } else {
                    "its artifact is no longer current".to_string()
                };
                let _ = writeln!(
                    log,
                    "resume: {id} was complete when the run started but is no longer current ({reason}); running it"
                );
            }

            if forced {
                let _ = writeln!(
                    log,
                    "maintenance: running {id} because the direct action asked for it; valid earlier steps are still reused"
                );
            }

            steps[index].state = StepRunState::Running;
            steps[index].detail.clear();
            let _ = writeln!(log, "\n--- step {id}: {} ---", steps[index].title);
            let _ = write_status(&request.install_root, state, id, &steps, overall, "running");
            self.publish(state, &steps, overall, None, &log_path);

            let result = if id == "bootstrap" {
                match self.run_bootstrap(
                    &effective, options, cancel, &mut log, &steps, overall, &log_path,
                ) {
                    Ok(layout) => {
                        effective.payload_root = layout.payload_root.clone();
                        Ok(format!(
                            "upstream payload ready at {}",
                            layout.payload_root.display()
                        ))
                    }
                    Err(failure) => Err(failure),
                }
            } else if id == "doctor" {
                if options.build_target == crate::runtime::BuildTarget::WindowsNative {
                    self.run_native_windows_doctor(&effective, options, cancel, &mut log)
                        .map(|resolved| {
                            // The managed app tree is this target's payload root: the managed
                            // Python, the staged patch tool and the lift driver live there.
                            effective.payload_root = effective
                                .install_root
                                .join(crate::setup::native_windows::WINDOWS_APP_REL);
                            effective.python = resolved.python.clone();
                            effective.jobs = resolved.jobs;
                            jobs = resolved.jobs;
                            doctor = Some(resolved.doctor.clone());
                            toolchain_report = Some(resolved.toolchain.clone());
                            doctor
                                .as_ref()
                                .map(|report| report.warnings.join("; "))
                                .unwrap_or_default()
                        })
                } else {
                    self.run_doctor(&effective, options, cancel, &mut log, &mut tracker)
                        .map(|resolved| {
                            effective.python = resolved.python.clone();
                            effective.jobs = resolved.jobs;
                            jobs = resolved.jobs;
                            doctor = Some(resolved.doctor.clone());
                            toolchain_report = Some(resolved.toolchain.clone());
                            doctor
                                .as_ref()
                                .map(|report| report.warnings.join("; "))
                                .unwrap_or_default()
                        })
                }
            } else if id == "translation" {
                self.run_translation(&effective, options, cancel, &mut log)
            } else if options.build_target == crate::runtime::BuildTarget::WindowsNative
                && matches!(id, "ingest" | "lift" | "link" | "shaders" | "done")
            {
                // The launcher-hosted engine owns this target's whole pipeline. The pinned XC2
                // engine and the Linux build scripts cannot produce its artifacts.
                self.run_native_windows_step(
                    id,
                    &effective,
                    options,
                    cancel,
                    &mut log,
                    &mut tracker,
                    &mut steps,
                    index,
                    overall,
                    &log_path,
                )
            } else if id == "ingest" && options.game == crate::game::GameKind::Xc3 {
                // XB3's ingest is profile-driven (`bf3.ard`, `nup_dump/exefs`); the pinned XC2
                // engine's `step_ingest` is hard-coded to `bf2.ard` and must not run here.
                self.run_native_xb3_ingest(&effective, cancel, &mut log)
            } else if id == "done" && options.game == crate::game::GameKind::Xc3 {
                // XB3 has no Windows `launch.env`: the boot environment comes from the planner.
                self.run_native_xb3_done(&effective, cancel, &mut log)
            } else if options.game == crate::game::GameKind::Xc1
                && matches!(id, "ingest" | "lift" | "done")
            {
                // XB1 has its own ingest check, ExeFS staging and finalisation: the pinned XC2
                // engine knows `bf2.ard`, the XC2 lifter and a Windows `launch.env`, none of which
                // is valid evidence for Xenoblade 1 Definitive Edition. `link` and `shaders` fall
                // through to the shared native steps, which take the XB1 branch themselves.
                self.run_native_xb1_step(id, &effective, cancel, &mut log, &mut tracker)
            } else if options.game == crate::game::GameKind::Xcx
                && matches!(id, "ingest" | "lift" | "done")
            {
                // XBX has its own ingest check, ExeFS staging and finalisation: the pinned XC2
                // engine knows `bf2.ard`, the XC2 lifter and a Windows `launch.env`, none of which
                // is valid evidence for Xenoblade X. `link` and `shaders` fall
                // through to the shared native steps, which take the XBX branch themselves.
                self.run_native_xcx_step(id, &effective, cancel, &mut log, &mut tracker)
            } else if id == "link" {
                self.run_link(&effective, options, cancel, &mut log, &mut tracker)
            } else if id == "shaders"
                && options.build_target == crate::runtime::BuildTarget::LinuxGnu
            {
                self.run_native_shaders(&effective, options, cancel, &mut log, &mut tracker)
            } else if id == "lift"
                && options.build_target == crate::runtime::BuildTarget::LinuxGnu
                && options.game == crate::game::GameKind::Xc3
            {
                // The XB3 lift is not the upstream XC2 engine step: `build_native_boot.sh` lifts
                // the seven modules with the installed lifter before it compiles and links, so the
                // `link` step owns it. This row runs nothing: the final gate still requires every
                // `module_<module>.cpp` before Setup may report Complete.
                Ok(
                    "the XB3 lift runs inside the native link step (build_native_boot.sh stage 0c)"
                        .into(),
                )
            } else {
                self.run_upstream_step(
                    id,
                    &effective,
                    options,
                    jobs,
                    cancel,
                    &mut log,
                    &mut tracker,
                )
            };

            let (step_progress, checkpoints) = tracker.for_step(id);
            match result {
                Ok(detail) => {
                    steps[index].state = if detail.starts_with("already") {
                        StepRunState::Skipped
                    } else {
                        StepRunState::Done
                    };
                    steps[index].progress = step_progress;
                    steps[index].checkpoints = checkpoints;
                    steps[index].detail = detail.clone();
                    overall.done += 1;
                    let _ = writeln!(log, "STEP: {id} done {detail}");
                    let _ = run_manifest_update(
                        &request.install_root,
                        id,
                        "done",
                        &steps[index].detail,
                    );
                    let _ = write_status(
                        &request.install_root,
                        state,
                        id,
                        &steps,
                        overall,
                        &steps[index].detail,
                    );
                    self.publish(state, &steps, overall, None, &log_path);
                }
                Err(failure) => {
                    steps[index].state = if failure.reason == SetupFailure::Interrupted {
                        StepRunState::Cancelled
                    } else {
                        StepRunState::Failed
                    };
                    steps[index].progress = step_progress;
                    steps[index].checkpoints = checkpoints;
                    steps[index].detail = format!("{}: {}", failure.reason, failure.detail);
                    let _ = writeln!(
                        log,
                        "STEP: {id} FAILED [{}] {}",
                        failure.reason, failure.detail
                    );
                    let _ = run_manifest_update(
                        &request.install_root,
                        id,
                        "failed",
                        &steps[index].detail,
                    );
                    let failure_state = if failure.reason == SetupFailure::Interrupted {
                        SetupRunState::Cancelled
                    } else {
                        SetupRunState::Failed
                    };
                    let _ = write_status(
                        &request.install_root,
                        failure_state,
                        id,
                        &steps,
                        overall,
                        &steps[index].detail,
                    );
                    let snapshot_error = failure.to_string();
                    state = failure_state;
                    error = Some(failure);
                    self.publish(state, &steps, overall, Some(snapshot_error), &log_path);
                    break;
                }
            }
        }

        if state == SetupRunState::Running {
            if let Some((step, reason, detail)) = missing_mandatory_artifact(request, options) {
                // A child exiting 0 or a status row saying "done" does not prove completion. Do not
                // report a complete Setup (and therefore Play) when a mandatory artifact is absent.
                state = SetupRunState::Failed;
                if let Some(run) = steps.iter_mut().find(|run| run.id == step) {
                    run.state = StepRunState::Failed;
                    run.detail = detail.clone();
                }
                let _ = writeln!(log, "STEP: {step} FAILED [{reason}] {detail}");
                let _ = write_status(&request.install_root, state, step, &steps, overall, &detail);
                error = Some(SetupError {
                    step,
                    reason,
                    detail,
                    log_path: log_path.clone(),
                });
            } else {
                state = SetupRunState::Complete;
                overall.done = total;
                let _ = write_status(
                    &request.install_root,
                    state,
                    "done",
                    &steps,
                    overall,
                    "setup complete",
                );
                let _ = writeln!(log, "===== setup complete =====");
            }
        }
        let _ = log.flush();
        let report = SetupRunReport {
            steps,
            overall,
            state,
            error,
            log_path,
            jobs,
            doctor,
            toolchain: toolchain_report,
        };
        self.publish(
            report.state,
            &report.steps,
            report.overall,
            report.error.as_ref().map(|e| e.to_string()),
            &report.log_path,
        );
        report
    }

    fn publish(
        &self,
        state: SetupRunState,
        steps: &[StepRun],
        overall: StepProgress,
        error: Option<String>,
        log_path: &Path,
    ) {
        if let Some(observer) = self.observer {
            observer.publish(SetupSnapshot {
                state,
                steps: steps.to_vec(),
                overall,
                log_tail: read_log_tail(log_path, 40),
                error,
            });
        }
    }

    /// Ensure `<install>/app` exists before the doctor runs. A complete payload is used as-is;
    /// a missing one is downloaded/verified/extracted by the bootstrap service. Errors keep their
    /// specific reason (`MissingUpstreamPackage`, `BootstrapFailed`, `InvalidLayout`) instead of
    /// being reported as a generic doctor rejection.
    #[allow(clippy::too_many_arguments)]
    fn run_bootstrap(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        steps: &[StepRun],
        overall: StepProgress,
        log_path: &Path,
    ) -> Result<InstallLayout, SetupError> {
        let fail = |reason: SetupFailure, detail: String| SetupError {
            step: "bootstrap",
            reason,
            detail,
            log_path: log_path.to_path_buf(),
        };
        if cancel.is_cancelled() {
            return Err(fail(
                SetupFailure::Interrupted,
                "cancelled before the upstream payload check".into(),
            ));
        }

        let source = options.bootstrap.clone();
        if matches!(source, BootstrapSource::None) {
            let layout = InstallLayout::resolve(&request.install_root);
            let identity = install_payload_identity(&request.install_root, options.mode);
            if identity.is_usable() {
                let _ = writeln!(
                    log,
                    "bootstrap: reusing the payload at {} ({})",
                    layout.payload_root.display(),
                    identity.describe()
                );
                return Ok(layout);
            }
            return Err(fail(
                SetupFailure::MissingUpstreamPackage,
                format!(
                    "{} has no runnable upstream payload ({}); choose the official package download or an archive",
                    layout.app_root.display(),
                    identity.describe()
                ),
            ));
        }

        let _ = writeln!(
            log,
            "bootstrap: {} -> {}",
            match &source {
                BootstrapSource::Official => {
                    format!("official v{BOOTSTRAP_VERSION} package")
                }
                BootstrapSource::Archive { path, .. } => path.display().to_string(),
                BootstrapSource::None => "none".into(),
            },
            request.install_root.join("app").display()
        );
        let bridge = BootstrapBridge {
            observer: self.observer,
            steps: steps.to_vec(),
            overall,
            log_path: log_path.to_path_buf(),
        };
        let bootstrap_options = BootstrapOptions {
            source: source.clone(),
            expected_sha256: options.bootstrap_expected_sha256.clone(),
            // Normal Setup migrates a supported older or unknown payload to the pinned release.
            migrate: true,
        };
        let layout = bootstrap_payload(
            &request.install_root,
            &bootstrap_options,
            cancel,
            Some(&bridge),
            self.bootstrap_http,
        )
        .map_err(|error| fail(error.failure(), error.to_string()))?;
        let identity = layout.identity();
        let acceptable = identity.is_usable()
            && (!matches!(source, BootstrapSource::Official) || identity.is_current());
        if !acceptable {
            return Err(fail(
                SetupFailure::InvalidLayout,
                format!(
                    "bootstrap completed but {} is not an acceptable payload: {}",
                    layout.payload_root.display(),
                    identity.describe()
                ),
            ));
        }
        let _ = writeln!(
            log,
            "bootstrap: payload ready at {} ({})",
            layout.payload_root.display(),
            identity.describe()
        );
        Ok(layout)
    }

    /// Build the launcher-hosted native Windows engine for this run.
    fn windows_engine<'a>(
        &'a self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        step: &'static str,
    ) -> Result<crate::setup::native_windows::NativeWindowsSetup<'a>, SetupError> {
        let fail = |detail: String| SetupError {
            step,
            reason: SetupFailure::ManifestMismatch,
            detail,
            log_path: setup_log_path(&request.install_root),
        };
        let package_root = crate::setup::native_windows::locate_package_root().map_err(fail)?;
        let manifest =
            crate::setup::native_windows::read_package_manifest(&package_root).map_err(fail)?;
        let explicit = if options.jobs > 0 {
            options.jobs
        } else if request.jobs > 0 {
            request.jobs
        } else {
            0
        };
        let plan = crate::setup::native_windows::resolve_host_compile_jobs(
            explicit,
            options.memory_limit_gb,
        );
        Ok(crate::setup::native_windows::NativeWindowsSetup {
            runner: self.runner,
            paths: crate::setup::native_windows::WindowsSetupPaths::new(
                &request.install_root,
                &package_root,
            ),
            package: manifest,
            game: options.game,
            jobs: plan.jobs,
            jobs_reason: plan.reason,
        })
    }

    /// Native Windows doctor: provision and prove the managed Python payload and the pinned Zig
    /// toolchain, then prove the runtime surface the link resolves against.
    fn run_native_windows_doctor(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<Resolved, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                "doctor",
                &request.install_root,
                "cancelled before the native Windows doctor",
            ));
        }
        let engine = self.windows_engine(request, options, "doctor")?;
        let summary = engine.doctor(cancel, log).map_err(|detail| SetupError {
            step: "doctor",
            reason: SetupFailure::PythonPayloadInvalid,
            detail,
            log_path: setup_log_path(&request.install_root),
        })?;
        let python = engine
            .paths
            .app()
            .join("tools")
            .join("python")
            .join("python.exe");
        let jobs = engine.jobs;
        let report = DoctorReport {
            ok: true,
            checks: vec![DoctorCheck {
                id: "native_windows",
                title: "Native Windows toolchain",
                ok: true,
                warning: false,
                detail: summary.clone(),
            }],
            reason: None,
            jobs,
            warnings: Vec::new(),
            python: Some(python.clone()),
            zig: None,
            free_data_bytes: None,
            free_cache_bytes: None,
        };
        let _ = writeln!(log, "doctor [ok] Native Windows toolchain: {summary}");
        Ok(Resolved {
            python,
            jobs,
            doctor: report,
            toolchain: crate::toolchain::ToolchainReport {
                root: engine.paths.tools(),
                host_is_linux: false,
                tools: Vec::new(),
            },
        })
    }

    /// Run one pipeline step through the launcher-hosted native Windows engine.
    #[allow(clippy::too_many_arguments)]
    fn run_native_windows_step(
        &self,
        id: &'static str,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
        steps: &mut [StepRun],
        index: usize,
        overall: StepProgress,
        log_path: &Path,
    ) -> Result<String, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                id,
                &request.install_root,
                "cancelled before the native Windows step",
            ));
        }
        let reason = match id {
            "ingest" => SetupFailure::DumpInvalid,
            "lift" => SetupFailure::IncompleteLift,
            "link" => SetupFailure::ManifestMismatch,
            "shaders" => SetupFailure::ProcessFailed,
            _ => SetupFailure::Io,
        };
        let engine = self.windows_engine(request, options, id)?;
        let outcome = match id {
            "ingest" => engine.ingest(&request.input, cancel, log),
            "lift" => engine.lift(cancel, log),
            "link" => {
                let mut on_progress = |line: &str| {
                    tracker.ingest(line);
                    let (step_progress, checkpoints) = tracker.for_step(id);
                    let Some(progress) = step_progress else {
                        return;
                    };
                    if steps[index].progress == Some(progress)
                        && steps[index].checkpoints == checkpoints
                    {
                        return;
                    }
                    steps[index].progress = Some(progress);
                    steps[index].checkpoints = checkpoints;
                    if let Some(message) = progress_message(line) {
                        steps[index].detail = message;
                    }
                    self.publish(SetupRunState::Running, steps, overall, None, log_path);
                };
                engine
                    .link_with_progress(cancel, log, Some(&mut on_progress))
                    .map(|linked| {
                        format!(
                            "{} is linked against the {} runtime surface ({} exports); {}",
                            linked.executable.display(),
                            crate::setup::native_windows::title_prefix(options.game),
                            linked.exports.len(),
                            &linked.artifact_sha256[..12]
                        )
                    })
            }
            "shaders" => engine.shaders(cancel, log),
            "done" => engine.done(cancel, log),
            other => Err(format!("the native Windows engine has no {other} step")),
        };
        let result = outcome.map_err(|detail| {
            native_windows_step_error(
                id,
                &request.install_root,
                reason,
                cancel.is_cancelled(),
                detail,
            )
        });
        finish_native_windows_step(id, &request.install_root, result, log)
    }

    fn run_doctor(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<Resolved, SetupError> {
        let data_dir = options
            .data_dir
            .clone()
            .unwrap_or_else(|| xdg_dir("XDG_DATA_HOME", &[".local", "share"]));
        let cache_dir = options
            .cache_dir
            .clone()
            .unwrap_or_else(|| xdg_dir("XDG_CACHE_HOME", &[".cache"]));
        let mut inputs = DoctorInputs::new(&request.install_root, &request.input);
        inputs.host_is_linux = self.native.host_is_linux;
        inputs.build_target = options.build_target;
        inputs.game = options.game;
        let env_python = std::env::var_os("XC2_PYTHON")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let managed_payload_root = if venv_for(options.mode, options.managed_venv) {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf));
            managed_payload_roots(
                options.managed_python_payload.as_deref(),
                exe_dir.as_deref(),
            )
            .into_iter()
            .next()
        } else {
            None
        };
        let request_is_payload = managed_payload_root.as_ref().is_some_and(|root| {
            let payload_python = managed_payload_python_path(root);
            request.python == payload_python
                || (fs::canonicalize(&payload_python).ok()
                    == fs::canonicalize(&request.python).ok())
        });
        let configured_python = env_python.clone().or_else(|| {
            (!request.python.as_os_str().is_empty() && !request_is_payload)
                .then(|| request.python.clone())
        });
        let fallback_python: Option<PathBuf> =
            if configured_python.is_none() && venv_for(options.mode, options.managed_venv) {
                let payload_python = managed_payload_root
                    .as_ref()
                    .map(|root| managed_payload_python_path(root))
                    .filter(|path| path.is_file() && super::native_link::is_elf(path));
                payload_python.or_else(|| {
                    let venv_python = VenvLayout::for_install(&request.install_root).python;
                    (venv_python.is_file() && super::native_link::is_elf(&venv_python))
                        .then_some(venv_python)
                })
            } else {
                None
            };
        inputs.python = configured_python.as_deref();
        inputs.search_python = configured_python.is_none();
        inputs.fallback_python = fallback_python.as_deref();
        inputs.python_required = true;
        inputs.zig = self.native.zig.as_deref();
        inputs.search_zig = self.native.search_path;
        inputs.aoc_dir = request.aoc_dir.as_deref();
        inputs.data_dir = data_dir.as_path();
        inputs.cache_dir = cache_dir.as_path();
        inputs.free_data_override = options.free_data_bytes_override;
        inputs.free_cache_override = options.free_cache_bytes_override;
        inputs.available_memory_override = options.available_memory_override;
        inputs.jobs_override = options.jobs;
        inputs.min_free_bytes = options.min_free_bytes;
        inputs.memory_limit_gb = options.memory_limit_gb;

        let mut report = evaluate_doctor(&inputs);
        for check in &report.checks {
            let mark = if !check.ok {
                "FAIL"
            } else if check.warning {
                "warn"
            } else {
                "ok"
            };
            let _ = writeln!(log, "doctor [{mark}] {}: {}", check.title, check.detail);
        }
        for warning in &report.warnings {
            let _ = writeln!(log, "doctor warning: {warning}");
        }
        if !report.ok {
            let reason = report.reason.unwrap_or(SetupFailure::ProcessFailed);
            let detail = report
                .checks
                .iter()
                .find(|check| !check.ok)
                .map(|check| check.detail.clone())
                .unwrap_or_else(|| "the native doctor rejected this machine".into());
            return Err(SetupError {
                step: "doctor",
                reason,
                detail,
                log_path: setup_log_path(&request.install_root),
            });
        }
        let selected_host_python = configured_python
            .clone()
            .or_else(|| find_native_python(None, true));
        let python = if venv_for(options.mode, options.managed_venv) {
            if cancel.is_cancelled() {
                return Err(interrupted(
                    "doctor",
                    &request.install_root,
                    "cancelled before the managed Python environment",
                ));
            }
            let explicit_python = env_python.is_some();
            let venv = ensure_venv(
                self.runner,
                &VenvOptions {
                    install_root: &request.install_root,
                    payload_root: &request.payload_root,
                    host_python: selected_host_python.as_deref(),
                    allow_provision: true,
                    alternatives: None,
                    allow_alternatives: !explicit_python,
                    use_payload: !explicit_python,
                    managed_payload: managed_payload_root.as_deref(),
                    managed_payload_digest: None,
                    explicit_override: explicit_python,
                },
                cancel,
                log,
            )
            .map_err(|error| SetupError {
                step: "doctor",
                reason: venv_failure(&error),
                detail: error.to_string(),
                log_path: setup_log_path(&request.install_root),
            })?;
            let detail = match (venv.source, venv.reused) {
                (VenvSource::Payload, _) => format!(
                    "using the verified upstream payload Python at {} (CPython {}; capstone/lz4/zstandard/nxrecomp importable; offline, no venv or pip)",
                    venv.layout.python.display(),
                    venv.python_version
                ),
                (VenvSource::ManagedPayload, _) => format!(
                    "using the verified managed Python payload at {} (CPython {}; capstone/lz4/zstandard/nxrecomp importable; offline, no venv or pip)",
                    venv.layout.python.display(),
                    venv.python_version
                ),
                (VenvSource::Venv, true) => format!(
                    "reusing the managed venv at {} (capstone/lz4/zstandard/nxrecomp importable)",
                    venv.layout.python.display()
                ),
                (VenvSource::Venv, false) => format!(
                    "provisioned the managed venv at {} with CPython {} from {} and the pinned packages {} (nxrecomp from the payload)",
                    venv.layout.python.display(),
                    venv.python_version,
                    venv.host_python.display(),
                    venv.packages.join(", ")
                ),
            };
            let _ = writeln!(log, "doctor [ok] Managed Python environment: {detail}");
            report.checks.push(DoctorCheck {
                id: "python-venv",
                title: "Managed Python environment",
                ok: true,
                warning: false,
                detail,
            });
            report.python = Some(venv.layout.python.clone());
            venv.layout.python
        } else {
            match report.python.clone() {
                Some(path) => path,
                None => {
                    return Err(SetupError {
                        step: "doctor",
                        reason: SetupFailure::PythonMissing,
                        detail: "no native Python was resolved after the doctor passed".into(),
                        log_path: setup_log_path(&request.install_root),
                    })
                }
            }
        };

        // One toolchain status surface, shared by the doctor report, the GUI and the
        // shaders step. Detection is read-only; the only write is the explicit-Proton wrapper
        // when the player selected that fallback (same contract as the venv/adapter below).
        let toolchain_layout = crate::toolchain::ToolchainLayout::resolve(
            options.tools_root.clone(),
            Some(data_dir.clone()),
            std::env::var_os("HOME").map(PathBuf::from),
        );
        // Provision the pinned harness from the bundled release bundle only when this run
        // actually requires it. Detection stays read-only for status queries and hermetic tests.
        if options.require_shader_harness
            && options.shader_harness.is_none()
            && !crate::setup::installed_harness_path(&request.install_root).is_file()
        {
            match crate::toolchain::ensure_harness(&toolchain_layout) {
                Ok(path) => {
                    let _ = writeln!(log, "shader harness ready: {}", path.display());
                }
                Err(error) => {
                    let _ = writeln!(log, "shader harness not provisioned: {error}");
                }
            }
        }
        let windows_harness = request
            .payload_root
            .join("tools")
            .join("spirv_harness")
            .join("spirv_harness.exe");
        let shader_inputs = crate::setup::shader::ShaderHarnessInputs {
            install_root: &request.install_root,
            tools_root: Some(&toolchain_layout.root),
            explicit_native: options.shader_harness.as_deref(),
            windows_exe: windows_harness
                .is_file()
                .then_some(windows_harness.as_path()),
            umu_run: options.umu_run.as_deref(),
            proton_path: options.proton_path.as_deref(),
            custom_prefix: options.custom_prefix.as_deref(),
            allow_managed_proton: options.allow_proton_shader_fallback,
        };
        let shader_resolution = crate::setup::shader::resolve(&shader_inputs);
        let native_harness = match &shader_resolution {
            Ok(resolved) if resolved.backend == crate::setup::shader::ShaderBackend::Native => {
                Some(resolved.executable.as_path())
            }
            _ => None,
        };
        let mut toolchain_inputs = ToolchainInputs::new(&toolchain_layout);
        toolchain_inputs.host_is_linux = self.native.host_is_linux;
        toolchain_inputs.python = (!python.as_os_str().is_empty()).then_some(python.as_path());
        toolchain_inputs.zig = self.native.zig.as_deref();
        toolchain_inputs.search_zig_path = self.native.search_path;
        toolchain_inputs.harness = native_harness;
        toolchain_inputs.umu_run = options.umu_run.as_deref();
        toolchain_inputs.proton = options.proton_path.as_deref();
        let toolchain = detect_toolchain(&toolchain_inputs);
        let _ = writeln!(log, "doctor toolchain: {}", toolchain.summary());

        let prefill_runner =
            if let Some(proton) = options.proton_path.as_deref().filter(|path| path.is_dir()) {
                let umu = options
                    .umu_run
                    .clone()
                    .filter(|path| path.is_file())
                    .or_else(|| crate::toolchain::find_on_path(&["umu-run"]));
                match umu {
                    Some(umu) => crate::setup::shader::write_proton_runner(
                        &request.install_root,
                        &umu,
                        proton,
                        options.custom_prefix.as_deref(),
                    )
                    .ok(),
                    None => None,
                }
            } else {
                None
            };
        let shader_preflight =
            crate::setup::shader::preflight(&shader_resolution, prefill_runner.as_deref());
        report.checks.push(DoctorCheck {
            id: "shader-harness",
            title: "Shader harness",
            ok: shader_preflight.shader_ok,
            warning: !shader_preflight.shader_ok && !options.require_shader_harness,
            detail: shader_preflight.detail.clone(),
        });
        if !shader_preflight.shader_ok && options.require_shader_harness && report.reason.is_none()
        {
            report.ok = false;
            report.reason = Some(SetupFailure::ShaderHarness);
        }
        // The native ELF runs the same headless prefill directly; it never needs UMU/GE-Proton.
        // The check must not tell a native-only player that a Proton runner is required.
        let native_target = options.build_target == crate::runtime::BuildTarget::LinuxGnu;
        report.checks.push(DoctorCheck {
            id: "shader-prefill",
            title: "Headless shader prefill",
            ok: native_target || shader_preflight.prefill_ok,
            warning: !native_target && !shader_preflight.prefill_ok,
            detail: if native_target {
                "the native ELF runs the headless prefill directly; no Proton/UMU runner is involved".into()
            } else if shader_preflight.prefill_ok {
                "xc2_boot.exe runs headless through the explicit Proton runner".into()
            } else {
                "no explicit Proton runner (UMU + GE-Proton); the archive translation can run, but the required 5 runtime-generated blocks cannot be named (upstream `prefilled` gate)".into()
            },
        });

        if options.mode == SetupMode::Package && options.game != crate::game::GameKind::Xc1 {
            let base = base_script_path(&request.payload_root, options.mode);
            if base.is_file() {
                if cancel.is_cancelled() {
                    return Err(interrupted(
                        "doctor",
                        &request.install_root,
                        "cancelled before the native adapter was prepared",
                    ));
                }
                prepare_adapter(&base, &request.install_root).map_err(|error| {
                    let reason = match error {
                        AdapterError::AdapterIncompatible { .. } | AdapterError::Diff(_) => {
                            SetupFailure::ManifestMismatch
                        }
                        AdapterError::Unavailable(_) => SetupFailure::MissingZig,
                        _ => SetupFailure::Adapter,
                    };
                    SetupError {
                        step: "doctor",
                        reason,
                        detail: error.to_string(),
                        log_path: setup_log_path(&request.install_root),
                    }
                })?;
                let _ = writeln!(
                    log,
                    "adapter: prepared the pinned native engine copy (linux link + Python resolution); every upstream step runs it"
                );
            }
        }

        if options.run_upstream_doctor && options.game != crate::game::GameKind::Xc1 {
            if cancel.is_cancelled() {
                return Err(interrupted(
                    "doctor",
                    &request.install_root,
                    "cancelled before the upstream doctor",
                ));
            }
            let mut request = request.clone();
            request.python = python.clone();
            let skip = skip_list("doctor", options.mode);
            let output = self.invoke_upstream(
                "doctor",
                &request,
                options.mode,
                &skip,
                &[],
                cancel,
                log,
                tracker,
            )?;
            if output.status != 0 {
                return Err(process_error(
                    "doctor",
                    &request.install_root,
                    &output,
                    SetupFailure::ProcessFailed,
                    "the upstream doctor rejected the payload",
                ));
            }
        }
        Ok(Resolved {
            python,
            jobs: report.jobs,
            doctor: report,
            toolchain,
        })
    }

    fn run_translation(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<String, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                "translation",
                &request.install_root,
                "cancelled before the translation stage",
            ));
        }
        let hook = self.translation.ok_or_else(|| SetupError {
            step: "translation",
            reason: SetupFailure::TranslationUnavailable,
            detail:
                "a translation was selected but no UnburgerProvider hook was supplied; the stage cannot be skipped silently"
                    .into(),
            log_path: setup_log_path(&request.install_root),
        })?;
        if options.resume && hook.is_prepared(request) {
            if matches!(
                options.game,
                crate::game::GameKind::Xc1 | crate::game::GameKind::Xcx
            ) {
                let _ = writeln!(
                    log,
                    "translation: the {} RomFS override and IPS are already staged; prepare_before_lift not repeated",
                    options.game.label()
                );
                return Ok("already staged (mods/UNBURGER is complete)".into());
            }
            let _ = writeln!(
                log,
                "translation: patched ExeFS is already recorded; prepare_before_lift not repeated"
            );
            return Ok("already prepared (m3_state.json is present)".into());
        }
        let _ = writeln!(
            log,
            "translation: {} before lift via the selected provider",
            if options.game == crate::game::GameKind::Xc1 {
                "staging the UNBURGER RomFS override and IPS"
            } else {
                "applying the UNBURGER IPS"
            }
        );
        hook.prepare_before_lift(request, log)
            .map_err(|detail| SetupError {
                step: "translation",
                reason: SetupFailure::ProcessFailed,
                detail,
                log_path: setup_log_path(&request.install_root),
            })?;
        // XB1 and XBX providers stage the IPS under `mods/`; the lift step applies it to
        // `build/exefs-patched`. The provider payload is the evidence that the translation step
        // did real work; `m3_state.json` does not exist until that lift staging step runs.
        if matches!(
            options.game,
            crate::game::GameKind::Xc1 | crate::game::GameKind::Xcx
        ) {
            let payload = request.install_root.join("mods").join("UNBURGER");
            if !staged_translation_payload_complete(&request.install_root) {
                return Err(SetupError {
                    step: "translation",
                    reason: SetupFailure::ProcessFailed,
                    detail: format!(
                        "the {} provider returned success but {} has no bdat RomFS override and IPS",
                        options.game.label(),
                        payload.display()
                    ),
                    log_path: setup_log_path(&request.install_root),
                });
            }
            return Ok(format!(
                "staged the {} RomFS override and IPS in mods/UNBURGER",
                options.game.label()
            ));
        }
        let patched = request
            .install_root
            .join("build")
            .join("exefs-patched")
            .join("m3_state.json");
        if !patched.is_file() {
            return Err(SetupError {
                step: "translation",
                reason: SetupFailure::ProcessFailed,
                detail: format!(
                    "prepare_before_lift returned success but {} does not exist",
                    patched.display()
                ),
                log_path: setup_log_path(&request.install_root),
            });
        }
        Ok("UNBURGER IPS applied to build/exefs-patched before lift".into())
    }

    fn run_link(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        if options.build_target == crate::runtime::BuildTarget::LinuxGnu {
            return self.run_native_elf_link(request, options, cancel, log, tracker);
        }
        // The native link is never started on a partial lift. Check the exact artifact the adapter
        // itself consumes (`build/lift/<module>/module_<module>.cpp` + non-empty manifest `lift`)
        // before probing Zig, preparing the adapter or touching the runner.
        if !lift_is_reusable(&request.install_root) {
            let detail = "the lift stage is incomplete: build/lift/<module>/module_<module>.cpp or the install-manifest.json `lift` entry is missing; run the lift step before linking (the native link is never started without a reusable lift)";
            let _ = writeln!(log, "link not run: {detail}");
            return Err(SetupError {
                step: "link",
                reason: SetupFailure::IncompleteLift,
                detail: detail.into(),
                log_path: setup_log_path(&request.install_root),
            });
        }
        let probe = NativeLinkProbe {
            host_is_linux: self.native.host_is_linux,
            zig: self.native.zig.as_deref(),
            search_path: self.native.search_path,
            install_root: &request.install_root,
        };
        let capability = probe_native_link(&probe);
        if !capability.available {
            let reason = match capability.reason {
                Some(super::native_link::NativeLinkReason::UnsupportedHost) => {
                    SetupFailure::UnsupportedHost
                }
                Some(super::native_link::NativeLinkReason::MissingZig) => SetupFailure::MissingZig,
                Some(super::native_link::NativeLinkReason::NotElf) => SetupFailure::NotElf,
                Some(super::native_link::NativeLinkReason::IncompleteLift) => {
                    SetupFailure::IncompleteLift
                }
                Some(super::native_link::NativeLinkReason::ManifestMismatch) => {
                    SetupFailure::ManifestMismatch
                }
                None => SetupFailure::Adapter,
            };
            let _ = writeln!(
                log,
                "link not run: {} (no Windows-Zig-under-Proton fallback is attempted)",
                capability.detail
            );
            return Err(SetupError {
                step: "link",
                reason,
                detail: capability.detail,
                log_path: setup_log_path(&request.install_root),
            });
        }
        if cancel.is_cancelled() {
            return Err(interrupted(
                "link",
                &request.install_root,
                "cancelled before the native link",
            ));
        }
        let base = base_script_path(&request.payload_root, options.mode);
        prepare_adapter(&base, &request.install_root).map_err(|error| {
            let reason = match error {
                AdapterError::AdapterIncompatible { .. } | AdapterError::Diff(_) => {
                    SetupFailure::ManifestMismatch
                }
                AdapterError::Unavailable(_) => SetupFailure::MissingZig,
                _ => SetupFailure::Adapter,
            };
            SetupError {
                step: "link",
                reason,
                detail: error.to_string(),
                log_path: setup_log_path(&request.install_root),
            }
        })?;
        let command = link_command(&self.native, request).map_err(|detail| SetupError {
            step: "link",
            reason: SetupFailure::MissingZig,
            detail,
            log_path: setup_log_path(&request.install_root),
        })?;
        let output = self.run_command("link", &command, cancel, log, tracker)?;
        if output.status != 0 {
            return Err(process_error(
                "link",
                &request.install_root,
                &output,
                SetupFailure::ProcessFailed,
                "the native link failed; see the log",
            ));
        }
        let plan = super::native_link::LinkOutputPlan::for_install(&request.install_root);
        // The adapter already committed the verified executable. Verify the final state, not the
        // temporary file: an import that left only xc2_boot.native-tmp.exe is not a completed link.
        if !plan.final_executable.is_file() {
            return Err(SetupError {
                step: "link",
                reason: SetupFailure::ManifestMismatch,
                detail: format!(
                    "the link exited 0 but {} is missing; the temporary executable was not committed",
                    plan.final_executable.display()
                ),
                log_path: setup_log_path(&request.install_root),
            });
        }
        if !manifest_entry_non_empty(&request.install_root, "link") {
            return Err(SetupError {
                step: "link",
                reason: SetupFailure::ManifestMismatch,
                detail: "the link exited 0 but install-manifest.json has no non-empty link entry"
                    .into(),
                log_path: setup_log_path(&request.install_root),
            });
        }
        // Only after the executable and the manifest `link` entry are both verified: promote the
        // staged M3 state and clear `[mods] pending_rebuild`. The adapter's seed path returns
        // before upstream `finalize_m3_state`, so this is launcher-owned.
        // A fresh native link just recomputed the lift and matched it to the recorded manifest
        // entry, so the executable is proven to be built from the current patched ExeFS: a stale
        // applied document is reconciled with it instead of leaving a permanent rebuild.
        let finalize =
            crate::setup::finalize::finalize_link_state_with(&request.install_root, true).map_err(
                |detail| SetupError {
                    step: "link",
                    reason: SetupFailure::Io,
                    detail,
                    log_path: setup_log_path(&request.install_root),
                },
            )?;
        let _ = writeln!(
            log,
            "link: verified; m3_applied promoted={} pending_rebuild cleared={}",
            finalize.promoted, finalize.pending_cleared
        );
        Ok("native Linux Zig link completed".into())
    }

    /// Native ELF link: run the native build script, then write the native manifest in Rust.
    ///
    /// The lift is shared and read-only. The script recompiles only the portable lifted C++ for
    /// x86-64 ELF and writes `xc2_boot`, `build/native/` and `work/native/`. The Rust writer
    /// then recomputes the lift and refuses the link unless it equals the Windows manifest's
    /// entry, so a manifest can never claim archives built from different inputs.
    fn run_native_elf_link(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        let fail = |reason: SetupFailure, detail: String| SetupError {
            step: "link",
            reason,
            detail,
            log_path: setup_log_path(&request.install_root),
        };

        let game = options.game;
        let xb3 = game == crate::game::GameKind::Xc3;
        let xb1 = game == crate::game::GameKind::Xc1;
        let xcx = game == crate::game::GameKind::Xcx;
        // The resolved script is re-read from the capability below; only the probe matters here.
        let (_script, capability) = if xb3 {
            let explicit = options
                .native_build_script
                .clone()
                .or_else(|| std::env::var_os("XC3_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
            let script = crate::setup::xb3::resolve_xb3_build_script(explicit.as_deref(), None);
            let capability = crate::setup::xb3::probe_xb3_native_build(
                self.native.host_is_linux,
                &request.install_root,
                script.as_deref(),
            );
            (script, capability)
        } else if xb1 {
            let explicit = options
                .native_build_script
                .clone()
                .or_else(|| std::env::var_os("XC1_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
            let script = crate::setup::xb1::resolve_xb1_build_script(explicit.as_deref(), None);
            let capability = crate::setup::xb1::probe_xb1_native_build(
                self.native.host_is_linux,
                &request.install_root,
                script.as_deref(),
            );
            (script, capability)
        } else if xcx {
            let explicit = options
                .native_build_script
                .clone()
                .or_else(|| std::env::var_os("XCX_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
            let script = crate::setup::xcx::resolve_xcx_build_script(explicit.as_deref(), None);
            let capability = crate::setup::xcx::probe_xcx_native_build(
                self.native.host_is_linux,
                &request.install_root,
                script.as_deref(),
            );
            (script, capability)
        } else {
            let explicit = options
                .native_build_script
                .clone()
                .or_else(|| std::env::var_os("XC2_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
            let script =
                crate::setup::native_build::resolve_build_script(explicit.as_deref(), None);
            let capability = crate::setup::native_build::probe_native_build(
                self.native.host_is_linux,
                &request.install_root,
                script.as_deref(),
            );
            (script, capability)
        };
        if !capability.available {
            let _ = writeln!(log, "native ELF link not run: {}", capability.detail);
            let reason = match capability.reason {
                Some(crate::setup::native_build::NativeBuildReason::UnsupportedHost) => {
                    SetupFailure::UnsupportedHost
                }
                Some(crate::setup::native_build::NativeBuildReason::IncompleteLift) => {
                    SetupFailure::IncompleteLift
                }
                _ => SetupFailure::NativeBuild,
            };
            return Err(fail(reason, capability.detail));
        }
        // The XC2 lift step is skipped only while the recorded fingerprints still match the
        // current patched ExeFS, sites and lifter. Recheck immediately before the link starts: a
        // payload migration can change a sites file after the lift row was recorded, and the
        // manifest writer would otherwise reject the brand-new executable after the build already
        // ran. XB3 lifts inside its own link script, so a missing/stale lift is not a reason to
        // refuse the step there.
        if !xb3
            && !xb1
            && !xcx
            && !crate::setup::native_build::native_lift_current(&request.install_root)
        {
            let stale =
                crate::setup::native_build::native_lift_stale_modules(&request.install_root);
            let detail = if stale.is_empty() {
                "the recorded lift does not match the current patched ExeFS, sites and installed lifter; run the lift step before the native link".to_string()
            } else {
                format!(
                    "the recorded lift is stale for {}; run the lift step before the native link (only those modules need lifting)",
                    stale.join(", ")
                )
            };
            let _ = writeln!(log, "native ELF link not run: {detail}");
            return Err(fail(SetupFailure::IncompleteLift, detail));
        }
        if cancel.is_cancelled() {
            return Err(interrupted(
                "link",
                &request.install_root,
                "cancelled before the native ELF build",
            ));
        }
        let script = capability.script.ok_or_else(|| {
            fail(
                SetupFailure::NativeBuild,
                "native build script resolved to None".into(),
            )
        })?;
        let command = if xb3 {
            crate::setup::xb3::xb3_native_build_command(
                &script,
                &request.install_root,
                &request.python,
                request.jobs,
            )
            .map_err(|detail| fail(SetupFailure::NativeBuild, detail))?
        } else if xb1 {
            crate::setup::xb1::xb1_native_build_command(
                &script,
                &request.install_root,
                &request.python,
                request.jobs,
            )
        } else if xcx {
            crate::setup::xcx::xcx_native_build_command(
                &script,
                &request.install_root,
                &request.python,
                request.jobs,
            )
        } else {
            crate::setup::native_build::native_build_command(
                &script,
                &request.install_root,
                &request.python,
                request.jobs,
            )
            .map_err(|detail| fail(SetupFailure::NativeBuild, detail))?
        };
        let output = self.run_command("link", &command, cancel, log, tracker)?;
        if output.status != 0 {
            return Err(process_error(
                "link",
                &request.install_root,
                &output,
                SetupFailure::NativeBuild,
                "the native ELF build/link failed; see the log",
            ));
        }

        let exe_name = if xb3 {
            crate::setup::xb3::XB3_EXECUTABLE
        } else if xb1 {
            crate::setup::xb1::XB1_EXECUTABLE
        } else if xcx {
            crate::setup::xcx::XCX_EXECUTABLE
        } else {
            crate::setup::native_build::NATIVE_EXECUTABLE
        };
        let exe = request.install_root.join(exe_name);
        if !crate::setup::native_link::is_elf(&exe) {
            return Err(fail(
                SetupFailure::NativeBuild,
                format!(
                    "the native build exited 0 but {} is missing or is not an ELF executable",
                    exe.display()
                ),
            ));
        }

        let (runtime_native, upstream) = if xb3 {
            xb3_build_roots(&script, options)
        } else if xb1 {
            xb1_build_roots(&script, options)
        } else if xcx {
            xcx_build_roots(&script, options)
        } else {
            native_build_roots(&script, options)
        }
        .map_err(|detail| fail(SetupFailure::NativeBuild, detail))?;
        let outcome = if xb3 {
            crate::setup::xb3::write_xb3_native_manifest(
                &request.install_root,
                &runtime_native,
                &upstream,
            )
        } else if xb1 {
            crate::setup::xb1::write_xb1_native_manifest(
                &request.install_root,
                &runtime_native,
                &upstream,
            )
        } else if xcx {
            crate::setup::xcx::write_xcx_native_manifest(
                &request.install_root,
                &runtime_native,
                &upstream,
            )
        } else {
            crate::setup::native_build::write_native_manifest(
                &request.install_root,
                &runtime_native,
                &upstream,
            )
        }
        .map_err(|detail| fail(SetupFailure::ManifestMismatch, detail))?;
        let _ = writeln!(
            log,
            "native manifest: {} (link {}, abi {}, elf {} bytes, build-id {})",
            outcome.manifest.display(),
            outcome.link,
            outcome.abi_signature,
            outcome.artifact_size,
            outcome.build_id
        );

        let finalize =
            crate::setup::finalize::finalize_link_state_with(&request.install_root, true)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
        let _ = writeln!(
            log,
            "link: verified native ELF; m3_applied promoted={} pending_rebuild cleared={}",
            finalize.promoted, finalize.pending_cleared
        );
        // A new executable must not inherit the previous one's finished prepare marker: the
        // marker's key carries GPU/driver/program data, not the ELF identity, so leaving it would
        // let the shaders gate skip the prepare and push that cost onto the first Play. The build
        // script never writes `shader_cache/`; this Rust-side invalidation is the only writer. All
        // four native titles share the same marker invalidation contract after link.
        match crate::setup::archive_shaders::invalidate_prepare_state(&request.install_root) {
            Ok(true) => {
                let _ = writeln!(
                    log,
                    "link: removed shader_cache/prepare.state; the shaders step runs prepare for the new executable"
                );
            }
            Ok(false) => {}
            Err(detail) => return Err(fail(SetupFailure::Io, detail)),
        }
        Ok("native ELF link completed (build/native/install-manifest.json)".into())
    }

    /// Native shader step. The archive walk is backend-independent and runs here, on a clean
    /// native-only install: provision the pinned ELF harness → index/extract/translate the profile
    /// archive → run the native headless prefill once to collect the runtime-generated blocks →
    /// translate those blocks → retype the stencil-plane samplers → precompile the pipeline cache.
    /// No Proton, UMU, Wine or Windows executable is involved, and no cache from another backend
    /// is required. A previously translated cache is reused and only refreshed when the archive,
    /// the harness or the scripts changed.
    /// XB1 native shader step. The title has no `.ard` archive: the runtime names every block it
    /// cannot translate, so a bounded headless pass is the only shader source. The pass runs once
    /// while the cache is incomplete; afterwards a Play session's discovered blocks are drained
    /// from the inbox without replaying the game.
    fn run_native_xb1_shaders(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        let fail = |reason: SetupFailure, detail: String| SetupError {
            step: "shaders",
            reason,
            detail,
            log_path: setup_log_path(&request.install_root),
        };
        let exe = request.install_root.join(crate::setup::xb1::XB1_EXECUTABLE);
        if !crate::setup::native_link::is_elf(&exe) {
            return Err(fail(
                SetupFailure::ShaderHarness,
                format!(
                    "the native ELF executable {} is missing; finish the native link step before the shader discovery",
                    exe.display()
                ),
            ));
        }
        if !crate::setup::xb1::xb1_native_ready(&request.install_root) {
            return Err(fail(
                SetupFailure::ManifestMismatch,
                format!(
                    "{} has no completed native `link` entry; finish the native link step first",
                    crate::setup::xb1::XB1_NATIVE_MANIFEST_REL
                ),
            ));
        }
        if cancel.is_cancelled() {
            return Err(interrupted(
                "shaders",
                &request.install_root,
                "cancelled before the XB1 shader discovery",
            ));
        }

        let tools = crate::setup::archive_shaders::ArchiveShaderTools::resolve(
            &request.payload_root,
        )
        .ok_or_else(|| {
            fail(
                SetupFailure::ShaderHarness,
                format!(
                    "the payload {} has no tools/shader-cache/build_cache.py or tools/shader/cache/build_cache.py; the discovered blocks cannot be translated",
                    request.payload_root.display()
                ),
            )
        })?;

        // Pinned ELF harness, shared with the other native titles.
        let tools_layout = crate::toolchain::ToolchainLayout::resolve(
            options.tools_root.clone(),
            options
                .data_dir
                .clone()
                .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)),
            std::env::var_os("HOME").map(PathBuf::from),
        );
        let harness_inputs = crate::setup::shader::ShaderHarnessInputs {
            install_root: &request.install_root,
            tools_root: Some(&tools_layout.root),
            explicit_native: options.shader_harness.as_deref(),
            windows_exe: None,
            umu_run: None,
            proton_path: None,
            custom_prefix: None,
            allow_managed_proton: false,
        };
        let harness = match crate::setup::shader::resolve(&harness_inputs) {
            Ok(resolved) => resolved.executable,
            Err(first) => {
                let _ = writeln!(
                    log,
                    "shader harness not resolved yet ({first}); provisioning the pinned ELF"
                );
                crate::toolchain::ensure_harness(&tools_layout).map_err(|error| {
                    fail(
                        SetupFailure::ShaderHarness,
                        format!("the native shader harness is unavailable: {error}"),
                    )
                })?;
                crate::setup::shader::resolve(&harness_inputs)
                    .map_err(|error| fail(SetupFailure::ShaderHarness, error.to_string()))?
                    .executable
            }
        };
        let _ = writeln!(log, "shader harness: {}", harness.display());

        // XB1 has no archive to walk: the shared resolver provides the cache, scratch and inbox
        // paths with an empty archive field.
        let layout = crate::setup::archive_shaders::ArchiveShaderLayout::resolve_for(
            crate::game::GameKind::Xc1,
            &request.install_root,
        )
        .map_err(|detail| fail(SetupFailure::InvalidLayout, detail))?;
        let jobs = request.jobs.max(1);
        let python = request.python.clone();

        let invalidated = crate::setup::archive_shaders::invalidate_orphan_spv(&layout.cache)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        if invalidated > 0 {
            let _ = writeln!(
                log,
                "cache: invalidated {invalidated} shader(s) with no results.tsv row; translating them again"
            );
        }
        let logs = request
            .install_root
            .join("work")
            .join("native")
            .join("logs");
        fs::create_dir_all(&logs).map_err(|error| {
            fail(
                SetupFailure::Io,
                format!("could not create {}: {error}", logs.display()),
            )
        })?;
        fs::create_dir_all(&layout.work).map_err(|error| {
            fail(
                SetupFailure::Io,
                format!("could not create {}: {error}", layout.work.display()),
            )
        })?;
        // The inbox is a queue: never clear it here, or a Play session's discovered blocks would
        // be lost before the next run could translate them.
        crate::setup::archive_shaders::ensure_inbox(&layout.missing)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        let queued_before = crate::setup::archive_shaders::compact_missing(&layout.missing)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        if queued_before > 0 {
            let _ = writeln!(
                log,
                "discovery: {queued_before} previously discovered block(s) are queued for translation"
            );
        }

        // The translator identity (stamp schema, harness source digest and scripts) decides what a
        // translated `.spv` means. When it changed, every cached module was produced by inputs that
        // no longer exist, including the blocks a Play session discovered; discard them and let the
        // census and the bounded discovery rebuild the cache. The unchanged case keeps every
        // translation the runtime wrote, so a Setup after Play is incremental.
        let stamp = crate::setup::archive_shaders::stamp_for(&tools, &layout, &harness);
        let previous = crate::setup::archive_shaders::read_stamp(&layout.stamp);
        let translator_changed = previous
            .as_ref()
            .is_some_and(|old| old.translator_changed(&stamp));
        if translator_changed {
            let reset = crate::setup::archive_shaders::invalidate_translated_cache(
                &request.install_root,
                &layout,
            )
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
            let _ = writeln!(
                log,
                "cache: the translator inputs changed; discarded {}{} so every block is translated again",
                reset.spv,
                if reset.results {
                    " shader(s) and results.tsv"
                } else {
                    ""
                }
            );
        }

        // ---- Static census: the shader data XB1 keeps outside the runtime's reach -------------
        // XB1 has no `.ard`. Its shader blocks sit in the `.wishp` packs and in the `xbc1`-wrapped
        // map/model payloads, so a Setup that only replays the title boot never sees the menu,
        // field or effect shaders a Play session reaches later. Inventory those containers here,
        // translate the ones the cache misses, and keep the runtime's inbox for blocks that exist
        // in no file (the same split the XB3 census uses).
        let census_sources = match crate::setup::shader_census::sources_for(
            crate::game::GameKind::Xc1,
            &request.install_root,
        ) {
            Ok(sources) => sources,
            Err(detail) => {
                let _ = writeln!(
                    log,
                    "census: could not inventory the XB1 RomFS ({detail}); the runtime discovery is the only shader source"
                );
                Vec::new()
            }
        };
        if !census_sources.is_empty() {
            let census_dir = layout.work.join("census");
            match crate::setup::shader_census::ensure_census_sources(&census_sources, &census_dir) {
                Ok(census) => {
                    let summary = &census.summary;
                    let _ = writeln!(
                        log,
                        "census: {} static block(s) from {} XB1 source file(s) and {} decoded record(s){} \
                         (vertex {}, fragment {}, geometry {}, compute {}, {} pack container(s))",
                        summary.blocks,
                        census_sources.len(),
                        summary.decoded,
                        if census.reused {
                            ", reused a matching census"
                        } else {
                            ""
                        },
                        summary.stages.get("vertex").copied().unwrap_or(0),
                        summary.stages.get("fragment").copied().unwrap_or(0),
                        summary.stages.get("geometry").copied().unwrap_or(0),
                        summary.stages.get("compute").copied().unwrap_or(0),
                        summary.pack_records,
                    );
                    if !summary.collisions.is_empty() {
                        let _ = writeln!(
                            log,
                            "census: {} block(s) have a different control variant in a later source; the first source's translation wins (collisions.tsv)",
                            summary.collisions.len()
                        );
                    }
                    let pending = crate::setup::shader_census::pending(&census_dir, &layout.cache);
                    if !pending.is_empty() {
                        let _ = writeln!(
                            log,
                            "census: {} statically present block(s) are not in the cache; translating",
                            pending.len()
                        );
                        let command = tools.translate_blocks_command(
                            &python,
                            &layout,
                            &harness,
                            &census_dir,
                            jobs,
                        );
                        let mut finished = false;
                        match self.run_command("shaders", &command, cancel, log, tracker) {
                            Ok(output) => match crate::setup::archive_shaders::parse_block_translation(
                                &output.stdout,
                            ) {
                                crate::setup::archive_shaders::BlockTranslationOutcome::Installed {
                                    translated,
                                    installed,
                                } => {
                                    finished = true;
                                    let _ = writeln!(
                                        log,
                                        "census: translated {installed} of {translated} block(s)"
                                    );
                                }
                                crate::setup::archive_shaders::BlockTranslationOutcome::NothingMissing => {
                                    finished = true;
                                    let _ = writeln!(
                                        log,
                                        "census: every static block is already in the cache"
                                    );
                                }
                                crate::setup::archive_shaders::BlockTranslationOutcome::AllRejected {
                                    translated,
                                    rejected,
                                } => {
                                    finished = true;
                                    let _ = writeln!(
                                        log,
                                        "census: the harness rejected {rejected} of {translated} block(s); they stay out of the cache"
                                    );
                                }
                                crate::setup::archive_shaders::BlockTranslationOutcome::Failed => {
                                    let _ = writeln!(
                                        log,
                                        "census: static block translation failed; the discovery will retry"
                                    );
                                }
                            },
                            Err(error) if error.reason == SetupFailure::Interrupted => {
                                return Err(error)
                            }
                            Err(error) => {
                                let _ = writeln!(
                                    log,
                                    "census: static block translation failed: {}",
                                    error.detail
                                );
                            }
                        }
                        if finished {
                            match crate::setup::shader_census::prune_unverified(
                                &census_dir,
                                &layout.cache,
                            ) {
                                Ok(moved) if !moved.is_empty() => {
                                    let _ = writeln!(
                                        log,
                                        "census: {} block(s) stay unresolved (runtime translates them on demand)",
                                        moved.len()
                                    );
                                }
                                Ok(_) => {}
                                Err(detail) => {
                                    let _ = writeln!(
                                        log,
                                        "census: could not record the unresolved blocks: {detail}"
                                    );
                                }
                            }
                        }
                    }
                }
                Err(detail) => {
                    let _ = writeln!(
                        log,
                        "census: could not inventory the XB1 RomFS ({detail}); the runtime discovery still ran"
                    );
                }
            }
        } else {
            let _ = writeln!(
                log,
                "census: no XB1 RomFS shader source was found under {}; the runtime discovery is the only source",
                request.install_root.join("romfs").display()
            );
        }
        // Record the translator identity after the static pass. A later discovery failure leaves
        // the stamp, but `scan_layout` still reports the cache incomplete, so the next run resumes.
        crate::setup::archive_shaders::write_stamp(&layout.stamp, &stamp)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;

        let prefill_log = logs.join("prefill.log");
        let after_census = crate::setup::archive_shaders::scan_layout(&layout);
        let cache_was_complete = after_census.native_complete();
        if !cache_was_complete {
            let command = crate::setup::xb1::xb1_native_run_command(
                &request.install_root,
                &exe,
                &prefill_log,
                true,
                false,
            );
            let _ = writeln!(
                log,
                "discovery: running the game headless for up to 120 s to name every shader block"
            );
            let started = Instant::now();
            let mut seen = 0usize;
            let mut log_position = 0u64;
            let mut last_activity = started;
            let mut ds_lines = 0usize;
            let mut settle = || {
                let blocks = crate::setup::archive_shaders::count_missing_blocks(&layout.missing);
                if blocks != seen {
                    seen = blocks;
                    last_activity = Instant::now();
                }
                let ds =
                    crate::setup::archive_shaders::read_ds_debug(&prefill_log, &mut log_position);
                if ds > 0 {
                    ds_lines += ds;
                    last_activity = Instant::now();
                }
                (seen > 0 || ds_lines > 0)
                    && started.elapsed() >= Duration::from_secs(12)
                    && last_activity.elapsed() >= Duration::from_secs(6)
            };
            let run = match self.runner.run_bounded(
                &command,
                cancel,
                Duration::from_secs(120),
                &mut settle,
                log,
            ) {
                Ok(run) => run,
                Err(_detail) if cancel.is_cancelled() => {
                    return Err(interrupted(
                        "shaders",
                        &request.install_root,
                        "cancelled while the XB1 headless discovery was running",
                    ))
                }
                Err(detail) => {
                    return Err(fail(
                        SetupFailure::ProcessFailed,
                        format!(
                            "the XB1 headless discovery could not run: {detail} (log {})",
                            prefill_log.display()
                        ),
                    ))
                }
            };
            let blocks = crate::setup::archive_shaders::compact_missing(&layout.missing)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
            let _ = writeln!(
                log,
                "discovery: {blocks} block(s), {ds_lines} ds_debug line(s), ended {:?} (status {})",
                run.stop, run.output.status
            );
            if blocks == 0 {
                if run.stop == crate::setup::native_link::BoundedStop::Completed
                    && run.output.status != 0
                {
                    let crash = crate::setup::archive_shaders::prefill_crash_note(&prefill_log)
                        .map(|note| format!(": {note}"))
                        .unwrap_or_default();
                    return Err(process_error(
                        "shaders",
                        &request.install_root,
                        &run.output,
                        SetupFailure::ProcessFailed,
                        &format!(
                            "the XB1 headless discovery exited non-zero without naming a block{crash}; see {}",
                            prefill_log.display()
                        ),
                    ));
                }
                if run.stop == crate::setup::native_link::BoundedStop::TimedOut {
                    if let Some(note) =
                        crate::setup::archive_shaders::prefill_timeout_note(&prefill_log)
                    {
                        return Err(fail(
                            SetupFailure::ProcessFailed,
                            format!(
                                "the XB1 headless discovery ran for 120 s without naming a block: {note}; see {}",
                                prefill_log.display()
                            ),
                        ));
                    }
                    let _ = writeln!(
                        log,
                        "discovery: the 120 s cap expired with no block named and no failure in the log"
                    );
                }
            }
        } else {
            let pending =
                crate::setup::archive_shaders::pending_blocks(&layout.missing, &layout.cache).len();
            let _ = writeln!(
                log,
                "discovery: the cache already carries a complete translation; skipping the headless pass ({pending} queued block(s) needing translation)"
            );
        }

        // ---- Optional bounded discovery script (opt-in; supplementary) ------------------------
        // The title boot never presses Start, opens a menu or loads a save, so the blocks those
        // paths use stay runtime-only unless a scripted pass reaches them. The pass is opt-in
        // (`work/native/discovery.nxs` or `XC2_DISCOVERY_SCRIPT`), loads a scratch copy of the
        // save and is bounded to 90 s; a Setup run never requires the player to visit a screen.
        if let Some(script) = crate::setup::archive_shaders::discovery_script(&request.install_root)
        {
            let discovery_log = logs.join("discovery.log");
            let signature = crate::setup::archive_shaders::discovery_signature(
                &request.install_root,
                &exe,
                &script,
            );
            let stamp_path = crate::setup::archive_shaders::discovery_stamp(&request.install_root);
            let previous = fs::read_to_string(&stamp_path).unwrap_or_default();
            if previous.lines().next().map(str::trim) == Some(signature.as_str()) {
                let _ = writeln!(
                    log,
                    "discovery: the save, script and build are unchanged since the last pass; skipping it"
                );
            } else {
                let save_copy =
                    crate::setup::archive_shaders::discovery_save_dir(&request.install_root);
                let source_save = request.install_root.join("save");
                match crate::setup::archive_shaders::refresh_discovery_save(
                    &source_save,
                    &save_copy,
                ) {
                    Ok(copied) => {
                        if let Some(parent) = discovery_log.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let command = crate::setup::archive_shaders::discovery_run_command(
                            &request.install_root,
                            &exe,
                            &discovery_log,
                            &script,
                            &save_copy,
                            crate::game::GameKind::Xc1,
                        );
                        let _ = writeln!(
                            log,
                            "discovery: running the opt-in script {} headless on a {copied}-file save copy, up to 90 s",
                            script.display()
                        );
                        match self.runner.run_bounded(
                            &command,
                            cancel,
                            Duration::from_secs(90),
                            &mut || false,
                            log,
                        ) {
                            Ok(run) => {
                                let _ = writeln!(
                                    log,
                                    "discovery: ended {:?} (status {}); the blocks it named join the translation queue",
                                    run.stop, run.output.status
                                );
                                let stamp = format!(
                                    "{signature}\nstatus={}\nstop={:?}\n",
                                    run.output.status, run.stop
                                );
                                let _ = fs::write(&stamp_path, stamp);
                            }
                            Err(_detail) if cancel.is_cancelled() => {
                                return Err(interrupted(
                                    "shaders",
                                    &request.install_root,
                                    "cancelled during the XB1 discovery pass",
                                ))
                            }
                            Err(detail) => {
                                let _ =
                                    writeln!(log, "discovery: could not run (non-fatal): {detail}");
                            }
                        }
                    }
                    Err(detail) => {
                        let _ = writeln!(
                            log,
                            "discovery: could not prepare the save copy (non-fatal): {detail}"
                        );
                    }
                }
            }
        }
        let _ =
            crate::setup::archive_shaders::compact_missing(&layout.missing).map_err(|detail| {
                fail(
                    SetupFailure::Io,
                    format!("could not compact the discovery inbox: {detail}"),
                )
            })?;

        let blocks = crate::setup::archive_shaders::pending_blocks(&layout.missing, &layout.cache);
        if blocks.is_empty() {
            let _ = crate::setup::archive_shaders::prune_translated(&layout.missing, &layout.cache);
            crate::setup::archive_shaders::write_prefilled(
                &request.install_root,
                if cache_was_complete {
                    "0 collected: the cache was already complete"
                } else {
                    "0 collected: the discovery named no new block"
                },
            )
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
            let scanned = crate::setup::archive_shaders::scan_layout(&layout);
            if !scanned.native_complete() {
                return Err(fail(
                    SetupFailure::ProcessFailed,
                    format!(
                        "the discovery finished but {}/results.tsv or a translated .spv is missing",
                        layout.cache.display()
                    ),
                ));
            }
            let _ = writeln!(
                log,
                "shaders: {} shader(s) in the cache ({} results row(s)); nothing is queued",
                scanned.spv, scanned.rows
            );
            self.run_xb1_pipeline_prepare(request, cancel, log, &exe)?;
            return Ok(format!(
                "XB1 native shaders complete ({} cached shader(s))",
                scanned.spv
            ));
        }

        let _ = writeln!(
            log,
            "shaders: translating {} discovered block(s)",
            blocks.len()
        );
        let command =
            tools.translate_blocks_command(&python, &layout, &harness, &layout.missing, jobs);
        let output = self.run_command("shaders", &command, cancel, log, tracker)?;
        let mut installed = 0usize;
        match crate::setup::archive_shaders::parse_block_translation(&output.stdout) {
            crate::setup::archive_shaders::BlockTranslationOutcome::Installed {
                translated,
                installed: copied,
            } => {
                installed = copied;
                let _ = writeln!(
                    log,
                    "shaders: translated {copied} of {translated} queued block(s)"
                );
            }
            crate::setup::archive_shaders::BlockTranslationOutcome::NothingMissing => {
                let _ = writeln!(log, "shaders: every queued block is already in the cache");
            }
            crate::setup::archive_shaders::BlockTranslationOutcome::AllRejected {
                translated,
                rejected,
            } => {
                let rows = crate::setup::archive_shaders::rejected_block_rows(
                    &layout.block_stage_results(),
                );
                let tolerated =
                    !rows.is_empty() && rows.iter().all(|(_, status, _)| status == "unsupported");
                for (hash, status, message) in &rows {
                    let _ = writeln!(
                        log,
                        "shaders: block {hash} not translated ({status}){}{}",
                        if message.is_empty() { "" } else { ": " },
                        message
                    );
                }
                if !tolerated {
                    return Err(process_error(
                        "shaders",
                        &request.install_root,
                        &output,
                        SetupFailure::ProcessFailed,
                        "the discovered shader blocks did not translate",
                    ));
                }
                let _ = writeln!(
                    log,
                    "shaders: the harness does not implement an instruction form in {rejected} of {translated} queued block(s); they stay queued and unlinked"
                );
            }
            crate::setup::archive_shaders::BlockTranslationOutcome::Failed => {
                return Err(process_error(
                    "shaders",
                    &request.install_root,
                    &output,
                    SetupFailure::ProcessFailed,
                    "the discovered shader blocks did not translate",
                ));
            }
        }

        let _ = crate::setup::archive_shaders::prune_translated(&layout.missing, &layout.cache)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        crate::setup::archive_shaders::write_prefilled(
            &request.install_root,
            &format!("{installed} discovered block(s) translated"),
        )
        .map_err(|detail| fail(SetupFailure::Io, detail))?;
        let scanned = crate::setup::archive_shaders::scan_layout(&layout);
        if !scanned.native_complete() {
            return Err(fail(
                SetupFailure::ProcessFailed,
                format!(
                    "the block translation exited but {}/results.tsv or a translated .spv is missing",
                    layout.cache.display()
                ),
            ));
        }
        let remaining =
            crate::setup::archive_shaders::pending_blocks(&layout.missing, &layout.cache).len();
        let _ = writeln!(
            log,
            "shaders: {} shader(s) in the cache ({} results row(s), {} orphan(s), {} queued)",
            scanned.spv, scanned.rows, scanned.orphans, remaining
        );
        self.run_xb1_pipeline_prepare(request, cancel, log, &exe)?;
        Ok(format!(
            "XB1 native shaders complete ({installed} translated, {} cached)",
            scanned.spv
        ))
    }

    /// XB1's optional offline pipeline preparation. The title has no archive program list: the
    /// `pipeline_keys.bin` a Play or discovery pass records is the only static source, so the pass
    /// runs only when that file names records. It is non-fatal like the other titles' precompile:
    /// a failure is recorded as `prepare.failure.json` and Play is still allowed.
    fn run_xb1_pipeline_prepare(
        &self,
        request: &SetupRequest,
        cancel: &CancelToken,
        log: &mut dyn Write,
        executable: &Path,
    ) -> Result<(), SetupError> {
        let game = crate::game::GameKind::Xc1;
        let (keys, _) = crate::setup::prepare_signature::prepare_paths(game, &request.install_root);
        if !crate::setup::archive_shaders::pipeline_keys_recorded(game, &request.install_root) {
            let _ = writeln!(
                log,
                "pipeline: no recorded pipeline keys yet ({}); the runtime prewarms and prepares them after the first Play session",
                keys.display()
            );
            return Ok(());
        }
        let logs = request
            .install_root
            .join("work")
            .join("native")
            .join("logs");
        fs::create_dir_all(&logs).map_err(|error| {
            let detail = format!("could not create {}: {error}", logs.display());
            SetupError {
                step: "shaders",
                reason: SetupFailure::Io,
                detail,
                log_path: setup_log_path(&request.install_root),
            }
        })?;
        let prepare_log = logs.join("prepare.log");
        let missing_cache =
            crate::setup::prepare_signature::pipeline_cache_missing(game, &request.install_root);
        let readiness =
            crate::setup::prepare_signature::readiness(game, &request.install_root, executable);
        let stale_inputs = matches!(
            &readiness,
            crate::setup::prepare_signature::PrepareReadiness::Stale(_)
                | crate::setup::prepare_signature::PrepareReadiness::InvalidState(_)
        );
        let mut forced = missing_cache || stale_inputs;
        if missing_cache {
            let _ = writeln!(
                log,
                "pipeline: the persisted pipeline cache is missing; forcing a prepare rebuild"
            );
        } else if stale_inputs {
            let _ = writeln!(
                log,
                "pipeline: preparation inputs are stale ({readiness}); forcing a prepare rebuild"
            );
        }
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let command = crate::setup::xb1::xb1_prepare_command(
                &request.install_root,
                executable,
                &prepare_log,
                forced,
            );
            match self.runner.run_bounded(
                &command,
                cancel,
                Duration::from_secs(300),
                &mut || false,
                log,
            ) {
                Ok(run) if run.output.status == 0 => {
                    match crate::setup::prepare_signature::write_signature(
                        game,
                        &request.install_root,
                        executable,
                    ) {
                        Ok(inputs) => {
                            let _ = writeln!(
                                log,
                                "pipeline: prepared the XB1 pipeline cache from {} recorded keys (programs {}, cache {})",
                                keys.display(),
                                inputs.programs,
                                inputs.pipeline_cache
                            );
                        }
                        Err(detail) => {
                            let reason = format!(
                                "the pipeline preparation exited 0 without a finished prepare.state: {detail}"
                            );
                            let _ = writeln!(log, "pipeline: {reason} (non-fatal)");
                            if let Err(write) = crate::setup::prepare_signature::write_failure(
                                game,
                                &request.install_root,
                                executable,
                                &reason,
                            ) {
                                let _ = writeln!(
                                    log,
                                    "pipeline: could not record the pending preparation: {write}"
                                );
                            }
                            return Ok(());
                        }
                    }
                    return Ok(());
                }
                Ok(run) => {
                    let crashed = run.stop == crate::setup::native_link::BoundedStop::Completed
                        && attempt == 1;
                    if crashed {
                        let _ = writeln!(
                            log,
                            "pipeline: preparation attempt {attempt} exited {}; retrying once with a forced prepare",
                            run.output.status
                        );
                        forced = true;
                        continue;
                    }
                    let reason = match run.stop {
                        crate::setup::native_link::BoundedStop::TimedOut => {
                            "the optional preparation exceeded its 300 s bound".to_string()
                        }
                        _ => format!("the optional preparation exited {}", run.output.status),
                    };
                    let _ = writeln!(
                        log,
                        "pipeline: {reason} (non-fatal; the runtime prepares on launch)"
                    );
                    if let Err(detail) = crate::setup::prepare_signature::write_failure(
                        game,
                        &request.install_root,
                        executable,
                        &reason,
                    ) {
                        let _ = writeln!(
                            log,
                            "pipeline: could not record the pending preparation: {detail}"
                        );
                    }
                    return Ok(());
                }
                Err(_detail) if cancel.is_cancelled() => {
                    return Err(interrupted(
                        "shaders",
                        &request.install_root,
                        "cancelled during the pipeline preparation",
                    ))
                }
                Err(detail) => {
                    let _ = writeln!(
                        log,
                        "pipeline: preparation could not run (non-fatal): {detail}"
                    );
                    if let Err(write) = crate::setup::prepare_signature::write_failure(
                        game,
                        &request.install_root,
                        executable,
                        &detail,
                    ) {
                        let _ = writeln!(
                            log,
                            "pipeline: could not record the pending preparation: {write}"
                        );
                    }
                    return Ok(());
                }
            }
        }
    }

    fn run_native_shaders(
        &self,
        request: &SetupRequest,
        options: &SetupRunOptions,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        if options.game == crate::game::GameKind::Xc1 {
            return self.run_native_xb1_shaders(request, options, cancel, log, tracker);
        }
        let fail = |reason: SetupFailure, detail: String| SetupError {
            step: "shaders",
            reason,
            detail,
            log_path: setup_log_path(&request.install_root),
        };
        let layout =
            crate::storage::StorageLayout::native_package_for(options.game, &request.install_root);
        let exe = layout.platform.executable.clone();
        if !crate::setup::native_link::is_elf(&exe) {
            return Err(fail(
                SetupFailure::ShaderHarness,
                format!(
                    "the native ELF executable {} is missing; finish the native link step before the shader prefill",
                    exe.display()
                ),
            ));
        }
        if !crate::setup::manifest::link_present(&layout.platform.manifest) {
            return Err(fail(
                SetupFailure::ManifestMismatch,
                format!(
                    "{} has no completed `link` entry; finish the native link step first",
                    layout.platform.manifest.display()
                ),
            ));
        }
        if cancel.is_cancelled() {
            return Err(interrupted(
                "shaders",
                &request.install_root,
                "cancelled before the archive shader translation",
            ));
        }

        // The archive is selected by the game profile (`bf2.ard`/`bf3.ard`), never guessed.
        let shader_layout = crate::setup::archive_shaders::ArchiveShaderLayout::resolve_for(
            options.game,
            &request.install_root,
        )
        .map_err(|detail| fail(SetupFailure::DumpInvalid, detail))?;
        let tools = crate::setup::archive_shaders::ArchiveShaderTools::resolve(
            &request.payload_root,
        )
        .ok_or_else(|| {
            fail(
                SetupFailure::ShaderHarness,
                format!(
                    "the payload {} has no tools/shader-cache/build_cache.py or tools/shader/cache/build_cache.py; the archive cannot be translated",
                    request.payload_root.display()
                ),
            )
        })?;

        // Pinned ELF harness. Provision it from the release bundle (or a legacy tools root) and
        // resolve it through the shared native-only path; the Proton fallback is never allowed.
        let tools_layout = crate::toolchain::ToolchainLayout::resolve(
            options.tools_root.clone(),
            options
                .data_dir
                .clone()
                .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)),
            std::env::var_os("HOME").map(PathBuf::from),
        );
        let harness_inputs = crate::setup::shader::ShaderHarnessInputs {
            install_root: &request.install_root,
            tools_root: Some(&tools_layout.root),
            explicit_native: options.shader_harness.as_deref(),
            windows_exe: None,
            umu_run: None,
            proton_path: None,
            custom_prefix: None,
            allow_managed_proton: false,
        };
        let harness = match crate::setup::shader::resolve(&harness_inputs) {
            Ok(resolved) => resolved.executable,
            Err(first) => {
                let _ = writeln!(
                    log,
                    "shader harness not resolved yet ({first}); provisioning the pinned ELF"
                );
                crate::toolchain::ensure_harness(&tools_layout).map_err(|error| {
                    fail(
                        SetupFailure::ShaderHarness,
                        format!("the native shader harness is unavailable: {error}"),
                    )
                })?;
                crate::setup::shader::resolve(&harness_inputs)
                    .map_err(|error| fail(SetupFailure::ShaderHarness, error.to_string()))?
                    .executable
            }
        };
        let _ = writeln!(log, "shader harness: {}", harness.display());
        let jobs = request.jobs.max(1);
        let python = request.python.clone();

        // ---- Archive translation (shared by every backend, explicit archive path) -------------
        // A `.spv` with no `results.tsv` row is unusable: the replay cannot bind its resources and
        // the append-only translator treats the file as done, so the row would never be written
        // (the orphan-cache defect). Delete each orphan before scanning: the normal
        // translation then recreates both the translation and its row.
        let invalidated =
            crate::setup::archive_shaders::invalidate_orphan_spv(&shader_layout.cache)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
        if invalidated > 0 {
            let _ = writeln!(
                log,
                "archive: invalidated {invalidated} shader(s) with no results.tsv row; translating them again"
            );
        }
        let stamp = crate::setup::archive_shaders::stamp_for(&tools, &shader_layout, &harness);
        let previous = crate::setup::archive_shaders::read_stamp(&shader_layout.stamp);
        // The translator identity (stamp schema, harness source digest and scripts) decides what a
        // translated `.spv` means. When it changed, every cached module was produced by inputs
        // that no longer exist, including the runtime-discovered blocks the append-only archive
        // refresh preserves; the cache must be rebuilt rather than refreshed in place. An archive
        // identity change alone keeps every translation whose code hash is still present.
        let translator_changed = previous
            .as_ref()
            .is_some_and(|old| old.translator_changed(&stamp));
        if translator_changed {
            let reset = crate::setup::archive_shaders::invalidate_translated_cache(
                &request.install_root,
                &shader_layout,
            )
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
            let _ = writeln!(
                log,
                "archive: the translator inputs changed; discarded {}{} so every block is translated again",
                reset.spv,
                if reset.results { " shader(s) and results.tsv" } else { "" }
            );
        }
        let before = crate::setup::archive_shaders::scan_layout(&shader_layout);
        // A half-written cache can carry `.spv` files without `results.tsv` (an interrupted
        // translation). `build_cache.py` would then consider every block cached and never write
        // the missing rows, so force the append-only refresh path in that case. An invalidated
        // orphan also leaves the cache incomplete, so the translation must run even when the
        // stamp matches: `--refresh` only re-translates a block whose `.spv` is missing.
        let refresh = before.spv > 0
            && (!before.results
                || invalidated > 0
                || previous.as_ref().is_some_and(|old| old != &stamp));
        if !before.scanned() {
            let _ = writeln!(
                log,
                "archive: translating {} (no reusable cache yet)",
                shader_layout.archive.display()
            );
            let command =
                tools.translate_archive_command(&python, &shader_layout, &harness, jobs, false);
            let output = self.run_command("shaders", &command, cancel, log, tracker)?;
            if output.status != 0 {
                return Err(process_error(
                    "shaders",
                    &request.install_root,
                    &output,
                    SetupFailure::ProcessFailed,
                    "the archive shader translation failed",
                ));
            }
            crate::setup::archive_shaders::write_stamp(&shader_layout.stamp, &stamp)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
        } else if refresh {
            let _ = writeln!(
                log,
                "archive: translator inputs changed; refreshing archive shaders in place (append-only)"
            );
            let command =
                tools.translate_archive_command(&python, &shader_layout, &harness, jobs, true);
            let output = self.run_command("shaders", &command, cancel, log, tracker)?;
            if output.status != 0 {
                return Err(process_error(
                    "shaders",
                    &request.install_root,
                    &output,
                    SetupFailure::ProcessFailed,
                    "refreshing the archive shader cache failed",
                ));
            }
            crate::setup::archive_shaders::write_stamp(&shader_layout.stamp, &stamp)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
        } else {
            let _ = writeln!(
                log,
                "archive: reusing {} translated shader(s); the stamp matches",
                before.spv
            );
            if previous.is_none() {
                // Adopt a cache produced before stamps existed; do not re-translate it.
                crate::setup::archive_shaders::write_stamp(&shader_layout.stamp, &stamp)
                    .map_err(|detail| fail(SetupFailure::Io, detail))?;
            }
        }
        // Every translation must leave a row. If the writer copied a `.spv` and then failed to
        // append its row, retry once from a clean slice; do not let an unbound shader resume as
        // done. A second failure is fatal: a silently unbound shader is worse than a failed run.
        let mut scanned = crate::setup::archive_shaders::scan_layout(&shader_layout);
        if scanned.orphans > 0 {
            let _ = writeln!(
                log,
                "archive: {} shader(s) were written without a results.tsv row; invalidating and retrying once",
                scanned.orphans
            );
            crate::setup::archive_shaders::invalidate_orphan_spv(&shader_layout.cache)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
            let command =
                tools.translate_archive_command(&python, &shader_layout, &harness, jobs, true);
            let output = self.run_command("shaders", &command, cancel, log, tracker)?;
            if output.status != 0 {
                return Err(process_error(
                    "shaders",
                    &request.install_root,
                    &output,
                    SetupFailure::ProcessFailed,
                    "retrying the archive shader translation failed",
                ));
            }
            scanned = crate::setup::archive_shaders::scan_layout(&shader_layout);
            if scanned.orphans > 0 {
                return Err(fail(
                    SetupFailure::ProcessFailed,
                    format!(
                        "{} translated shader(s) still have no results.tsv row after a retry; the cache is not usable",
                        scanned.orphans
                    ),
                ));
            }
        }
        if !scanned.scanned() {
            return Err(fail(
                SetupFailure::ProcessFailed,
                format!(
                    "the archive translation exited but {}/results.tsv or a translated .spv is missing",
                    shader_layout.cache.display()
                ),
            ));
        }
        let _ = writeln!(
            log,
            "archive: {} shader(s) in the cache ({} results row(s), {} orphan(s))",
            scanned.spv, scanned.rows, scanned.orphans
        );

        // ---- Static census: recover the zstd records the upstream walk silently drops ----------
        // `extract_embedded.py` validates a record with zlib only, so raw-zstd records (their
        // inline shader blocks included) never reach the cache. The launcher-owned scanner decodes
        // both codecs into a deterministic block directory and hands it to the same translator.
        // This is additive and XB3-only: the XB2 path is untouched.
        if options.game == crate::game::GameKind::Xc3 {
            let census_dir = shader_layout.work.join("census");
            let sources =
                crate::setup::shader_census::sources_for(options.game, &shader_layout.install_root)
                    .unwrap_or_else(|_| {
                        crate::setup::shader_census::sources_for_base_archive(
                            &shader_layout.archive,
                        )
                    });
            match crate::setup::shader_census::ensure_census_sources(&sources, &census_dir) {
                Ok(census) => {
                    let summary = &census.summary;
                    let _ = writeln!(
                        log,
                        "census: {} static block(s) from {} archive(s) and {} decoded record(s){} \
                         (vertex {}, fragment {}, geometry {}, compute {}, {} block(s) from {} shader pack(s))",
                        summary.blocks,
                        sources.len(),
                        summary.decoded,
                        if census.reused {
                            ", reused a matching census"
                        } else {
                            ""
                        },
                        summary.stages.get("vertex").copied().unwrap_or(0),
                        summary.stages.get("fragment").copied().unwrap_or(0),
                        summary.stages.get("geometry").copied().unwrap_or(0),
                        summary.stages.get("compute").copied().unwrap_or(0),
                        summary.wishp_blocks,
                        summary.pack_records,
                    );
                    if !summary.collisions.is_empty() {
                        let _ = writeln!(
                            log,
                            "census: {} block(s) have a different control variant in a later archive; the first archive's translation wins (collisions.tsv)",
                            summary.collisions.len()
                        );
                    }
                    // The upstream walk dedupes blocks by code hash across its workers, so for a
                    // code that appears with more than one control record, a record from another
                    // stage can win and translate it under the wrong execution model. The census
                    // is deterministic and keeps the pair whose code and control agree. Adopt that
                    // pair, drop the module the walk translated from the other one, and let the
                    // pass below translate the block again in this run.
                    match crate::setup::archive_shaders::repair_translations(&shader_layout) {
                        Ok(audit) if audit.changed() => {
                            let _ = writeln!(
                                log,
                                "archive: adopted the census control record for {} conflicting block(s) and dropped {} stale translation(s) ({} results row(s)); the census translates them again below",
                                audit.repaired_controls, audit.removed_spv, audit.removed_rows
                            );
                        }
                        Ok(_) => {}
                        Err(detail) => {
                            return Err(fail(
                                SetupFailure::Io,
                                format!(
                                    "could not repair the conflicting shader blocks before translating: {detail}"
                                ),
                            ))
                        }
                    }
                    let pending =
                        crate::setup::shader_census::pending(&census_dir, &shader_layout.cache);
                    if !pending.is_empty() {
                        let _ = writeln!(
                            log,
                            "census: {} statically present block(s) are not in the cache; translating",
                            pending.len()
                        );
                        let command = tools.translate_blocks_command(
                            &python,
                            &shader_layout,
                            &harness,
                            &census_dir,
                            jobs,
                        );
                        let mut finished = false;
                        match self.run_command("shaders", &command, cancel, log, tracker) {
                            Ok(output) => match crate::setup::archive_shaders::parse_block_translation(
                                &output.stdout,
                            ) {
                                crate::setup::archive_shaders::BlockTranslationOutcome::Installed {
                                    translated,
                                    installed,
                                } => {
                                    finished = true;
                                    let _ = writeln!(
                                        log,
                                        "census: translated {installed} of {translated} block(s)"
                                    );
                                }
                                crate::setup::archive_shaders::BlockTranslationOutcome::NothingMissing => {
                                    finished = true;
                                    let _ = writeln!(
                                        log,
                                        "census: every static block is already in the cache"
                                    );
                                }
                                crate::setup::archive_shaders::BlockTranslationOutcome::AllRejected {
                                    translated,
                                    rejected,
                                } => {
                                    finished = true;
                                    let _ = writeln!(
                                        log,
                                        "census: the harness rejected {rejected} of {translated} block(s); they stay out of the cache"
                                    );
                                }
                                crate::setup::archive_shaders::BlockTranslationOutcome::Failed => {
                                    let _ = writeln!(
                                        log,
                                        "census: static block translation failed; the prefill will retry"
                                    );
                                }
                            },
                            Err(error) if error.reason == SetupFailure::Interrupted => {
                                return Err(error)
                            }
                            Err(error) => {
                                let _ = writeln!(
                                    log,
                                    "census: static block translation failed: {}",
                                    error.detail
                                );
                            }
                        }
                        // The translator finished: record what it could not produce. The manifest
                        // then lists verified coverage only, so the resume gate converges instead
                        // of retrying a block the harness rejects on every Setup. A report that
                        // only claims `pending` is empty because the rows were dropped would be a
                        // lie, so the count stays in the log and in `unresolved.tsv`.
                        if finished {
                            match crate::setup::shader_census::prune_unverified(
                                &census_dir,
                                &shader_layout.cache,
                            ) {
                                Ok(moved) if !moved.is_empty() => {
                                    let _ = writeln!(
                                        log,
                                        "census: {} block(s) stay unresolved (runtime translates them on demand)",
                                        moved.len()
                                    );
                                }
                                Ok(_) => {}
                                Err(detail) => {
                                    let _ = writeln!(
                                        log,
                                        "census: could not record the unresolved blocks: {detail}"
                                    );
                                }
                            }
                        }
                    }
                }
                Err(detail) => {
                    let _ = writeln!(
                        log,
                        "census: could not inventory the archive ({detail}); the upstream walk still ran"
                    );
                }
            }
        }

        // Programs are only needed for the optional pipeline precompile. Regenerate them when the
        // archive walk left `files.tsv` but no `programs.bin`.
        if !scanned.programs && shader_layout.files_tsv().is_file() {
            let command = tools.extract_programs_command(&python, &shader_layout, jobs);
            match self.run_command("shaders", &command, cancel, log, tracker) {
                Ok(output) if output.status == 0 => {
                    let _ = writeln!(log, "programs: wrote {}", shader_layout.programs.display());
                }
                Ok(output) => {
                    let _ = writeln!(
                        log,
                        "programs: extraction exited {}; pipeline precompile will be skipped",
                        output.status
                    );
                }
                Err(error) if error.reason == SetupFailure::Interrupted => return Err(error),
                Err(error) => {
                    let _ = writeln!(log, "programs: extraction failed: {}", error.detail);
                }
            }
        }

        // ---- Reject stage-mismatched blocks before the optional prewarm consumes them ---------
        // The upstream walk takes `ctrl[0x56]` as the stage without checking the code's SPH word,
        // and dedupes blocks by code hash across threads, so a record from the other stage can
        // translate a block under the wrong execution model. The driver's compiler faults on the
        // resulting module during the pipeline prewarm. The census only ever lists blocks whose
        // code and control record agree; extend that rule to the walk and inbox blocks, drop the
        // translations that fail it, and remove the program records that name a removed, missing or
        // wrong-stage shader. XB2 keeps its existing path untouched.
        if options.game == crate::game::GameKind::Xc3 {
            match crate::setup::archive_shaders::audit_translations(&shader_layout) {
                Ok(audit) if audit.changed() => {
                    let _ = writeln!(
                        log,
                        "archive: dropped {} translation(s) whose stage disagrees with the census ({} control record(s) adopted from it, {} block(s) with no census pair); {} results row(s) and {} of {} program(s) that name an unusable shader removed",
                        audit.removed_spv,
                        audit.repaired_controls,
                        audit.implausible_blocks,
                        audit.removed_rows,
                        audit.dropped_programs(),
                        audit.programs_before
                    );
                }
                Ok(_) => {}
                Err(detail) => {
                    return Err(fail(
                        SetupFailure::Io,
                        format!(
                            "could not remove the stage-mismatched shader blocks before preparing: {detail}"
                        ),
                    ))
                }
            }
        }

        // ---- Headless discovery: collect the blocks that exist in no archive file -------------
        let logs = layout.platform.logs_dir.clone();
        fs::create_dir_all(&logs).map_err(|error| {
            fail(
                SetupFailure::Io,
                format!("could not create {}: {error}", logs.display()),
            )
        })?;
        let work = crate::setup::archive_shaders::native_work_dir(&request.install_root);
        fs::create_dir_all(&work).map_err(|error| {
            fail(
                SetupFailure::Io,
                format!("could not create {}: {error}", work.display()),
            )
        })?;
        let prefill_log = logs.join("prefill.log");
        // The discovery folder is an inbox, not scratch: a Play session dumps every block the
        // cache cannot translate, and those blocks must survive into the next Setup run. Clearing
        // it here would delete exactly the evidence a run needs to translate next time.
        crate::setup::archive_shaders::ensure_inbox(&shader_layout.missing)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        let queued_before = crate::setup::archive_shaders::compact_missing(&shader_layout.missing)
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        if queued_before > 0 {
            let _ = writeln!(
                log,
                "prefill: {queued_before} previously discovered block(s) are queued for translation"
            );
        }
        // A first complete run needs one bounded headless pass to name the blocks the archive walk
        // cannot reach. A later run already has that complete cache and only drains the discovery
        // inbox Play sessions fill; running the game again here would cost two minutes and collect
        // nothing new, so it is skipped and the queued blocks are translated directly.
        let cache_was_complete = before.native_complete();
        let mut ds_lines = 0usize;
        let blocks;
        if cache_was_complete {
            blocks = crate::setup::archive_shaders::pending_blocks(
                &shader_layout.missing,
                &shader_layout.cache,
            )
            .len();
            let _ = writeln!(
                log,
                "prefill: the cache already carries a complete translation; skipping the headless discovery pass ({queued_before} queued row(s), {blocks} needing translation)"
            );
        } else {
            let exefs = crate::setup::native_artifacts::exefs_for_prefill(&request.install_root);
            for module in ["rtld", "main"] {
                if !exefs.join(module).is_file() {
                    return Err(fail(
                        SetupFailure::DumpInvalid,
                        format!(
                            "the ExeFS the prefill loads from is incomplete ({} missing in {})",
                            module,
                            exefs.display()
                        ),
                    ));
                }
            }
            // The XB2 build script creates the literal `work/native/exefs\<module>` links the bare
            // `--exefs exefs` boot opens. The XB3 boot takes the absolute `build/exefs-patched`
            // directory instead, so it needs no link repair; creating them would be harmless but
            // the command must not depend on them.
            if !matches!(
                options.game,
                crate::game::GameKind::Xc3 | crate::game::GameKind::Xcx
            ) {
                crate::backend::native_linux::ensure_native_exefs_links(&exefs, &work)
                    .map_err(|detail| fail(SetupFailure::Io, detail))?;
            }
            let prefill = if options.game == crate::game::GameKind::Xc3 {
                crate::setup::archive_shaders::xb3_native_run_command(
                    &request.install_root,
                    &exe,
                    &prefill_log,
                    true,
                    false,
                )
            } else if options.game == crate::game::GameKind::Xcx {
                crate::setup::xcx::xcx_native_run_command(
                    &request.install_root,
                    &exe,
                    &prefill_log,
                    true,
                    false,
                )
            } else {
                crate::setup::archive_shaders::native_run_command(
                    &request.install_root,
                    &exe,
                    &prefill_log,
                    true,
                    false,
                )
            };
            let _ = writeln!(
                log,
                "prefill: running the game headless for up to 120 s to name the blocks no file contains"
            );
            let started = Instant::now();
            let mut seen = 0usize;
            let mut log_position = 0u64;
            let mut last_activity = started;
            // XBX appends a pipeline key for every draw state it reaches. Keep the bounded pass
            // alive while that file grows: the offline preparation uses those keys to precompile
            // before Play, so an early settle would leave the menu and loading states to the first
            // session. The pass still stops at 120 s and after 6 s without new work.
            let key_file = (options.game == crate::game::GameKind::Xcx).then(|| {
                crate::setup::prepare_signature::prepare_paths(options.game, &request.install_root)
                    .0
            });
            let mut key_bytes = key_file
                .as_ref()
                .and_then(|path| fs::metadata(path).ok())
                .map(|meta| meta.len())
                .unwrap_or(0);
            let mut keys_grew = false;
            // XBX reaches its loading and title screens after the boot draw. The reference run
            // requested 3,248 shaders in 90 s without input, while a 12 s pass requested 2,106.
            // Keep the first pass alive long enough to record the states behind those screens; the
            // 120 s bound and the 6 s quiet rule still end it earlier or later.
            let minimum = if options.game == crate::game::GameKind::Xcx {
                Duration::from_secs(45)
            } else {
                Duration::from_secs(12)
            };
            let mut settle = || {
                let blocks =
                    crate::setup::archive_shaders::count_missing_blocks(&shader_layout.missing);
                if blocks != seen {
                    seen = blocks;
                    last_activity = Instant::now();
                }
                let ds =
                    crate::setup::archive_shaders::read_ds_debug(&prefill_log, &mut log_position);
                if ds > 0 {
                    ds_lines += ds;
                    last_activity = Instant::now();
                }
                if let Some(path) = key_file.as_ref() {
                    let bytes = fs::metadata(path)
                        .map(|meta| meta.len())
                        .unwrap_or(key_bytes);
                    if bytes != key_bytes {
                        key_bytes = bytes;
                        keys_grew = true;
                        last_activity = Instant::now();
                    }
                }
                (seen > 0 || ds_lines > 0 || keys_grew)
                    && started.elapsed() >= minimum
                    && last_activity.elapsed() >= Duration::from_secs(6)
            };
            let run = self.runner.run_bounded(
                &prefill,
                cancel,
                Duration::from_secs(120),
                &mut settle,
                log,
            );
            let run = match run {
                Ok(run) => run,
                Err(_detail) if cancel.is_cancelled() => {
                    return Err(interrupted(
                        "shaders",
                        &request.install_root,
                        "cancelled while the headless prefill was running",
                    ))
                }
                Err(detail) => {
                    return Err(fail(
                        SetupFailure::ProcessFailed,
                        format!(
                            "the native headless prefill could not run: {detail} (log {})",
                            prefill_log.display()
                        ),
                    ))
                }
            };
            if let Some(path) = key_file.as_ref() {
                let _ = writeln!(
                    log,
                    "prefill: pipeline key file {} ({} bytes{})",
                    path.display(),
                    key_bytes,
                    if keys_grew {
                        ", grew during the pass"
                    } else {
                        ""
                    }
                );
            }
            let block_files =
                crate::setup::archive_shaders::count_missing_blocks(&shader_layout.missing);
            blocks = crate::setup::archive_shaders::compact_missing(&shader_layout.missing)
                .map_err(|detail| fail(SetupFailure::Io, detail))?;
            if block_files > blocks {
                let _ = writeln!(
                    log,
                    "prefill: {} block file(s) have no manifest row and cannot be translated; the runtime writes one with every discovery",
                    block_files - blocks
                );
            }
            let _ = writeln!(
                log,
                "prefill: {} block(s), {} ds_debug line(s), ended {:?} (status {})",
                blocks, ds_lines, run.stop, run.output.status
            );
            if blocks == 0 && ds_lines == 0 {
                if run.stop == crate::setup::native_link::BoundedStop::Completed
                    && run.output.status != 0
                {
                    // A crash before any block is usually the missing launch switch set, not a
                    // complete cache: name the runtime's own crash line instead of the exit status
                    // alone. The full log stays the authority.
                    let crash = crate::setup::archive_shaders::prefill_crash_note(&prefill_log)
                        .map(|note| format!(": {note}"))
                        .unwrap_or_default();
                    return Err(process_error(
                        "shaders",
                        &request.install_root,
                        &run.output,
                        SetupFailure::ProcessFailed,
                        &format!(
                            "the native headless prefill exited non-zero without naming a block{crash}; see {}",
                            prefill_log.display()
                        ),
                    ));
                }
                if run.stop == crate::setup::native_link::BoundedStop::TimedOut {
                    // Upstream's `prefill_package` contract: a healthy run that names no block in
                    // 120 s has nothing missing (the cache already carries the runtime-generated
                    // blocks, for example after an interrupted setup translated them). Only a run
                    // that actually died, or that never reached the renderer, may fail here; the
                    // exit-4 crash above is caught before this branch.
                    if let Some(note) =
                        crate::setup::archive_shaders::prefill_timeout_note(&prefill_log)
                    {
                        return Err(fail(
                            SetupFailure::ProcessFailed,
                            format!(
                                "the native headless prefill ran for 120 s without naming a block: {note}; see {}",
                                prefill_log.display()
                            ),
                        ));
                    }
                    let _ = writeln!(
                        log,
                        "prefill: the 120 s cap expired with no block named and no failure in the log; the cache already has the runtime-generated blocks"
                    );
                }
            }
        }
        let mut translated_blocks = 0usize;
        let mut remaining_blocks = 0usize;
        if blocks == 0 && ds_lines == 0 {
            // Drop rows whose `.spv` an earlier run already installed so the inbox stays a queue
            // of work, not an append-only log.
            let _ = crate::setup::archive_shaders::prune_translated(
                &shader_layout.missing,
                &shader_layout.cache,
            );
            crate::setup::archive_shaders::write_prefilled(
                &request.install_root,
                if cache_was_complete {
                    "0 collected: the cache was already complete"
                } else {
                    "0 collected: nothing was missing"
                },
            )
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
            let _ = writeln!(
                log,
                "prefill: no runtime-generated block was missing; the archive cache is complete"
            );
        } else {
            let mut installed = 0usize;
            if blocks > 0 {
                let command = tools.translate_blocks_command(
                    &python,
                    &shader_layout,
                    &harness,
                    &shader_layout.missing,
                    jobs,
                );
                let output = self.run_command("shaders", &command, cancel, log, tracker)?;
                match crate::setup::archive_shaders::parse_block_translation(&output.stdout) {
                    crate::setup::archive_shaders::BlockTranslationOutcome::Installed {
                        translated,
                        installed: copied,
                    } => {
                        installed = copied;
                        let _ = writeln!(
                            log,
                            "prefill: translated {copied} of {translated} queued block(s)"
                        );
                    }
                    crate::setup::archive_shaders::BlockTranslationOutcome::NothingMissing => {
                        let _ =
                            writeln!(log, "prefill: every queued block is already in the cache");
                    }
                    crate::setup::archive_shaders::BlockTranslationOutcome::AllRejected {
                        translated,
                        rejected,
                    } => {
                        // `build_cache.py` exits 5 whenever nothing was installed, which is its
                        // guard against a silently broken translator. That is the wrong verdict
                        // when the harness *did* run every block and rejected all of them: the
                        // retail corpus contains instruction forms the shared translator does not
                        // implement yet, and once the archive half is complete those are the only
                        // blocks the prefill collects. The row's own status is the authority: only
                        // `unsupported` is tolerated (a harness gap that leaves the shader
                        // unlinked); `exception`/`invalid`/`timeout` still fail the step.
                        let rows = crate::setup::archive_shaders::rejected_block_rows(
                            &shader_layout.block_stage_results(),
                        );
                        let tolerated = !rows.is_empty()
                            && rows.iter().all(|(_, status, _)| status == "unsupported");
                        for (hash, status, message) in &rows {
                            let _ = writeln!(
                                log,
                                "prefill: block {hash} not translated ({status}){}{}",
                                if message.is_empty() { "" } else { ": " },
                                message
                            );
                        }
                        if !tolerated {
                            return Err(process_error(
                                "shaders",
                                &request.install_root,
                                &output,
                                SetupFailure::ProcessFailed,
                                "the queued runtime-generated blocks did not translate",
                            ));
                        }
                        let _ = writeln!(
                            log,
                            "prefill: the harness does not implement an instruction form in {rejected} of {translated} queued block(s); they stay queued and unlinked"
                        );
                    }
                    crate::setup::archive_shaders::BlockTranslationOutcome::Failed => {
                        return Err(process_error(
                            "shaders",
                            &request.install_root,
                            &output,
                            SetupFailure::ProcessFailed,
                            "the queued runtime-generated blocks did not translate",
                        ));
                    }
                }
            }
            // Only blocks that produced a `.spv` leave the queue; a rejected block keeps its
            // code/control pair so the next run (or a fixed harness) can retry it.
            translated_blocks = installed;
            let remaining = match crate::setup::archive_shaders::prune_translated(
                &shader_layout.missing,
                &shader_layout.cache,
            ) {
                Ok((_, remaining)) => remaining,
                Err(detail) => {
                    let _ = writeln!(
                        log,
                        "prefill: could not prune the discovery inbox: {detail}"
                    );
                    crate::setup::archive_shaders::pending_blocks(
                        &shader_layout.missing,
                        &shader_layout.cache,
                    )
                    .len()
                }
            };
            remaining_blocks = remaining;
            if let Some(command) = tools.retype_ds_samplers_command(&python, &shader_layout) {
                match self.run_command("shaders", &command, cancel, log, tracker) {
                    Ok(output) if output.status == 0 => {
                        let _ = writeln!(
                            log,
                            "prefill: stencil-plane samplers retyped from the ds_debug lines"
                        );
                    }
                    Ok(_) => {
                        let _ = writeln!(log, "prefill: no stencil sampler needed retyping");
                    }
                    Err(error) if error.reason == SetupFailure::Interrupted => return Err(error),
                    Err(error) => {
                        let _ =
                            writeln!(log, "prefill: ds sampler retype failed: {}", error.detail);
                    }
                }
            } else {
                let _ = writeln!(
                    log,
                    "prefill: the payload has no tools/shader/patch_ds_samplers.py; stencil samplers stay as they are"
                );
            }
            crate::setup::archive_shaders::write_prefilled(
                &request.install_root,
                &format!(
                    "{installed} block(s) translated; {remaining} still queued for a later run"
                ),
            )
            .map_err(|detail| fail(SetupFailure::Io, detail))?;
        }

        // ---- Optional bounded headless discovery (opt-in; supplementary, non-fatal) -------
        // A scripted pass is the only way Setup can learn the raster states and runtime-only programs a Play session draws before the
        // pipeline precompile below. It never runs unless the install opts in (`work/native/discovery.nxs` or `XC2_DISCOVERY_SCRIPT`),
        // so a Setup run never requires walking the game. The pass loads a scratch copy of the save and is bounded to 90 s.
        if let Some(script) = crate::setup::archive_shaders::discovery_script(&request.install_root)
        {
            let discovery_log = logs.join("discovery.log");
            let signature = crate::setup::archive_shaders::discovery_signature(
                &request.install_root,
                &exe,
                &script,
            );
            let stamp_path = crate::setup::archive_shaders::discovery_stamp(&request.install_root);
            let previous = fs::read_to_string(&stamp_path).unwrap_or_default();
            if previous.lines().next().map(str::trim) == Some(signature.as_str()) {
                let _ = writeln!(
                    log,
                    "discovery: the save, script and build are unchanged since the last pass; skipping it"
                );
            } else {
                let save_copy =
                    crate::setup::archive_shaders::discovery_save_dir(&request.install_root);
                let source_save = request.install_root.join("save");
                match crate::setup::archive_shaders::refresh_discovery_save(
                    &source_save,
                    &save_copy,
                ) {
                    Ok(copied) => {
                        if let Some(parent) = discovery_log.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let command = crate::setup::archive_shaders::discovery_run_command(
                            &request.install_root,
                            &exe,
                            &discovery_log,
                            &script,
                            &save_copy,
                            options.game,
                        );
                        let _ = writeln!(
                            log,
                            "discovery: running the opt-in script {} headless on a {copied}-file save copy, up to 90 s",
                            script.display()
                        );
                        match self.runner.run_bounded(
                            &command,
                            cancel,
                            Duration::from_secs(90),
                            &mut || false,
                            log,
                        ) {
                            Ok(run) => {
                                let _ = writeln!(
                                    log,
                                    "discovery: ended {:?} (status {}); the keys it appended feed the pipeline precompile below",
                                    run.stop, run.output.status
                                );
                                let stamp = format!(
                                    "{signature}\nstatus={}\nstop={:?}\n",
                                    run.output.status, run.stop
                                );
                                let _ = fs::write(&stamp_path, stamp);
                            }
                            Err(_detail) if cancel.is_cancelled() => {
                                return Err(interrupted(
                                    "shaders",
                                    &request.install_root,
                                    "cancelled during the discovery pass",
                                ))
                            }
                            Err(detail) => {
                                let _ =
                                    writeln!(log, "discovery: could not run (non-fatal): {detail}");
                            }
                        }
                    }
                    Err(detail) => {
                        let _ = writeln!(
                            log,
                            "discovery: could not prepare the save copy (non-fatal): {detail}"
                        );
                    }
                }
            }
        }

        // ---- Optional pipeline precompile (non-fatal; the runtime retries on launch) ----------
        // A block the discovery pass just translated can fail the same stage check as the archive
        // walk, and a full translation rebuilds `programs.bin` from the archive. Audit the result
        // again, so the prewarm never sees a record that names a removed, missing or wrong-stage
        // shader.
        if options.game == crate::game::GameKind::Xc3 {
            match crate::setup::archive_shaders::audit_translations(&shader_layout) {
                Ok(audit) if audit.changed() => {
                    let _ = writeln!(
                        log,
                        "pipeline: dropped {} more translation(s) whose stage disagrees with the census ({} control record(s) adopted, {} block(s) with no census pair); {} results row(s) and {} of {} program(s) removed before the prewarm",
                        audit.removed_spv,
                        audit.repaired_controls,
                        audit.implausible_blocks,
                        audit.removed_rows,
                        audit.dropped_programs(),
                        audit.programs_before
                    );
                }
                Ok(_) => {}
                Err(detail) => {
                    return Err(fail(
                        SetupFailure::Io,
                        format!(
                            "could not audit the translated blocks before the pipeline precompile: {detail}"
                        ),
                    ))
                }
            }
        }
        if shader_layout.programs.is_file() {
            let prepare_log = logs.join("prepare.log");
            // The runtime's own marker check (`prepare_state_ready`) compares its device/key
            // signature. It cannot notice that a persisted `pipeline_cache.bin` the marker was
            // written for has since disappeared, and a changed launcher input such as a relinked
            // executable must still rebuild instead of letting the runtime stamp the stale marker.
            let missing_cache = crate::setup::prepare_signature::pipeline_cache_missing(
                options.game,
                &request.install_root,
            );
            let readiness = crate::setup::prepare_signature::readiness(
                options.game,
                &request.install_root,
                &exe,
            );
            let stale_inputs = matches!(
                &readiness,
                crate::setup::prepare_signature::PrepareReadiness::Stale(_)
                    | crate::setup::prepare_signature::PrepareReadiness::InvalidState(_)
            );
            let mut forced = missing_cache || stale_inputs;
            if missing_cache {
                let _ = writeln!(
                    log,
                    "pipeline: the persisted pipeline cache is missing; forcing a prepare rebuild"
                );
            } else if stale_inputs {
                let _ = writeln!(
                    log,
                    "pipeline: preparation inputs are stale ({readiness}); forcing a prepare rebuild"
                );
            }
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                let prepare = if options.game == crate::game::GameKind::Xc3 {
                    crate::setup::archive_shaders::xb3_prepare_command(
                        &request.install_root,
                        &exe,
                        &prepare_log,
                        forced,
                    )
                } else if options.game == crate::game::GameKind::Xcx {
                    crate::setup::xcx::xcx_prepare_command(
                        &request.install_root,
                        &exe,
                        &prepare_log,
                        forced,
                    )
                } else {
                    crate::setup::archive_shaders::native_prepare_command(
                        &request.install_root,
                        &exe,
                        &prepare_log,
                        forced,
                    )
                };
                match self.runner.run_bounded(
                    &prepare,
                    cancel,
                    Duration::from_secs(300),
                    &mut || false,
                    log,
                ) {
                    Ok(run) if run.output.status == 0 => {
                        // The runtime only exits 0 when it finished without a failed part, but the
                        // launcher still refuses to stamp a marker whose counts disagree. A
                        // successful run records the input identity so the next resume can prove
                        // this exact preparation is still the current one.
                        match crate::setup::prepare_signature::write_signature(
                            options.game,
                            &request.install_root,
                            &exe,
                        ) {
                            Ok(inputs) => {
                                let _ = writeln!(
                                    log,
                                    "pipeline: precompiled the GPU pipeline cache from {} (programs {} bytes, key file {}, salt {:?}, cache {})",
                                    shader_layout.programs.display(),
                                    inputs.programs,
                                    inputs.key_file,
                                    inputs.salt,
                                    inputs.pipeline_cache
                                );
                            }
                            Err(detail) => {
                                return Err(fail(
                                    SetupFailure::ProcessFailed,
                                    format!(
                                        "the pipeline precompile exited 0 without a finished prepare.state: {detail}"
                                    ),
                                ));
                            }
                        }
                        break;
                    }
                    Ok(run) => {
                        let crashed = run.stop == crate::setup::native_link::BoundedStop::Completed
                            && attempt == 1;
                        if crashed {
                            // One bounded retry: a driver fault can leave the process with no
                            // marker, and re-auditing first removes any program the first pass
                            // had not seen. A timeout is not retried; the runtime prepares on
                            // launch and the translated cache stays playable.
                            let _ = writeln!(
                                log,
                                "pipeline: precompile attempt {attempt} exited {}; re-auditing and retrying once with a forced prepare",
                                run.output.status
                            );
                            if options.game == crate::game::GameKind::Xc3 {
                                let _ = crate::setup::archive_shaders::audit_translations(
                                    &shader_layout,
                                );
                            }
                            forced = true;
                            continue;
                        }
                        let reason = match run.stop {
                            crate::setup::native_link::BoundedStop::TimedOut => {
                                "the optional prewarm exceeded its 300 s bound".to_string()
                            }
                            _ => format!("the optional prewarm exited {}", run.output.status),
                        };
                        let _ = writeln!(
                            log,
                            "pipeline: {reason} (non-fatal; the runtime prepares on launch)"
                        );
                        if let Err(detail) = crate::setup::prepare_signature::write_failure(
                            options.game,
                            &request.install_root,
                            &exe,
                            &reason,
                        ) {
                            let _ = writeln!(
                                log,
                                "pipeline: could not record the pending prewarm: {detail}"
                            );
                        }
                        break;
                    }
                    Err(_detail) if cancel.is_cancelled() => {
                        return Err(interrupted(
                            "shaders",
                            &request.install_root,
                            "cancelled during the pipeline precompile",
                        ))
                    }
                    Err(detail) => {
                        let _ = writeln!(
                            log,
                            "pipeline: precompile could not run (non-fatal): {detail}"
                        );
                        if let Err(write) = crate::setup::prepare_signature::write_failure(
                            options.game,
                            &request.install_root,
                            &exe,
                            &detail,
                        ) {
                            let _ = writeln!(
                                log,
                                "pipeline: could not record the pending prewarm: {write}"
                            );
                        }
                        break;
                    }
                }
            }
        }

        let complete = crate::setup::archive_shaders::scan_layout(&shader_layout);
        if !complete.native_complete() {
            return Err(fail(
                SetupFailure::ProcessFailed,
                format!(
                    "the native shader step left an incomplete cache ({} .spv, {} results row(s), {} orphan(s), results.tsv {}, prefilled {}); the next run will resume",
                    complete.spv, complete.rows, complete.orphans, complete.results, complete.prefilled
                ),
            ));
        }
        Ok(format!(
            "native shaders: {} translated shader(s), {} runtime-discovered block(s) translated, {} still queued; no Proton/UMU involved",
            complete.spv, translated_blocks, remaining_blocks
        ))
    }

    /// XB1 DE's pipeline steps. The import itself is performed by the `.nup` importer, so
    /// `ingest` only proves the imported payload. `lift` stages the patched ExeFS the native
    /// build script reads (IPS before lift), `link` runs that script, and `done` proves the
    /// executable against the native manifest. The pinned XC2 engine is never borrowed: its
    /// `bf2.ard` ingest, XC2 lifter and Windows `launch.env` are not evidence for this title.
    fn run_native_xb1_step(
        &self,
        id: &'static str,
        request: &SetupRequest,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                id,
                &request.install_root,
                "cancelled before the XB1 step",
            ));
        }
        if id == "ingest" {
            if ingest_complete(&request.install_root, crate::game::GameKind::Xc1) {
                let _ = writeln!(
                    log,
                    "XB1 ingest: the install root already exposes the program ExeFS and program-0 RomFS"
                );
                return Ok(
                    "XB1 DE input is present: program ExeFS modules and program-0 RomFS".into(),
                );
            }
            let _ = writeln!(
                log,
                "XB1 ingest: resolving the program ExeFS and program-0 RomFS from the imported dump"
            );
            let report = crate::setup::xb1::xb1_ingest(&request.install_root, &request.input)
                .map_err(|detail| SetupError {
                    step: "ingest",
                    reason: SetupFailure::DumpInvalid,
                    detail,
                    log_path: setup_log_path(&request.install_root),
                })?;
            let _ = writeln!(
                log,
                "XB1 ingest: exefs source {}, romfs source {}; links created: {}",
                report.exefs_source.display(),
                report.romfs_source.display(),
                if report.created.is_empty() {
                    "none (already present)".to_string()
                } else {
                    report.created.join(", ")
                }
            );
            return Ok(format!(
                "XB1 ingest: {} and {} exposed at the install root (no copy, no re-extraction)",
                report.exefs_source.display(),
                report.romfs_source.display()
            ));
        }
        let fail = |reason: SetupFailure, detail: String| SetupError {
            step: id,
            reason,
            detail,
            log_path: setup_log_path(&request.install_root),
        };

        if id == "lift" {
            // Render the runtime paths before staging: `exefs_patch.py` reads `[mods] order` from
            // this ini, and the link reads the staged modules relative to the install root.
            if let Some(path) = crate::setup::xb1::ensure_xb1_nxrt_ini(&request.install_root)
                .map_err(|detail| fail(SetupFailure::Io, detail))?
            {
                let _ = writeln!(log, "XB1 lift: wrote {}", path.display());
            }
            let paths = crate::setup::xb1::Xb1Paths::new(&request.install_root);
            let translation_enabled =
                crate::mods::state::read_mods_state(&paths.ini).enabled("UNBURGER");
            if crate::setup::xb1::xb1_patch_present(&paths.mods) && translation_enabled {
                let command = crate::setup::xb1::xb1_staging_command(
                    &request.python,
                    &request.payload_root,
                    &request.install_root,
                )
                .ok_or_else(|| {
                    fail(
                        SetupFailure::ManifestMismatch,
                        format!(
                            "ExeFS patches are staged under {} but the payload {} has no tools/mods/exefs_patch.py; the staged translation cannot be applied",
                            paths.mods.display(),
                            request.payload_root.display()
                        ),
                    )
                })?;
                let _ = writeln!(log, "XB1 lift: staging {}", paths.patched_exefs.display());
                let output = self.run_command("lift", &command, cancel, log, tracker)?;
                if output.status != 0 {
                    return Err(process_error(
                        "lift",
                        &request.install_root,
                        &output,
                        SetupFailure::ProcessFailed,
                        "applying the staged ExeFS patches failed",
                    ));
                }
                // The patcher deletes its output when no enabled patch matched. A staged
                // translation that silently fell back to vanilla would link the wrong bytes, so a
                // requested patch must leave an active state.
                let active = fs::read_to_string(paths.patched_exefs.join("m3_state.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|value| value.get("active").and_then(serde_json::Value::as_bool))
                    .unwrap_or(false);
                if !active {
                    return Err(fail(
                        SetupFailure::ManifestMismatch,
                        "ExeFS patches are staged under mods/ but none matched this ExeFS build; the translation cannot be applied and Setup will not link vanilla bytes silently"
                            .into(),
                    ));
                }
            } else {
                crate::setup::xb1::stage_xb1_vanilla_exefs(&request.install_root)
                    .map_err(|detail| fail(SetupFailure::Io, detail))?;
                let _ = writeln!(
                    log,
                    "XB1 lift: {} the vanilla modules to {}",
                    if crate::setup::xb1::xb1_patch_present(&paths.mods) {
                        "UNBURGER is installed but disabled; copied"
                    } else {
                        "no ExeFS patch is staged; copied"
                    },
                    paths.patched_exefs.display()
                );
            }
            if !crate::setup::xb1::xb1_patched_exefs_complete(&request.install_root) {
                return Err(fail(
                    SetupFailure::IncompleteLift,
                    format!(
                        "{} is missing one or more modules or m3_state.json after staging",
                        paths.patched_exefs.display()
                    ),
                ));
            }
            let _ = writeln!(
                log,
                "XB1 lift: the staged ExeFS is the lift input; build_native_boot.sh lifts it during the link"
            );
            return Ok("XB1 lift inputs staged (build/exefs-patched)".into());
        }

        if id == "done" {
            if let Some(path) = crate::setup::xb1::ensure_xb1_nxrt_ini(&request.install_root)
                .map_err(|detail| fail(SetupFailure::Io, detail))?
            {
                let _ = writeln!(log, "XB1 done: wrote {}", path.display());
            }
            if !crate::setup::xb1::xb1_native_ready(&request.install_root) {
                return Err(fail(
                    SetupFailure::ManifestMismatch,
                    format!(
                        "{} is missing or does not match its native manifest; finish the native link",
                        crate::setup::xb1::XB1_EXECUTABLE
                    ),
                ));
            }
            if !crate::setup::xb1::xb1_lift_current(&request.install_root) {
                return Err(fail(
                    SetupFailure::IncompleteLift,
                    "the recorded XB1 lift no longer describes the staged ExeFS and sites; run the link again".into(),
                ));
            }
            return Ok(format!(
                "XB1 native install complete: {} verified against {}",
                crate::setup::xb1::XB1_EXECUTABLE,
                crate::setup::xb1::XB1_NATIVE_MANIFEST_REL
            ));
        }

        let _ = writeln!(log, "XB1 {id}: no runtime adapter handles this step");
        Err(fail(
            SetupFailure::ProcessFailed,
            format!("XB1 DE has no step implementation for `{id}`"),
        ))
    }

    /// XBX's ingest, staging and finalisation. It proves the profile's four ExeFS modules,
    /// `main` Build ID and `sts.ard`, exposes them at the install root, stages the ExeFS the
    /// native build script reads, and verifies the native link one last time.
    fn run_native_xcx_step(
        &self,
        id: &'static str,
        request: &SetupRequest,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                id,
                &request.install_root,
                "cancelled before the XBX step",
            ));
        }
        if id == "ingest" {
            if ingest_complete(&request.install_root, crate::game::GameKind::Xcx) {
                let _ = writeln!(
                    log,
                    "XBX ingest: the install root already exposes the ExeFS and RomFS"
                );
                return Ok("XBX input is present: ExeFS modules and romfs/sts.ard".into());
            }
            let _ = writeln!(
                log,
                "XBX ingest: resolving the ExeFS and RomFS from the imported dump"
            );
            let report = crate::setup::xcx::xcx_ingest(&request.install_root, &request.input)
                .map_err(|detail| SetupError {
                    step: "ingest",
                    reason: SetupFailure::DumpInvalid,
                    detail,
                    log_path: setup_log_path(&request.install_root),
                })?;
            let _ = writeln!(
                log,
                "XBX ingest: exefs source {}, romfs source {}; links created: {}",
                report.exefs_source.display(),
                report.romfs_source.display(),
                if report.created.is_empty() {
                    "none (already present)".to_string()
                } else {
                    report.created.join(", ")
                }
            );
            return Ok(format!(
                "XBX ingest: {} and {} exposed at the install root (no copy, no re-extraction)",
                report.exefs_source.display(),
                report.romfs_source.display()
            ));
        }
        let fail = |reason: SetupFailure, detail: String| SetupError {
            step: id,
            reason,
            detail,
            log_path: setup_log_path(&request.install_root),
        };

        if id == "lift" {
            if let Some(path) = crate::setup::xcx::ensure_xcx_nxrt_ini(&request.install_root)
                .map_err(|detail| fail(SetupFailure::Io, detail))?
            {
                let _ = writeln!(log, "XBX lift: wrote {}", path.display());
            }
            let paths = crate::setup::xcx::XcxPaths::new(&request.install_root);
            let translation_enabled =
                crate::mods::state::read_mods_state(&paths.ini).enabled("UNBURGER");
            if crate::setup::xcx::xcx_patch_present(&paths.mods) && translation_enabled {
                let command = crate::setup::xcx::xcx_staging_command(
                    &request.python,
                    &request.payload_root,
                    &request.install_root,
                )
                .ok_or_else(|| {
                    fail(
                        SetupFailure::ManifestMismatch,
                        format!(
                            "ExeFS patches are staged under {} but the payload {} has no tools/mods/exefs_patch.py; the staged translation cannot be applied",
                            paths.mods.display(),
                            request.payload_root.display()
                        ),
                    )
                })?;
                let _ = writeln!(log, "XBX lift: staging {}", paths.patched_exefs.display());
                let output = self.run_command("lift", &command, cancel, log, tracker)?;
                if output.status != 0 {
                    return Err(process_error(
                        "lift",
                        &request.install_root,
                        &output,
                        SetupFailure::ProcessFailed,
                        "applying the staged ExeFS patches failed",
                    ));
                }
                let active = fs::read_to_string(paths.patched_exefs.join("m3_state.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|value| value.get("active").and_then(serde_json::Value::as_bool))
                    .unwrap_or(false);
                if !active {
                    return Err(fail(
                        SetupFailure::ManifestMismatch,
                        "ExeFS patches are staged under mods/ but none matched this ExeFS build; the translation cannot be applied and Setup will not link vanilla bytes silently"
                            .into(),
                    ));
                }
            } else {
                crate::setup::xcx::stage_xcx_vanilla_exefs(&request.install_root)
                    .map_err(|detail| fail(SetupFailure::Io, detail))?;
                let _ = writeln!(
                    log,
                    "XBX lift: {} the vanilla modules to {}",
                    if crate::setup::xcx::xcx_patch_present(&paths.mods) {
                        "UNBURGER is installed but disabled; copied"
                    } else {
                        "no ExeFS patch is staged; copied"
                    },
                    paths.patched_exefs.display()
                );
            }
            if !crate::setup::xcx::xcx_patched_exefs_complete(&request.install_root) {
                return Err(fail(
                    SetupFailure::IncompleteLift,
                    format!(
                        "{} is missing one or more modules or m3_state.json after staging",
                        paths.patched_exefs.display()
                    ),
                ));
            }
            let _ = writeln!(
                log,
                "XBX lift: the staged ExeFS is the lift input; build_native_boot.sh lifts it during the link"
            );
            return Ok("XBX lift inputs staged (build/exefs-patched)".into());
        }

        if id == "done" {
            if let Some(path) = crate::setup::xcx::ensure_xcx_nxrt_ini(&request.install_root)
                .map_err(|detail| fail(SetupFailure::Io, detail))?
            {
                let _ = writeln!(log, "XBX done: wrote {}", path.display());
            }
            if !crate::setup::xcx::xcx_native_ready(&request.install_root) {
                return Err(fail(
                    SetupFailure::ManifestMismatch,
                    format!(
                        "{} is missing or does not match its native manifest; finish the native link",
                        crate::setup::xcx::XCX_EXECUTABLE
                    ),
                ));
            }
            if !crate::setup::xcx::xcx_lift_current(&request.install_root) {
                return Err(fail(
                    SetupFailure::IncompleteLift,
                    "the recorded XBX lift no longer describes the staged ExeFS and sites; run the link again".into(),
                ));
            }
            return Ok(format!(
                "XBX native install complete: {} verified against {}",
                crate::setup::xcx::XCX_EXECUTABLE,
                crate::setup::xcx::XCX_NATIVE_MANIFEST_REL
            ));
        }

        let _ = writeln!(log, "XBX {id}: no runtime adapter handles this step");
        Err(fail(
            SetupFailure::ProcessFailed,
            format!("XBX has no step implementation for `{id}`"),
        ))
    }

    /// XB3's ingest step. It proves the profile's ExeFS and `bf3.ard`, then exposes them at the
    /// install root as read-only directory links. It never runs the pinned XC2 engine, whose
    /// `step_ingest`/`find_romfs` only knows `bf2.ard`, and never copies or re-extracts the dump.
    fn run_native_xb3_ingest(
        &self,
        request: &SetupRequest,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<String, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                "ingest",
                &request.install_root,
                "cancelled before the XB3 ingest",
            ));
        }
        let _ = writeln!(
            log,
            "XB3 ingest: resolving the profile ExeFS and RomFS (bf3.ard) from the selected dump"
        );
        let report = crate::setup::xb3::xb3_ingest(&request.install_root, &request.input).map_err(
            |detail| SetupError {
                step: "ingest",
                reason: SetupFailure::DumpInvalid,
                detail,
                log_path: setup_log_path(&request.install_root),
            },
        )?;
        let _ = writeln!(
            log,
            "XB3 ingest: exefs source {}, romfs source {} ({}); links created: {}",
            report.exefs_source.display(),
            report.romfs_source.display(),
            crate::setup::xb3::profile()
                .romfs_archive
                .unwrap_or("archive"),
            if report.created.is_empty() {
                "none (already present)".to_string()
            } else {
                report.created.join(", ")
            }
        );
        Ok(format!(
            "XB3 ingest: {} and {} exposed at the install root (no copy, no re-extraction)",
            report.exefs_source.display(),
            report.romfs_source.display()
        ))
    }

    /// XB3's `done` step. XB3 has no Windows `launch.env`; its native boot environment is built by
    /// the planner. The shared `nxrt.ini` still has to exist for the settings page and the runtime,
    /// so render it from the payload template (or complete a minimal one the UNBURGER step wrote)
    /// and verify the native link one last time.
    fn run_native_xb3_done(
        &self,
        request: &SetupRequest,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<String, SetupError> {
        if cancel.is_cancelled() {
            return Err(interrupted(
                "done",
                &request.install_root,
                "cancelled before the XB3 finalisation",
            ));
        }
        if !crate::setup::xb3::xb3_native_ready(&request.install_root) {
            return Err(SetupError {
                step: "done",
                reason: SetupFailure::ManifestMismatch,
                detail: format!(
                    "the XB3 native link is not ready: {} or {} is missing",
                    request
                        .install_root
                        .join(crate::setup::xb3::XB3_EXECUTABLE)
                        .display(),
                    request
                        .install_root
                        .join(crate::setup::xb3::XB3_NATIVE_MANIFEST_REL)
                        .display()
                ),
                log_path: setup_log_path(&request.install_root),
            });
        }
        let ini =
            crate::setup::xb3::ensure_xb3_nxrt_ini(&request.install_root, &request.payload_root)
                .map_err(|detail| SetupError {
                    step: "done",
                    reason: SetupFailure::InvalidLayout,
                    detail,
                    log_path: setup_log_path(&request.install_root),
                })?;
        match ini {
            Some(path) => {
                let _ = writeln!(log, "XB3 done: wrote {}", path.display());
            }
            None => {
                let _ = writeln!(
                    log,
                    "XB3 done: {} already carries the profile paths; left as it is",
                    request.install_root.join("nxrt.ini").display()
                );
            }
        }
        Ok(
            "XB3 done: native xc3_boot + manifest verified, nxrt.ini ready (no launch.env needed)"
                .into(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_upstream_step(
        &self,
        id: &'static str,
        request: &SetupRequest,
        options: &SetupRunOptions,
        jobs: u32,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<String, SetupError> {
        // `translation` is launcher-owned and never an upstream step. When the player selected it,
        // the lift must consume the IPS-patched ExeFS staging copy; never lift the vanilla tree
        // because the translation step was skipped or failed.
        if id == "lift" && options.translation {
            let patched = request
                .install_root
                .join("build")
                .join("exefs-patched")
                .join("m3_state.json");
            if !patched.is_file() {
                let detail = format!(
                    "the translation stage is selected but {} is missing; lift will not run on an unpatched ExeFS",
                    patched.display()
                );
                let _ = writeln!(log, "lift not run: {detail}");
                return Err(SetupError {
                    step: "lift",
                    reason: SetupFailure::TranslationUnavailable,
                    detail,
                    log_path: setup_log_path(&request.install_root),
                });
            }
        }
        // The upstream patcher returns the vanilla ExeFS early when `mods/` does not exist, which
        // would leave a staging copy and its active state from an earlier install in place. Give
        // it the player's (possibly empty) mods root so its own cleanup runs: with no enabled
        // patch it removes `build/exefs-patched` and the lift records the original modules.
        if id == "lift" && options.game == crate::game::GameKind::Xc2 {
            let mods = request.install_root.join("mods");
            fs::create_dir_all(&mods).map_err(|error| SetupError {
                step: "lift",
                reason: SetupFailure::Io,
                detail: format!("could not create {}: {error}", mods.display()),
                log_path: setup_log_path(&request.install_root),
            })?;
        }
        let skip = skip_list(id, options.mode);
        let mut step_request = request.clone();
        if jobs > 0 {
            step_request.jobs = jobs;
        }
        // Resolve the effective shader harness before the upstream `shaders` child starts.
        // The patched engine reads XC2_SHADER_HARNESS and never executes the package's .exe
        // directly; the prefill runs through XC2_PROTON_RUNNER (explicit UMU/GE-Proton).
        let mut extra_env: Vec<(String, String)> = Vec::new();
        if id == "shaders" {
            let layout = crate::toolchain::ToolchainLayout::resolve(
                options.tools_root.clone(),
                options
                    .data_dir
                    .clone()
                    .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from)),
                std::env::var_os("HOME").map(PathBuf::from),
            );
            if options.require_shader_harness
                && options.shader_harness.is_none()
                && !crate::setup::installed_harness_path(&request.install_root).is_file()
            {
                match crate::toolchain::ensure_harness(&layout) {
                    Ok(path) => {
                        let _ = writeln!(log, "shader harness ready: {}", path.display());
                    }
                    Err(error) => {
                        let _ = writeln!(log, "shader harness not provisioned: {error}");
                    }
                }
            }
            let windows_harness = request
                .payload_root
                .join("tools")
                .join("spirv_harness")
                .join("spirv_harness.exe");
            let inputs = crate::setup::shader::ShaderHarnessInputs {
                install_root: &request.install_root,
                tools_root: Some(&layout.root),
                explicit_native: options.shader_harness.as_deref(),
                windows_exe: windows_harness
                    .is_file()
                    .then_some(windows_harness.as_path()),
                umu_run: options.umu_run.as_deref(),
                proton_path: options.proton_path.as_deref(),
                custom_prefix: options.custom_prefix.as_deref(),
                allow_managed_proton: options.allow_proton_shader_fallback,
            };
            let resolved = match crate::setup::shader::resolve(&inputs) {
                Ok(resolved) => Some(resolved),
                Err(error) if options.require_shader_harness => {
                    let _ = writeln!(log, "shaders harness not available: {error}");
                    return Err(SetupError {
                        step: "shaders",
                        reason: SetupFailure::ShaderHarness,
                        detail: error.to_string(),
                        log_path: setup_log_path(&request.install_root),
                    });
                }
                Err(error) => {
                    // Non-enforcing callers (status-only and hermetic tests) keep the old
                    // behaviour: the upstream engine reports the missing harness itself.
                    let _ = writeln!(log, "warning: the shaders step has no harness: {error}");
                    None
                }
            };
            if let Some(resolved) = resolved {
                let _ = writeln!(
                    log,
                    "shaders harness: {} ({}){}",
                    resolved.executable.display(),
                    resolved.backend.as_str(),
                    if resolved.explicit_fallback {
                        ": explicit managed-Proton fallback"
                    } else {
                        ""
                    }
                );
                extra_env = crate::setup::shader::shader_environment(
                    &resolved,
                    &request.install_root,
                    options.umu_run.as_deref(),
                    options.proton_path.as_deref(),
                    options.custom_prefix.as_deref(),
                )
                .map_err(|error| SetupError {
                    step: "shaders",
                    reason: SetupFailure::ShaderHarness,
                    detail: error.to_string(),
                    log_path: setup_log_path(&request.install_root),
                })?;
            }
        }
        let xb2_provenance_modules = if id == "lift"
            && options.game == crate::game::GameKind::Xc2
            && options.build_target == crate::runtime::BuildTarget::LinuxGnu
        {
            Some(crate::game::GameKind::Xc2.profile().modules)
        } else {
            None
        };
        let xb2_provenance_before = xb2_provenance_modules.and_then(|modules| {
            crate::setup::provenance::snapshot_lift_tree(&request.install_root, modules)
        });
        let output = self.invoke_upstream(
            id,
            &step_request,
            options.mode,
            &skip,
            &extra_env,
            cancel,
            log,
            tracker,
        )?;
        if output.status != 0 {
            let reason = match id {
                "ingest" => SetupFailure::DumpInvalid,
                "lift" => SetupFailure::IncompleteLift,
                _ => SetupFailure::ProcessFailed,
            };
            return Err(process_error(
                id,
                &request.install_root,
                &output,
                reason,
                "the upstream step failed; the setup log has the exact child output",
            ));
        }
        if let Some(modules) = xb2_provenance_modules {
            match crate::setup::provenance::record_xb2_lift_provenance(
                &request.install_root,
                xb2_provenance_before.as_ref(),
                modules,
            ) {
                Ok(true) => {
                    let _ = writeln!(
                        log,
                        "provenance: recorded generated-source provenance after the upstream XB2 lift"
                    );
                }
                Ok(false) => {}
                Err(detail) => {
                    let _ = writeln!(
                        log,
                        "warning: could not record XB2 lift provenance: {detail}"
                    );
                }
            }
        }
        match id {
            "ingest" if !ingest_complete(&request.install_root, options.game) => Err(SetupError {
                step: "ingest",
                reason: SetupFailure::DumpInvalid,
                detail: "the ingest step exited 0 but exefs/main and romfs are not both present"
                    .into(),
                log_path: setup_log_path(&request.install_root),
            }),
            "lift" if !lift_is_reusable(&request.install_root) => Err(SetupError {
                step: "lift",
                reason: SetupFailure::IncompleteLift,
                detail:
                    "the lift step exited 0 but build/lift or the manifest lift entry is incomplete"
                        .into(),
                log_path: setup_log_path(&request.install_root),
            }),
            "shaders"
                if !request
                    .install_root
                    .join("shader_cache")
                    .join("spirv")
                    .is_dir() =>
            {
                Err(SetupError {
                    step: "shaders",
                    reason: SetupFailure::ProcessFailed,
                    detail: "the shaders step exited 0 but shader_cache/spirv is missing".into(),
                    log_path: setup_log_path(&request.install_root),
                })
            }
            "done"
                if !request.install_root.join("nxrt.ini").is_file()
                    || !request.install_root.join("launch.env").is_file() =>
            {
                Err(SetupError {
                    step: "done",
                    reason: SetupFailure::ProcessFailed,
                    detail: "the done step exited 0 but nxrt.ini/launch.env are not both present"
                        .into(),
                    log_path: setup_log_path(&request.install_root),
                })
            }
            _ => Ok(format!("{id} step completed")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn invoke_upstream(
        &self,
        id: &'static str,
        request: &SetupRequest,
        mode: SetupMode,
        skip: &[&str],
        extra_env: &[(String, String)],
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<CommandOutput, SetupError> {
        // `link` is launcher-owned (`NativeLinuxSetup`) and is never an upstream invocation. This
        // is a structural guard, not a convention: a code path that reaches here would let the
        // upstream engine run its own Windows link, which is the failure this guard prevents.
        //
        // `cfg!(test)` keeps the runtime error observable in the launcher-core unit test; an
        // integration build and a production debug build still trip the assertion first.
        debug_assert!(
            id != "link" || cfg!(test),
            "invoke_upstream must never be called for the launcher-owned link step"
        );
        if id == "link" {
            let log_path = setup_log_path(&request.install_root);
            let error = OrchestrationError {
                intended: "link",
                unexpected: "link (launcher-owned)".into(),
                command: "<not started>".into(),
                args: Vec::new(),
                recovery:
                    "run the launcher-owned NativeLinuxSetup link instead of the upstream engine"
                        .into(),
            };
            let _ = writeln!(log, "orchestration error: {error}");
            return Err(error.into_setup_error(&log_path));
        }
        let mut step_request = request.clone();
        step_request.skip = skip.iter().map(|s| (*s).to_string()).collect();
        // Every package-mode upstream step must run the prepared adapter copy, because the
        // Python-resolution patch lives there. The base payload engine still prefers the bundled
        // Windows `python.exe`, which is `Permission denied` on Linux. `prepare_adapter` is
        // idempotent and is called by `run_doctor` before the first upstream step.
        let engine_script = (mode == SetupMode::Package)
            .then(|| {
                crate::setup::native_link::prepared_adapter_path(
                    &request.payload_root,
                    &request.install_root,
                )
            })
            .filter(|path| path.is_file());
        let mut invocation = UpstreamPythonSetup {
            mode,
            engine_script,
        }
        .invocation(&step_request)
        .map_err(|detail| SetupError {
            step: id,
            reason: SetupFailure::Io,
            detail,
            log_path: setup_log_path(&request.install_root),
        })?;
        invocation.env.extend(extra_env.iter().cloned());
        let command = AdapterCommand {
            program: invocation.program,
            args: invocation.args,
            cwd: invocation.cwd,
            env: invocation.env,
        };
        let _ = writeln!(log, "$ {}", command.display_line());
        let output = self
            .runner
            .run_cancellable(&command, cancel, log)
            .map_err(|detail| {
                if cancel.is_cancelled() || detail.contains("interrupted") {
                    interrupted(
                        id,
                        &request.install_root,
                        "cancelled while the step was running",
                    )
                } else {
                    SetupError {
                        step: id,
                        reason: SetupFailure::ProcessFailed,
                        detail,
                        log_path: setup_log_path(&request.install_root),
                    }
                }
            })?;
        ingest_text(tracker, &output.stdout);
        ingest_text(tracker, &output.stderr);
        // The engine prints every step it starts/ends as `STEP: <name> ...`. A step the
        // launcher did not ask for means the `--skip` contract is broken (e.g. doctor then link,
        // which fails with "nothing was lifted"). Report the structured orchestration error
        // instead of letting that technical message become the user-facing failure.
        self.check_upstream_stages(id, mode, &command, &output, log, &request.install_root)?;
        Ok(output)
    }

    /// Reject an upstream child that ran a step other than `id`, that skipped `id`, or that
    /// exited without completing it. Only pipeline step names known to the pinned engine are
    /// considered, so a nested tool that prints `STEP:` cannot be mistaken for a setup stage.
    fn check_upstream_stages(
        &self,
        id: &'static str,
        mode: SetupMode,
        command: &AdapterCommand,
        output: &CommandOutput,
        log: &mut dyn Write,
        install_root: &Path,
    ) -> Result<(), SetupError> {
        let known = upstream_steps(mode);
        let stages = parse_upstream_stages(&output.stdout, known);
        let stages = if stages.is_empty() {
            parse_upstream_stages(&output.stderr, known)
        } else {
            stages
        };
        // Controlled test engines and pure query children may not print `STEP:` lines. The real
        // pinned engine always does; only reject when at least one stage marker was emitted.
        if stages.is_empty() {
            return Ok(());
        }
        let mut unexpected: Vec<String> = Vec::new();
        for stage in &stages {
            // The engine prints `STEP: <name> done ... skipped` for every step listed in
            // `--skip`. Those are the steps the launcher explicitly asked it not to run; they
            // are the *expected* rows and must not be reported as unexpected work.
            if stage.skipped {
                continue;
            }
            if stage.name != id && !unexpected.iter().any(|seen| seen == &stage.name) {
                unexpected.push(stage.name.clone());
            }
        }
        let mode_name = mode.as_str().to_uppercase();
        let recovery = format!(
            "the launcher must list every other {mode_name} step in --skip, including `link` (the native link is launcher-owned). Re-check UPSTREAM_{mode_name}_STEPS against the pinned xc2_setup.py and reinstall the launcher if the upstream engine added a step"
        );
        if !unexpected.is_empty() {
            let error = OrchestrationError {
                intended: id,
                unexpected: unexpected.join(", "),
                command: command.display_line(),
                args: command.args.clone(),
                recovery,
            };
            let _ = writeln!(log, "orchestration error: {error}");
            return Err(error.into_setup_error(&setup_log_path(install_root)));
        }
        match stages.iter().find(|stage| stage.name == id) {
            Some(stage) if stage.completed && !stage.skipped => Ok(()),
            Some(stage) if stage.skipped => {
                let error = OrchestrationError {
                    intended: id,
                    unexpected: format!("{id} (skipped by upstream)"),
                    command: command.display_line(),
                    args: command.args.clone(),
                    recovery:
                        "remove the current step from --skip; the upstream engine skipped the step the launcher asked it to run"
                            .into(),
                };
                let _ = writeln!(log, "orchestration error: {error}");
                Err(error.into_setup_error(&setup_log_path(install_root)))
            }
            Some(_) => Ok(()), // failed/started: the status is mapped by the caller
            None => {
                let error = OrchestrationError {
                    intended: id,
                    unexpected: "<none>".into(),
                    command: command.display_line(),
                    args: command.args.clone(),
                    recovery,
                };
                let _ = writeln!(
                    log,
                    "orchestration error: {error}; the engine emitted no STEP line for the requested step"
                );
                Err(error.into_setup_error(&setup_log_path(install_root)))
            }
        }
    }

    fn run_command(
        &self,
        id: &'static str,
        command: &AdapterCommand,
        cancel: &CancelToken,
        log: &mut dyn Write,
        tracker: &mut ProgressTracker,
    ) -> Result<CommandOutput, SetupError> {
        let install_root = command.cwd.clone();
        let _ = writeln!(log, "$ {}", command.display_line());
        let output = self
            .runner
            .run_cancellable(command, cancel, log)
            .map_err(|detail| {
                if cancel.is_cancelled() || detail.contains("interrupted") {
                    interrupted(id, &install_root, "cancelled while the link was running")
                } else {
                    SetupError {
                        step: id,
                        reason: SetupFailure::ProcessFailed,
                        detail,
                        log_path: setup_log_path(&install_root),
                    }
                }
            })?;
        ingest_text(tracker, &output.stdout);
        ingest_text(tracker, &output.stderr);
        Ok(output)
    }
}

fn ingest_text(tracker: &mut ProgressTracker, text: &str) {
    for line in text.lines() {
        tracker.ingest(line);
    }
}

fn describe_input(input: &GameInput) -> String {
    match input {
        GameInput::Nup(path) => format!("nup={}", path.display()),
        GameInput::Dump(path) => format!("dump={}", path.display()),
        GameInput::Exefs { exefs, romfs } => {
            format!("exefs={} romfs={}", exefs.display(), romfs.display())
        }
    }
}

/// Every upstream step of the mode except the one this child is asked to run. `link` is included
/// on purpose: the launcher owns the native link, so the upstream engine must be told to skip its
/// own link even when the requested step is `doctor`/`ingest`/`lift`/`shaders`/`done`. There are no
/// hand-maintained lists here: [`upstream_steps`] is the single source of truth and a unit test
/// parses the pinned engine to prove it.
fn skip_list(current: &str, mode: SetupMode) -> Vec<&'static str> {
    debug_assert!(
        upstream_steps(mode).contains(&current),
        "skip_list called for a step the upstream engine does not own: {current}"
    );
    upstream_steps(mode)
        .iter()
        .copied()
        .filter(|id| *id != current)
        .collect()
}

/// One `STEP: <name> ...` line from the upstream engine.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UpstreamStage {
    name: String,
    completed: bool,
    skipped: bool,
}

/// Parse the engine's stage markers. `STEP: ingest done 0.0s skipped` is an upstream *skip*, not
/// a completed install: `completed` is true but `skipped` distinguishes it from real work. A
/// start marker (`STEP: ingest`) and its end marker collapse into one entry.
fn parse_upstream_stages(text: &str, known: &[&str]) -> Vec<UpstreamStage> {
    let mut stages: Vec<UpstreamStage> = Vec::new();
    for line in text.lines() {
        let Some(index) = line.find("STEP: ") else {
            continue;
        };
        let rest = &line[index + "STEP: ".len()..];
        let mut parts = rest.split_whitespace();
        let Some(name) = parts.next() else {
            continue;
        };
        if !known.contains(&name) {
            continue;
        }
        let tail: Vec<&str> = parts.collect();
        let completed = tail.first() == Some(&"done");
        let skipped = completed && tail.last() == Some(&"skipped");
        if let Some(existing) = stages.iter_mut().find(|stage| stage.name == name) {
            existing.completed = completed;
            existing.skipped = skipped;
        } else {
            stages.push(UpstreamStage {
                name: name.to_string(),
                completed,
                skipped,
            });
        }
    }
    stages
}

fn open_log(path: &Path) -> Result<fs::File, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("could not open {}: {e}", path.display()))
}

/// Derive the two source roots the native manifest writer hashes: the `runtime-native` tree
/// (ABI headers) and the upstream `xc2` source root (stub hash). Both are derivable from the
/// build script location (`<repo>/runtime-native/targets/xc2ns2/native/...`), and both can be
/// overridden explicitly for an out-of-tree checkout.
fn native_build_roots(
    script: &Path,
    options: &SetupRunOptions,
) -> Result<(PathBuf, PathBuf), String> {
    let runtime_native = match options.native_runtime_root.clone() {
        Some(path) => path,
        None => script
            .ancestors()
            .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("runtime-native"))
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                format!(
                    "could not derive the runtime-native root from the build script {}",
                    script.display()
                )
            })?,
    };
    runtime_native.parent().ok_or_else(|| {
        format!(
            "{} has no parent repository root; pass native_runtime_root/native_upstream_root explicitly",
            runtime_native.display()
        )
    })?;
    let upstream = options
        .native_upstream_root
        .clone()
        .unwrap_or_else(|| runtime_native.join("vendor").join("xc2"));
    Ok((runtime_native, upstream))
}

/// XB3 counterpart of [`native_build_roots`]. The shared `runtime-native` root is derived the
/// same way; the upstream source tree is the vendored XC3 boot tree (`runtime-native/vendor/xc3`), which is
/// what `build_native_boot.sh` links and what the XB3 stub hash reads. It is never the XC2 tree.
fn xb3_build_roots(script: &Path, options: &SetupRunOptions) -> Result<(PathBuf, PathBuf), String> {
    let runtime_native = match options.native_runtime_root.clone() {
        Some(path) => path,
        None => script
            .ancestors()
            .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("runtime-native"))
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                format!(
                    "could not derive the runtime-native root from the build script {}",
                    script.display()
                )
            })?,
    };
    runtime_native.parent().ok_or_else(|| {
        format!(
            "{} has no parent repository root; pass native_runtime_root/native_upstream_root explicitly",
            runtime_native.display()
        )
    })?;
    let upstream = options
        .native_upstream_root
        .clone()
        .unwrap_or_else(|| runtime_native.join("vendor").join("xc3"));
    Ok((runtime_native, upstream))
}

/// Recompute the XB3 link identity from the current sources so resume can reject a link whose
/// executable predates a table-only header change OR a runtime/boot-source change.
///
/// `None` means the identity does not apply (not an XB3 native target). A source-backed install
/// whose identity cannot be recomputed is [`LinkIdentityState::Invalid`], never silently reused.
fn xb3_current_identity(
    options: &SetupRunOptions,
) -> Option<crate::setup::native_build::LinkIdentityState<crate::setup::xb3::Xb3LinkIdentity>> {
    if options.game != crate::game::GameKind::Xc3
        || options.build_target != crate::runtime::BuildTarget::LinuxGnu
    {
        return None;
    }
    let explicit = options
        .native_build_script
        .clone()
        .or_else(|| std::env::var_os("XC3_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
    if let Some(path) = explicit.as_ref() {
        if !path.is_file() {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                format!(
                    "the configured XC3 native build script {} does not exist; the executable cannot be proven current",
                    path.display()
                ),
            ));
        }
    }
    let Some(script) = crate::setup::xb3::resolve_xb3_build_script(explicit.as_deref(), None)
    else {
        return Some(crate::setup::native_build::LinkIdentityState::Unavailable(
            "no XC3 native build script: a packaged deploy has no sources to recompute the link identity from"
                .into(),
        ));
    };
    let (runtime_native, upstream) = match xb3_build_roots(&script, options) {
        Ok(roots) => roots,
        Err(detail) => {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                detail,
            ));
        }
    };
    if !runtime_native.is_dir() || !upstream.is_dir() {
        return Some(crate::setup::native_build::LinkIdentityState::Invalid(
            format!(
                "the XC3 sources needed to prove the native link are missing ({} or {})",
                runtime_native.display(),
                upstream.display()
            ),
        ));
    }
    Some(crate::setup::native_build::LinkIdentityState::Current(
        crate::setup::xb3::Xb3LinkIdentity::compute(&runtime_native, &upstream),
    ))
}

/// Recompute the XB2 link identity from the current sources so resume can reject a link whose
/// executable predates a shared-runtime edit. Same tri-state rule as [`xb3_current_identity`].
fn xb2_current_identity(
    options: &SetupRunOptions,
) -> Option<
    crate::setup::native_build::LinkIdentityState<crate::setup::native_build::Xb2LinkIdentity>,
> {
    if options.game != crate::game::GameKind::Xc2
        || options.build_target != crate::runtime::BuildTarget::LinuxGnu
    {
        return None;
    }
    let explicit = options
        .native_build_script
        .clone()
        .or_else(|| std::env::var_os("XC2_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
    if let Some(path) = explicit.as_ref() {
        if !path.is_file() {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                format!(
                    "the configured XC2 native build script {} does not exist; the executable cannot be proven current",
                    path.display()
                ),
            ));
        }
    }
    let Some(script) = crate::setup::native_build::resolve_build_script(explicit.as_deref(), None)
    else {
        return Some(crate::setup::native_build::LinkIdentityState::Unavailable(
            "no XC2 native build script: a packaged deploy has no sources to recompute the link identity from"
                .into(),
        ));
    };
    let (runtime_native, upstream) = match native_build_roots(&script, options) {
        Ok(roots) => roots,
        Err(detail) => {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                detail,
            ));
        }
    };
    if !runtime_native.is_dir() || !upstream.is_dir() {
        return Some(crate::setup::native_build::LinkIdentityState::Invalid(
            format!(
                "the XC2 sources needed to prove the native link are missing ({} or {})",
                runtime_native.display(),
                upstream.display()
            ),
        ));
    }
    Some(crate::setup::native_build::LinkIdentityState::Current(
        crate::setup::native_build::Xb2LinkIdentity::compute(&runtime_native, &upstream),
    ))
}

fn xb1_build_roots(script: &Path, options: &SetupRunOptions) -> Result<(PathBuf, PathBuf), String> {
    let runtime_native = match options.native_runtime_root.clone() {
        Some(path) => path,
        None => script
            .ancestors()
            .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("runtime-native"))
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                format!(
                    "could not derive the runtime-native root from the build script {}",
                    script.display()
                )
            })?,
    };
    runtime_native.parent().ok_or_else(|| {
        format!(
            "{} has no parent repository root; pass native_runtime_root/native_upstream_root explicitly",
            runtime_native.display()
        )
    })?;
    // The XB1 boot compiles the shared runtime against the XC3 upstream sources it vendors: the
    // Opus and `nn::audio` shims the retail SDK needs live there.
    let upstream = options
        .native_upstream_root
        .clone()
        .unwrap_or_else(|| runtime_native.join("vendor").join("xc3"));
    Ok((runtime_native, upstream))
}

/// Recompute the XB1 link identity so resume can reject an `xc1_boot` whose boot sources, game
/// identity or shared runtime archives changed after the last link. Same tri-state rule as
/// [`xb3_current_identity`]: a source-backed install whose identity cannot be recomputed is
/// [`LinkIdentityState::Invalid`], never silently reused.
fn xb1_current_identity(
    options: &SetupRunOptions,
) -> Option<crate::setup::native_build::LinkIdentityState<crate::setup::xb1::Xb1LinkIdentity>> {
    if options.game != crate::game::GameKind::Xc1
        || options.build_target != crate::runtime::BuildTarget::LinuxGnu
    {
        return None;
    }
    let explicit = options
        .native_build_script
        .clone()
        .or_else(|| std::env::var_os("XC1_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
    if let Some(path) = explicit.as_ref() {
        if !path.is_file() {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                format!(
                    "the configured XB1 native build script {} does not exist; the executable cannot be proven current",
                    path.display()
                ),
            ));
        }
    }
    let Some(script) = crate::setup::xb1::resolve_xb1_build_script(explicit.as_deref(), None)
    else {
        return Some(crate::setup::native_build::LinkIdentityState::Unavailable(
            "no XB1 native build script: a packaged deploy has no sources to recompute the link identity from"
                .into(),
        ));
    };
    let (runtime_native, upstream) = match xb1_build_roots(&script, options) {
        Ok(roots) => roots,
        Err(detail) => {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                detail,
            ));
        }
    };
    if !runtime_native.is_dir() || !upstream.is_dir() {
        return Some(crate::setup::native_build::LinkIdentityState::Invalid(
            format!(
                "the XB1 sources needed to prove the native link are missing ({} or {})",
                runtime_native.display(),
                upstream.display()
            ),
        ));
    }
    Some(crate::setup::native_build::LinkIdentityState::Current(
        crate::setup::xb1::Xb1LinkIdentity::compute(&runtime_native, &upstream),
    ))
}

fn xcx_build_roots(script: &Path, options: &SetupRunOptions) -> Result<(PathBuf, PathBuf), String> {
    let runtime_native = match options.native_runtime_root.clone() {
        Some(path) => path,
        None => script
            .ancestors()
            .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("runtime-native"))
            .map(Path::to_path_buf)
            .ok_or_else(|| {
                format!(
                    "could not derive the runtime-native root from the build script {}",
                    script.display()
                )
            })?,
    };
    runtime_native.parent().ok_or_else(|| {
        format!(
            "{} has no parent repository root; pass native_runtime_root/native_upstream_root explicitly",
            runtime_native.display()
        )
    })?;
    // XBX uses the same Nintendo SDK audio/Opus shims as the other Switch 2 titles, which the
    // shared runtime vendors under the XC3 source tree.
    let upstream = options
        .native_upstream_root
        .clone()
        .unwrap_or_else(|| runtime_native.join("vendor").join("xc3"));
    Ok((runtime_native, upstream))
}

/// Recompute the XBX link identity so resume can reject an `xcx_boot` whose boot sources, game
/// identity or shared runtime archives changed after the last link. Same tri-state rule as
/// [`xb3_current_identity`]: a source-backed install whose identity cannot be recomputed is
/// [`LinkIdentityState::Invalid`], never silently reused.
fn xcx_current_identity(
    options: &SetupRunOptions,
) -> Option<crate::setup::native_build::LinkIdentityState<crate::setup::xcx::XcxLinkIdentity>> {
    if options.game != crate::game::GameKind::Xcx
        || options.build_target != crate::runtime::BuildTarget::LinuxGnu
    {
        return None;
    }
    let explicit = options
        .native_build_script
        .clone()
        .or_else(|| std::env::var_os("XCX_NATIVE_BUILD_SCRIPT").map(PathBuf::from));
    if let Some(path) = explicit.as_ref() {
        if !path.is_file() {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                format!(
                    "the configured XBX native build script {} does not exist; the executable cannot be proven current",
                    path.display()
                ),
            ));
        }
    }
    let Some(script) = crate::setup::xcx::resolve_xcx_build_script(explicit.as_deref(), None)
    else {
        return Some(crate::setup::native_build::LinkIdentityState::Unavailable(
            "no XBX native build script: a packaged deploy has no sources to recompute the link identity from"
                .into(),
        ));
    };
    let (runtime_native, upstream) = match xcx_build_roots(&script, options) {
        Ok(roots) => roots,
        Err(detail) => {
            return Some(crate::setup::native_build::LinkIdentityState::Invalid(
                detail,
            ));
        }
    };
    if !runtime_native.is_dir() || !upstream.is_dir() {
        return Some(crate::setup::native_build::LinkIdentityState::Invalid(
            format!(
                "the XBX sources needed to prove the native link are missing ({} or {})",
                runtime_native.display(),
                upstream.display()
            ),
        ));
    }
    Some(crate::setup::native_build::LinkIdentityState::Current(
        crate::setup::xcx::XcxLinkIdentity::compute(&runtime_native, &upstream),
    ))
}

fn interrupted(step: &'static str, install_root: &Path, detail: &str) -> SetupError {
    SetupError {
        step,
        reason: SetupFailure::Interrupted,
        detail: detail.into(),
        log_path: setup_log_path(install_root),
    }
}

/// Finalize the M3 link state for a link step that was reused after its artifact gate proved the
/// executable was linked from the current lift. Xenoblade 3 native ELF and every native Windows
/// link have that proof; other reused links keep the conservative applied record.
fn finalize_reused_link(
    install_root: &Path,
    game: crate::game::GameKind,
    build_target: crate::runtime::BuildTarget,
) -> Result<crate::setup::finalize::FinalizeReport, String> {
    let inputs_proven = (game == crate::game::GameKind::Xc3
        && build_target == crate::runtime::BuildTarget::LinuxGnu)
        || build_target == crate::runtime::BuildTarget::WindowsNative;
    crate::setup::finalize::finalize_link_state_with(install_root, inputs_proven)
}

/// Finish one launcher-hosted native Windows step. A successful link has already verified the
/// published PE and its lift; it promotes the staged M3 patch state and clears `pending_rebuild`
/// before the step may report success. A failed or cancelled link never finalizes.
fn native_windows_step_error(
    id: &'static str,
    install_root: &Path,
    reason: SetupFailure,
    canceled: bool,
    detail: String,
) -> SetupError {
    let interrupted = canceled || detail.contains("interrupted");
    SetupError {
        step: id,
        reason: if interrupted {
            SetupFailure::Interrupted
        } else if id == "link" {
            native_windows_link_failure_reason(&detail)
        } else {
            reason
        },
        detail,
        log_path: setup_log_path(install_root),
    }
}

/// Classify a native Windows link-step failure. Process failures include the compiler and linker
/// invocations, object publication and temporary-file errors. Manifest-lift-artifact and package
/// verification failures stay `ManifestMismatch`.
fn native_windows_link_failure_reason(detail: &str) -> SetupFailure {
    let lower = detail.to_ascii_lowercase();
    let process_markers = [
        "compiling ",
        "the boot executable did not link",
        "could not run the zig link",
        "the zig link reported success",
        "compiler succeeded without a usable object",
        "compiled object for ",
        "could not write",
        "could not publish",
        "could not record dependencies",
        "could not hash",
        "could not clear",
        "could not create",
    ];
    if process_markers.iter().any(|marker| lower.contains(marker)) {
        return SetupFailure::ProcessFailed;
    }
    let mismatch_markers = [
        "manifest",
        "lift",
        "artifact",
        "package",
        "runtime dll",
        "runtime import library",
        "runtime map",
        "does not match",
        "did not verify",
        "verified native windows artifact",
        "runtime sources",
        "nxrecomp/ctx.h",
    ];
    if mismatch_markers.iter().any(|marker| lower.contains(marker)) {
        return SetupFailure::ManifestMismatch;
    }
    SetupFailure::ProcessFailed
}

fn finish_native_windows_step(
    id: &'static str,
    install_root: &Path,
    detail: Result<String, SetupError>,
    log: &mut dyn Write,
) -> Result<String, SetupError> {
    let detail = detail?;
    if id != "link" {
        return Ok(detail);
    }
    let finalize = crate::setup::finalize::finalize_link_state_with(install_root, true).map_err(
        |detail| SetupError {
            step: "link",
            reason: SetupFailure::Io,
            detail: format!(
                "the native Windows link is verified but its M3 link state could not be finalized: {detail}"
            ),
            log_path: setup_log_path(install_root),
        },
    )?;
    let _ = writeln!(
        log,
        "link: verified native Windows PE; m3_applied promoted={} pending_rebuild cleared={}",
        finalize.promoted, finalize.pending_cleared
    );
    Ok(format!(
        "{detail}; m3_applied promoted={} pending_rebuild cleared={}",
        finalize.promoted, finalize.pending_cleared
    ))
}

fn process_error(
    step: &'static str,
    install_root: &Path,
    output: &CommandOutput,
    fallback: SetupFailure,
    context: &str,
) -> SetupError {
    let detail = output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .find_map(|line| line.trim().strip_prefix("@error "))
        .map(|text| text.replace("\\n", "\n"))
        .or_else(|| upstream_failure_note(output, step))
        .unwrap_or_else(|| format!("{context} (exit status {})", output.status));
    SetupError {
        step,
        reason: fallback,
        detail,
        log_path: setup_log_path(install_root),
    }
}

/// The engine's own failure line is `STEP: <step> FAILED 0.0s <note>`. Use its note when there
/// is no `@error` line, so `DumpInvalid` says "no NSO modules in ..." instead of only the exit
/// status. The raw line is already in the log.
fn upstream_failure_note(output: &CommandOutput, step: &str) -> Option<String> {
    let marker = format!("STEP: {step} FAILED");
    output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .find_map(|line| {
            let index = line.find(&marker)?;
            let rest = line[index + marker.len()..].trim();
            let mut parts = rest.splitn(2, char::is_whitespace);
            let _duration = parts.next()?;
            let note = parts.next().unwrap_or("").trim();
            (!note.is_empty()).then(|| note.to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-orch-{}-{tag}-{}",
                std::process::id(),
                TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn elf(path: &Path) {
        fs::write(path, b"\x7fELF\x02\x01\x01\x00rest").unwrap();
    }

    /// A minimal 64-bit ELF carrying a GNU build-id note. `elf_identity` reads only this identity,
    /// so the fixture does not need executable code.
    fn native_elf_with_build_id(path: &Path, build_id: &[u8]) {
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
        fs::write(path, data).unwrap();
    }

    fn reference_base() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/vendor/xc2/setup")
            .join("xc2_setup.py")
    }

    fn payload(root: &Path) {
        let app = root.join("app");
        let engine = app.join("engine");
        fs::create_dir_all(&engine).unwrap();
        fs::copy(reference_base(), engine.join("xc2_setup.py")).unwrap();
        // The identity contract is component evidence, not the engine file alone. A fixture that
        // claims a usable payload carries the runtime import library and bundled tools too.
        fs::create_dir_all(app.join("runtime")).unwrap();
        fs::write(app.join("runtime").join("xc2_rt.lib"), b"LIB").unwrap();
        fs::create_dir_all(app.join("tools").join("python")).unwrap();
        fs::write(app.join("PAYLOAD-VERSION"), b"0.3.6\n").unwrap();
    }

    /// A structurally finished `prepare.state` the tests can stamp. The key carries the terms the
    /// launcher requires; the values are the runtime's business.
    const PREPARE_STATE: &str = "key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n";

    fn complete_install(root: &Path) {
        for module in super::super::native_link::EXPECTED_MODULES {
            let dir = root.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"// lifted").unwrap();
        }
        fs::write(
            root.join("build").join("install-manifest.json"),
            br#"{"lift":{"main":"hash"},"link":{"main":"hash"}}"#,
        )
        .unwrap();
        fs::write(root.join("xc2_boot.exe"), b"MZfake").unwrap();
        fs::create_dir_all(root.join("shader_cache").join("spirv")).unwrap();
        fs::write(
            root.join("shader_cache").join("prepare.state"),
            PREPARE_STATE.as_bytes(),
        )
        .unwrap();
        crate::setup::prepare_signature::write_signature(
            crate::game::GameKind::Xc2,
            root,
            &root.join("xc2_boot"),
        )
        .unwrap();
        fs::write(root.join("nxrt.ini"), b"[xc2]\nfps=60\n").unwrap();
        fs::write(root.join("launch.env"), b"XC2_301_BOOTPARAM=1\n").unwrap();
        fs::create_dir_all(root.join("exefs")).unwrap();
        let mut nso = vec![0u8; 0x60];
        nso[..4].copy_from_slice(b"NSO0");
        for (i, byte) in nso[0x40..0x60].iter_mut().enumerate() {
            *byte = b"0123456789abcdef"[i % 16];
        }
        fs::write(root.join("exefs").join("main"), nso).unwrap();
        fs::create_dir_all(root.join("romfs")).unwrap();
        fs::create_dir_all(root.join("build").join("exefs-patched")).unwrap();
        fs::write(
            root.join("build")
                .join("exefs-patched")
                .join("m3_state.json"),
            b"{}",
        )
        .unwrap();
    }

    type FakeFn = Box<dyn Fn(&AdapterCommand) -> Result<CommandOutput, String>>;

    struct FakeRunner {
        inner: FakeFn,
        calls: RefCell<Vec<AdapterCommand>>,
    }

    impl FakeRunner {
        fn ok() -> Self {
            Self::new(|command| {
                let text = command.display_line();
                if text.contains("--linux-link") {
                    Ok(CommandOutput {
                        status: 0,
                        stdout:
                            "native compile 1/109\nnative compile 10/109\nnative compile 109/109\n"
                                .into(),
                        stderr: String::new(),
                    })
                } else {
                    // Emit the same `STEP:` markers the real engine prints, for the one step
                    // this child is asked to run (all other upstream steps are in --skip).
                    let skip: Vec<&str> = command
                        .args
                        .iter()
                        .position(|arg| arg == "--skip")
                        .and_then(|index| command.args.get(index + 1))
                        .map(|text| text.split(',').collect())
                        .unwrap_or_default();
                    let checkout = skip.contains(&"sources") || skip.contains(&"runtime");
                    let steps: &[&str] = if checkout {
                        super::super::UPSTREAM_CHECKOUT_STEPS
                    } else {
                        super::super::UPSTREAM_PACKAGE_STEPS
                    };
                    let current = steps
                        .iter()
                        .copied()
                        .find(|step| !skip.contains(step))
                        .unwrap_or("unknown");
                    Ok(CommandOutput {
                        status: 0,
                        stdout: format!("@progress setup 1 6\nSTEP: {current} done 0.0s fixture\n"),
                        stderr: String::new(),
                    })
                }
            })
        }

        fn new(inner: impl Fn(&AdapterCommand) -> Result<CommandOutput, String> + 'static) -> Self {
            Self {
                inner: Box::new(inner),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<AdapterCommand> {
            self.calls.borrow().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
            self.calls.borrow_mut().push(command.clone());
            (self.inner)(command)
        }

        fn run_cancellable(
            &self,
            command: &AdapterCommand,
            cancel: &CancelToken,
            log: &mut dyn Write,
        ) -> Result<CommandOutput, String> {
            if cancel.is_cancelled() {
                return Err("interrupted before start".into());
            }
            let output = self.run(command)?;
            let _ = log.write_all(output.stdout.as_bytes());
            let _ = log.write_all(output.stderr.as_bytes());
            if cancel.is_cancelled() {
                return Err("interrupted after the step exited".into());
            }
            Ok(output)
        }
    }

    struct Hook {
        prepared: bool,
        calls: AtomicU64,
    }

    impl Hook {
        fn new(prepared: bool) -> Self {
            Self {
                prepared,
                calls: AtomicU64::new(0),
            }
        }
    }

    impl TranslationHook for Hook {
        fn is_prepared(&self, _request: &SetupRequest) -> bool {
            self.prepared
        }

        fn prepare_before_lift(
            &self,
            request: &SetupRequest,
            log: &mut dyn Write,
        ) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let _ = writeln!(log, "hook: IPS before lift");
            let dir = request.install_root.join("build").join("exefs-patched");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("m3_state.json"), b"{}").unwrap();
            Ok(())
        }
    }

    fn request(root: &Path) -> SetupRequest {
        SetupRequest {
            python: PathBuf::new(),
            payload_root: root.join("app"),
            install_root: root.to_path_buf(),
            input: GameInput::Dump(root.join("dump")),
            jobs: 0,
            dry_run: false,
            skip: Vec::new(),
            aoc_dir: None,
        }
    }

    fn full_fixture(tag: &str) -> (TempDir, NativeLinuxSetup, Hook, FakeRunner) {
        let root = TempDir::new(tag);
        payload(&root.0);
        complete_install(&root.0);
        let dump = root.0.join("dump");
        fs::create_dir_all(dump.join("exefs")).unwrap();
        fs::create_dir_all(dump.join("romfs")).unwrap();
        let mut nso = vec![0u8; 0x60];
        nso[..4].copy_from_slice(b"NSO0");
        fs::write(dump.join("exefs").join("main"), nso).unwrap();
        let zig = root.0.join("zig");
        elf(&zig);
        let engine = NativeLinuxSetup {
            zig: Some(zig),
            host_is_linux: true,
            search_path: false,
        };
        (root, engine, Hook::new(false), FakeRunner::ok())
    }

    fn options(translation: bool) -> SetupRunOptions {
        SetupRunOptions {
            mode: SetupMode::Package,
            translation,
            resume: false,
            install_root_explicit: true,
            jobs: 4,
            free_data_bytes_override: Some(MIN_FREE_BYTES * 2),
            free_cache_bytes_override: Some(MIN_FREE_BYTES * 2),
            available_memory_override: Some(64 * 1024 * 1024 * 1024),
            data_dir: Some(PathBuf::from("/tmp")),
            cache_dir: Some(PathBuf::from("/tmp")),
            managed_venv: false,
            ..SetupRunOptions::default()
        }
    }

    #[test]
    fn venv_errors_map_to_distinct_setup_failure_classes() {
        assert_eq!(
            venv_failure(&VenvError::NotNative {
                path: PathBuf::from("/missing/python3")
            }),
            SetupFailure::PythonUnsupported
        );
        assert_eq!(
            venv_failure(&VenvError::UnsupportedInterpreter {
                path: PathBuf::from("/usr/bin/python3.15"),
                version: "3.15".into(),
                reason: "no validated wheel".into(),
            }),
            SetupFailure::PythonUnsupported
        );
        assert_eq!(
            venv_failure(&VenvError::CreateFailed("venv exited 1".into())),
            SetupFailure::VenvCreateFailed
        );
        assert_eq!(
            venv_failure(&VenvError::PipFailed("pip exited 1".into())),
            SetupFailure::VenvDependencyFailed
        );
        assert_eq!(
            venv_failure(&VenvError::ValidationFailed("import failed".into())),
            SetupFailure::VenvImportFailed
        );
        assert_eq!(
            venv_failure(&VenvError::ProvisioningDisabled),
            SetupFailure::ProcessFailed
        );
        assert_eq!(
            venv_failure(&VenvError::InterpreterMissing("no interpreter".into())),
            SetupFailure::PythonMissing
        );
        assert_eq!(
            venv_failure(&VenvError::PayloadMissing(PathBuf::from(
                "/opt/share/xenoblade-launcher/python-payload/manifest.json"
            ))),
            SetupFailure::PythonPayloadMissing
        );
        assert_eq!(
            venv_failure(&VenvError::PayloadInvalid {
                path: PathBuf::from("/opt/app/tools/python/bin/python3"),
                reason: "wrong arch".into(),
            }),
            SetupFailure::PythonPayloadInvalid
        );
        assert_eq!(
            venv_failure(&VenvError::PayloadLicenseMissing(PathBuf::from(
                "/opt/app/tools/python/LICENSE.txt"
            ))),
            SetupFailure::PythonPayloadInvalid
        );
        assert_eq!(
            venv_failure(&VenvError::PayloadGlibcTooNew {
                path: PathBuf::from("/opt/app/tools/python/bin/python3"),
                required: "2.39".into(),
                ceiling: "2.35",
            }),
            SetupFailure::PythonPayloadInvalid
        );
        assert_eq!(
            venv_failure(&VenvError::PayloadImportsFailed {
                path: PathBuf::from("/opt/app/tools/python/bin/python3"),
                detail: "import failed".into(),
            }),
            SetupFailure::VenvImportFailed
        );
    }

    #[test]
    fn the_managed_venv_is_package_only() {
        assert!(venv_for(SetupMode::Package, true));
        assert!(!venv_for(SetupMode::Checkout, true));
        assert!(!venv_for(SetupMode::Package, false));
        assert!(!venv_for(SetupMode::Checkout, false));
    }

    struct StagingHook {
        prepared: bool,
        bdat: bool,
        ips: bool,
        calls: AtomicU64,
    }

    impl StagingHook {
        fn new(prepared: bool) -> Self {
            Self {
                prepared,
                bdat: true,
                ips: true,
                calls: AtomicU64::new(0),
            }
        }
    }

    impl TranslationHook for StagingHook {
        fn is_prepared(&self, _request: &SetupRequest) -> bool {
            self.prepared
        }

        fn prepare_before_lift(
            &self,
            request: &SetupRequest,
            log: &mut dyn Write,
        ) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let _ = writeln!(log, "hook: staged provider payload");
            stage_provider_payload(&request.install_root, self.bdat, self.ips);
            Ok(())
        }
    }

    /// The XB1/XBX provider staging shape: a loose bdat RomFS override and an ExeFS IPS under
    /// `mods/UNBURGER`. `m3_state.json` is not part of this stage.
    fn stage_provider_payload(install_root: &Path, bdat: bool, ips: bool) {
        let payload = install_root.join("mods").join("UNBURGER");
        if bdat {
            fs::create_dir_all(payload.join("romfs").join("ub")).unwrap();
            fs::write(payload.join("romfs").join("ub").join("a_ms.bdat"), b"BDAT").unwrap();
        }
        if ips {
            fs::create_dir_all(payload.join("exefs")).unwrap();
            fs::write(
                payload
                    .join("exefs")
                    .join("CECD404955035A51747C746CFA652E10D3EBBBB2.ips"),
                b"PATCH\0\0\x10\0\x02\xaa\xbbEOF",
            )
            .unwrap();
        }
    }

    fn translation_orchestrator<'a>(
        runner: &'a FakeRunner,
        native: &'a NativeLinuxSetup,
        hook: &'a dyn TranslationHook,
    ) -> SetupOrchestrator<'a> {
        SetupOrchestrator {
            runner,
            native: native.clone(),
            translation: Some(hook),
            observer: None,
            bootstrap_http: None,
        }
    }

    #[test]
    fn xcx_translation_succeeds_with_the_staged_provider_payload_and_no_patch_state() {
        let root = TempDir::new("xcx-translation-stage");
        let request = request(&root.0);
        let mut opts = options(true);
        opts.game = crate::game::GameKind::Xcx;
        let hook = StagingHook::new(false);
        let runner = FakeRunner::ok();
        let native = NativeLinuxSetup {
            zig: None,
            host_is_linux: true,
            search_path: false,
        };
        let orch = translation_orchestrator(&runner, &native, &hook);
        let mut log = Vec::new();
        let detail = orch
            .run_translation(&request, &opts, &CancelToken::new(), &mut log)
            .expect("XBX translation stage");
        assert!(detail.contains("staged the XBX"), "{detail}");
        assert_eq!(hook.calls.load(Ordering::Relaxed), 1);
        assert!(staged_translation_payload_complete(&root.0));
        assert!(!root
            .0
            .join("build")
            .join("exefs-patched")
            .join("m3_state.json")
            .exists());
    }

    #[test]
    fn xcx_translation_rejects_a_provider_payload_without_an_ips() {
        let root = TempDir::new("xcx-translation-no-ips");
        let request = request(&root.0);
        let mut opts = options(true);
        opts.game = crate::game::GameKind::Xcx;
        let hook = StagingHook {
            prepared: false,
            bdat: true,
            ips: false,
            calls: AtomicU64::new(0),
        };
        let runner = FakeRunner::ok();
        let native = NativeLinuxSetup {
            zig: None,
            host_is_linux: true,
            search_path: false,
        };
        let orch = translation_orchestrator(&runner, &native, &hook);
        let mut log = Vec::new();
        let error = orch
            .run_translation(&request, &opts, &CancelToken::new(), &mut log)
            .expect_err("missing IPS");
        assert_eq!(error.step, "translation");
        assert!(error.detail.contains("no bdat RomFS override and IPS"));
    }

    #[test]
    fn resume_skips_an_already_staged_xcx_translation() {
        let root = TempDir::new("xcx-translation-resume");
        stage_provider_payload(&root.0, true, true);
        let request = request(&root.0);
        let mut opts = options(true);
        opts.game = crate::game::GameKind::Xcx;
        opts.resume = true;
        let hook = StagingHook::new(true);
        let runner = FakeRunner::ok();
        let native = NativeLinuxSetup {
            zig: None,
            host_is_linux: true,
            search_path: false,
        };
        let orch = translation_orchestrator(&runner, &native, &hook);
        let mut log = Vec::new();
        let detail = orch
            .run_translation(&request, &opts, &CancelToken::new(), &mut log)
            .expect("resume");
        assert!(detail.contains("already staged"), "{detail}");
        assert_eq!(hook.calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_xb1_and_xcx_translation_gate_uses_the_staged_payload() {
        let root = TempDir::new("translation-payload-gate");
        stage_provider_payload(&root.0, true, true);
        assert!(step_artifact_complete(
            &root.0,
            &root.0,
            "translation",
            crate::runtime::BuildTarget::LinuxGnu,
            crate::game::GameKind::Xcx,
            None,
            None,
            None,
            None,
        ));
        assert!(step_artifact_complete(
            &root.0,
            &root.0,
            "translation",
            crate::runtime::BuildTarget::LinuxGnu,
            crate::game::GameKind::Xc1,
            None,
            None,
            None,
            None,
        ));
        fs::remove_file(
            root.0
                .join("mods/UNBURGER/exefs/CECD404955035A51747C746CFA652E10D3EBBBB2.ips"),
        )
        .unwrap();
        assert!(!step_artifact_complete(
            &root.0,
            &root.0,
            "translation",
            crate::runtime::BuildTarget::LinuxGnu,
            crate::game::GameKind::Xcx,
            None,
            None,
            None,
            None,
        ));
    }

    #[test]
    fn xcx_original_mode_lift_stages_the_vanilla_exefs() {
        let root = TempDir::new("xcx-original-lift");
        let profile = crate::game::GameKind::Xcx.profile();
        let exefs = root.0.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        for module in profile.modules {
            let mut bytes = vec![0_u8; 0x60];
            bytes[..4].copy_from_slice(b"NSO0");
            let build_id = profile.module_build_id(module).unwrap();
            let raw: Vec<u8> = (0..20)
                .map(|index| u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap())
                .collect();
            bytes[0x40..0x54].copy_from_slice(&raw);
            fs::write(exefs.join(module), bytes).unwrap();
        }
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("sts.ard"), b"archive").unwrap();
        let request = request(&root.0);
        let hook = Hook::new(false);
        let runner = FakeRunner::ok();
        let native = NativeLinuxSetup {
            zig: None,
            host_is_linux: true,
            search_path: false,
        };
        let orch = translation_orchestrator(&runner, &native, &hook);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orch
            .run_native_xcx_step(
                "lift",
                &request,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("original lift");
        assert!(detail.contains("staged"), "{detail}");
        let state = root
            .0
            .join("build")
            .join("exefs-patched")
            .join("m3_state.json");
        assert!(state.is_file());
        assert!(root.0.join("build/exefs-patched/main").is_file());
    }

    fn xcx_module_bytes(module: &str) -> Vec<u8> {
        let profile = crate::game::GameKind::Xcx.profile();
        let mut bytes = vec![0_u8; 0x60];
        bytes[..4].copy_from_slice(b"NSO0");
        let build_id = profile.module_build_id(module).unwrap();
        let raw: Vec<u8> = (0..20)
            .map(|index| u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap())
            .collect();
        bytes[0x40..0x54].copy_from_slice(&raw);
        bytes
    }

    #[test]
    fn xcx_unburger_lift_applies_the_staged_ips_before_the_native_build() {
        let root = TempDir::new("xcx-unburger-lift");
        let exefs = root.0.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        for module in crate::game::GameKind::Xcx.profile().modules {
            fs::write(exefs.join(module), xcx_module_bytes(module)).unwrap();
        }
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("sts.ard"), b"archive").unwrap();
        fs::create_dir_all(root.0.join("mods/UNBURGER/exefs")).unwrap();
        fs::write(
            root.0
                .join("mods/UNBURGER/exefs/CECD404955035A51747C746CFA652E10D3EBBBB2.ips"),
            b"PATCH\0\0\x10\0\x02\xaa\xbbEOF",
        )
        .unwrap();
        let script = root.0.join("app/tools/mods/exefs_patch.py");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, b"# fixture patcher\n").unwrap();
        fs::write(root.0.join("nxrt.ini"), b"[mods]\norder = UNBURGER\n").unwrap();

        let patched = root.0.join("build/exefs-patched");
        let runner = FakeRunner::new(move |command| {
            if command
                .args
                .iter()
                .any(|arg| arg.ends_with("exefs_patch.py"))
            {
                fs::create_dir_all(&patched).unwrap();
                for module in crate::game::GameKind::Xcx.profile().modules {
                    fs::write(patched.join(module), xcx_module_bytes(module)).unwrap();
                }
                fs::write(
                    patched.join("m3_state.json"),
                    br#"{"active":true,"modules":{},"applied":[{"name":"UNBURGER"}],"unmatched":[]}"#,
                )
                .unwrap();
            }
            Ok(CommandOutput {
                status: 0,
                stdout: "patched\n".into(),
                stderr: String::new(),
            })
        });
        let request = request(&root.0);
        let hook = Hook::new(false);
        let native = NativeLinuxSetup {
            zig: None,
            host_is_linux: true,
            search_path: false,
        };
        let orch = translation_orchestrator(&runner, &native, &hook);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orch
            .run_native_xcx_step(
                "lift",
                &request,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("UNBURGER lift");
        assert!(detail.contains("staged"), "{detail}");
        assert!(runner.calls().iter().any(|command| command
            .args
            .iter()
            .any(|arg| arg.ends_with("exefs_patch.py"))));
        assert!(root.0.join("build/exefs-patched/m3_state.json").is_file());
        assert!(root.0.join("build/exefs-patched/main").is_file());
    }

    #[test]
    fn pipeline_order_without_translation_and_with_translation() {
        let (root, engine, hook, runner) = full_fixture("order");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine.clone(),
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let plain = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        let ids: Vec<&str> = plain.steps.iter().map(|s| s.id).collect();
        assert_eq!(ids, ["doctor", "ingest", "lift", "link", "shaders", "done"]);

        let (root2, engine2, hook2, runner2) = full_fixture("order-tr");
        let orch2 = SetupOrchestrator {
            runner: &runner2,
            native: engine2,
            translation: Some(&hook2),
            observer: None,
            bootstrap_http: None,
        };
        let translated = orch2.run(&request(&root2.0), &options(true), &CancelToken::new());
        let ids: Vec<&str> = translated.steps.iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            [
                "doctor",
                "ingest",
                "translation",
                "lift",
                "link",
                "shaders",
                "done"
            ]
        );
        assert_eq!(hook2.calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn xb1_ingests_its_dump_and_stages_vanilla_exefs_without_invoking_the_upstream_engine() {
        let root = TempDir::new("xb1-front-half");
        let dump = root.0.join("nup_dump");
        fs::create_dir_all(dump.join("exefs")).unwrap();
        fs::create_dir_all(dump.join("romfs").join("map")).unwrap();
        let profile = crate::game::GameKind::Xc1.profile();
        let mut main = vec![0_u8; 0x60];
        main[..4].copy_from_slice(b"NSO0");
        let build_id = profile.main_build_id();
        let raw: Vec<u8> = (0..20)
            .map(|index| u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap())
            .collect();
        main[0x40..0x54].copy_from_slice(&raw);
        for module in profile.modules {
            let bytes = if *module == "main" {
                main.clone()
            } else {
                b"NSO0".to_vec()
            };
            fs::write(dump.join("exefs").join(module), bytes).unwrap();
        }
        fs::write(dump.join("romfs").join("map").join("ma01a.wilay"), b"map").unwrap();

        let zig = root.0.join("zig");
        elf(&zig);
        let engine = NativeLinuxSetup {
            zig: Some(zig),
            host_is_linux: true,
            search_path: false,
        };
        let runner = FakeRunner::ok();
        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let request = SetupRequest {
            python: PathBuf::new(),
            payload_root: root.0.join("app"),
            install_root: root.0.clone(),
            input: GameInput::Dump(dump),
            jobs: 0,
            dry_run: false,
            skip: Vec::new(),
            aoc_dir: None,
        };
        let mut opts = options(false);
        opts.game = crate::game::GameKind::Xc1;
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        // The front half has no payload to bootstrap and no build script to run; keep the test on
        // the imported dump and let the link refuse the missing script.
        opts.run_upstream_doctor = false;
        opts.native_build_script = Some(root.0.join("missing-build_native_boot.sh"));
        let report = orchestrator.run(&request, &opts, &CancelToken::new());

        assert_eq!(report.step("ingest").unwrap().state, StepRunState::Done);
        assert!(root.0.join("exefs").join("main").is_file());
        assert!(root
            .0
            .join("romfs")
            .join("map")
            .join("ma01a.wilay")
            .is_file());
        let lift = report.step("lift").expect("lift row");
        assert_eq!(lift.state, StepRunState::Done, "{}", lift.detail);
        assert!(root
            .0
            .join("build")
            .join("exefs-patched")
            .join("m3_state.json")
            .is_file());
        assert!(report
            .steps
            .iter()
            .any(|step| step.id == "ingest" && step.detail.contains("no copy")));
        // No bootstrap or lift child was started: XB1 stages the modules and leaves the lift to
        // its own build script.
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
        let link = report.step("link").expect("link row");
        assert_eq!(link.state, StepRunState::Failed);
        assert!(
            link.detail.contains("build_native_boot.sh"),
            "{}",
            link.detail
        );
        assert_eq!(report.step("shaders").unwrap().state, StepRunState::Pending);
        assert_eq!(report.step("done").unwrap().state, StepRunState::Pending);

        // A retry reuses the install-root view: ingest and lift are skipped, nothing is extracted
        // or staged again, and the link still fails closed because no build script exists.
        let mut retry = options(false);
        retry.game = crate::game::GameKind::Xc1;
        retry.build_target = crate::runtime::BuildTarget::LinuxGnu;
        retry.run_upstream_doctor = false;
        retry.native_build_script = Some(root.0.join("missing-build_native_boot.sh"));
        retry.resume = true;
        let second = orchestrator.run(&request, &retry, &CancelToken::new());
        let ingest = second.step("ingest").expect("ingest row");
        assert_eq!(ingest.state, StepRunState::Skipped);
        assert!(
            ingest.detail.contains("already complete"),
            "{}",
            ingest.detail
        );
        assert_eq!(second.step("lift").unwrap().state, StepRunState::Skipped);
        assert_eq!(second.step("link").unwrap().state, StepRunState::Failed);
        assert!(runner.calls().is_empty(), "{:?}", runner.calls());
        assert!(root.0.join("exefs").join("main").is_file());
        assert!(root
            .0
            .join("romfs")
            .join("map")
            .join("ma01a.wilay")
            .is_file());
    }

    #[test]
    fn an_install_without_an_unburger_provider_completes() {
        // UNBURGER is optional. With the Original game selected the composition root supplies
        // `translation: None`, so the package pipeline must complete every non-translation step
        // without ever needing a provider. Nothing here touches the network or an install.
        let (root, engine, _hook, runner) = full_fixture("no-unburger");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert!(report.error.is_none(), "{:?}", report.error);
        let ids: Vec<&str> = report.steps.iter().map(|step| step.id).collect();
        assert_eq!(ids, ["doctor", "ingest", "lift", "link", "shaders", "done"]);
        assert!(!ids.contains(&"translation"));
    }

    #[test]
    fn every_package_upstream_step_runs_the_prepared_adapter_and_exports_the_managed_python() {
        let (root, engine, hook, runner) = full_fixture("adapter-all-steps");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let result = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert!(result.error.is_none(), "{:?}", result.error);

        // `prepare_adapter` runs in the doctor step, before ingest/lift/shaders, and produces the
        // fully patched copy (link + Python resolution).
        let adapter = crate::setup::native_link::adapter_work_path(&root.0);
        assert!(adapter.is_file());
        assert_eq!(
            crate::updates::checksum::sha256_hex(&fs::read(&adapter).unwrap()),
            crate::setup::native_link::RESULT_SHA256
        );

        let calls = runner.calls();
        let upstream: Vec<&AdapterCommand> = calls
            .iter()
            .filter(|command| !command.args.iter().any(|arg| arg == "--linux-link"))
            .collect();
        assert!(!upstream.is_empty());
        for command in upstream {
            // The engine argument is the adapter copy, never `<payload>/engine/xc2_setup.py`.
            assert_eq!(
                command.args.get(1).map(String::as_str),
                Some(adapter.to_string_lossy().as_ref()),
                "{}",
                command.display_line()
            );
            // XC2_PYTHON is exported so the engine and its Python children pick the managed venv.
            assert!(command.env.iter().any(|(key, _)| key == "XC2_PYTHON"));
        }
    }

    #[test]
    fn cancel_before_a_step_stops_the_run_and_is_interrupted() {
        let (root, engine, hook, runner) = full_fixture("cancel");
        let cancel = CancelToken::new();
        cancel.cancel();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &cancel);
        assert_eq!(report.state, SetupRunState::Cancelled);
        assert_eq!(report.error.unwrap().reason, SetupFailure::Interrupted);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn cancel_during_a_step_is_reported_not_success() {
        let (root, engine, hook, _) = full_fixture("cancel-mid");
        let cancel = CancelToken::new();
        let cancel_for_runner = cancel.clone();
        let runner = FakeRunner::new(move |_command| {
            cancel_for_runner.cancel();
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &cancel);
        assert_eq!(report.state, SetupRunState::Cancelled);
        assert_eq!(report.error.unwrap().step, "doctor");
    }

    #[test]
    fn resume_skips_completed_artifacts_and_runs_only_the_rest() {
        let (root, engine, hook, runner) = full_fixture("resume");
        let mut opts = options(false);
        opts.resume = true;
        // Mark doctor/ingest/lift as done with real artifacts.
        write_status(
            &root.0,
            SetupRunState::Complete,
            "lift",
            &[
                StepRun {
                    id: "doctor",
                    title: "Check this machine",
                    state: StepRunState::Done,
                    progress: None,
                    checkpoints: Vec::new(),
                    detail: String::new(),
                },
                StepRun {
                    id: "ingest",
                    title: "Read the game files",
                    state: StepRunState::Done,
                    progress: None,
                    checkpoints: Vec::new(),
                    detail: String::new(),
                },
                StepRun {
                    id: "lift",
                    title: "Recompile the game code",
                    state: StepRunState::Done,
                    progress: None,
                    checkpoints: Vec::new(),
                    detail: String::new(),
                },
            ],
            StepProgress { done: 3, total: 6 },
            "done",
        )
        .unwrap();
        run_manifest_update(&root.0, "lift", "done", "complete").unwrap();

        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        assert_eq!(report.step("ingest").unwrap().state, StepRunState::Skipped);
        assert_eq!(report.step("lift").unwrap().state, StepRunState::Skipped);
        // The upstream manifest already records a non-empty `link` entry and `xc2_boot.exe`, so an
        // imported build reuses it. Doctor re-runs its native check; shaders/done run.
        assert_eq!(report.step("link").unwrap().state, StepRunState::Skipped);
        let called = runner.calls();
        let link_calls = called
            .iter()
            .filter(|command| command.args.iter().any(|a| a == "--linux-link"))
            .count();
        assert_eq!(link_calls, 0);
        let upstream_steps: Vec<String> = called
            .iter()
            .filter_map(|command| {
                let index = command.args.iter().position(|arg| arg == "--skip")?;
                command.args.get(index + 1).cloned()
            })
            .collect();
        // Every other per-step invocation lists `lift` in `--skip`; if the lift step had run,
        // its own invocation would be the one that omits it.
        assert!(upstream_steps
            .iter()
            .all(|skip| skip.split(',').any(|s| s == "lift")));
    }

    #[test]
    fn a_forced_step_runs_while_other_completed_steps_stay_skipped() {
        let (root, engine, hook, runner) = full_fixture("force-resume");
        let mut opts = options(false);
        opts.resume = true;
        opts.force = vec!["ingest"];
        write_status(
            &root.0,
            SetupRunState::Complete,
            "lift",
            &[
                StepRun {
                    id: "doctor",
                    title: "Check this machine",
                    state: StepRunState::Done,
                    progress: None,
                    checkpoints: Vec::new(),
                    detail: String::new(),
                },
                StepRun {
                    id: "ingest",
                    title: "Read the game files",
                    state: StepRunState::Done,
                    progress: None,
                    checkpoints: Vec::new(),
                    detail: String::new(),
                },
                StepRun {
                    id: "lift",
                    title: "Recompile the game code",
                    state: StepRunState::Done,
                    progress: None,
                    checkpoints: Vec::new(),
                    detail: String::new(),
                },
            ],
            StepProgress { done: 3, total: 6 },
            "done",
        )
        .unwrap();
        run_manifest_update(&root.0, "lift", "done", "complete").unwrap();

        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        // The forced step ran even though its artifact is current; every other completed step
        // was still skipped. A direct shader or relink action therefore never repeats ingest,
        // translation or lift.
        assert_eq!(report.step("ingest").unwrap().state, StepRunState::Done);
        assert_eq!(report.step("lift").unwrap().state, StepRunState::Skipped);
        assert_eq!(report.step("link").unwrap().state, StepRunState::Skipped);
        assert!(runner.calls().iter().any(|command| {
            let skip: Vec<&str> = command
                .args
                .iter()
                .position(|arg| arg == "--skip")
                .and_then(|index| command.args.get(index + 1))
                .map(|text| text.split(',').collect())
                .unwrap_or_default();
            // The ingest invocation is the only one that does not list `ingest` in `--skip`.
            !skip.contains(&"ingest")
        }));
    }

    #[test]
    fn manifest_updates_preserve_upstream_link_lift_unburger_and_add_version() {
        let root = TempDir::new("manifest-preserve");
        let build = root.0.join("build");
        fs::create_dir_all(&build).unwrap();
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        // A document without `version` is exactly what an older Rust writer produced; upstream
        // `load_install_manifest()` would return `{}` for it.
        fs::write(
            build.join("install-manifest.json"),
            format!(
                r#"{{"lift":{{"main":"hash"}},"link":"{sha}","unburger":{{"version":"1.2.3"}}}}"#
            ),
        )
        .unwrap();

        run_manifest_update(&root.0, "shaders", "done", "shader step done").unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(build.join("install-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(value["version"], 1, "{value}");
        assert_eq!(value["link"], serde_json::json!(sha), "{value}");
        assert_eq!(value["lift"]["main"], "hash", "{value}");
        assert_eq!(value["unburger"]["version"], "1.2.3", "{value}");
        assert_eq!(
            value["launcher_setup"]["steps"]["shaders"]["state"], "done",
            "{value}"
        );

        // A second update (Refresh/resume) never drops the recorded link.
        run_manifest_update(&root.0, "done", "done", "setup complete").unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(build.join("install-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(value["link"], serde_json::json!(sha), "{value}");
        assert_eq!(value["version"], 1, "{value}");
        let _ = fs::remove_dir_all(&root.0);
    }

    #[test]
    fn resume_reuses_a_string_link_and_finalizes_the_deferred_m3_state() {
        let (root, engine, hook, runner) = full_fixture("resume-string-link");
        let sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        fs::write(
            root.0.join("build/install-manifest.json"),
            format!(
                r#"{{"version":1,"lift":{{"main":"hash"}},"link":"{sha}","unburger":{{"version":"1.2.3"}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            root.0.join("build/m3_pending.json"),
            r#"{"modules":{"main":"fingerprint"}}"#,
        )
        .unwrap();
        fs::write(
            root.0.join("nxrt.ini"),
            "[mods]\norder = UNBURGER\npending_rebuild = 1\n",
        )
        .unwrap();

        let mut opts = options(false);
        opts.resume = true;
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        assert_eq!(report.step("link").unwrap().state, StepRunState::Skipped);
        assert!(runner
            .calls()
            .iter()
            .all(|command| !command.args.iter().any(|arg| arg == "--linux-link")));

        // The verified reused link promoted the staged state and cleared the pending flag.
        assert!(root.0.join("build/m3_applied.json").is_file());
        assert!(!root.0.join("build/m3_pending.json").exists());
        let ini = fs::read_to_string(root.0.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = 1"), "{ini}");
        assert!(ini.contains("order = UNBURGER"), "{ini}");
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(root.0.join("build/install-manifest.json")).unwrap())
                .unwrap();
        assert_eq!(value["link"], serde_json::json!(sha), "{value}");
        assert_eq!(value["unburger"]["version"], "1.2.3", "{value}");
        let _ = fs::remove_dir_all(&root.0);
    }

    /// The complete cache must not hide the runtime discovery inbox: a Play session that dumps a
    /// block the cache cannot translate makes the shaders step incomplete again, while the final
    /// artifact gate still accepts the valid cache.
    #[test]
    fn a_queued_discovery_block_forces_the_shaders_step_to_run_on_resume() {
        let root = TempDir::new("resume-shader-inbox");
        complete_install(&root.0);
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs/bf2.ard"), b"archive").unwrap();
        let cache = root.0.join("shader_cache/spirv");
        fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
        fs::write(cache.join("archive.spv"), b"spv").unwrap();
        crate::setup::archive_shaders::write_prefilled(&root.0, "complete").unwrap();
        fs::write(
            root.0.join("shader_cache/prepare.state"),
            PREPARE_STATE.as_bytes(),
        )
        .unwrap();
        crate::setup::prepare_signature::write_signature(
            crate::game::GameKind::Xc2,
            &root.0,
            &root.0.join("xc2_boot"),
        )
        .unwrap();
        run_manifest_update(&root.0, "shaders", "done", "complete").unwrap();

        let target = crate::runtime::BuildTarget::LinuxGnu;
        let game = crate::game::GameKind::Xc2;
        let claimed = || {
            resume_completed_steps(
                &request(&root.0),
                SetupMode::Package,
                false,
                target,
                game,
                None,
                None,
                None,
                None,
            )
        };
        assert!(claimed().contains("shaders"));
        assert!(step_artifact_complete(
            &root.0,
            &root.0.join("app"),
            "shaders",
            target,
            game,
            None,
            None,
            None,
            None,
        ));

        let missing = root.0.join("work/native/missing");
        fs::create_dir_all(&missing).unwrap();
        fs::write(missing.join("code_9f.bin"), b"code").unwrap();
        fs::write(missing.join("ctrl_9f.bin"), b"ctrl").unwrap();
        fs::write(
            missing.join("manifest.tsv"),
            "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
             run_1\tfragment\t9f\tcode_9f.bin\tctrl_9f.bin\n",
        )
        .unwrap();
        assert!(
            !claimed().contains("shaders"),
            "a queued block must force the shaders step"
        );
        // A pending queue is work, not a broken artifact: the final gate still accepts it.
        assert!(step_artifact_complete(
            &root.0,
            &root.0.join("app"),
            "shaders",
            target,
            game,
            None,
            None,
            None,
            None,
        ));

        fs::write(cache.join("9f.spv"), b"spv").unwrap();
        fs::write(
            cache.join("results.tsv"),
            b"hash\tresources\narchive\t\n9f\t\n",
        )
        .unwrap();
        crate::setup::archive_shaders::prune_translated(&missing, &cache).unwrap();
        assert!(claimed().contains("shaders"));
    }

    /// The native Windows shader row is complete only with the translated cache *and* a
    /// preparation written against the `.exe` the link produced. The shared helper derives the
    /// suffix-less path, so this guards the Windows gate from silently reporting every finished
    /// install stale.
    #[test]
    fn windows_native_shader_gate_uses_the_exe_preparation() {
        let root = TempDir::new("windows-shader-gate");
        let install = &root.0;
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"archive").unwrap();
        let cache = install.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();
        fs::write(install.join("xc2_boot.exe"), b"MZ").unwrap();
        fs::write(
            install.join("shader_cache/prepare.state"),
            PREPARE_STATE.as_bytes(),
        )
        .unwrap();
        crate::setup::prepare_signature::write_signature(
            crate::game::GameKind::Xc2,
            install,
            &install.join("xc2_boot.exe"),
        )
        .unwrap();
        let target = crate::runtime::BuildTarget::WindowsNative;
        let game = crate::game::GameKind::Xc2;
        let claimed = || {
            step_artifact_complete(
                install,
                &install.join("app"),
                "shaders",
                target,
                game,
                None,
                None,
                None,
                None,
            )
        };
        assert!(
            !claimed(),
            "a preparation without translated shaders is not complete"
        );
        fs::write(cache.join("archive.spv"), b"spv").unwrap();
        fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
        assert!(
            !claimed(),
            "the prefill marker is part of the cache contract"
        );
        crate::setup::archive_shaders::write_prefilled(install, "complete").unwrap();
        assert!(claimed());
        assert!(crate::setup::native_windows::shaders_complete(
            install, game
        ));
        // The suffix-less readiness helper would report Stale here; the GUI and the gate must not.
        assert!(!crate::setup::archive_shaders::native_shaders_step_complete(game, install));
    }

    #[test]
    fn windows_native_resume_gate_sees_the_windows_shader_inbox() {
        let root = TempDir::new("windows-shader-inbox");
        let install = &root.0;
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"archive").unwrap();
        let cache = install.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();
        fs::write(install.join("xc2_boot.exe"), b"MZ").unwrap();
        fs::write(cache.join("archive.spv"), b"spv").unwrap();
        fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
        crate::setup::archive_shaders::write_prefilled(install, "complete").unwrap();
        fs::write(
            install.join("shader_cache/prepare.state"),
            PREPARE_STATE.as_bytes(),
        )
        .unwrap();
        let game = crate::game::GameKind::Xc2;
        let prepare = crate::setup::native_windows::prepare_layout(install, game);
        crate::setup::prepare_signature::write_signature_with_layout(
            game,
            install,
            &install.join("xc2_boot.exe"),
            &prepare,
        )
        .unwrap();
        let request = request(install);
        let reusable = || {
            completed_step_reusable(
                &request,
                "shaders",
                crate::runtime::BuildTarget::WindowsNative,
                game,
                None,
                None,
                None,
                None,
            )
        };
        assert!(reusable());
        let queued = |dir: &std::path::Path| {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("code_9f.bin"), b"code").unwrap();
            fs::write(dir.join("ctrl_9f.bin"), b"ctrl").unwrap();
            fs::write(
                dir.join("manifest.tsv"),
                "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
                 run_1\tfragment\t9f\tcode_9f.bin\tctrl_9f.bin\n",
            )
            .unwrap();
        };
        // The Linux inbox is not the one the Windows Play plan fills.
        queued(&install.join("work/native/missing"));
        assert!(reusable());
        queued(&install.join("work/native-windows/missing"));
        assert!(
            !reusable(),
            "a queued Windows runtime block must force the shaders step"
        );
    }

    /// A complete cache means the two-minute headless pass has nothing left to name. A later Setup
    /// must translate the queued blocks directly instead of relaunching the game.
    #[test]
    fn a_complete_cache_translates_queued_blocks_without_relaunching_the_game() {
        let root = TempDir::new("inbox-translate-only");
        let install = &root.0;
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs").join("bf2.ard"), b"ard").unwrap();
        let exe = install.join("xc2_boot");
        fs::write(&exe, b"\x7fELF\x02\x01\x01\x00native").unwrap();
        fs::create_dir_all(install.join("build/native")).unwrap();
        fs::write(
            install.join("build/native/install-manifest.json"),
            br#"{"lift":{"main":"hash"},"link":{"main":"hash"}}"#,
        )
        .unwrap();
        let shader_dir = install.join("app/tools/shader-cache");
        fs::create_dir_all(&shader_dir).unwrap();
        for script in ["build_cache.py", "extract_embedded.py", "ard_index.py"] {
            fs::write(shader_dir.join(script), b"# fixture\n").unwrap();
        }
        let harness = install.join("spirv_harness");
        fs::write(&harness, b"\x7fELF\x02\x01\x01\x00harness").unwrap();

        let cache = install.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
        fs::write(cache.join("archive.spv"), b"spv").unwrap();
        crate::setup::archive_shaders::write_prefilled(install, "complete").unwrap();

        let missing = install.join("work/native/missing");
        fs::create_dir_all(&missing).unwrap();
        fs::write(missing.join("code_9f.bin"), b"code").unwrap();
        fs::write(missing.join("ctrl_9f.bin"), b"ctrl").unwrap();
        fs::write(
            missing.join("manifest.tsv"),
            "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
             run_1\tfragment\t9f\tcode_9f.bin\tctrl_9f.bin\n",
        )
        .unwrap();

        let exe_for_runner = exe.clone();
        let cache_for_runner = cache.clone();
        let runner = FakeRunner::new(move |command| {
            assert_ne!(
                command.program,
                exe_for_runner,
                "a complete cache must not relaunch the game: {}",
                command.display_line()
            );
            let script = command.args.get(1).cloned().unwrap_or_default();
            if script.ends_with("build_cache.py") {
                assert!(command.args.iter().any(|arg| arg == "--blocks"));
                fs::write(cache_for_runner.join("9f.spv"), b"spv").unwrap();
                fs::write(
                    cache_for_runner.join("results.tsv"),
                    b"hash\tresources\narchive\t\n9f\t\n",
                )
                .unwrap();
                return Ok(CommandOutput {
                    status: 0,
                    stdout:
                        "{\"translated\":1,\"installed\":1,\"rejected\":0,\"event\":\"done\"}\n"
                            .into(),
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.shader_harness = Some(harness);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("the queued blocks translate from a complete cache");

        assert!(
            detail.contains("1 runtime-discovered block(s) translated"),
            "{detail}"
        );
        assert!(cache.join("9f.spv").is_file());
        assert!(!missing.join("code_9f.bin").exists());
        assert!(!missing.join("ctrl_9f.bin").exists());
        assert!(runner
            .calls()
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--blocks")));
        assert!(
            runner.calls().iter().all(|call| call.program != exe),
            "the game ran despite a complete cache"
        );
    }

    #[test]
    fn a_successful_link_child_without_a_manifest_entry_is_not_complete() {
        let (root, engine, hook, runner) = full_fixture("link-no-entry");
        // The executable stays; no top-level `link` evidence exists. The fake link exits 0 and
        // never fabricates the manifest entry, so the run must fail rather than report Complete.
        fs::write(
            root.0.join("build/install-manifest.json"),
            r#"{"version":1,"lift":{"main":"hash"}}"#,
        )
        .unwrap();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert_eq!(report.state, SetupRunState::Failed);
        assert!(!report.completed());
        let error = report.error.unwrap();
        assert_eq!(error.step, "link");
        assert_eq!(error.reason, SetupFailure::ManifestMismatch);
        let _ = fs::remove_dir_all(&root.0);
    }

    #[test]
    fn a_verified_link_run_promotes_pending_and_clears_the_mods_flag() {
        let (root, engine, hook, runner) = full_fixture("link-finalize-run");
        fs::write(
            root.0.join("build/m3_pending.json"),
            r#"{"modules":{"main":"fingerprint"}}"#,
        )
        .unwrap();
        fs::write(
            root.0.join("nxrt.ini"),
            "[xc2]\nfps=60\n\n[mods]\norder = Patch\npending_rebuild = Patch\n",
        )
        .unwrap();

        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        assert!(root.0.join("build/m3_applied.json").is_file());
        assert!(!root.0.join("build/m3_pending.json").exists());
        let ini = fs::read_to_string(root.0.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = Patch"), "{ini}");
        assert!(ini.contains("[xc2]"), "{ini}");
        assert!(ini.contains("order = Patch"), "{ini}");
        let _ = fs::remove_dir_all(&root.0);
    }

    #[test]
    fn a_missing_launch_env_is_never_reported_as_a_complete_setup() {
        let (root, engine, hook, runner) = full_fixture("missing-launch-env");
        fs::remove_file(root.0.join("launch.env")).unwrap();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert_eq!(report.state, SetupRunState::Failed);
        assert!(!report.completed());
        let error = report.error.unwrap();
        assert_eq!(error.step, "done");
        assert!(error.detail.contains("launch.env"), "{}", error.detail);
        let _ = fs::remove_dir_all(&root.0);
    }

    #[test]
    fn missing_zig_is_a_reason_before_the_link_runner_and_never_falls_back() {
        let (root, engine, hook, _) = full_fixture("missing-zig");
        let zig = root.0.join("zig");
        let runner = FakeRunner::new(move |_command| {
            // Simulate Zig disappearing between the doctor check and the link step.
            let _ = fs::remove_file(&zig);
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert_eq!(report.state, SetupRunState::Failed);
        let error = report.error.unwrap();
        assert_eq!(error.step, "link");
        assert_eq!(error.reason, SetupFailure::MissingZig);
        assert!(error.detail.contains("not a fallback"));
        assert!(!runner
            .calls()
            .iter()
            .any(|command| command.args.iter().any(|a| a == "--linux-link")));
    }

    #[test]
    fn windows_zig_is_not_elf_and_no_link_process_starts() {
        let (root, engine, hook, _) = full_fixture("not-elf");
        let zig = root.0.join("zig");
        let runner = FakeRunner::new(move |_command| {
            // Simulate a Windows zig.exe being put in place after the doctor saw a native ELF.
            let _ = fs::write(&zig, b"MZ\x90\x00");
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        });
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        assert_eq!(report.error.unwrap().reason, SetupFailure::NotElf);
        assert!(!runner
            .calls()
            .iter()
            .any(|c| c.args.iter().any(|a| a == "--linux-link")));
    }

    #[test]
    fn doctor_low_disk_and_dump_reasons_are_visible() {
        let (root, engine, hook, runner) = full_fixture("doctor-reason");
        let mut opts = options(false);
        opts.free_data_bytes_override = Some(1);
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &opts, &CancelToken::new());
        let error = report.error.unwrap();
        assert_eq!(error.step, "doctor");
        assert_eq!(error.reason, SetupFailure::DiskSpace);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn doctor_reports_the_shader_harness_and_prefill_as_non_blocking_by_default() {
        let (root, engine, _hook, runner) = full_fixture("shader-doctor");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        // Point the tools root at this fixture so detection never reads the host's tools.
        let mut opts = options(false);
        opts.tools_root = Some(root.0.join("tools"));
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let resolved = orch
            .run_doctor(
                &request(&root.0),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("doctor runs");
        let check = resolved
            .doctor
            .checks
            .iter()
            .find(|check| check.id == "shader-harness")
            .expect("shader-harness check");
        // No harness is installed in the fixture and `require_shader_harness` is off, so the
        // check is a warning rather than a setup failure.
        assert!(check.warning);
        let prefill = resolved
            .doctor
            .checks
            .iter()
            .find(|check| check.id == "shader-prefill")
            .expect("shader-prefill check");
        assert!(prefill.warning);
        let toolchain = resolved.toolchain;
        assert_eq!(
            toolchain
                .tool(crate::toolchain::ToolId::ShaderHarness)
                .unwrap()
                .state,
            crate::toolchain::ToolState::Missing
        );
        assert!(!toolchain.ready());
    }

    #[test]
    fn a_missing_required_harness_fails_the_doctor_with_a_clear_reason() {
        let (root, engine, _hook, runner) = full_fixture("shader-required");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.tools_root = Some(root.0.join("tools"));
        opts.shader_harness = Some(root.0.join("missing/spirv_harness"));
        opts.require_shader_harness = true;
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let resolved = orch
            .run_doctor(
                &request(&root.0),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("doctor evaluates");
        assert!(!resolved.doctor.ok);
        assert_eq!(resolved.doctor.reason, Some(SetupFailure::ShaderHarness));
    }

    #[test]
    fn explicit_install_root_is_required() {
        let (root, engine, hook, runner) = full_fixture("consent");
        let mut opts = options(false);
        opts.install_root_explicit = false;
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &opts, &CancelToken::new());
        let error = report.error.expect("consent refusal");
        assert_eq!(error.reason, SetupFailure::ConsentRequired);
        assert!(
            error.detail.contains("explicitly chosen install root"),
            "{}",
            error.detail
        );
        assert!(
            error.detail.contains("XC2_INSTALL_ROOT"),
            "{}",
            error.detail
        );
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn translation_without_a_hook_is_not_silently_skipped() {
        let (root, engine, _hook, runner) = full_fixture("no-hook");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(true), &CancelToken::new());
        let error = report.error.unwrap();
        assert_eq!(error.step, "translation");
        assert_eq!(error.reason, SetupFailure::TranslationUnavailable);
    }

    #[test]
    fn link_progress_keeps_unit_one_every_tenth_and_the_last() {
        let tracker = {
            let mut tracker = ProgressTracker::default();
            for line in [
                "native compile 1/109",
                "native compile 2/109",
                "native compile 10/109",
                "native compile 11/109",
                "native compile 109/109",
            ] {
                tracker.ingest(line);
            }
            tracker
        };
        let (last, checkpoints) = tracker.for_step("link");
        assert_eq!(
            last,
            Some(StepProgress {
                done: 109,
                total: 109
            })
        );
        assert_eq!(
            checkpoints,
            vec![
                StepProgress {
                    done: 1,
                    total: 109
                },
                StepProgress {
                    done: 10,
                    total: 109
                },
                StepProgress {
                    done: 109,
                    total: 109
                },
            ]
        );
    }

    #[test]
    fn native_windows_link_progress_records_checkpoints_and_labels() {
        let mut tracker = ProgressTracker::default();
        for line in [
            "@progress link 1 7 compiling main/module_main.cpp (1/7)",
            "@progress link 2 7 reusing sdk/module_sdk.cpp (2/7)",
            "@progress link 7 7 compiling rtld/module_rtld.cpp (7/7)",
        ] {
            tracker.ingest(line);
        }
        let (last, checkpoints) = tracker.for_step("link");
        assert_eq!(last, Some(StepProgress { done: 7, total: 7 }));
        assert_eq!(
            checkpoints,
            vec![
                StepProgress { done: 1, total: 7 },
                StepProgress { done: 7, total: 7 },
            ]
        );
        assert_eq!(
            progress_message("@progress link 1 7 compiling main/module_main.cpp (1/7)").as_deref(),
            Some("compiling main/module_main.cpp (1/7)")
        );
        assert_eq!(progress_message("@progress link 1 7"), None);
    }

    #[test]
    fn progress_parser_understands_upstream_and_adapter_lines() {
        assert_eq!(
            parse_progress_line("@progress setup 3 7"),
            Some(SetupProgressEvent::Overall(StepProgress {
                done: 3,
                total: 7
            }))
        );
        assert_eq!(
            parse_progress_line("@progress lift 2 7 lifting"),
            Some(SetupProgressEvent::Step {
                step: "lift".into(),
                progress: StepProgress { done: 2, total: 7 }
            })
        );
        assert_eq!(
            parse_progress_line("[12/345] Building CXX object"),
            Some(SetupProgressEvent::Step {
                step: "build".into(),
                progress: StepProgress {
                    done: 12,
                    total: 345
                }
            })
        );
        assert_eq!(
            parse_progress_line("lift main (3/7)"),
            Some(SetupProgressEvent::Step {
                step: "lift".into(),
                progress: StepProgress { done: 3, total: 7 }
            })
        );
        assert_eq!(parse_progress_line("no counter here"), None);
    }

    #[test]
    fn manifest_update_preserves_upstream_keys_and_is_atomic() {
        let root = TempDir::new("manifest");
        fs::create_dir_all(root.0.join("build")).unwrap();
        fs::write(
            root.0.join("build").join("install-manifest.json"),
            br#"{"lift":{"main":"h"},"link":{"main":"h"},"unburger":{"installed":true}}"#,
        )
        .unwrap();
        run_manifest_update(&root.0, "shaders", "done", "cached").unwrap();
        let value: serde_json::Value = serde_json::from_slice(
            &fs::read(root.0.join("build").join("install-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(value["lift"]["main"], "h");
        assert_eq!(value["unburger"]["installed"], true);
        assert_eq!(value["launcher_setup"]["steps"]["shaders"]["state"], "done");
        assert!(!root
            .0
            .join("build")
            .join("install-manifest.json.tmp")
            .exists());
    }

    #[test]
    fn log_and_status_paths_are_the_documented_ones() {
        assert_eq!(
            setup_log_path(Path::new("/g")),
            PathBuf::from("/g/work/setup.log")
        );
        assert_eq!(
            setup_status_path(Path::new("/g")),
            PathBuf::from("/g/setup/status.json")
        );
    }

    #[test]
    fn log_tail_is_bounded_and_read_only() {
        let root = TempDir::new("tail");
        fs::create_dir_all(root.0.join("work")).unwrap();
        let path = root.0.join("work").join("setup.log");
        fs::write(&path, "a\nb\nc\nd\n").unwrap();
        assert_eq!(read_log_tail(&path, 2), vec!["c", "d"]);
        assert_eq!(
            read_log_tail(&root.0.join("missing.log"), 4),
            Vec::<String>::new()
        );
    }

    #[test]
    fn cancelled_status_file_is_written_with_the_reason() {
        let (root, engine, hook, runner) = full_fixture("cancel-status");
        let cancel = CancelToken::new();
        cancel.cancel();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let _ = orch.run(&request(&root.0), &options(false), &cancel);
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(setup_status_path(&root.0)).unwrap()).unwrap();
        assert_eq!(value["state"], "cancelled");
    }

    #[test]
    fn skip_list_is_every_other_upstream_step_and_always_skips_link() {
        for mode in [SetupMode::Package, SetupMode::Checkout] {
            let steps = super::super::upstream_steps(mode);
            for id in steps {
                let skip = skip_list(id, mode);
                assert_eq!(skip.len(), steps.len() - 1, "{mode:?} {id}");
                assert!(!skip.contains(id), "{mode:?} {id} must not skip itself");
                for other in steps {
                    assert_eq!(
                        skip.contains(other),
                        other != id,
                        "{mode:?} {id}: skip={skip:?}, other={other}"
                    );
                }
            }
        }
        // The exact doctor invocation: everything else, including link.
        assert_eq!(
            skip_list("doctor", SetupMode::Package),
            vec!["ingest", "lift", "link", "shaders", "done"]
        );
        assert_eq!(
            skip_list("ingest", SetupMode::Package),
            vec!["doctor", "lift", "link", "shaders", "done"]
        );
        assert_eq!(
            skip_list("doctor", SetupMode::Checkout),
            vec!["sources", "runtime", "ingest", "lift", "link", "done"]
        );
    }

    #[test]
    fn the_pinned_engine_step_lists_match_the_constants() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/vendor/xc2/setup/xc2_setup.py");
        let text = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("cannot read the pinned engine {}: {error}", path.display())
        });
        let mut sections: Vec<Vec<String>> = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for line in text.lines() {
            let line = line.trim();
            if line == "steps = [" {
                current = Some(Vec::new());
                continue;
            }
            let Some(names) = current.as_mut() else {
                continue;
            };
            if line.starts_with(']') {
                sections.push(names.clone());
                current = None;
                continue;
            }
            if let Some(rest) = line.strip_prefix("(\"") {
                if let Some((name, _)) = rest.split_once('"') {
                    names.push(name.to_string());
                }
            }
        }
        assert_eq!(
            sections.len(),
            2,
            "the pinned engine must have two step lists"
        );
        let package: Vec<&str> = sections[0].iter().map(String::as_str).collect();
        let checkout: Vec<&str> = sections[1].iter().map(String::as_str).collect();
        assert_eq!(package, super::super::UPSTREAM_PACKAGE_STEPS);
        assert_eq!(checkout, super::super::UPSTREAM_CHECKOUT_STEPS);
    }

    #[test]
    fn an_upstream_skip_marker_is_not_a_completed_stage() {
        let stages = parse_upstream_stages(
            "[10:00:00] STEP: doctor done 0.0s the package carries everything\n\
             [10:00:00] STEP: ingest done 0.0s skipped\n",
            super::super::UPSTREAM_PACKAGE_STEPS,
        );
        assert_eq!(stages.len(), 2);
        assert!(stages[0].completed && !stages[0].skipped);
        assert!(stages[1].completed && stages[1].skipped);
    }

    #[test]
    fn doctor_then_link_is_reported_as_an_orchestration_error_not_nothing_was_lifted() {
        let (root, engine, hook, _) = full_fixture("unexpected-link");
        let runner = FakeRunner::new(|command| {
            if command.args.iter().any(|arg| arg == "--linux-link") {
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            Ok(CommandOutput {
                status: 1,
                stdout: "STEP: doctor done 0.0s the package carries everything\n\
                         STEP: link FAILED 0.0s nothing was lifted\n"
                    .into(),
                stderr: String::new(),
            })
        });
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let report = orch.run(&request(&root.0), &options(false), &CancelToken::new());
        let error = report.error.expect("an orchestration error");
        assert_eq!(error.step, "doctor");
        assert_eq!(error.reason, SetupFailure::UnexpectedStage);
        assert!(
            error.detail.contains("unexpected step `link`"),
            "{}",
            error.detail
        );
        assert!(
            error.detail.contains("intended `doctor`")
                || error.detail.contains("only for `doctor`"),
            "{}",
            error.detail
        );
        // The technical upstream line is still in the log for diagnosis.
        let log = fs::read_to_string(setup_log_path(&root.0)).unwrap();
        assert!(log.contains("nothing was lifted"), "{log}");
    }

    #[test]
    fn a_stale_applied_patch_set_forces_the_lift_and_a_verified_original_link_clears_it() {
        let root = TempDir::new("patch-set-current");
        let install = &root.0;
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in crate::setup::native_artifacts::MODULES {
            fs::write(install.join("exefs").join(module), b"NSO0-original").unwrap();
            let lifted = install.join("build/lift").join(module);
            fs::create_dir_all(&lifted).unwrap();
            fs::write(lifted.join(format!("module_{module}.cpp")), b"// lifted\n").unwrap();
        }
        fs::write(
            install.join("build/m3_applied.json"),
            r#"{"active":true,"modules":{"main":"unburger","sdk":"unburger"},"applied":[],"unmatched":[]}"#,
        )
        .unwrap();
        assert!(
            !xb2_patch_set_current(install),
            "a patched applied set with no enabled code patch must rerun the lift"
        );

        crate::setup::finalize::finalize_link_state_with(install, true).unwrap();
        assert!(
            xb2_patch_set_current(install),
            "a verified Original link reconciles the applied set"
        );
    }

    #[test]
    fn link_without_a_reusable_lift_fails_before_the_runner() {
        let (root, engine, hook, runner) = full_fixture("link-no-lift");
        fs::remove_dir_all(root.0.join("build").join("lift")).unwrap();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let error = orch
            .run_link(
                &request(&root.0),
                &options(false),
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap_err();
        assert_eq!(error.reason, SetupFailure::IncompleteLift);
        assert!(error.detail.contains("before linking"), "{}", error.detail);
        assert!(runner.calls().is_empty(), "the adapter must not start");
    }

    fn original_native_link_fixture(
        tag: &str,
    ) -> (
        TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        crate::setup::native_artifacts::LiftInputs,
    ) {
        // The published issue #4 shape: package mode, Original selected, every NSO module lifted,
        // no `mods/` and no `build/exefs-patched`. The native link must consume `exefs/`.
        let root = TempDir::new(tag);
        let install = &root.0;
        payload(install);
        let dump = install.join("dump");
        fs::create_dir_all(dump.join("exefs")).unwrap();
        fs::create_dir_all(dump.join("romfs")).unwrap();
        let mut nso = vec![0u8; 0x60];
        nso[..4].copy_from_slice(b"NSO0");
        fs::write(dump.join("exefs").join("main"), nso).unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in crate::setup::native_artifacts::MODULES {
            fs::write(
                install.join("exefs").join(module),
                format!("original-{module}").as_bytes(),
            )
            .unwrap();
            let lifted = install.join("build").join("lift").join(module);
            fs::create_dir_all(&lifted).unwrap();
            fs::write(lifted.join(format!("module_{module}.cpp")), b"// lifted\n").unwrap();
        }
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"ard-fixture").unwrap();
        let lift = crate::setup::native_build::native_lift(install).unwrap();
        fs::create_dir_all(install.join("build")).unwrap();
        fs::write(
            install.join("build/install-manifest.json"),
            serde_json::to_string(&serde_json::json!({"version": 1, "lift": lift})).unwrap(),
        )
        .unwrap();

        let runtime_native = install.join("runtime-native");
        let write = |path: PathBuf, bytes: &[u8]| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        write(
            runtime_native.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        );
        write(
            runtime_native.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        );
        let upstream = runtime_native.join("vendor/xc2");
        write(upstream.join("src/xc2_stub.cpp"), b"// stub\n");
        write(upstream.join("src/xc2_modules.h"), b"// modules\n");
        let script = runtime_native.join("targets/xc2ns2/native/build_native_boot.sh");
        write(script.clone(), b"#!/bin/sh\nexit 0\n");
        (root, script, runtime_native, upstream, lift)
    }

    #[test]
    fn a_fresh_original_install_links_natively_without_patched_staging() {
        let (root, script, runtime_native, upstream, lift) =
            original_native_link_fixture("original-native-link");
        let install = &root.0;
        let exe = install.join("xc2_boot");
        let exe_for_runner = exe.clone();
        let install_for_runner = install.clone();
        let runner = FakeRunner::new(move |command| {
            let exefs = command
                .env
                .iter()
                .find(|(key, _)| key == "XC2_EXEFS")
                .map(|(_, value)| PathBuf::from(value))
                .expect("the native build names its ExeFS input");
            assert_eq!(exefs, install_for_runner.join("exefs"));
            assert_eq!(command.cwd, install_for_runner);
            assert!(!install_for_runner.join("build/exefs-patched").exists());
            native_elf_with_build_id(&exe_for_runner, b"original");
            Ok(CommandOutput {
                status: 0,
                stdout: "native compile 1/109\nnative compile 109/109\n".into(),
                stderr: String::new(),
            })
        });
        let orch = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.native_build_script = Some(script);
        opts.native_runtime_root = Some(runtime_native);
        opts.native_upstream_root = Some(upstream);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orch
            .run_native_elf_link(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("a fresh Original install links without a staging copy");
        assert!(detail.contains("native ELF link completed"), "{detail}");
        assert!(crate::setup::native_build::native_ready(install));
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(install.join("build/native/install-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest["lift"],
            serde_json::to_value(&lift).expect("lift serializes")
        );
        assert!(!install.join("build/exefs-patched").exists());
        assert!(!install.join("mods").exists());
    }

    #[test]
    fn native_elf_link_exports_the_resolved_python_to_the_build_command() {
        let (root, script, runtime_native, upstream, _) =
            original_native_link_fixture("native-link-python");
        let install = &root.0;
        let python = install.join("python-payload/bin/python3");
        let exe = install.join("xc2_boot");
        let exe_for_runner = exe.clone();
        let install_for_runner = install.clone();
        let python_for_runner = python.clone();
        let runner = FakeRunner::new(move |command| {
            let value = command
                .env
                .iter()
                .find(|(key, _)| key == "XC2_PYTHON")
                .map(|(_, value)| value.clone())
                .expect("the native build names its resolved interpreter");
            assert_eq!(value, python_for_runner.to_string_lossy());
            assert!(!value.is_empty());
            assert_eq!(command.cwd, install_for_runner);
            assert!(!install_for_runner.join("build/exefs-patched").exists());
            native_elf_with_build_id(&exe_for_runner, b"original");
            Ok(CommandOutput {
                status: 0,
                stdout: "native compile 1/109\nnative compile 109/109\n".into(),
                stderr: String::new(),
            })
        });
        let orch = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.native_build_script = Some(script);
        opts.native_runtime_root = Some(runtime_native);
        opts.native_upstream_root = Some(upstream);
        let mut request = request(install);
        request.python = python;
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        orch.run_native_elf_link(&request, &opts, &CancelToken::new(), &mut log, &mut tracker)
            .expect("the native link exports the resolved interpreter");
        assert_eq!(runner.calls().len(), 1);
    }

    #[test]
    fn a_missing_native_build_script_fails_as_native_not_a_windows_link() {
        let (root, engine, hook, runner) = full_fixture("native-link-no-script");
        // The explicit path does not exist, so script resolution must fail instead of walking up
        // to the launcher source tree: LinuxGnu never degrades to the Windows adapter, and the
        // failure names the native build.
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.native_build_script = Some(root.0.join("missing-native-build.sh"));
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let error = orch
            .run_link(
                &request(&root.0),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap_err();
        assert_eq!(error.reason, SetupFailure::NativeBuild);
        assert!(
            error.detail.contains("could not find")
                || error.detail.contains("does not exist")
                || error.detail.contains("native build script"),
            "{}",
            error.detail
        );
        assert!(
            runner.calls().is_empty(),
            "a failed native probe must not start the Windows link adapter: {:?}",
            runner.calls()
        );
        assert!(
            !root.0.join("xc2_boot").exists(),
            "no native artifact is fabricated on failure"
        );
    }

    #[test]
    fn empty_link_entry_after_exit_zero_is_still_manifest_mismatch() {
        let (root, engine, hook, runner) = full_fixture("link-empty-entry");
        // The adapter can exit 0 after a link; a fabricated/empty `link` entry must not pass.
        fs::write(
            root.0.join("build").join("install-manifest.json"),
            br#"{"lift":{"main":"hash"},"link":""}"#,
        )
        .unwrap();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let error = orch
            .run_link(
                &request(&root.0),
                &options(false),
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap_err();
        assert_eq!(error.reason, SetupFailure::ManifestMismatch);
        assert!(
            error.detail.contains("no non-empty link entry"),
            "{}",
            error.detail
        );
    }

    #[test]
    fn upstream_link_hash_string_is_a_complete_manifest_entry() {
        let (root, engine, hook, runner) = full_fixture("link-string-entry");
        // Upstream writes `link` as the SHA-256 string from link_inputs_hash(), not an object.
        fs::write(
            root.0.join("build").join("install-manifest.json"),
            br#"{"lift":{"tool":"fixture","modules":{"main":"hash"}},"link":"0d0b69bcba88fd5310405b9f7236b6d2cc3ab7709acb3663923cd3bae4668baf"}"#,
        )
        .unwrap();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orch
            .run_link(
                &request(&root.0),
                &options(false),
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap();
        assert_eq!(detail, "native Linux Zig link completed");
    }

    #[test]
    fn manifest_entry_shapes_are_decided_by_evidence_not_by_type() {
        use serde_json::json;
        assert!(manifest_entry_has_value(&json!({"tool": "x"})));
        assert!(!manifest_entry_has_value(&json!({})));
        assert!(manifest_entry_has_value(&json!(
            "0d0b69bcba88fd5310405b9f7236b6d2cc3ab7709acb3663923cd3bae4668baf"
        )));
        assert!(!manifest_entry_has_value(&json!("")));
        assert!(!manifest_entry_has_value(&json!("   ")));
        assert!(!manifest_entry_has_value(&json!(null)));
        assert!(!manifest_entry_has_value(&json!(1)));
    }

    #[test]
    fn lift_requires_the_translation_artifact_when_translation_is_selected() {
        let (root, engine, hook, runner) = full_fixture("lift-no-translation");
        fs::remove_file(
            root.0
                .join("build")
                .join("exefs-patched")
                .join("m3_state.json"),
        )
        .unwrap();
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let error = orch
            .run_upstream_step(
                "lift",
                &request(&root.0),
                &options(true),
                1,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap_err();
        assert_eq!(error.reason, SetupFailure::TranslationUnavailable);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn skipped_upstream_rows_are_not_resumed_without_artifacts() {
        let root = TempDir::new("resume-skipped");
        payload(&root.0);
        fs::create_dir_all(root.0.join("setup")).unwrap();
        let rows = serde_json::json!({
            "steps": [
                {"name": "doctor", "state": "done", "note": "skipped"},
                {"name": "ingest", "state": "done", "note": "skipped"},
                {"name": "lift", "state": "done", "note": "skipped"},
                {"name": "link", "state": "done", "note": "skipped"},
                {"name": "shaders", "state": "done", "note": "skipped"},
                {"name": "done", "state": "done", "note": "skipped"}
            ]
        });
        fs::write(
            setup_status_path(&root.0),
            serde_json::to_vec(&rows).unwrap(),
        )
        .unwrap();
        let completed = resume_completed_steps(
            &request(&root.0),
            SetupMode::Package,
            false,
            crate::runtime::BuildTarget::WindowsGnu,
            crate::game::GameKind::Xc2,
            None,
            None,
            None,
            None,
        );
        for step in ["ingest", "lift", "link", "shaders", "done"] {
            assert!(
                !completed.contains(step),
                "a skipped row without artifacts must not resume as {step}: {completed:?}"
            );
        }
    }

    #[test]
    fn invoke_upstream_never_runs_the_launcher_owned_link() {
        let (root, engine, hook, runner) = full_fixture("invoke-link-guard");
        let orch = SetupOrchestrator {
            runner: &runner,
            native: engine,
            translation: Some(&hook),
            observer: None,
            bootstrap_http: None,
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let error = orch
            .invoke_upstream(
                "link",
                &request(&root.0),
                SetupMode::Package,
                &[],
                &[],
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap_err();
        assert_eq!(error.reason, SetupFailure::UnexpectedStage);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn a_clean_native_install_translates_prefills_retypes_and_verifies_without_proton() {
        let root = TempDir::new("native-shaders");
        let install = &root.0;
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs").join("bf2.ard"), b"ard-fixture").unwrap();
        fs::write(install.join("xc2_boot"), b"\x7fELF\x02\x01\x01\x00native").unwrap();
        fs::create_dir_all(install.join("build/native")).unwrap();
        fs::write(
            install.join("build/native/install-manifest.json"),
            br#"{"lift":{"main":"hash"},"link":{"main":"hash"}}"#,
        )
        .unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in ["main", "rtld"] {
            fs::write(install.join("exefs").join(module), b"module").unwrap();
        }
        let shader_dir = install.join("app/tools/shader-cache");
        fs::create_dir_all(&shader_dir).unwrap();
        for script in ["build_cache.py", "extract_embedded.py", "ard_index.py"] {
            fs::write(shader_dir.join(script), b"# fixture\n").unwrap();
        }
        fs::create_dir_all(install.join("app/tools/shader")).unwrap();
        fs::write(
            install.join("app/tools/shader/patch_ds_samplers.py"),
            b"# fixture\n",
        )
        .unwrap();
        let harness = install.join("spirv_harness");
        fs::write(&harness, b"\x7fELF\x02\x01\x01\x00harness").unwrap();

        let cache = install.join("shader_cache/spirv");
        let programs = install.join("shader_cache/programs.bin");
        let exe = install.join("xc2_boot");
        let exe_for_assert = exe.clone();
        let cache_for_assert = cache.clone();
        let missing = install.join("work/native/missing");
        let prepare_state = install.join("shader_cache/prepare.state");
        let prepare_cache = install.join("work/native/pipeline_cache.bin");
        let runner = FakeRunner::new(move |command| {
            let ok = |stdout: &str| {
                Ok(CommandOutput {
                    status: 0,
                    stdout: stdout.into(),
                    stderr: String::new(),
                })
            };
            if command.program == exe {
                if command.args.iter().any(|arg| arg == "--prepare-shaders") {
                    // Emulate the runtime's `--prepare-shaders` contract: a finished
                    // `prepare.state` and the persisted cache it claims.
                    if let Some(parent) = prepare_state.parent() {
                        fs::create_dir_all(parent).unwrap();
                    }
                    fs::write(&prepare_state, PREPARE_STATE.as_bytes()).unwrap();
                    if let Some(parent) = prepare_cache.parent() {
                        fs::create_dir_all(parent).unwrap();
                    }
                    fs::write(&prepare_cache, b"cache").unwrap();
                    return ok("");
                }
                // The bounded discovery pass names one block and one ds_debug line.
                fs::create_dir_all(&missing).unwrap();
                fs::write(missing.join("code_fixture.bin"), b"code").unwrap();
                fs::write(missing.join("ctrl_fixture.bin"), b"ctrl").unwrap();
                fs::write(
                    missing.join("manifest.tsv"),
                    "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\nrun_fixture\tfragment\tfixture\tcode_fixture.bin\tctrl_fixture.bin\n",
                )
                .unwrap();
                let log = command
                    .args
                    .iter()
                    .position(|arg| arg == "--log")
                    .and_then(|index| command.args.get(index + 1))
                    .map(PathBuf::from)
                    .unwrap();
                if let Some(parent) = log.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(
                    log,
                    b"[nvn] ds_debug: fs deadbeef samples the stencil plane through a float sampler (s0b1)\n",
                )
                .unwrap();
                return ok("");
            }
            let script = command.args.get(1).cloned().unwrap_or_default();
            if script.ends_with("build_cache.py") {
                fs::create_dir_all(&cache).unwrap();
                if command.args.iter().any(|arg| arg == "--blocks") {
                    fs::write(cache.join("prefilled.spv"), b"spv").unwrap();
                    fs::write(
                        cache.join("results.tsv"),
                        b"hash\tresources\narchive\t\nprefilled\t\n",
                    )
                    .unwrap();
                    // The block run is driven by its `--json` stream now; one installed block is
                    // the success shape.
                    return ok(
                        "{\"translated\":1,\"installed\":1,\"rejected\":0,\"event\":\"done\"}\n",
                    );
                }
                fs::write(cache.join("archive.spv"), b"spv").unwrap();
                fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
                fs::create_dir_all(programs.parent().unwrap()).unwrap();
                fs::write(&programs, b"MPRPRG01").unwrap();
                return ok("[translate] fixture\n");
            }
            if script.ends_with("extract_embedded.py") {
                fs::write(&programs, b"MPRPRG01").unwrap();
                return ok("");
            }
            if script.ends_with("patch_ds_samplers.py") {
                return ok("patched 1 sampler\n");
            }
            ok("")
        });

        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.shader_harness = Some(harness.clone());
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();

        let detail = orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("the native shader pipeline runs without Proton");
        assert!(detail.contains("no Proton/UMU"), "{detail}");
        assert!(install.join("build/prefilled").is_file());
        assert_eq!(
            crate::setup::archive_shaders::count_spv(&cache_for_assert),
            2
        );

        let calls = runner.calls();
        assert!(calls.iter().any(|call| call
            .args
            .windows(2)
            .any(|pair| pair == ["--exefs", "exefs"])));
        assert!(calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--blocks")));
        assert!(calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--prepare-shaders")));
        for call in &calls {
            if call.program == exe_for_assert {
                assert_eq!(
                    call.cwd,
                    install.join("work/native"),
                    "every native run uses the install work directory: {}",
                    call.display_line()
                );
            }
            for arg in &call.args {
                let lower = arg.to_ascii_lowercase();
                assert!(
                    !lower.contains("proton") && !lower.contains("umu") && !lower.ends_with(".exe"),
                    "a native shader command must not name Proton/UMU/Windows: {}",
                    call.display_line()
                );
            }
            for (key, _) in &call.env {
                assert!(
                    !matches!(
                        key.as_str(),
                        "WINEPREFIX" | "PROTONPATH" | "GAMEID" | "STEAM_COMPAT_DATA_PATH"
                    ),
                    "a Proton variable leaked into {}",
                    call.display_line()
                );
            }
        }
        let archive_calls = calls
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "--ard"))
            .count();
        assert_eq!(archive_calls, 1, "the archive walk runs once");

        // A second run reuses the matching stamp and does not re-walk the archive.
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("the second native shader run resumes");
        let archive_calls = runner
            .calls()
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "--ard"))
            .count();
        assert_eq!(
            archive_calls, 1,
            "a matching stamp must not re-translate the archive"
        );
    }

    /// The ingest gate is profile-driven. The pinned XC2 engine accepts only `bf2.ard`, so the
    /// launcher gate must never accept an XB3 tree that lacks `bf3.ard`, and must keep accepting an
    /// XB2 tree with only `bf2.ard`.
    #[test]
    fn ingest_gate_uses_the_profile_archive_and_keeps_xb2_working() {
        let xb3 = TempDir::new("gate-xb3");
        for module in crate::game::GameKind::Xc3.profile().modules {
            let path = xb3.0.join("exefs").join(module);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"NSO0").unwrap();
        }
        fs::create_dir_all(xb3.0.join("romfs")).unwrap();
        fs::write(xb3.0.join("romfs").join("bf2.ard"), b"archive").unwrap();
        assert!(
            !ingest_complete(&xb3.0, crate::game::GameKind::Xc3),
            "an XB3 install must not pass on bf2.ard"
        );
        fs::write(xb3.0.join("romfs").join("bf3.ard"), b"archive").unwrap();
        assert!(ingest_complete(&xb3.0, crate::game::GameKind::Xc3));

        let xb2 = TempDir::new("gate-xb2");
        fs::create_dir_all(xb2.0.join("exefs")).unwrap();
        fs::create_dir_all(xb2.0.join("romfs")).unwrap();
        fs::write(xb2.0.join("exefs").join("main"), b"NSO0").unwrap();
        fs::write(xb2.0.join("romfs").join("bf2.ard"), b"archive").unwrap();
        assert!(ingest_complete(&xb2.0, crate::game::GameKind::Xc2));
    }

    /// The XC2 lift row is reused only while the recorded fingerprints still match the current
    /// patched ExeFS, sites and installed lifter. A migrated payload changes only `main`'s sites
    /// file, so Setup must re-run the lift (the upstream step re-lifts `main` and reuses the rest)
    /// instead of skipping it and then failing in the native link.
    #[test]
    fn a_migrated_payload_with_stale_main_evidence_does_not_skip_the_lift_step() {
        let root = TempDir::new("gate-lift-identity");
        let app = root.0.join("app");
        fs::create_dir_all(app.join("tools/python/Lib/site-packages/nxrecomp")).unwrap();
        fs::write(
            app.join("tools/python/Lib/site-packages/nxrecomp/__init__.py"),
            b"#\n",
        )
        .unwrap();
        let sites = app.join("xc2/sites");
        let exefs = root.0.join("build/exefs-patched");
        fs::create_dir_all(&sites).unwrap();
        for module in super::super::native_link::EXPECTED_MODULES {
            fs::create_dir_all(&exefs).unwrap();
            fs::write(exefs.join(module), format!("module-{module}")).unwrap();
            fs::write(
                sites.join(format!("sites-{module}.txt")),
                format!("site-{module}"),
            )
            .unwrap();
            let lift = root.0.join("build/lift").join(module);
            fs::create_dir_all(&lift).unwrap();
            fs::write(lift.join(format!("module_{module}.cpp")), b"// lifted").unwrap();
        }
        fs::write(exefs.join("m3_state.json"), br#"{"active":true}"#).unwrap();
        let write_lift = || {
            fs::write(
                root.0.join("build/install-manifest.json"),
                serde_json::to_vec(&serde_json::json!({
                    "version": 1,
                    "lift": crate::setup::native_artifacts::lift_inputs_hash(&app, &exefs, &sites),
                }))
                .unwrap(),
            )
            .unwrap();
        };
        write_lift();
        let request = request(&root.0);
        let lift_reusable = |request: &SetupRequest| {
            completed_step_reusable(
                request,
                "lift",
                crate::runtime::BuildTarget::LinuxGnu,
                crate::game::GameKind::Xc2,
                None,
                None,
                None,
                None,
            )
        };
        assert!(lift_reusable(&request));

        fs::write(sites.join("sites-main.txt"), b"v0.4.0-main-hooks").unwrap();
        assert!(
            !lift_reusable(&request),
            "a stale main must re-run the lift instead of resuming as complete"
        );
        assert_eq!(
            crate::setup::native_build::native_lift_stale_modules_in(&root.0, &app),
            vec!["main".to_string()],
            "only the changed module is re-lifted"
        );

        // The upstream step re-lifts the stale module and records the new fingerprints; the next
        // Setup reuses the lift without lifting again.
        write_lift();
        assert!(lift_reusable(&request));
        assert!(crate::setup::native_build::native_lift_stale_modules_in(&root.0, &app).is_empty());
    }

    /// XB3 `done` has no `launch.env`: the boot environment comes from the native planner. The
    /// artifact gate must accept `nxrt.ini` + a ready `xc3_boot`/manifest, and must not inherit
    /// the XC2 requirement for `launch.env`.
    #[test]
    fn xb3_done_gate_needs_no_launch_env() {
        let root = TempDir::new("gate-xb3-done");
        fs::create_dir_all(&root.0).unwrap();
        fs::write(root.0.join("nxrt.ini"), b"[system]\nlanguage = Japanese\n").unwrap();
        fs::write(root.0.join("xc3_boot"), b"\x7fELF\x02\x01\x01\x00rest").unwrap();
        fs::create_dir_all(root.0.join("build/native")).unwrap();
        // A ready install records the lift the executable was linked from, and the patched
        // ExeFS it was computed over must still be present: `done` is valid only while the
        // link inputs are current.
        let app = root.0.join("app");
        fs::create_dir_all(app.join("tools/python/Lib/site-packages/nxrecomp")).unwrap();
        fs::write(
            app.join("tools/python/Lib/site-packages/nxrecomp/__init__.py"),
            b"#\n",
        )
        .unwrap();
        let exefs = root.0.join("build/exefs-patched");
        let sites = app.join("xc3/sites");
        fs::create_dir_all(&sites).unwrap();
        for module in crate::game::GameKind::Xc3.profile().modules {
            fs::create_dir_all(&exefs).unwrap();
            fs::write(exefs.join(module), format!("module-{module}").as_bytes()).unwrap();
            fs::write(
                sites.join(format!("sites-{module}.txt")),
                format!("site-{module}").as_bytes(),
            )
            .unwrap();
        }
        fs::write(exefs.join("m3_state.json"), br#"{"active":true}"#).unwrap();
        let lift = crate::setup::native_artifacts::lift_inputs_hash(&app, &exefs, &sites);
        let boot = root.0.join("xc3_boot");
        fs::write(
            root.0.join("build/native/install-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "link": "0123456789abcdef",
                "lift": lift,
                "compiler": {
                    "identity": crate::setup::native_build::native_compiler_identity_from_env()
                        .get("identity")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default(),
                },
                "artifact": {
                    "size": fs::metadata(&boot).unwrap().len(),
                    "sha256": crate::setup::native_artifacts::sha256_of_file(&boot),
                },
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(super::step_artifact_complete(
            &root.0,
            &root.0,
            "done",
            crate::runtime::BuildTarget::LinuxGnu,
            crate::game::GameKind::Xc3,
            None,
            None,
            None,
            None,
        ));
        assert!(super::step_artifact_complete(
            &root.0,
            &root.0,
            "link",
            crate::runtime::BuildTarget::LinuxGnu,
            crate::game::GameKind::Xc3,
            None,
            None,
            None,
            None,
        ));
        assert!(!root.0.join("launch.env").exists());

        // A patch applied after the link changes the patched ExeFS: both gates must reject the
        // stale link instead of skipping the relink and claiming the install is complete.
        fs::write(exefs.join("main"), b"patched-after-link").unwrap();
        for id in ["done", "link"] {
            assert!(
                !super::step_artifact_complete(
                    &root.0,
                    &root.0,
                    id,
                    crate::runtime::BuildTarget::LinuxGnu,
                    crate::game::GameKind::Xc3,
                    None,
                    None,
                    None,
                    None,
                ),
                "`{id}` must reject a native link built from an older patched ExeFS"
            );
        }
    }

    /// A play-defaults table revision changes no lift input, so only the stub hash can tell that
    /// the linked executable predates it. The link/done gates must reject the recorded stub and
    /// force a relink instead of reporting the install reusable.
    #[test]
    fn xb3_stub_change_invalidates_the_native_link_gate() {
        let root = TempDir::new("gate-xb3-stub");
        fs::create_dir_all(&root.0).unwrap();
        fs::write(root.0.join("nxrt.ini"), b"[system]\nlanguage = Japanese\n").unwrap();
        fs::write(root.0.join("xc3_boot"), b"\x7fELF\x02\x01\x01\x00rest").unwrap();
        fs::create_dir_all(root.0.join("build/native")).unwrap();
        let app = root.0.join("app");
        fs::create_dir_all(app.join("tools/python/Lib/site-packages/nxrecomp")).unwrap();
        fs::write(
            app.join("tools/python/Lib/site-packages/nxrecomp/__init__.py"),
            b"#\n",
        )
        .unwrap();
        let exefs = root.0.join("build/exefs-patched");
        let sites = app.join("xc3/sites");
        fs::create_dir_all(&sites).unwrap();
        for module in crate::game::GameKind::Xc3.profile().modules {
            fs::create_dir_all(&exefs).unwrap();
            fs::write(exefs.join(module), format!("module-{module}").as_bytes()).unwrap();
            fs::write(
                sites.join(format!("sites-{module}.txt")),
                format!("site-{module}").as_bytes(),
            )
            .unwrap();
        }
        fs::write(exefs.join("m3_state.json"), br#"{"active":true}"#).unwrap();
        let lift = crate::setup::native_artifacts::lift_inputs_hash(&app, &exefs, &sites);
        let closure = "closure-of-the-current-runtime";
        let identity = crate::setup::xb3::Xb3LinkIdentity {
            stub: "stub-of-the-current-headers".to_string(),
            closure: closure.to_string(),
            compiler: crate::setup::native_build::native_compiler_identity_from_env()
                .get("identity")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        let mut stale_stub = identity.clone();
        stale_stub.stub = "stub-before-play-defaults-revision".to_string();
        let mut stale_closure = identity.clone();
        stale_closure.closure = "closure-before-a-runtime-fix".to_string();
        fs::write(
            root.0.join("build/native/install-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "link": "0123456789abcdef",
                "lift": lift,
                "stub": identity.stub,
                "closure": closure,
                "compiler": {"identity": identity.compiler},
                "artifact": {
                    "size": fs::metadata(root.0.join("xc3_boot")).unwrap().len(),
                    "sha256": crate::setup::native_artifacts::sha256_of_file(
                        &root.0.join("xc3_boot")
                    ),
                },
            }))
            .unwrap(),
        )
        .unwrap();

        for id in ["link", "done"] {
            assert!(
                super::step_artifact_complete(
                    &root.0,
                    &root.0,
                    id,
                    crate::runtime::BuildTarget::LinuxGnu,
                    crate::game::GameKind::Xc3,
                    Some(&crate::setup::native_build::LinkIdentityState::Current(
                        identity.clone()
                    )),
                    None,
                    None,
                    None,
                ),
                "`{id}` must accept a link whose stub and closure match the current sources"
            );
            assert!(
                !super::step_artifact_complete(
                    &root.0,
                    &root.0,
                    id,
                    crate::runtime::BuildTarget::LinuxGnu,
                    crate::game::GameKind::Xc3,
                    Some(&crate::setup::native_build::LinkIdentityState::Current(
                        stale_stub.clone()
                    )),
                    None,
                    None,
                    None,
                ),
                "`{id}` must reject a link built before a play-defaults table change"
            );
            assert!(
                !super::step_artifact_complete(
                    &root.0,
                    &root.0,
                    id,
                    crate::runtime::BuildTarget::LinuxGnu,
                    crate::game::GameKind::Xc3,
                    Some(&crate::setup::native_build::LinkIdentityState::Current(
                        stale_closure.clone()
                    )),
                    None,
                    None,
                    None,
                ),
                "`{id}` must reject a link built before a runtime/boot-source change"
            );
        }

        // A manifest written before the play-defaults input existed carries no `stub` or
        // `closure`; it must be rejected once (forcing one relink) instead of staying reusable.
        fs::write(
            root.0.join("build/native/install-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "link": "0123456789abcdef",
                "lift": lift.clone(),
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(!super::step_artifact_complete(
            &root.0,
            &root.0,
            "link",
            crate::runtime::BuildTarget::LinuxGnu,
            crate::game::GameKind::Xc3,
            Some(&crate::setup::native_build::LinkIdentityState::Current(
                identity.clone()
            )),
            None,
            None,
            None,
        ));
    }

    /// A shader-complete native install for either profile: translated cache, result rows,
    /// prefill marker, programs and a preparation signature the runtime marker backs.
    fn shader_ready_fixture(game: crate::game::GameKind, tag: &str) -> (TempDir, PathBuf) {
        let root = TempDir::new(tag);
        let exe = root.0.join(game.profile().executable);
        fs::write(&exe, b"\x7fELFfixture").unwrap();
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        if let Some(archive) = game.profile().romfs_archive {
            fs::write(root.0.join("romfs").join(archive), b"archive").unwrap();
        }
        if game == crate::game::GameKind::Xc3 {
            let layout =
                crate::setup::archive_shaders::ArchiveShaderLayout::resolve_for(game, &root.0)
                    .unwrap();
            let sources = crate::setup::shader_census::sources_for_base_archive(&layout.archive);
            crate::setup::shader_census::ensure_census_sources(
                &sources,
                &layout.work.join("census"),
            )
            .unwrap();
        }
        fs::create_dir_all(root.0.join("shader_cache/spirv")).unwrap();
        fs::write(root.0.join("shader_cache/spirv/abc.spv"), b"spv").unwrap();
        fs::write(
            root.0.join("shader_cache/spirv/results.tsv"),
            b"hash\tstatus\nabc\tok\n",
        )
        .unwrap();
        fs::create_dir_all(root.0.join("build")).unwrap();
        fs::write(root.0.join("build/prefilled"), b"ok").unwrap();
        fs::write(root.0.join("shader_cache/programs.bin"), b"programs").unwrap();
        fs::write(
            root.0.join("shader_cache/prepare.state"),
            PREPARE_STATE.as_bytes(),
        )
        .unwrap();
        crate::setup::prepare_signature::write_signature(game, &root.0, &exe).unwrap();
        (root, exe)
    }

    /// Setup must re-check the completed-step set immediately before reuse. A link step that
    /// rewrites the executable in the same run makes the shaders step stale even though the
    /// pre-run set listed it. Both adapters keep a timestamp-only rewrite current, and run the
    /// step after a genuine relink so the same invocation can finish.
    #[test]
    fn completed_shaders_are_revalidated_before_reuse_for_both_games() {
        for game in [crate::game::GameKind::Xc2, crate::game::GameKind::Xc3] {
            let (root, exe) = shader_ready_fixture(game, "reuse-recheck");
            let req = request(&root.0);
            let reusable = |id| {
                completed_step_reusable(
                    &req,
                    id,
                    crate::runtime::BuildTarget::LinuxGnu,
                    game,
                    None,
                    None,
                    None,
                    None,
                )
            };
            assert!(
                reusable("shaders"),
                "{game}: a current preparation is reusable"
            );

            // A timestamp-only rewrite (same bytes) is not a different preparation input.
            let bytes = fs::read(&exe).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
            fs::write(&exe, &bytes).unwrap();
            assert!(
                reusable("shaders"),
                "{game}: a timestamp-only rewrite must not force preparation"
            );

            // A genuine relink changes the executable content. The cached translation stays
            // valid, but the preparation is stale and the step must run.
            let mut changed = bytes.clone();
            changed[0] ^= 0xff;
            fs::write(&exe, changed).unwrap();
            assert!(
                !reusable("shaders"),
                "{game}: a relinked executable must invalidate the preparation"
            );
            let readiness = crate::setup::archive_shaders::native_shaders_ready(game, &root.0);
            assert!(
                matches!(&readiness, crate::setup::prepare_signature::PrepareReadiness::Stale(detail) if detail.contains("executable")),
                "{game}: the rejection names the executable, got {readiness}"
            );

            // The shaders step runs in the same invocation and re-stamps the preparation. The
            // final gate and the next run then reuse it without doing the work again.
            crate::setup::prepare_signature::write_signature(game, &root.0, &exe).unwrap();
            assert!(
                reusable("shaders"),
                "{game}: the step's successful preparation makes the gate pass"
            );
            assert!(
                reusable("shaders"),
                "{game}: an unchanged second run reuses every step"
            );

            // A preparation that is genuinely absent is not reusable and is reported as missing,
            // not as a stale executable.
            fs::remove_file(root.0.join("shader_cache/prepare.state")).unwrap();
            assert!(!reusable("shaders"), "{game}: no marker is no preparation");
            assert!(matches!(
                crate::setup::archive_shaders::native_shaders_ready(game, &root.0),
                crate::setup::prepare_signature::PrepareReadiness::MissingState
            ));

            // A marker that records a failed preparation is never reused.
            fs::write(
                root.0.join("shader_cache/prepare.state"),
                "key: scheme=3 programs=2 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
                 programs: 2\nprepared: 1\nmissing: 0\nfailed: 1\nseconds: 0.1\ncomplete: 0\n",
            )
            .unwrap();
            assert!(
                !reusable("shaders"),
                "{game}: a failed preparation must run again"
            );
            assert!(matches!(
                crate::setup::archive_shaders::native_shaders_ready(game, &root.0),
                crate::setup::prepare_signature::PrepareReadiness::InvalidState(_)
            ));

            // Restore a current preparation. A block Play discovered after the cache was complete
            // is work the shaders step must drain; the signature alone does not make it reusable.
            fs::write(
                root.0.join("shader_cache/prepare.state"),
                PREPARE_STATE.as_bytes(),
            )
            .unwrap();
            crate::setup::prepare_signature::write_signature(game, &root.0, &exe).unwrap();
            assert!(
                reusable("shaders"),
                "{game}: restored preparation is current"
            );
            let missing = root.0.join("work/native/missing");
            fs::create_dir_all(&missing).unwrap();
            fs::write(missing.join("code_9f.bin"), b"code").unwrap();
            fs::write(missing.join("ctrl_9f.bin"), b"ctrl").unwrap();
            fs::write(
                missing.join("manifest.tsv"),
                "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
                 run_1\tfragment\t9f\tcode_9f.bin\tctrl_9f.bin\n",
            )
            .unwrap();
            assert!(
                !reusable("shaders"),
                "{game}: a queued discovery block must be translated before reuse"
            );
        }
    }

    /// A failed optional prewarm is a recovery case, not a broken installation: the translated
    /// cache is complete, so the shaders step is finished and Play is allowed. The strict
    /// preparation predicate stays false. Play growth is incremental; a deleted artifact or an
    /// incompatible identity opens a new attempt.
    #[test]
    fn a_failed_prewarm_finishes_the_step_and_stays_playable() {
        for game in [crate::game::GameKind::Xc2, crate::game::GameKind::Xc3] {
            let (root, exe) = shader_ready_fixture(game, "prewarm-pending");
            crate::setup::prepare_signature::invalidate(&root.0).unwrap();
            crate::setup::prepare_signature::write_failure(
                game,
                &root.0,
                &exe,
                "the optional prewarm exited -11",
            )
            .unwrap();

            let readiness = crate::setup::archive_shaders::native_shaders_ready(game, &root.0);
            assert!(readiness.translation_complete(), "{game}: {readiness}");
            assert!(readiness.playable(), "{game}: {readiness}");
            assert!(!readiness.is_ready(), "{game}: the prewarm is unfinished");
            assert!(
                !crate::setup::archive_shaders::native_shaders_complete(&root.0),
                "{game}: the strict predicate still requires a finished prewarm"
            );
            assert!(
                super::step_artifact_complete(
                    &root.0,
                    &root.0,
                    "shaders",
                    crate::runtime::BuildTarget::LinuxGnu,
                    game,
                    None,
                    None,
                    None,
                    None,
                ),
                "{game}: a complete translation must satisfy the step gate"
            );
            assert!(
                completed_step_reusable(
                    &request(&root.0),
                    "shaders",
                    crate::runtime::BuildTarget::LinuxGnu,
                    game,
                    None,
                    None,
                    None,
                    None,
                ),
                "{game}: the next Setup reuses the translation instead of looping the prewarm"
            );

            // Growth after a Play session is incremental: appended programs or keys stay
            // playable and do not open a new attempt. A deleted artifact is not growth.
            fs::write(
                root.0.join("shader_cache/programs.bin"),
                b"programs-changed",
            )
            .unwrap();
            let grown = crate::setup::archive_shaders::native_shaders_ready(game, &root.0);
            assert!(grown.translation_complete(), "{game}: {grown}");
            assert!(grown.playable(), "{game}: {grown}");
            fs::remove_file(root.0.join("shader_cache/programs.bin")).unwrap();
            let missing = crate::setup::archive_shaders::native_shaders_ready(game, &root.0);
            assert!(!missing.translation_complete(), "{game}: {missing}");
            assert!(!missing.playable(), "{game}: {missing}");
        }
    }

    /// XB1 has no archive program list; once a Play or discovery pass records pipeline keys, the
    /// shared offline preparation is the only way to build them ahead. The shaders step therefore
    /// waits for a current preparation when keys exist, and stays playable and non-looping when
    /// the optional pass failed.
    #[test]
    fn xb1_recorded_pipeline_keys_drive_the_offline_preparation_step() {
        let game = crate::game::GameKind::Xc1;
        let (root, exe) = shader_ready_fixture(game, "xb1-pipeline-step");

        // No recorded keys: there is nothing to prepare, so the translated cache is the whole step.
        assert!(crate::setup::archive_shaders::native_shaders_step_complete(
            game, &root.0
        ));
        assert!(crate::setup::archive_shaders::native_shaders_ready(game, &root.0).is_ready());

        // A Play session records keys after the previous preparation. Play stays allowed and the
        // next Setup runs the shaders step to prepare them.
        crate::setup::prepare_signature::invalidate(&root.0).unwrap();
        fs::write(
            root.0.join("pipeline_keys.bin"),
            b"NXPKEYS2\x00\x00\x00\x00\x00\x00\x00\x00record",
        )
        .unwrap();
        let readiness = crate::setup::archive_shaders::native_shaders_ready(game, &root.0);
        assert!(readiness.playable(), "{readiness}");
        assert!(!readiness.is_ready(), "{readiness}");
        assert!(
            matches!(
                readiness,
                crate::setup::prepare_signature::PrepareReadiness::Maintenance(_)
            ),
            "{readiness}"
        );
        assert!(!crate::setup::archive_shaders::native_shaders_step_complete(game, &root.0));

        // A failed optional pass is recorded, does not loop the step, and does not block Play.
        crate::setup::prepare_signature::write_failure(
            game,
            &root.0,
            &exe,
            "the optional preparation exited -11",
        )
        .unwrap();
        let pending = crate::setup::archive_shaders::native_shaders_ready(game, &root.0);
        assert!(pending.playable(), "{pending}");
        assert!(!pending.is_ready(), "{pending}");
        assert!(
            matches!(
                pending,
                crate::setup::prepare_signature::PrepareReadiness::PrecompilePending(_)
            ),
            "{pending}"
        );
        assert!(crate::setup::archive_shaders::native_shaders_step_complete(
            game, &root.0
        ));
        assert!(super::step_artifact_complete(
            &root.0,
            &root.0,
            "shaders",
            crate::runtime::BuildTarget::LinuxGnu,
            game,
            None,
            None,
            None,
            None,
        ));
    }

    #[test]
    fn linux_xb1_shader_step_accepts_a_complete_cache_without_a_romfs_archive() {
        let root = TempDir::new("xb1-linux-shader-cache");
        let install = &root.0;
        let exe = install.join(crate::setup::xb1::XB1_EXECUTABLE);
        let exe_bytes = b"\x7fELFfixture-xb1";
        fs::write(&exe, exe_bytes).unwrap();
        fs::create_dir_all(install.join("build/native")).unwrap();
        fs::write(
            install.join(crate::setup::xb1::XB1_NATIVE_MANIFEST_REL),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "link": "a".repeat(64),
                "artifact": {
                    "size": exe_bytes.len(),
                    "sha256": crate::platform::toolchain::sha256_bytes(exe_bytes)
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let cache = install.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("abc.spv"), b"spv").unwrap();
        fs::write(cache.join("results.tsv"), b"hash\tresources\nabc\t\n").unwrap();
        fs::write(install.join("build/prefilled"), b"complete\n").unwrap();
        let shader_dir = install.join("app/tools/shader-cache");
        fs::create_dir_all(&shader_dir).unwrap();
        for script in [
            crate::setup::archive_shaders::BUILD_CACHE_SCRIPT,
            crate::setup::archive_shaders::EXTRACT_EMBEDDED_SCRIPT,
            crate::setup::archive_shaders::ARD_INDEX_SCRIPT,
        ] {
            fs::write(shader_dir.join(script), b"# fixture\n").unwrap();
        }
        let harness = install.join("spirv_harness");
        fs::write(&harness, b"\x7fELFharness").unwrap();
        fs::create_dir_all(install.join("work/native/logs")).unwrap();
        fs::create_dir_all(install.join("work/native/missing")).unwrap();
        fs::create_dir_all(install.join("romfs")).unwrap();
        assert!(!install.join("romfs/bf2.ard").exists());

        let runner = FakeRunner::new(|_command| {
            Err(
                "the complete-cache XB1 path must not launch a discovery or translation process"
                    .into(),
            )
        });
        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.shader_harness = Some(harness);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orchestrator
            .run_native_xb1_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .unwrap();
        assert_eq!(detail, "XB1 native shaders complete (1 cached shader(s))");
        let text = String::from_utf8(log).unwrap();
        assert!(!text.contains("no RomFS archive"), "{text}");
        assert!(
            text.contains("XB1 native shaders complete")
                || text.contains("pipeline: no recorded pipeline keys"),
            "{text}"
        );
        assert!(runner.calls().is_empty());
    }

    /// A stale signature must be reported as a stale preparation, not as a missing artifact; a
    /// genuinely incomplete translated cache keeps its own message.
    #[test]
    fn shader_gate_detail_names_a_stale_preparation_not_a_missing_artifact() {
        let (root, exe) = shader_ready_fixture(crate::game::GameKind::Xc3, "detail");
        let bytes = fs::read(&exe).unwrap();
        let mut changed = bytes;
        changed[0] ^= 0xff;
        fs::write(&exe, changed).unwrap();
        let detail = shader_artifact_detail(&root.0, crate::game::GameKind::Xc3);
        assert!(
            detail.contains("pipeline preparation is not current"),
            "{detail}"
        );
        assert!(detail.contains("executable"), "{detail}");
        assert!(
            !detail.contains("translated shader cache is incomplete"),
            "{detail}"
        );

        fs::remove_file(root.0.join("build/prefilled")).unwrap();
        let detail = shader_artifact_detail(&root.0, crate::game::GameKind::Xc3);
        assert!(
            detail.contains("translated shader cache is incomplete"),
            "{detail}"
        );
    }

    /// A complete native XC2 install plus isolated copies of the source trees its link identity
    /// is computed from. Every shader artifact is present and the preparation matches the seed
    /// executable, so the shaders step is reusable until the test changes an input.
    fn native_relink_fixture(tag: &str) -> (TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = TempDir::new(tag);
        let install = &root.0;
        payload(install);
        complete_install(install);
        let write = |path: PathBuf, bytes: &[u8]| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };

        // The dump the doctor inspects.
        let dump = install.join("dump");
        fs::create_dir_all(dump.join("exefs")).unwrap();
        fs::create_dir_all(dump.join("romfs")).unwrap();
        let mut nso = vec![0u8; 0x60];
        nso[..4].copy_from_slice(b"NSO0");
        fs::write(dump.join("exefs").join("main"), nso).unwrap();

        // The inputs the lift fingerprint and the native link consume.
        let nx = install.join("app/tools/python/Lib/site-packages/nxrecomp");
        write(nx.join("__init__.py"), b"# nxrecomp\n");
        let sites = install.join("app/xc2/sites");
        fs::create_dir_all(&sites).unwrap();
        for module in super::super::native_link::EXPECTED_MODULES {
            write(
                sites.join(format!("sites-{module}.txt")),
                format!("site-{module}").as_bytes(),
            );
            write(
                install.join("build").join("exefs-patched").join(module),
                format!("module-{module}").as_bytes(),
            );
        }
        write(install.join("romfs/bf2.ard"), b"ard-fixture");

        // An isolated runtime-native and upstream tree in the shape the link identity reads.
        let runtime_native = install.join("runtime-native");
        write(
            runtime_native.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        );
        write(
            runtime_native.join("recomp/include/nxrecomp/ctx_types.h"),
            b"// types\n",
        );
        write(
            runtime_native.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        );
        write(
            runtime_native.join("src/marker.cpp"),
            b"// runtime marker\n",
        );
        let upstream = install.join("upstream/xc2");
        write(upstream.join("src/xc2_stub.cpp"), b"// stub\n");
        write(upstream.join("src/xc2_modules.h"), b"// modules\n");
        let script = runtime_native.join("targets/xc2ns2/native/build_native_boot.sh");
        write(script.clone(), b"#!/bin/sh\nexit 0\n");

        let lift = crate::setup::native_build::native_lift(install).unwrap();
        write(
            install.join("build/install-manifest.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "lift": serde_json::to_value(&lift).unwrap(),
            }))
            .unwrap()
            .as_bytes(),
        );
        native_elf_with_build_id(&install.join("xc2_boot"), b"seed");
        crate::setup::native_build::write_native_manifest(install, &runtime_native, &upstream)
            .unwrap();

        // A complete translated cache, the programs it precompiles, a persisted pipeline cache and
        // a preparation stamped against the seed executable.
        write(install.join("shader_cache/spirv/archive.spv"), b"spv");
        write(
            install.join("shader_cache/spirv/results.tsv"),
            b"hash\tresources\narchive\t\n",
        );
        crate::setup::archive_shaders::write_prefilled(install, "complete").unwrap();
        write(install.join("shader_cache/programs.bin"), b"MPRPRG01");
        write(install.join("work/native/pipeline_cache.bin"), b"cache");
        write(
            install.join("shader_cache/prepare.state"),
            PREPARE_STATE.as_bytes(),
        );
        crate::setup::prepare_signature::write_signature(
            crate::game::GameKind::Xc2,
            install,
            &install.join("xc2_boot"),
        )
        .unwrap();

        // The payload tools the native shader step resolves, and a native harness placeholder.
        for tool in ["build_cache.py", "extract_embedded.py", "ard_index.py"] {
            write(
                install.join("app/tools/shader-cache").join(tool),
                b"# fixture\n",
            );
        }
        write(
            install.join("app/tools/shader/patch_ds_samplers.py"),
            b"# fixture\n",
        );
        let harness = install.join("spirv_harness");
        write(harness.clone(), b"\x7fELF\x02\x01\x01\x00harness");

        // The native manifest claims lift/link; these rows claim the rest of a completed Setup.
        for id in ["ingest", "lift", "shaders", "done"] {
            run_manifest_update(install, id, "done", "seed").unwrap();
        }
        (root, runtime_native, upstream, harness, script)
    }

    /// The resume loop re-checks the artifact immediately before every skip. A link that rewrites
    /// the executable in the same invocation makes the shaders row stale, so the loop runs only
    /// the work the new executable needs, finishes the invocation, and reuses everything on the
    /// next unchanged run.
    #[test]
    fn a_relink_in_resume_reevaluates_the_shader_preparation_in_the_same_run() {
        let (root, runtime_native, upstream, harness, script) =
            native_relink_fixture("relink-reuse");
        let install = &root.0;
        let exe = install.join("xc2_boot");
        let prepare_state = install.join("shader_cache/prepare.state");
        let pipeline_cache = install.join("work/native/pipeline_cache.bin");
        let exe_for_fake = exe.clone();
        let prepare_state_for_fake = prepare_state.clone();
        let pipeline_cache_for_fake = pipeline_cache.clone();
        let runner = FakeRunner::new(move |command| {
            if command
                .args
                .iter()
                .any(|arg| arg.ends_with("build_native_boot.sh"))
            {
                // A real relink writes new bytes; a timestamp-only rewrite would not need a new
                // preparation and is covered by the prepare-signature tests.
                native_elf_with_build_id(&exe_for_fake, b"relinked");
                return Ok(CommandOutput {
                    status: 0,
                    stdout: "native compile 1/109\nnative compile 109/109\n".into(),
                    stderr: String::new(),
                });
            }
            if command.program == exe_for_fake {
                // The runtime prepare contract: a finished marker and the cache it claims.
                fs::write(&prepare_state_for_fake, PREPARE_STATE.as_bytes()).unwrap();
                fs::create_dir_all(pipeline_cache_for_fake.parent().unwrap()).unwrap();
                fs::write(&pipeline_cache_for_fake, b"cache").unwrap();
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            panic!("unexpected child {:?} {:?}", command.program, command.args);
        });

        let mut opts = options(false);
        opts.resume = true;
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.game = crate::game::GameKind::Xc2;
        opts.run_upstream_doctor = false;
        opts.shader_harness = Some(harness.clone());
        opts.native_runtime_root = Some(runtime_native.clone());
        opts.native_upstream_root = Some(upstream.clone());
        opts.native_build_script = Some(script.clone());
        let orchestrator = || SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };

        // A valid install reuses the shaders step and the link.
        let report = orchestrator().run(&request(install), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        assert_eq!(report.step("shaders").unwrap().state, StepRunState::Skipped);
        assert_eq!(report.step("link").unwrap().state, StepRunState::Skipped);

        // A source edit makes the recorded link identity stale. The link runs in the same
        // invocation as the shaders step it invalidates.
        fs::write(
            runtime_native.join("src/relink.cpp"),
            b"// a source edit forces a relink\n",
        )
        .unwrap();
        let report = orchestrator().run(&request(install), &opts, &CancelToken::new());
        let log = fs::read_to_string(&report.log_path).unwrap_or_default();
        assert!(report.completed(), "{:?}\n{log}", report.error);
        assert_eq!(report.step("link").unwrap().state, StepRunState::Done);
        assert_eq!(
            report.step("shaders").unwrap().state,
            StepRunState::Done,
            "the relink invalidated the preparation and the shaders step must run:\n{log}"
        );
        assert!(
            log.contains("no longer current"),
            "the skip rejection must name its reason:\n{log}"
        );
        assert!(
            log.contains("skipping the headless discovery pass"),
            "a complete cache must not relaunch the game:\n{log}"
        );
        assert!(
            !log.contains("prefill: running the game headless"),
            "the same run must not repeat the 120 s discovery pass:\n{log}"
        );
        assert!(
            crate::setup::prepare_signature::readiness(crate::game::GameKind::Xc2, install, &exe)
                .is_ready(),
            "the same invocation must leave a preparation for the relinked executable"
        );

        // The next unchanged run starts from a valid link and a current preparation.
        let idle = FakeRunner::new(|command| {
            panic!(
                "an unchanged resumed run must not start a child: {:?} {:?}",
                command.program, command.args
            )
        });
        let report = SetupOrchestrator {
            runner: &idle,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        }
        .run(&request(install), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        for id in ["link", "shaders"] {
            assert_eq!(
                report.step(id).unwrap().state,
                StepRunState::Skipped,
                "{id} must be reused on an unchanged run"
            );
        }
        assert!(idle.calls().is_empty(), "{:?}", idle.calls());

        // A timestamp-only rewrite keeps the executable content identical, so the preparation is
        // still current and the step stays a skip.
        let bytes = fs::read(&exe).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        fs::write(&exe, &bytes).unwrap();
        let report = orchestrator().run(&request(install), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        assert_eq!(report.step("shaders").unwrap().state, StepRunState::Skipped);

        // A preparation that is genuinely absent is work the step must do, not a permanent skip.
        fs::remove_file(&prepare_state).unwrap();
        fs::remove_file(install.join("shader_cache/prepare.signature.json")).unwrap();
        let report = orchestrator().run(&request(install), &opts, &CancelToken::new());
        let log = fs::read_to_string(&report.log_path).unwrap_or_default();
        assert!(report.completed(), "{:?}\n{log}", report.error);
        assert_eq!(
            report.step("shaders").unwrap().state,
            StepRunState::Done,
            "a missing preparation must be rebuilt without rerunning discovery:\n{log}"
        );
        assert!(
            log.contains("skipping the headless discovery pass"),
            "the translated cache is still complete:\n{log}"
        );
        assert!(
            crate::setup::prepare_signature::readiness(crate::game::GameKind::Xc2, install, &exe)
                .is_ready(),
            "the rebuilt preparation is current"
        );

        // A marker that records a failed preparation is never trusted, even though it exists.
        fs::write(
            &prepare_state,
            "key: scheme=3 programs=2 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
             programs: 2\nprepared: 1\nmissing: 0\nfailed: 1\nseconds: 0.1\ncomplete: 0\n",
        )
        .unwrap();
        let report = orchestrator().run(&request(install), &opts, &CancelToken::new());
        assert!(report.completed(), "{:?}", report.error);
        assert_eq!(
            report.step("shaders").unwrap().state,
            StepRunState::Done,
            "a failed marker must be replaced"
        );
        assert!(
            crate::setup::prepare_signature::readiness(crate::game::GameKind::Xc2, install, &exe)
                .is_ready(),
            "the successful step restores a finished marker"
        );
    }

    /// The fixture the two block-translation tests share: a native install whose archive walk
    /// succeeds, and whose prefill collections are answered by each test's own fake.
    fn native_block_fixture(root: &TempDir) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let install = &root.0;
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs").join("bf2.ard"), b"ard-fixture").unwrap();
        let exe = install.join("xc2_boot");
        fs::write(&exe, b"\x7fELF\x02\x01\x01\x00native").unwrap();
        fs::create_dir_all(install.join("build/native")).unwrap();
        fs::write(
            install.join("build/native/install-manifest.json"),
            br#"{"lift":{"main":"hash"},"link":{"main":"hash"}}"#,
        )
        .unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in ["main", "rtld"] {
            fs::write(install.join("exefs").join(module), b"module").unwrap();
        }
        let shader_dir = install.join("app/tools/shader-cache");
        fs::create_dir_all(&shader_dir).unwrap();
        for script in ["build_cache.py", "extract_embedded.py", "ard_index.py"] {
            fs::write(shader_dir.join(script), b"# fixture\n").unwrap();
        }
        fs::create_dir_all(install.join("app/tools/shader")).unwrap();
        fs::write(
            install.join("app/tools/shader/patch_ds_samplers.py"),
            b"# fixture\n",
        )
        .unwrap();
        let harness = install.join("spirv_harness");
        fs::write(&harness, b"\x7fELF\x02\x01\x01\x00harness").unwrap();

        let cache = install.join("shader_cache/spirv");
        let missing = install.join("work/native/missing");
        // `ArchiveShaderLayout::block_stage_results()`.
        let block_results =
            install.join("shader_cache/shader-cache-work/build_cache/out/results.tsv");
        (harness, cache, exe, missing, block_results)
    }

    /// `build_cache.py --blocks` exits 5 when nothing was installed. Once the archive half is
    /// complete that is the *normal* XB3 prefill: the only blocks left are the two instruction
    /// forms the shared harness rejects as `unsupported`. The tolerated path still writes the
    /// `build/prefilled` marker so a resume does not rerun the shaders.
    #[test]
    fn all_unsupported_prefill_blocks_complete_the_shaders_step() {
        let root = TempDir::new("block-unsupported");
        let (harness, cache, exe, missing, block_results) = native_block_fixture(&root);
        let install = &root.0;
        let all_rejected = "{\"translated\":2,\"installed\":0,\"rejected\":2,\"event\":\"done\"}\n{\"event\":\"error\",\"code\":5,\"message\":\"not one shader came out of the translator\"}\n";
        let runner = FakeRunner::new(move |command| {
            let ok = |stdout: &str| {
                Ok(CommandOutput {
                    status: 0,
                    stdout: stdout.into(),
                    stderr: String::new(),
                })
            };
            if command.program == exe {
                fs::create_dir_all(&missing).unwrap();
                fs::write(missing.join("code_fixture.bin"), b"code").unwrap();
                fs::write(missing.join("ctrl_fixture.bin"), b"ctrl").unwrap();
                fs::write(
                    missing.join("manifest.tsv"),
                    "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
                     run_a\tcompute\taaaa\tcode_fixture.bin\tctrl_fixture.bin\n\
                     run_b\tcompute\tbbbb\tcode_fixture.bin\tctrl_fixture.bin\n",
                )
                .unwrap();
                let log = command
                    .args
                    .iter()
                    .position(|arg| arg == "--log")
                    .and_then(|index| command.args.get(index + 1))
                    .map(PathBuf::from)
                    .unwrap();
                if let Some(parent) = log.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(log, b"[nvn] frame 1\n").unwrap();
                return ok("");
            }
            let script = command.args.get(1).cloned().unwrap_or_default();
            if script.ends_with("build_cache.py") {
                fs::create_dir_all(&cache).unwrap();
                if command.args.iter().any(|arg| arg == "--blocks") {
                    fs::create_dir_all(block_results.parent().unwrap()).unwrap();
                    fs::write(
                        &block_results,
                        b"hash\tgroup\tstage\tstatus\tms\tspv_bytes\terror\n\
                          aaaa\t.\tcompute\tunsupported\t89.5\t0\tunsupported: .UNKNOWN_59f: not handled\n\
                          bbbb\t.\tcompute\tunsupported\t91.0\t0\tunsupported: .UNKNOWN_59f: not handled\n",
                    )
                    .unwrap();
                    return Ok(CommandOutput {
                        status: 5,
                        stdout: all_rejected.into(),
                        stderr: String::new(),
                    });
                }
                fs::write(cache.join("archive.spv"), b"spv").unwrap();
                fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
                return ok("[translate] fixture\n");
            }
            ok("")
        });
        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.shader_harness = Some(harness);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let detail = orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("an all-`unsupported` prefill collection is a harness gap, not a step failure");
        assert!(detail.contains("no Proton/UMU"), "{detail}");
        assert!(
            install.join("build/prefilled").is_file(),
            "the tolerated path must still write the resume marker"
        );
        let text = String::from_utf8_lossy(&log);
        assert!(
            text.contains("2 of 2 queued block(s)"),
            "the log must name how many blocks the harness could not translate:\n{text}"
        );
        assert!(text.contains("not translated (unsupported)"), "{text}");
    }

    /// Only a harness gap is tolerated. A translator that raised an exception is a real problem
    /// and must keep failing the step, even though `build_cache.py` exits 5 in both cases.
    #[test]
    fn a_prefill_block_that_raised_still_fails_the_shaders_step() {
        let root = TempDir::new("block-exception");
        let (harness, cache, exe, missing, block_results) = native_block_fixture(&root);
        let install = &root.0;
        let runner = FakeRunner::new(move |command| {
            let ok = |stdout: &str| {
                Ok(CommandOutput {
                    status: 0,
                    stdout: stdout.into(),
                    stderr: String::new(),
                })
            };
            if command.program == exe {
                fs::create_dir_all(&missing).unwrap();
                fs::write(missing.join("code_fixture.bin"), b"code").unwrap();
                fs::write(missing.join("ctrl_fixture.bin"), b"ctrl").unwrap();
                fs::write(
                    missing.join("manifest.tsv"),
                    "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
                     run_a\tcompute\taaaa\tcode_fixture.bin\tctrl_fixture.bin\n\
                     run_b\tcompute\tbbbb\tcode_fixture.bin\tctrl_fixture.bin\n",
                )
                .unwrap();
                let log = command
                    .args
                    .iter()
                    .position(|arg| arg == "--log")
                    .and_then(|index| command.args.get(index + 1))
                    .map(PathBuf::from)
                    .unwrap();
                if let Some(parent) = log.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(log, b"[nvn] frame 1\n").unwrap();
                return ok("");
            }
            let script = command.args.get(1).cloned().unwrap_or_default();
            if script.ends_with("build_cache.py") {
                fs::create_dir_all(&cache).unwrap();
                if command.args.iter().any(|arg| arg == "--blocks") {
                    fs::create_dir_all(block_results.parent().unwrap()).unwrap();
                    fs::write(
                        &block_results,
                        b"hash\tgroup\tstage\tstatus\tms\tspv_bytes\terror\n\
                          aaaa\t.\tcompute\tunsupported\t89.5\t0\tunsupported: .UNKNOWN_59f: not handled\n\
                          bbbb\t.\tcompute\texception\t3.0\t0\tNullReferenceException\n",
                    )
                    .unwrap();
                    return Ok(CommandOutput {
                        status: 5,
                        stdout:
                            "{\"translated\":2,\"installed\":0,\"rejected\":2,\"event\":\"done\"}\n"
                                .into(),
                        stderr: String::new(),
                    });
                }
                fs::write(cache.join("archive.spv"), b"spv").unwrap();
                fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
                return ok("[translate] fixture\n");
            }
            ok("")
        });
        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.shader_harness = Some(harness);
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        let error = orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect_err("a translator exception is not a harness capability gap");
        assert_eq!(error.reason, SetupFailure::ProcessFailed);
        assert!(
            !install.join("build/prefilled").is_file(),
            "a failed prefill must not leave a resume marker behind"
        );
    }

    fn orchestrator_pe(subsystem: u16, dll: bool) -> Vec<u8> {
        let mut bytes = vec![0_u8; 0x200];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        let coff = 0x84;
        bytes[coff..coff + 2].copy_from_slice(&0x8664_u16.to_le_bytes());
        bytes[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes());
        bytes[coff + 16..coff + 18].copy_from_slice(&240_u16.to_le_bytes());
        let characteristics: u16 = if dll { 0x2000 | 0x0022 } else { 0x0022 };
        bytes[coff + 18..coff + 20].copy_from_slice(&characteristics.to_le_bytes());
        let optional = coff + 20;
        bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
        bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
        bytes[optional + 70..optional + 72].copy_from_slice(&0x8140_u16.to_le_bytes());
        bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
        let section = optional + 240;
        bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
        bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
        bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
        bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
        bytes
    }

    /// A complete, verified native Windows Xenoblade 2 link fixture that the link reuse gate accepts.
    fn windows_link_fixture(install: &Path) {
        let app = install.join("app");
        let sites = app.join("xc2/sites");
        fs::create_dir_all(&sites).unwrap();
        fs::write(sites.join("sites-main.txt"), b"main-sites\n").unwrap();
        let nxrecomp = app.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&nxrecomp).unwrap();
        fs::write(nxrecomp.join("__init__.py"), b"# nxrecomp\n").unwrap();
        let profile = crate::game::GameKind::Xc2.profile();
        let exefs = install.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        for module in profile.modules {
            fs::write(exefs.join(module), format!("module-{module}")).unwrap();
            let dir = install.join("build/lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"// lifted\n").unwrap();
        }
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"archive").unwrap();
        let lift = crate::setup::native_artifacts::lift_inputs_hash(&app, &exefs, &sites);
        fs::write(
            install.join("build/install-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "lift": lift,
                "link": "3".repeat(64),
            }))
            .unwrap(),
        )
        .unwrap();
        let exe = orchestrator_pe(3, false);
        let dll = orchestrator_pe(2, true);
        fs::write(install.join("xc2_boot.exe"), &exe).unwrap();
        fs::write(install.join("xc2_rt.dll"), &dll).unwrap();
        fs::create_dir_all(install.join("runtime")).unwrap();
        fs::write(install.join("runtime/xc2_rt.lib"), b"import-library").unwrap();
        fs::write(install.join("runtime/xc2_rt.map"), b"sanitized map").unwrap();
        let mut modules = serde_json::Map::new();
        for module in profile.modules {
            modules.insert(
                (*module).to_string(),
                serde_json::Value::String(lift.modules.get(*module).cloned().unwrap_or_default()),
            );
        }
        let manifest = serde_json::json!({
            "version": 1,
            "target": "native-windows",
            "game": "xb2",
            "lift": {"tool": lift.tool.clone(), "modules": modules},
            "link": "3".repeat(64),
            "abi": {
                "source": "nxrecomp_headers",
                "version": 3,
                "kAbiVersion": 3,
                "headers": {"nxrt/abi.h": "4".repeat(64)},
                "count": 1,
                "sha256": "7".repeat(64),
            },
            "cpu": "x86_64+cx16",
            "stub": "8".repeat(64),
            "closure": "9".repeat(64),
            "runtime": {
                "dll": {
                    "path": "xc2_rt.dll",
                    "size": dll.len() as u64,
                    "sha256": crate::platform::toolchain::sha256_bytes(&dll),
                    "machine": "0x8664",
                    "format": "PE32+",
                    "exports_sha256": "a".repeat(64),
                    "build_stamp": null,
                },
                "import_lib": {"path": "runtime/xc2_rt.lib", "sha256": crate::platform::toolchain::sha256_bytes(b"import-library")},
                "map": {"path": "runtime/xc2_rt.map", "sha256": crate::platform::toolchain::sha256_bytes(b"sanitized map"), "sanitized": true},
                "abi_version": 3,
                "runtime_dlls": ["xc2_rt.dll"],
                "exports": ["xc2_rt_set_modules", "xc2_rt_main", "xc2_rt_build_stamp"],
            },
            "artifact": {
                "path": "xc2_boot.exe",
                "format": "PE32+",
                "machine": "0x8664",
                "subsystem": "console",
                "high_entropy_va": false,
                "size": exe.len() as u64,
                "sha256": crate::platform::toolchain::sha256_bytes(&exe),
            },
        });
        fs::create_dir_all(install.join("build/native-windows")).unwrap();
        fs::write(
            install.join("build/native-windows/install-manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn native_windows_link_finalize_runs_only_for_a_successful_link() {
        let root = TempDir::new("win-finish-link");
        fs::create_dir_all(root.0.join("build")).unwrap();
        fs::write(
            root.0.join("build/m3_pending.json"),
            r#"{"modules":{"main":"fingerprint"}}"#,
        )
        .unwrap();
        fs::write(
            root.0.join("nxrt.ini"),
            "[mods]\norder = Patch\npending_rebuild = Patch\n",
        )
        .unwrap();
        let mut log = Vec::new();
        let detail =
            finish_native_windows_step("link", &root.0, Ok("linked".into()), &mut log).unwrap();
        assert!(detail.contains("promoted=true"), "{detail}");
        assert!(detail.contains("pending_rebuild cleared=true"), "{detail}");
        assert!(root.0.join("build/m3_applied.json").is_file());
        assert!(!root.0.join("build/m3_pending.json").exists());
        let ini = fs::read_to_string(root.0.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = Patch"), "{ini}");
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("m3_applied promoted=true"), "{log}");

        // A failed or cancelled link never promotes or clears the pending rebuild state.
        let failed = TempDir::new("win-finish-failed");
        fs::create_dir_all(failed.0.join("build")).unwrap();
        fs::write(
            failed.0.join("build/m3_pending.json"),
            r#"{"modules":{"main":"fingerprint"}}"#,
        )
        .unwrap();
        fs::write(
            failed.0.join("nxrt.ini"),
            "[mods]\norder = Patch\npending_rebuild = Patch\n",
        )
        .unwrap();
        let error = finish_native_windows_step(
            "link",
            &failed.0,
            Err(SetupError {
                step: "link",
                reason: SetupFailure::Interrupted,
                detail: "cancelled".into(),
                log_path: setup_log_path(&failed.0),
            }),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(error.reason, SetupFailure::Interrupted);
        assert!(!failed.0.join("build/m3_applied.json").exists());
        assert!(failed.0.join("build/m3_pending.json").is_file());
        let ini = fs::read_to_string(failed.0.join("nxrt.ini")).unwrap();
        assert!(ini.contains("pending_rebuild = Patch"), "{ini}");

        // A malformed pending document fails the link step clearly instead of reporting success.
        let malformed = TempDir::new("win-finish-malformed");
        fs::create_dir_all(malformed.0.join("build")).unwrap();
        fs::write(malformed.0.join("build/m3_pending.json"), "{not json").unwrap();
        fs::write(
            malformed.0.join("nxrt.ini"),
            "[mods]\norder = Patch\npending_rebuild = Patch\n",
        )
        .unwrap();
        let error =
            finish_native_windows_step("link", &malformed.0, Ok("linked".into()), &mut Vec::new())
                .unwrap_err();
        assert_eq!(error.step, "link");
        assert_eq!(error.reason, SetupFailure::Io);
        assert!(
            error.detail.contains("could not be finalized"),
            "{}",
            error.detail
        );
        assert!(!malformed.0.join("build/m3_applied.json").exists());
        let ini = fs::read_to_string(malformed.0.join("nxrt.ini")).unwrap();
        assert!(ini.contains("pending_rebuild = Patch"), "{ini}");

        // A non-link step does not finalize the deferred M3 state.
        let other = TempDir::new("win-finish-other");
        fs::create_dir_all(other.0.join("build")).unwrap();
        fs::write(
            other.0.join("build/m3_pending.json"),
            r#"{"modules":{"main":"fingerprint"}}"#,
        )
        .unwrap();
        let detail =
            finish_native_windows_step("shaders", &other.0, Ok("shaders".into()), &mut Vec::new())
                .unwrap();
        assert_eq!(detail, "shaders");
        assert!(!other.0.join("build/m3_applied.json").exists());
        assert!(other.0.join("build/m3_pending.json").is_file());
    }

    #[test]
    fn native_windows_link_failures_keep_process_and_manifest_reasons_distinct() {
        for detail in [
            "compiling main/c_0051.cpp failed: zig.exe exited with status 1; clang frontend command failed due to signal",
            "the boot executable did not link (status 1); undefined symbol: call_indirect",
            "could not run the Zig link: permission denied",
            "compiler succeeded without a usable object for main/c_0051.cpp",
            "compiled object for main/c_0051.cpp is unusable: truncated",
            "could not write object marker main/c_0051.o.identity.json",
        ] {
            let error = native_windows_step_error(
                "link",
                Path::new("/g"),
                SetupFailure::ManifestMismatch,
                false,
                detail.into(),
            );
            assert_eq!(error.reason, SetupFailure::ProcessFailed, "{detail}");
        }
        for detail in [
            "the recorded lift does not match the current ExeFS, sites or lifter inputs",
            "build/install-manifest.json has no lift entry; run the lift step first",
            "the published native Windows generation did not verify; the previous generation was restored",
            "the runtime DLL missing.dll sha256 abc does not match the manifest def",
            "the runtime import library exposes 16 exported symbol(s) and is missing call_indirect",
        ] {
            let error = native_windows_step_error(
                "link",
                Path::new("/g"),
                SetupFailure::ProcessFailed,
                false,
                detail.into(),
            );
            assert_eq!(error.reason, SetupFailure::ManifestMismatch, "{detail}");
        }
        let canceled = native_windows_step_error(
            "link",
            Path::new("/g"),
            SetupFailure::ManifestMismatch,
            true,
            "compiling main/c_0051.cpp failed".into(),
        );
        assert_eq!(canceled.reason, SetupFailure::Interrupted);
        let interrupted_detail = native_windows_step_error(
            "link",
            Path::new("/g"),
            SetupFailure::ManifestMismatch,
            false,
            "interrupted while compiling the lifted code".into(),
        );
        assert_eq!(interrupted_detail.reason, SetupFailure::Interrupted);
    }

    #[test]
    fn native_windows_resume_gate_rejects_a_changed_lift_and_reconciles_when_reused() {
        let root = TempDir::new("win-resume-link");
        windows_link_fixture(&root.0);
        let setup_request = request(&root.0);
        let completed = || {
            resume_completed_steps(
                &setup_request,
                SetupMode::Package,
                false,
                crate::runtime::BuildTarget::WindowsNative,
                crate::game::GameKind::Xc2,
                None,
                None,
                None,
                None,
            )
        };
        assert!(
            completed().contains("link"),
            "a verified current Windows link is reusable: {:?}",
            completed()
        );

        // A changed ExeFS makes the current lift stale; the linked exe is not reused.
        fs::write(root.0.join("exefs/main"), b"changed-main").unwrap();
        assert!(
            !completed().contains("link"),
            "a linked exe from an older lift must not be reused"
        );
        fs::write(root.0.join("exefs/main"), b"module-main").unwrap();
        assert!(completed().contains("link"));

        // A changed shared lift record also rejects the native link.
        let shared_path = root.0.join("build/install-manifest.json");
        let original = fs::read(&shared_path).unwrap();
        let mut shared: serde_json::Value = serde_json::from_slice(&original).unwrap();
        shared["lift"]["modules"]["main"] = serde_json::Value::String("f".repeat(64));
        fs::write(&shared_path, serde_json::to_vec(&shared).unwrap()).unwrap();
        assert!(
            !completed().contains("link"),
            "a stale shared lift must not reuse the native link"
        );
        fs::write(&shared_path, &original).unwrap();
        assert!(completed().contains("link"));

        // The Windows link gate proves the current lift, so a reused link reconciles a stale
        // applied M3 document with the patched state it was linked from.
        let patched = root.0.join("build/exefs-patched");
        fs::create_dir_all(&patched).unwrap();
        for module in crate::game::GameKind::Xc2.profile().modules {
            fs::write(patched.join(module), format!("patched-{module}")).unwrap();
        }
        fs::write(
            patched.join("m3_state.json"),
            r#"{"active":true,"modules":{"main":"new"},"applied":[],"unmatched":[]}"#,
        )
        .unwrap();
        fs::write(
            root.0.join("build/m3_applied.json"),
            r#"{"modules":{"main":"old"}}"#,
        )
        .unwrap();
        fs::write(
            root.0.join("nxrt.ini"),
            "[mods]\norder = UNBURGER\npending_rebuild = UNBURGER\n",
        )
        .unwrap();
        let report = finalize_reused_link(
            &root.0,
            crate::game::GameKind::Xc2,
            crate::runtime::BuildTarget::WindowsNative,
        )
        .unwrap();
        assert!(report.promoted, "{report:?}");
        assert!(report.pending_cleared, "{report:?}");
        let applied = fs::read_to_string(root.0.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"new\""), "{applied}");
        let ini = fs::read_to_string(root.0.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = UNBURGER"), "{ini}");
    }

    /// Minimal per-title native link fixture with a verified lift, shared runtime sources and the
    /// title's build script.
    fn native_link_title_fixture(
        root: &Path,
        game: crate::game::GameKind,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let title = match game {
            crate::game::GameKind::Xc1 => "xc1de",
            crate::game::GameKind::Xc2 => "xc2ns2",
            crate::game::GameKind::Xc3 => "xc3ns2",
            crate::game::GameKind::Xcx => "xcxns2",
        };
        let rt = root.join("runtime-native");
        let upstream = root
            .join("upstream")
            .join(if game == crate::game::GameKind::Xc2 {
                "xc2"
            } else {
                "xc3"
            });
        let install = root.join("install");
        let write = |path: PathBuf, bytes: &[u8]| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        write(rt.join("src/runtime.cpp"), b"// shared runtime\n");
        write(
            rt.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        );
        write(
            rt.join("recomp/include/nxrecomp/ctx.h"),
            b"#pragma once\n#define NXRECOMP_ABI_VERSION 3\n",
        );
        write(
            rt.join("targets/shared/native_manifest_lib.py"),
            b"// shared\n",
        );
        let script = rt
            .join("targets")
            .join(title)
            .join("native")
            .join("build_native_boot.sh");
        write(script.clone(), b"#!/bin/sh\nexit 0\n");
        write(
            rt.join("targets").join(title).join("native/xc1_boot.cpp"),
            b"// boot\n",
        );
        write(
            rt.join("targets").join(title).join("native/lift_native.py"),
            b"# lift\n",
        );
        let game_dir = rt.join("games").join(title);
        for name in [
            "xc3ns2_game.h",
            "xc3ns2_play_defaults.h",
            "xc1de_data.cpp",
            "xc1de_core.cpp",
            "xc1de_game.h",
            "xc1de_play_defaults.h",
        ] {
            write(game_dir.join(name), b"// game\n");
        }
        if game == crate::game::GameKind::Xc2 {
            write(
                rt.join("targets/xc2ns2/native/boot_compat.cpp"),
                b"// compat\n",
            );
            write(
                rt.join("targets/xc2ns2/native/patches/xc2_nav_overlay-ui-language.diff"),
                b"diff\n",
            );
        }
        write(upstream.join("src/xc2_stub.cpp"), b"// stub\n");
        write(upstream.join("src/xc2_modules.h"), b"// modules\n");
        for name in [
            "xc2_boot.cpp",
            "x2_opus301.cpp",
            "x2_audio301.cpp",
            "xc2_nav_overlay.cpp",
            "xc2_nav_mesh.cpp",
            "xc2_party_overlay.cpp",
            "xc2_party_switch.cpp",
            "xc2_prompts.cpp",
            "xc2_game_state.cpp",
            "xc2_gfx_enhance.cpp",
            "xc2_toon_grad.cpp",
            "xc2_wardrobe.cpp",
            "voice/xc2_voice_db.cpp",
            "voice/xc2_voice_director.cpp",
            "voice/xc2_voice_hooks.cpp",
            "voice/xc2_voice_overlay.cpp",
            "voice/xc2_voice_renderer.cpp",
            "xc3_boot.cpp",
            "xc3_fixes.cpp",
        ] {
            write(upstream.join("src").join(name), b"// upstream\n");
        }
        write(
            install.join("app/tools/python/Lib/site-packages/nxrecomp/program.py"),
            b"# lifter\n",
        );
        let sites = install
            .join("app")
            .join(match game {
                crate::game::GameKind::Xc1 => "xc1",
                crate::game::GameKind::Xc2 => "xc2",
                crate::game::GameKind::Xc3 => "xc3",
                crate::game::GameKind::Xcx => "xcx",
            })
            .join("sites");
        write(sites.join("sites-main.txt"), b"main sites\n");
        let exefs = install.join("build/exefs-patched");
        for module in game.profile().modules {
            write(
                sites.join(format!("sites-{module}.txt")),
                format!("site-{module}").as_bytes(),
            );
            write(exefs.join(module), format!("module-{module}").as_bytes());
            write(
                install.join("exefs").join(module),
                format!("module-{module}").as_bytes(),
            );
            write(
                install
                    .join("build")
                    .join("lift")
                    .join(module)
                    .join(format!("module_{module}.cpp")),
                b"// lifted\n",
            );
        }
        write(exefs.join("m3_state.json"), br#"{"active":true}"#);
        let app = install.join("app");
        let lift = if game == crate::game::GameKind::Xcx {
            crate::setup::xcx::xcx_lift_inputs(&app, &exefs, &sites)
        } else {
            crate::setup::native_artifacts::lift_inputs_hash(&app, &exefs, &sites)
        };
        if matches!(
            game,
            crate::game::GameKind::Xc1 | crate::game::GameKind::Xcx
        ) {
            let records = serde_json::json!({
                "lifter": "lifter-v1",
                "modules": lift.modules.iter().map(|(name, input)| {
                    (name.clone(), serde_json::json!({"input": input}))
                }).collect::<serde_json::Map<_, _>>(),
            });
            write(
                install.join("work/native/logs/lift-records.json"),
                serde_json::to_string(&records).unwrap().as_bytes(),
            );
        } else {
            let manifest = serde_json::json!({"version": 1, "lift": lift});
            write(
                install.join("build/install-manifest.json"),
                serde_json::to_string(&manifest).unwrap().as_bytes(),
            );
        }
        (rt, upstream, install, script)
    }

    #[test]
    fn relink_invalidates_prepare_state_for_all_titles() {
        for game in [
            crate::game::GameKind::Xc1,
            crate::game::GameKind::Xc2,
            crate::game::GameKind::Xc3,
            crate::game::GameKind::Xcx,
        ] {
            let root = TempDir::new(&format!("relink-invalidate-{}", game.label()));
            let (runtime_native, upstream, install, script) =
                native_link_title_fixture(&root.0, game);
            let prepare_state = install.join("shader_cache/prepare.state");
            fs::create_dir_all(prepare_state.parent().unwrap()).unwrap();
            fs::write(&prepare_state, PREPARE_STATE.as_bytes()).unwrap();
            let exe = install.join(game.profile().executable);
            let exe_for_runner = exe.clone();
            let runner = FakeRunner::new(move |command| {
                if command
                    .args
                    .iter()
                    .any(|arg| arg.ends_with("build_native_boot.sh"))
                {
                    native_elf_with_build_id(&exe_for_runner, b"relinked");
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: "native compile 1/109\nnative compile 109/109\n".into(),
                        stderr: String::new(),
                    });
                }
                panic!("unexpected child {:?} {:?}", command.program, command.args);
            });
            let mut opts = options(false);
            opts.game = game;
            opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
            opts.run_upstream_doctor = false;
            opts.native_build_script = Some(script);
            opts.native_runtime_root = Some(runtime_native);
            opts.native_upstream_root = Some(upstream);
            let orchestrator = SetupOrchestrator {
                runner: &runner,
                native: NativeLinuxSetup::with_zig(install.join("zig")),
                translation: None,
                observer: None,
                bootstrap_http: None,
            };
            let mut log = Vec::new();
            let mut tracker = ProgressTracker::default();
            let detail = orchestrator
                .run_native_elf_link(
                    &request(&install),
                    &opts,
                    &CancelToken::new(),
                    &mut log,
                    &mut tracker,
                )
                .unwrap_or_else(|error| panic!("{game}: {}", error.detail));
            assert!(
                detail.contains("native ELF link completed"),
                "{game}: {detail}"
            );
            assert!(
                !prepare_state.exists(),
                "{game}: the relink must remove shader_cache/prepare.state"
            );
            let text = String::from_utf8_lossy(&log);
            assert!(
                text.contains("link: removed shader_cache/prepare.state; the shaders step runs prepare for the new executable"),
                "{game}: {text}"
            );
        }
    }

    #[test]
    fn stale_prepare_signature_passes_force_prepare_flag() {
        let root = TempDir::new("stale-prepare-force");
        let install = &root.0;
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"ard-fixture").unwrap();
        let exe = install.join("xc2_boot");
        fs::write(&exe, b"\x7fELF\x02\x01\x01\x00old").unwrap();
        fs::create_dir_all(install.join("build/native")).unwrap();
        fs::write(
            install.join("build/native/install-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "target": "xc2ns2",
                "lift": {"main": "hash"},
                "cpu": crate::setup::native_build::NATIVE_CPU_VARIANT,
                "compiler": {"identity": "fixture"},
                "link": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "artifact": {
                    "size": fs::metadata(&exe).unwrap().len(),
                    "sha256": crate::setup::native_artifacts::sha256_of_file(&exe),
                },
            }))
            .unwrap(),
        )
        .unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in ["main", "rtld"] {
            fs::write(install.join("exefs").join(module), b"module").unwrap();
        }
        let shader_dir = install.join("app/tools/shader-cache");
        fs::create_dir_all(&shader_dir).unwrap();
        for script in ["build_cache.py", "extract_embedded.py", "ard_index.py"] {
            fs::write(shader_dir.join(script), b"# fixture\n").unwrap();
        }
        fs::create_dir_all(install.join("app/tools/shader")).unwrap();
        fs::write(
            install.join("app/tools/shader/patch_ds_samplers.py"),
            b"# fixture\n",
        )
        .unwrap();
        let harness = install.join("spirv_harness");
        fs::write(&harness, b"\x7fELF\x02\x01\x01\x00harness").unwrap();

        let cache = install.join("shader_cache/spirv");
        let programs = install.join("shader_cache/programs.bin");
        let missing = install.join("work/native/missing");
        let prepare_state = install.join("shader_cache/prepare.state");
        let prepare_cache = install.join("work/native/pipeline_cache.bin");
        fs::create_dir_all(prepare_state.parent().unwrap()).unwrap();
        fs::write(&prepare_state, PREPARE_STATE.as_bytes()).unwrap();
        fs::create_dir_all(prepare_cache.parent().unwrap()).unwrap();
        fs::write(&prepare_cache, b"cache").unwrap();
        crate::setup::prepare_signature::write_signature(crate::game::GameKind::Xc2, install, &exe)
            .unwrap();
        fs::write(&exe, b"\x7fELF\x02\x01\x01\x00new").unwrap();
        fs::write(
            install.join("build/native/install-manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "target": "xc2ns2",
                "lift": {"main": "hash"},
                "cpu": crate::setup::native_build::NATIVE_CPU_VARIANT,
                "compiler": {"identity": "fixture"},
                "link": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "artifact": {
                    "size": fs::metadata(&exe).unwrap().len(),
                    "sha256": crate::setup::native_artifacts::sha256_of_file(&exe),
                },
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            crate::setup::prepare_signature::readiness(crate::game::GameKind::Xc2, install, &exe),
            crate::setup::prepare_signature::PrepareReadiness::Stale(_)
        ));

        let exe_for_runner = exe.clone();
        let prepare_state_for_runner = prepare_state.clone();
        let prepare_cache_for_runner = prepare_cache.clone();
        let runner = FakeRunner::new(move |command| {
            let ok = |stdout: &str| {
                Ok(CommandOutput {
                    status: 0,
                    stdout: stdout.into(),
                    stderr: String::new(),
                })
            };
            if command.program == exe_for_runner {
                if command.args.iter().any(|arg| arg == "--prepare-shaders") {
                    fs::write(&prepare_state_for_runner, PREPARE_STATE.as_bytes()).unwrap();
                    fs::write(&prepare_cache_for_runner, b"cache").unwrap();
                    return ok("");
                }
                fs::create_dir_all(&missing).unwrap();
                fs::write(missing.join("code_fixture.bin"), b"code").unwrap();
                fs::write(missing.join("ctrl_fixture.bin"), b"ctrl").unwrap();
                fs::write(
                    missing.join("manifest.tsv"),
                    "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\nrun_fixture\tfragment\tfixture\tcode_fixture.bin\tctrl_fixture.bin\n",
                )
                .unwrap();
                let log = command
                    .args
                    .iter()
                    .position(|arg| arg == "--log")
                    .and_then(|index| command.args.get(index + 1))
                    .map(PathBuf::from)
                    .unwrap();
                if let Some(parent) = log.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(
                    log,
                    b"[nvn] ds_debug: fs deadbeef samples the stencil plane through a float sampler (s0b1)\n",
                )
                .unwrap();
                return ok("");
            }
            let script = command.args.get(1).cloned().unwrap_or_default();
            if script.ends_with("build_cache.py") {
                fs::create_dir_all(&cache).unwrap();
                if command.args.iter().any(|arg| arg == "--blocks") {
                    fs::write(cache.join("prefilled.spv"), b"spv").unwrap();
                    fs::write(
                        cache.join("results.tsv"),
                        b"hash\tresources\narchive\t\nprefilled\t\n",
                    )
                    .unwrap();
                    return ok(
                        "{\"translated\":1,\"installed\":1,\"rejected\":0,\"event\":\"done\"}\n",
                    );
                }
                fs::write(cache.join("archive.spv"), b"spv").unwrap();
                fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
                fs::create_dir_all(programs.parent().unwrap()).unwrap();
                fs::write(&programs, b"MPRPRG01").unwrap();
                return ok("[translate] fixture\n");
            }
            if script.ends_with("extract_embedded.py") {
                fs::write(&programs, b"MPRPRG01").unwrap();
                return ok("");
            }
            if script.ends_with("patch_ds_samplers.py") {
                return ok("patched 1 sampler\n");
            }
            ok("")
        });

        let orchestrator = SetupOrchestrator {
            runner: &runner,
            native: NativeLinuxSetup::with_zig(install.join("zig")),
            translation: None,
            observer: None,
            bootstrap_http: None,
        };
        let mut opts = options(false);
        opts.build_target = crate::runtime::BuildTarget::LinuxGnu;
        opts.shader_harness = Some(harness.clone());
        let prepare_args = |runner: &FakeRunner| -> Vec<Vec<String>> {
            runner
                .calls()
                .into_iter()
                .filter(|call| {
                    call.program == exe && call.args.iter().any(|arg| arg == "--prepare-shaders")
                })
                .map(|call| call.args)
                .collect()
        };
        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("the stale preparation rebuilds");
        let first = prepare_args(&runner);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(
            first[0].iter().any(|arg| arg == "--force-prepare"),
            "a stale executable must force the prepare: {:?}",
            first[0]
        );
        assert!(
            String::from_utf8_lossy(&log).contains("preparation inputs are stale"),
            "{}",
            String::from_utf8_lossy(&log)
        );

        let mut log = Vec::new();
        let mut tracker = ProgressTracker::default();
        orchestrator
            .run_native_shaders(
                &request(install),
                &opts,
                &CancelToken::new(),
                &mut log,
                &mut tracker,
            )
            .expect("the unchanged second run reuses the preparation");
        let second = prepare_args(&runner);
        assert_eq!(second.len(), 2, "{second:?}");
        assert!(
            !second[1].iter().any(|arg| arg == "--force-prepare"),
            "an unchanged executable must not force the prepare: {:?}",
            second[1]
        );
    }
}
