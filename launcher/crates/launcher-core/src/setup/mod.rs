// SPDX-License-Identifier: GPL-3.0-or-later
//! Setup-engine contract.
//!
//! The setup engine turns a player's dump into a runnable build. It is intentionally separate
//! from the execution backend: setup produces a target artifact; the backend only starts it.
//! v0.3.6 contains one implemented engine (`xc2_setup.py`) with a package mode and a checkout
//! mode. The wrapper here records the observed steps, their order and which output tree each
//! step writes, without porting the Python implementation to Rust. [`native_link`] adds the
//! native-hosted Zig link as an internal adapter over the pinned upstream script.
//!
//! The constraints this module encodes:
//! * The native-link logic is not rewritten in Rust for language consistency. Rust owns
//!   process management, progress and UI; the engine owns compilation.
//! * Artifacts produced by a step are platform/target-specific and are reported as such.
//! * The native-hosted link adapter is a separate [`SetupEngine`] implementation
//!   ([`native_link::NativeLinuxSetup`]); it implements only the `link` step and refuses to run
//!   when its pinned inputs or native Zig are absent.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::backend::BackendId;
use crate::runtime::BuildTarget;
use crate::storage::StorageLayout;

pub mod archive_shaders;
pub mod bootstrap;
pub mod cache;
pub mod doctor;
pub mod dump;
pub mod exefs_input;
pub mod finalize;
pub mod host_env;
pub mod import;
pub mod install_input;
pub mod maintenance;
pub mod manifest;
pub mod native_artifacts;
pub mod native_build;
pub mod native_link;
pub mod native_runtime;
pub mod native_windows;
pub mod nup_session;
pub mod orchestrator;
pub mod prepare_signature;
pub(crate) mod provenance;
pub mod session;
pub mod shader;
pub mod shader_census;
pub mod target_ready;
pub mod venv;
pub mod xb1;
pub mod xb3;
pub mod xcx;

pub use archive_shaders::{
    known_archive_names, native_shaders_complete, native_shaders_step_complete,
    pipeline_keys_recorded, scan as scan_archive_shaders, ArchiveShaderLayout, ArchiveShaderTools,
    ShaderArtifacts, ShaderStamp,
};
pub use bootstrap::{
    bootstrap_payload, detect_existing_nup_dump, install_payload_identity, is_development_checkout,
    payload_complete, payload_display_version, payload_identity, BootstrapError, BootstrapObserver,
    BootstrapOptions, BootstrapPhase, BootstrapProgress, BootstrapSource, InstallLayout,
    PayloadIdentity, BOOTSTRAP_PACKAGE_NAME, BOOTSTRAP_PACKAGE_SHA256, BOOTSTRAP_VERSION,
};
pub use cache::{cache_key, CacheKey, CachePlan, ShaderCachePolicy};
pub use doctor::{
    evaluate_doctor, find_native_python, find_native_zig, DoctorCheck, DoctorInputs, DoctorReport,
    MEMORY_PER_JOB_BYTES, MIN_FREE_BYTES,
};
pub use dump::{NupIdentity, NupPhase, NupProgress, NupTitle};
pub use host_env::{HomebrewPrefix, HostEnvSnapshot, HostEnvironment, RejectedPrefix};
pub use import::{
    detect_existing_install, imported_modules, migrate_layout, moved_payload_dirs, pe_imports,
    plan_import, AbiCheck, ExistingInstall, ImportPlan, ManifestState, MigrationNeed,
    PACKAGE_PAYLOAD_DIRS,
};
pub use install_input::{
    restore as restore_install_input, restore_for_target as restore_install_input_for_target,
    InstallInputState,
};
pub use maintenance::{
    for_failure as maintenance_for_failure, MaintenanceAction, MaintenanceScope,
};
pub use native_build::{
    elf_identity, elf_identity_named, native_abi, native_build_command, native_closure_hash,
    native_link_reusable_with, native_ready, probe_native_build, resolve_build_script,
    run_native_build, windows_lift, write_native_manifest, LinkIdentityState,
    NativeBuildCapability, NativeBuildReason, NativeManifestOutcome, Xb2LinkIdentity,
    NATIVE_EXECUTABLE, NATIVE_MANIFEST_REL,
};
pub use native_link::{
    adapter_for_base, adapter_for_version, adapter_work_path, adapter_work_path_for_version,
    base_script_path, native_link_pin, native_link_pins, prepare_adapter, prepared_adapter_path,
    probe_native_link, AdapterCommand, AdapterError, CommandOutput, CommandRunner, LinkOutcome,
    LinkOutputPlan, LinkStatus, NativeLinkAdapter, NativeLinkCapability, NativeLinkProbe,
    NativeLinkReason, NativeLinuxSetup, ProgressCheckpoint, ProgressSummary, SystemRunner,
    SUPPORTED_ADAPTERS,
};
pub use nup_session::{NupRunState, NupSession, NupSessionConfig, NupSnapshot};
pub use orchestrator::{
    parse_progress_line, resume_completed_steps, run_manifest_update, OrchestrationError,
    SetupError, SetupFailure, SetupOrchestrator, SetupProgressEvent, SetupRunOptions,
    SetupRunReport, SetupRunState, StepProgress, StepRun, StepRunState, TranslationHook,
};
pub use prepare_signature::{
    executable_path as prepare_executable_path, pipeline_cache_missing, prepare_inputs,
    prepare_paths, prepare_signature_path, prepare_state_path as prepare_marker_path, readiness,
    readiness_for_install, state_valid, write_signature, PrepareInputs, PrepareReadiness,
    PrepareSignature, PrepareState, PrepareStateError, PREPARE_SIGNATURE_VERSION,
};
pub use session::{SetupSession, SetupSessionConfig, SetupSnapshot};
pub use shader::{
    harness_wrapper_path, installed_harness_path, preflight as shader_preflight,
    proton_runner_path, resolve as resolve_shader_harness, shader_environment, ShaderBackend,
    ShaderHarness, ShaderHarnessError, ShaderHarnessInputs, ShaderPreflight,
};
pub use target_ready::{
    executable_path as target_executable_path, lift_ready as target_lift_ready,
    link_ready as target_link_ready, manifest_path as target_manifest_path,
};
pub use venv::{
    bundled_managed_python, command_plan, configure_nxrecomp, elf_glibc_requirement, ensure_venv,
    evaluate_payload_python, evaluate_python, find_managed_python_payload, interpreter_candidates,
    managed_payload_python_path, managed_payload_roots, nxrecomp_source, payload_python_candidate,
    select_interpreter_with, site_packages, verify_managed_python_payload, verify_payload_python,
    PayloadPython, PythonInfo, PythonSelection, VenvCommandPlan, VenvError, VenvLayout,
    VenvOptions, VenvProvision, VenvSource, IMPORT_SNIPPET, MANAGED_PAYLOAD_ABI,
    MANAGED_PAYLOAD_DIR, MANAGED_PAYLOAD_MANIFEST, MANAGED_PAYLOAD_MANIFEST_SHA256,
    MANAGED_PAYLOAD_VERSION, NXRECOMP_LINK_DIR, NXRECOMP_PTH, PAYLOAD_BUNDLED_TOOLS_RELATIVE,
    PAYLOAD_GLIBC_CEILING, PAYLOAD_LICENSE_RELATIVE, PAYLOAD_PYTHON_DIR, PAYLOAD_PYTHON_RELATIVE,
    PIP_PACKAGES, PYTHON_PROBE_SNIPPET, REQUIRED_IMPORTS, SUPPORTED_PYTHON_MINORS,
    VENV_RELATIVE_DIR, VENV_SOURCE_MARKER,
};
pub use xb1::{
    boot_plan as xb1_boot_plan, ensure_xb1_nxrt_ini, probe_xb1_native_build,
    resolve_xb1_build_script, stage_xb1_vanilla_exefs, write_xb1_native_manifest, xb1_ingest,
    xb1_ingest_complete, xb1_lift_complete, xb1_lift_current, xb1_native_build_command,
    xb1_native_lift, xb1_native_link_reusable, xb1_native_link_reusable_with, xb1_native_ready,
    xb1_native_run_command, xb1_patch_present, xb1_patched_exefs_complete, xb1_prepare_command,
    xb1_staging_command, xb1_stub_hash, xb1_verified_lift, Xb1BootPlan, Xb1Gfx, Xb1LinkIdentity,
    Xb1Paths, XB1_EXECUTABLE, XB1_LIFT_RECORDS_REL, XB1_NATIVE_BUILD_SCRIPT_REL,
    XB1_NATIVE_MANIFEST_REL, XB1_PATCHED_EXEFS_REL, XB1_REQUIRED_LANGUAGE, XB1_SHADER_CACHE_REL,
};
pub use xb3::{
    boot_plan as xb3_boot_plan, ensure_xb3_nxrt_ini,
    native_boot_present as xb3_native_boot_present, plan_workflow as xb3_plan_workflow,
    probe_xb3_native_build, profile as xb3_profile, resolve_xb3_build_script,
    write_xb3_native_manifest, xb3_ingest, xb3_ingest_complete, xb3_ingest_sources,
    xb3_native_build_command, xb3_native_lift, xb3_native_ready, xb3_sites_dir, xb3_stub_hash,
    Xb3BootPlan, Xb3Gfx, Xb3IngestReport, Xb3IngestSources, Xb3LinkIdentity, Xb3Paths, Xb3Step,
    Xb3Workflow, Xb3WorkflowStep, XB3_DLC_REL, XB3_EXECUTABLE, XB3_MOD_DIR_NAME,
    XB3_NATIVE_BUILD_SCRIPT_REL, XB3_NATIVE_MANIFEST_REL, XB3_REQUIRED_LANGUAGE,
    XB3_SHADER_CACHE_REL, XB3_STEP_ORDER,
};

/// Cooperative cancellation shared by the GUI, the orchestrator and the process runner.
///
/// `pause` and `cancel` are both represented by this token. Upstream's "Pause setup" button is a
/// cancellation of the running step; resuming means starting the pipeline again, which skips the
/// steps whose artifacts are already complete. The token is cloneable so a runner can be killed
/// from another thread while it is blocked in `try_wait`.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn reset(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Which upstream setup shape is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupMode {
    /// Release package: runtime and compilers travel with the payload.
    Package,
    /// Source checkout: the runtime is built on the machine.
    Checkout,
}

impl SetupMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            SetupMode::Package => "package",
            SetupMode::Checkout => "checkout",
        }
    }
}

/// What a step reads/writes. Used by the UI to decide whether a backend switch needs a rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtifactScope {
    /// ExeFS/RomFS/DLC under the shared tree; both backends read it.
    SharedGameData,
    /// Objects, linked executable, ABI manifest, shader cache: tied to one target.
    PlatformArtifacts,
    /// No file output (checks, finalisation).
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupStepSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub requires: &'static [&'static str],
    pub scope: ArtifactScope,
}

/// The upstream engine's own step ids, exactly as `main()` builds the `steps` list in the pinned
/// v0.3.6 engine.
///
/// This is the **single source of truth** for `--skip`. The orchestrator runs one upstream child
/// per launcher step and must tell that child to skip every other upstream step. `link` is in
/// both lists on purpose: the launcher owns the link (`NativeLinuxSetup`), so the upstream engine
/// must be told to skip its own link step. Leaving `link` out of `--skip` makes the engine run
/// `doctor → link` (or any other step → link) in the same child; with no lift it exits 1 with
/// "nothing was lifted". The launcher never invokes the upstream link.
pub const UPSTREAM_PACKAGE_STEPS: &[&str] =
    &["doctor", "ingest", "lift", "link", "shaders", "done"];

/// Checkout-mode upstream step ids.
pub const UPSTREAM_CHECKOUT_STEPS: &[&str] = &[
    "doctor", "sources", "runtime", "ingest", "lift", "link", "done",
];

/// The upstream step ids for a mode. Used by the `--skip` builder and by the completeness tests.
pub const fn upstream_steps(mode: SetupMode) -> &'static [&'static str] {
    match mode {
        SetupMode::Package => UPSTREAM_PACKAGE_STEPS,
        SetupMode::Checkout => UPSTREAM_CHECKOUT_STEPS,
    }
}

/// The optional translation stage. It is not an upstream engine step: the launcher runs it
/// between ingest and lift so the upstream engine lifts the already-patched ExeFS staging copy.
/// `UnburgerProvider` implements it; the upstream engine's own `prepare_patched_exefs` remains
/// the single implementation of IPS application.
pub const TRANSLATION_STEP: SetupStepSpec = SetupStepSpec {
    id: "translation",
    title: "Install and patch the selected translation",
    requires: &["ingest"],
    scope: ArtifactScope::PlatformArtifacts,
};

/// The optional pre-step that installs `<install>/app` from the official release package.
/// It is prepended only when the payload is missing or an explicit bootstrap source is set, so
/// the observed upstream step list stays unchanged for an already bootstrapped install.
pub const BOOTSTRAP_STEP: SetupStepSpec = SetupStepSpec {
    id: "bootstrap",
    title: "Install the upstream engine payload",
    requires: &[],
    scope: ArtifactScope::PlatformArtifacts,
};

/// Observed v0.3.6 package order.
pub const PACKAGE_STEPS: &[SetupStepSpec] = &[
    SetupStepSpec {
        id: "doctor",
        title: "Check this machine",
        requires: &[],
        scope: ArtifactScope::None,
    },
    SetupStepSpec {
        id: "ingest",
        title: "Read the game files",
        requires: &["doctor"],
        scope: ArtifactScope::SharedGameData,
    },
    SetupStepSpec {
        id: "lift",
        title: "Recompile the game code",
        requires: &["ingest"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "link",
        title: "Link the game",
        requires: &["lift"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "shaders",
        title: "Translate the shaders",
        requires: &["link"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "done",
        title: "Finish",
        requires: &["shaders"],
        scope: ArtifactScope::None,
    },
];

/// Build the launcher pipeline. Without a translation it is the observed upstream order.
/// With one, `translation` is inserted after `ingest` and `lift` depends on it, which is the
/// mechanical encoding of "IPS before lift". The upstream engine still performs the actual IPS
/// application in `prepare_patched_exefs`; this list only fixes the order the orchestrator runs.
pub fn pipeline_steps(mode: SetupMode, translation: bool) -> Vec<SetupStepSpec> {
    let base = match mode {
        SetupMode::Package => PACKAGE_STEPS,
        SetupMode::Checkout => CHECKOUT_STEPS,
    };
    let mut out = Vec::with_capacity(base.len() + usize::from(translation));
    for step in base {
        if translation && step.id == "lift" {
            out.push(TRANSLATION_STEP);
            out.push(SetupStepSpec {
                requires: &["translation"],
                ..*step
            });
            continue;
        }
        out.push(*step);
    }
    out
}

/// Observed v0.3.6 checkout order: sources and runtime precede ingest.
pub const CHECKOUT_STEPS: &[SetupStepSpec] = &[
    SetupStepSpec {
        id: "doctor",
        title: "Check this machine",
        requires: &[],
        scope: ArtifactScope::None,
    },
    SetupStepSpec {
        id: "sources",
        title: "Fetch the build sources",
        requires: &["doctor"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "runtime",
        title: "Build the runtime",
        requires: &["sources"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "ingest",
        title: "Read the game files",
        requires: &["runtime"],
        scope: ArtifactScope::SharedGameData,
    },
    SetupStepSpec {
        id: "lift",
        title: "Recompile the game code",
        requires: &["ingest"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "link",
        title: "Link the game",
        requires: &["lift"],
        scope: ArtifactScope::PlatformArtifacts,
    },
    SetupStepSpec {
        id: "done",
        title: "Finish",
        requires: &["link"],
        scope: ArtifactScope::None,
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCapability {
    pub available: bool,
    pub reason: Option<String>,
    pub mode: Option<SetupMode>,
}

impl SetupCapability {
    pub fn available(mode: SetupMode) -> Self {
        Self {
            available: true,
            reason: None,
            mode: Some(mode),
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
            mode: None,
        }
    }
}

/// The stable identity of a setup implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupEngineId {
    /// Upstream `xc2_setup.py`, package or checkout mode.
    UpstreamPython,
    /// Native-hosted link adapter (`native_link`), still targeting the Windows PE.
    NativeLinux,
    /// Launcher-hosted native Windows Setup: managed Windows Python and Zig, a per-title lift,
    /// and a Zig `x86_64-windows-gnu` link against the package runtime import library.
    NativeWindows,
}

/// One method per implementation. The GUI calls this, not a script path.
pub trait SetupEngine {
    fn id(&self) -> SetupEngineId;
    fn mode(&self) -> SetupMode;
    fn steps(&self) -> &'static [SetupStepSpec];
    fn capability(&self, layout: &StorageLayout) -> SetupCapability;
    /// Executable and arguments for one run. Planning only: this does not spawn anything.
    fn invocation(&self, request: &SetupRequest) -> Result<SetupInvocation, String>;
}

/// Inputs accepted by `xc2_setup.py`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GameInput {
    /// `--nup <file>`
    Nup(PathBuf),
    /// `--dump <dir>`
    Dump(PathBuf),
    /// `--exefs <dir> --romfs <dir>` (the launcher's normal path).
    Exefs { exefs: PathBuf, romfs: PathBuf },
}

/// The `--dump` argument the pinned upstream engine actually accepts.
///
/// `step_ingest` reads `--dump` as a folder that either *is* an ExeFS folder (`main` beside the
/// other modules) or holds `exefs/` (as the pinned upstream engine does). It does **not** know the
/// launcher's
/// extraction shape: a `.nup` import writes `base/exefs`, `updates/<version>/` and `dlc/<id>/`
/// under `nup_dump/` (`setup/dump.rs`, `setup/nup_session.rs`). Passing `nup_dump` makes the
/// engine look for `nup_dump/exefs` and fail with "no NSO modules", even though the native doctor
/// resolved `nup_dump/base/exefs` (`setup/doctor.rs` `exefs_and_romfs`).
///
/// The folder that directly holds `exefs/` (or the ExeFS modules) for a selected dump root.
///
/// A flat dump or an already selected `exefs/` or `base/` is returned unchanged. A selected
/// extraction root (`nup_dump/`) holding `base/` resolves to `nup_dump/base`; callers must keep
/// the selected root itself for add-on and update lookup beside it.
pub fn resolved_dump_base(root: &Path) -> PathBuf {
    if root.join("exefs").is_dir() || root.join("main").is_file() {
        return root.to_path_buf();
    }
    let base = root.join("base");
    if base.join("exefs").is_dir() || base.join("main").is_file() {
        return base;
    }
    root.to_path_buf()
}

/// Return `root/base` when `root` is an extraction root with `base/exefs`; otherwise return
/// `root` unchanged (a flat dump with `exefs/` at the top, a selected `exefs/` folder, or an
/// already selected `base/`). The upstream `find_romfs` and `link_dlc` helpers also look at
/// `dump.parent` (`xc2_setup.py:1992-2027`, `2063-2101`), so `updates/` and `dlc/` beside `base/`
/// stay visible without copying anything.
pub fn upstream_dump_arg(root: &Path) -> PathBuf {
    resolved_dump_base(root)
}

/// The add-on folders that can belong to a setup input, in the order the runtime resolves them.
///
/// The selected dump root stays authoritative: when the caller passes `nup_dump/base` directly,
/// the add-on folder beside it (`nup_dump/dlc`) is still a candidate. Install-root folders are
/// included for a resumed or promoted install whose ingest already linked the content.
pub fn addon_dirs_for_input(input: &GameInput, install_root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |path: PathBuf| {
        if !path.as_os_str().is_empty() && !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    let push_beside_base = |root: &Path, push: &mut dyn FnMut(PathBuf)| {
        push(root.join("dlc"));
        if root.file_name().and_then(|name| name.to_str()) == Some("base") {
            if let Some(parent) = root.parent() {
                push(parent.join("dlc"));
            }
        }
    };
    match input {
        GameInput::Dump(root) => push_beside_base(root, &mut push),
        GameInput::Exefs { exefs, romfs } => {
            if let Some(parent) = exefs.parent() {
                push_beside_base(parent, &mut push);
            }
            if let Some(parent) = romfs.parent() {
                push_beside_base(parent, &mut push);
            }
        }
        GameInput::Nup(_) => {}
    }
    push(install_root.join("nup_dump").join("dlc"));
    push(install_root.join("dump").join("dlc"));
    push(install_root.join("game").join("dlc-301"));
    dirs
}

/// Everything the process runner needs. Rust owns the process; the engine owns the work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupRequest {
    pub python: PathBuf,
    /// Payload root: the checkout, or `<install>/app` in a package.
    pub payload_root: PathBuf,
    /// Install root (run folder).
    pub install_root: PathBuf,
    pub input: GameInput,
    pub jobs: u32,
    pub dry_run: bool,
    /// Steps to skip, by id.
    pub skip: Vec<String>,
    /// Optional add-on folder exported as `XC2_AOC_DIR`.
    pub aoc_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupInvocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
}

/// The upstream Python setup engine, selected by mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamPythonSetup {
    pub mode: SetupMode,
    /// Optional engine-script override. The orchestrator sets this to the prepared native adapter
    /// so **every** upstream step runs the Python-resolution patch, not only `link`;
    /// otherwise `doctor`/`ingest`/`lift`/`shaders` still select the bundled Windows
    /// `python.exe` and fail with `Permission denied` on Linux.
    pub engine_script: Option<PathBuf>,
}

impl UpstreamPythonSetup {
    pub const fn package() -> Self {
        Self {
            mode: SetupMode::Package,
            engine_script: None,
        }
    }

    pub const fn checkout() -> Self {
        Self {
            mode: SetupMode::Checkout,
            engine_script: None,
        }
    }

    /// Use a specific engine copy (the generated adapter working copy) instead of the payload's
    /// own script. `None` restores the payload script.
    pub fn with_engine_script(mut self, script: Option<PathBuf>) -> Self {
        self.engine_script = script;
        self
    }
}

impl SetupEngine for UpstreamPythonSetup {
    fn id(&self) -> SetupEngineId {
        SetupEngineId::UpstreamPython
    }

    fn mode(&self) -> SetupMode {
        self.mode
    }

    fn steps(&self) -> &'static [SetupStepSpec] {
        match self.mode {
            SetupMode::Package => PACKAGE_STEPS,
            SetupMode::Checkout => CHECKOUT_STEPS,
        }
    }

    fn capability(&self, layout: &StorageLayout) -> SetupCapability {
        // A package install needs its own Python; a checkout may use the host interpreter.
        // Existence is checked by the caller that owns the payload, not guessed here.
        if layout.platform.target != BuildTarget::WindowsGnu {
            return SetupCapability::unavailable(
                "the upstream engine builds a windows-gnu target; a native target needs a native setup engine",
            );
        }
        SetupCapability::available(self.mode)
    }

    fn invocation(&self, request: &SetupRequest) -> Result<SetupInvocation, String> {
        let engine = match &self.engine_script {
            Some(script) => script.clone(),
            None => match self.mode {
                SetupMode::Package => request.payload_root.join("engine").join("xc2_setup.py"),
                SetupMode::Checkout => request
                    .payload_root
                    .join("tools")
                    .join("setup")
                    .join("xc2_setup.py"),
            },
        };
        let mut args = vec![
            "-u".to_string(),
            engine.to_string_lossy().into_owned(),
            "--repo".into(),
            request.payload_root.to_string_lossy().into_owned(),
            "--install".into(),
            request.install_root.to_string_lossy().into_owned(),
        ];
        match &request.input {
            GameInput::Nup(p) => {
                args.push("--nup".into());
                args.push(p.to_string_lossy().into_owned());
            }
            GameInput::Dump(p) => {
                args.push("--dump".into());
                args.push(upstream_dump_arg(p).to_string_lossy().into_owned());
            }
            GameInput::Exefs { exefs, romfs } => {
                args.push("--exefs".into());
                args.push(exefs.to_string_lossy().into_owned());
                args.push("--romfs".into());
                args.push(romfs.to_string_lossy().into_owned());
            }
        }
        if request.jobs > 0 {
            args.push("--jobs".into());
            args.push(request.jobs.to_string());
        }
        if request.dry_run {
            args.push("--dry-run".into());
        }
        if !request.skip.is_empty() {
            args.push("--skip".into());
            args.push(request.skip.join(","));
        }
        let mut env = Vec::new();
        let aoc_dir = request.aoc_dir.clone().or_else(|| {
            addon_dirs_for_input(&request.input, &request.install_root)
                .into_iter()
                .find(|dir| dir.is_dir())
        });
        if let Some(aoc) = aoc_dir {
            env.push(("XC2_AOC_DIR".into(), aoc.to_string_lossy().into_owned()));
        }
        // The engine and every Python child it spawns must use the launcher's managed native venv,
        // never the bundled Windows python.exe.
        if !request.python.as_os_str().is_empty() {
            env.push((
                "XC2_PYTHON".into(),
                request.python.to_string_lossy().into_owned(),
            ));
        }
        // The managed engine runs with the launcher's venv; inherited Python path variables
        // from a shell profile must not redirect its imports.
        env.push(("PYTHONNOUSERSITE".into(), "1".into()));
        env.push(("PYTHONDONTWRITEBYTECODE".into(), "1".into()));
        env.push(("PYTHONHOME".into(), String::new()));
        env.push(("PYTHONPATH".into(), String::new()));
        Ok(SetupInvocation {
            program: request.python.clone(),
            args,
            cwd: request.payload_root.clone(),
            env,
        })
    }
}

/// Which backend a finished engine output is meant for. Kept explicit so the UI can refuse to
/// run a Windows-target engine while the native backend is selected.
pub fn setup_backend_for_target(target: BuildTarget) -> BackendId {
    target.execution_backend()
}

/// The engine log, shared by both modes (`<install>/work/setup.log`).
///
/// The upstream engine writes `<install>/setup/setup.log` in package mode and
/// `<repo>/work/setup.log` in checkout mode. This launcher keeps one shared log at
/// `work/setup.log` so the orchestrator, the native-link adapter and the GUI log tail name the
/// same file; `docs/SETUP_PIPELINE.md` records this as a documented divergence.
pub fn setup_log_path(install_root: &Path) -> PathBuf {
    install_root.join("work").join("setup.log")
}

/// Substring of the line the orchestrator writes at the start of every Setup run. The log is
/// appended across runs so earlier history survives; the GUI and diagnostics show only the
/// session after the last marker.
pub const SETUP_LOG_RUN_MARKER: &str = " setup run:";

/// The resumable state file: `<install>/setup/status.json`, the same location upstream uses.
pub fn setup_status_path(install_root: &Path) -> PathBuf {
    install_root.join("setup").join("status.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_order_is_the_observed_six_steps() {
        let e = UpstreamPythonSetup::package();
        let ids: Vec<&str> = e.steps().iter().map(|s| s.id).collect();
        assert_eq!(ids, ["doctor", "ingest", "lift", "link", "shaders", "done"]);
        assert_eq!(ids, UPSTREAM_PACKAGE_STEPS);
        assert_eq!(e.steps()[2].scope, ArtifactScope::PlatformArtifacts);
        assert_eq!(e.steps()[1].scope, ArtifactScope::SharedGameData);
    }

    #[test]
    fn checkout_order_adds_sources_and_runtime() {
        let ids: Vec<&str> = UpstreamPythonSetup::checkout()
            .steps()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            ids,
            ["doctor", "sources", "runtime", "ingest", "lift", "link", "done"]
        );
        assert_eq!(ids, UPSTREAM_CHECKOUT_STEPS);
    }

    #[test]
    fn the_upstream_step_constants_are_the_skip_source_of_truth() {
        // Lengths are asserted explicitly: if the pinned engine gains a step, this test and the
        // staging-source parser test in `orchestrator` fail together instead of silently
        // dropping a step from the launcher's `--skip` list.
        assert_eq!(UPSTREAM_PACKAGE_STEPS.len(), 6);
        assert_eq!(UPSTREAM_CHECKOUT_STEPS.len(), 7);
        assert!(UPSTREAM_PACKAGE_STEPS.contains(&"link"));
        assert!(UPSTREAM_CHECKOUT_STEPS.contains(&"link"));
        assert_eq!(upstream_steps(SetupMode::Package), UPSTREAM_PACKAGE_STEPS);
        assert_eq!(upstream_steps(SetupMode::Checkout), UPSTREAM_CHECKOUT_STEPS);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("xc2-setup-mod-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn upstream_dump_arg_points_a_nup_dump_root_at_base() {
        let root = TempDir::new("nup-base");
        std::fs::create_dir_all(root.0.join("base/exefs")).unwrap();
        std::fs::create_dir_all(root.0.join("base/romfs")).unwrap();
        std::fs::create_dir_all(root.0.join("updates/65536/exefs")).unwrap();
        std::fs::create_dir_all(root.0.join("dlc")).unwrap();

        assert_eq!(upstream_dump_arg(&root.0), root.0.join("base"));
    }

    #[test]
    fn upstream_dump_arg_keeps_a_flat_exefs_dump() {
        let root = TempDir::new("flat");
        std::fs::create_dir_all(root.0.join("exefs")).unwrap();
        std::fs::create_dir_all(root.0.join("romfs")).unwrap();

        assert_eq!(upstream_dump_arg(&root.0), root.0);
    }

    #[test]
    fn upstream_dump_arg_keeps_an_exefs_folder_or_a_selected_base() {
        let exefs = TempDir::new("exefs-folder");
        std::fs::write(exefs.0.join("main"), b"NSO0").unwrap();
        assert_eq!(upstream_dump_arg(&exefs.0), exefs.0);

        let base = TempDir::new("selected-base");
        std::fs::create_dir_all(base.0.join("exefs")).unwrap();
        assert_eq!(upstream_dump_arg(&base.0), base.0);
    }

    #[test]
    fn package_invocation_matches_the_upstream_contract() {
        let req = SetupRequest {
            python: "/g/app/tools/python/python.exe".into(),
            payload_root: "/g/app".into(),
            install_root: "/g".into(),
            input: GameInput::Exefs {
                exefs: "/dump/exefs".into(),
                romfs: "/dump/romfs".into(),
            },
            jobs: 10,
            dry_run: false,
            skip: vec![],
            aoc_dir: Some("/dump/dlc".into()),
        };
        let inv = UpstreamPythonSetup::package().invocation(&req).unwrap();
        assert_eq!(inv.program, PathBuf::from("/g/app/tools/python/python.exe"));
        assert_eq!(inv.args[0], "-u");
        assert_eq!(inv.args[1], "/g/app/engine/xc2_setup.py");
        assert!(inv
            .args
            .windows(2)
            .any(|w| w[0] == "--install" && w[1] == "/g"));
        assert!(inv
            .args
            .windows(2)
            .any(|w| w[0] == "--exefs" && w[1] == "/dump/exefs"));
        assert!(inv
            .args
            .windows(2)
            .any(|w| w[0] == "--romfs" && w[1] == "/dump/romfs"));
        assert!(inv
            .args
            .windows(2)
            .any(|w| w[0] == "--jobs" && w[1] == "10"));
        assert_eq!(inv.env[0].0, "XC2_AOC_DIR");
        // The engine and every Python child must select the managed interpreter.
        assert!(inv
            .env
            .iter()
            .any(|(key, value)| key == "XC2_PYTHON" && value == "/g/app/tools/python/python.exe"));
    }

    #[test]
    fn package_invocation_passes_base_for_a_nup_dump() {
        let root = TempDir::new("invocation-base");
        std::fs::create_dir_all(root.0.join("base/exefs")).unwrap();
        let req = SetupRequest {
            python: "/usr/bin/python3".into(),
            payload_root: "/g/app".into(),
            install_root: "/g".into(),
            input: GameInput::Dump(root.0.clone()),
            jobs: 1,
            dry_run: false,
            skip: vec![],
            aoc_dir: None,
        };
        let inv = UpstreamPythonSetup::package().invocation(&req).unwrap();
        let expected = root.0.join("base").to_string_lossy().into_owned();
        assert!(
            inv.args
                .windows(2)
                .any(|w| w[0] == "--dump" && w[1] == expected),
            "{:?}",
            inv.args
        );
    }

    #[test]
    fn package_invocation_discovers_the_addon_folder_for_a_base_dump() {
        let root = TempDir::new("invocation-aoc");
        let base = root.0.join("nup_dump/base");
        std::fs::create_dir_all(base.join("exefs")).unwrap();
        std::fs::create_dir_all(base.join("romfs")).unwrap();
        let dlc = root.0.join("nup_dump/dlc");
        std::fs::create_dir_all(dlc.join("04007EF01F8AF001/romfs")).unwrap();
        let req = SetupRequest {
            python: "/usr/bin/python3".into(),
            payload_root: "/g/app".into(),
            install_root: root.0.clone(),
            input: GameInput::Dump(base),
            jobs: 1,
            dry_run: false,
            skip: vec![],
            aoc_dir: None,
        };
        let inv = UpstreamPythonSetup::package().invocation(&req).unwrap();
        assert!(
            inv.env
                .iter()
                .any(|(key, value)| key == "XC2_AOC_DIR" && value == &dlc.to_string_lossy()),
            "{:?}",
            inv.env
        );
    }

    #[test]
    fn explicit_exefs_and_romfs_under_base_still_find_the_sibling_addons() {
        let root = TempDir::new("exefs-base-aoc");
        let base = root.0.join("nup_dump/base");
        std::fs::create_dir_all(base.join("exefs")).unwrap();
        std::fs::create_dir_all(base.join("romfs")).unwrap();
        let dlc = root.0.join("nup_dump/dlc");
        std::fs::create_dir_all(dlc.join("04007EF01F8AF001/romfs")).unwrap();
        let dirs = addon_dirs_for_input(
            &GameInput::Exefs {
                exefs: base.join("exefs"),
                romfs: base.join("romfs"),
            },
            &root.0,
        );
        assert!(dirs.iter().any(|dir| dir == &dlc), "{dirs:?}");
    }

    #[test]
    fn engine_script_override_replaces_the_payload_engine() {
        let req = SetupRequest {
            python: "/usr/bin/python3".into(),
            payload_root: "/g/app".into(),
            install_root: "/g".into(),
            input: GameInput::Dump("/dump".into()),
            jobs: 1,
            dry_run: false,
            skip: vec![],
            aoc_dir: None,
        };
        let adapter = PathBuf::from("/g/work/adapters/native-linux/0.3.6/xc2_setup.py");
        let inv = UpstreamPythonSetup::package()
            .with_engine_script(Some(adapter.clone()))
            .invocation(&req)
            .unwrap();
        assert_eq!(inv.args[1], adapter.to_string_lossy());
        assert_ne!(inv.args[1], "/g/app/engine/xc2_setup.py");

        // `None` restores the payload engine (checkout mode still uses its own script).
        let plain = UpstreamPythonSetup::package()
            .with_engine_script(None)
            .invocation(&req)
            .unwrap();
        assert_eq!(plain.args[1], "/g/app/engine/xc2_setup.py");
    }

    #[test]
    fn checkout_invocation_uses_the_tools_setup_script() {
        let req = SetupRequest {
            python: "/usr/bin/python3".into(),
            payload_root: "/src".into(),
            install_root: "/src/work/play".into(),
            input: GameInput::Dump("/dump".into()),
            jobs: 0,
            dry_run: true,
            skip: vec!["doctor".into()],
            aoc_dir: None,
        };
        let inv = UpstreamPythonSetup::checkout().invocation(&req).unwrap();
        assert_eq!(inv.args[1], "/src/tools/setup/xc2_setup.py");
        assert!(inv.args.iter().any(|a| a == "--dry-run"));
        assert!(inv
            .args
            .windows(2)
            .any(|w| w[0] == "--skip" && w[1] == "doctor"));
    }

    #[test]
    fn upstream_engine_refuses_a_non_windows_target() {
        let native =
            StorageLayout::isolated("/g", BackendId::NativeLinux, BuildTarget::LinuxGnu, "/p");
        let cap = UpstreamPythonSetup::package().capability(&native);
        assert!(!cap.available);
        assert!(cap.reason.unwrap().contains("native"));
    }

    #[test]
    fn translation_is_inserted_before_lift_and_not_run_without_it() {
        let plain: Vec<&str> = pipeline_steps(SetupMode::Package, false)
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            plain,
            ["doctor", "ingest", "lift", "link", "shaders", "done"]
        );

        let translated = pipeline_steps(SetupMode::Package, true);
        let ids: Vec<&str> = translated.iter().map(|s| s.id).collect();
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
        let translation = translated
            .iter()
            .position(|s| s.id == "translation")
            .unwrap();
        let lift = translated.iter().position(|s| s.id == "lift").unwrap();
        assert!(translation < lift);
        assert_eq!(translated[lift].requires, &["translation"]);
    }

    #[test]
    fn translation_is_inserted_after_runtime_in_checkout_mode() {
        let ids: Vec<&str> = pipeline_steps(SetupMode::Checkout, true)
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            ids,
            [
                "doctor",
                "sources",
                "runtime",
                "ingest",
                "translation",
                "lift",
                "link",
                "done"
            ]
        );
    }

    #[test]
    fn native_engine_is_the_internal_link_step() {
        let engine = NativeLinuxSetup::detected();
        assert_eq!(engine.id(), SetupEngineId::NativeLinux);
        let ids: Vec<&str> = engine.steps().iter().map(|s| s.id).collect();
        assert_eq!(ids, ["link"]);
    }
}
