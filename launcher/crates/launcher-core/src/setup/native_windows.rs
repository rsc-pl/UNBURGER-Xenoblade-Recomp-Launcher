// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Windows Setup engine.
//!
//! Setup for the `x86_64-pc-windows-native` target runs entirely on the player's Windows host:
//!
//! ```text
//! doctor -> ingest -> [translation] -> lift -> link -> shaders -> done
//! ```
//!
//! The launcher invokes Setup processes through [`CommandRunner`], validates their outputs and
//! writes the installation manifest. The packaged tools perform the following steps:
//!
//! * the managed CPython payload shipped under `share/python-payload/` lifts the game modules;
//! * the pinned Zig toolchain shipped under `share/toolchain/` compiles the lifted C++ and links
//!   the boot executable against the per-title runtime import library;
//! * the per-title runtime DLL, import library and map are copied out of `share/windows-runtime/`;
//! * the win-x64 shader harness is extracted from `share/shader-harness/` and started directly, and
//!   the packaged Python translation scripts produce the shared `shader_cache/spirv` cache.
//!
//! Everything is installed under the player's install root: the managed payload at
//! `<install>/app`, lifted sources under `<install>/build/lift`, the native install manifest at
//! `<install>/build/native-windows/install-manifest.json`, and compiler objects, staged files,
//! tools and the shader harness under `<install>/work/native-windows`. A package update never
//! rewrites the install root; only Setup does.
//!
//! The shader step translates the RomFS archive when the title has one, builds the static block
//! census for XB3 and XB1, repairs and audits XB3 archive translations against that census, drains
//! the block inbox a Play session fills and runs the bounded
//! `<title>_boot.exe --prepare-shaders` preparation. The native Windows target runs no headless
//! discovery pass: the Play plan already points `NXRT_NVN_DUMP_MISSING` at the same inbox, so
//! blocks the runtime cannot translate are collected during Play and drained by the next Setup.
//! Every title's content path is `<install>/romfs`; Xenoblade 2 add-ons are exposed as per-add-on
//! directory links under `<install>/game/dlc-301`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::backend::native_linux::is_proton_only_variable;
use crate::game::{GameKind, GameProfile};
use crate::platform::fs::{
    inspect_path_entry, remove_empty_directory, validate_archive_entry, ArchiveEntryKind, HostFs,
    PathEntryKind, SystemHostFs,
};
use crate::platform::manifests::{
    forbidden_boot_crt_import, AbiSection, ArtifactSection, LiftSection, PackageHarness,
    PackageIdentitySection, PackagePythonPayload, PackageRuntimeTitle, PackageZig, RuntimeDll,
    RuntimeImportLib, RuntimeMap, RuntimeSection, WindowsInstallManifest, WindowsPackageManifest,
    WINDOWS_PACKAGE_IDENTITY_SCHEMA,
};
use crate::platform::native_windows::is_posix_loader_variable;
use crate::platform::toolchain::{HarnessManifestView, HostOs};
use crate::setup::archive_shaders::{
    ArchiveShaderLayout, ArchiveShaderTools, BlockTranslationOutcome,
};
use crate::setup::native_artifacts::{lift_inputs_hash, LiftInputs};
use crate::setup::native_link::{
    AdapterCommand, BatchFailure, BoundedStop, CommandOutput, CommandRunner,
};
use crate::setup::{CancelToken, GameInput};

/// Managed Python payload and staged tools at the install root.
pub const WINDOWS_APP_REL: &str = "app";
/// Per-install Setup state and intermediate files.
pub const WINDOWS_WORK_REL: &str = "work/native-windows";
/// The pinned toolchain cache below [`WINDOWS_WORK_REL`].
pub const WINDOWS_TOOLS_REL: &str = "work/native-windows/tools";
/// Lift records and per-install Setup state.
pub const WINDOWS_STATE_REL: &str = "work/native-windows/state";
/// Compiler output, one directory per module.
pub const WINDOWS_OBJECTS_REL: &str = "work/native-windows/obj";
/// The generated boot stub.
pub const WINDOWS_STUB_REL: &str = "work/native-windows/stub";
/// The per-title sites directory consumed by every lift. The fixed `xc2` name keeps the
/// launcher's cross-target lift fingerprint predicate valid without a title special case.
pub const WINDOWS_SITES_REL: &str = "app/xc2/sites";
/// The lift driver embedded in the launcher and written into the managed payload.
pub const WINDOWS_LIFT_DRIVER_REL: &str = "app/tools/windows_lift.py";
/// CPU baseline for generated code and the boot stub. It is the same baseline the native Linux
/// build uses, so a machine that runs one target can run the other.
pub const WINDOWS_CPU_VARIANT: &str = "x86_64+cx16";
/// The boot executable's stack reserve (8 MiB).
pub const WINDOWS_BOOT_STACK: &str = "0x800000";
/// The Windows SDK subsystem Zig is told to emit.
pub const WINDOWS_SUBSYSTEM: &str = "console";
/// The verified shader harness extracted below the per-install work tree.
pub const WINDOWS_HARNESS_REL: &str = "work/native-windows/harness";
/// The shader discovery inbox the native Windows Play plan dumps into.
pub const WINDOWS_SHADER_MISSING_REL: &str = "work/native-windows/missing";
/// Staged link output under the per-install work tree. Nothing here is playable until publish.
pub const WINDOWS_STAGE_REL: &str = "work/native-windows/stage";
/// Record of the package shader harness/scripts identity the shaders step applied.
pub const WINDOWS_SHADER_PACKAGE_REL: &str = "work/native-windows/state/shader-package.json";
/// Transactional mirror of the native install manifest used to recover a missing or corrupt
/// manifest file from the verified executable, runtime and lift evidence.
pub const WINDOWS_LINK_RECORD_REL: &str = "work/native-windows/state/link-manifest.json";
/// Diagnostic record for the most recent failed lifted-source compile.
pub const WINDOWS_COMPILE_FAILURE_REL: &str = "work/native-windows/compile-failure.json";
const WINDOWS_SHARED_NATIVE_MANIFEST_KEY: &str = "windows_native_manifest";
/// Bound on the optional pipeline preparation. A timeout is recorded as a pending prewarm, not a
/// failed Setup run, because the runtime prepares new entries on launch.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(300);

const LIFT_DRIVER_SOURCE: &str = include_str!("windows_lift.py");

/// The installed lifter file relative to the managed payload root that the XBX correction
/// transforms. The shared Python payload ships this file as the pinned base state; Setup applies
/// the correction in place before the lift driver imports it.
const XCX_LIFTER_PROGRAM_REL: &str = "tools/python/Lib/site-packages/nxrecomp/program.py";
/// Pinned `(base, corrected result)` SHA-256 pairs for the XBX bounded-discovery correction. The
/// pristine v0.4.0 package and the shared managed-payload package (which already carries the
/// earlier lifter corrections) each have a pinned diff and result in `patch_nxrecomp.py`; both are
/// accepted so a payload update cannot silently skip or double-apply the correction.
const XCX_LIFTER_CORRECTION_PAIRS: [(&str, &str); 2] = [
    (
        "6d4c0daecb07fb60af09fdb64c09bf56a65a6f6d29057fda7c6d56fa416e1663",
        "0c878889db8d0788bb8f7054aad98dcfbdaa51deb4bbb5ef1caf4f94be03afff",
    ),
    (
        "86bdc6765b93a7f045a54ffdefd87fccae44309e74fc43b3db0ab2cca96883d8",
        "dadfec9210eae6e1f065636779b3c849e5dec0924e8d65f0d9fbe8d79793fdb8",
    ),
];

const MAX_ZIP_ENTRIES: usize = 200_000;
const MAX_UNCOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Upper bound shared with the Linux parallel build contract.
pub const MAX_COMPILE_JOBS: u32 = 32;
/// Assumed memory budget for one compiler process.
pub const COMPILE_JOB_MEMORY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Upper bound on the automatic memory budget.
pub const COMPILE_MEMORY_BUDGET_CAP_BYTES: u64 = 24 * 1024 * 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

/// The compiler target of the lifted objects and the boot executable.
pub const COMPILE_TARGET: &str = "x86_64-windows-gnu";
/// Schema identifier of the per-object marker and its identity key.
pub const OBJECT_MARKER_SCHEMA: &str = "native-windows-object/1";
/// Marker file suffix beside each object.
pub const OBJECT_MARKER_SUFFIX: &str = "identity.json";
const DEPFILE_STRATEGY: &str = "depfile";
const TREE_DEPENDENCY_STRATEGY: &str = "tree-digest";

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);
static COMPILE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolved compile job count and the evidence behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileJobPlan {
    pub jobs: u32,
    pub reason: String,
    pub effective_cpus: u32,
    pub memory_budget_bytes: u64,
}

/// Pure job policy equivalent to `parallel_jobs.sh`.
///
/// An explicit launcher count wins and is clamped to `1..=32`. Auto uses effective CPUs minus
/// one (when more than one is available), capped by a memory budget of
/// `min(24 GiB, available memory, configured limit)` at 2 GiB per job, capped at 32 and at least
/// one.
pub fn resolve_compile_jobs(
    explicit: u32,
    effective_cpus: u32,
    available_memory: Option<u64>,
    configured_limit_bytes: Option<u64>,
) -> CompileJobPlan {
    let cpus = effective_cpus.max(1);
    let mut budget = COMPILE_MEMORY_BUDGET_CAP_BYTES;
    if let Some(available) = available_memory {
        budget = budget.min(available);
    }
    if let Some(limit) = configured_limit_bytes {
        budget = budget.min(limit);
    }
    if explicit > 0 {
        let jobs = explicit.clamp(1, MAX_COMPILE_JOBS);
        let reason = if jobs == explicit {
            format!("explicit launcher job count {explicit}")
        } else {
            format!("explicit launcher job count {explicit}, clamped to {jobs}")
        };
        return CompileJobPlan {
            jobs,
            reason,
            effective_cpus: cpus,
            memory_budget_bytes: budget,
        };
    }
    let cpu_jobs = if cpus > 1 { cpus - 1 } else { 1 };
    let by_memory = (budget / COMPILE_JOB_MEMORY_BYTES).clamp(1, MAX_COMPILE_JOBS as u64) as u32;
    let jobs = cpu_jobs.min(by_memory).clamp(1, MAX_COMPILE_JOBS);
    let reason = format!(
        "auto: {cpus} effective CPU(s) minus one, {:.1} GiB memory budget at 2 GiB/job",
        budget as f64 / GIB as f64
    );
    CompileJobPlan {
        jobs,
        reason,
        effective_cpus: cpus,
        memory_budget_bytes: budget,
    }
}

/// Host CPU count through the standard affinity-aware probe.
pub fn host_effective_cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|count| count.get().min(u32::MAX as usize) as u32)
        .unwrap_or(1)
        .max(1)
}

/// Resolve jobs from the host probes. Used by the orchestrator before any Windows Setup step.
pub fn resolve_host_compile_jobs(explicit: u32, memory_limit_gb: Option<u64>) -> CompileJobPlan {
    let available = SystemHostFs.available_memory().ok().flatten();
    let configured = memory_limit_gb.map(|gb| gb.saturating_mul(GIB));
    resolve_compile_jobs(explicit, host_effective_cpus(), available, configured)
}

/// The shared runtime exports every title's DLL must provide. The three title-prefixed entry
/// points are added by [`required_runtime_exports`].
const SHARED_RUNTIME_EXPORTS: [&str; 15] = [
    "call_indirect",
    "guest_mrs",
    "guest_msr",
    "guest_svc",
    "guest_trap",
    "guest_unimpl",
    "host_import",
    "nx_catch_call",
    "nx_fn_flat",
    "nx_fn_flat_host",
    "nx_fn_flat_n",
    "nx_hook_entry",
    "nx_site_inline",
    "nx_site_midhook",
    "stx_diag",
];

/// Where the managed payload and the portable package live for one Setup run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsSetupPaths {
    pub install_root: PathBuf,
    pub package_root: PathBuf,
}

impl WindowsSetupPaths {
    pub fn new(install_root: impl Into<PathBuf>, package_root: impl Into<PathBuf>) -> Self {
        Self {
            install_root: install_root.into(),
            package_root: package_root.into(),
        }
    }

    pub fn app(&self) -> PathBuf {
        self.install_root.join(WINDOWS_APP_REL)
    }

    pub fn work(&self) -> PathBuf {
        self.install_root.join(WINDOWS_WORK_REL)
    }

    pub fn tools(&self) -> PathBuf {
        self.install_root.join(WINDOWS_TOOLS_REL)
    }

    pub fn state(&self) -> PathBuf {
        self.install_root.join(WINDOWS_STATE_REL)
    }

    pub fn sites(&self) -> PathBuf {
        self.install_root.join(WINDOWS_SITES_REL)
    }

    pub fn executable(&self, game: GameKind) -> PathBuf {
        self.install_root
            .join(format!("{}.exe", game.profile().executable))
    }
}

/// Locate the portable package that owns the running launcher executable.
///
/// A release layout puts `xenoblade-launcher.exe`, `manifest.json` and `share/` in one folder.
/// The search never leaves the executable's ancestors or the current directory, and it requires
/// both the manifest and the managed Python payload so an unrelated `manifest.json` is not
/// mistaken for the package. `XC2_WINDOWS_PACKAGE_ROOT` overrides the search for a diagnostic
/// run from a build tree; production always finds the package beside the launcher.
pub fn locate_package_root() -> Result<PathBuf, String> {
    if let Some(root) = std::env::var_os("XC2_WINDOWS_PACKAGE_ROOT") {
        let root = PathBuf::from(root);
        if root.join("manifest.json").is_file()
            && root.join("share").join("python-payload").is_dir()
        {
            return Ok(root);
        }
        return Err(format!(
            "XC2_WINDOWS_PACKAGE_ROOT={} has no manifest.json and share/python-payload",
            root.display()
        ));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.extend(dir.ancestors().take(4).map(Path::to_path_buf));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.extend(cwd.ancestors().take(4).map(Path::to_path_buf));
    }
    for root in candidates {
        if root.join("manifest.json").is_file()
            && root.join("share").join("python-payload").is_dir()
        {
            return Ok(root);
        }
    }
    Err("could not find the portable package beside the launcher (manifest.json and share/python-payload); the native Windows Setup needs its managed payload and Zig toolchain".into())
}

pub fn read_package_manifest(package_root: &Path) -> Result<WindowsPackageManifest, String> {
    let path = package_root.join("manifest.json");
    let bytes =
        fs::read(&path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    WindowsPackageManifest::parse(&bytes)
}

/// The title-specific inputs the engine needs from the package manifest.
#[derive(Clone, Debug)]
pub struct WindowsPackageInputs {
    pub python: PackagePythonPayload,
    pub zig: PackageZig,
    pub runtime: PackageRuntimeTitle,
}

pub fn package_inputs(
    manifest: &WindowsPackageManifest,
    game: GameKind,
) -> Result<WindowsPackageInputs, String> {
    let python = manifest.python_payload.clone().ok_or_else(|| {
        "the package manifest has no python_payload block; the native Windows Setup needs the managed CPython archive".to_string()
    })?;
    let zig = manifest
        .toolchain
        .as_ref()
        .map(|toolchain| toolchain.zig.clone())
        .ok_or_else(|| {
            "the package manifest has no toolchain.zig block; the native Windows Setup needs the pinned Zig archive".to_string()
        })?;
    let prefix = title_prefix(game);
    let runtime = manifest
        .windows_runtime
        .titles
        .get(prefix)
        .cloned()
        .ok_or_else(|| {
            format!("the package manifest has no windows_runtime.titles.{prefix} entry")
        })?;
    Ok(WindowsPackageInputs {
        python,
        zig,
        runtime,
    })
}

/// Package-side site-list directories in priority order. The first one with `sites-main.txt`
/// owns the staged site files and the package site identity.
fn package_site_candidates(package_root: &Path, game: GameKind) -> Vec<PathBuf> {
    let mut candidates = vec![
        package_root
            .join("share")
            .join("runtime-native")
            .join("targets")
            .join(title_target_dir(game))
            .join("native")
            .join("sites"),
        package_root
            .join("share")
            .join("runtime-native")
            .join(title_prefix(game))
            .join("sites"),
        package_root.join("xc2").join("sites"),
        package_root
            .join("share")
            .join("runtime-native")
            .join("vendor")
            .join("xc2")
            .join("sites"),
    ];
    candidates.dedup();
    candidates
}

fn package_site_source(package_root: &Path, game: GameKind) -> Option<PathBuf> {
    package_site_candidates(package_root, game)
        .into_iter()
        .find(|candidate| candidate.join("sites-main.txt").is_file())
}

/// Digest every top-level file in a site-list directory as sorted `sha256  name` rows.
fn site_lists_digest(directory: &Path) -> Result<String, String> {
    let mut rows: Vec<(String, String)> = Vec::new();
    if directory.is_dir() {
        for entry in fs::read_dir(directory)
            .map_err(|error| format!("could not list {}: {error}", directory.display()))?
        {
            let entry = entry
                .map_err(|error| format!("could not list {}: {error}", directory.display()))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            rows.push((name, sha256_file(&path)?));
        }
    }
    rows.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut text = String::new();
    for (name, digest) in rows {
        text.push_str(&format!("{digest}  {name}\n"));
    }
    Ok(sha256_bytes(text.as_bytes()))
}

/// The site-list identity the current package owns. A synthetic or legacy package without its
/// own site directory falls back to the installed site files, preserving single-source fixtures.
pub fn current_package_site_lists_digest(
    package_root: &Path,
    game: GameKind,
    install_root: &Path,
) -> Result<String, String> {
    if let Some(source) = package_site_source(package_root, game) {
        site_lists_digest(&source)
    } else {
        site_lists_digest(&install_root.join(WINDOWS_SITES_REL))
    }
}

/// Canonical package shader-harness identity: version, contract, archive/manifest hashes, source
/// digest and executable name. Paths stay out of the recorded identity.
pub fn shader_harness_identity(harness: &PackageHarness) -> String {
    format!(
        "v={}|c={}|a={}|m={}|s={}|e={}",
        harness.version,
        harness.contract,
        harness.archive_sha256,
        harness.manifest_sha256,
        harness.source_digest,
        harness.executable
    )
}

fn python_payload_identity(payload: &PackagePythonPayload) -> String {
    format!(
        "v={}|abi={}|a={}|m={}|t={}",
        payload.version,
        payload.abi,
        payload.archive_sha256,
        payload.manifest_sha256,
        payload.tree_digest
    )
}

/// Build the package identity recorded in the native install manifest.
pub fn package_identity(
    package_root: &Path,
    package: &WindowsPackageManifest,
    game: GameKind,
    install_root: &Path,
) -> Result<PackageIdentitySection, String> {
    let prefix = title_prefix(game);
    let entry = package.windows_runtime.titles.get(prefix).ok_or_else(|| {
        format!("the package manifest has no windows_runtime.titles.{prefix} entry")
    })?;
    Ok(PackageIdentitySection {
        schema: WINDOWS_PACKAGE_IDENTITY_SCHEMA,
        runtime_sources_digest: package.runtime_sources.digest.clone(),
        runtime_dll_sha256: entry.dll_sha256.clone(),
        runtime_import_lib_sha256: entry.import_lib_sha256.clone(),
        runtime_map_sha256: entry.map_sha256.clone(),
        runtime_abi_version: package.windows_runtime.abi_version,
        site_lists_digest: current_package_site_lists_digest(package_root, game, install_root)?,
        shader_harness: shader_harness_identity(&package.shader_harness),
        python_payload: package
            .python_payload
            .as_ref()
            .map(python_payload_identity)
            .unwrap_or_default(),
    })
}

/// Discover the portable package beside the launcher, if there is one. Predicates fall back to
/// their installed-only contract when no package can be found.
pub fn discover_package_context() -> Option<(PathBuf, WindowsPackageManifest)> {
    let root = locate_package_root().ok()?;
    let manifest = read_package_manifest(&root).ok()?;
    Some((root, manifest))
}

fn package_detail(
    current: &PackageIdentitySection,
    recorded: &PackageIdentitySection,
) -> Option<String> {
    if recorded.schema != current.schema {
        return Some("the package identity schema changed; run Setup".into());
    }
    if !recorded
        .runtime_dll_sha256
        .eq_ignore_ascii_case(&current.runtime_dll_sha256)
        || !recorded
            .runtime_import_lib_sha256
            .eq_ignore_ascii_case(&current.runtime_import_lib_sha256)
        || !recorded
            .runtime_map_sha256
            .eq_ignore_ascii_case(&current.runtime_map_sha256)
        || recorded.runtime_abi_version != current.runtime_abi_version
    {
        return Some(
            "the package runtime DLL, import library, map or ABI changed; run Setup to refresh the installed runtime"
                .into(),
        );
    }
    if !recorded
        .site_lists_digest
        .eq_ignore_ascii_case(&current.site_lists_digest)
    {
        return Some("the package site lists changed; run Setup to restage and relift".into());
    }
    if recorded.shader_harness != current.shader_harness {
        return Some("the package shader harness changed; run Setup".into());
    }
    if recorded.python_payload != current.python_payload {
        return Some(
            "the packaged managed Python payload changed; run Setup to refresh the installed payload"
                .into(),
        );
    }
    if !recorded
        .runtime_sources_digest
        .eq_ignore_ascii_case(&current.runtime_sources_digest)
    {
        return Some(
            "the package runtime source closure changed; run Setup to refresh the installed runtime and artifacts"
                .into(),
        );
    }
    None
}

fn package_stale_detail_with(
    install_root: &Path,
    game: GameKind,
    package: Option<(&Path, &WindowsPackageManifest)>,
) -> Option<String> {
    let (package_root, package) = package?;
    let manifest = match crate::platform::persistence::read_windows_install_manifest(install_root) {
        Ok(manifest) => manifest,
        Err(error) => {
            if recover_windows_install_manifest_with(
                install_root,
                game,
                Some((package_root, package)),
            )
            .is_ok()
            {
                return None;
            }
            return Some(format!(
                "the native Windows install manifest is missing or invalid ({error}); run Setup"
            ));
        }
    };
    if manifest.game != manifest_game(game) {
        return Some(
            "the native Windows install manifest belongs to another title; run Setup".into(),
        );
    }
    let Some(recorded) = manifest.package.as_ref() else {
        return Some(
            "the installation predates the package identity record; run Setup once to record it"
                .into(),
        );
    };
    let current = match package_identity(package_root, package, game, install_root) {
        Ok(identity) => identity,
        Err(error) => {
            return Some(format!(
                "the package identity is unreadable ({error}); run Setup"
            ))
        }
    };
    if let Some(detail) = package_detail(&current, recorded) {
        return Some(detail);
    }
    if !manifest
        .runtime
        .dll
        .sha256
        .eq_ignore_ascii_case(&current.runtime_dll_sha256)
        || !manifest
            .runtime
            .import_lib
            .sha256
            .eq_ignore_ascii_case(&current.runtime_import_lib_sha256)
        || manifest.runtime.abi_version != current.runtime_abi_version
    {
        return Some(
            "the installed runtime manifest does not match the current package; run Setup".into(),
        );
    }
    if package_site_source(package_root, game).is_some() {
        match site_lists_digest(&install_root.join(WINDOWS_SITES_REL)) {
            Ok(installed) if installed.eq_ignore_ascii_case(&current.site_lists_digest) => {}
            Ok(_) => {
                return Some(
                    "the installed site lists do not match the current package; run Setup to restage them"
                        .into(),
                )
            }
            Err(error) => {
                return Some(format!("the installed site lists are unreadable ({error}); run Setup"))
            }
        }
    }
    None
}

/// Why the installed native Windows artifacts do not match the discoverable package, if a package
/// exists and one of the package identities changed. `None` when no package is discoverable or the
/// installed evidence is current.
pub fn package_stale_detail(install_root: &Path, game: GameKind) -> Option<String> {
    let context = discover_package_context()?;
    package_stale_detail_with(install_root, game, Some((context.0.as_path(), &context.1)))
}

/// [`package_stale_detail`] with an explicit package context (tests and callers that already know
/// the package root). `None` preserves the installed-only contract.
pub fn package_stale_detail_at(
    install_root: &Path,
    game: GameKind,
    package_root: Option<&Path>,
) -> Option<String> {
    if let Some(root) = package_root {
        let manifest = read_package_manifest(root).ok()?;
        package_stale_detail_with(install_root, game, Some((root, &manifest)))
    } else {
        package_stale_detail(install_root, game)
    }
}

fn shader_tool_roots(package_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        package_root
            .join("share")
            .join("runtime-native")
            .join("vendor")
            .join("xc2")
            .join("tools")
            .join("shader"),
        package_root
            .join("share")
            .join("runtime-native")
            .join("vendor")
            .join("xc2")
            .join("tools")
            .join("shader-cache"),
        package_root
            .join("share")
            .join("runtime-native")
            .join("tools")
            .join("shader"),
        package_root
            .join("share")
            .join("runtime-native")
            .join("tools")
            .join("shader-cache"),
        package_root.join("tools").join("shader"),
        package_root.join("tools").join("shader-cache"),
    ];
    roots.dedup();
    roots
}

fn package_script_source(package_root: &Path, script: &str) -> Option<PathBuf> {
    shader_tool_roots(package_root)
        .into_iter()
        .flat_map(|root| [root.join("cache").join(script), root.join(script)])
        .find(|candidate| candidate.is_file())
}

fn package_patch_script_source(package_root: &Path) -> Option<PathBuf> {
    let patch = crate::setup::archive_shaders::PATCH_DS_SAMPLERS_SCRIPT;
    let mut candidates = Vec::new();
    for root in shader_tool_roots(package_root) {
        candidates.push(root.join(patch));
        if let Some(parent) = root.parent() {
            candidates.push(parent.join(patch));
        }
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

fn package_scripts_identity(package_root: &Path) -> String {
    let mut scripts = Sha256::new();
    for (name, source) in [
        (
            crate::setup::archive_shaders::BUILD_CACHE_SCRIPT,
            package_script_source(
                package_root,
                crate::setup::archive_shaders::BUILD_CACHE_SCRIPT,
            ),
        ),
        (
            crate::setup::archive_shaders::EXTRACT_EMBEDDED_SCRIPT,
            package_script_source(
                package_root,
                crate::setup::archive_shaders::EXTRACT_EMBEDDED_SCRIPT,
            ),
        ),
        (
            crate::setup::archive_shaders::ARD_INDEX_SCRIPT,
            package_script_source(
                package_root,
                crate::setup::archive_shaders::ARD_INDEX_SCRIPT,
            ),
        ),
    ] {
        match source.and_then(|path| fs::read(path).ok()) {
            Some(bytes) => {
                scripts.update(name.as_bytes());
                scripts.update(&bytes);
            }
            None => scripts.update(b"missing"),
        }
    }
    match package_patch_script_source(package_root).and_then(|path| fs::read(path).ok()) {
        Some(bytes) => {
            scripts.update(crate::setup::archive_shaders::PATCH_DS_SAMPLERS_SCRIPT.as_bytes());
            scripts.update(&bytes);
        }
        None => scripts.update(b"missing"),
    }
    format!("{:x}", scripts.finalize())
}

/// Schema of the Windows shader pipeline's repair and audit policy. The recorded package
/// translator identity carries this schema, so an installation from an earlier repair policy runs
/// the shaders step once to repair its cache and then stores the current identity for reuse.
const WINDOWS_SHADER_REPAIR_POLICY_SCHEMA: u32 = 1;

/// The package translator identities the shaders gate compares: the repair policy schema with
/// the full package shader-harness identity (archive/manifest/source digest), and the staged
/// translation-script digest.
pub fn package_translator_identity(
    package_root: &Path,
    package: &WindowsPackageManifest,
) -> (String, String) {
    (
        format!(
            "repair={WINDOWS_SHADER_REPAIR_POLICY_SCHEMA}|{}",
            shader_harness_identity(&package.shader_harness)
        ),
        package_scripts_identity(package_root),
    )
}

/// The stamp keeps the bare harness and script identities: a repair-policy change runs the
/// shaders step again without retranslating an unchanged translation cache.
fn package_translator_stamp_identity(
    package_root: &Path,
    package: &WindowsPackageManifest,
) -> (String, String) {
    (
        format!(
            "{}:{}",
            package.shader_harness.contract, package.shader_harness.source_digest
        ),
        package_scripts_identity(package_root),
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WindowsShaderPackageState {
    shader_harness: String,
    scripts: String,
}

fn shader_package_state_path(install_root: &Path) -> PathBuf {
    install_root.join(WINDOWS_SHADER_PACKAGE_REL)
}

/// Why the translated shader cache or installed harness is not the current package's shader
/// translation input, if a package is discoverable.
fn package_shader_stale_detail_with(
    install_root: &Path,
    game: GameKind,
    package: Option<(&Path, &WindowsPackageManifest)>,
) -> Option<String> {
    let (package_root, package) = package?;
    let manifest = match crate::platform::persistence::read_windows_install_manifest(install_root) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Some(format!(
                "the native Windows install manifest is missing or invalid ({error}); run Setup"
            ))
        }
    };
    if manifest.game != manifest_game(game) {
        return Some(
            "the native Windows install manifest belongs to another title; run Setup".into(),
        );
    }
    if manifest.package.is_none() {
        return Some(
            "the installation predates the package identity record; run Setup once to record it"
                .into(),
        );
    }
    let (expected_harness, expected_scripts) = package_translator_identity(package_root, package);
    let state_path = shader_package_state_path(install_root);
    let state = fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<WindowsShaderPackageState>(&bytes).ok());
    let Some(state) = state else {
        return Some(
            "the shader step has no package identity record; run Setup to install and prepare the shaders"
                .into(),
        );
    };
    if state.shader_harness != expected_harness {
        return Some(
            "the package shader harness, its archive/manifest or the shader repair policy changed; run Setup to refresh the shader step"
                .into(),
        );
    }
    if state.scripts != expected_scripts {
        return Some(
            "the package shader translation scripts changed; run Setup to refresh the translation"
                .into(),
        );
    }
    let layout = match shader_layout(install_root, game) {
        Ok(layout) => layout,
        Err(detail) => {
            return Some(format!(
                "the shader layout is unavailable ({detail}); run Setup"
            ))
        }
    };
    let stamp = crate::setup::archive_shaders::read_stamp(&layout.stamp);
    let (expected_stamp_harness, expected_stamp_scripts) =
        package_translator_stamp_identity(package_root, package);
    let Some(stamp) = stamp else {
        return Some(
            "the shader translation stamp is missing; run Setup to translate and prepare the shaders"
                .into(),
        );
    };
    if stamp.version != crate::setup::archive_shaders::SHADER_STAMP_VERSION
        || stamp.harness != expected_stamp_harness
        || stamp.scripts != expected_stamp_scripts
    {
        return Some(
            "the translated shader cache was produced by different translator inputs; run Setup to refresh it"
                .into(),
        );
    }
    let installed_manifest = install_root.join(WINDOWS_HARNESS_REL).join("manifest.json");
    let installed_matches = fs::read(&installed_manifest)
        .ok()
        .and_then(|bytes| HarnessManifestView::parse(&bytes).ok())
        .is_some_and(|view| {
            view.version == package.shader_harness.version
                && view.contract == package.shader_harness.contract
                && view.source_digest == package.shader_harness.source_digest
                && view.executable == package.shader_harness.executable
                && view.runtime_identifier == package.shader_harness.runtime_identifier
        });
    if !installed_matches {
        return Some(
            "the installed shader harness does not match the package translator; run Setup to install it"
                .into(),
        );
    }
    None
}

fn package_shader_stale_detail(install_root: &Path, game: GameKind) -> Option<String> {
    let context = discover_package_context()?;
    package_shader_stale_detail_with(install_root, game, Some((context.0.as_path(), &context.1)))
}

pub fn title_prefix(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xc2",
        GameKind::Xc3 => "xc3",
        GameKind::Xc1 => "xc1",
        GameKind::Xcx => "xcx",
    }
}

pub fn title_game_dir(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xc2ns2",
        GameKind::Xc3 => "xc3ns2",
        GameKind::Xc1 => "xc1de",
        GameKind::Xcx => "xcxns2",
    }
}

pub fn manifest_game(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xb2",
        GameKind::Xc3 => "xb3",
        GameKind::Xc1 => "xb1",
        GameKind::Xcx => "xbx",
    }
}

/// The console loader's module order. It is not the profile's ExeFS listing order: `rtld` is the
/// entry and always comes first, then `main`, the sub-SDKs and finally `sdk`.
pub fn module_table_order(game: GameKind) -> Vec<&'static str> {
    let profile = game.profile();
    let mut order = Vec::with_capacity(profile.modules.len());
    for name in [
        "rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "sdk",
    ] {
        if profile.modules.contains(&name) {
            order.push(name);
        }
    }
    order
}

pub fn required_runtime_exports(prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = SHARED_RUNTIME_EXPORTS
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    names.push(format!("{prefix}_rt_main"));
    names.push(format!("{prefix}_rt_set_modules"));
    names.push(format!("{prefix}_rt_build_stamp"));
    names.sort();
    names
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    Ok(sha256_bytes(&bytes))
}

fn verify_file(
    path: &Path,
    expected_sha256: &str,
    expected_size: Option<u64>,
    role: &str,
) -> Result<(), String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("{role} {} is missing: {error}", path.display()))?;
    if let Some(size) = expected_size {
        if metadata.len() != size {
            return Err(format!(
                "{role} {} is {} bytes, the manifest records {size}",
                path.display(),
                metadata.len()
            ));
        }
    }
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "{role} {} sha256 {actual} does not match the manifest {expected_sha256}",
            path.display()
        ));
    }
    Ok(())
}

/// Collect relative paths of regular files under `dir`, skipping dot entries, `__pycache__` and
/// symlinks.
fn collect_pbr_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|error| format!("could not list {}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("could not list {}: {error}", dir.display()))?;
        let name = entry.file_name();
        let Some(name_text) = name.to_str() else {
            continue;
        };
        if name_text.starts_with('.') || name_text == "__pycache__" {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| format!("could not inspect {}: {error}", entry.path().display()))?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_pbr_files(base, &path, out)?;
        } else if file_type.is_file() {
            if let Ok(relative) = path.strip_prefix(base) {
                out.push(relative.to_path_buf());
            }
        }
    }
    Ok(())
}

/// Copy `source` to `destination` only when the destination is absent or differs. Returns true
/// when a write happened.
fn copy_if_different(source: &Path, destination: &Path) -> Result<bool, String> {
    let source_bytes = fs::read(source)
        .map_err(|error| format!("could not read {}: {error}", source.display()))?;
    write_if_different(destination, &source_bytes)
}

/// Write `bytes` to `destination` only when the file is absent or differs. The replacement is
/// written beside the target and renamed, so an interrupted write never leaves a truncated file.
fn write_if_different(destination: &Path, source_bytes: &[u8]) -> Result<bool, String> {
    if let Ok(existing) = fs::read(destination) {
        if existing == source_bytes {
            return Ok(false);
        }
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let temporary = destination.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&temporary, source_bytes)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    if destination.exists() {
        fs::remove_file(destination)
            .map_err(|error| format!("could not replace {}: {error}", destination.display()))?;
    }
    fs::rename(&temporary, destination).map_err(|error| {
        format!(
            "could not move {} to {}: {error}",
            temporary.display(),
            destination.display()
        )
    })?;
    Ok(true)
}

fn safe_relative(entry: &str) -> Result<PathBuf, String> {
    let path = Path::new(entry);
    if path.is_absolute() {
        return Err(format!("absolute archive entry {entry:?}"));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(format!("unsafe archive entry {entry:?}")),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("empty archive entry {entry:?}"));
    }
    Ok(out)
}

/// Extract a managed archive, stripping its single top folder.
///
/// The payload and Zig archives both wrap their tree in one directory
/// (`python-payload-win-x64-3.13.18/`, `zig-x86_64-windows-0.17.0/`). Entries are validated with
/// the same path rules the bootstrap uses: no absolute path, no `..`, no backslash, no symlink
/// and no case-colliding duplicate.
pub fn extract_archive_stripped(
    archive_path: &Path,
    destination: &Path,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|error| format!("could not open {}: {error}", archive_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .map_err(|error| format!("{} is not a zip: {error}", archive_path.display()))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "{} has {} entries, over the {MAX_ZIP_ENTRIES} limit",
            archive_path.display(),
            archive.len()
        ));
    }
    let mut top: Option<String> = None;
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("could not read zip entry: {error}"))?;
        if entry.is_dir() {
            continue;
        }
        total = total.saturating_add(entry.size());
        if total > MAX_UNCOMPRESSED_BYTES {
            return Err(format!(
                "{} expands beyond {MAX_UNCOMPRESSED_BYTES} bytes",
                archive_path.display()
            ));
        }
        let name = entry.name().to_string();
        let prefix = match name.split_once('/') {
            Some((prefix, _)) => prefix.to_string(),
            None => String::new(),
        };
        match &top {
            Some(expected) if *expected != prefix => {
                return Err(format!(
                    "{} has entries outside one top folder ({expected:?} and {prefix:?})",
                    archive_path.display()
                ))
            }
            None => top = Some(prefix),
            _ => {}
        }
    }
    let top = top.unwrap_or_default();
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    if destination.exists() {
        fs::remove_dir_all(destination)
            .map_err(|error| format!("could not clear {}: {error}", destination.display()))?;
    }
    fs::create_dir_all(destination)
        .map_err(|error| format!("could not create {}: {error}", destination.display()))?;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut written = 0_usize;
    for index in 0..archive.len() {
        if cancel.is_cancelled() {
            return Err("interrupted while extracting the managed payload".into());
        }
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("could not read zip entry: {error}"))?;
        if entry
            .unix_mode()
            .map(|mode| mode & 0o170000 == 0o120000)
            .unwrap_or(false)
        {
            return Err(format!(
                "{} contains symlink entry {:?}",
                archive_path.display(),
                entry.name()
            ));
        }
        let name = entry.name().to_string();
        let relative = if top.is_empty() {
            name.as_str()
        } else {
            match name.strip_prefix(&format!("{top}/")) {
                Some(rest) => rest,
                None if name == format!("{top}/") => continue,
                None => {
                    return Err(format!(
                        "{} entry {name:?} is outside the {top:?} folder",
                        archive_path.display()
                    ))
                }
            }
        };
        if relative.is_empty() {
            continue;
        }
        let dir = entry.is_dir() || relative.ends_with('/');
        let kind = if dir {
            ArchiveEntryKind::Directory
        } else {
            ArchiveEntryKind::File
        };
        let trimmed = relative.trim_end_matches('/');
        validate_archive_entry(trimmed, &seen, kind)
            .map_err(|reject| format!("unsafe entry {trimmed:?}: {}", reject.as_str()))?;
        if seen.contains(trimmed) {
            return Err(format!("duplicate archive entry {trimmed:?}"));
        }
        seen.insert(trimmed.to_string());
        let out = destination.join(safe_relative(trimmed)?);
        if dir {
            fs::create_dir_all(&out)
                .map_err(|error| format!("could not create {}: {error}", out.display()))?;
            continue;
        }
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        let mut writer = File::create(&out)
            .map_err(|error| format!("could not create {}: {error}", out.display()))?;
        std::io::copy(&mut entry, &mut writer)
            .map_err(|error| format!("could not write {}: {error}", out.display()))?;
        written += 1;
    }
    let _ = writeln!(
        log,
        "extracted {} file(s) from {} into {}",
        written,
        archive_path.display(),
        destination.display()
    );
    Ok(())
}

/// One `sha256  relative/path` row of the managed payload's tree digest.
fn tree_digest(root: &Path) -> Result<String, String> {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)
            .map_err(|error| format!("could not list {}: {error}", dir.display()))?
        {
            let entry =
                entry.map_err(|error| format!("could not list {}: {error}", dir.display()))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|error| format!("could not relativize {}: {error}", path.display()))?
                    .components()
                    .filter_map(|component| match component {
                        Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                rows.push((relative, sha256_file(&path)?));
            }
        }
    }
    rows.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut text = String::new();
    for (relative, digest) in rows {
        text.push_str(&format!("{digest}  {relative}\n"));
    }
    Ok(sha256_bytes(text.as_bytes()))
}

#[derive(Clone, Debug, Deserialize)]
struct PayloadFile {
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize)]
struct PayloadManifest {
    schema: u32,
    kind: String,
    version: String,
    platform: String,
    machine: String,
    bits: u32,
    abi: String,
    files: Vec<PayloadFile>,
    file_count: u64,
    total_bytes: u64,
}

fn xcx_lifter_correction_pair(base: &str, actual: &str) -> bool {
    XCX_LIFTER_CORRECTION_PAIRS
        .iter()
        .any(|(pinned_base, result)| {
            base.eq_ignore_ascii_case(pinned_base) && actual.eq_ignore_ascii_case(result)
        })
}

fn installed_nxrecomp_package(app: &Path) -> Option<PathBuf> {
    [
        app.join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("nxrecomp"),
        app.join("third_party")
            .join("nxrecomp")
            .join("recomp")
            .join("nxrecomp"),
    ]
    .into_iter()
    .find(|candidate| candidate.join("program.py").is_file())
}

fn xcx_lifter_expected_result(actual: &str) -> Option<&'static str> {
    let actual = actual.to_ascii_lowercase();
    XCX_LIFTER_CORRECTION_PAIRS
        .iter()
        .find_map(|(base, result)| {
            if actual == *base || actual == *result {
                Some(*result)
            } else {
                None
            }
        })
}

fn xcx_lifter_table_identity() -> String {
    let mut text = String::from("file=nxrecomp/program.py\n");
    for (base, result) in XCX_LIFTER_CORRECTION_PAIRS {
        text.push_str(base);
        text.push('\n');
        text.push_str(result);
        text.push('\n');
    }
    sha256_bytes(text.as_bytes())
}

/// The lift identity for a native Windows install. For XBX the effective lifter is the
/// bounded-discovery-corrected `program.py`, whether the installed payload still carries a pinned
/// base state or has already been corrected in place. Mixing the correction identity into `tool`
/// makes a pre-correction lift record, lift manifest and link identity stale before Setup runs the
/// lift step; other titles keep the shared `lift_inputs_hash` formula unchanged.
fn windows_lift_inputs_hash(
    app: &Path,
    exefs_dir: &Path,
    sites_dir: &Path,
    game: GameKind,
) -> LiftInputs {
    let mut lift = lift_inputs_hash(app, exefs_dir, sites_dir);
    if game != GameKind::Xcx {
        return lift;
    }
    let Some(package) = installed_nxrecomp_package(app) else {
        return lift;
    };
    let actual = crate::setup::native_artifacts::sha256_of_file(&package.join("program.py"));
    let expected = xcx_lifter_expected_result(&actual).unwrap_or(actual.as_str());
    let mut text = String::from("windows-xbx-lifter-correction/1\n");
    text.push_str("table=");
    text.push_str(&xcx_lifter_table_identity());
    text.push('\n');
    text.push_str("raw=");
    text.push_str(&lift.tool);
    text.push('\n');
    text.push_str("actual=");
    text.push_str(&actual);
    text.push('\n');
    text.push_str("expected=");
    text.push_str(expected);
    text.push('\n');
    lift.tool = sha256_bytes(text.as_bytes());
    lift
}

/// Verify the extracted managed Python payload against the package manifest.
pub fn verify_python_payload(
    app_root: &Path,
    payload: &PackagePythonPayload,
) -> Result<(), String> {
    let manifest_path = app_root.join("manifest.json");
    let manifest_sha = sha256_file(&manifest_path)?;
    if !manifest_sha.eq_ignore_ascii_case(&payload.manifest_sha256) {
        return Err(format!(
            "{} sha256 {manifest_sha} does not match the package manifest {}",
            manifest_path.display(),
            payload.manifest_sha256
        ));
    }
    let bytes = fs::read(&manifest_path)
        .map_err(|error| format!("could not read {}: {error}", manifest_path.display()))?;
    let manifest: PayloadManifest = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "{} is not a managed-payload manifest: {error}",
            manifest_path.display()
        )
    })?;
    if manifest.schema != 1 || manifest.kind != "managed-python-payload" {
        return Err(format!(
            "{} does not describe a managed-python-payload",
            manifest_path.display()
        ));
    }
    if manifest.platform != "windows-x86_64" || manifest.machine != "x86_64" || manifest.bits != 64
    {
        return Err(format!(
            "{} is not a windows-x86_64 64-bit payload",
            manifest_path.display()
        ));
    }
    if manifest.abi != payload.abi || manifest.version != payload.version {
        return Err(format!(
            "{} names {} {}/{} but the package manifest records {} {}",
            manifest_path.display(),
            manifest.kind,
            manifest.version,
            manifest.abi,
            payload.version,
            payload.abi
        ));
    }
    if manifest.file_count != manifest.files.len() as u64 {
        return Err(format!(
            "{} records {} files but lists {}",
            manifest_path.display(),
            manifest.file_count,
            manifest.files.len()
        ));
    }
    let total: u64 = manifest.files.iter().map(|file| file.size).sum();
    if total != manifest.total_bytes {
        return Err(format!(
            "{} records {} bytes but lists {total}",
            manifest_path.display(),
            manifest.total_bytes
        ));
    }
    // The tree digest covers the payload's own file set plus `manifest.json`, not every file
    // under the install's `app` directory: Setup stages this title's game config, site lists and
    // lift driver beside the payload, and a later resume must still verify what the package
    // actually shipped. The builder records the manifest as the final file in the tree, so its
    // verified SHA-256 is the manifest row.
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut rows: Vec<(String, String)> = Vec::with_capacity(manifest.files.len() + 1);
    for file in &manifest.files {
        validate_archive_entry(&file.path, &seen, ArchiveEntryKind::File).map_err(|reject| {
            format!(
                "{} has an invalid entry {:?}: {}",
                manifest_path.display(),
                file.path,
                reject.as_str()
            )
        })?;
        if file.path.eq_ignore_ascii_case("manifest.json") {
            return Err(format!(
                "{} lists manifest.json in its files; the manifest is recorded separately in the tree digest",
                manifest_path.display()
            ));
        }
        seen.insert(file.path.clone());
        let relative = safe_relative(&file.path)?;
        let path = app_root.join(relative);
        let metadata = fs::metadata(&path)
            .map_err(|error| format!("{} is missing: {error}", path.display()))?;
        let actual = sha256_file(&path)?;
        let corrected_lifter = file.path.eq_ignore_ascii_case(XCX_LIFTER_PROGRAM_REL)
            && xcx_lifter_correction_pair(&file.sha256, &actual);
        if metadata.len() != file.size && !corrected_lifter {
            return Err(format!(
                "{} is {} bytes, the payload manifest records {}",
                path.display(),
                metadata.len(),
                file.size
            ));
        }
        if !actual.eq_ignore_ascii_case(&file.sha256) && !corrected_lifter {
            return Err(format!(
                "{} sha256 {actual} does not match the payload manifest {}",
                path.display(),
                file.sha256
            ));
        }
        rows.push((
            file.path.clone(),
            if corrected_lifter {
                file.sha256.to_ascii_lowercase()
            } else {
                actual
            },
        ));
    }
    rows.push((
        "manifest.json".to_string(),
        manifest_sha.to_ascii_lowercase(),
    ));
    rows.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut text = String::new();
    for (relative, digest) in rows {
        text.push_str(&format!("{digest}  {relative}\n"));
    }
    let digest = sha256_bytes(text.as_bytes());
    if !digest.eq_ignore_ascii_case(&payload.tree_digest) {
        return Err(format!(
            "{} tree digest {digest} does not match the package manifest {}",
            app_root.display(),
            payload.tree_digest
        ));
    }
    let licenses = app_root.join("licenses");
    if licenses.is_dir() {
        let licenses_digest = tree_digest(&licenses)?;
        if !licenses_digest.eq_ignore_ascii_case(&payload.licenses_digest) {
            return Err(format!(
                "{} digest {licenses_digest} does not match the package manifest {}",
                licenses.display(),
                payload.licenses_digest
            ));
        }
    }
    Ok(())
}

fn pe_is_x64(path: &Path, role: &str) -> Result<(), String> {
    let identity = SystemHostFs
        .pe_identity(path)
        .map_err(|error| format!("{role} {} is not a PE image: {error}", path.display()))?;
    if !identity.is_pe32_plus_x64() {
        return Err(format!(
            "{role} {} is {:?} machine {}, not PE32+ x86-64",
            path.display(),
            identity.format,
            identity.machine_hex()
        ));
    }
    Ok(())
}

/// Provision the managed CPython payload into `<install>/app`.
///
/// A verified tree is reused without touching it, so a resumed Setup never rewrites the payload
/// or the game config and sites staged beside it. Any other state is replaced from the package
/// archive after its recorded size and SHA-256 are verified.
pub fn provision_python(
    paths: &WindowsSetupPaths,
    payload: &PackagePythonPayload,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<PathBuf, String> {
    let archive = paths.package_root.join(&payload.archive);
    let app = paths.app();
    if verify_python_payload(&app, payload).is_ok() {
        let _ = writeln!(
            log,
            "managed Python {} is already installed at {}",
            payload.version,
            app.display()
        );
        return Ok(app);
    }
    verify_file(
        &archive,
        &payload.archive_sha256,
        Some(payload.archive_size),
        "managed Python archive",
    )?;
    let _ = writeln!(
        log,
        "installing the managed Python {} payload from {}",
        payload.version,
        archive.display()
    );
    extract_archive_stripped(&archive, &app, cancel, log)?;
    verify_python_payload(&app, payload)?;
    Ok(app)
}

/// Provision the pinned Zig toolchain below the install's work tree.
pub fn provision_zig(
    paths: &WindowsSetupPaths,
    zig: &PackageZig,
    cancel: &CancelToken,
    log: &mut dyn Write,
) -> Result<PathBuf, String> {
    let archive = paths.package_root.join(&zig.archive);
    let version_dir = paths.tools().join(format!("zig-{}", zig.version));
    let executable = version_dir.join("zig.exe");
    if executable.is_file() && version_dir.join("lib").is_dir() {
        let _ = writeln!(
            log,
            "Zig {} is already installed at {}",
            zig.version,
            version_dir.display()
        );
        return Ok(executable);
    }
    verify_file(
        &archive,
        &zig.archive_sha256,
        Some(zig.archive_size),
        "Zig toolchain archive",
    )?;
    let _ = writeln!(
        log,
        "installing Zig {} from {}",
        zig.version,
        archive.display()
    );
    extract_archive_stripped(&archive, &version_dir, cancel, log)?;
    if !executable.is_file() {
        return Err(format!(
            "{} does not contain zig.exe after extraction",
            version_dir.display()
        ));
    }
    Ok(executable)
}

/// Read the exported symbol names of a COFF short-import library.
///
/// Import libraries record each DLL export as a short-import member whose first string is the
/// symbol the linker resolves (`<name>` and `__imp_<name>`). Reading that table tells Setup
/// whether the runtime DLL can satisfy the lifted code before a long compile starts.
pub fn import_library_exports(bytes: &[u8]) -> Result<Vec<String>, String> {
    if !bytes.starts_with(b"!<arch>\n") {
        return Err("the runtime import library is not a COFF archive".into());
    }
    let mut index = 8_usize;
    let mut names = BTreeSet::new();
    while index + 60 <= bytes.len() {
        let header = &bytes[index..index + 60];
        let name = String::from_utf8_lossy(&header[0..16]).trim().to_string();
        let size_text = String::from_utf8_lossy(&header[48..58]).trim().to_string();
        let size: usize = size_text
            .parse()
            .map_err(|_| format!("invalid archive member size {size_text:?}"))?;
        let start = index + 60;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| "truncated archive member".to_string())?;
        let member = &bytes[start..end];
        if name != "/" && name != "//" && name != "/SYM64/" && member.len() >= 20 {
            let signature = u16::from_le_bytes([member[0], member[1]]);
            let second = u16::from_le_bytes([member[2], member[3]]);
            if signature == 0 && second == 0xffff {
                let symbol = member[20..]
                    .split(|byte| *byte == 0)
                    .next()
                    .map(|text| String::from_utf8_lossy(text).into_owned())
                    .unwrap_or_default();
                let symbol = symbol.strip_prefix("__imp_").unwrap_or(&symbol);
                if is_linker_symbol(symbol) {
                    names.insert(symbol.to_string());
                }
            }
        }
        index = end + (size & 1);
    }
    Ok(names.into_iter().collect())
}

fn is_linker_symbol(name: &str) -> bool {
    if name.is_empty() || name.starts_with("__IMPORT_DESCRIPTOR_") || name.contains('\u{7f}') {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|character| {
        character.is_ascii_alphanumeric()
            || character == '_'
            || character == '@'
            || character == '$'
    })
}

/// Replace absolute build paths in a linker map with their file names.
///
/// Linker maps can contain absolute object paths. Normalize the copy beside the executable
/// before recording its identity.
pub fn sanitize_map_text(text: &str) -> (String, bool) {
    let mut changed = false;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let newline = if line.ends_with('\n') { "\n" } else { "" };
        let mut rebuilt = String::with_capacity(body.len());
        let mut token = String::new();
        let mut flush = |token: &mut String, rebuilt: &mut String| {
            if token.is_empty() {
                return;
            }
            let (sanitized, token_changed) = sanitize_map_token(token);
            changed |= token_changed;
            rebuilt.push_str(&sanitized);
            token.clear();
        };
        for character in body.chars() {
            if character == ' ' || character == '\t' {
                flush(&mut token, &mut rebuilt);
                rebuilt.push(character);
            } else {
                token.push(character);
            }
        }
        flush(&mut token, &mut rebuilt);
        out.push_str(&rebuilt);
        out.push_str(newline);
    }
    (out, changed)
}

fn sanitize_map_token(token: &str) -> (String, bool) {
    let chars: Vec<char> = token.chars().collect();
    let mut start = None;
    for index in 0..chars.len() {
        if chars[index] == '/' && index > 0 {
            start = Some(index);
            break;
        }
        if chars[index].is_ascii_alphabetic()
            && index + 2 < chars.len()
            && chars[index + 1] == ':'
            && (chars[index + 2] == '\\' || chars[index + 2] == '/')
        {
            start = Some(index);
            break;
        }
    }
    let Some(start) = start else {
        return (token.to_string(), false);
    };
    let path: String = chars[start..].iter().collect();
    let base = path
        .rsplit(['\\', '/'])
        .find(|part| !part.is_empty())
        .unwrap_or("object");
    let prefix: String = chars[..start].iter().collect();
    (format!("{prefix}{base}"), true)
}

/// Return the byte offset of `DllCharacteristics` in a PE32+ image.
pub fn high_entropy_va_offset(bytes: &[u8]) -> Result<usize, String> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return Err("the file is not a PE image (no MZ header)".into());
    }
    let e_lfanew =
        u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    if e_lfanew + 24 + 2 > bytes.len() || &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        return Err("the file has no PE signature".into());
    }
    let optional = e_lfanew + 24;
    let magic = u16::from_le_bytes([bytes[optional], bytes[optional + 1]]);
    if magic != 0x20b {
        return Err(format!(
            "the optional header magic is 0x{magic:x}, not PE32+ (0x20b)"
        ));
    }
    let offset = optional + 70;
    if offset + 2 > bytes.len() {
        return Err("the PE optional header is truncated".into());
    }
    Ok(offset)
}

/// Clear `IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA`. Returns true when the bit was set and the
/// file was rewritten.
pub fn clear_high_entropy_va(path: &Path) -> Result<bool, String> {
    let mut bytes =
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let offset = high_entropy_va_offset(&bytes)?;
    let current = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    if current & 0x20 == 0 {
        return Ok(false);
    }
    let cleared = current & !0x20;
    bytes[offset..offset + 2].copy_from_slice(&cleared.to_le_bytes());
    SystemHostFs
        .atomic_write(path, &bytes)
        .map_err(|error| format!("could not rewrite {}: {error}", path.display()))?;
    Ok(true)
}

fn sha256_file_stream(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[derive(Default)]
struct FileHashCache {
    files: HashMap<PathBuf, (u64, String)>,
}

impl FileHashCache {
    fn hash_file(&mut self, path: &Path) -> Result<(u64, String), String> {
        if let Some(value) = self.files.get(path) {
            return Ok(value.clone());
        }
        let metadata = fs::metadata(path)
            .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
        if !metadata.is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        let digest = sha256_file_stream(path)?;
        let value = (metadata.len(), digest);
        self.files.insert(path.to_path_buf(), value.clone());
        Ok(value)
    }
}

fn join_depfile_continuations(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut joined = String::with_capacity(normalized.len());
    let mut chars = normalized.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\\' && chars.peek() == Some(&'\n') {
            chars.next();
            while matches!(chars.peek(), Some(' ' | '\t')) {
                chars.next();
            }
            joined.push(' ');
            continue;
        }
        joined.push(character);
    }
    joined
}

fn parse_depfile_line(line: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0_usize;
    let mut current = String::new();
    let mut targets = Vec::new();
    let mut prerequisites = Vec::new();
    let mut in_prerequisites = false;
    let mut saw_separator = false;
    while index < chars.len() {
        let character = chars[index];
        if character == '\\' {
            if index + 1 < chars.len() {
                let next = chars[index + 1];
                match next {
                    ' ' | '\t' | '#' | ':' | '\\' => {
                        current.push(next);
                        index += 2;
                        continue;
                    }
                    _ => {
                        current.push('\\');
                        index += 1;
                        continue;
                    }
                }
            }
            current.push('\\');
            index += 1;
            continue;
        }
        if character == '$' && index + 1 < chars.len() && chars[index + 1] == '$' {
            current.push('$');
            index += 2;
            continue;
        }
        if character.is_whitespace() {
            if !current.is_empty() {
                if in_prerequisites {
                    prerequisites.push(std::mem::take(&mut current));
                } else {
                    targets.push(std::mem::take(&mut current));
                }
            }
            index += 1;
            continue;
        }
        if character == ':' && !in_prerequisites {
            let drive_prefix = current.len() == 1
                && current.as_bytes()[0].is_ascii_alphabetic()
                && index + 1 < chars.len()
                && !chars[index + 1].is_whitespace();
            if drive_prefix {
                current.push(':');
                index += 1;
                continue;
            }
            if !current.is_empty() {
                targets.push(std::mem::take(&mut current));
            }
            saw_separator = true;
            in_prerequisites = true;
            index += 1;
            continue;
        }
        current.push(character);
        index += 1;
    }
    if !current.is_empty() {
        if in_prerequisites {
            prerequisites.push(current);
        } else {
            targets.push(current);
        }
    }
    if !saw_separator && (!targets.is_empty() || !prerequisites.is_empty()) {
        return Err(format!("depfile rule has no separator: {line:?}"));
    }
    Ok((targets, prerequisites))
}

/// Parse a compiler dependency file. Handles line continuations, escaped spaces and `#`, doubled
/// `$`, and Windows drive-letter paths. Phony `-MP` rules with no prerequisites are ignored.
pub fn parse_depfile(text: &str) -> Result<Vec<String>, String> {
    let joined = join_depfile_continuations(text);
    let mut dependencies = Vec::new();
    for line in joined.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (_, prerequisites) = parse_depfile_line(line)?;
        dependencies.extend(prerequisites);
    }
    let mut seen = BTreeSet::new();
    let mut unique = Vec::with_capacity(dependencies.len());
    for dependency in dependencies {
        if seen.insert(dependency.clone()) {
            unique.push(dependency);
        }
    }
    Ok(unique)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerIdentity {
    pub version: String,
    pub executable_sha256: String,
    pub executable_size: u64,
    pub target: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyHash {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyIdentity {
    pub strategy: String,
    pub entries: Vec<DependencyHash>,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectIdentity {
    pub schema: String,
    pub module: String,
    pub stem: String,
    pub target: String,
    pub compiler: CompilerIdentity,
    pub flags: Vec<String>,
    pub defines: Vec<String>,
    pub include_roots: Vec<String>,
    pub source: String,
    pub source_sha256: String,
    pub dependencies: DependencyIdentity,
}

impl ObjectIdentity {
    pub fn key(&self) -> String {
        let text = serde_json::to_string(self).expect("object identity serializes");
        sha256_bytes(text.as_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectMarker {
    pub schema: String,
    pub key: String,
    pub module: String,
    pub stem: String,
    pub target: String,
    pub compiler: CompilerIdentity,
    pub flags: Vec<String>,
    pub defines: Vec<String>,
    pub include_roots: Vec<String>,
    pub source: String,
    pub source_sha256: String,
    pub dependency_strategy: String,
    pub dependencies: Vec<DependencyHash>,
    #[serde(default)]
    pub dependency_digest: Option<String>,
    pub object_size: u64,
    pub object_sha256: String,
}

impl ObjectMarker {
    pub fn from_identity(
        identity: &ObjectIdentity,
        object_size: u64,
        object_sha256: String,
    ) -> Self {
        Self {
            schema: OBJECT_MARKER_SCHEMA.into(),
            key: identity.key(),
            module: identity.module.clone(),
            stem: identity.stem.clone(),
            target: identity.target.clone(),
            compiler: identity.compiler.clone(),
            flags: identity.flags.clone(),
            defines: identity.defines.clone(),
            include_roots: identity.include_roots.clone(),
            source: identity.source.clone(),
            source_sha256: identity.source_sha256.clone(),
            dependency_strategy: identity.dependencies.strategy.clone(),
            dependencies: identity.dependencies.entries.clone(),
            dependency_digest: identity.dependencies.digest.clone(),
            object_size,
            object_sha256,
        }
    }

    pub fn to_identity(&self) -> ObjectIdentity {
        ObjectIdentity {
            schema: self.schema.clone(),
            module: self.module.clone(),
            stem: self.stem.clone(),
            target: self.target.clone(),
            compiler: self.compiler.clone(),
            flags: self.flags.clone(),
            defines: self.defines.clone(),
            include_roots: self.include_roots.clone(),
            source: self.source.clone(),
            source_sha256: self.source_sha256.clone(),
            dependencies: DependencyIdentity {
                strategy: self.dependency_strategy.clone(),
                entries: self.dependencies.clone(),
                digest: self.dependency_digest.clone(),
            },
        }
    }
}

fn compiler_identity(
    zig: &Path,
    version: &str,
    cache: &mut FileHashCache,
) -> Result<CompilerIdentity, String> {
    let (size, sha256) = cache.hash_file(zig)?;
    Ok(CompilerIdentity {
        version: version.to_string(),
        executable_sha256: sha256,
        executable_size: size,
        target: COMPILE_TARGET.into(),
    })
}

fn collect_tree_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|error| format!("could not list {}: {error}", directory.display()))?;
        for entry in entries {
            let entry = entry
                .map_err(|error| format!("could not list {}: {error}", directory.display()))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn tree_dependency_identity(
    roots: &[PathBuf],
    cache: &mut FileHashCache,
) -> Result<DependencyIdentity, String> {
    let mut files = Vec::new();
    for root in roots {
        collect_tree_files(root, &mut files)?;
    }
    files.sort_by(|left, right| {
        left.as_os_str()
            .as_encoded_bytes()
            .cmp(right.as_os_str().as_encoded_bytes())
    });
    files.dedup();
    let mut entries = Vec::with_capacity(files.len());
    let mut hasher = Sha256::new();
    for path in files {
        let (_, sha256) = cache.hash_file(&path)?;
        let label = path.to_string_lossy().into_owned();
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(sha256.as_bytes());
        hasher.update(b"\n");
        entries.push(DependencyHash {
            path: label,
            sha256,
        });
    }
    entries.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    let digest = format!("{:x}", hasher.finalize());
    Ok(DependencyIdentity {
        strategy: TREE_DEPENDENCY_STRATEGY.into(),
        entries,
        digest: Some(digest),
    })
}

fn depfile_dependency_identity(
    text: &str,
    cwd: &Path,
    cache: &mut FileHashCache,
) -> Result<DependencyIdentity, String> {
    let dependencies = parse_depfile(text)?;
    if dependencies.is_empty() {
        return Err("the compiler depfile lists no dependencies".into());
    }
    let mut entries = Vec::with_capacity(dependencies.len());
    let mut seen = BTreeSet::new();
    for raw in dependencies {
        let path = PathBuf::from(&raw);
        let resolved = if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        };
        let label = resolved.to_string_lossy().into_owned();
        if !seen.insert(label.clone()) {
            continue;
        }
        let (_, sha256) = cache
            .hash_file(&resolved)
            .map_err(|error| format!("dependency {label}: {error}"))?;
        entries.push(DependencyHash {
            path: label,
            sha256,
        });
    }
    entries.sort_by(|left, right| left.path.as_bytes().cmp(right.path.as_bytes()));
    Ok(DependencyIdentity {
        strategy: DEPFILE_STRATEGY.into(),
        entries,
        digest: None,
    })
}

fn validate_windows_object(path: &Path) -> Result<(), String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
    if metadata.len() < 20 {
        return Err(format!(
            "{} is empty or truncated ({} bytes); not a COFF object",
            path.display(),
            metadata.len()
        ));
    }
    let mut file =
        File::open(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let mut header = [0_u8; 20];
    let read = file
        .read(&mut header)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    if read >= 4 && header[..4] == [0x7f, b'E', b'L', b'F'] {
        return Err(format!(
            "{} is an ELF object, not an x86_64-windows-gnu COFF object",
            path.display()
        ));
    }
    if read < 20 || u16::from_le_bytes([header[0], header[1]]) != 0x8664 {
        return Err(format!(
            "{} is not a COFF object for machine 0x8664",
            path.display()
        ));
    }
    let sections = u16::from_le_bytes([header[2], header[3]]);
    if sections == 0 || sections > 0x4000 {
        return Err(format!(
            "{} has an unusable COFF section count ({sections})",
            path.display()
        ));
    }
    let optional_header = u16::from_le_bytes([header[16], header[17]]) as u64;
    let minimum = 20 + optional_header + u64::from(sections) * 40;
    if metadata.len() < minimum {
        return Err(format!(
            "{} COFF header and section table are truncated ({} bytes, need at least {minimum})",
            path.display(),
            metadata.len()
        ));
    }
    Ok(())
}

fn unique_stage_dir(paths: &WindowsSetupPaths) -> Result<PathBuf, String> {
    let root = paths.work().join(WINDOWS_STAGE_REL);
    fs::create_dir_all(&root)
        .map_err(|error| format!("could not create {}: {error}", root.display()))?;
    let counter = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = root.join(format!("link-{}-{}", std::process::id(), counter));
    if path.exists() {
        fs::remove_dir_all(&path)
            .map_err(|error| format!("could not clear {}: {error}", path.display()))?;
    }
    fs::create_dir_all(&path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    Ok(path)
}

struct StageDir {
    path: PathBuf,
}

impl StageDir {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Debug)]
struct LegacyCompiledIdentity {
    identity_key: String,
    base_include_roots: Vec<String>,
}

#[derive(Clone, Debug)]
struct CompiledObject {
    module: String,
    stem: String,
    source: PathBuf,
    object: PathBuf,
    identity_key: String,
    object_sha256: String,
    object_size: u64,
    legacy: Option<LegacyCompiledIdentity>,
}

struct BuildTask {
    module: String,
    stem: String,
    source: PathBuf,
    source_label: String,
    source_sha256: String,
    include_roots: Vec<String>,
    object: PathBuf,
    dep: PathBuf,
    marker: PathBuf,
    temp_object: PathBuf,
    temp_dep: PathBuf,
}

enum PlannedCompile {
    Reuse(CompiledObject),
    Build(BuildTask),
}

fn compile_flags() -> Vec<String> {
    vec![
        "-target".into(),
        COMPILE_TARGET.into(),
        format!("-mcpu={WINDOWS_CPU_VARIANT}"),
        "-std=c++20".into(),
        "-O1".into(),
        "-w".into(),
        "-fno-exceptions".into(),
        "-fno-rtti".into(),
        "-fno-strict-aliasing".into(),
        "-ffp-contract=off".into(),
        "-fno-math-errno".into(),
        "-fno-threadsafe-statics".into(),
    ]
}

/// Windows generated code calls the runtime's exported `call_indirect` helper, matching the Linux
/// native builds. The `NX_INLINE_INDIRECT` path in `recomp/include/nxrecomp/cxx.h` reads the
/// mutable slot table with a plain load while the runtime publishes it atomically, so the define
/// is not enabled. The runtime still exports the flat-table symbols.
fn compile_defines() -> Vec<String> {
    Vec::new()
}

fn source_include_roots(recomp_include: &Path, nxrt_include: &Path, source: &Path) -> Vec<String> {
    let mut roots = vec![
        recomp_include.to_string_lossy().into_owned(),
        nxrt_include.to_string_lossy().into_owned(),
    ];
    roots.push(
        source
            .parent()
            .unwrap_or(Path::new("."))
            .to_string_lossy()
            .into_owned(),
    );
    roots
}

// Object and executable identities record the compile/link contract, not where the portable
// package happens to be extracted. The actual `-I` roots stay in the compile command, while the
// identity uses these stable labels; a relocated package (or a legacy marker with old absolute
// paths) maps its stored paths through the root order to the same labels.
const CANONICAL_RECOMP_INCLUDE: &str = "runtime/recomp/include";
const CANONICAL_NXRT_INCLUDE: &str = "runtime/include";

fn canonical_base_include_roots() -> Vec<String> {
    vec![
        CANONICAL_RECOMP_INCLUDE.to_string(),
        CANONICAL_NXRT_INCLUDE.to_string(),
    ]
}

fn canonical_include_roots(include_roots: &[String], module: &str) -> Vec<String> {
    include_roots
        .iter()
        .enumerate()
        .map(|(index, root)| match index {
            0 => CANONICAL_RECOMP_INCLUDE.to_string(),
            1 => CANONICAL_NXRT_INCLUDE.to_string(),
            2 => format!("lift/{module}"),
            _ => root.clone(),
        })
        .collect()
}

fn canonical_source_label(module: &str, source: &Path) -> String {
    format!(
        "lift/{module}/{}",
        source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("source.cpp")
    )
}

fn canonical_label_from_path(raw: &str, roots: &[String], module: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    for prefix in [CANONICAL_RECOMP_INCLUDE, CANONICAL_NXRT_INCLUDE] {
        if normalized == prefix || normalized.starts_with(&format!("{prefix}/")) {
            return Some(normalized);
        }
    }
    let lift_prefix = format!("lift/{module}");
    if normalized == lift_prefix || normalized.starts_with(&format!("{lift_prefix}/")) {
        return Some(normalized);
    }
    for (index, root) in roots.iter().enumerate() {
        let root_normalized = root.replace('\\', "/");
        let root_trimmed = root_normalized.trim_end_matches('/');
        if root_trimmed.is_empty() {
            continue;
        }
        let rest = if normalized == root_trimmed {
            ""
        } else if let Some(rest) = normalized.strip_prefix(&format!("{root_trimmed}/")) {
            rest
        } else {
            continue;
        };
        let label = match index {
            0 => CANONICAL_RECOMP_INCLUDE.to_string(),
            1 => CANONICAL_NXRT_INCLUDE.to_string(),
            2 => format!("lift/{module}"),
            _ => return None,
        };
        return Some(if rest.is_empty() {
            label
        } else {
            format!("{label}/{rest}")
        });
    }
    None
}

fn resolve_canonical_label(path: &str, module: &str, include_roots: &[String]) -> Option<PathBuf> {
    if path == CANONICAL_RECOMP_INCLUDE {
        return include_roots.first().map(PathBuf::from);
    }
    if let Some(rest) = path.strip_prefix(&format!("{CANONICAL_RECOMP_INCLUDE}/")) {
        return include_roots
            .first()
            .map(|root| PathBuf::from(root).join(rest));
    }
    if path == CANONICAL_NXRT_INCLUDE {
        return include_roots.get(1).map(PathBuf::from);
    }
    if let Some(rest) = path.strip_prefix(&format!("{CANONICAL_NXRT_INCLUDE}/")) {
        return include_roots
            .get(1)
            .map(|root| PathBuf::from(root).join(rest));
    }
    let lift = format!("lift/{module}");
    if path == lift {
        return include_roots.get(2).map(PathBuf::from);
    }
    if let Some(rest) = path.strip_prefix(&format!("{lift}/")) {
        return include_roots
            .get(2)
            .map(|root| PathBuf::from(root).join(rest));
    }
    None
}

fn dependency_tree_digest(entries: &[DependencyHash]) -> String {
    let mut hasher = Sha256::new();
    for entry in entries {
        hasher.update(entry.path.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.sha256.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

fn canonicalize_dependency_identity(
    identity: DependencyIdentity,
    module: &str,
    roots: &[String],
) -> Result<DependencyIdentity, String> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    for entry in identity.entries {
        let label = canonical_label_from_path(&entry.path, roots, module).ok_or_else(|| {
            format!(
                "dependency {} is outside the lift include roots",
                entry.path
            )
        })?;
        if let Some(previous) = entries.insert(label.clone(), entry.sha256.clone()) {
            if previous != entry.sha256 {
                return Err(format!("dependency {label} has conflicting content hashes"));
            }
        }
    }
    let entries: Vec<DependencyHash> = entries
        .into_iter()
        .map(|(path, sha256)| DependencyHash { path, sha256 })
        .collect();
    let digest = if identity.strategy == TREE_DEPENDENCY_STRATEGY {
        Some(dependency_tree_digest(&entries))
    } else {
        identity.digest
    };
    Ok(DependencyIdentity {
        strategy: identity.strategy,
        entries,
        digest,
    })
}

fn emit_link_progress(
    log: &mut dyn Write,
    progress: &mut dyn FnMut(&str),
    done: usize,
    total: usize,
    label: &str,
) {
    let line = format!("@progress link {done} {total} {label}");
    let _ = writeln!(log, "{line}");
    progress(&line);
}

fn compile_argv(
    flags: &[String],
    defines: &[String],
    include_roots: &[String],
    temp_dep: &Path,
    source: &Path,
    temp_object: &Path,
) -> Vec<String> {
    let mut args = vec!["c++".to_string()];
    args.extend(flags.iter().cloned());
    args.extend(defines.iter().cloned());
    for root in include_roots {
        args.push(format!("-I{root}"));
    }
    args.push("-MMD".into());
    args.push("-MP".into());
    args.push("-MF".into());
    args.push(temp_dep.to_string_lossy().into_owned());
    args.push("-c".into());
    args.push(source.to_string_lossy().into_owned());
    args.push("-o".into());
    args.push(temp_object.to_string_lossy().into_owned());
    args
}

fn file_stem_label(task: &BuildTask) -> String {
    task.source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&task.stem)
        .to_string()
}

#[allow(clippy::too_many_arguments)]
fn check_reusable_object(
    module: &str,
    stem: &str,
    source: &Path,
    object: &Path,
    marker_path: &Path,
    compiler: &CompilerIdentity,
    flags: &[String],
    defines: &[String],
    include_roots: &[String],
    _source_label: &str,
    source_sha256: &str,
    cache: &mut FileHashCache,
) -> Option<CompiledObject> {
    let marker_bytes = fs::read(marker_path).ok()?;
    let marker: ObjectMarker = serde_json::from_slice(&marker_bytes).ok()?;
    if marker.schema != OBJECT_MARKER_SCHEMA
        || marker.module != module
        || marker.stem != stem
        || marker.target != COMPILE_TARGET
    {
        return None;
    }
    if marker.compiler != *compiler
        || marker.flags.as_slice() != flags
        || marker.defines.as_slice() != defines
        || marker.source_sha256.as_str() != source_sha256
    {
        return None;
    }
    // A marker's stored key must describe its own stored fields; this rejects a half-written or
    // edited record before any relocation mapping is trusted.
    if marker.key != marker.to_identity().key() {
        return None;
    }
    let canonical_roots = canonical_include_roots(include_roots, module);
    if marker.include_roots.len() != canonical_roots.len() {
        return None;
    }
    let canonical_source = canonical_source_label(module, source);
    let mapped_source = canonical_label_from_path(&marker.source, &marker.include_roots, module)?;
    if mapped_source != canonical_source {
        return None;
    }
    let mut legacy = marker.include_roots != canonical_roots || marker.source != canonical_source;
    let actual_roots = include_roots.to_vec();
    let dependencies = match marker.dependency_strategy.as_str() {
        DEPFILE_STRATEGY => {
            if marker.dependencies.is_empty() {
                return None;
            }
            let mut entries: BTreeMap<String, String> = BTreeMap::new();
            for dependency in &marker.dependencies {
                let label =
                    canonical_label_from_path(&dependency.path, &marker.include_roots, module)?;
                if label != dependency.path.replace('\\', "/") {
                    legacy = true;
                }
                let actual = resolve_canonical_label(&label, module, &actual_roots)?;
                let (_, sha256) = cache.hash_file(&actual).ok()?;
                if sha256 != dependency.sha256 {
                    return None;
                }
                if let Some(previous) = entries.insert(label.clone(), sha256.clone()) {
                    if previous != sha256 {
                        return None;
                    }
                }
            }
            let canonical_entries: Vec<DependencyHash> = entries
                .into_iter()
                .map(|(path, sha256)| DependencyHash { path, sha256 })
                .collect();
            if marker.dependency_digest.is_some() {
                legacy = true;
            }
            DependencyIdentity {
                strategy: DEPFILE_STRATEGY.into(),
                entries: canonical_entries,
                digest: None,
            }
        }
        TREE_DEPENDENCY_STRATEGY => {
            if marker.dependencies.is_empty() {
                return None;
            }
            let old_digest = dependency_tree_digest(&marker.dependencies);
            if marker.dependency_digest.as_deref() != Some(old_digest.as_str()) {
                return None;
            }
            let mut mapped: BTreeMap<String, String> = BTreeMap::new();
            for dependency in &marker.dependencies {
                let label =
                    canonical_label_from_path(&dependency.path, &marker.include_roots, module)?;
                if label != dependency.path.replace('\\', "/") {
                    legacy = true;
                }
                if let Some(previous) = mapped.insert(label.clone(), dependency.sha256.clone()) {
                    if previous != dependency.sha256 {
                        return None;
                    }
                }
            }
            let old_entries: Vec<DependencyHash> = mapped
                .into_iter()
                .map(|(path, sha256)| DependencyHash { path, sha256 })
                .collect();
            let roots: Vec<PathBuf> = include_roots.iter().map(PathBuf::from).collect();
            let current_raw = tree_dependency_identity(&roots, cache).ok()?;
            let current =
                canonicalize_dependency_identity(current_raw, module, &actual_roots).ok()?;
            if current.entries != old_entries {
                return None;
            }
            if marker.dependency_digest != current.digest {
                legacy = true;
            }
            current
        }
        _ => return None,
    };
    let identity = ObjectIdentity {
        schema: OBJECT_MARKER_SCHEMA.into(),
        module: module.into(),
        stem: stem.into(),
        target: COMPILE_TARGET.into(),
        compiler: compiler.clone(),
        flags: flags.to_vec(),
        defines: defines.to_vec(),
        include_roots: canonical_roots,
        source: canonical_source,
        source_sha256: source_sha256.into(),
        dependencies,
    };
    let key = identity.key();
    if !legacy && (marker.key != key || marker.to_identity() != identity) {
        return None;
    }
    let (object_size, object_sha256) = cache.hash_file(object).ok()?;
    if object_size != marker.object_size || object_sha256 != marker.object_sha256 {
        return None;
    }
    if validate_windows_object(object).is_err() {
        return None;
    }
    let legacy_identity = if legacy {
        let canonical_marker = ObjectMarker::from_identity(
            &identity,
            marker.object_size,
            marker.object_sha256.clone(),
        );
        let mut bytes = serde_json::to_vec_pretty(&canonical_marker).ok()?;
        bytes.push(b'\n');
        SystemHostFs.atomic_write(marker_path, &bytes).ok()?;
        Some(LegacyCompiledIdentity {
            identity_key: marker.key.clone(),
            base_include_roots: marker.include_roots.iter().take(2).cloned().collect(),
        })
    } else {
        None
    };
    Some(CompiledObject {
        module: module.into(),
        stem: stem.into(),
        source: source.to_path_buf(),
        object: object.to_path_buf(),
        identity_key: key,
        object_sha256: marker.object_sha256,
        object_size: marker.object_size,
        legacy: legacy_identity,
    })
}

fn cleanup_task_temp(task: &BuildTask) {
    let _ = fs::remove_file(&task.temp_object);
    let _ = fs::remove_file(&task.temp_dep);
}

fn cleanup_temp_outputs(slots: &[PlannedCompile]) {
    for slot in slots {
        if let PlannedCompile::Build(task) = slot {
            cleanup_task_temp(task);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_build_task(
    task: &BuildTask,
    cwd: &Path,
    compiler: &CompilerIdentity,
    flags: &[String],
    defines: &[String],
    cache: &mut FileHashCache,
    log: &mut dyn Write,
    require_depfile: bool,
) -> Result<CompiledObject, String> {
    if !task.temp_object.is_file() {
        return Err("temporary object is missing".into());
    }
    validate_windows_object(&task.temp_object)?;
    let dependencies = dependency_identity_for_task(task, cwd, cache, log, require_depfile)?;
    let dependencies =
        canonicalize_dependency_identity(dependencies, &task.module, &task.include_roots)?;
    let (object_size, object_sha256) = cache.hash_file(&task.temp_object)?;
    let identity = ObjectIdentity {
        schema: OBJECT_MARKER_SCHEMA.into(),
        module: task.module.clone(),
        stem: task.stem.clone(),
        target: COMPILE_TARGET.into(),
        compiler: compiler.clone(),
        flags: flags.to_vec(),
        defines: defines.to_vec(),
        include_roots: canonical_include_roots(&task.include_roots, &task.module),
        source: canonical_source_label(&task.module, &task.source),
        source_sha256: task.source_sha256.clone(),
        dependencies,
    };
    let key = identity.key();
    let marker = ObjectMarker::from_identity(&identity, object_size, object_sha256.clone());
    let mut marker_bytes = serde_json::to_vec_pretty(&marker)
        .map_err(|error| format!("could not serialize object marker: {error}"))?;
    marker_bytes.push(b'\n');
    SystemHostFs
        .atomic_replace(&task.temp_object, &task.object)
        .map_err(|error| {
            format!(
                "could not publish object {}: {error}",
                task.object.display()
            )
        })?;
    if task.temp_dep.is_file() {
        SystemHostFs
            .atomic_replace(&task.temp_dep, &task.dep)
            .map_err(|error| {
                format!(
                    "could not publish dependency file {}: {error}",
                    task.dep.display()
                )
            })?;
    } else if require_depfile {
        return Err("dependency file is missing".into());
    }
    SystemHostFs
        .atomic_write(&task.marker, &marker_bytes)
        .map_err(|error| {
            format!(
                "could not write object marker {}: {error}",
                task.marker.display()
            )
        })?;
    Ok(CompiledObject {
        module: task.module.clone(),
        stem: task.stem.clone(),
        source: task.source.clone(),
        object: task.object.clone(),
        identity_key: key,
        object_sha256,
        object_size,
        legacy: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn record_compile_failure(
    install_root: &Path,
    task: Option<&BuildTask>,
    command: Option<&AdapterCommand>,
    failure: &BatchFailure,
    compiler: &CompilerIdentity,
    zig: &Path,
    jobs: u32,
    flags: &[String],
    defines: &[String],
    log: &mut dyn Write,
) -> Option<PathBuf> {
    let path = install_root.join(WINDOWS_COMPILE_FAILURE_REL);
    let previous = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let previous_unit = previous
        .as_ref()
        .and_then(|value| value.get("unit"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let previous_sha = previous
        .as_ref()
        .and_then(|value| value.get("source_sha256"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let label = task
        .map(|task| format!("{}/{}", task.module, file_stem_label(task)))
        .unwrap_or_else(|| "lifted source".into());
    let source_sha256 = task
        .map(|task| task.source_sha256.clone())
        .unwrap_or_default();
    let same_unit = previous_unit.as_deref() == Some(label.as_str());
    let same_source =
        !source_sha256.is_empty() && previous_sha.as_deref() == Some(source_sha256.as_str());
    let command_line = command.map(AdapterCommand::display_line);
    let previous_summary = previous.as_ref().map(|value| {
        serde_json::json!({
            "unit": value.get("unit").cloned().unwrap_or(Value::Null),
            "source_sha256": value.get("source_sha256").cloned().unwrap_or(Value::Null),
            "status": value.get("status").cloned().unwrap_or(Value::Null),
            "jobs": value.get("jobs").cloned().unwrap_or(Value::Null),
            "compiler_version": value.get("compiler_version").cloned().unwrap_or(Value::Null),
        })
    });
    let record = serde_json::json!({
        "schema": "native-windows-compile-failure/1",
        "unit": label.as_str(),
        "source": task.map(|task| task.source_label.as_str()),
        "source_sha256": source_sha256.as_str(),
        "command": command_line.as_deref(),
        "status": failure.status,
        "stderr_tail": failure.stderr_tail.as_deref(),
        "failure_message": failure.message.as_str(),
        "compiler_version": compiler.version.as_str(),
        "compiler_sha256": compiler.executable_sha256.as_str(),
        "compiler_target": compiler.target.as_str(),
        "compiler_path": zig.to_string_lossy(),
        "jobs": jobs,
        "flags": flags,
        "defines": defines,
        "previous": previous_summary,
        "repeat": {
            "same_unit": same_unit,
            "same_source_sha256": same_source,
        }
    });
    let _ = writeln!(log, "compile failure: unit {label}");
    let _ = writeln!(
        log,
        "compile failure: status {}",
        failure
            .status
            .map(|status| status.to_string())
            .unwrap_or_else(|| "unknown".into())
    );
    if let Some(command) = &command_line {
        let _ = writeln!(log, "compile failure: command {command}");
    }
    let _ = writeln!(
        log,
        "compile failure: compiler Zig {} (sha256 {}, target {}), path {}",
        compiler.version,
        compiler.executable_sha256,
        compiler.target,
        zig.display()
    );
    let _ = writeln!(log, "compile failure: jobs {jobs}");
    let _ = writeln!(
        log,
        "compile failure: source {} sha256 {}",
        task.map(|task| task.source_label.clone())
            .unwrap_or_else(|| "<unknown>".into()),
        if source_sha256.is_empty() {
            "<unknown>"
        } else {
            &source_sha256
        }
    );
    if let Some(tail) = &failure.stderr_tail {
        let _ = writeln!(log, "compile failure: stderr tail:\n{tail}");
    }
    if previous_unit.is_some() {
        let _ = writeln!(
            log,
            "compile failure: repeated unit {} (same unit: {}; same source hash: {})",
            label, same_unit, same_source
        );
    }
    match write_json(&path, &record) {
        Ok(()) => {
            let _ = writeln!(log, "compile failure: record {}", path.display());
            Some(path)
        }
        Err(error) => {
            let _ = writeln!(
                log,
                "compile failure: could not write {}: {error}",
                path.display()
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_adopt_legacy_object(
    module: &str,
    stem: &str,
    source: &Path,
    object: &Path,
    marker_path: &Path,
    compiler: &CompilerIdentity,
    flags: &[String],
    defines: &[String],
    include_roots: &[String],
    _source_label: &str,
    source_sha256: &str,
    cache: &mut FileHashCache,
    tree_cache: &mut HashMap<Vec<String>, Result<DependencyIdentity, String>>,
) -> Option<CompiledObject> {
    if marker_path.exists() {
        return None;
    }
    let source_time = fs::metadata(source).ok()?.modified().ok()?;
    let object_time = fs::metadata(object).ok()?.modified().ok()?;
    if object_time < source_time {
        return None;
    }
    validate_windows_object(object).ok()?;
    let (object_size, object_sha256) = cache.hash_file(object).ok()?;
    let dependency_identity = match tree_cache.get(include_roots) {
        Some(result) => result.clone().ok()?,
        None => {
            let roots: Vec<PathBuf> = include_roots.iter().map(PathBuf::from).collect();
            let result = tree_dependency_identity(&roots, cache);
            tree_cache.insert(include_roots.to_vec(), result.clone());
            result.ok()?
        }
    };
    let dependency_identity =
        canonicalize_dependency_identity(dependency_identity, module, include_roots).ok()?;
    let identity = ObjectIdentity {
        schema: OBJECT_MARKER_SCHEMA.into(),
        module: module.into(),
        stem: stem.into(),
        target: COMPILE_TARGET.into(),
        compiler: compiler.clone(),
        flags: flags.to_vec(),
        defines: defines.to_vec(),
        include_roots: canonical_include_roots(include_roots, module),
        source: canonical_source_label(module, source),
        source_sha256: source_sha256.into(),
        dependencies: dependency_identity,
    };
    let key = identity.key();
    let marker = ObjectMarker::from_identity(&identity, object_size, object_sha256.clone());
    let mut bytes = serde_json::to_vec_pretty(&marker).ok()?;
    bytes.push(b'\n');
    SystemHostFs.atomic_write(marker_path, &bytes).ok()?;
    Some(CompiledObject {
        module: module.into(),
        stem: stem.into(),
        source: source.to_path_buf(),
        object: object.to_path_buf(),
        identity_key: key,
        object_sha256,
        object_size,
        legacy: None,
    })
}

fn dependency_identity_for_task(
    task: &BuildTask,
    cwd: &Path,
    cache: &mut FileHashCache,
    log: &mut dyn Write,
    require_depfile: bool,
) -> Result<DependencyIdentity, String> {
    let label = format!("{}/{}", task.module, file_stem_label(task));
    match fs::read_to_string(&task.temp_dep) {
        Ok(text) if !text.trim().is_empty() => match depfile_dependency_identity(&text, cwd, cache)
        {
            Ok(identity) => return Ok(identity),
            Err(error) if require_depfile => return Err(format!("depfile is unusable ({error})")),
            Err(error) => {
                let _ = writeln!(
                    log,
                    "{label}: depfile could not be used ({error}); recording the include roots instead"
                );
            }
        },
        Ok(_) if require_depfile => return Err("depfile is empty".into()),
        Ok(_) => {
            let _ = writeln!(
                log,
                "{label}: the compiler wrote an empty depfile; recording the include roots instead"
            );
        }
        Err(error) if require_depfile => {
            return Err(format!("the compiler wrote no readable depfile ({error})"))
        }
        Err(_) => {
            let _ = writeln!(
                log,
                "{label}: the compiler wrote no depfile; recording the include roots instead"
            );
        }
    }
    let roots: Vec<PathBuf> = task.include_roots.iter().map(PathBuf::from).collect();
    tree_dependency_identity(&roots, cache)
}

fn prune_stale_objects(objects_root: &Path, objects: &[CompiledObject]) -> Result<(), String> {
    if !objects_root.is_dir() {
        return Ok(());
    }
    let mut expected_objects = BTreeSet::new();
    let mut expected_deps = BTreeSet::new();
    let mut expected_markers = BTreeSet::new();
    for object in objects {
        expected_objects.insert(object.object.clone());
        let name = object
            .object
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("object.o");
        if let Some(parent) = object.object.parent() {
            expected_deps.insert(parent.join(format!("{name}.d")));
            expected_markers.insert(parent.join(format!("{name}.{OBJECT_MARKER_SUFFIX}")));
        }
    }
    for module_entry in fs::read_dir(objects_root)
        .map_err(|error| format!("could not list {}: {error}", objects_root.display()))?
    {
        let module_entry = module_entry
            .map_err(|error| format!("could not list {}: {error}", objects_root.display()))?;
        let module_path = module_entry.path();
        if !module_path.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&module_path)
            .map_err(|error| format!("could not list {}: {error}", module_path.display()))?
        {
            let entry = entry
                .map_err(|error| format!("could not list {}: {error}", module_path.display()))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let stale_object = name.ends_with(".o") && !expected_objects.contains(&path);
            let stale_dep = name.ends_with(".o.d") && !expected_deps.contains(&path);
            let stale_marker =
                name.ends_with(OBJECT_MARKER_SUFFIX) && !expected_markers.contains(&path);
            if stale_object || stale_dep || stale_marker {
                fs::remove_file(&path).map_err(|error| {
                    format!("could not remove stale object {}: {error}", path.display())
                })?;
            }
        }
    }
    Ok(())
}

/// The runtime surface staged beside the executable and recorded in the manifest.
#[derive(Clone, Debug)]
pub struct PreparedRuntime {
    pub dll_path: PathBuf,
    pub dll_size: u64,
    pub dll_sha256: String,
    pub lib_path: PathBuf,
    pub lib_sha256: String,
    pub map_path: PathBuf,
    pub map_sha256: String,
    pub exports: Vec<String>,
    /// Required exports the import library does not provide. Empty when the runtime surface is
    /// complete; a non-empty list is a packaging defect that the link step reports.
    pub missing_exports: Vec<String>,
    pub abi_version: u64,
}

/// Stage the title runtime DLL, import library and sanitized map under `stage_dir`.
///
/// The live install files are not touched. The link step publishes the staged files together with
/// the executable and manifests after the link succeeds.
pub fn stage_runtime(
    paths: &WindowsSetupPaths,
    manifest: &WindowsPackageManifest,
    game: GameKind,
    stage_dir: &Path,
    log: &mut dyn Write,
) -> Result<PreparedRuntime, String> {
    let prefix = title_prefix(game);
    let entry = manifest.windows_runtime.titles.get(prefix).ok_or_else(|| {
        format!("the package manifest has no windows_runtime.titles.{prefix} entry")
    })?;
    let source_dll = paths.package_root.join(&entry.dll);
    let source_lib = paths.package_root.join(&entry.import_lib);
    let source_map = paths.package_root.join(&entry.map);
    verify_file(&source_dll, &entry.dll_sha256, None, "runtime DLL")?;
    verify_file(
        &source_lib,
        &entry.import_lib_sha256,
        None,
        "runtime import library",
    )?;
    verify_file(&source_map, &entry.map_sha256, None, "runtime map")?;
    fs::create_dir_all(stage_dir)
        .map_err(|error| format!("could not create {}: {error}", stage_dir.display()))?;

    let dll_path = stage_dir.join(format!("{prefix}_rt.dll"));
    let lib_path = stage_dir.join(format!("{prefix}_rt.lib"));
    let map_path = stage_dir.join(format!("{prefix}_rt.map"));
    if copy_if_different(&source_dll, &dll_path)? {
        let _ = writeln!(log, "staged {}", dll_path.display());
    }
    if copy_if_different(&source_lib, &lib_path)? {
        let _ = writeln!(log, "staged {}", lib_path.display());
    }
    let map_text = fs::read_to_string(&source_map)
        .map_err(|error| format!("could not read {}: {error}", source_map.display()))?;
    let (sanitized, changed) = sanitize_map_text(&map_text);
    let current_map = fs::read_to_string(&map_path).unwrap_or_default();
    if current_map != sanitized {
        SystemHostFs
            .atomic_write(&map_path, sanitized.as_bytes())
            .map_err(|error| format!("could not write {}: {error}", map_path.display()))?;
        if changed {
            let _ = writeln!(
                log,
                "sanitized {} build paths in {}",
                map_text.len().saturating_sub(sanitized.len()),
                map_path.display()
            );
        }
    }
    verify_file(&dll_path, &entry.dll_sha256, None, "staged runtime DLL")?;
    verify_file(
        &lib_path,
        &entry.import_lib_sha256,
        None,
        "staged runtime import library",
    )?;

    let lib_bytes = fs::read(&lib_path)
        .map_err(|error| format!("could not read {}: {error}", lib_path.display()))?;
    let exports = import_library_exports(&lib_bytes)?;
    let required = required_runtime_exports(prefix);
    let missing_exports: Vec<String> = required
        .iter()
        .filter(|name| !exports.iter().any(|export| export == *name))
        .cloned()
        .collect();
    let dll_metadata = fs::metadata(&dll_path)
        .map_err(|error| format!("could not inspect {}: {error}", dll_path.display()))?;
    let dll_sha256 = sha256_file(&dll_path)?;
    let lib_sha256 = sha256_file(&lib_path)?;
    let map_sha256 = sha256_file(&map_path)?;
    pe_is_x64(&dll_path, "runtime DLL")?;
    Ok(PreparedRuntime {
        dll_path,
        dll_size: dll_metadata.len(),
        dll_sha256,
        lib_path,
        lib_sha256,
        map_path,
        map_sha256,
        exports,
        missing_exports,
        abi_version: manifest.windows_runtime.abi_version,
    })
}

/// Stage the title runtime surface under `work/native-windows/stage/runtime`.
pub fn prepare_runtime(
    paths: &WindowsSetupPaths,
    manifest: &WindowsPackageManifest,
    game: GameKind,
    log: &mut dyn Write,
) -> Result<PreparedRuntime, String> {
    let stage = paths.work().join(WINDOWS_STAGE_REL).join("runtime");
    stage_runtime(paths, manifest, game, &stage, log)
}

/// The native Windows Setup engine for one install.
pub struct NativeWindowsSetup<'a> {
    pub runner: &'a dyn CommandRunner,
    pub paths: WindowsSetupPaths,
    pub package: WindowsPackageManifest,
    pub game: GameKind,
    pub jobs: u32,
    /// Resolution reason for [`Self::jobs`], set by the orchestrator. Empty lets the engine
    /// resolve the plan from `jobs`.
    pub jobs_reason: String,
}

impl NativeWindowsSetup<'_> {
    fn inputs(&self) -> Result<WindowsPackageInputs, String> {
        package_inputs(&self.package, self.game)
    }

    fn job_plan(&self) -> CompileJobPlan {
        if self.jobs > 0 {
            let jobs = self.jobs.clamp(1, MAX_COMPILE_JOBS);
            let reason = if self.jobs_reason.is_empty() {
                if jobs == self.jobs {
                    format!("explicit launcher job count {}", self.jobs)
                } else {
                    format!(
                        "explicit launcher job count {}, clamped to {jobs}",
                        self.jobs
                    )
                }
            } else {
                self.jobs_reason.clone()
            };
            CompileJobPlan {
                jobs,
                reason,
                effective_cpus: host_effective_cpus(),
                memory_budget_bytes: COMPILE_MEMORY_BUDGET_CAP_BYTES,
            }
        } else {
            resolve_host_compile_jobs(0, None)
        }
    }

    fn effective_jobs(&self) -> u32 {
        self.job_plan().jobs
    }

    fn run(
        &self,
        command: &AdapterCommand,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<(), String> {
        let _ = writeln!(log, "$ {}", command.display_line());
        let output = self
            .runner
            .run_cancellable(command, cancel, log)
            .map_err(|error| format!("could not run {}: {error}", command.program.display()))?;
        if output.status != 0 {
            let detail = if output.stderr.trim().is_empty() {
                output.stdout.trim().to_string()
            } else {
                output.stderr.trim().to_string()
            };
            let tail: String = detail
                .lines()
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "{} exited with status {}; {}",
                command.program.display(),
                output.status,
                if tail.is_empty() {
                    "no output".into()
                } else {
                    tail
                }
            ));
        }
        Ok(())
    }

    /// Windows Setup prerequisite checks invoked by the orchestrator: provision and verify the
    /// managed tools, then prove the runtime surface the link needs.
    pub fn doctor(&self, cancel: &CancelToken, log: &mut dyn Write) -> Result<String, String> {
        let inputs = self.inputs()?;
        let job_plan = self.job_plan();
        let _ = writeln!(
            log,
            "-- jobs: compile={} ({})",
            job_plan.jobs, job_plan.reason
        );
        // The runtime surface is the cheapest fact to read and the one that decides whether a
        // link can ever succeed. Read it before the payload extraction so a defective package
        // fails immediately instead of after a long install.
        let runtime = prepare_runtime(&self.paths, &self.package, self.game, log)?;
        if !runtime.missing_exports.is_empty() {
            let _ = writeln!(
                log,
                "doctor warning: {} exposes {} exported symbol(s) but the lifted code needs {}; missing: {}. The link step cannot succeed until the runtime DLL is rebuilt with the full C ABI (packaging defect, not an install problem)",
                runtime.lib_path.display(),
                runtime.exports.len(),
                runtime.exports.len() + runtime.missing_exports.len(),
                runtime.missing_exports.join(", ")
            );
        }
        let app = provision_python(&self.paths, &inputs.python, cancel, log)?;
        if let Err(error) = self.stage_patch_tool(&app, log) {
            let _ = writeln!(
                log,
                "doctor warning: the ExeFS patch tool was not staged ({error}); Original installs still work, but a translation cannot be applied"
            );
        }
        // Sync the package-owned payload files after the managed Python tree is current. A new
        // payload replaces `app` and removes staged sites, tools and game config; restaging them
        // here keeps the later lift identity and the resumed steps read from the same input set.
        self.stage_sites(&app, log)?;
        if let Err(error) = self.stage_game_config(&app) {
            let _ = writeln!(
                log,
                "doctor warning: the game config was not staged ({error})"
            );
        }
        if let Err(error) = self.stage_shader_tools(&app, log) {
            let _ = writeln!(
                log,
                "doctor warning: the shader tools were not staged ({error})"
            );
        }
        if let Err(error) = self.stage_pbr_tools(&app, log) {
            let _ = writeln!(
                log,
                "doctor warning: the optional PBR workbench tools were not staged ({error})"
            );
        }
        let python = app.join("tools").join("python").join("python.exe");
        pe_is_x64(&python, "managed Python")?;
        let zig = provision_zig(&self.paths, &inputs.zig, cancel, log)?;
        pe_is_x64(&zig, "Zig")?;
        let probe = AdapterCommand {
            program: python.clone(),
            args: vec![
                "-c".into(),
                "import capstone, lz4.block, zstandard, nxrecomp, PIL, numpy".into(),
            ],
            cwd: app.clone(),
            env: vec![
                ("PYTHONNOUSERSITE".into(), "1".into()),
                ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
                ("PYTHONHOME".into(), String::new()),
                ("PYTHONPATH".into(), String::new()),
            ],
        };
        self.run(&probe, cancel, log)?;
        let version = AdapterCommand {
            program: zig.clone(),
            args: vec!["version".into()],
            cwd: self.paths.work(),
            env: Vec::new(),
        };
        let _ = writeln!(log, "$ {}", version.display_line());
        let output = self
            .runner
            .run_cancellable(&version, cancel, log)
            .map_err(|error| format!("could not run {} version: {error}", zig.display()))?;
        if output.status != 0 {
            return Err(format!(
                "{} version exited with status {}; the pinned Zig toolchain is not runnable",
                zig.display(),
                output.status
            ));
        }
        let reported = output.stdout.trim().to_string();
        if !reported.starts_with(&inputs.zig.version) {
            return Err(format!(
                "{} reports version {reported}, the package pins {}",
                zig.display(),
                inputs.zig.version
            ));
        }
        Ok(format!(
            "managed Python {}, Zig {reported}, {} runtime surface ({} exports){}",
            inputs.python.version,
            title_prefix(self.game),
            runtime.exports.len(),
            if runtime.missing_exports.is_empty() {
                " is ready".to_string()
            } else {
                format!(
                    " is incomplete: {} required export(s) are missing ({})",
                    runtime.missing_exports.len(),
                    runtime.missing_exports.join(", ")
                )
            }
        ))
    }

    /// Resolve and validate the player's dump for this title, then expose it at the install root.
    pub fn ingest(
        &self,
        input: &GameInput,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<String, String> {
        if cancel.is_cancelled() {
            return Err("interrupted before the ingest".into());
        }
        match self.game {
            GameKind::Xc3 => {
                let report = crate::setup::xb3::xb3_ingest(&self.paths.install_root, input)?;
                let _ = writeln!(
                    log,
                    "XB3 ingest: {} -> {}, {} -> {}",
                    report.exefs_source.display(),
                    self.paths.install_root.join("exefs").display(),
                    report.romfs_source.display(),
                    self.paths.install_root.join("romfs").display()
                );
                Ok("XB3 ExeFS and bf3.ard RomFS are exposed at the install root".into())
            }
            GameKind::Xc1 => {
                let report = crate::setup::xb1::xb1_ingest(&self.paths.install_root, input)?;
                let _ = writeln!(
                    log,
                    "XB1 DE ingest: {} -> {}, {} -> {}",
                    report.exefs_source.display(),
                    self.paths.install_root.join("exefs").display(),
                    report.romfs_source.display(),
                    self.paths.install_root.join("romfs").display()
                );
                Ok(
                    "XB1 DE program ExeFS and program-0 RomFS are exposed at the install root"
                        .into(),
                )
            }
            GameKind::Xcx => {
                let report = crate::setup::xcx::xcx_ingest(&self.paths.install_root, input)?;
                let _ = writeln!(
                    log,
                    "XBX ingest: {} -> {}, {} -> {}",
                    report.exefs_source.display(),
                    self.paths.install_root.join("exefs").display(),
                    report.romfs_source.display(),
                    self.paths.install_root.join("romfs").display()
                );
                Ok("XBX ExeFS and sts.ard RomFS are exposed at the install root".into())
            }
            GameKind::Xc2 => self.ingest_xb2(input, log),
        }
    }

    fn ingest_xb2(&self, input: &GameInput, log: &mut dyn Write) -> Result<String, String> {
        let profile = self.game.profile();
        let archive = profile
            .romfs_archive
            .ok_or_else(|| "the XB2 profile has no RomFS archive name".to_string())?;
        let explicit = match input {
            GameInput::Exefs { exefs, romfs } => vec![(exefs.clone(), romfs.clone())],
            GameInput::Dump(root) => ingest_layout_pairs(root),
            GameInput::Nup(path) => {
                return Err(format!(
                    "{} is a .nup archive; extract it with the launcher's .nup import first (XB2 Setup reads the extracted exefs and romfs, never the archive)",
                    path.display()
                ))
            }
        };
        let (exefs_source, romfs_source) = match resolve_ingest_pairs(&explicit, archive)? {
            Some(pair) => pair,
            None => match resolve_ingest_pairs(&ingest_layout_pairs(&self.paths.install_root), archive)? {
                Some(pair) => pair,
                None => {
                    return Err(format!(
                        "no XB2 ExeFS main module was found beside {archive}; select the extracted base ExeFS and RomFS folders"
                    ))
                }
            },
        };
        validate_modules(&exefs_source, profile, "XB2")?;
        if !romfs_source.join(archive).is_file() {
            return Err(format!(
                "{} has no {archive}; the XB2 RomFS archive is required",
                romfs_source.display()
            ));
        }
        let created = link_install_view(
            &self.paths.install_root,
            &exefs_source,
            &romfs_source,
            profile,
            archive,
        )?;
        validate_modules(&self.paths.install_root.join("exefs"), profile, "XB2")?;
        if !self
            .paths
            .install_root
            .join("romfs")
            .join(archive)
            .is_file()
        {
            return Err(format!(
                "{}/romfs does not expose {archive} after the link",
                self.paths.install_root.display()
            ));
        }
        let _ = writeln!(
            log,
            "XB2 ingest: {} -> {}, {} -> {} (created {})",
            exefs_source.display(),
            self.paths.install_root.join("exefs").display(),
            romfs_source.display(),
            self.paths.install_root.join("romfs").display(),
            if created.is_empty() {
                "nothing, the view was current".into()
            } else {
                created.join(", ")
            }
        );
        let candidates = xb2_dlc_candidates(
            &self.paths.install_root,
            Some(input),
            &[&exefs_source, &romfs_source],
        );
        let dlc = link_xb2_dlc(&self.paths.install_root, &candidates)?;
        match &dlc.source {
            Some(source) => {
                let _ = writeln!(
                    log,
                    "XB2 DLC: linked {} add-on(s) from {} -> {} (reused {})",
                    dlc.linked.len(),
                    source.display(),
                    dlc.destination.display(),
                    dlc.reused.len()
                );
            }
            None => {
                let _ = writeln!(
                    log,
                    "XB2 DLC: none in the dump (the game runs without add-on content)"
                );
            }
        }
        Ok("XB2 ExeFS and bf2.ard RomFS are exposed at the install root".into())
    }

    /// Apply the maintained XBX bounded-discovery correction to the installed lifter before the
    /// lift imports it. Other titles leave the managed payload untouched.
    fn stage_lifter_correction(
        &self,
        app: &Path,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<(), String> {
        if self.game != GameKind::Xcx {
            return Ok(());
        }
        // A package without `program.py` is left for the lift driver to report as missing; the
        // correction only rewrites an installed lifter that exists.
        let Some(package) = installed_nxrecomp_package(app) else {
            return Ok(());
        };
        let program = package.join("program.py");
        let current = crate::setup::native_artifacts::sha256_of_file(&program);
        let Some(expected) = xcx_lifter_expected_result(&current) else {
            return Err(format!(
                "the installed XBX lifter {} has sha256 {current}, which is neither a pinned base nor a maintained corrected result; the XBX bounded-discovery correction cannot be applied",
                program.display()
            ));
        };
        if current.eq_ignore_ascii_case(expected) {
            let _ = writeln!(
                log,
                "-- XBX lifter: bounded-discovery correction already present in {} ({current})",
                program.display()
            );
            return Ok(());
        }
        let native = self
            .paths
            .package_root
            .join("share")
            .join("runtime-native")
            .join("targets")
            .join("xcxns2")
            .join("native");
        let script = native.join("patch_nxrecomp.py");
        let applier = self
            .paths
            .package_root
            .join("share")
            .join("runtime-native")
            .join("targets")
            .join("xc2ns2")
            .join("native")
            .join("apply_upstream_patch.py");
        let diffs = [
            native
                .join("patches")
                .join("nxrecomp-bounded-discovery.diff"),
            native
                .join("patches")
                .join("nxrecomp-bounded-discovery-shared.diff"),
        ];
        if !script.is_file() {
            return Err(format!(
                "the package has no XBX lifter correction script at {}; the uncorrected lifter cannot produce a bounded XBX lift",
                script.display()
            ));
        }
        if !applier.is_file() {
            return Err(format!(
                "the package has no shared unified-diff applier at {}; the XBX lifter correction cannot run",
                applier.display()
            ));
        }
        for diff in &diffs {
            if !diff.is_file() {
                return Err(format!(
                    "the package has no pinned XBX lifter diff at {}; the installed lifter cannot be corrected",
                    diff.display()
                ));
            }
        }
        let python = app.join("tools").join("python").join("python.exe");
        let command = AdapterCommand {
            program: python,
            args: vec![
                script.to_string_lossy().into_owned(),
                "--apply".into(),
                "--package".into(),
                package.to_string_lossy().into_owned(),
            ],
            cwd: app.to_path_buf(),
            env: vec![
                ("PYTHONNOUSERSITE".into(), "1".into()),
                ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
                ("PYTHONHOME".into(), String::new()),
                ("PYTHONPATH".into(), String::new()),
            ],
        };
        let _ = writeln!(
            log,
            "-- XBX lifter: applying the bounded-discovery correction to {} ({current} -> {expected}); existing uncorrected lift records are not reused",
            program.display()
        );
        self.run(&command, cancel, log)?;
        let after = crate::setup::native_artifacts::sha256_of_file(&program);
        if !after.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "the XBX lifter correction produced sha256 {after} for {}, expected {expected}; the lift is refused",
                program.display()
            ));
        }
        let _ = writeln!(
            log,
            "-- XBX lifter: corrected {} is now {after}",
            program.display()
        );
        Ok(())
    }

    /// Drop a stale copied Python import cache before the lift driver reuses it.
    ///
    /// The lift driver links the payload package into `work/native-windows/python-import` when the
    /// platform permits directory links, and copies it otherwise. A copied tree is reused while
    /// the source paths stay the same, so a corrected or updated package at the same path would
    /// otherwise keep importing the older program from that copy. Symlinked entries follow the
    /// current payload and are left alone; an ordinary copied `nxrecomp` or `games` directory is
    /// compared with the staged payload and removed only when its bytes differ.
    fn refresh_python_import_cache(&self, app: &Path, log: &mut dyn Write) -> Result<(), String> {
        let root = self
            .paths
            .install_root
            .join(WINDOWS_WORK_REL)
            .join("python-import");
        if !root.is_dir() {
            return Ok(());
        }
        let site_packages = app
            .join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages");
        for name in ["nxrecomp", "games"] {
            let source = site_packages.join(name);
            let imported = root.join(name);
            if !source.is_dir() || !imported.is_dir() {
                continue;
            }
            let metadata = fs::symlink_metadata(&imported)
                .map_err(|error| format!("could not inspect {}: {error}", imported.display()))?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if tree_digest(&imported)? != tree_digest(&source)? {
                let _ = writeln!(
                    log,
                    "lift: removing stale copied Python import cache {} before the lift",
                    imported.display()
                );
                fs::remove_dir_all(&imported).map_err(|error| {
                    format!(
                        "could not remove stale Python import cache {}: {error}",
                        imported.display()
                    )
                })?;
            }
        }
        Ok(())
    }

    /// Stage the title config and site lists, write the lift driver and run it.
    pub fn lift(&self, cancel: &CancelToken, log: &mut dyn Write) -> Result<String, String> {
        let inputs = self.inputs()?;
        let app = provision_python(&self.paths, &inputs.python, cancel, log)?;
        self.stage_lifter_correction(&app, cancel, log)?;
        // The translation step already ran the script when a translation was selected; an
        // Original install never needs it. A package without the tool is a warning here, not a
        // reason to refuse a lift that does not consume it.
        if let Err(error) = self.stage_patch_tool(&app, log) {
            let _ = writeln!(log, "lift warning: {error}");
        }
        self.stage_embedded_exefs(&app, cancel, log)?;
        self.stage_game_config(&app)?;
        let sites = self.stage_sites(&app, log)?;
        self.refresh_python_import_cache(&app, log)?;
        let driver = app.join("tools").join("windows_lift.py");
        write_if_different(&driver, LIFT_DRIVER_SOURCE.as_bytes())?;
        let profile = self.game.profile();
        let exefs =
            crate::setup::exefs_input::resolve_with(&self.paths.install_root, profile.modules)?
                .path;
        let python = app.join("tools").join("python").join("python.exe");
        let command = AdapterCommand {
            program: python,
            args: vec![
                driver.to_string_lossy().into_owned(),
                "--install".into(),
                self.paths.install_root.to_string_lossy().into_owned(),
                "--exefs".into(),
                exefs.to_string_lossy().into_owned(),
                "--sites".into(),
                sites.to_string_lossy().into_owned(),
                "--game".into(),
                manifest_game(self.game).into(),
                "--jobs".into(),
                self.effective_jobs().to_string(),
            ],
            cwd: app.clone(),
            env: vec![
                ("PYTHONNOUSERSITE".into(), "1".into()),
                ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
                ("PYTHONHOME".into(), String::new()),
                ("PYTHONPATH".into(), String::new()),
                ("NXRT_LIFT_JOBS".into(), self.effective_jobs().to_string()),
            ],
        };
        self.run(&command, cancel, log)?;
        let lift_root = self.paths.install_root.join("build").join("lift");
        let mut missing = Vec::new();
        for module in profile.modules {
            if !lift_root
                .join(module)
                .join(format!("module_{module}.cpp"))
                .is_file()
            {
                missing.push(*module);
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "the lift driver finished but build/lift is missing {}; the lift is incomplete",
                missing.join(", ")
            ));
        }
        let recorded = windows_lift_inputs_hash(&app, &exefs, &sites, self.game);
        update_shared_manifest(&self.paths.install_root, |object| {
            object.insert(
                "lift".into(),
                serde_json::to_value(&recorded).map_err(|error| error.to_string())?,
            );
            Ok(())
        })?;
        write_json(
            &self.paths.state().join("lift.json"),
            &serde_json::to_value(&recorded).map_err(|error| error.to_string())?,
        )?;
        Ok(format!(
            "lifted {} modules from {} ({})",
            profile.modules.len(),
            exefs.display(),
            crate::setup::exefs_input::resolve_with(&self.paths.install_root, profile.modules)?
                .kind
                .label()
        ))
    }

    /// Stage the upstream ExeFS patch tool into the managed app tree.
    ///
    /// `launcher-unburger` and the upstream engine both expect `<payload_root>/tools/mods/
    /// exefs_patch.py`; for this target the app tree is the payload root. A package without the
    /// tool leaves Original installs working and reports the missing script when a translation
    /// actually needs it.
    fn stage_patch_tool(&self, app: &Path, log: &mut dyn Write) -> Result<PathBuf, String> {
        let target = app.join("tools").join("mods").join("exefs_patch.py");
        let mut candidates = vec![
            self.paths
                .package_root
                .join("share")
                .join("runtime-native")
                .join("vendor")
                .join("xc2")
                .join("setup")
                .join("exefs_patch.py"),
            self.paths
                .package_root
                .join("share")
                .join("runtime-native")
                .join("tools")
                .join("mods")
                .join("exefs_patch.py"),
            self.paths
                .package_root
                .join("tools")
                .join("mods")
                .join("exefs_patch.py"),
        ];
        candidates.dedup();
        let Some(source) = candidates.into_iter().find(|candidate| candidate.is_file()) else {
            if target.is_file() {
                return Ok(target);
            }
            return Err(format!(
                "the package has no ExeFS patch tool under {}/share/runtime-native/vendor/xc2/setup or {}/tools/mods",
                self.paths.package_root.display(),
                self.paths.package_root.display()
            ));
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        let changed = copy_if_different(&source, &target)?;
        if changed {
            let _ = writeln!(
                log,
                "staged the ExeFS patch tool from {} to {}",
                source.display(),
                target.display()
            );
        }
        Ok(target)
    }

    /// Apply the ExeFS patches a provider staged for XB1 or XBX before the lift reads the tree.
    ///
    /// These two titles' providers install `mods/UNBURGER` but leave the patch application to
    /// the lift step; XB2 and XB3 providers run the patcher themselves. An Original install (or a
    /// disabled UNBURGER) gets a vanilla staging copy with `active: false`, so a stale patched
    /// tree from an earlier install is never lifted by accident.
    fn stage_embedded_exefs(
        &self,
        app: &Path,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<(), String> {
        if !matches!(self.game, GameKind::Xc1 | GameKind::Xcx) {
            return Ok(());
        }
        let python = app.join("tools").join("python").join("python.exe");
        let (ini, patched, patch_present, staging) = match self.game {
            GameKind::Xc1 => {
                if let Some(path) =
                    crate::setup::xb1::ensure_xb1_nxrt_ini(&self.paths.install_root)?
                {
                    let _ = writeln!(log, "XB1 lift: wrote {}", path.display());
                }
                let paths = crate::setup::xb1::Xb1Paths::new(&self.paths.install_root);
                let present = crate::setup::xb1::xb1_patch_present(&paths.mods);
                (
                    paths.ini.clone(),
                    paths.patched_exefs.clone(),
                    present,
                    crate::setup::xb1::xb1_staging_command(&python, app, &self.paths.install_root),
                )
            }
            _ => {
                if let Some(path) =
                    crate::setup::xcx::ensure_xcx_nxrt_ini(&self.paths.install_root)?
                {
                    let _ = writeln!(log, "XBX lift: wrote {}", path.display());
                }
                let paths = crate::setup::xcx::XcxPaths::new(&self.paths.install_root);
                let present = crate::setup::xcx::xcx_patch_present(&paths.mods);
                (
                    paths.ini.clone(),
                    paths.patched_exefs.clone(),
                    present,
                    crate::setup::xcx::xcx_staging_command(&python, app, &self.paths.install_root),
                )
            }
        };
        let translation_enabled = crate::mods::state::read_mods_state(&ini).enabled("UNBURGER");
        if patch_present && translation_enabled {
            let command = staging.ok_or_else(|| {
                format!(
                    "ExeFS patches are staged under {} but {} has no tools/mods/exefs_patch.py; the staged translation cannot be applied",
                    self.paths.install_root.join("mods").display(),
                    app.display()
                )
            })?;
            let _ = writeln!(
                log,
                "{} lift: applying the staged ExeFS patches to {}",
                self.game.profile().label,
                patched.display()
            );
            self.run(&command, cancel, log)?;
            let active = fs::read_to_string(patched.join("m3_state.json"))
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.get("active").and_then(Value::as_bool))
                .unwrap_or(false);
            if !active {
                return Err(format!(
                    "ExeFS patches are staged under mods/ but none matched this ExeFS build; {} lift will not link vanilla bytes silently",
                    self.game.profile().label
                ));
            }
        } else {
            match self.game {
                GameKind::Xc1 => {
                    crate::setup::xb1::stage_xb1_vanilla_exefs(&self.paths.install_root)?
                }
                _ => crate::setup::xcx::stage_xcx_vanilla_exefs(&self.paths.install_root)?,
            }
            let _ = writeln!(
                log,
                "{} lift: {} the vanilla modules to {}",
                self.game.profile().label,
                if patch_present {
                    "UNBURGER is installed but disabled; copied"
                } else {
                    "no ExeFS patch is staged; copied"
                },
                patched.display()
            );
        }
        Ok(())
    }

    fn stage_game_config(&self, app: &Path) -> Result<PathBuf, String> {
        let game_dir = title_game_dir(self.game);
        let target = app
            .join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("games")
            .join(game_dir)
            .join("config.py");
        let source = self
            .paths
            .package_root
            .join("share")
            .join("runtime-native")
            .join("targets")
            .join(title_target_dir(self.game))
            .join("native")
            .join("games")
            .join(game_dir)
            .join("config.py");
        if source.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
            }
            copy_if_different(&source, &target)?;
            return Ok(target);
        }
        if target.is_file() {
            return Ok(target);
        }
        Err(format!(
            "missing game configuration for {game_dir}: neither the managed Python payload nor the package contains it (expected at {})",
            source.display()
        ))
    }

    fn stage_sites(&self, app: &Path, log: &mut dyn Write) -> Result<PathBuf, String> {
        let sites = self.paths.sites();
        let mut candidates = package_site_candidates(&self.paths.package_root, self.game);
        candidates.push(app.join("engine").join("xc2").join("sites"));
        candidates.push(app.join(title_prefix(self.game)).join("sites"));
        candidates.dedup();
        let source = candidates
            .into_iter()
            .find(|candidate| candidate.join("sites-main.txt").is_file());
        let Some(source) = source else {
            if sites.join("sites-main.txt").is_file() {
                let _ = writeln!(
                    log,
                    "the package carries no site lists; keeping the installed site lists at {}",
                    sites.display()
                );
                return Ok(sites);
            }
            return Err(format!(
                "missing sites-main.txt for {}: checked share/runtime-native/targets/{}/native/sites, share/runtime-native/{}/sites, xc2/sites and the managed Python payload. Use a package containing the required site list",
                self.game.profile().label,
                title_target_dir(self.game),
                title_prefix(self.game)
            ));
        };
        fs::create_dir_all(&sites)
            .map_err(|error| format!("could not create {}: {error}", sites.display()))?;
        let mut desired = BTreeSet::new();
        let same_directory = source == sites;
        for entry in fs::read_dir(&source)
            .map_err(|error| format!("could not list {}: {error}", source.display()))?
        {
            let entry =
                entry.map_err(|error| format!("could not list {}: {error}", source.display()))?;
            let path = entry.path();
            if path.is_file() {
                let name = entry.file_name();
                desired.insert(name.clone());
                if !same_directory {
                    copy_if_different(&path, &sites.join(&name))?;
                }
            }
        }
        if !same_directory {
            let mut stale = Vec::new();
            for entry in fs::read_dir(&sites)
                .map_err(|error| format!("could not list {}: {error}", sites.display()))?
            {
                let entry = entry
                    .map_err(|error| format!("could not list {}: {error}", sites.display()))?;
                let path = entry.path();
                if path.is_file() && !desired.contains(&entry.file_name()) {
                    fs::remove_file(&path).map_err(|error| {
                        format!("could not remove stale {}: {error}", path.display())
                    })?;
                    stale.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            if !stale.is_empty() {
                stale.sort();
                let _ = writeln!(
                    log,
                    "removed {} stale site list file(s) from {}: {}",
                    stale.len(),
                    sites.display(),
                    stale.join(", ")
                );
            }
        }
        let _ = writeln!(
            log,
            "staged site lists from {} into {}",
            source.display(),
            sites.display()
        );
        Ok(sites)
    }

    /// Compile and link the boot executable, then record its identity.
    pub fn link(
        &self,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<WindowsLinkOutcome, String> {
        self.link_with_progress(cancel, log, None)
    }

    /// Compile and link with live `@progress link` lines sent to `progress`.
    pub fn link_with_progress(
        &self,
        cancel: &CancelToken,
        log: &mut dyn Write,
        progress: Option<&mut dyn FnMut(&str)>,
    ) -> Result<WindowsLinkOutcome, String> {
        let mut noop = |_line: &str| {};
        let sink: &mut dyn FnMut(&str) = match progress {
            Some(callback) => callback,
            None => &mut noop,
        };
        self.link_staged(cancel, log, sink)
    }

    fn link_staged(
        &self,
        cancel: &CancelToken,
        log: &mut dyn Write,
        progress: &mut dyn FnMut(&str),
    ) -> Result<WindowsLinkOutcome, String> {
        if cancel.is_cancelled() {
            return Err("interrupted before the native Windows link".into());
        }
        let inputs = self.inputs()?;
        let job_plan = self.job_plan();
        let _ = writeln!(
            log,
            "-- jobs: compile={} ({})",
            job_plan.jobs, job_plan.reason
        );
        let app = provision_python(&self.paths, &inputs.python, cancel, log)?;
        let zig = provision_zig(&self.paths, &inputs.zig, cancel, log)?;
        if cancel.is_cancelled() {
            return Err("interrupted before the native Windows link".into());
        }
        let profile = self.game.profile();
        let lift = read_lift(&self.paths.install_root)?;
        let exefs =
            crate::setup::exefs_input::resolve_with(&self.paths.install_root, profile.modules)?
                .path;
        let sites = self.paths.sites();
        let current_lift = windows_lift_inputs_hash(&app, &exefs, &sites, self.game);
        if current_lift != lift {
            return Err("the recorded lift does not match the current ExeFS, sites or lifter inputs; run the lift step again before linking".into());
        }
        let runtime_root = self.paths.package_root.join("share").join("runtime-native");
        let recomp_include = runtime_root.join("recomp").join("include");
        let nxrt_include = runtime_root.join("include");
        if !recomp_include.join("nxrecomp").join("ctx.h").is_file() {
            return Err(format!(
                "{} has no nxrecomp/ctx.h; the package runtime sources are incomplete",
                recomp_include.display()
            ));
        }
        let lift_root = self.paths.install_root.join("build").join("lift");
        let sources = collect_lift_sources(&lift_root, profile.modules)?;
        if sources.is_empty() {
            return Err(format!(
                "{} has no lifted C++ sources; run the lift step first",
                lift_root.display()
            ));
        }
        let stage = StageDir::new(unique_stage_dir(&self.paths)?);
        let runtime_stage_dir = stage.path().join("runtime");
        let runtime = stage_runtime(
            &self.paths,
            &self.package,
            self.game,
            &runtime_stage_dir,
            log,
        )?;
        if !runtime.missing_exports.is_empty() {
            return Err(format!(
                "the runtime import library {} exposes {} exported symbol(s) and is missing {} required by the lifted code ({}); the runtime DLL must be rebuilt with the full C ABI before a boot executable can link. This is a packaging defect, not an install problem",
                runtime.lib_path.display(),
                runtime.exports.len(),
                runtime.missing_exports.len(),
                runtime.missing_exports.join(", ")
            ));
        }
        let stub = self.write_stub(&app)?;
        let mut cache = FileHashCache::default();
        let (_, stub_sha) = cache
            .hash_file(&stub)
            .map_err(|error| format!("could not hash {}: {error}", stub.display()))?;
        let compiler = compiler_identity(&zig, &inputs.zig.version, &mut cache)?;
        let abi = abi_section(&runtime_root)?;
        let legacy_adoption = legacy_adoption_eligible(
            &self.paths.install_root,
            self.game,
            &lift,
            &stub_sha,
            &runtime.lib_sha256,
            &abi,
        );
        let objects = self.compile_sources(
            &zig,
            &sources,
            &recomp_include,
            &nxrt_include,
            &compiler,
            job_plan.jobs,
            legacy_adoption,
            cancel,
            log,
            progress,
        )?;
        let flags = compile_flags();
        let defines = compile_defines();
        let base_include_roots = canonical_base_include_roots();
        let link_input = LinkHashInput {
            schema: "native-windows-link-v2".into(),
            game: manifest_game(self.game).into(),
            target: COMPILE_TARGET.into(),
            cpu: WINDOWS_CPU_VARIANT.into(),
            compiler: compiler.clone(),
            flags: flags.clone(),
            defines: defines.clone(),
            include_roots: base_include_roots.clone(),
            objects: objects
                .iter()
                .map(|object| LinkObjectIdentity {
                    module: object.module.clone(),
                    stem: object.stem.clone(),
                    identity_key: object.identity_key.clone(),
                    object_sha256: object.object_sha256.clone(),
                    object_size: object.object_size,
                })
                .collect(),
            stub_sha256: stub_sha.clone(),
            runtime_dll_sha256: runtime.dll_sha256.clone(),
            runtime_import_lib_sha256: runtime.lib_sha256.clone(),
            abi_sha256: abi.sha256.clone(),
            abi_version: abi.version,
            k_abi_version: abi.k_abi_version,
            runtime_abi_version: runtime.abi_version,
            lift_tool: lift.tool.clone(),
            lift_modules: lift.modules.clone(),
        };
        let link_hash = link_hash_v2(&link_input);
        let executable_link = executable_link_hash(&link_input);
        let executable = self.paths.executable(self.game);
        let staged_exe = stage.path().join(format!("{}.exe", profile.executable));
        let reusable_artifact = if legacy_adoption {
            None
        } else {
            reusable_executable_artifact(
                &self.paths.install_root,
                self.game,
                &executable_link,
                &link_input,
                &objects,
            )
        };
        let (relinked, artifact) = if let Some((artifact, reason)) = reusable_artifact {
            let _ = writeln!(log, "reusing {}: {reason}", executable.display());
            (false, artifact)
        } else {
            let rsp = self.paths.work().join("objects.rsp");
            let mut rsp_text = String::new();
            for object in &objects {
                rsp_text.push('"');
                rsp_text.push_str(&object.object.to_string_lossy());
                rsp_text.push_str("\"\n");
            }
            SystemHostFs
                .atomic_write(&rsp, rsp_text.as_bytes())
                .map_err(|error| format!("could not write {}: {error}", rsp.display()))?;
            let link = AdapterCommand {
                program: zig.clone(),
                args: vec![
                    "c++".into(),
                    "-target".into(),
                    COMPILE_TARGET.into(),
                    "-O1".into(),
                    "-w".into(),
                    "-fno-exceptions".into(),
                    "-fno-rtti".into(),
                    "-Wl,--strip-debug".into(),
                    format!("-Wl,--stack,{WINDOWS_BOOT_STACK}"),
                    format!("-Wl,--subsystem,{WINDOWS_SUBSYSTEM}"),
                    format!("@{}", rsp.to_string_lossy()),
                    stub.to_string_lossy().into_owned(),
                    format!("-I{}", recomp_include.display()),
                    format!("-I{}", nxrt_include.display()),
                    format!("-I{}", stub.parent().unwrap_or(Path::new(".")).display()),
                    runtime.lib_path.to_string_lossy().into_owned(),
                    "-lshell32".into(),
                    "-o".into(),
                    staged_exe.to_string_lossy().into_owned(),
                ],
                cwd: self.paths.work(),
                env: Vec::new(),
            };
            let _ = writeln!(log, "$ {}", link.display_line());
            let output = self
                .runner
                .run_cancellable(&link, cancel, log)
                .map_err(|error| format!("could not run the Zig link: {error}"))?;
            if cancel.is_cancelled() {
                return Err("interrupted while linking the boot executable".into());
            }
            if output.status != 0 {
                let missing = parse_undefined_symbols(&output.stderr);
                let detail = if missing.is_empty() {
                    output
                        .stderr
                        .lines()
                        .rev()
                        .take(12)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    format!(
                        "the lifted code references runtime symbols the import library does not provide: {}",
                        missing.join(", ")
                    )
                };
                return Err(format!(
                    "the boot executable did not link (status {}); {detail}",
                    output.status
                ));
            }
            if !staged_exe.is_file() {
                return Err(format!(
                    "the Zig link reported success but {} is missing",
                    staged_exe.display()
                ));
            }
            let cleared = clear_high_entropy_va(&staged_exe)?;
            if cleared {
                let _ = writeln!(
                    log,
                    "patched {}: cleared HIGH_ENTROPY_VA",
                    staged_exe.display()
                );
            }
            let identity = SystemHostFs
                .pe_identity(&staged_exe)
                .map_err(|error| format!("{} is not a PE image: {error}", staged_exe.display()))?;
            if !identity.is_pe32_plus_x64() {
                return Err(format!("{} is not PE32+ x86-64", staged_exe.display()));
            }
            if identity.high_entropy_va {
                return Err(format!(
                    "{} still sets HIGH_ENTROPY_VA",
                    staged_exe.display()
                ));
            }
            if !matches!(identity.subsystem, 2 | 3) {
                return Err(format!(
                    "{} has subsystem {} ({}); a boot executable must be console or windows",
                    staged_exe.display(),
                    identity.subsystem,
                    identity.subsystem_name()
                ));
            }
            if let Some(import) = forbidden_boot_crt_import(&identity) {
                return Err(format!(
                    "{} imports dynamic CRT {import}",
                    staged_exe.display()
                ));
            }
            let (artifact_size, artifact_sha) = cache
                .hash_file(&staged_exe)
                .map_err(|error| format!("could not hash {}: {error}", staged_exe.display()))?;
            (
                true,
                ArtifactSection {
                    path: format!("{}.exe", profile.executable),
                    format: identity.format.clone(),
                    machine: identity.machine_hex(),
                    subsystem: WINDOWS_SUBSYSTEM.into(),
                    high_entropy_va: false,
                    size: artifact_size,
                    sha256: artifact_sha,
                },
            )
        };
        let artifact_sha = artifact.sha256.clone();
        let package_identity = package_identity(
            &self.paths.package_root,
            &self.package,
            self.game,
            &self.paths.install_root,
        )?;
        let prefix = title_prefix(self.game);
        let manifest = WindowsInstallManifest {
            version: 1,
            target: "native-windows".into(),
            game: manifest_game(self.game).into(),
            lift: LiftSection {
                tool: lift.tool.clone(),
                modules: profile
                    .modules
                    .iter()
                    .filter_map(|module| {
                        lift.modules
                            .get(*module)
                            .map(|hash| ((*module).to_string(), hash.clone()))
                    })
                    .collect(),
            },
            link: link_hash.clone(),
            abi,
            cpu: WINDOWS_CPU_VARIANT.into(),
            stub: stub_sha.clone(),
            closure: link_hash.clone(),
            runtime: RuntimeSection {
                dll: RuntimeDll {
                    path: format!("{prefix}_rt.dll"),
                    size: runtime.dll_size,
                    sha256: runtime.dll_sha256.clone(),
                    machine: "0x8664".into(),
                    format: "PE32+".into(),
                    exports_sha256: sha256_bytes(runtime.exports.join("\n").as_bytes()),
                    build_stamp: None,
                },
                import_lib: RuntimeImportLib {
                    path: format!("runtime/{prefix}_rt.lib"),
                    sha256: runtime.lib_sha256.clone(),
                },
                map: Some(RuntimeMap {
                    path: format!("runtime/{prefix}_rt.map"),
                    sha256: runtime.map_sha256.clone(),
                    sanitized: true,
                }),
                abi_version: runtime.abi_version,
                runtime_dlls: vec![format!("{prefix}_rt.dll")],
                exports: runtime.exports.clone(),
            },
            artifact,
            lift_reused_from: None,
            executable_link: Some(executable_link.clone()),
            package: Some(package_identity),
        };
        let manifest_text = serde_json::to_string_pretty(&manifest)
            .map_err(|error| format!("could not serialize the install manifest: {error}"))?;
        let mut manifest_bytes = manifest_text.into_bytes();
        manifest_bytes.push(b'\n');
        WindowsInstallManifest::parse(&manifest_bytes)?;
        let shared_bytes = updated_shared_manifest_bytes(
            &self.paths.install_root,
            &link_hash,
            &executable_link,
            &manifest.runtime.runtime_dlls,
            &current_lift,
            &manifest,
        )?;
        let staged_native_manifest = stage.path().join("install-manifest.json");
        SystemHostFs
            .atomic_write(&staged_native_manifest, &manifest_bytes)
            .map_err(|error| format!("could not write staged manifest: {error}"))?;
        let staged_link_record = stage.path().join("link-manifest.json");
        SystemHostFs
            .atomic_write(&staged_link_record, &manifest_bytes)
            .map_err(|error| format!("could not write staged link record: {error}"))?;
        let staged_shared_manifest = stage.path().join("shared-install-manifest.json");
        SystemHostFs
            .atomic_write(&staged_shared_manifest, &shared_bytes)
            .map_err(|error| format!("could not write staged shared manifest: {error}"))?;
        if cancel.is_cancelled() {
            return Err("interrupted before publishing the linked generation".into());
        }
        let mut targets = Vec::new();
        if relinked {
            targets.push((staged_exe.clone(), executable.clone()));
        }
        targets.extend([
            (
                runtime.dll_path.clone(),
                self.paths.install_root.join(format!("{prefix}_rt.dll")),
            ),
            (
                runtime.lib_path.clone(),
                self.paths
                    .install_root
                    .join("runtime")
                    .join(format!("{prefix}_rt.lib")),
            ),
            (
                runtime.map_path.clone(),
                self.paths
                    .install_root
                    .join("runtime")
                    .join(format!("{prefix}_rt.map")),
            ),
            (
                staged_shared_manifest,
                self.paths
                    .install_root
                    .join("build")
                    .join("install-manifest.json"),
            ),
            (
                staged_link_record,
                self.paths.install_root.join(WINDOWS_LINK_RECORD_REL),
            ),
            (
                staged_native_manifest,
                self.paths
                    .install_root
                    .join("build")
                    .join("native-windows")
                    .join("install-manifest.json"),
            ),
        ]);
        let backup_dir = stage.path().join("backup");
        let published = publish_generation(&targets, &backup_dir, cancel)?;
        if !link_current(&self.paths.install_root, self.game)
            || !crate::platform::native_windows::native_ready(&self.paths.install_root, self.game)
        {
            let mut reasons = Vec::new();
            if let Ok(manifest) = crate::platform::persistence::read_windows_install_manifest(
                &self.paths.install_root,
            ) {
                if let Err(error) = manifest.verify_on_disk(&self.paths.install_root) {
                    reasons.push(format!("artifact verification: {error}"));
                }
            } else {
                reasons.push("native manifest is unreadable".into());
            }
            if let Some(detail) = package_stale_detail(&self.paths.install_root, self.game) {
                reasons.push(format!("package identity: {detail}"));
            }
            if !lift_complete(&self.paths.install_root, self.game) {
                reasons.push("lift record is not current".into());
            }
            if !link_complete(&self.paths.install_root, self.game) {
                reasons.push("native_ready rejected the published generation".into());
            }
            if !link_current(&self.paths.install_root, self.game) && reasons.is_empty() {
                reasons.push("shared/native manifest agreement failed".into());
            }
            let errors = rollback_published(&published);
            let suffix = if errors.is_empty() {
                "the previous generation was restored".to_string()
            } else {
                format!("rollback failed for: {}", errors.join("; "))
            };
            let reason = if reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", reasons.join("; "))
            };
            return Err(format!(
                "the published native Windows generation did not verify{reason}; {suffix}"
            ));
        }
        // A published executable or runtime DLL must not inherit a finished prepare marker from
        // the previous generation. The launcher signature records both byte identities, so this
        // removes the runtime marker only when the published pair no longer matches it; a
        // relocation that republishes identical bytes leaves the preparation reusable.
        let layout = self::prepare_layout(&self.paths.install_root, self.game);
        let readiness = crate::setup::prepare_signature::readiness_with_layout(
            self.game,
            &self.paths.install_root,
            &self.paths.executable(self.game),
            &layout,
        );
        let stale_pair = matches!(
            readiness,
            crate::setup::prepare_signature::PrepareReadiness::Stale(_)
                | crate::setup::prepare_signature::PrepareReadiness::InvalidState(_)
        );
        if stale_pair {
            match crate::setup::prepare_signature::invalidate(&self.paths.install_root) {
                Ok(true) => {
                    let _ = writeln!(
                        log,
                        "link: removed shader_cache/prepare.state; the shaders step runs prepare for the new executable"
                    );
                }
                Ok(false) => {}
                Err(detail) => return Err(detail),
            }
        }
        Ok(WindowsLinkOutcome {
            executable,
            exports: runtime.exports,
            link: link_hash,
            artifact_sha256: artifact_sha,
        })
    }

    fn write_stub(&self, app: &Path) -> Result<PathBuf, String> {
        let prefix = title_prefix(self.game);
        let order = module_table_order(self.game);
        let mut externs = String::new();
        let mut table = String::new();
        for module in &order {
            externs.push_str(&format!(
                "extern \"C\" {{ extern const NxModule nxmod_{module}; extern const uint32_t nxmod_{module}_abi; }}\n"
            ));
            table.push_str(&format!(
                "    {{\"{module}\", &nxmod_{module}, &nxmod_{module}_abi}},\n"
            ));
        }
        let source = STUB_TEMPLATE
            .replace("@PREFIX@", prefix)
            .replace("@EXTERNS@", &externs)
            .replace("@TABLE@", &table);
        let dir = self.paths.install_root.join(WINDOWS_STUB_REL);
        fs::create_dir_all(&dir)
            .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
        let path = dir.join(format!("{prefix}_stub.cpp"));
        let current = fs::read_to_string(&path).unwrap_or_default();
        if current != source {
            SystemHostFs
                .atomic_write(&path, source.as_bytes())
                .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        }
        let _ = app;
        Ok(path)
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_sources(
        &self,
        zig: &Path,
        sources: &[PathBuf],
        recomp_include: &Path,
        nxrt_include: &Path,
        compiler: &CompilerIdentity,
        jobs: u32,
        legacy_adoption: bool,
        cancel: &CancelToken,
        log: &mut dyn Write,
        progress: &mut dyn FnMut(&str),
    ) -> Result<Vec<CompiledObject>, String> {
        let objects_root = self.paths.install_root.join(WINDOWS_OBJECTS_REL);
        fs::create_dir_all(&objects_root)
            .map_err(|error| format!("could not create {}: {error}", objects_root.display()))?;
        let cwd = self.paths.work();
        fs::create_dir_all(&cwd)
            .map_err(|error| format!("could not create {}: {error}", cwd.display()))?;
        let flags = compile_flags();
        let defines = compile_defines();
        let total = sources.len();
        let mut cache = FileHashCache::default();
        let mut tree_cache: HashMap<Vec<String>, Result<DependencyIdentity, String>> =
            HashMap::new();
        let mut slots: Vec<PlannedCompile> = Vec::with_capacity(total);
        let mut needed = 0_usize;
        let mut adopted = 0_usize;

        for source in sources {
            if cancel.is_cancelled() {
                return Err("interrupted while planning the lifted code compile".into());
            }
            let module = source
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str())
                .ok_or_else(|| format!("invalid lifted source path {}", source.display()))?;
            let stem = source
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| format!("invalid lifted source name {}", source.display()))?;
            let module_dir = objects_root.join(module);
            let object = module_dir.join(format!("{stem}.o"));
            let dep = module_dir.join(format!("{stem}.o.d"));
            let marker = module_dir.join(format!("{stem}.o.{OBJECT_MARKER_SUFFIX}"));
            let include_roots = source_include_roots(recomp_include, nxrt_include, source);
            let source_label = source.to_string_lossy().into_owned();
            let (_, source_sha256) = cache
                .hash_file(source)
                .map_err(|error| format!("lifted source {source_label}: {error}"))?;
            if let Some(reused) = check_reusable_object(
                module,
                stem,
                source,
                &object,
                &marker,
                compiler,
                &flags,
                &defines,
                &include_roots,
                &source_label,
                &source_sha256,
                &mut cache,
            ) {
                slots.push(PlannedCompile::Reuse(reused));
                continue;
            }
            if legacy_adoption && object.is_file() {
                if let Some(adopted_object) = try_adopt_legacy_object(
                    module,
                    stem,
                    source,
                    &object,
                    &marker,
                    compiler,
                    &flags,
                    &defines,
                    &include_roots,
                    &source_label,
                    &source_sha256,
                    &mut cache,
                    &mut tree_cache,
                ) {
                    adopted += 1;
                    slots.push(PlannedCompile::Reuse(adopted_object));
                    continue;
                }
            }
            fs::create_dir_all(&module_dir)
                .map_err(|error| format!("could not create {}: {error}", module_dir.display()))?;
            let sequence = COMPILE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp_object =
                module_dir.join(format!(".{stem}.o.tmp-{}-{}", std::process::id(), sequence));
            let temp_dep = module_dir.join(format!(
                ".{stem}.o.d.tmp-{}-{}",
                std::process::id(),
                sequence
            ));
            slots.push(PlannedCompile::Build(BuildTask {
                module: module.to_string(),
                stem: stem.to_string(),
                source: source.clone(),
                source_label,
                source_sha256,
                include_roots,
                object,
                dep,
                marker,
                temp_object,
                temp_dep,
            }));
            needed += 1;
        }

        let reused_count = total.saturating_sub(needed);
        let mut done = 0_usize;
        for slot in &slots {
            if let PlannedCompile::Reuse(object) = slot {
                done += 1;
                let file_name = object
                    .source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(&object.stem);
                emit_link_progress(
                    log,
                    progress,
                    done,
                    total,
                    &format!("reusing {}/{} ({done}/{total})", object.module, file_name),
                );
            }
        }
        if adopted > 0 {
            let _ = writeln!(
                log,
                "adopted {adopted} legacy object(s) without markers from the previous verified link; their existing content hashes and dependency trees are now recorded in markers"
            );
        }
        let _ = writeln!(
            log,
            "planned {total} lifted source file(s): {reused_count} reused, {needed} to compile with {} job(s)",
            jobs.clamp(1, MAX_COMPILE_JOBS)
        );

        if needed > 0 {
            if cancel.is_cancelled() {
                cleanup_temp_outputs(&slots);
                return Err("interrupted while compiling the lifted code".into());
            }
            let mut commands = Vec::with_capacity(needed);
            let mut labels = Vec::with_capacity(needed);
            for slot in &slots {
                if let PlannedCompile::Build(task) = slot {
                    commands.push(AdapterCommand {
                        program: zig.to_path_buf(),
                        args: compile_argv(
                            &flags,
                            &defines,
                            &task.include_roots,
                            &task.temp_dep,
                            &task.source,
                            &task.temp_object,
                        ),
                        cwd: cwd.clone(),
                        env: Vec::new(),
                    });
                    let file_name = task
                        .source
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&task.stem);
                    labels.push(format!("{}/{}", task.module, file_name));
                }
            }
            let mut batch_log = Vec::new();
            let mut progress_log = Vec::new();
            let mut on_progress = |index: usize, compile_done: usize, _compile_total: usize| {
                let overall_done = reused_count + compile_done;
                let label = labels.get(index).map(String::as_str).unwrap_or("source");
                let line = format!(
                    "@progress link {overall_done} {total} compiling {label} ({overall_done}/{total})"
                );
                let _ = writeln!(progress_log, "{line}");
                progress(&line);
            };
            let batch_result = self.runner.run_batch(
                &commands,
                jobs.clamp(1, MAX_COMPILE_JOBS),
                cancel,
                &mut batch_log,
                &mut on_progress,
            );
            let _ = log.write_all(&progress_log);
            let _ = log.write_all(&batch_log);
            match batch_result {
                Ok(_) => {}
                Err(failure) => {
                    // Publish every verified completed temporary output, including outputs from
                    // units that finished before another unit failed. The failed unit and any
                    // partial or unreadable temporary output are discarded.
                    let mut preserved = 0_usize;
                    let mut build_ordinal = 0_usize;
                    for slot in &slots {
                        if let PlannedCompile::Build(task) = slot {
                            let command_index = build_ordinal;
                            build_ordinal += 1;
                            if failure.index == Some(command_index) {
                                cleanup_task_temp(task);
                                continue;
                            }
                            let had_temp = task.temp_object.is_file() || task.temp_dep.is_file();
                            match publish_build_task(
                                task, &cwd, compiler, &flags, &defines, &mut cache, log, true,
                            ) {
                                Ok(_) => preserved += 1,
                                Err(reason) => {
                                    if had_temp {
                                        let _ = writeln!(
                                            log,
                                            "compile recovery: discarded incomplete temporary output for {}/{} ({reason})",
                                            task.module,
                                            file_stem_label(task)
                                        );
                                    }
                                    cleanup_task_temp(task);
                                }
                            }
                        }
                    }
                    cleanup_temp_outputs(&slots);
                    if preserved > 0 {
                        let _ = writeln!(
                            log,
                            "compile: preserved {preserved} verified object(s) from the failed batch for the next run"
                        );
                    }
                    if failure.interrupted || cancel.is_cancelled() {
                        return Err("interrupted while compiling the lifted code".into());
                    }
                    let label = failure
                        .index
                        .and_then(|index| labels.get(index).cloned())
                        .unwrap_or_else(|| "lifted source".into());
                    let failing_task = failure.index.and_then(|index| {
                        slots
                            .iter()
                            .filter_map(|slot| match slot {
                                PlannedCompile::Build(task) => Some(task),
                                PlannedCompile::Reuse(_) => None,
                            })
                            .nth(index)
                    });
                    let failing_command = failure.index.and_then(|index| commands.get(index));
                    let diagnostics = record_compile_failure(
                        &self.paths.install_root,
                        failing_task,
                        failing_command,
                        &failure,
                        compiler,
                        zig,
                        jobs.clamp(1, MAX_COMPILE_JOBS),
                        &flags,
                        &defines,
                        log,
                    );
                    let mut detail = format!("compiling {label} failed: {}", failure.message);
                    if preserved > 0 {
                        detail.push_str(&format!(
                            "; preserved {preserved} compiled object(s) for the next run"
                        ));
                    }
                    if let Some(path) = diagnostics {
                        detail.push_str(&format!("; diagnostic record {}", path.display()));
                    }
                    return Err(detail);
                }
            }
        }

        let mut results: Vec<Option<CompiledObject>> = (0..total).map(|_| None).collect();
        let mut compiled = 0_usize;
        for (slot_index, slot) in slots.iter().enumerate() {
            match slot {
                PlannedCompile::Reuse(object) => {
                    results[slot_index] = Some(object.clone());
                }
                PlannedCompile::Build(task) => {
                    if cancel.is_cancelled() {
                        cleanup_temp_outputs(&slots);
                        return Err("interrupted while compiling the lifted code".into());
                    }
                    match publish_build_task(
                        task, &cwd, compiler, &flags, &defines, &mut cache, log, false,
                    ) {
                        Ok(object) => {
                            compiled += 1;
                            results[slot_index] = Some(object);
                        }
                        Err(error) => {
                            cleanup_temp_outputs(&slots);
                            return Err(error);
                        }
                    }
                }
            }
        }
        let objects: Vec<CompiledObject> = results
            .into_iter()
            .map(|object| object.expect("every planned source produced an object"))
            .collect();
        prune_stale_objects(&objects_root, &objects)?;
        let _ = fs::remove_file(self.paths.install_root.join(WINDOWS_COMPILE_FAILURE_REL));
        let _ = writeln!(
            log,
            "compiled {compiled} of {total} lifted source file(s) ({reused_count} reused, {} job(s))",
            jobs.clamp(1, MAX_COMPILE_JOBS)
        );
        Ok(objects)
    }

    /// Finish Setup: write the runtime configuration, link the XB2 add-on view when needed, stage
    /// the optional PBR tools and verify the linked executable against its manifest.
    pub fn done(&self, cancel: &CancelToken, log: &mut dyn Write) -> Result<String, String> {
        if cancel.is_cancelled() {
            return Err("interrupted before the final configuration".into());
        }
        if self.game == GameKind::Xc2 {
            // An existing install whose ingest step is skipped still gets the add-on view.
            let root = &self.paths.install_root;
            let candidates = vec![
                root.join("nup_dump").join("dlc"),
                root.join("dump").join("dlc"),
                root.join("dlc"),
            ];
            let outcome = link_xb2_dlc(root, &candidates)?;
            if let Some(source) = &outcome.source {
                let _ = writeln!(
                    log,
                    "XB2 DLC: linked {} add-on(s) from {} -> {} (reused {})",
                    outcome.linked.len(),
                    source.display(),
                    outcome.destination.display(),
                    outcome.reused.len()
                );
            }
        }
        let ini = self.write_nxrt_ini()?;
        let _ = writeln!(log, "wrote {}", ini.display());
        if !link_current(&self.paths.install_root, self.game) {
            return Err(format!(
                "{} is not a verified native Windows artifact; the link must succeed before Setup can finish",
                self.paths.executable(self.game).display()
            ));
        }
        // A resumed install whose shader step is already complete still receives the optional PBR
        // workbench scripts before the final configuration is reported.
        self.stage_pbr_tools(&self.paths.app(), log)?;
        Ok(format!(
            "{} is written and {} verifies against its manifest",
            ini.display(),
            self.paths.executable(self.game).display()
        ))
    }

    /// Write the runtime configuration the boot reads.
    fn write_nxrt_ini(&self) -> Result<PathBuf, String> {
        let path = self.paths.install_root.join("nxrt.ini");
        let previous = fs::read_to_string(&path).unwrap_or_default();
        // Only a fresh XB3 install is seeded from the shared baseline template. Existing files keep
        // their configured values and unrelated entries while the launcher-owned path keys below
        // are updated; a fresh install of another Windows title gets the minimal
        // path/language/mods file.
        let seed = if self.game == GameKind::Xc3 && previous.trim().is_empty() {
            crate::config::writer::baseline_game_ini_text()
        } else {
            previous.clone()
        };
        let mut ini = crate::config::writer::Ini::parse(&seed);
        ini.set(
            "fs",
            "exefs",
            &self.paths.install_root.join("exefs").to_string_lossy(),
        );
        ini.set(
            "fs",
            "romfs",
            &self.paths.install_root.join("romfs").to_string_lossy(),
        );
        ini.set(
            "fs",
            "mods",
            &self.paths.install_root.join("mods").to_string_lossy(),
        );
        let dlc =
            crate::platform::native_windows::windows_aoc_dir(&self.paths.install_root, self.game)
                .unwrap_or_else(|| self.paths.install_root.join("dlc"));
        ini.set("aoc", "dir", &dlc.to_string_lossy());
        ini.set(
            "nvn",
            "shader_cache",
            &self
                .paths
                .install_root
                .join("shader_cache")
                .join("spirv")
                .to_string_lossy(),
        );
        ini.set(
            "nvn",
            "bc7_cache",
            &self
                .paths
                .install_root
                .join("shader_cache")
                .join("bc7")
                .to_string_lossy(),
        );
        if previous.trim().is_empty() {
            ini.set(
                "system",
                "language",
                self.game.profile().unburger.required_language,
            );
            ini.set("mods", "order", "UNBURGER");
        }
        let text = ini.to_text();
        if text != previous {
            SystemHostFs
                .atomic_write(&path, text.as_bytes())
                .map_err(|error| format!("could not write {}: {error}", path.display()))?;
        }
        Ok(path)
    }

    /// Provision the win-x64 shader harness below the per-install work tree.
    ///
    /// The package's archive and manifest are the identity of the translator: both SHA-256
    /// digests and the bundle's own manifest are verified before extraction, and the extracted
    /// tree is verified file by file with a PE32+ x86-64 executable check. A previously extracted
    /// bundle that still verifies is reused, so a resumed Setup does not rewrite 86 MB of DLLs.
    pub fn provision_harness(
        &self,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<PathBuf, String> {
        let harness = &self.package.shader_harness;
        let archive = self.paths.package_root.join(&harness.archive);
        let manifest_path = self.paths.package_root.join(&harness.manifest);
        let dir = self.paths.install_root.join(WINDOWS_HARNESS_REL);
        let executable = dir.join(&harness.executable);
        verify_file(
            &manifest_path,
            &harness.manifest_sha256,
            None,
            "shader harness manifest",
        )?;
        let bytes = fs::read(&manifest_path)
            .map_err(|error| format!("could not read {}: {error}", manifest_path.display()))?;
        let view = HarnessManifestView::parse(&bytes)?;
        view.validate_for_host(HostOs::Windows)?;
        if view.version != harness.version
            || view.contract != harness.contract
            || view.source_digest != harness.source_digest
            || view.executable != harness.executable
        {
            return Err(format!(
                "the shader harness manifest in {} does not name the package's {} {} bundle",
                manifest_path.display(),
                harness.version,
                harness.runtime_identifier
            ));
        }
        let installed_manifest = fs::read(dir.join("manifest.json")).ok();
        if executable.is_file() && installed_manifest.as_deref() == Some(bytes.as_slice()) {
            match view.verify_directory(&dir, HostOs::Windows) {
                Ok(()) => {
                    let _ = writeln!(
                        log,
                        "shader harness {} is already installed at {}",
                        harness.version,
                        dir.display()
                    );
                    return Ok(executable);
                }
                Err(error) => {
                    let _ = writeln!(
                        log,
                        "shader harness at {} no longer verifies ({error}); replacing it",
                        dir.display()
                    );
                }
            }
        } else if executable.is_file() {
            let _ = writeln!(
                log,
                "shader harness at {} carries a different package identity; replacing it",
                dir.display()
            );
        }
        verify_file(
            &archive,
            &harness.archive_sha256,
            None,
            "shader harness archive",
        )?;
        let _ = writeln!(
            log,
            "installing the {} shader harness from {}",
            harness.version,
            archive.display()
        );
        extract_archive_stripped(&archive, &dir, cancel, log)?;
        // The translation stamp reads `manifest.json` beside the harness executable. The verified
        // package bytes are authoritative, so write them even when the zip carried a copy.
        write_if_different(&dir.join("manifest.json"), &bytes)?;
        view.verify_directory(&dir, HostOs::Windows)?;
        Ok(executable)
    }

    /// Stage the four shader pipeline scripts into the managed payload and resolve them.
    ///
    /// The managed Python payload ships no shader tooling; the package carries the scripts under
    /// `share/runtime-native/vendor/xc2/tools/` (or a legacy `share/runtime-native/tools/`).
    /// They are staged to `app/tools/shader/`, the first location
    /// [`ArchiveShaderTools::resolve`] searches, so a payload without them is one concrete
    /// missing-script error instead of a silent skip.
    fn stage_shader_tools(
        &self,
        app: &Path,
        log: &mut dyn Write,
    ) -> Result<ArchiveShaderTools, String> {
        let shader_dir = app.join("tools").join("shader");
        let cache_dir = shader_dir.join("cache");
        for script in [
            crate::setup::archive_shaders::BUILD_CACHE_SCRIPT,
            crate::setup::archive_shaders::EXTRACT_EMBEDDED_SCRIPT,
            crate::setup::archive_shaders::ARD_INDEX_SCRIPT,
        ] {
            let target = cache_dir.join(script);
            let Some(source) = package_script_source(&self.paths.package_root, script) else {
                if target.is_file() {
                    continue;
                }
                return Err(format!(
                    "the package carries no {script} under {}/share/runtime-native/vendor/xc2/tools or {}/tools; the archive cannot be translated",
                    self.paths.package_root.display(),
                    self.paths.package_root.display()
                ));
            };
            if copy_if_different(&source, &target)? {
                let _ = writeln!(
                    log,
                    "staged {script} from {} to {}",
                    source.display(),
                    target.display()
                );
            }
        }
        let patch = crate::setup::archive_shaders::PATCH_DS_SAMPLERS_SCRIPT;
        let patch_target = shader_dir.join(patch);
        match package_patch_script_source(&self.paths.package_root) {
            Some(source) => {
                if copy_if_different(&source, &patch_target)? {
                    let _ = writeln!(
                        log,
                        "staged {patch} from {} to {}",
                        source.display(),
                        patch_target.display()
                    );
                }
            }
            None => {
                if !patch_target.is_file() {
                    let _ = writeln!(
                        log,
                        "the package carries no {patch}; stencil-plane samplers keep their original type"
                    );
                }
            }
        }
        ArchiveShaderTools::resolve(app).ok_or_else(|| {
            format!(
                "{} still has no tools/shader/cache/build_cache.py after staging; the shader scripts are unusable",
                app.display()
            )
        })
    }

    /// Stage the optional PBR workbench scripts into the managed payload.
    ///
    /// The package carries them under `share/runtime-native/tools/pbr/`. The installed Windows
    /// runtime resolves `<install>/app/tools/pbr/`, so they are copied there during the shader
    /// step, which stages the other payload tools. Texture replacement and the workbench are
    /// optional; a package without the scripts is a logged warning, not an install failure.
    fn stage_pbr_tools(&self, app: &Path, log: &mut dyn Write) -> Result<usize, String> {
        if self.game != GameKind::Xc2 {
            return Ok(0);
        }
        let mut roots = vec![
            self.paths
                .package_root
                .join("share")
                .join("runtime-native")
                .join("tools")
                .join("pbr"),
            self.paths
                .package_root
                .join("runtime-native")
                .join("tools")
                .join("pbr"),
            self.paths.package_root.join("tools").join("pbr"),
        ];
        roots.dedup();
        let Some(source) = roots.into_iter().find(|root| root.is_dir()) else {
            let _ = writeln!(
                log,
                "the package carries no share/runtime-native/tools/pbr; the optional PBR workbench scripts are not staged"
            );
            return Ok(0);
        };
        let target = app.join("tools").join("pbr");
        let mut relatives = Vec::new();
        collect_pbr_files(&source, &source, &mut relatives)?;
        relatives.sort();
        for relative in &relatives {
            copy_if_different(&source.join(relative), &target.join(relative))?;
        }
        let _ = writeln!(
            log,
            "staged {} PBR tool file(s) from {} to {}",
            relatives.len(),
            source.display(),
            target.display()
        );
        Ok(relatives.len())
    }

    /// Run the shader step: archive translation, block inbox, pipeline preparation.
    pub fn shaders(&self, cancel: &CancelToken, log: &mut dyn Write) -> Result<String, String> {
        if cancel.is_cancelled() {
            return Err("interrupted before the shader translation".into());
        }
        let executable = self.paths.executable(self.game);
        if !link_current(&self.paths.install_root, self.game) {
            return Err(format!(
                "{} is not a verified native Windows artifact; finish the link step before the shader step",
                executable.display()
            ));
        }
        let payload = self.package.python_payload.as_ref().ok_or_else(|| {
            "the package manifest has no python_payload block; the shader scripts need the managed CPython archive".to_string()
        })?;
        let app = provision_python(&self.paths, payload, cancel, log)?;
        let harness = self.provision_harness(cancel, log)?;
        let tools = self.stage_shader_tools(&app, log)?;
        self.stage_pbr_tools(&app, log)?;
        let python = app.join("tools").join("python").join("python.exe");
        let summary = self.run_shader_pipeline(&python, &harness, &tools, cancel, log)?;
        let (shader_harness, scripts) =
            package_translator_identity(&self.paths.package_root, &self.package);
        write_json(
            &shader_package_state_path(&self.paths.install_root),
            &serde_json::json!(WindowsShaderPackageState {
                shader_harness,
                scripts
            }),
        )?;
        Ok(summary)
    }

    fn run_shader_pipeline(
        &self,
        python: &Path,
        harness: &Path,
        tools: &ArchiveShaderTools,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<String, String> {
        let root = self.paths.install_root.clone();
        let layout = shader_layout(&root, self.game)?;
        for directory in [&layout.cache, &layout.work, &layout.missing] {
            fs::create_dir_all(directory)
                .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
        }
        let logs = root.join("work").join("native-windows").join("logs");
        fs::create_dir_all(&logs)
            .map_err(|error| format!("could not create {}: {error}", logs.display()))?;
        let _ = writeln!(
            log,
            "shader harness: {} ({} jobs)",
            harness.display(),
            self.effective_jobs()
        );

        let invalidated = crate::setup::archive_shaders::invalidate_orphan_spv(&layout.cache)?;
        if invalidated > 0 {
            let _ = writeln!(
                log,
                "archive: invalidated {invalidated} shader(s) with no results.tsv row; translating them again"
            );
        }
        let stamp = crate::setup::archive_shaders::stamp_for(tools, &layout, harness);
        let previous = crate::setup::archive_shaders::read_stamp(&layout.stamp);
        let translator_changed = previous
            .as_ref()
            .is_some_and(|old| old.translator_changed(&stamp));
        let adopted_legacy_stamp = previous
            .as_ref()
            .is_some_and(|old| !old.translator_changed(&stamp) && old.harness != stamp.harness);
        if translator_changed {
            let reset = crate::setup::archive_shaders::invalidate_translated_cache(&root, &layout)?;
            let _ = writeln!(
                log,
                "archive: the translator inputs changed; discarded {}{} so every block is translated again",
                reset.spv,
                if reset.results {
                    " shader(s) and results.tsv"
                } else {
                    ""
                }
            );
        } else if adopted_legacy_stamp {
            let _ = writeln!(
                log,
                "archive: adopting the previous launcher's harness timestamp identity; the manifest source identity is unchanged, keeping every translated shader"
            );
        }

        if self.game != GameKind::Xc1 {
            let before = crate::setup::archive_shaders::scan_layout(&layout);
            let refresh = before.spv > 0
                && (!before.results
                    || invalidated > 0
                    || previous.as_ref().is_some_and(|old| !old.equivalent(&stamp)));
            if !before.scanned() {
                let _ = writeln!(
                    log,
                    "archive: translating {} (no reusable cache yet)",
                    layout.archive.display()
                );
                let command = tools.translate_archive_command(
                    python,
                    &layout,
                    harness,
                    self.effective_jobs(),
                    false,
                );
                self.run(&command, cancel, log)?;
                crate::setup::archive_shaders::write_stamp(&layout.stamp, &stamp)?;
            } else if refresh {
                let reason = if previous
                    .as_ref()
                    .is_some_and(|old| old.translator_changed(&stamp))
                {
                    "the translator inputs changed"
                } else {
                    "the archive identity changed"
                };
                let _ = writeln!(
                    log,
                    "archive: {reason}; refreshing archive shaders in place (append-only)"
                );
                let command = tools.translate_archive_command(
                    python,
                    &layout,
                    harness,
                    self.effective_jobs(),
                    true,
                );
                self.run(&command, cancel, log)?;
                crate::setup::archive_shaders::write_stamp(&layout.stamp, &stamp)?;
            } else {
                let _ = writeln!(
                    log,
                    "archive: reusing {} translated shader(s); the translator and archive stamp matches",
                    before.spv
                );
                if previous.as_ref().is_none_or(|old| old != &stamp) {
                    crate::setup::archive_shaders::write_stamp(&layout.stamp, &stamp)?;
                    if adopted_legacy_stamp {
                        let _ = writeln!(
                            log,
                            "archive: migrated the stamp to the manifest harness identity {}",
                            stamp.harness
                        );
                    }
                }
            }
            let mut scanned = crate::setup::archive_shaders::scan_layout(&layout);
            if scanned.orphans > 0 {
                let _ = writeln!(
                    log,
                    "archive: {} shader(s) were written without a results.tsv row; invalidating and retrying once",
                    scanned.orphans
                );
                crate::setup::archive_shaders::invalidate_orphan_spv(&layout.cache)?;
                let command = tools.translate_archive_command(
                    python,
                    &layout,
                    harness,
                    self.effective_jobs(),
                    true,
                );
                self.run(&command, cancel, log)?;
                scanned = crate::setup::archive_shaders::scan_layout(&layout);
                if scanned.orphans > 0 {
                    return Err(format!(
                        "{} translated shader(s) still have no results.tsv row after a retry; the cache is not usable",
                        scanned.orphans
                    ));
                }
            }
            if !scanned.scanned() {
                return Err(format!(
                    "the archive translation exited but {}/results.tsv or a translated .spv is missing",
                    layout.cache.display()
                ));
            }
            let _ = writeln!(
                log,
                "archive: {} shader(s) in the cache ({} results row(s), {} orphan(s))",
                scanned.spv, scanned.rows, scanned.orphans
            );
            if !scanned.programs && layout.files_tsv().is_file() {
                let command = tools.extract_programs_command(python, &layout, self.jobs);
                match self.runner.run_cancellable(&command, cancel, log) {
                    Ok(output) if output.status == 0 => {
                        let _ = writeln!(log, "programs: wrote {}", layout.programs.display());
                    }
                    Ok(output) => {
                        let _ = writeln!(
                            log,
                            "programs: extraction exited {}; the pipeline preparation will build from the key file only",
                            output.status
                        );
                    }
                    Err(_detail) if cancel.is_cancelled() => {
                        return Err("interrupted during the shader program extraction".into())
                    }
                    Err(detail) => {
                        let _ = writeln!(log, "programs: extraction failed: {detail}");
                    }
                }
            }
        }

        // XB3's archive walk takes a control record's stage without checking the code's SPH word
        // and dedupes blocks by code hash across workers, so a record from another stage can win.
        // The census is deterministic and keeps only a pair whose code and control agree. Build
        // it first, then adopt its validated control record and drop the stale translations the
        // walk installed, so the census pass below translates them again in this run. XB2 keeps
        // its existing path untouched.
        if self.game == GameKind::Xc3 {
            let sources =
                crate::setup::shader_census::sources_for(self.game, &self.paths.install_root)
                    .unwrap_or_default();
            if !sources.is_empty() {
                let census_dir = layout.work.join("census");
                if let Err(detail) =
                    crate::setup::shader_census::ensure_census_sources(&sources, &census_dir)
                {
                    let _ = writeln!(
                        log,
                        "census: could not inventory the archive ({detail}); repairing walk blocks without a census"
                    );
                }
            }
            match crate::setup::archive_shaders::repair_translations(&layout) {
                Ok(audit) if audit.changed() => {
                    let _ = writeln!(
                        log,
                        "archive: adopted the census control record for {} conflicting block(s) and dropped {} stale translation(s) ({} results row(s)); the census translates them again below",
                        audit.repaired_controls, audit.removed_spv, audit.removed_rows
                    );
                }
                Ok(_) => {}
                Err(detail) => {
                    return Err(format!("could not repair shader blocks: {detail}"));
                }
            }
        }

        // XB3 and XB1 keep static shader records the upstream walk cannot see (zstd records and
        // `.wishp`/map carriers). The launcher-side census decodes them into a deterministic block
        // directory and the same translator installs them; XB1 has no archive walk at all, so this
        // is its only static coverage.
        if matches!(self.game, GameKind::Xc3 | GameKind::Xc1) {
            if let Err(detail) = self.translate_census(python, harness, tools, &layout, cancel, log)
            {
                if cancel.is_cancelled() {
                    return Err("interrupted during the shader census translation".into());
                }
                let _ = writeln!(
                    log,
                    "census: {detail}; the runtime translates those blocks on demand"
                );
            }
        }
        if self.game == GameKind::Xc1 {
            // XB1 writes no archive stamp; record the translator identity anyway so the next run
            // can tell whether the cache was produced by the current harness and scripts.
            crate::setup::archive_shaders::write_stamp(&layout.stamp, &stamp)?;
        }

        let queued_before = crate::setup::archive_shaders::compact_missing(&layout.missing)?;
        if queued_before > 0 {
            let _ = writeln!(
                log,
                "prefill: {queued_before} previously discovered block(s) are queued for translation"
            );
        }
        let pending = crate::setup::archive_shaders::pending_blocks(&layout.missing, &layout.cache);
        let mut installed = 0usize;
        if !pending.is_empty() {
            let _ = writeln!(
                log,
                "prefill: translating {} queued block(s) a Play session discovered",
                pending.len()
            );
            let command = tools.translate_blocks_command(
                python,
                &layout,
                harness,
                &layout.missing,
                self.effective_jobs(),
            );
            let output = self.run_capture(&command, cancel, log)?;
            match crate::setup::archive_shaders::parse_block_translation(&output.stdout) {
                BlockTranslationOutcome::Installed {
                    translated,
                    installed: copied,
                } => {
                    installed = copied;
                    let _ = writeln!(
                        log,
                        "prefill: translated {copied} of {translated} queued block(s)"
                    );
                }
                BlockTranslationOutcome::NothingMissing => {
                    let _ = writeln!(log, "prefill: every queued block is already in the cache");
                }
                BlockTranslationOutcome::AllRejected {
                    translated,
                    rejected,
                } => {
                    let rows = crate::setup::archive_shaders::rejected_block_rows(
                        &layout.block_stage_results(),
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
                        return Err(format!(
                            "the queued runtime-generated blocks did not translate ({rejected} of {translated} rejected); see {}",
                            layout.block_stage_results().display()
                        ));
                    }
                    let _ = writeln!(
                        log,
                        "prefill: the harness does not implement an instruction form in {rejected} of {translated} queued block(s); they stay queued and unlinked"
                    );
                }
                BlockTranslationOutcome::Failed => {
                    return Err(format!(
                        "the queued runtime-generated blocks did not translate; see {}",
                        layout.block_stage_results().display()
                    ));
                }
            }
        }
        let remaining =
            crate::setup::archive_shaders::prune_translated(&layout.missing, &layout.cache)
                .map(|(_, remaining)| remaining)
                .unwrap_or_else(|_| {
                    crate::setup::archive_shaders::pending_blocks(&layout.missing, &layout.cache)
                        .len()
                });
        let note = if queued_before == 0 && installed == 0 {
            "0 collected: the native Windows target runs no headless discovery pass; Play collects runtime-only blocks for the next Setup"
                .to_string()
        } else {
            format!(
                "{installed} block(s) translated; {remaining} still queued for a later run; the native Windows target runs no headless discovery pass"
            )
        };
        crate::setup::archive_shaders::write_prefilled(&root, &note)?;
        let _ = writeln!(log, "prefill: {note}");

        // Reject stage-mismatched blocks the archive walk, census or inbox installed, and remove
        // the program records that name a removed, missing or wrong-stage shader before the
        // pipeline preparation hands them to the driver. The Linux path audits here as well;
        // XB2 keeps its existing path untouched.
        if self.game == GameKind::Xc3 {
            match crate::setup::archive_shaders::audit_translations(&layout) {
                Ok(audit) if audit.changed() => {
                    let _ = writeln!(
                        log,
                        "archive: dropped {} translation(s) whose stage disagrees with the census ({} control record(s) adopted from it, {} block(s) with no census pair); {} results row(s) and {} of {} program(s) that name an unusable shader removed before the prewarm",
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
                    return Err(format!("could not audit shader blocks: {detail}"));
                }
            }
        }

        // Pipeline preparation is a performance pass: the runtime prepares new entries on launch.
        // A failure or a timeout is recorded so Play is not blocked, never turned into a failed
        // Setup run. XB1 runs it only after a Play or discovery pass recorded pipeline keys, the
        // same rule the Linux XB1 step uses.
        let prepare_log = logs.join("prepare.log");
        let prepare_layout = self::prepare_layout(&root, self.game);
        if self.game == GameKind::Xc1
            && !crate::setup::archive_shaders::pipeline_keys_recorded_with_layout(
                self.game,
                &root,
                &prepare_layout,
            )
        {
            let _ = writeln!(
                log,
                "pipeline: no recorded pipeline keys yet; the runtime prewarms and prepares them after the first Play session"
            );
        } else {
            let missing_cache = crate::setup::prepare_signature::pipeline_cache_missing_with_layout(
                self.game,
                &root,
                &prepare_layout,
            );
            let readiness = crate::setup::prepare_signature::readiness_with_layout(
                self.game,
                &root,
                &self.paths.executable(self.game),
                &prepare_layout,
            );
            let stale_inputs = matches!(
                &readiness,
                crate::setup::prepare_signature::PrepareReadiness::Stale(_)
                    | crate::setup::prepare_signature::PrepareReadiness::InvalidState(_)
            );
            let mut force = missing_cache || stale_inputs;
            if stale_inputs {
                let _ = writeln!(
                    log,
                    "pipeline: preparation inputs changed ({readiness}); forcing a prepare rebuild"
                );
            }
            let mut attempt = 0_u32;
            loop {
                attempt += 1;
                let command = self.prepare_command(harness, &prepare_log, force)?;
                let _ = writeln!(
                    log,
                    "pipeline: preparing the GPU pipeline cache ({})",
                    if force {
                        "the preparation inputs are stale or the persisted cache is missing, forcing a rebuild"
                    } else {
                        "reusing the translated programs"
                    }
                );
                match self
                    .runner
                    .run_bounded(&command, cancel, PREPARE_TIMEOUT, &mut || false, log)
                {
                    Ok(run) if run.output.status == 0 => {
                        match crate::setup::prepare_signature::write_signature_with_layout(
                            self.game,
                            &root,
                            &self.paths.executable(self.game),
                            &prepare_layout,
                        ) {
                            Ok(inputs) => {
                                let _ = writeln!(
                                    log,
                                    "pipeline: prepared the pipeline cache (programs {}, key file {}, salt {:?})",
                                    inputs.programs, inputs.key_file, inputs.salt
                                );
                            }
                            Err(detail) => {
                                let reason = format!(
                                    "the pipeline preparation exited 0 without a finished prepare.state: {detail}"
                                );
                                if self.game != GameKind::Xc1 {
                                    return Err(reason);
                                }
                                let _ = writeln!(log, "pipeline: {reason} (non-fatal)");
                                if let Err(write) =
                                    crate::setup::prepare_signature::write_failure_with_layout(
                                        self.game,
                                        &root,
                                        &self.paths.executable(self.game),
                                        &reason,
                                        &prepare_layout,
                                    )
                                {
                                    let _ = writeln!(
                                        log,
                                        "pipeline: could not record the pending prewarm: {write}"
                                    );
                                }
                            }
                        }
                        break;
                    }
                    Ok(run) => {
                        let crashed = run.stop == BoundedStop::Completed && attempt == 1;
                        if self.game == GameKind::Xc1 && crashed {
                            let _ = writeln!(
                                log,
                                "pipeline: preparation attempt {attempt} exited {}; retrying once with a forced prepare",
                                run.output.status
                            );
                            force = true;
                            continue;
                        }
                        let reason = match run.stop {
                            BoundedStop::TimedOut => {
                                "the optional prewarm exceeded its 300 s bound".to_string()
                            }
                            _ => format!("the optional prewarm exited {}", run.output.status),
                        };
                        let _ = writeln!(
                            log,
                            "pipeline: {reason} (non-fatal; the runtime prepares on launch)"
                        );
                        if let Err(detail) =
                            crate::setup::prepare_signature::write_failure_with_layout(
                                self.game,
                                &root,
                                &self.paths.executable(self.game),
                                &reason,
                                &prepare_layout,
                            )
                        {
                            let _ = writeln!(
                                log,
                                "pipeline: could not record the pending prewarm: {detail}"
                            );
                        }
                        break;
                    }
                    Err(_detail) if cancel.is_cancelled() => {
                        return Err("interrupted during the pipeline preparation".into())
                    }
                    Err(detail) => {
                        let _ = writeln!(
                            log,
                            "pipeline: preparation could not run (non-fatal): {detail}"
                        );
                        if let Err(write) =
                            crate::setup::prepare_signature::write_failure_with_layout(
                                self.game,
                                &root,
                                &self.paths.executable(self.game),
                                &detail,
                                &prepare_layout,
                            )
                        {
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

        let complete = crate::setup::archive_shaders::scan_layout(&layout);
        if !complete.native_complete() {
            return Err(format!(
                "the native Windows shader step left an incomplete cache ({} .spv, {} results row(s), {} orphan(s), results.tsv {}, prefilled {}); the next run will resume",
                complete.spv, complete.rows, complete.orphans, complete.results, complete.prefilled
            ));
        }
        Ok(format!(
            "native Windows shaders: {} translated shader(s), {installed} runtime-discovered block(s) translated, {remaining} still queued",
            complete.spv
        ))
    }

    fn translate_census(
        &self,
        python: &Path,
        harness: &Path,
        tools: &ArchiveShaderTools,
        layout: &ArchiveShaderLayout,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<(), String> {
        let sources =
            crate::setup::shader_census::sources_for(self.game, &self.paths.install_root)?;
        if sources.is_empty() {
            return Ok(());
        }
        let census_dir = layout.work.join("census");
        let census = crate::setup::shader_census::ensure_census_sources(&sources, &census_dir)?;
        let summary = &census.summary;
        let _ = writeln!(
            log,
            "census: {} static block(s) from {} source(s) and {} decoded record(s){}",
            summary.blocks,
            sources.len(),
            summary.decoded,
            if census.reused {
                ", reused a matching census"
            } else {
                ""
            }
        );
        let pending = crate::setup::shader_census::pending(&census_dir, &layout.cache);
        if pending.is_empty() {
            return Ok(());
        }
        let _ = writeln!(
            log,
            "census: {} statically present block(s) are not in the cache; translating",
            pending.len()
        );
        let command =
            tools.translate_blocks_command(python, layout, harness, &census_dir, self.jobs);
        let output = self.run_capture(&command, cancel, log)?;
        match crate::setup::archive_shaders::parse_block_translation(&output.stdout) {
            BlockTranslationOutcome::Installed {
                translated,
                installed,
            } => {
                let _ = writeln!(
                    log,
                    "census: translated {installed} of {translated} block(s)"
                );
            }
            BlockTranslationOutcome::NothingMissing => {
                let _ = writeln!(log, "census: every static block is already in the cache");
            }
            BlockTranslationOutcome::AllRejected {
                translated,
                rejected,
            } => {
                let _ = writeln!(
                    log,
                    "census: the harness rejected {rejected} of {translated} block(s); they stay out of the cache"
                );
            }
            BlockTranslationOutcome::Failed => {
                return Err("the static block translation failed".into());
            }
        }
        match crate::setup::shader_census::prune_unverified(&census_dir, &layout.cache) {
            Ok(moved) if !moved.is_empty() => {
                let _ = writeln!(
                    log,
                    "census: {} block(s) stay unresolved (the runtime translates them on demand)",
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
        Ok(())
    }

    /// The `<title>_boot.exe --prepare-shaders` invocation.
    ///
    /// It reuses the title's measured runtime environment but takes the absolute ExeFS directory
    /// the Play plan passes, runs from the install root (the Windows Play working directory) and
    /// points the runtime at the verified harness. The Linux-only `exefs\<module>` links are
    /// never involved.
    fn prepare_command(
        &self,
        harness: &Path,
        log: &Path,
        force: bool,
    ) -> Result<AdapterCommand, String> {
        let root = self.paths.install_root.clone();
        let executable = self.paths.executable(self.game);
        let mut command = match self.game {
            GameKind::Xc2 => crate::setup::archive_shaders::native_run_command(
                &root,
                &executable,
                log,
                false,
                true,
            ),
            GameKind::Xc3 => crate::setup::archive_shaders::xb3_native_run_command(
                &root,
                &executable,
                log,
                false,
                true,
            ),
            GameKind::Xc1 => {
                crate::setup::xb1::xb1_native_run_command(&root, &executable, log, false, true)
            }
            GameKind::Xcx => {
                crate::setup::xcx::xcx_native_run_command(&root, &executable, log, false, true)
            }
        };
        let exefs =
            crate::setup::exefs_input::resolve_with(&root, self.game.profile().modules)?.path;
        command.program = executable;
        command.args = vec![
            "--exefs".into(),
            exefs.to_string_lossy().into_owned(),
            "--link".into(),
            "host".into(),
            "--gfx".into(),
            "headless".into(),
            "--log".into(),
            log.to_string_lossy().into_owned(),
            "--prepare-shaders".into(),
        ];
        if force {
            command.args.push("--force-prepare".into());
        }
        command.cwd = root.clone();
        command.env.retain(|(key, _)| {
            !is_proton_only_variable(key)
                && !is_posix_loader_variable(key)
                && !matches!(
                    key.as_str(),
                    "XC2_SHADER_HARNESS"
                        | "NXRT_NVN_DUMP_MISSING"
                        | "NXRT_NVN_DS_DEBUG"
                        | "NXRT_AUDIO_SINK"
                )
        });
        command
            .env
            .retain(|(key, _)| key != "NXRT_NVN_SHADER_HARNESS");
        command.env.push((
            "NXRT_NVN_SHADER_HARNESS".into(),
            harness.to_string_lossy().into_owned(),
        ));
        // Use the same content paths the Play plan passes: `<install>/romfs` and the shared
        // title add-on resolver.
        command
            .env
            .retain(|(key, _)| key != "NXRT_FS_ROMFS" && key != "NXRT_AOC_DIR");
        command.env.push((
            "NXRT_FS_ROMFS".into(),
            root.join("romfs").to_string_lossy().into_owned(),
        ));
        if let Some(aoc) = crate::platform::native_windows::windows_aoc_dir(&root, self.game) {
            command
                .env
                .push(("NXRT_AOC_DIR".into(), aoc.to_string_lossy().into_owned()));
        }
        Ok(command)
    }

    /// Run a command and keep its captured stdout (the block-translation JSON event).
    fn run_capture(
        &self,
        command: &AdapterCommand,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<CommandOutput, String> {
        let _ = writeln!(log, "$ {}", command.display_line());
        let output = self
            .runner
            .run_cancellable(command, cancel, log)
            .map_err(|error| format!("could not run {}: {error}", command.program.display()))?;
        if output.status != 0 {
            let detail = if output.stderr.trim().is_empty() {
                output.stdout.trim().to_string()
            } else {
                output.stderr.trim().to_string()
            };
            return Err(format!(
                "{} exited with status {}; {}",
                command.program.display(),
                output.status,
                detail
                    .lines()
                    .rev()
                    .take(12)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }
        Ok(output)
    }
}

/// What a successful link proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsLinkOutcome {
    pub executable: PathBuf,
    pub exports: Vec<String>,
    pub link: String,
    pub artifact_sha256: String,
}

fn title_target_dir(game: GameKind) -> &'static str {
    match game {
        GameKind::Xc2 => "xc2ns2",
        GameKind::Xc3 => "xc3ns2",
        GameKind::Xc1 => "xc1de",
        GameKind::Xcx => "xcxns2",
    }
}

fn ingest_layout_pairs(base: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = Vec::with_capacity(6);
    if base.join("main").is_file() {
        let romfs = base
            .parent()
            .map(|parent| parent.join("romfs"))
            .unwrap_or_else(|| base.join("romfs"));
        pairs.push((base.to_path_buf(), romfs));
    }
    for (exefs, romfs) in [
        (base.join("exefs"), base.join("romfs")),
        (
            base.join("nup_dump").join("exefs"),
            base.join("nup_dump").join("romfs"),
        ),
        (
            base.join("nup_dump").join("base").join("exefs"),
            base.join("nup_dump").join("base").join("romfs"),
        ),
        (
            base.join("base").join("exefs"),
            base.join("base").join("romfs"),
        ),
        (
            base.join("dump").join("exefs"),
            base.join("dump").join("romfs"),
        ),
    ] {
        pairs.push((exefs, romfs));
    }
    pairs
}

fn resolve_ingest_pairs(
    pairs: &[(PathBuf, PathBuf)],
    archive: &str,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let mut exefs_without_archive: Option<PathBuf> = None;
    for (exefs, romfs) in pairs {
        if !exefs.join("main").is_file() {
            continue;
        }
        if romfs.join(archive).is_file() {
            return Ok(Some((exefs.clone(), romfs.clone())));
        }
        if exefs_without_archive.is_none() {
            exefs_without_archive = Some(romfs.clone());
        }
    }
    match exefs_without_archive {
        Some(romfs) => Err(format!(
            "no {archive} in {}; the selected dump is incomplete or belongs to another title",
            romfs.display()
        )),
        None => Ok(None),
    }
}

fn validate_modules(exefs: &Path, profile: &GameProfile, label: &str) -> Result<(), String> {
    for module in profile.modules {
        let path = exefs.join(module);
        if !path.is_file() {
            return Err(format!(
                "the {label} ExeFS is incomplete: {} is missing",
                path.display()
            ));
        }
    }
    let main = exefs.join("main");
    let Some(build_id) = crate::setup::doctor::read_nso_build_id(&main) else {
        return Err(format!(
            "{} is not an NSO0 module; the {label} dump must contain a decrypted ExeFS",
            main.display()
        ));
    };
    if !profile.supported_main_build_ids.is_empty() && !profile.matches_build_id(&build_id) {
        return Err(format!(
            "{} has main Build ID {build_id}; that is not a {label} build (expected {}). This dump belongs to another title.",
            main.display(),
            profile.main_build_id()
        ));
    }
    Ok(())
}

/// Make `<install>/exefs` and `<install>/romfs` point at the player's dump. An existing valid
/// view is kept; a junction is used on Windows so no privilege is needed.
fn link_install_view(
    install_root: &Path,
    exefs: &Path,
    romfs: &Path,
    profile: &GameProfile,
    archive: &str,
) -> Result<Vec<&'static str>, String> {
    fs::create_dir_all(install_root)
        .map_err(|error| format!("could not create {}: {error}", install_root.display()))?;
    let host = SystemHostFs;
    let mut created = Vec::new();
    for (name, source) in [("exefs", exefs), ("romfs", romfs)] {
        let link = install_root.join(name);
        let view_valid = |path: &Path| -> bool {
            if name == "exefs" {
                validate_modules(path, profile, "XB2").is_ok()
            } else {
                path.join(archive).is_file()
            }
        };
        match inspect_path_entry(&link)
            .map_err(|error| format!("could not inspect {}: {error}", link.display()))?
        {
            PathEntryKind::Absent => {
                crate::platform::fs::link_dir_or_copy(source, &link).map_err(|error| {
                    format!(
                        "could not link {} -> {}: {error}",
                        link.display(),
                        source.display()
                    )
                })?;
                created.push(name);
            }
            PathEntryKind::Junction { target } => {
                if link_target_matches(&host, &link, &target, false, source) {
                    continue;
                }
                host.remove_link(&link).map_err(|error| {
                    format!(
                        "could not replace existing {name} junction {} (points to {}, expected {}): {error}",
                        link.display(),
                        target.display(),
                        source.display()
                    )
                })?;
                crate::platform::fs::link_dir_or_copy(source, &link).map_err(|error| {
                    format!(
                        "could not link {} -> {} after replacing the existing junction: {error}",
                        link.display(),
                        source.display()
                    )
                })?;
                created.push(name);
            }
            PathEntryKind::Symlink {
                target, relative, ..
            } => {
                if link_target_matches(&host, &link, &target, relative, source) {
                    continue;
                }
                host.remove_link(&link).map_err(|error| {
                    format!(
                        "could not replace existing {name} link {} (points to {}, expected {}): {error}",
                        link.display(),
                        target.display(),
                        source.display()
                    )
                })?;
                crate::platform::fs::link_dir_or_copy(source, &link).map_err(|error| {
                    format!(
                        "could not link {} -> {} after replacing the existing link: {error}",
                        link.display(),
                        source.display()
                    )
                })?;
                created.push(name);
            }
            PathEntryKind::Directory => {
                if host.same_path(&link, source) || view_valid(&link) {
                    continue;
                }
                let mut entries = fs::read_dir(&link)
                    .map_err(|error| format!("could not inspect {}: {error}", link.display()))?;
                if entries.next().is_none() {
                    remove_empty_directory(&link).map_err(|error| {
                        format!(
                            "could not remove empty {} directory {}: {error}",
                            name,
                            link.display()
                        )
                    })?;
                    crate::platform::fs::link_dir_or_copy(source, &link).map_err(|error| {
                        format!(
                            "could not link {} -> {}: {error}",
                            link.display(),
                            source.display()
                        )
                    })?;
                    created.push(name);
                } else {
                    return Err(format!(
                        "{} is a non-empty directory that does not contain the expected XB2 {} view; move it aside and run Setup again",
                        link.display(),
                        name
                    ));
                }
            }
            PathEntryKind::File => {
                return Err(format!(
                    "{} is an existing file, not a usable XB2 {} directory link; move it aside and run Setup again",
                    link.display(),
                    name
                ));
            }
            PathEntryKind::OtherReparse { tag } => {
                return Err(format!(
                    "{} is an unsupported reparse point (tag 0x{tag:08X}); move it aside and run Setup again",
                    link.display()
                ));
            }
            PathEntryKind::Other => {
                return Err(format!(
                    "{} is not a usable XB2 {} directory link; move it aside and run Setup again",
                    link.display(),
                    name
                ));
            }
        }
    }
    Ok(created)
}

fn link_target_matches(
    host: &SystemHostFs,
    link: &Path,
    target: &Path,
    relative: bool,
    source: &Path,
) -> bool {
    let resolved = if relative {
        link.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(target)
    } else {
        target.to_path_buf()
    };
    if host.same_path(&resolved, source) {
        return true;
    }
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    normalize(&resolved) == normalize(source)
}

const XB2_DLC_LINK_MAX_DEPTH: u32 = 6;
const XB2_NS2_UPGRADE_PACK_ID: &str = "0100e95004039062";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Xb2DlcLinkOutcome {
    source: Option<PathBuf>,
    destination: PathBuf,
    linked: Vec<String>,
    reused: Vec<String>,
}

fn is_xb2_title_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn xb2_update_version_in_path(path: &Path) -> u64 {
    let text = path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty()).collect();
    let mut best = 0_u64;
    for pair in parts.windows(2) {
        if pair[0].eq_ignore_ascii_case("updates") {
            if let Ok(version) = pair[1].parse::<u64>() {
                best = best.max(version);
            }
        }
    }
    best
}

/// Locate the best `romfs/` inside one title-id folder. A direct `<id>/romfs` wins; otherwise a
/// bounded search ranks candidates by `bf2.ard` presence and size, then update version, then
/// shallow depth, matching the upstream add-on discovery.
fn find_xb2_addon_romfs(addon_dir: &Path) -> Option<PathBuf> {
    let direct = addon_dir.join("romfs");
    if direct.is_dir() {
        return Some(direct);
    }
    let mut found: Vec<(PathBuf, u32)> = Vec::new();
    let mut stack: Vec<(PathBuf, u32)> = vec![(addon_dir.to_path_buf(), 0)];
    while let Some((current, depth)) = stack.pop() {
        if depth >= XB2_DLC_LINK_MAX_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.to_ascii_lowercase())
            else {
                continue;
            };
            if name == "romfs" {
                found.push((path, depth + 1));
            } else if name != "exefs" {
                stack.push((path, depth + 1));
            }
        }
    }
    let mut best: Option<(PathBuf, (u8, u64, u64, i64))> = None;
    for (path, depth) in found {
        let archive = path.join("bf2.ard");
        let has_archive = archive.is_file();
        let archive_size = if has_archive {
            fs::metadata(&archive).map(|meta| meta.len()).unwrap_or(0)
        } else {
            0
        };
        let rank = (
            u8::from(has_archive),
            archive_size,
            xb2_update_version_in_path(&path),
            -i64::from(depth),
        );
        if best.as_ref().is_none_or(|(_, current)| rank > *current) {
            best = Some((path, rank));
        }
    }
    best.map(|(path, _)| path)
}

fn discover_xb2_dlc(source: &Path) -> Vec<(String, PathBuf)> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(source) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        if !is_xb2_title_id(&name) || name.eq_ignore_ascii_case(XB2_NS2_UPGRADE_PACK_ID) {
            continue;
        }
        if let Some(romfs) = find_xb2_addon_romfs(&path) {
            found.insert(name.to_ascii_lowercase(), romfs);
        }
    }
    found.into_iter().collect()
}

fn push_unique_candidate(candidates: &mut Vec<PathBuf>, path: PathBuf) {
    if !path.as_os_str().is_empty() && !candidates.contains(&path) {
        candidates.push(path);
    }
}

fn xb2_dlc_candidates(
    install_root: &Path,
    input: Option<&GameInput>,
    sources: &[&Path],
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(input) = input {
        for path in crate::setup::addon_dirs_for_input(input, install_root) {
            push_unique_candidate(&mut candidates, path);
        }
    }
    for source in sources {
        if let Some(parent) = source.parent() {
            push_unique_candidate(&mut candidates, parent.join("dlc"));
            push_unique_candidate(&mut candidates, parent.to_path_buf());
            if parent
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("base"))
            {
                if let Some(grandparent) = parent.parent() {
                    push_unique_candidate(&mut candidates, grandparent.join("dlc"));
                    push_unique_candidate(&mut candidates, grandparent.to_path_buf());
                }
            }
        }
    }
    for path in [
        install_root.join("nup_dump").join("dlc"),
        install_root.join("dump").join("dlc"),
        install_root.join("dlc"),
    ] {
        push_unique_candidate(&mut candidates, path);
    }
    candidates
}

fn path_text_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn find_xb2_dlc_source(
    destination: &Path,
    candidates: &[PathBuf],
) -> Option<(PathBuf, Vec<(String, PathBuf)>)> {
    let destination_key = path_text_key(destination);
    for candidate in candidates {
        if candidate.as_os_str().is_empty() || path_text_key(candidate) == destination_key {
            continue;
        }
        let addons = discover_xb2_dlc(candidate);
        if !addons.is_empty() {
            return Some((candidate.clone(), addons));
        }
    }
    None
}

fn xb2_dlc_path_error(path: &Path, role: &str, kind: &PathEntryKind) -> String {
    match kind {
        PathEntryKind::File => format!(
            "{} is an existing file where the XB2 {role} belongs; move it aside and run Setup again",
            path.display()
        ),
        PathEntryKind::OtherReparse { tag } => format!(
            "{} is an unsupported reparse point (tag 0x{tag:08X}) where the XB2 {role} belongs; move it aside and run Setup again",
            path.display()
        ),
        _ => format!(
            "{} is not a usable XB2 {role}; move it aside and run Setup again",
            path.display()
        ),
    }
}

/// Link the active Xenoblade 2 add-ons into `<install>/game/dlc-301/<id>/romfs` using read-only
/// source directory links. Existing matching links and real directories are kept; stale links and
/// empty directories are replaced; the source tree is never deleted or modified.
fn link_xb2_dlc(install_root: &Path, candidates: &[PathBuf]) -> Result<Xb2DlcLinkOutcome, String> {
    let destination = install_root.join("game").join("dlc-301");
    let Some((source, addons)) = find_xb2_dlc_source(&destination, candidates) else {
        return Ok(Xb2DlcLinkOutcome {
            source: None,
            destination,
            linked: Vec::new(),
            reused: Vec::new(),
        });
    };
    let host = SystemHostFs;
    match inspect_path_entry(&destination)
        .map_err(|error| format!("could not inspect {}: {error}", destination.display()))?
    {
        PathEntryKind::Absent => {}
        PathEntryKind::Directory => {}
        PathEntryKind::Junction { .. } | PathEntryKind::Symlink { .. } => {
            // A legacy whole-folder link is replaced by a real folder holding per-add-on links;
            // removing the link never touches its target.
            host.remove_link(&destination).map_err(|error| {
                format!(
                    "could not replace the existing XB2 DLC folder link {}: {error}",
                    destination.display()
                )
            })?;
        }
        kind
        @ (PathEntryKind::File | PathEntryKind::OtherReparse { .. } | PathEntryKind::Other) => {
            return Err(xb2_dlc_path_error(&destination, "DLC folder", &kind))
        }
    }
    fs::create_dir_all(&destination).map_err(|error| {
        format!(
            "could not create the XB2 DLC folder {}: {error}",
            destination.display()
        )
    })?;

    let mut linked = Vec::new();
    let mut reused = Vec::new();
    for (id, target_romfs) in addons {
        let addon_dir = destination.join(&id);
        match inspect_path_entry(&addon_dir)
            .map_err(|error| format!("could not inspect {}: {error}", addon_dir.display()))?
        {
            PathEntryKind::Absent => {
                fs::create_dir_all(&addon_dir).map_err(|error| {
                    format!(
                        "could not create the XB2 DLC folder {}: {error}",
                        addon_dir.display()
                    )
                })?;
            }
            PathEntryKind::Directory => {}
            PathEntryKind::Junction { target } => {
                let expected_parent = target_romfs
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| target_romfs.clone());
                if link_target_matches(&host, &addon_dir, &target, false, &expected_parent)
                    && addon_dir.join("romfs").is_dir()
                {
                    reused.push(id);
                    continue;
                }
                host.remove_link(&addon_dir).map_err(|error| {
                    format!(
                        "could not replace the existing XB2 DLC link {}: {error}",
                        addon_dir.display()
                    )
                })?;
                fs::create_dir_all(&addon_dir).map_err(|error| {
                    format!(
                        "could not create the XB2 DLC folder {}: {error}",
                        addon_dir.display()
                    )
                })?;
            }
            PathEntryKind::Symlink {
                target, relative, ..
            } => {
                let expected_parent = target_romfs
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| target_romfs.clone());
                if link_target_matches(&host, &addon_dir, &target, relative, &expected_parent)
                    && addon_dir.join("romfs").is_dir()
                {
                    reused.push(id);
                    continue;
                }
                host.remove_link(&addon_dir).map_err(|error| {
                    format!(
                        "could not replace the existing XB2 DLC link {}: {error}",
                        addon_dir.display()
                    )
                })?;
                fs::create_dir_all(&addon_dir).map_err(|error| {
                    format!(
                        "could not create the XB2 DLC folder {}: {error}",
                        addon_dir.display()
                    )
                })?;
            }
            kind @ (PathEntryKind::File
            | PathEntryKind::OtherReparse { .. }
            | PathEntryKind::Other) => {
                return Err(xb2_dlc_path_error(&addon_dir, "add-on folder", &kind))
            }
        }

        let romfs_link = addon_dir.join("romfs");
        match inspect_path_entry(&romfs_link)
            .map_err(|error| format!("could not inspect {}: {error}", romfs_link.display()))?
        {
            PathEntryKind::Absent => {
                crate::platform::fs::link_dir_or_copy(&target_romfs, &romfs_link).map_err(|error| {
                    format!(
                        "could not link XB2 DLC {} -> {}: {error}",
                        romfs_link.display(),
                        target_romfs.display()
                    )
                })?;
                linked.push(id);
            }
            PathEntryKind::Junction { target } => {
                if link_target_matches(&host, &romfs_link, &target, false, &target_romfs) {
                    reused.push(id);
                } else {
                    host.remove_link(&romfs_link).map_err(|error| {
                        format!(
                            "could not replace the existing XB2 DLC link {} (points to {}): {error}",
                            romfs_link.display(),
                            target.display()
                        )
                    })?;
                    crate::platform::fs::link_dir_or_copy(&target_romfs, &romfs_link).map_err(|error| {
                        format!(
                            "could not link XB2 DLC {} -> {}: {error}",
                            romfs_link.display(),
                            target_romfs.display()
                        )
                    })?;
                    linked.push(id);
                }
            }
            PathEntryKind::Symlink {
                target, relative, ..
            } => {
                if link_target_matches(&host, &romfs_link, &target, relative, &target_romfs) {
                    reused.push(id);
                } else {
                    host.remove_link(&romfs_link).map_err(|error| {
                        format!(
                            "could not replace the existing XB2 DLC link {} (points to {}): {error}",
                            romfs_link.display(),
                            target.display()
                        )
                    })?;
                    crate::platform::fs::link_dir_or_copy(&target_romfs, &romfs_link).map_err(|error| {
                        format!(
                            "could not link XB2 DLC {} -> {}: {error}",
                            romfs_link.display(),
                            target_romfs.display()
                        )
                    })?;
                    linked.push(id);
                }
            }
            PathEntryKind::Directory => {
                if host.same_path(&romfs_link, &target_romfs) {
                    reused.push(id);
                } else {
                    let nonempty = fs::read_dir(&romfs_link)
                        .map(|mut entries| entries.next().is_some())
                        .unwrap_or(false);
                    if nonempty {
                        // A real add-on folder (for example a player-provided copy) is kept.
                        reused.push(id);
                    } else {
                        remove_empty_directory(&romfs_link).map_err(|error| {
                            format!(
                                "could not remove empty XB2 DLC directory {}: {error}",
                                romfs_link.display()
                            )
                        })?;
                        crate::platform::fs::link_dir_or_copy(&target_romfs, &romfs_link).map_err(|error| {
                            format!(
                                "could not link XB2 DLC {} -> {}: {error}",
                                romfs_link.display(),
                                target_romfs.display()
                            )
                        })?;
                        linked.push(id);
                    }
                }
            }
            kind @ (PathEntryKind::File
            | PathEntryKind::OtherReparse { .. }
            | PathEntryKind::Other) => {
                return Err(xb2_dlc_path_error(&romfs_link, "DLC romfs path", &kind))
            }
        }
    }
    Ok(Xb2DlcLinkOutcome {
        source: Some(source),
        destination,
        linked,
        reused,
    })
}

fn update_shared_manifest(
    install_root: &Path,
    update: impl FnOnce(&mut serde_json::Map<String, Value>) -> Result<(), String>,
) -> Result<(), String> {
    let path = install_root.join("build").join("install-manifest.json");
    let mut value = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| serde_json::json!({}))
        }
        Err(_) => serde_json::json!({}),
    };
    if !value.is_object() {
        value = serde_json::json!({});
    }
    let object = value.as_object_mut().expect("checked object");
    object
        .entry("version")
        .or_insert_with(|| Value::from(crate::setup::manifest::MANIFEST_VERSION));
    update(object)?;
    write_json(&path, &value)
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("could not serialize {}: {error}", path.display()))?;
    SystemHostFs
        .atomic_write(path, format!("{text}\n").as_bytes())
        .map_err(|error| format!("could not write {}: {error}", path.display()))
}

fn read_lift(install_root: &Path) -> Result<crate::setup::native_artifacts::LiftInputs, String> {
    let path = install_root.join("build").join("install-manifest.json");
    if let Ok(bytes) = fs::read(&path) {
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(lift) = value.get("lift") {
                if let Ok(recorded) = serde_json::from_value::<
                    crate::setup::native_artifacts::LiftInputs,
                >(lift.clone())
                {
                    if !recorded.tool.is_empty() || !recorded.modules.is_empty() {
                        return Ok(recorded);
                    }
                }
            }
        }
    }
    // Recover the lift evidence from the full lift state, then the native manifest, the
    // transactional link record or the shared manifest's embedded copy when
    // `build/install-manifest.json` is missing or partial.
    let state = install_root.join(WINDOWS_STATE_REL).join("lift.json");
    if let Ok(bytes) = fs::read(&state) {
        if let Ok(recorded) =
            serde_json::from_slice::<crate::setup::native_artifacts::LiftInputs>(&bytes)
        {
            if !recorded.tool.is_empty() || !recorded.modules.is_empty() {
                return Ok(recorded);
            }
        }
    }
    for (manifest, _) in installed_manifest_candidates(install_root) {
        let recorded = crate::setup::native_artifacts::LiftInputs {
            tool: manifest.lift.tool,
            modules: manifest.lift.modules,
        };
        if !recorded.tool.is_empty() || !recorded.modules.is_empty() {
            return Ok(recorded);
        }
    }
    let detail = match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => match value.get("lift") {
                Some(_lift) => format!("{} lift entry is not a lift record", path.display()),
                None => format!(
                    "{} has no lift entry; run the lift step first",
                    path.display()
                ),
            },
            Err(error) => format!("{} is not valid JSON: {error}", path.display()),
        },
        Err(error) => format!("could not read {}: {error}", path.display()),
    };
    Err(detail)
}

fn abi_section(runtime_root: &Path) -> Result<AbiSection, String> {
    let value = crate::setup::native_build::native_abi(runtime_root)?;
    let version = value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "native_abi has no version".to_string())?;
    let k_abi_version = value
        .get("kAbiVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| "native_abi has no kAbiVersion".to_string())?;
    let count = value
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| "native_abi has no count".to_string())?;
    let sha256 = value
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "native_abi has no sha256".to_string())?
        .to_string();
    let headers = value
        .get("headers")
        .and_then(Value::as_object)
        .ok_or_else(|| "native_abi has no headers".to_string())?
        .iter()
        .filter_map(|(name, digest)| {
            digest
                .as_str()
                .map(|digest| (name.clone(), digest.to_string()))
        })
        .collect::<BTreeMap<_, _>>();
    Ok(AbiSection {
        source: "nxrecomp_headers".into(),
        version,
        k_abi_version,
        headers,
        count,
        sha256,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LinkObjectIdentity {
    pub module: String,
    pub stem: String,
    pub identity_key: String,
    pub object_sha256: String,
    pub object_size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LinkHashInput {
    pub schema: String,
    pub game: String,
    pub target: String,
    pub cpu: String,
    pub compiler: CompilerIdentity,
    pub flags: Vec<String>,
    pub defines: Vec<String>,
    pub include_roots: Vec<String>,
    pub objects: Vec<LinkObjectIdentity>,
    pub stub_sha256: String,
    pub runtime_dll_sha256: String,
    pub runtime_import_lib_sha256: String,
    pub abi_sha256: String,
    pub abi_version: u64,
    pub k_abi_version: u64,
    pub runtime_abi_version: u64,
    pub lift_tool: String,
    pub lift_modules: BTreeMap<String, String>,
}

fn link_hash_v2(input: &LinkHashInput) -> String {
    let text = serde_json::to_string(input).expect("link hash input serializes");
    let mut hasher = Sha256::new();
    hasher.update(b"native-windows-link-v2\n");
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Executable link identity: the same components as [`link_hash_v2`] without the runtime DLL
/// bytes. The executable imports the runtime only through the import library, so a package update
/// that changes only the DLL/map can publish the new runtime and manifest while preserving the
/// verified boot executable and its artifact identity.
fn executable_link_hash(input: &LinkHashInput) -> String {
    let mut executable = input.clone();
    executable.runtime_dll_sha256.clear();
    let text = serde_json::to_string(&executable).expect("executable link input serializes");
    let mut hasher = Sha256::new();
    hasher.update(b"native-windows-executable-link-v1\n");
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Every parseable native Windows manifest copy the install already carries, in recovery order:
/// the native manifest file, the transactional link record, then the embedded copy in the shared
/// install manifest. Duplicates with the same identity are collapsed.
fn installed_manifest_candidates(
    install_root: &Path,
) -> Vec<(WindowsInstallManifest, &'static str)> {
    let mut out: Vec<(WindowsInstallManifest, &'static str)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |manifest: WindowsInstallManifest, source: &'static str| {
        let key = format!(
            "{}:{}:{}",
            manifest.game, manifest.link, manifest.artifact.sha256
        );
        if !seen.contains(&key) {
            seen.push(key);
            out.push((manifest, source));
        }
    };
    if let Ok(bytes) =
        fs::read(install_root.join(crate::platform::manifests::NATIVE_WINDOWS_MANIFEST_REL))
    {
        if let Ok(manifest) = WindowsInstallManifest::parse(&bytes) {
            push(manifest, "native manifest");
        }
    }
    if let Ok(bytes) = fs::read(install_root.join(WINDOWS_LINK_RECORD_REL)) {
        if let Ok(manifest) = WindowsInstallManifest::parse(&bytes) {
            push(manifest, "link record");
        }
    }
    if let Ok(bytes) = fs::read(install_root.join("build/install-manifest.json")) {
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(embedded) = value.get(WINDOWS_SHARED_NATIVE_MANIFEST_KEY) {
                if let Ok(bytes) = serde_json::to_vec(embedded) {
                    if let Ok(manifest) = WindowsInstallManifest::parse(&bytes) {
                        push(manifest, "shared manifest record");
                    }
                }
            }
        }
    }
    out
}

fn manifest_artifact_verified(
    install_root: &Path,
    game: GameKind,
    manifest: &WindowsInstallManifest,
) -> bool {
    if manifest.game != manifest_game(game) {
        return false;
    }
    let expected_path = format!("{}.exe", game.profile().executable);
    if manifest.artifact.path != expected_path {
        return false;
    }
    let executable = install_root.join(&expected_path);
    let Ok(metadata) = fs::metadata(&executable) else {
        return false;
    };
    if metadata.len() != manifest.artifact.size {
        return false;
    }
    let Ok(actual_sha) = sha256_file_stream(&executable) else {
        return false;
    };
    if !actual_sha.eq_ignore_ascii_case(&manifest.artifact.sha256) {
        return false;
    }
    let Ok(identity) = SystemHostFs.pe_identity(&executable) else {
        return false;
    };
    if !identity.is_pe32_plus_x64()
        || identity.high_entropy_va
        || identity.format != manifest.artifact.format
        || identity.machine_hex() != manifest.artifact.machine
    {
        return false;
    }
    let expected_subsystem = match manifest.artifact.subsystem.as_str() {
        "console" => 3,
        "windows" => 2,
        _ => return false,
    };
    identity.subsystem == expected_subsystem && forbidden_boot_crt_import(&identity).is_none()
}

fn manifest_lift_matches_inputs(
    manifest: &WindowsInstallManifest,
    current: &crate::setup::native_artifacts::LiftInputs,
    game: GameKind,
) -> bool {
    manifest.lift.tool == current.tool
        && game.profile().modules.iter().all(|module| {
            manifest
                .lift
                .modules
                .get(*module)
                .is_some_and(|hash| current.modules.get(*module) == Some(hash))
        })
}

fn recover_windows_install_manifest_with(
    install_root: &Path,
    game: GameKind,
    package: Option<(&Path, &WindowsPackageManifest)>,
) -> Result<WindowsInstallManifest, String> {
    let profile = game.profile();
    let exefs = crate::setup::exefs_input::resolve_with(install_root, profile.modules)
        .map_err(|error| format!("the ExeFS input is unreadable ({error})"))?;
    let app = install_root.join(WINDOWS_APP_REL);
    let sites = install_root.join(WINDOWS_SITES_REL);
    let current_lift = windows_lift_inputs_hash(&app, &exefs.path, &sites, game);
    let current_package = match package {
        Some((package_root, package)) => {
            Some(package_identity(package_root, package, game, install_root)?)
        }
        None => None,
    };
    let mut reasons = Vec::new();
    for (manifest, source) in installed_manifest_candidates(install_root) {
        if !manifest_artifact_verified(install_root, game, &manifest) {
            reasons.push(format!("{source}: executable artifact does not match"));
            continue;
        }
        if let Err(error) = manifest.verify_on_disk(install_root) {
            reasons.push(format!("{source}: {error}"));
            continue;
        }
        if !manifest_lift_matches_inputs(&manifest, &current_lift, game) {
            reasons.push(format!("{source}: recorded lift is not current"));
            continue;
        }
        if let Some(current) = current_package.as_ref() {
            let Some(recorded) = manifest.package.as_ref() else {
                reasons.push(format!("{source}: package identity record is missing"));
                continue;
            };
            if let Some(detail) = package_detail(current, recorded) {
                reasons.push(format!("{source}: {detail}"));
                continue;
            }
        }
        return Ok(manifest);
    }
    if reasons.is_empty() {
        reasons.push("no native manifest, link record or embedded manifest copy exists".into());
    }
    Err(format!(
        "no verified native Windows install record is recoverable: {}",
        reasons.join("; ")
    ))
}

/// Reconstruct the native install manifest deterministically from the verified executable,
/// runtime files, lift inputs and package identity. A missing or corrupt manifest file is
/// recoverable when one of the recorded copies (native manifest, transactional link record or
/// shared manifest) still matches every current identity; otherwise this refuses.
pub fn recover_windows_install_manifest(
    install_root: &Path,
    game: GameKind,
) -> Result<WindowsInstallManifest, String> {
    let context = discover_package_context();
    let package = context
        .as_ref()
        .map(|(root, manifest)| (root.as_path(), manifest));
    recover_windows_install_manifest_with(install_root, game, package)
}

/// Return the previous artifact section when the installed executable is still the verified
/// artifact these exact executable link inputs produced. The proof may come from the native
/// manifest, the transactional link record or the shared manifest's embedded copy so a missing or
/// corrupt manifest file is repaired without relinking.
/// A previous manifest carries syntax-recorded identities whose object and include-root paths
/// may still name the package directory the installation was built from. Rebuild the exact link
/// input those stored paths described so the verified executable can be reused after a package
/// relocation or a compatible runtime-DLL-only update; every object must come from a validated
/// legacy marker from the same root layout.
fn legacy_link_input_for_objects(
    link_input: &LinkHashInput,
    objects: &[CompiledObject],
) -> Option<LinkHashInput> {
    let base_include_roots = objects.first()?.legacy.as_ref()?.base_include_roots.clone();
    if base_include_roots.len() < 2 {
        return None;
    }
    let mut legacy_objects = Vec::with_capacity(objects.len());
    for object in objects {
        let legacy = object.legacy.as_ref()?;
        if legacy.base_include_roots != base_include_roots {
            return None;
        }
        legacy_objects.push(LinkObjectIdentity {
            module: object.module.clone(),
            stem: object.stem.clone(),
            identity_key: legacy.identity_key.clone(),
            object_sha256: object.object_sha256.clone(),
            object_size: object.object_size,
        });
    }
    let mut legacy = link_input.clone();
    legacy.include_roots = base_include_roots;
    legacy.objects = legacy_objects;
    Some(legacy)
}

fn reusable_executable_artifact(
    install_root: &Path,
    game: GameKind,
    expected_executable_link: &str,
    link_input: &LinkHashInput,
    objects: &[CompiledObject],
) -> Option<(ArtifactSection, String)> {
    let legacy_input = legacy_link_input_for_objects(link_input, objects);
    installed_manifest_candidates(install_root)
        .into_iter()
        .find_map(|(manifest, source)| {
            if manifest.game != manifest_game(game)
                || !manifest_artifact_verified(install_root, game, &manifest)
            {
                return None;
            }
            if manifest
                .executable_link
                .as_deref()
                .is_some_and(|recorded| recorded.eq_ignore_ascii_case(expected_executable_link))
            {
                return Some((
                    manifest.artifact.clone(),
                    "the executable link inputs are unchanged".to_string(),
                ));
            }
            let legacy = legacy_input.as_ref()?;
            if let Some(recorded) = manifest.executable_link.as_deref() {
                if recorded.eq_ignore_ascii_case(&executable_link_hash(legacy)) {
                    return Some((
                        manifest.artifact.clone(),
                        format!(
                            "the recorded executable link identity ({source}) still matches after migrating the package path labels; only the runtime DLL bytes may differ"
                        ),
                    ));
                }
            } else {
                let mut with_recorded_runtime = legacy.clone();
                with_recorded_runtime.runtime_dll_sha256 = manifest.runtime.dll.sha256.clone();
                if manifest
                    .link
                    .eq_ignore_ascii_case(&link_hash_v2(&with_recorded_runtime))
                {
                    return Some((
                        manifest.artifact.clone(),
                        format!(
                            "the legacy link record ({source}) proves every executable input except the runtime DLL bytes is unchanged"
                        ),
                    ));
                }
            }
            None
        })
}

/// The pre-v2 link digest. Legacy adoption accepts only a previous manifest whose link equals
/// this exact formula for the current lift, stub, runtime import library and ABI.
fn legacy_link_hash_v1(
    lift: &crate::setup::native_artifacts::LiftInputs,
    stub: &str,
    runtime_lib: &str,
    abi: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"native-windows-link-v1\n");
    hasher.update(WINDOWS_CPU_VARIANT.as_bytes());
    hasher.update(b"\n");
    hasher.update(lift.tool.as_bytes());
    hasher.update(b"\n");
    for (module, hash) in &lift.modules {
        hasher.update(module.as_bytes());
        hasher.update(b"=");
        hasher.update(hash.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(stub.as_bytes());
    hasher.update(b"\n");
    hasher.update(runtime_lib.as_bytes());
    hasher.update(b"\n");
    hasher.update(abi.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Compile defines used by the native-windows-link-v1 era. The v1 digest did not record flags or
/// defines; markerless objects from such a link can only be adopted while the current compile
/// policy still matches the policy that produced them.
const LEGACY_V1_COMPILE_DEFINES: [&str; 1] = ["-DNX_INLINE_INDIRECT"];

fn legacy_adoption_eligible(
    install_root: &Path,
    game: GameKind,
    lift: &crate::setup::native_artifacts::LiftInputs,
    stub_sha: &str,
    runtime_lib_sha: &str,
    abi: &AbiSection,
) -> bool {
    if !compile_defines()
        .iter()
        .map(String::as_str)
        .eq(LEGACY_V1_COMPILE_DEFINES.iter().copied())
    {
        return false;
    }
    let manifest_path = install_root
        .join("build")
        .join("native-windows")
        .join("install-manifest.json");
    let Ok(bytes) = fs::read(&manifest_path) else {
        return false;
    };
    let Ok(manifest) = WindowsInstallManifest::parse(&bytes) else {
        return false;
    };
    if manifest.game != manifest_game(game) {
        return false;
    }
    if !manifest.stub.eq_ignore_ascii_case(stub_sha)
        || !manifest
            .runtime
            .import_lib
            .sha256
            .eq_ignore_ascii_case(runtime_lib_sha)
        || !manifest.abi.sha256.eq_ignore_ascii_case(&abi.sha256)
    {
        return false;
    }
    let expected_link = legacy_link_hash_v1(lift, stub_sha, runtime_lib_sha, &abi.sha256);
    if !manifest.link.eq_ignore_ascii_case(&expected_link) {
        return false;
    }
    let expected_exe = install_root.join(format!("{}.exe", game.profile().executable));
    if install_root.join(&manifest.artifact.path) != expected_exe {
        return false;
    }
    let Ok(metadata) = fs::metadata(&expected_exe) else {
        return false;
    };
    if metadata.len() != manifest.artifact.size {
        return false;
    }
    let Ok(actual_sha) = sha256_file_stream(&expected_exe) else {
        return false;
    };
    if !actual_sha.eq_ignore_ascii_case(&manifest.artifact.sha256) {
        return false;
    }
    let Ok(identity) = SystemHostFs.pe_identity(&expected_exe) else {
        return false;
    };
    if !identity.is_pe32_plus_x64()
        || identity.high_entropy_va
        || identity.format != manifest.artifact.format
        || identity.machine_hex() != manifest.artifact.machine
    {
        return false;
    }
    let expected_subsystem = match manifest.artifact.subsystem.as_str() {
        "console" => 3,
        "windows" => 2,
        _ => return false,
    };
    if identity.subsystem != expected_subsystem || forbidden_boot_crt_import(&identity).is_some() {
        return false;
    }
    true
}

#[derive(Debug)]
struct PublishedFile {
    target: PathBuf,
    backup: Option<PathBuf>,
}

fn rollback_published(published: &[PublishedFile]) -> Vec<String> {
    let mut errors = Vec::new();
    for item in published.iter().rev() {
        match &item.backup {
            Some(backup) => match fs::read(backup) {
                Ok(bytes) => {
                    if let Err(error) = SystemHostFs.atomic_write(&item.target, &bytes) {
                        errors.push(format!("{}: {error}", item.target.display()));
                    }
                }
                Err(error) => errors.push(format!(
                    "could not read backup {}: {error}",
                    backup.display()
                )),
            },
            None => {
                if item.target.exists() {
                    if let Err(error) = fs::remove_file(&item.target) {
                        errors.push(format!(
                            "could not remove {}: {error}",
                            item.target.display()
                        ));
                    }
                }
            }
        }
    }
    errors
}

fn files_equal(left: &Path, right: &Path) -> std::io::Result<bool> {
    let left_metadata = fs::metadata(left)?;
    let right_metadata = fs::metadata(right)?;
    if left_metadata.len() != right_metadata.len() {
        return Ok(false);
    }
    let mut left_file = File::open(left)?;
    let mut right_file = File::open(right)?;
    let mut left_buffer = [0_u8; 64 * 1024];
    let mut right_buffer = [0_u8; 64 * 1024];
    loop {
        let left_read = left_file.read(&mut left_buffer)?;
        let right_read = right_file.read(&mut right_buffer)?;
        if left_read != right_read {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
        if left_buffer[..left_read] != right_buffer[..right_read] {
            return Ok(false);
        }
    }
}

fn publish_generation(
    targets: &[(PathBuf, PathBuf)],
    backup_dir: &Path,
    cancel: &CancelToken,
) -> Result<Vec<PublishedFile>, String> {
    fs::create_dir_all(backup_dir)
        .map_err(|error| format!("could not create {}: {error}", backup_dir.display()))?;
    let mut backups: Vec<Option<PathBuf>> = vec![None; targets.len()];
    let mut pending: Vec<usize> = Vec::new();
    for (index, (staged, target)) in targets.iter().enumerate() {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
        }
        if target.is_file() {
            if files_equal(staged, target).unwrap_or(false) {
                continue;
            }
            let path = backup_dir.join(format!("backup-{index}"));
            fs::copy(target, &path)
                .map_err(|error| format!("could not back up {}: {error}", target.display()))?;
            backups[index] = Some(path);
            pending.push(index);
        } else if target.exists() {
            return Err(format!(
                "{} exists and is not a regular file",
                target.display()
            ));
        } else {
            pending.push(index);
        }
    }
    let mut published: Vec<PublishedFile> = Vec::with_capacity(pending.len());
    for index in pending {
        let (staged, target) = &targets[index];
        if cancel.is_cancelled() {
            let errors = rollback_published(&published);
            let suffix = if errors.is_empty() {
                "the previous generation was restored".to_string()
            } else {
                format!("rollback failed for: {}", errors.join("; "))
            };
            return Err(format!(
                "interrupted while publishing the linked generation; {suffix}"
            ));
        }
        match SystemHostFs.atomic_replace(staged, target) {
            Ok(()) => published.push(PublishedFile {
                target: target.clone(),
                backup: backups[index].clone(),
            }),
            Err(error) => {
                let errors = rollback_published(&published);
                let suffix = if errors.is_empty() {
                    "the previous generation was restored".to_string()
                } else {
                    format!("rollback failed for: {}", errors.join("; "))
                };
                return Err(format!(
                    "could not publish {}: {error}; {suffix}",
                    target.display()
                ));
            }
        }
    }
    Ok(published)
}

fn updated_shared_manifest_bytes(
    install_root: &Path,
    link_hash: &str,
    executable_link: &str,
    runtime_dlls: &[String],
    lift: &crate::setup::native_artifacts::LiftInputs,
    manifest: &WindowsInstallManifest,
) -> Result<Vec<u8>, String> {
    let path = install_root.join("build").join("install-manifest.json");
    let mut value = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| serde_json::json!({}))
        }
        Err(_) => serde_json::json!({}),
    };
    if !value.is_object() {
        value = serde_json::json!({});
    }
    let object = value.as_object_mut().expect("checked object");
    object
        .entry("version")
        .or_insert_with(|| Value::from(crate::setup::manifest::MANIFEST_VERSION));
    object.insert("link".into(), Value::String(link_hash.to_string()));
    object.insert(
        "executable_link".into(),
        Value::String(executable_link.to_string()),
    );
    object.insert(
        "runtime_dlls".into(),
        serde_json::to_value(runtime_dlls).map_err(|error| error.to_string())?,
    );
    // Keep the shared manifest a complete repair source when either manifest file is lost. The
    // shared lift record keeps the full module map `lift_inputs_hash` produces; the native
    // manifest stores the title's profile subset.
    object.insert(
        "lift".into(),
        serde_json::to_value(lift).map_err(|error| error.to_string())?,
    );
    object.insert(
        WINDOWS_SHARED_NATIVE_MANIFEST_KEY.into(),
        serde_json::to_value(manifest).map_err(|error| error.to_string())?,
    );
    let text = serde_json::to_string_pretty(&value)
        .map_err(|error| format!("could not serialize {}: {error}", path.display()))?;
    let mut bytes = text.into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

fn collect_lift_sources(lift_root: &Path, modules: &[&str]) -> Result<Vec<PathBuf>, String> {
    if !lift_root.is_dir() {
        return Err(format!(
            "{} is missing; run the lift step first",
            lift_root.display()
        ));
    }
    let mut unexpected = Vec::new();
    for entry in fs::read_dir(lift_root)
        .map_err(|error| format!("could not list {}: {error}", lift_root.display()))?
    {
        let entry =
            entry.map_err(|error| format!("could not list {}: {error}", lift_root.display()))?;
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !modules.contains(&name.as_str()) {
                unexpected.push(name);
            }
        }
    }
    if !unexpected.is_empty() {
        unexpected.sort();
        return Err(format!(
            "{} contains module directories outside the title profile: {}; the lift does not match this game",
            lift_root.display(),
            unexpected.join(", ")
        ));
    }
    let mut sources = Vec::new();
    for module in modules {
        let dir = lift_root.join(module);
        if !dir.is_dir() {
            return Err(format!(
                "{} is missing; run the lift step first",
                dir.display()
            ));
        }
        let main = dir.join(format!("module_{module}.cpp"));
        if !main.is_file() {
            return Err(format!(
                "{} is missing; the lift is incomplete",
                main.display()
            ));
        }
        let entries = fs::read_dir(&dir)
            .map_err(|error| format!("could not list {}: {error}", dir.display()))?;
        let mut module_sources: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("cpp"))
            })
            .collect();
        module_sources.sort_by(|left, right| {
            left.as_os_str()
                .as_encoded_bytes()
                .cmp(right.as_os_str().as_encoded_bytes())
        });
        sources.extend(module_sources);
    }
    Ok(sources)
}

fn parse_undefined_symbols(stderr: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        for marker in ["undefined symbol: ", "undefined reference to `"] {
            if let Some(rest) = trimmed.split(marker).nth(1) {
                let name = rest
                    .trim()
                    .trim_end_matches('\'')
                    .trim_end_matches('`')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
                if !name.is_empty() {
                    names.insert(name);
                }
            }
        }
    }
    names.into_iter().collect()
}

/// True when the recorded `lift` entry in `build/install-manifest.json` still equals the lift
/// recomputed from the current ExeFS input, staged sites and installed lifter.
pub fn lift_recorded_current(install_root: &Path, game: GameKind) -> bool {
    let profile = game.profile();
    let Ok(recorded) = read_lift(install_root) else {
        return false;
    };
    let Ok(exefs) = crate::setup::exefs_input::resolve_with(install_root, profile.modules) else {
        return false;
    };
    let app = install_root.join(WINDOWS_APP_REL);
    let sites = install_root.join(WINDOWS_SITES_REL);
    windows_lift_inputs_hash(&app, &exefs.path, &sites, game) == recorded
}

fn lift_package_current_with(
    install_root: &Path,
    game: GameKind,
    package: Option<(&Path, &WindowsPackageManifest)>,
) -> bool {
    let Some((package_root, package)) = package else {
        return true;
    };
    let Ok(current) = package_identity(package_root, package, game, install_root) else {
        return false;
    };
    // The recorded shared lift already fingerprints the installed nxrecomp sources, ExeFS and
    // site files. A managed-payload refresh that leaves the nxrecomp tool sources unchanged does
    // not invalidate the lift, and an installation written before the package identity record
    // uses the same installed evidence. A recorded package identity still has to agree with the
    // package's site lists, so a site change is never accepted from a manifest written before
    // the new site lists were lifted; the installed site files must agree as well.
    let package_records: Vec<_> = installed_manifest_candidates(install_root)
        .into_iter()
        .filter(|(manifest, _)| manifest.game == manifest_game(game))
        .filter_map(|(manifest, _)| manifest.package)
        .collect();
    if !package_records.is_empty()
        && !package_records.iter().any(|recorded| {
            recorded
                .site_lists_digest
                .eq_ignore_ascii_case(&current.site_lists_digest)
        })
    {
        return false;
    }
    if package_site_source(package_root, game).is_some() {
        match site_lists_digest(&install_root.join(WINDOWS_SITES_REL)) {
            Ok(installed) if installed.eq_ignore_ascii_case(&current.site_lists_digest) => {}
            _ => return false,
        }
    }
    true
}

fn lift_complete_with(
    install_root: &Path,
    game: GameKind,
    package: Option<(&Path, &WindowsPackageManifest)>,
) -> bool {
    let profile = game.profile();
    let lift_root = install_root.join("build").join("lift");
    if !profile.modules.iter().all(|module| {
        lift_root
            .join(module)
            .join(format!("module_{module}.cpp"))
            .is_file()
    }) {
        return false;
    }
    lift_recorded_current(install_root, game)
        && lift_package_current_with(install_root, game, package)
}

/// True when the install's `build/lift` is complete, still matches the current ExeFS input,
/// staged sites and installed lifter, and matches the discoverable package's site and payload
/// identity.
pub fn lift_complete(install_root: &Path, game: GameKind) -> bool {
    let context = discover_package_context();
    let package = context
        .as_ref()
        .map(|(root, manifest)| (root.as_path(), manifest));
    lift_complete_with(install_root, game, package)
}

/// [`lift_complete`] for an explicit package root (`None` keeps the installed-only contract).
pub fn lift_complete_at(install_root: &Path, game: GameKind, package_root: Option<&Path>) -> bool {
    if let Some(root) = package_root {
        let Ok(manifest) = read_package_manifest(root) else {
            return false;
        };
        lift_complete_with(install_root, game, Some((root, &manifest)))
    } else {
        let context = discover_package_context();
        let package = context
            .as_ref()
            .map(|(root, manifest)| (root.as_path(), manifest));
        lift_complete_with(install_root, game, package)
    }
}

pub fn link_complete(install_root: &Path, game: GameKind) -> bool {
    crate::platform::native_windows::native_ready(install_root, game)
}

/// The Setup link-reuse predicate: the linked PE verifies, the complete lift is current, the
/// native manifest's recorded lift still names the current lifter and profile module hashes, and
/// the installed artifacts match the discoverable package identity.
/// A stale executable linked from an older lift is never reused after a lift changed.
pub fn link_current(install_root: &Path, game: GameKind) -> bool {
    if !link_complete(install_root, game) || !lift_complete(install_root, game) {
        return false;
    }
    let Ok(manifest) = crate::platform::persistence::read_windows_install_manifest(install_root)
    else {
        return false;
    };
    if manifest.game != manifest_game(game) {
        return false;
    }
    let Ok(exefs) = crate::setup::exefs_input::resolve_with(install_root, game.profile().modules)
    else {
        return false;
    };
    let app = install_root.join(WINDOWS_APP_REL);
    let sites = install_root.join(WINDOWS_SITES_REL);
    let current = windows_lift_inputs_hash(&app, &exefs.path, &sites, game);
    manifest_lift_matches_inputs(&manifest, &current, game)
}

pub fn done_complete(install_root: &Path, game: GameKind) -> bool {
    install_root.join("nxrt.ini").is_file() && link_current(install_root, game)
}

/// The shader layout of a native Windows install: the shared resolver with the Windows runtime
/// discovery inbox and log folder.
pub fn shader_layout(install_root: &Path, game: GameKind) -> Result<ArchiveShaderLayout, String> {
    ArchiveShaderLayout::for_target(
        game,
        install_root,
        crate::runtime::BuildTarget::WindowsNative,
    )
}

/// The runtime working directory of a native Windows install. Every title runs Play and the
/// headless preparation from the install root, so relative `[nvn] pipeline_keys` and
/// `pipeline_cache` paths resolve there.
pub fn prepare_layout(
    install_root: &Path,
    game: GameKind,
) -> crate::setup::prepare_signature::PrepareLayout {
    let mut layout = crate::setup::prepare_signature::PrepareLayout::for_work_dir(install_root);
    if game == GameKind::Xc2 {
        // A signature written before the install-root working directory was passed to the shared
        // helper named `work/native/pipeline_keys.bin`. Accept that recorded path only for the
        // same configured key file; a changed key path still invalidates the preparation.
        layout = layout.with_legacy_work_dir(install_root.join("work").join("native"));
    }
    // The Windows runtime loads its title DLL beside the executable, so the executable bytes
    // alone do not identify the preparation inputs. Use the installed manifest's recorded DLL
    // hash (a cheap read) instead of hashing the 16 MB DLL on every readiness refresh.
    if let Ok(manifest) = crate::platform::persistence::read_windows_install_manifest(install_root)
    {
        if manifest.game == manifest_game(game) {
            layout = layout.with_runtime_library(format!("sha256:{}", manifest.runtime.dll.sha256));
        }
    }
    layout
}

/// Whether the shader step may certify a native Windows install.
///
/// It is the shared lifecycle predicate with the Windows `.exe`, shader layout and working
/// directory: the translated cache is complete and the pipeline preparation is playable for this
/// executable, including compatible Play growth and pending optional prewarm.
pub fn shaders_complete(install_root: &Path, game: GameKind) -> bool {
    if package_shader_stale_detail(install_root, game).is_some() {
        return false;
    }
    let Ok(layout) = shader_layout(install_root, game) else {
        return false;
    };
    let executable = native_executable(install_root, game);
    let prepare = self::prepare_layout(install_root, game);
    crate::setup::archive_shaders::native_shaders_step_complete_with_layout(
        game,
        &layout,
        &executable,
        &prepare,
    )
}

/// The pipeline-preparation state the GUI shows for a native Windows install.
pub fn shader_readiness(
    install_root: &Path,
    game: GameKind,
) -> crate::setup::prepare_signature::PrepareReadiness {
    if let Some(detail) = package_shader_stale_detail(install_root, game) {
        return crate::setup::prepare_signature::PrepareReadiness::Stale(detail);
    }
    let layout = match shader_layout(install_root, game) {
        Ok(layout) => layout,
        Err(detail) => {
            return crate::setup::prepare_signature::PrepareReadiness::InvalidState(detail)
        }
    };
    let executable = native_executable(install_root, game);
    let prepare = self::prepare_layout(install_root, game);
    crate::setup::archive_shaders::native_shaders_ready_with_layout(
        game,
        &layout,
        &executable,
        &prepare,
    )
}

/// The boot executable the link step writes for `game`.
pub fn native_executable(install_root: &Path, game: GameKind) -> PathBuf {
    install_root.join(format!("{}.exe", game.profile().executable))
}

const STUB_TEMPLATE: &str = r#"// SPDX-License-Identifier: GPL-3.0-or-later
// The executable half of the release split. The runtime DLL owns the boot body; this stub hands
// it the module table built from the lifted modules and passes the original Unicode command line
// through as UTF-8. Generated by the launcher's native Windows Setup.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <shellapi.h>

#include <cstdint>
#include <string>
#include <vector>

#include <nxrecomp/ctx.h>
#include <nxrt/rt_abi.h>

struct ModEntry {
    const char *file;
    const NxModule *nx;
    const uint32_t *abi;
};

NXRT_RUNTIME_ABI(@PREFIX@);

@EXTERNS@
static const ModEntry kModules[] = {
@TABLE@};

static std::string utf8(const wchar_t *text) {
    if (!text) return {};
    const int need = WideCharToMultiByte(CP_UTF8, 0, text, -1, nullptr, 0, nullptr, nullptr);
    if (need <= 0) return {};
    std::string out(static_cast<size_t>(need), '\0');
    WideCharToMultiByte(CP_UTF8, 0, text, -1, out.data(), need, nullptr, nullptr);
    out.resize(static_cast<size_t>(need - 1));
    return out;
}

int main() {
    int count = 0;
    LPWSTR *wide = CommandLineToArgvW(GetCommandLineW(), &count);
    std::vector<std::string> storage;
    std::vector<char *> argv;
    if (wide) {
        storage.reserve(static_cast<size_t>(count));
        for (int index = 0; index < count; ++index) storage.push_back(utf8(wide[index]));
        LocalFree(wide);
    }
    argv.reserve(storage.size());
    for (std::string &argument : storage) argv.push_back(argument.data());
    @PREFIX@_rt_set_modules(kModules, static_cast<int>(sizeof(kModules) / sizeof(kModules[0])));
    return @PREFIX@_rt_main(static_cast<int>(argv.size()), argv.data());
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::manifests::{
        NoticedDigest, NoticedPath, PackageHarness, PackageLauncher, PackageNotices,
        PackageRuntimeSources, PackageWindowsRuntime, RuntimeNativeNotices,
    };

    fn temp(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "xc2-win-setup-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn module_table_order_puts_rtld_first_and_matches_each_profile() {
        assert_eq!(
            module_table_order(GameKind::Xc2),
            ["rtld", "main", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "sdk"]
        );
        assert_eq!(
            module_table_order(GameKind::Xcx),
            ["rtld", "main", "subsdk0", "sdk"]
        );
        for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
            assert_eq!(module_table_order(game).len(), game.profile().modules.len());
            assert_eq!(module_table_order(game)[0], "rtld");
        }
    }

    #[test]
    fn every_title_requires_its_own_entry_points() {
        for (game, prefix) in [
            (GameKind::Xc2, "xc2"),
            (GameKind::Xc3, "xc3"),
            (GameKind::Xc1, "xc1"),
            (GameKind::Xcx, "xcx"),
        ] {
            let required = required_runtime_exports(title_prefix(game));
            assert_eq!(required.len(), 18);
            assert!(required.contains(&format!("{prefix}_rt_main")));
            assert!(required.contains(&"host_import".to_string()));
        }
    }

    #[test]
    fn high_entropy_offset_and_clear_round_trip() {
        let root = temp("pe");
        let path = root.join("boot.exe");
        let mut bytes = vec![0_u8; 512];
        bytes[0..2].copy_from_slice(b"MZ");
        let e_lfanew = 0x80_u32;
        bytes[0x3c..0x40].copy_from_slice(&e_lfanew.to_le_bytes());
        bytes[e_lfanew as usize..e_lfanew as usize + 4].copy_from_slice(b"PE\0\0");
        let optional = e_lfanew as usize + 24;
        bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
        let dllchar = optional + 70;
        bytes[dllchar..dllchar + 2].copy_from_slice(&0x8160_u16.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert_eq!(high_entropy_va_offset(&bytes).unwrap(), dllchar);
        assert!(clear_high_entropy_va(&path).unwrap());
        let rewritten = fs::read(&path).unwrap();
        let value = u16::from_le_bytes([rewritten[dllchar], rewritten[dllchar + 1]]);
        assert_eq!(value & 0x20, 0);
        assert!(!clear_high_entropy_va(&path).unwrap());
    }

    #[test]
    fn high_entropy_offset_refuses_a_non_pe32_plus_header() {
        let mut bytes = vec![0_u8; 512];
        bytes[0..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x80 + 24..0x80 + 26].copy_from_slice(&0x10b_u16.to_le_bytes());
        assert!(high_entropy_va_offset(&bytes).is_err());
    }

    #[test]
    fn map_sanitizer_drops_build_paths_and_is_idempotent() {
        let text =
            " 0001:00000000       foo  0000000180000000     libcmt:D:\\a\\_work\\1\\obj\\foo.obj\n\
 0001:00000010       bar  0000000180000010     /build/out/bar.obj\n";
        let (sanitized, changed) = sanitize_map_text(text);
        assert!(changed);
        assert!(!sanitized.contains("D:\\"));
        assert!(!sanitized.contains("/build/"));
        assert!(sanitized.contains("libcmt:foo.obj"));
        assert!(sanitized.contains("bar.obj"));
        let (again, changed_again) = sanitize_map_text(&sanitized);
        assert!(!changed_again);
        assert_eq!(again, sanitized);
    }

    #[test]
    fn import_library_reader_ignores_the_linker_members_and_strips_the_imp_prefix() {
        let lib = build_import_library(&["xc2_rt_main", "xc2_rt_set_modules", "host_import"]);
        let exports = import_library_exports(&lib).unwrap();
        assert_eq!(
            exports,
            ["host_import", "xc2_rt_main", "xc2_rt_set_modules"]
        );
    }

    #[test]
    fn import_library_reader_rejects_a_non_archive() {
        assert!(import_library_exports(b"not an archive").is_err());
    }

    #[test]
    fn required_runtime_exports_name_the_missing_linker_surface() {
        let lib =
            build_import_library(&["xc2_rt_main", "xc2_rt_set_modules", "xc2_rt_build_stamp"]);
        let exports = import_library_exports(&lib).unwrap();
        let required = required_runtime_exports("xc2");
        let missing: Vec<&String> = required
            .iter()
            .filter(|name| !exports.iter().any(|export| export == *name))
            .collect();
        assert!(missing.iter().any(|name| name.as_str() == "host_import"));
        assert!(!missing.iter().any(|name| name.as_str() == "xc2_rt_main"));
    }

    fn build_import_library(names: &[&str]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        out.extend_from_slice(&member("/", &[0_u8; 8]));
        for name in names {
            let mut data = vec![0_u8; 20];
            data[2..4].copy_from_slice(&0xffff_u16.to_le_bytes());
            data[4..6].copy_from_slice(&0_u16.to_le_bytes());
            data[6..8].copy_from_slice(&0x8664_u16.to_le_bytes());
            let size = 20 + name.len() + 1 + 12 + 1 + 4;
            data[12..16].copy_from_slice(&(size as u32).to_le_bytes());
            data.extend_from_slice(name.as_bytes());
            data.push(0);
            data.extend_from_slice(b"xc2_rt.dll\0");
            data.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&member("xc2_rt.dll/", &data));
        }
        out
    }

    fn member(name: &str, data: &[u8]) -> Vec<u8> {
        let mut header = [b' '; 60];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len().min(15)].copy_from_slice(&name_bytes[..name_bytes.len().min(15)]);
        header[16..28].copy_from_slice(b"0           ");
        header[28..34].copy_from_slice(b"0     ");
        header[34..40].copy_from_slice(b"0     ");
        header[40..48].copy_from_slice(b"100644  ");
        let size = format!("{:<10}", data.len());
        header[48..58].copy_from_slice(size.as_bytes());
        header[58..60].copy_from_slice(b"`\n");
        let mut out = header.to_vec();
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    /// A minimal but structurally valid PE32+ x86-64 image without imports or exports.
    fn minimal_pe32_plus() -> Vec<u8> {
        let mut bytes = vec![0_u8; 1024];
        bytes[0..2].copy_from_slice(b"MZ");
        let pe_offset = 0x40_u32;
        bytes[0x3c..0x40].copy_from_slice(&pe_offset.to_le_bytes());
        let coff = pe_offset as usize;
        bytes[coff..coff + 4].copy_from_slice(b"PE\0\0");
        bytes[coff + 4..coff + 6].copy_from_slice(&0x8664_u16.to_le_bytes());
        bytes[coff + 6..coff + 8].copy_from_slice(&1_u16.to_le_bytes());
        bytes[coff + 20..coff + 22].copy_from_slice(&0x00f0_u16.to_le_bytes());
        bytes[coff + 22..coff + 24].copy_from_slice(&0x0022_u16.to_le_bytes());
        let optional = coff + 24;
        bytes[optional..optional + 2].copy_from_slice(&0x20b_u16.to_le_bytes());
        bytes[optional + 60..optional + 64].copy_from_slice(&0x200_u32.to_le_bytes());
        bytes[optional + 68..optional + 70].copy_from_slice(&3_u16.to_le_bytes());
        bytes[optional + 70..optional + 72].copy_from_slice(&0x8160_u16.to_le_bytes());
        bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
        bytes
    }

    fn synthetic_package(root: &Path, exports: &[&str]) -> WindowsPackageManifest {
        let dll = minimal_pe32_plus();
        let lib = build_import_library(exports);
        let map = b" 0001:00000000 foo 0000000180000000 D:\\a\\_work\\1\\obj\\foo.obj\n".to_vec();
        fs::create_dir_all(root.join("share/windows-runtime")).unwrap();
        fs::write(root.join("share/windows-runtime/xc2_rt.dll"), &dll).unwrap();
        fs::write(root.join("share/windows-runtime/xc2_rt.lib"), &lib).unwrap();
        fs::write(root.join("share/windows-runtime/xc2_rt.map"), &map).unwrap();
        let title = PackageRuntimeTitle {
            dll: "share/windows-runtime/xc2_rt.dll".into(),
            import_lib: "share/windows-runtime/xc2_rt.lib".into(),
            map: "share/windows-runtime/xc2_rt.map".into(),
            dll_sha256: sha256_bytes(&dll),
            import_lib_sha256: sha256_bytes(&lib),
            map_sha256: sha256_bytes(&map),
        };
        let mut titles = BTreeMap::new();
        titles.insert("xc2".to_string(), title);
        WindowsPackageManifest {
            schema: 1,
            version: "0.4.0.3".into(),
            platform: "windows-x86_64".into(),
            launcher: PackageLauncher {
                path: "xenoblade-launcher.exe".into(),
                sha256: "0".repeat(64),
            },
            shader_harness: PackageHarness {
                version: "0.3.6-p18".into(),
                contract: 1,
                archive: "share/harness.zip".into(),
                archive_sha256: "0".repeat(64),
                manifest: "share/harness.json".into(),
                manifest_sha256: "0".repeat(64),
                source_digest: "0".repeat(64),
                runtime_identifier: "p18".into(),
                executable: "share/harness".into(),
            },
            runtime_sources: PackageRuntimeSources {
                path: "share/runtime-native".into(),
                digest: "0".repeat(64),
            },
            windows_runtime: PackageWindowsRuntime {
                abi_version: 3,
                titles,
            },
            notices: PackageNotices {
                license: NoticedPath {
                    path: "LICENSE".into(),
                    sha256: "0".repeat(64),
                },
                third_party: NoticedPath {
                    path: "THIRD-PARTY.md".into(),
                    sha256: "0".repeat(64),
                },
                shader_harness_licenses: NoticedDigest {
                    path: "share/harness-licenses".into(),
                    digest: "0".repeat(64),
                },
                runtime_native: RuntimeNativeNotices {
                    license: "share/runtime/LICENSE".into(),
                    third_party: "share/runtime/THIRD-PARTY.md".into(),
                    codec_notices: "share/runtime/CODECS.md".into(),
                },
            },
            python_payload: None,
            toolchain: None,
        }
    }

    #[test]
    fn compile_flags_preserve_the_windows_identity_and_record_linux_differences() {
        assert_eq!(
            compile_flags()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "-target",
                COMPILE_TARGET,
                "-mcpu=x86_64+cx16",
                "-std=c++20",
                "-O1",
                "-w",
                "-fno-exceptions",
                "-fno-rtti",
                "-fno-strict-aliasing",
                "-ffp-contract=off",
                "-fno-math-errno",
                "-fno-threadsafe-statics",
            ]
        );
        assert!(compile_defines().is_empty());
        // Windows uses the exported call_indirect path like the Linux native builds, so
        // -DNX_INLINE_INDIRECT is absent from the lifted compile command. Linux also passes
        // -fno-stack-protector and -fno-pie and omits -fno-threadsafe-statics; those flag
        // differences remain recorded parity candidates. The define change invalidates object
        // markers and link/executable_link identities from the old policy.
        let args = compile_argv(
            &compile_flags(),
            &compile_defines(),
            &[],
            Path::new("unit.o.d"),
            Path::new("unit.cpp"),
            Path::new("unit.o"),
        );
        assert!(!args.iter().any(|arg| arg == "-DNX_INLINE_INDIRECT"));
        let required = required_runtime_exports("xcx");
        for name in [
            "call_indirect",
            "nx_fn_flat",
            "nx_fn_flat_host",
            "nx_fn_flat_n",
        ] {
            assert!(
                required.iter().any(|export| export == name),
                "{name} stays exported by the runtime DLL"
            );
        }
    }

    #[test]
    fn prepare_runtime_stages_the_surface_and_names_every_missing_export() {
        let root = temp("runtime");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let manifest = synthetic_package(&package_root, &["xc2_rt_main", "xc2_rt_set_modules"]);
        let paths = WindowsSetupPaths::new(&install, &package_root);
        let mut log = Vec::new();
        let runtime = prepare_runtime(&paths, &manifest, GameKind::Xc2, &mut log).unwrap();
        assert!(runtime.dll_path.is_file());
        assert!(runtime.lib_path.is_file());
        assert!(!install.join("xc2_rt.dll").exists());
        assert!(!install.join("runtime/xc2_rt.lib").exists());
        assert_eq!(runtime.exports, ["xc2_rt_main", "xc2_rt_set_modules"]);
        assert!(runtime
            .missing_exports
            .iter()
            .any(|name| name == "host_import"));
        assert_eq!(runtime.missing_exports.len(), 16);
        let map = fs::read_to_string(&runtime.map_path).unwrap();
        assert!(!map.contains("D:\\"));
        assert!(map.contains("foo.obj"));
        assert_eq!(runtime.map_sha256, sha256_bytes(map.as_bytes()));
    }

    #[test]
    fn prepare_runtime_reports_no_missing_exports_for_a_complete_surface() {
        let root = temp("runtime-complete");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let names: Vec<String> = required_runtime_exports("xc2");
        let borrowed: Vec<&str> = names.iter().map(String::as_str).collect();
        let manifest = synthetic_package(&package_root, &borrowed);
        let paths = WindowsSetupPaths::new(&install, &package_root);
        let mut log = Vec::new();
        let runtime = prepare_runtime(&paths, &manifest, GameKind::Xc2, &mut log).unwrap();
        assert!(runtime.missing_exports.is_empty());
        assert_eq!(runtime.exports.len(), 18);
    }

    const SYNTHETIC_PAYLOAD_MANIFEST: &str = r#"{
  "schema": 1,
  "kind": "managed-python-payload",
  "version": "3.13.18",
  "platform": "windows-x86_64",
  "machine": "x86_64",
  "bits": 64,
  "abi": "cp313-win_amd64",
  "files": [
    {
      "path": "licenses/PYTHON-PSF.txt",
      "size": 35,
      "sha256": "bb512b598c720ff21bf07872000884d0df9c4f723e1fcbec60ecd1014950c419"
    },
    {
      "path": "tools/python/Lib/a-b.py",
      "size": 4,
      "sha256": "af9d2c92ddc38ca77b3cd29e944c9b61928032808d3a3cb6c3a3c8965067291e"
    },
    {
      "path": "tools/python/Lib/a/b.py",
      "size": 5,
      "sha256": "939d59d1285efa522f3964451c00cbfea1e22d19a6769b9aa00317fecd681e93"
    },
    {
      "path": "tools/python/python.exe",
      "size": 9,
      "sha256": "e71c9742438f181bc4ae373d380b6d0e052edae60482ad89a04a2c5c9f0471f0"
    }
  ],
  "file_count": 4,
  "total_bytes": 53
}
"#;
    const SYNTHETIC_MANIFEST_SHA256: &str =
        "fdf617bcbdcc7d2b9ec66a0b93c7a0498718521f365eae17428c5194694211f7";
    // The builder's tree digest includes every file in the payload, including manifest.json.
    const SYNTHETIC_TREE_DIGEST: &str =
        "d2ca0c4d39c4056d1a0a2860be19be167f467b3ec4cbf03ca818ccf6108c5e75";
    // A digest over the listed files alone, without the manifest.json row.
    const SYNTHETIC_TREE_DIGEST_WITHOUT_MANIFEST: &str =
        "9dd395453c1b77d452b360690eea03645fdc8271e9c6c5c45a14cd779242ae07";
    const SYNTHETIC_LICENSES_DIGEST: &str =
        "cb5da542c60817ef800f14920579209afe70304d38a062c93a2e05cb644f5482";

    fn synthetic_payload(app: &Path) -> PackagePythonPayload {
        fs::create_dir_all(app.join("licenses")).unwrap();
        fs::write(
            app.join("licenses/PYTHON-PSF.txt"),
            b"Python Software Foundation License\n",
        )
        .unwrap();
        fs::create_dir_all(app.join("tools/python/Lib/a")).unwrap();
        fs::write(app.join("tools/python/python.exe"), b"exe-bytes").unwrap();
        fs::write(app.join("tools/python/Lib/a-b.py"), b"dash").unwrap();
        fs::write(app.join("tools/python/Lib/a/b.py"), b"slash").unwrap();
        fs::write(
            app.join("manifest.json"),
            SYNTHETIC_PAYLOAD_MANIFEST.as_bytes(),
        )
        .unwrap();
        PackagePythonPayload {
            version: "3.13.18".into(),
            abi: "cp313-win_amd64".into(),
            archive: "share/python-payload/payload.zip".into(),
            archive_sha256: "0".repeat(64),
            archive_size: 1,
            manifest: "share/python-payload/manifest.json".into(),
            manifest_sha256: SYNTHETIC_MANIFEST_SHA256.into(),
            tree_digest: SYNTHETIC_TREE_DIGEST.into(),
            licenses_digest: SYNTHETIC_LICENSES_DIGEST.into(),
        }
    }

    #[test]
    fn verify_python_payload_accepts_the_canonical_builder_tree_digest() {
        let root = temp("payload-canonical");
        let app = root.join("app");
        let payload = synthetic_payload(&app);
        assert_eq!(
            sha256_bytes(SYNTHETIC_PAYLOAD_MANIFEST.as_bytes()),
            SYNTHETIC_MANIFEST_SHA256
        );
        assert_ne!(
            SYNTHETIC_TREE_DIGEST,
            SYNTHETIC_TREE_DIGEST_WITHOUT_MANIFEST
        );
        assert_eq!(tree_digest(&app).unwrap(), SYNTHETIC_TREE_DIGEST);
        assert_eq!(
            tree_digest(&app.join("licenses")).unwrap(),
            SYNTHETIC_LICENSES_DIGEST
        );
        verify_python_payload(&app, &payload).unwrap();
    }

    #[test]
    fn verify_python_payload_rejects_the_digest_that_omits_manifest_json() {
        let root = temp("payload-old-digest");
        let app = root.join("app");
        let mut payload = synthetic_payload(&app);
        payload.tree_digest = SYNTHETIC_TREE_DIGEST_WITHOUT_MANIFEST.into();
        let error = verify_python_payload(&app, &payload).unwrap_err();
        assert!(error.contains("tree digest"), "{error}");
    }

    #[test]
    fn verify_python_payload_rejects_a_tampered_or_missing_file() {
        let root = temp("payload-tamper");
        let app = root.join("app");
        let payload = synthetic_payload(&app);
        fs::write(app.join("tools/python/Lib/a/b.py"), b"SLASH").unwrap();
        let error = verify_python_payload(&app, &payload).unwrap_err();
        assert!(
            error.contains("a/b.py") && error.contains("sha256"),
            "{error}"
        );

        let root = temp("payload-missing");
        let app = root.join("app");
        let payload = synthetic_payload(&app);
        fs::remove_file(app.join("tools/python/Lib/a-b.py")).unwrap();
        let error = verify_python_payload(&app, &payload).unwrap_err();
        assert!(
            error.contains("a-b.py") && error.contains("missing"),
            "{error}"
        );
    }

    #[test]
    fn verify_python_payload_rejects_wrong_identities_and_a_self_listed_manifest() {
        let root = temp("payload-manifest-hash");
        let app = root.join("app");
        let mut payload = synthetic_payload(&app);
        payload.manifest_sha256 = "0".repeat(64);
        let error = verify_python_payload(&app, &payload).unwrap_err();
        assert!(
            error.contains("does not match the package manifest"),
            "{error}"
        );

        let root = temp("payload-licenses");
        let app = root.join("app");
        let mut payload = synthetic_payload(&app);
        payload.licenses_digest = "0".repeat(64);
        let error = verify_python_payload(&app, &payload).unwrap_err();
        assert!(
            error.contains("licenses") && error.contains("digest"),
            "{error}"
        );

        let root = temp("payload-self-listed");
        let app = root.join("app");
        let mut payload = synthetic_payload(&app);
        let mut manifest: Value =
            serde_json::from_str(SYNTHETIC_PAYLOAD_MANIFEST).expect("synthetic manifest parses");
        manifest["files"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "path": "manifest.json",
                "size": 0,
                "sha256": "0".repeat(64),
            }));
        manifest["file_count"] = serde_json::json!(5);
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        fs::write(app.join("manifest.json"), &manifest_bytes).unwrap();
        payload.manifest_sha256 = sha256_bytes(&manifest_bytes);
        let error = verify_python_payload(&app, &payload).unwrap_err();
        assert!(error.contains("lists manifest.json"), "{error}");
    }

    #[test]
    fn verify_python_payload_ignores_staged_files_and_provision_reuses_the_tree() {
        let root = temp("payload-staged");
        let app = root.join("app");
        let payload = synthetic_payload(&app);
        fs::create_dir_all(app.join("tools/mods")).unwrap();
        fs::write(app.join("tools/mods/exefs_patch.py"), b"# staged\n").unwrap();
        fs::create_dir_all(app.join("xc2/sites")).unwrap();
        fs::write(app.join("xc2/sites/sites-main.txt"), b"0x1 main\n").unwrap();
        fs::write(app.join("tools/windows_lift.py"), b"# lift driver\n").unwrap();
        verify_python_payload(&app, &payload).unwrap();

        let paths = WindowsSetupPaths::new(&root, root.join("package-without-archive"));
        let mut log = Vec::new();
        let provisioned =
            provision_python(&paths, &payload, &CancelToken::new(), &mut log).unwrap();
        assert_eq!(provisioned, app);
        assert!(String::from_utf8_lossy(&log).contains("already installed"));
        assert_eq!(
            fs::read(app.join("tools/mods/exefs_patch.py")).unwrap(),
            b"# staged\n"
        );
    }

    #[test]
    fn packaged_python_payload_provisions_and_reverifies_when_package_root_is_set() {
        let Some(package_root) = std::env::var_os("XC2_WINDOWS_PACKAGE_ROOT") else {
            return;
        };
        let package_root = PathBuf::from(package_root);
        let manifest = read_package_manifest(&package_root).unwrap();
        let inputs = package_inputs(&manifest, GameKind::Xc2).unwrap();
        let install = temp("packaged-payload");
        let paths = WindowsSetupPaths::new(&install, &package_root);
        let cancel = CancelToken::new();
        let mut log = Vec::new();
        let app = provision_python(&paths, &inputs.python, &cancel, &mut log).unwrap();
        assert!(String::from_utf8_lossy(&log).contains("installing the managed Python"));
        verify_python_payload(&app, &inputs.python).unwrap();
        fs::create_dir_all(app.join("tools/mods")).unwrap();
        fs::write(
            app.join("tools/mods/exefs_patch.py"),
            b"# staged after doctor\n",
        )
        .unwrap();
        verify_python_payload(&app, &inputs.python).unwrap();
        let mut second_log = Vec::new();
        let again = provision_python(&paths, &inputs.python, &cancel, &mut second_log).unwrap();
        assert_eq!(again, app);
        assert!(String::from_utf8_lossy(&second_log).contains("already installed"));
        let _ = fs::remove_dir_all(&install);
    }

    /// A minimal but structurally valid win-x64 harness bundle: one top folder, a PE32+ executable
    /// and one data file, with a manifest the package block points at.
    fn harness_fixture(
        package_root: &Path,
        package: &mut WindowsPackageManifest,
        executable_bytes: &[u8],
    ) {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;

        let dir = package_root.join("share").join("shader-harness");
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("spirv-harness-win-x64-0.3.6-p18.zip");
        let file = File::create(&archive).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        writer
            .start_file("dist/spirv_harness.exe", options)
            .unwrap();
        writer.write_all(executable_bytes).unwrap();
        writer.start_file("dist/data.bin", options).unwrap();
        writer.write_all(b"data").unwrap();
        writer.finish().unwrap();

        let manifest = crate::platform::toolchain::HarnessManifestView {
            schema: 1,
            contract: 1,
            version: crate::platform::toolchain::HARNESS_VERSION.into(),
            source_digest: "ab".repeat(32),
            sdk: None,
            build_profile: None,
            framework: None,
            runtime_identifier: "win-x64".into(),
            ryubing_commit: None,
            executable: "spirv_harness.exe".into(),
            executable_sha256: sha256_bytes(executable_bytes),
            files: vec![
                crate::platform::toolchain::HarnessFileEntry {
                    path: "spirv_harness.exe".into(),
                    size: executable_bytes.len() as u64,
                    sha256: sha256_bytes(executable_bytes),
                },
                crate::platform::toolchain::HarnessFileEntry {
                    path: "data.bin".into(),
                    size: 4,
                    sha256: sha256_bytes(b"data"),
                },
            ],
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let manifest_path = dir.join("manifest.json");
        fs::write(&manifest_path, &manifest_bytes).unwrap();

        package.shader_harness = PackageHarness {
            version: manifest.version.clone(),
            contract: 1,
            archive: "share/shader-harness/spirv-harness-win-x64-0.3.6-p18.zip".into(),
            archive_sha256: sha256_bytes(&fs::read(&archive).unwrap()),
            manifest: "share/shader-harness/manifest.json".into(),
            manifest_sha256: sha256_bytes(&manifest_bytes),
            source_digest: manifest.source_digest.clone(),
            runtime_identifier: manifest.runtime_identifier.clone(),
            executable: manifest.executable.clone(),
        };
    }

    fn windows_engine<'a>(
        runner: &'a crate::setup::native_link::SystemRunner,
        install: &Path,
        package_root: &Path,
        package: &WindowsPackageManifest,
        game: GameKind,
    ) -> NativeWindowsSetup<'a> {
        NativeWindowsSetup {
            runner,
            paths: WindowsSetupPaths::new(install, package_root),
            package: package.clone(),
            game,
            jobs: 2,
            jobs_reason: String::new(),
        }
    }

    #[test]
    fn stage_patch_tool_copies_the_upstream_script_into_the_app_tree() {
        let root = temp("patch-tool");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let source = package_root.join("share/runtime-native/vendor/xc2/setup");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("exefs_patch.py"), b"#!/usr/bin/env python3\n").unwrap();
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let app = engine.paths.app();
        let mut log = Vec::new();
        let target = engine.stage_patch_tool(&app, &mut log).unwrap();
        assert_eq!(target, app.join("tools/mods/exefs_patch.py"));
        assert_eq!(
            fs::read(&target).unwrap(),
            b"#!/usr/bin/env python3\n".to_vec()
        );
        // A resumed Setup reuses the staged copy.
        let second = engine.stage_patch_tool(&app, &mut log).unwrap();
        assert_eq!(second, target);
    }

    #[test]
    fn stage_patch_tool_fails_closed_when_the_package_carries_no_script() {
        let root = temp("patch-tool-missing");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let error = engine
            .stage_patch_tool(&engine.paths.app(), &mut Vec::new())
            .unwrap_err();
        assert!(error.contains("ExeFS patch tool"), "{error}");
    }

    #[test]
    fn stage_sites_copies_the_xb2_lists_from_the_package() {
        let root = temp("sites");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let sites = package_root.join("share/runtime-native/targets/xc2ns2/native/sites");
        fs::create_dir_all(&sites).unwrap();
        for name in ["sites-main.txt", "sites-sdk.txt", "sites-rtld.txt"] {
            fs::write(sites.join(name), format!("{name}\n")).unwrap();
        }
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let staged = engine
            .stage_sites(&engine.paths.app(), &mut Vec::new())
            .unwrap();
        for name in ["sites-main.txt", "sites-sdk.txt", "sites-rtld.txt"] {
            assert_eq!(
                fs::read_to_string(staged.join(name)).unwrap(),
                format!("{name}\n")
            );
        }
    }

    #[test]
    fn stage_shader_tools_stages_the_four_scripts_and_resolves_them() {
        let root = temp("shader-tools");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let shader = package_root.join("share/runtime-native/vendor/xc2/tools/shader");
        fs::create_dir_all(shader.join("cache")).unwrap();
        for name in ["build_cache.py", "extract_embedded.py", "ard_index.py"] {
            fs::write(shader.join("cache").join(name), format!("# {name}\n")).unwrap();
        }
        fs::write(shader.join("patch_ds_samplers.py"), b"# patch\n").unwrap();
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let app = engine.paths.app();
        let tools = engine.stage_shader_tools(&app, &mut Vec::new()).unwrap();
        assert_eq!(
            tools.build_cache(),
            app.join("tools/shader/cache/build_cache.py")
        );
        assert_eq!(
            tools.patch_ds_samplers(),
            app.join("tools/shader/patch_ds_samplers.py")
        );
        assert!(tools.extract_embedded().is_file());
        assert!(tools.ard_index().is_file());
    }

    #[test]
    fn stage_pbr_tools_copies_the_package_workbench_scripts_into_app_tools_pbr() {
        let root = temp("pbr-tools");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let pbr = package_root.join("share/runtime-native/tools/pbr");
        fs::create_dir_all(pbr.join("__pycache__")).unwrap();
        fs::write(pbr.join("workbench_server.py"), b"print('server')\n").unwrap();
        fs::write(pbr.join("pbr_layout.py"), b"def layout():\n    pass\n").unwrap();
        fs::write(pbr.join("PROVENANCE.md"), b"# provenance\n").unwrap();
        fs::write(pbr.join("__pycache__/workbench_server.pyc"), b"pyc").unwrap();
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let app = engine.paths.app();
        let mut log = Vec::new();
        let count = engine.stage_pbr_tools(&app, &mut log).unwrap();
        assert_eq!(count, 3);
        let target = app.join("tools/pbr");
        assert_eq!(
            fs::read_to_string(target.join("workbench_server.py")).unwrap(),
            "print('server')\n"
        );
        assert!(target.join("pbr_layout.py").is_file());
        assert!(target.join("PROVENANCE.md").is_file());
        assert!(!target.join("__pycache__").exists());
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("staged 3 PBR tool file(s)"), "{text}");

        // A second run is idempotent and an unrelated title never stages the XB2 tools.
        let app_before = fs::read(target.join("workbench_server.py")).unwrap();
        engine.stage_pbr_tools(&app, &mut Vec::new()).unwrap();
        assert_eq!(
            fs::read(target.join("workbench_server.py")).unwrap(),
            app_before
        );
        let other = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install.join("other"),
            &package_root,
            &package,
            GameKind::Xc3,
        );
        assert_eq!(
            other
                .stage_pbr_tools(&other.paths.app(), &mut Vec::new())
                .unwrap(),
            0
        );
    }

    #[test]
    fn stage_pbr_tools_without_package_scripts_is_a_warning() {
        let root = temp("pbr-tools-missing");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let mut log = Vec::new();
        let count = engine
            .stage_pbr_tools(&engine.paths.app(), &mut log)
            .unwrap();
        assert_eq!(count, 0);
        let text = String::from_utf8(log).unwrap();
        assert!(
            text.contains("optional PBR workbench scripts are not staged"),
            "{text}"
        );
    }

    #[test]
    fn provision_harness_verifies_extracts_and_reuses_the_win_x64_bundle() {
        let root = temp("harness");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let mut package = synthetic_package(&package_root, &[]);
        harness_fixture(&package_root, &mut package, &minimal_pe32_plus());
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let cancel = CancelToken::new();
        let exe = engine.provision_harness(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            exe,
            install.join(WINDOWS_HARNESS_REL).join("spirv_harness.exe")
        );
        assert!(exe.is_file());
        assert!(install
            .join(WINDOWS_HARNESS_REL)
            .join("manifest.json")
            .is_file());
        // A second run reuses the tree; removing a listed file makes it extract again.
        engine.provision_harness(&cancel, &mut Vec::new()).unwrap();
        fs::remove_file(install.join(WINDOWS_HARNESS_REL).join("data.bin")).unwrap();
        let exe = engine.provision_harness(&cancel, &mut Vec::new()).unwrap();
        assert!(exe.is_file());
        assert!(install.join(WINDOWS_HARNESS_REL).join("data.bin").is_file());
    }

    #[test]
    fn provision_harness_rejects_an_executable_of_the_wrong_format() {
        let root = temp("harness-elf");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let mut package = synthetic_package(&package_root, &[]);
        let mut elf = vec![0_u8; 64];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little endian
        elf[6] = 1; // current version
        elf[16..18].copy_from_slice(&2_u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&62_u16.to_le_bytes()); // x86-64
        harness_fixture(&package_root, &mut package, &elf);
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let error = engine
            .provision_harness(&CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(
            error.contains("expected pe executable format") || error.contains("PE32+"),
            "{error}"
        );
    }

    #[test]
    fn prepare_command_points_the_windows_boot_at_the_verified_harness() {
        let root = temp("prepare-command");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        let engine = windows_engine(
            &crate::setup::native_link::SystemRunner,
            &install,
            &package_root,
            &package,
            GameKind::Xc2,
        );
        let harness = install.join(WINDOWS_HARNESS_REL).join("spirv_harness.exe");
        let log = install.join("work/native-windows/logs/prepare.log");
        // `--exefs` names the same tree the Play plan passes; the resolver only needs the modules.
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in GameKind::Xc2.profile().modules {
            fs::write(install.join("exefs").join(module), b"NSO0").unwrap();
        }
        let command = engine.prepare_command(&harness, &log, true).unwrap();
        assert_eq!(command.program, install.join("xc2_boot.exe"));
        assert_eq!(command.cwd, install);
        assert!(command.args.iter().any(|arg| arg == "--prepare-shaders"));
        assert!(command.args.iter().any(|arg| arg == "--force-prepare"));
        let exefs = command
            .args
            .iter()
            .position(|arg| arg == "--exefs")
            .and_then(|index| command.args.get(index + 1))
            .unwrap();
        assert!(Path::new(exefs).is_absolute(), "{exefs}");
        let env: BTreeMap<&str, &str> = command
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            env.get("NXRT_NVN_SHADER_HARNESS").copied(),
            Some(harness.to_string_lossy().as_ref())
        );
        assert!(!env.contains_key("NXRT_NVN_DUMP_MISSING"));
        assert!(!env.keys().any(|key| key.starts_with("WINEDLLOVERRIDES")));
        assert!(!command.args.iter().any(|arg| arg.contains("exefs\\")));
    }

    #[test]
    fn shaders_complete_needs_a_translated_cache_and_a_current_preparation() {
        let root = temp("shaders-gate");
        let install = root.join("install");
        fs::create_dir_all(&install).unwrap();
        assert!(!shaders_complete(&install, GameKind::Xc2));
        assert!(!shaders_complete(&install, GameKind::Xc1));
    }

    #[test]
    fn shaders_complete_accepts_a_complete_xb1_cache_without_pipeline_keys() {
        let root = temp("shaders-xb1");
        let install = root.join("install");
        let cache = install.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(install.join("build")).unwrap();
        fs::write(cache.join("archive.spv"), b"spv").unwrap();
        fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
        crate::setup::archive_shaders::write_prefilled(&install, "complete").unwrap();
        assert!(shaders_complete(&install, GameKind::Xc1));
        assert!(!shaders_complete(&install, GameKind::Xc2));
    }

    /// Drives the whole Windows shader pipeline with a fake harness: the archive translation
    /// must produce the cache, the program extraction must write `programs.bin`, the prepare pass
    /// must leave a finished `prepare.state`, and the final gate must accept the result.
    #[test]
    fn run_shader_pipeline_translates_prepares_and_certifies_without_running_the_game() {
        use std::cell::RefCell;

        struct ShaderRunner {
            calls: RefCell<Vec<AdapterCommand>>,
        }
        impl CommandRunner for ShaderRunner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                let arg = |name: &str| {
                    command
                        .args
                        .iter()
                        .position(|value| value == name)
                        .and_then(|index| command.args.get(index + 1))
                        .cloned()
                };
                if command.args.iter().any(|value| value == "--programs-only") {
                    let programs = PathBuf::from(arg("--programs").unwrap());
                    fs::create_dir_all(programs.parent().unwrap()).unwrap();
                    fs::write(&programs, b"programs").unwrap();
                } else if let Some(cache) = arg("--cache") {
                    let cache = PathBuf::from(cache);
                    fs::create_dir_all(&cache).unwrap();
                    fs::write(cache.join("archive.spv"), b"spv").unwrap();
                    fs::write(cache.join("results.tsv"), b"hash\tresources\narchive\t\n").unwrap();
                    let work = PathBuf::from(arg("--work").unwrap());
                    fs::create_dir_all(&work).unwrap();
                    fs::write(work.join("files.tsv"), b"archive.vert\tarchive.frag\n").unwrap();
                }
                if command
                    .args
                    .iter()
                    .any(|value| value == "--prepare-shaders")
                {
                    let cache = arg("--cache")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| command.cwd.join("shader_cache").join("spirv"));
                    fs::create_dir_all(cache.parent().unwrap()).unwrap();
                    fs::write(
                        cache.parent().unwrap().join("prepare.state"),
                        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
                    )
                    .unwrap();
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let root = temp("shader-pipeline");
        let package_root = root.join("pkg");
        let install = root.join("install");
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"ard").unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in GameKind::Xc2.profile().modules {
            fs::write(install.join("exefs").join(module), b"NSO0").unwrap();
        }
        let package = synthetic_package(&package_root, &[]);
        let runner = ShaderRunner {
            calls: RefCell::new(Vec::new()),
        };
        let engine = NativeWindowsSetup {
            runner: &runner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package,
            game: GameKind::Xc2,
            jobs: 1,
            jobs_reason: String::new(),
        };
        // The pipeline itself does not run or require the boot executable; only the command it
        // would launch is constructed. The fake harness supplies every output.
        let cancel = CancelToken::new();
        let summary = engine
            .run_shader_pipeline(
                &install.join("app/tools/python/python.exe"),
                &install.join("harness/spirv_harness.exe"),
                &ArchiveShaderTools {
                    payload_root: install.join("app"),
                    shader_dir: install.join("app/tools/shader/cache"),
                },
                &cancel,
                &mut Vec::new(),
            )
            .unwrap();
        assert!(summary.contains("translated shader(s)"), "{summary}");

        let calls = runner.calls.borrow();
        assert!(calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--ard")));
        assert!(calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--programs-only")));
        assert!(calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--prepare-shaders")));
        assert!(install.join("shader_cache/spirv/archive.spv").is_file());
        assert!(install.join("shader_cache/programs.bin").is_file());
        assert!(install.join("shader_cache/prepare.state").is_file());
        assert!(install
            .join("shader_cache/prepare.signature.json")
            .is_file());
        assert!(install.join("build/prefilled").is_file());
        assert!(shaders_complete(&install, GameKind::Xc2));
    }

    fn xb1_link_fixture(root: &Path) -> LinkFixture {
        let package_root = root.join("pkg");
        let install = root.join("install");
        let app = install.join("app");
        let payload = synthetic_payload(&app);
        let nxrecomp = app.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&nxrecomp).unwrap();
        fs::write(nxrecomp.join("__init__.py"), b"# nxrecomp\n").unwrap();
        let sites = app.join("xc2/sites");
        fs::create_dir_all(&sites).unwrap();
        fs::write(sites.join("sites-main.txt"), b"main-sites\n").unwrap();
        let profile = GameKind::Xc1.profile();
        let exefs = install.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        for module in profile.modules {
            fs::write(exefs.join(module), format!("module-{module}")).unwrap();
        }
        let romfs = install.join("romfs/monolib/shader");
        fs::create_dir_all(&romfs).unwrap();
        fs::write(romfs.join("shd_menu.wishp"), xb1_fragment_pack()).unwrap();
        let lift_root = install.join("build/lift");
        let mut sources = Vec::new();
        for module in profile.modules {
            let dir = lift_root.join(module);
            fs::create_dir_all(&dir).unwrap();
            let source = dir.join(format!("module_{module}.cpp"));
            fs::write(&source, format!("// lifted {module}\n")).unwrap();
            fs::write(dir.join("header.h"), format!("#pragma once // {module}\n")).unwrap();
            sources.push(source);
        }
        let lift = lift_inputs_hash(&app, &exefs, &sites);
        fs::create_dir_all(install.join("build")).unwrap();
        fs::write(
            install.join("build/install-manifest.json"),
            format!(
                "{}\n",
                serde_json::to_string(&serde_json::json!({"version": 1, "lift": lift})).unwrap()
            ),
        )
        .unwrap();
        let mut package = synthetic_package(&package_root, &[]);
        let required = required_runtime_exports("xc1");
        let required_refs: Vec<&str> = required.iter().map(String::as_str).collect();
        upgrade_runtime(&package_root, &mut package, "xc1", &required_refs);
        package.python_payload = Some(payload);
        package.toolchain = Some(crate::platform::manifests::PackageToolchain {
            zig: PackageZig {
                version: "0.17.0".into(),
                archive: "share/toolchain/zig.zip".into(),
                archive_sha256: "0".repeat(64),
                archive_size: 1,
                license: "licenses/zig-LICENSE".into(),
            },
        });
        let runtime_root = package_root.join("share/runtime-native");
        fs::create_dir_all(runtime_root.join("recomp/include/nxrecomp")).unwrap();
        fs::write(
            runtime_root.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        )
        .unwrap();
        fs::create_dir_all(runtime_root.join("include/nxrt")).unwrap();
        fs::write(
            runtime_root.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        )
        .unwrap();
        let zig_dir = install.join("work/native-windows/tools/zig-0.17.0");
        fs::create_dir_all(zig_dir.join("lib")).unwrap();
        fs::write(zig_dir.join("zig.exe"), b"fake-zig-0.17.0").unwrap();
        LinkFixture {
            install,
            package_root,
            package,
            sources,
        }
    }

    fn xb1_fragment_pack() -> Vec<u8> {
        let mut code = Vec::with_capacity(0x60);
        let word: u32 = 2 | (4 << 5) | (5 << 10);
        code.extend_from_slice(&word.to_le_bytes());
        code.resize(0x60, 7);
        let mut control = vec![0_u8; 0xd8];
        control[0..4].copy_from_slice(&[0x34, 0x12, 0x76, 0x98]);
        control[4..8].copy_from_slice(&201_u32.to_le_bytes());
        control[0x44..0x48].copy_from_slice(&(code.len() as u32).to_le_bytes());
        control[0x56..0x58].copy_from_slice(&1_u16.to_le_bytes());
        let mut payload = vec![0_u8; 0x400 + code.len()];
        payload[..4].copy_from_slice(b"HCPS");
        payload[0x20..0x24].copy_from_slice(&0x400_u32.to_le_bytes());
        payload[0x28..0x2c].copy_from_slice(&0x100_u32.to_le_bytes());
        payload[0x100..0x100 + control.len()].copy_from_slice(&control);
        payload[0x400..].copy_from_slice(&code);
        payload
    }

    /// XB1 has no `.ard`: the Windows shader step must use the static `.wishp` census, write the
    /// shared stamp/prefill marker and certify the cache. A rerun reuses the census and cache.
    #[test]
    fn xb1_windows_shader_pipeline_uses_the_census_without_a_romfs_archive() {
        use std::cell::RefCell;

        struct Xb1ShaderRunner {
            calls: RefCell<Vec<AdapterCommand>>,
        }
        impl Xb1ShaderRunner {
            fn translate(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                let blocks = PathBuf::from(arg_after(&command.args, "--blocks").unwrap());
                let cache = PathBuf::from(arg_after(&command.args, "--cache").unwrap());
                fs::create_dir_all(&cache).unwrap();
                let manifest = fs::read_to_string(blocks.join("manifest.tsv")).unwrap();
                let header: Vec<&str> = manifest.lines().next().unwrap().split('\t').collect();
                let hash_at = header
                    .iter()
                    .position(|column| *column == "code_sha1_16")
                    .unwrap();
                let mut hashes = Vec::new();
                for line in manifest.lines().skip(1) {
                    if let Some(hash) = line.split('\t').nth(hash_at) {
                        hashes.push(hash.to_string());
                    }
                }
                let mut results = fs::read_to_string(cache.join("results.tsv")).unwrap_or_default();
                if results.is_empty() {
                    results.push_str("hash\tresources\n");
                }
                for hash in &hashes {
                    fs::write(cache.join(format!("{hash}.spv")), b"spv").unwrap();
                    results.push_str(&format!("{hash}\t\n"));
                }
                fs::write(cache.join("results.tsv"), results).unwrap();
                Ok(CommandOutput {
                    status: 0,
                    stdout: format!(
                        "{{\"event\":\"done\",\"translated\":{},\"installed\":{},\"rejected\":0}}\n",
                        hashes.len(),
                        hashes.len()
                    ),
                    stderr: String::new(),
                })
            }
        }
        impl CommandRunner for Xb1ShaderRunner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                if command.args.iter().any(|arg| arg == "--blocks") {
                    return self.translate(command);
                }
                if command.args.iter().any(|arg| arg == "--prepare-shaders") {
                    fs::create_dir_all(command.cwd.join("shader_cache")).unwrap();
                    fs::write(
                        command.cwd.join("shader_cache/prepare.state"),
                        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
                    )
                    .unwrap();
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let root = temp("xb1-shader-pipeline");
        let fixture = xb1_link_fixture(&root);
        let install = fixture.install.clone();
        let package_root = fixture.package_root.clone();
        assert!(!install.join("romfs/bf2.ard").exists());
        assert!(!install.join("romfs/bf3.ard").exists());
        assert!(!install.join("romfs/sts.ard").exists());
        let link_runner = LinkRunner::new(LinkRunnerMode::Success);
        let link_engine = link_engine_for(GameKind::Xc1, &link_runner, &fixture, 2);
        link_engine
            .link(&CancelToken::new(), &mut Vec::new())
            .unwrap();
        assert!(link_current(&install, GameKind::Xc1));
        assert!(lift_complete(&install, GameKind::Xc1));
        let lift_before = tree_snapshot(&install, &["build/lift", "work/native-windows/obj"]);
        let linked_before: BTreeMap<String, Vec<u8>> = [
            "xc1_boot.exe",
            "xc1_rt.dll",
            "runtime/xc1_rt.lib",
            "runtime/xc1_rt.map",
            "build/native-windows/install-manifest.json",
            "build/install-manifest.json",
        ]
        .into_iter()
        .map(|name| (name.to_string(), fs::read(install.join(name)).unwrap()))
        .collect();
        fs::write(
            install.join("pipeline_keys.bin"),
            b"NXPKEYS2\x00\x00\x00\x00\x00\x00\x00\x00record",
        )
        .unwrap();
        let package = fixture.package.clone();
        let runner = Xb1ShaderRunner {
            calls: RefCell::new(Vec::new()),
        };
        let engine = NativeWindowsSetup {
            runner: &runner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package,
            game: GameKind::Xc1,
            jobs: 1,
            jobs_reason: String::new(),
        };
        let python = install.join("app/tools/python/python.exe");
        let harness = install.join("harness/spirv_harness.exe");
        let tools = ArchiveShaderTools {
            payload_root: install.join("app"),
            shader_dir: install.join("app/tools/shader/cache"),
        };

        let mut first_log = Vec::new();
        let summary = engine
            .run_shader_pipeline(
                &python,
                &harness,
                &tools,
                &CancelToken::new(),
                &mut first_log,
            )
            .unwrap();
        assert!(summary.contains("native Windows shaders"), "{summary}");
        let log_text = String::from_utf8_lossy(&first_log);
        assert!(!log_text.contains("no RomFS archive"), "{log_text}");
        assert!(log_text.contains("census: 1 static block"), "{log_text}");
        assert!(install
            .join("build/shader-cache/census/manifest.tsv")
            .is_file());
        let stamp = crate::setup::archive_shaders::read_stamp(
            &install.join("build/shader-cache-stamp.json"),
        )
        .unwrap();
        assert!(stamp.archive.is_empty(), "{stamp:?}");
        assert!(install.join("build/prefilled").is_file());
        assert!(install.join("shader_cache/prepare.state").is_file());
        assert!(install
            .join("shader_cache/prepare.signature.json")
            .is_file());
        assert!(shaders_complete(&install, GameKind::Xc1));
        assert!(link_current(&install, GameKind::Xc1));
        assert_eq!(
            tree_snapshot(&install, &["build/lift", "work/native-windows/obj"]),
            lift_before,
            "the shader pipeline must not touch the lift or compiled objects"
        );
        for (name, bytes) in &linked_before {
            assert_eq!(
                &fs::read(install.join(name)).unwrap(),
                bytes,
                "{name} must remain byte-identical after the shader pipeline"
            );
        }

        let first_calls = runner.calls.borrow().clone();
        assert!(first_calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--blocks")));
        assert!(first_calls
            .iter()
            .any(|call| call.args.iter().any(|arg| arg == "--prepare-shaders")));
        assert!(first_calls
            .iter()
            .all(|call| !call.args.iter().any(|arg| arg == "--ard")));
        let census_before =
            fs::read(install.join("build/shader-cache/census/manifest.tsv")).unwrap();
        let cache_before = fs::read(install.join("shader_cache/spirv/results.tsv")).unwrap();

        let mut second_log = Vec::new();
        runner.calls.borrow_mut().clear();
        let summary = engine
            .run_shader_pipeline(
                &python,
                &harness,
                &tools,
                &CancelToken::new(),
                &mut second_log,
            )
            .unwrap();
        assert!(summary.contains("native Windows shaders"), "{summary}");
        let second_calls = runner.calls.borrow().clone();
        assert!(
            second_calls
                .iter()
                .all(|call| !call.args.iter().any(|arg| arg == "--blocks")),
            "a second shader run reuses the census and cache"
        );
        assert!(String::from_utf8_lossy(&second_log).contains("reused a matching census"));
        assert_eq!(
            fs::read(install.join("build/shader-cache/census/manifest.tsv")).unwrap(),
            census_before
        );
        assert_eq!(
            fs::read(install.join("shader_cache/spirv/results.tsv")).unwrap(),
            cache_before
        );
        assert!(shaders_complete(&install, GameKind::Xc1));
        assert!(link_current(&install, GameKind::Xc1));
        assert_eq!(
            tree_snapshot(&install, &["build/lift", "work/native-windows/obj"]),
            lift_before
        );

        fs::remove_file(install.join("pipeline_keys.bin")).unwrap();
        runner.calls.borrow_mut().clear();
        let mut third_log = Vec::new();
        engine
            .run_shader_pipeline(
                &python,
                &harness,
                &tools,
                &CancelToken::new(),
                &mut third_log,
            )
            .unwrap();
        let third_calls = runner.calls.borrow().clone();
        assert!(third_calls
            .iter()
            .all(|call| !call.args.iter().any(|arg| arg == "--blocks")
                && !call.args.iter().any(|arg| arg == "--prepare-shaders")));
        assert!(String::from_utf8_lossy(&third_log).contains("no recorded pipeline keys yet"));
        assert!(shaders_complete(&install, GameKind::Xc1));
    }

    const XB3_SHADER_BLOCK_HEADER: &str = "id\tstage\tcode_off\tcode_size\tctrl_off\tctrl_size\tprogram_start\tprogram_bytes\tconst_off\tconst_size\tcode_sha1_16\tcode_file\tctrl_file";

    fn xb3_shader_code(stage: u16, marker: u8) -> Vec<u8> {
        let (sph_type, shader_type) = match stage {
            1 => (2_u32, 5_u32),
            2 => (1, 4),
            3 => (1, 2),
            4 => (1, 3),
            _ => (1, 1),
        };
        let word = sph_type | (4 << 5) | (shader_type << 10);
        let mut code = vec![0_u8; 0x60];
        code[..4].copy_from_slice(&word.to_le_bytes());
        code[4..].fill(marker);
        code
    }

    fn xb3_shader_control(stage: u16, size: u32) -> Vec<u8> {
        let mut ctrl = vec![0_u8; 0xd8];
        ctrl[0..4].copy_from_slice(&[0x34, 0x12, 0x76, 0x98]);
        ctrl[4..8].copy_from_slice(&201_u32.to_le_bytes());
        ctrl[0x44..0x48].copy_from_slice(&size.to_le_bytes());
        ctrl[0x56..0x58].copy_from_slice(&stage.to_le_bytes());
        ctrl
    }

    fn xb3_shader_payload(entries: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let controls: Vec<u8> = entries
            .iter()
            .flat_map(|(stage, code)| xb3_shader_control(*stage, code.len() as u32))
            .collect();
        let code_start = (controls.len() + 0xfff) & !0xfff;
        let mut data = vec![0_u8; code_start];
        data[..controls.len()].copy_from_slice(&controls);
        let mut position = code_start;
        for (_, code) in entries {
            if data.len() < position + code.len() {
                data.resize(position + code.len(), 0);
            }
            data[position..position + code.len()].copy_from_slice(code);
            position += (code.len() + 0xff) & !0xff;
        }
        data
    }

    fn xb3_shader_xbc1(decoded: &[u8]) -> Vec<u8> {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(decoded).unwrap();
        let payload = encoder.finish().unwrap();
        let mut out = vec![0_u8; 0x30];
        out[..4].copy_from_slice(b"xbc1");
        out[4..8].copy_from_slice(&1_u32.to_le_bytes());
        out[8..12].copy_from_slice(&(decoded.len() as u32).to_le_bytes());
        out[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    fn xb3_write_block(dir: &Path, hash: &str, stage: &str, code: &[u8], ctrl: &[u8]) -> String {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("code_{hash}.bin")), code).unwrap();
        fs::write(dir.join(format!("ctrl_{hash}.bin")), ctrl).unwrap();
        format!(
            "run_{hash}\t{stage}\t0x0\t0x60\t0x0\t0xd8\t0x0\t0x0\t0x0\t0x0\t{hash}\tcode_{hash}.bin\tctrl_{hash}.bin"
        )
    }

    fn xb3_program_bytes(records: &[(u64, u64, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MPRPRG01");
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0_u8; 4]);
        for (vs, fs_value, gs) in records {
            for value in [vs, fs_value, gs] {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        out
    }

    fn xb3_write_programs(path: &Path, hash: &str) {
        let vertex = u64::from_str_radix(hash, 16).unwrap();
        let missing: u64 = 0x9999_9999_9999_9999;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            xb3_program_bytes(&[(vertex, 0, 0), (0, vertex, 0), (missing, 0, 0)]),
        )
        .unwrap();
    }

    fn xb3_write_prepare_state(cache: &Path) {
        fs::write(
            cache.parent().unwrap().join("prepare.state"),
            b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
        )
        .unwrap();
    }

    fn xb3_write_walk_conflict(cache: &Path, work: &Path, hash: &str, code: &[u8]) {
        fs::create_dir_all(cache).unwrap();
        fs::write(cache.join(format!("{hash}.spv")), b"stale-translation").unwrap();
        fs::write(
            cache.join("results.tsv"),
            format!("hash\tgroup\tstage\tstatus\n{hash}\t.\tfragment\tok\n"),
        )
        .unwrap();
        let blocks = work.join("blocks");
        let row = xb3_write_block(
            &blocks,
            hash,
            "fragment",
            code,
            &xb3_shader_control(1, code.len() as u32),
        );
        fs::write(
            blocks.join("manifest.tsv"),
            format!("{XB3_SHADER_BLOCK_HEADER}\n{row}\n"),
        )
        .unwrap();
        fs::write(work.join("files.tsv"), b"archive.vert\tarchive.frag\n").unwrap();
    }

    fn xb3_install_blocks_from_manifest(command: &AdapterCommand, cache: &Path) -> String {
        let blocks = PathBuf::from(arg_after(&command.args, "--blocks").unwrap());
        let manifest = fs::read_to_string(blocks.join("manifest.tsv")).unwrap();
        let header: Vec<&str> = manifest.lines().next().unwrap().split('\t').collect();
        let hash_at = header
            .iter()
            .position(|column| *column == "code_sha1_16")
            .unwrap();
        let stage_at = header.iter().position(|column| *column == "stage").unwrap();
        fs::create_dir_all(cache).unwrap();
        let mut results = fs::read_to_string(cache.join("results.tsv"))
            .unwrap_or_else(|_| "hash\tgroup\tstage\tstatus\n".into());
        if !results.ends_with('\n') {
            results.push('\n');
        }
        let mut translated = 0_usize;
        let mut installed = 0_usize;
        for line in manifest.lines().skip(1) {
            let fields: Vec<&str> = line.split('\t').collect();
            let hash = fields.get(hash_at).copied().unwrap_or_default();
            let stage = fields.get(stage_at).copied().unwrap_or_default();
            if hash.is_empty() {
                continue;
            }
            translated += 1;
            let spv = cache.join(format!("{hash}.spv"));
            if !spv.is_file() {
                fs::write(&spv, b"translated").unwrap();
                results.push_str(&format!("{hash}\t.\t{stage}\tok\n"));
                installed += 1;
            }
        }
        fs::write(cache.join("results.tsv"), results).unwrap();
        format!(
            "{{\"translated\":{translated},\"installed\":{installed},\"rejected\":0,\"event\":\"done\"}}\n"
        )
    }

    struct ShaderPipelineFixture {
        install: PathBuf,
        package_root: PathBuf,
        package: WindowsPackageManifest,
        hash: String,
        code: Vec<u8>,
    }

    fn xb3_shader_fixture(tag: &str) -> ShaderPipelineFixture {
        let root = temp(tag);
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        fs::create_dir_all(install.join("romfs")).unwrap();
        let code = xb3_shader_code(0, 0x11);
        let hash = crate::setup::shader_census::sha1_16(&code);
        let payload = xb3_shader_payload(&[(0, code.clone())]);
        fs::write(install.join("romfs/bf3.ard"), xb3_shader_xbc1(&payload)).unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in GameKind::Xc3.profile().modules {
            fs::write(install.join("exefs").join(module), b"NSO0").unwrap();
        }
        ShaderPipelineFixture {
            install,
            package_root,
            package,
            hash,
            code,
        }
    }

    #[test]
    fn xb3_windows_shader_pipeline_repairs_and_audits_before_prepare() {
        use std::cell::RefCell;

        struct Xb3Runner {
            calls: RefCell<Vec<AdapterCommand>>,
            at_prepare: RefCell<Option<(String, Vec<u8>)>>,
            hash: String,
            code: Vec<u8>,
        }
        impl CommandRunner for Xb3Runner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                let arg = |name: &str| arg_after(&command.args, name);
                if command
                    .args
                    .iter()
                    .any(|value| value == "--prepare-shaders")
                {
                    let cache = arg("--cache")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| command.cwd.join("shader_cache/spirv"));
                    let results = fs::read_to_string(cache.join("results.tsv")).unwrap_or_default();
                    let programs =
                        fs::read(command.cwd.join("shader_cache/programs.bin")).unwrap_or_default();
                    *self.at_prepare.borrow_mut() = Some((results, programs));
                    xb3_write_prepare_state(&cache);
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if command.args.iter().any(|value| value == "--programs-only") {
                    xb3_write_programs(&PathBuf::from(arg("--programs").unwrap()), &self.hash);
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if command.args.iter().any(|value| value == "--blocks") {
                    let cache = PathBuf::from(arg("--cache").unwrap());
                    let stdout = xb3_install_blocks_from_manifest(command, &cache);
                    return Ok(CommandOutput {
                        status: 0,
                        stdout,
                        stderr: String::new(),
                    });
                }
                if let Some(cache) = arg("--cache").map(PathBuf::from) {
                    if command.args.iter().any(|value| value == "--ard") {
                        let work = PathBuf::from(arg("--work").unwrap());
                        xb3_write_walk_conflict(&cache, &work, &self.hash, &self.code);
                    }
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let fixture = xb3_shader_fixture("xb3-shader-repair");
        let runner = Xb3Runner {
            calls: RefCell::new(Vec::new()),
            at_prepare: RefCell::new(None),
            hash: fixture.hash.clone(),
            code: fixture.code.clone(),
        };
        let engine = NativeWindowsSetup {
            runner: &runner,
            paths: WindowsSetupPaths::new(&fixture.install, &fixture.package_root),
            package: fixture.package.clone(),
            game: GameKind::Xc3,
            jobs: 1,
            jobs_reason: String::new(),
        };
        let mut log = Vec::new();
        let summary = engine
            .run_shader_pipeline(
                &fixture.install.join("app/tools/python/python.exe"),
                &fixture
                    .install
                    .join(WINDOWS_HARNESS_REL)
                    .join("spirv_harness.exe"),
                &ArchiveShaderTools {
                    payload_root: fixture.install.join("app"),
                    shader_dir: fixture.install.join("app/tools/shader/cache"),
                },
                &CancelToken::new(),
                &mut log,
            )
            .unwrap();
        assert!(summary.contains("native Windows shaders"), "{summary}");

        let text = String::from_utf8_lossy(&log).into_owned();
        let repair_at = text
            .find("archive: adopted the census control record for 1 conflicting block(s)")
            .unwrap_or_else(|| panic!("missing repair log\n{text}"));
        let audit_at = text
            .find("archive: dropped 0 translation(s)")
            .unwrap_or_else(|| panic!("missing audit log\n{text}"));
        let prepare_at = text
            .find("pipeline: preparing the GPU pipeline cache")
            .unwrap_or_else(|| panic!("missing prepare log\n{text}"));
        assert!(repair_at < prepare_at, "{text}");
        assert!(audit_at < prepare_at, "{text}");
        assert!(text.contains("2 of 3 program(s)"), "{text}");

        let (results, programs) = runner
            .at_prepare
            .borrow()
            .clone()
            .expect("prepare command ran");
        assert!(!results.contains("\tfragment"), "{results}");
        assert!(
            results
                .lines()
                .any(|line| line.starts_with(&fixture.hash) && line.contains("\tvertex\t")),
            "{results}"
        );
        assert_eq!(u32::from_le_bytes(programs[8..12].try_into().unwrap()), 1);
        assert_eq!(
            u64::from_le_bytes(programs[16..24].try_into().unwrap()),
            u64::from_str_radix(&fixture.hash, 16).unwrap()
        );
        let calls = runner.calls.borrow();
        let archive_at = calls
            .iter()
            .position(|call| {
                call.args.iter().any(|arg| arg == "--ard")
                    && call.args.iter().any(|arg| arg == "--cache")
            })
            .unwrap();
        let blocks_at = calls
            .iter()
            .position(|call| call.args.iter().any(|arg| arg == "--blocks"))
            .unwrap();
        let prepare_call = calls
            .iter()
            .position(|call| call.args.iter().any(|arg| arg == "--prepare-shaders"))
            .unwrap();
        assert!(archive_at < blocks_at && blocks_at < prepare_call);
        let ctrl = fs::read(
            fixture
                .install
                .join("build/shader-cache/blocks")
                .join(format!("ctrl_{}.bin", fixture.hash)),
        )
        .unwrap();
        assert_eq!(
            ctrl,
            xb3_shader_control(0, fixture.code.len() as u32),
            "the walk control record is replaced with the census pair"
        );
        assert!(shaders_complete(&fixture.install, GameKind::Xc3));
    }

    #[test]
    fn xb2_windows_shader_pipeline_keeps_the_existing_path() {
        use std::cell::RefCell;

        struct Xb2Runner {
            calls: RefCell<Vec<AdapterCommand>>,
            hash: String,
            code: Vec<u8>,
        }
        impl CommandRunner for Xb2Runner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                let arg = |name: &str| arg_after(&command.args, name);
                if command
                    .args
                    .iter()
                    .any(|value| value == "--prepare-shaders")
                {
                    let cache = arg("--cache")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| command.cwd.join("shader_cache/spirv"));
                    xb3_write_prepare_state(&cache);
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if command.args.iter().any(|value| value == "--programs-only") {
                    let programs = PathBuf::from(arg("--programs").unwrap());
                    let vertex = u64::from_str_radix(&self.hash, 16).unwrap();
                    fs::create_dir_all(programs.parent().unwrap()).unwrap();
                    fs::write(
                        &programs,
                        xb3_program_bytes(&[(vertex, 0, 0), (0, vertex, 0), (0, 0, vertex)]),
                    )
                    .unwrap();
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if let Some(cache) = arg("--cache").map(PathBuf::from) {
                    if command.args.iter().any(|value| value == "--ard") {
                        let work = PathBuf::from(arg("--work").unwrap());
                        xb3_write_walk_conflict(&cache, &work, &self.hash, &self.code);
                    }
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let root = temp("xb2-shader-path");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let package = synthetic_package(&package_root, &[]);
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf2.ard"), b"archive").unwrap();
        fs::create_dir_all(install.join("exefs")).unwrap();
        for module in GameKind::Xc2.profile().modules {
            fs::write(install.join("exefs").join(module), b"NSO0").unwrap();
        }
        let code = xb3_shader_code(0, 0x22);
        let hash = crate::setup::shader_census::sha1_16(&code);
        let runner = Xb2Runner {
            calls: RefCell::new(Vec::new()),
            hash: hash.clone(),
            code: code.clone(),
        };
        let engine = NativeWindowsSetup {
            runner: &runner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package: package.clone(),
            game: GameKind::Xc2,
            jobs: 1,
            jobs_reason: String::new(),
        };
        let mut log = Vec::new();
        engine
            .run_shader_pipeline(
                &install.join("app/tools/python/python.exe"),
                &install.join(WINDOWS_HARNESS_REL).join("spirv_harness.exe"),
                &ArchiveShaderTools {
                    payload_root: install.join("app"),
                    shader_dir: install.join("app/tools/shader/cache"),
                },
                &CancelToken::new(),
                &mut log,
            )
            .unwrap();
        let text = String::from_utf8_lossy(&log).into_owned();
        assert!(
            !text.contains("adopted the census control record"),
            "{text}"
        );
        assert!(!text.contains("archive: dropped"), "{text}");
        let calls = runner.calls.borrow();
        assert!(calls
            .iter()
            .all(|call| !call.args.iter().any(|arg| arg == "--blocks")));
        let results = fs::read_to_string(install.join("shader_cache/spirv/results.tsv")).unwrap();
        assert!(results.contains("\tfragment"), "{results}");
        let ctrl = fs::read(
            install
                .join("build/shader-cache/blocks")
                .join(format!("ctrl_{hash}.bin")),
        )
        .unwrap();
        assert_eq!(
            ctrl,
            xb3_shader_control(1, code.len() as u32),
            "XB2 keeps the archive walk control record"
        );
        let vertex = u64::from_str_radix(&hash, 16).unwrap();
        let programs = fs::read(install.join("shader_cache/programs.bin")).unwrap();
        assert_eq!(
            programs,
            xb3_program_bytes(&[(vertex, 0, 0), (0, vertex, 0), (0, 0, vertex)])
        );
        assert!(shaders_complete(&install, GameKind::Xc2));
    }

    #[cfg(unix)]
    #[test]
    fn xb3_shader_repair_failure_is_fatal_and_skips_prepare() {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt;

        struct RepairFailRunner {
            calls: RefCell<Vec<AdapterCommand>>,
            hash: String,
            code: Vec<u8>,
        }
        impl CommandRunner for RepairFailRunner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                let arg = |name: &str| arg_after(&command.args, name);
                if command.args.iter().any(|value| value == "--programs-only") {
                    xb3_write_programs(&PathBuf::from(arg("--programs").unwrap()), &self.hash);
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if let Some(cache) = arg("--cache").map(PathBuf::from) {
                    if command.args.iter().any(|value| value == "--ard") {
                        let work = PathBuf::from(arg("--work").unwrap());
                        xb3_write_walk_conflict(&cache, &work, &self.hash, &self.code);
                        fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
                    }
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let fixture = xb3_shader_fixture("xb3-repair-failure");
        let runner = RepairFailRunner {
            calls: RefCell::new(Vec::new()),
            hash: fixture.hash.clone(),
            code: fixture.code.clone(),
        };
        let engine = NativeWindowsSetup {
            runner: &runner,
            paths: WindowsSetupPaths::new(&fixture.install, &fixture.package_root),
            package: fixture.package.clone(),
            game: GameKind::Xc3,
            jobs: 1,
            jobs_reason: String::new(),
        };
        let result = engine.run_shader_pipeline(
            &fixture.install.join("app/tools/python/python.exe"),
            &fixture
                .install
                .join(WINDOWS_HARNESS_REL)
                .join("spirv_harness.exe"),
            &ArchiveShaderTools {
                payload_root: fixture.install.join("app"),
                shader_dir: fixture.install.join("app/tools/shader/cache"),
            },
            &CancelToken::new(),
            &mut Vec::new(),
        );
        fs::set_permissions(
            fixture.install.join("shader_cache/spirv"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("could not repair shader blocks"), "{error}");
        let calls = runner.calls.borrow();
        assert!(calls
            .iter()
            .all(|call| !call.args.iter().any(|arg| arg == "--prepare-shaders")));
    }

    #[cfg(unix)]
    #[test]
    fn xb3_shader_audit_failure_is_fatal_and_skips_prepare() {
        use std::cell::RefCell;
        use std::os::unix::fs::PermissionsExt;

        struct AuditFailRunner {
            calls: RefCell<Vec<AdapterCommand>>,
            hash: String,
            code: Vec<u8>,
            shader_cache: PathBuf,
        }
        impl CommandRunner for AuditFailRunner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                let arg = |name: &str| arg_after(&command.args, name);
                if command.args.iter().any(|value| value == "--programs-only") {
                    xb3_write_programs(&PathBuf::from(arg("--programs").unwrap()), &self.hash);
                    return Ok(CommandOutput {
                        status: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    });
                }
                if command.args.iter().any(|value| value == "--blocks") {
                    let cache = PathBuf::from(arg("--cache").unwrap());
                    let stdout = xb3_install_blocks_from_manifest(command, &cache);
                    fs::set_permissions(&self.shader_cache, fs::Permissions::from_mode(0o555))
                        .unwrap();
                    return Ok(CommandOutput {
                        status: 0,
                        stdout,
                        stderr: String::new(),
                    });
                }
                if let Some(cache) = arg("--cache").map(PathBuf::from) {
                    if command.args.iter().any(|value| value == "--ard") {
                        let work = PathBuf::from(arg("--work").unwrap());
                        xb3_write_walk_conflict(&cache, &work, &self.hash, &self.code);
                    }
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let fixture = xb3_shader_fixture("xb3-audit-failure");
        let shader_cache = fixture.install.join("shader_cache");
        let runner = AuditFailRunner {
            calls: RefCell::new(Vec::new()),
            hash: fixture.hash.clone(),
            code: fixture.code.clone(),
            shader_cache: shader_cache.clone(),
        };
        let engine = NativeWindowsSetup {
            runner: &runner,
            paths: WindowsSetupPaths::new(&fixture.install, &fixture.package_root),
            package: fixture.package.clone(),
            game: GameKind::Xc3,
            jobs: 1,
            jobs_reason: String::new(),
        };
        let result = engine.run_shader_pipeline(
            &fixture.install.join("app/tools/python/python.exe"),
            &fixture
                .install
                .join(WINDOWS_HARNESS_REL)
                .join("spirv_harness.exe"),
            &ArchiveShaderTools {
                payload_root: fixture.install.join("app"),
                shader_dir: fixture.install.join("app/tools/shader/cache"),
            },
            &CancelToken::new(),
            &mut Vec::new(),
        );
        fs::set_permissions(&shader_cache, fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("could not audit shader blocks"), "{error}");
        let calls = runner.calls.borrow();
        assert!(calls
            .iter()
            .all(|call| !call.args.iter().any(|arg| arg == "--prepare-shaders")));
    }

    #[test]
    fn windows_shader_package_state_requires_the_current_repair_policy_once() {
        let root = temp("shader-package-repair-policy");
        let package_root = root.join("pkg");
        let install = root.join("install");
        let mut package = synthetic_package(&package_root, &[]);
        let xc2_title = package.windows_runtime.titles["xc2"].clone();
        package.windows_runtime.titles.insert(
            "xc3".into(),
            PackageRuntimeTitle {
                dll: "share/windows-runtime/xc3_rt.dll".into(),
                import_lib: "share/windows-runtime/xc3_rt.lib".into(),
                map: "share/windows-runtime/xc3_rt.map".into(),
                ..xc2_title
            },
        );
        fs::create_dir_all(install.join("romfs")).unwrap();
        fs::write(install.join("romfs/bf3.ard"), b"archive").unwrap();
        fs::create_dir_all(install.join("app/xc2/sites")).unwrap();
        fs::write(install.join("app/xc2/sites/sites-main.txt"), b"site\n").unwrap();

        let identity = package_identity(&package_root, &package, GameKind::Xc3, &install).unwrap();
        let manifest = WindowsInstallManifest {
            version: 1,
            target: "native-windows".into(),
            game: "xb3".into(),
            lift: LiftSection {
                tool: "1".repeat(64),
                modules: BTreeMap::from([("main".into(), "2".repeat(64))]),
            },
            link: "3".repeat(64),
            abi: AbiSection {
                source: "headers".into(),
                version: 3,
                k_abi_version: 3,
                headers: BTreeMap::from([("nxrt/abi.h".into(), "4".repeat(64))]),
                count: 1,
                sha256: "5".repeat(64),
            },
            cpu: WINDOWS_CPU_VARIANT.into(),
            stub: "6".repeat(64),
            closure: "3".repeat(64),
            runtime: RuntimeSection {
                dll: RuntimeDll {
                    path: "xc3_rt.dll".into(),
                    size: 1,
                    sha256: identity.runtime_dll_sha256.clone(),
                    machine: "0x8664".into(),
                    format: "PE32+".into(),
                    exports_sha256: "7".repeat(64),
                    build_stamp: None,
                },
                import_lib: RuntimeImportLib {
                    path: "runtime/xc3_rt.lib".into(),
                    sha256: identity.runtime_import_lib_sha256.clone(),
                },
                map: Some(RuntimeMap {
                    path: "runtime/xc3_rt.map".into(),
                    sha256: identity.runtime_map_sha256.clone(),
                    sanitized: true,
                }),
                abi_version: 3,
                runtime_dlls: vec!["xc3_rt.dll".into()],
                exports: vec![
                    "xc3_rt_main".into(),
                    "xc3_rt_set_modules".into(),
                    "xc3_rt_build_stamp".into(),
                ],
            },
            artifact: ArtifactSection {
                path: "xc3_boot.exe".into(),
                format: "PE32+".into(),
                machine: "0x8664".into(),
                subsystem: "console".into(),
                high_entropy_va: false,
                size: 1,
                sha256: "8".repeat(64),
            },
            lift_reused_from: None,
            executable_link: Some("9".repeat(64)),
            package: Some(identity),
        };
        let manifest_path = install.join(crate::platform::manifests::NATIVE_WINDOWS_MANIFEST_REL);
        fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let harness_dir = install.join(WINDOWS_HARNESS_REL);
        fs::create_dir_all(&harness_dir).unwrap();
        fs::write(
            harness_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema": 1,
                "contract": package.shader_harness.contract,
                "version": package.shader_harness.version,
                "source_digest": package.shader_harness.source_digest,
                "runtime_identifier": package.shader_harness.runtime_identifier,
                "executable": package.shader_harness.executable,
                "executable_sha256": "b".repeat(64),
                "files": [{
                    "path": package.shader_harness.executable,
                    "size": 1,
                    "sha256": "b".repeat(64),
                }],
            }))
            .unwrap(),
        )
        .unwrap();
        let layout = shader_layout(&install, GameKind::Xc3).unwrap();
        let (stamp_harness, stamp_scripts) =
            package_translator_stamp_identity(&package_root, &package);
        assert!(!stamp_harness.contains("repair="), "{stamp_harness}");
        crate::setup::archive_shaders::write_stamp(
            &layout.stamp,
            &crate::setup::archive_shaders::ShaderStamp {
                version: crate::setup::archive_shaders::SHADER_STAMP_VERSION,
                harness: stamp_harness,
                archive: "bf3.ard".into(),
                archive_size: 7,
                archive_mtime_ns: 0,
                scripts: stamp_scripts,
                harness_file_identity: String::new(),
            },
        )
        .unwrap();

        let state_path = shader_package_state_path(&install);
        write_json(
            &state_path,
            &serde_json::json!({
                "shader_harness": shader_harness_identity(&package.shader_harness),
                "scripts": package_scripts_identity(&package_root),
            }),
        )
        .unwrap();
        let detail = package_shader_stale_detail_with(
            &install,
            GameKind::Xc3,
            Some((package_root.as_path(), &package)),
        )
        .expect("the previous repair policy state needs one shader step run");
        assert!(detail.contains("repair policy"), "{detail}");

        let (expected_harness, expected_scripts) =
            package_translator_identity(&package_root, &package);
        write_json(
            &state_path,
            &serde_json::json!({
                "shader_harness": expected_harness,
                "scripts": expected_scripts,
            }),
        )
        .unwrap();
        assert_eq!(
            package_shader_stale_detail_with(
                &install,
                GameKind::Xc3,
                Some((package_root.as_path(), &package)),
            ),
            None,
            "the shaders step stays reusable after recording the current repair policy"
        );
    }

    fn write_xb2_link_source(root: &Path) {
        let profile = GameKind::Xc2.profile();
        let exefs = root.join("exefs");
        let romfs = root.join("romfs");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&romfs).unwrap();
        for module in profile.modules {
            let bytes = if *module == "main" {
                let mut header = vec![0_u8; 0x60];
                header[..4].copy_from_slice(b"NSO0");
                let build_id = profile.main_build_id();
                for index in 0..20 {
                    header[0x40 + index] =
                        u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap();
                }
                header
            } else {
                b"NSO0".to_vec()
            };
            fs::write(exefs.join(module), bytes).unwrap();
        }
        fs::write(romfs.join("bf2.ard"), b"archive").unwrap();
    }

    #[test]
    fn link_install_view_recovers_empty_directories_and_replaces_wrong_links() {
        let root = temp("link-view-recover");
        let install = root.join("install");
        let source = root.join("source");
        let other = root.join("other");
        write_xb2_link_source(&source);
        write_xb2_link_source(&other);
        fs::create_dir_all(install.join("exefs")).unwrap();
        fs::create_dir_all(install.join("romfs")).unwrap();
        let profile = GameKind::Xc2.profile();
        let created = link_install_view(
            &install,
            &source.join("exefs"),
            &source.join("romfs"),
            profile,
            "bf2.ard",
        )
        .unwrap();
        assert_eq!(created, vec!["exefs", "romfs"]);
        assert!(install.join("exefs/main").is_file());
        assert!(install.join("romfs/bf2.ard").is_file());
        assert!(inspect_path_entry(&install.join("exefs"))
            .unwrap()
            .is_link());
        assert!(source.join("exefs/main").is_file());

        let reused = link_install_view(
            &install,
            &source.join("exefs"),
            &source.join("romfs"),
            profile,
            "bf2.ard",
        )
        .unwrap();
        assert!(reused.is_empty());

        let host = SystemHostFs;
        host.remove_link(&install.join("exefs")).unwrap();
        host.link_dir(&other.join("exefs"), &install.join("exefs"))
            .unwrap();
        let replaced = link_install_view(
            &install,
            &source.join("exefs"),
            &source.join("romfs"),
            profile,
            "bf2.ard",
        )
        .unwrap();
        assert_eq!(replaced, vec!["exefs"]);
        assert_eq!(
            fs::read(install.join("exefs/main")).unwrap(),
            fs::read(source.join("exefs/main")).unwrap()
        );
        assert!(other.join("exefs/main").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn link_install_view_reuses_valid_directories_and_refuses_non_empty_foreign_dirs() {
        let root = temp("link-view-dirs");
        let source = root.join("source");
        let install = root.join("install");
        write_xb2_link_source(&source);
        fs::create_dir_all(install.join("exefs")).unwrap();
        fs::create_dir_all(install.join("romfs")).unwrap();
        for module in GameKind::Xc2.profile().modules {
            fs::copy(
                source.join("exefs").join(module),
                install.join("exefs").join(module),
            )
            .unwrap();
        }
        fs::copy(source.join("romfs/bf2.ard"), install.join("romfs/bf2.ard")).unwrap();
        let profile = GameKind::Xc2.profile();
        let created = link_install_view(
            &install,
            &source.join("exefs"),
            &source.join("romfs"),
            profile,
            "bf2.ard",
        )
        .unwrap();
        assert!(created.is_empty());
        assert!(!inspect_path_entry(&install.join("exefs"))
            .unwrap()
            .is_link());

        fs::remove_file(install.join("exefs/main")).unwrap();
        fs::write(install.join("exefs/foreign.txt"), b"keep").unwrap();
        let error = link_install_view(
            &install,
            &source.join("exefs"),
            &source.join("romfs"),
            profile,
            "bf2.ard",
        )
        .unwrap_err();
        assert!(error.contains("non-empty directory"), "{error}");
        assert_eq!(
            fs::read(install.join("exefs/foreign.txt")).unwrap(),
            b"keep"
        );
        let _ = fs::remove_dir_all(root);
    }

    fn minimal_pe_image(subsystem: u16, high_entropy: bool, dll: bool) -> Vec<u8> {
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
        bytes[optional + 60..optional + 64].copy_from_slice(&0x200_u32.to_le_bytes());
        bytes[optional + 68..optional + 70].copy_from_slice(&subsystem.to_le_bytes());
        let dll_char = if high_entropy { 0x8160_u16 } else { 0x8140_u16 };
        bytes[optional + 70..optional + 72].copy_from_slice(&dll_char.to_le_bytes());
        bytes[optional + 108..optional + 112].copy_from_slice(&16_u32.to_le_bytes());
        let section = optional + 240;
        bytes[section + 8..section + 12].copy_from_slice(&0x100_u32.to_le_bytes());
        bytes[section + 12..section + 16].copy_from_slice(&0x1000_u32.to_le_bytes());
        bytes[section + 16..section + 20].copy_from_slice(&0x100_u32.to_le_bytes());
        bytes[section + 20..section + 24].copy_from_slice(&0x200_u32.to_le_bytes());
        bytes
    }

    fn coff_object(seed: &str) -> Vec<u8> {
        let mut bytes = vec![0_u8; 64];
        bytes[0..2].copy_from_slice(&0x8664_u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&1_u16.to_le_bytes());
        let digest = sha256_bytes(seed.as_bytes());
        bytes[20..52].copy_from_slice(&digest.as_bytes()[..32]);
        bytes
    }

    fn dep_escape(text: &str) -> String {
        text.replace(' ', "\\ ")
    }

    fn upgrade_runtime(
        package_root: &Path,
        package: &mut WindowsPackageManifest,
        prefix: &str,
        exports: &[&str],
    ) {
        let dll = minimal_pe_image(2, false, true);
        let lib = build_import_library(exports);
        let map = b" 0001:00000000 foo 0000000180000000 D:\\a\\_work\\1\\obj\\foo.obj\n".to_vec();
        let dir = package_root.join("share/windows-runtime");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{prefix}_rt.dll")), &dll).unwrap();
        fs::write(dir.join(format!("{prefix}_rt.lib")), &lib).unwrap();
        fs::write(dir.join(format!("{prefix}_rt.map")), &map).unwrap();
        package.windows_runtime.titles.insert(
            prefix.to_string(),
            PackageRuntimeTitle {
                dll: format!("share/windows-runtime/{prefix}_rt.dll"),
                import_lib: format!("share/windows-runtime/{prefix}_rt.lib"),
                map: format!("share/windows-runtime/{prefix}_rt.map"),
                dll_sha256: sha256_bytes(&dll),
                import_lib_sha256: sha256_bytes(&lib),
                map_sha256: sha256_bytes(&map),
            },
        );
    }

    struct LinkFixture {
        install: PathBuf,
        package_root: PathBuf,
        package: WindowsPackageManifest,
        sources: Vec<PathBuf>,
    }

    fn link_fixture(root: &Path) -> LinkFixture {
        let package_root = root.join("pkg");
        let install = root.join("install");
        let app = install.join("app");
        let payload = synthetic_payload(&app);
        let nxrecomp = app.join("tools/python/Lib/site-packages/nxrecomp");
        fs::create_dir_all(&nxrecomp).unwrap();
        fs::write(nxrecomp.join("__init__.py"), b"# nxrecomp\n").unwrap();
        let sites = app.join("xc2/sites");
        fs::create_dir_all(&sites).unwrap();
        fs::write(sites.join("sites-main.txt"), b"main-sites\n").unwrap();
        let profile = GameKind::Xc2.profile();
        let exefs = install.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        for module in profile.modules {
            fs::write(exefs.join(module), format!("module-{module}")).unwrap();
        }
        let romfs = install.join("romfs");
        fs::create_dir_all(&romfs).unwrap();
        fs::write(romfs.join("bf2.ard"), b"archive").unwrap();
        let lift_root = install.join("build/lift");
        let mut sources = Vec::new();
        for module in profile.modules {
            let dir = lift_root.join(module);
            fs::create_dir_all(&dir).unwrap();
            let source = dir.join(format!("module_{module}.cpp"));
            fs::write(&source, format!("// lifted {module}\n")).unwrap();
            fs::write(dir.join("header.h"), format!("#pragma once // {module}\n")).unwrap();
            sources.push(source);
        }
        let lift = lift_inputs_hash(&app, &exefs, &sites);
        fs::create_dir_all(install.join("build")).unwrap();
        fs::write(
            install.join("build/install-manifest.json"),
            format!(
                "{}\n",
                serde_json::to_string(&serde_json::json!({"version": 1, "lift": lift})).unwrap()
            ),
        )
        .unwrap();
        let mut package = synthetic_package(&package_root, &[]);
        let required = required_runtime_exports("xc2");
        let required_refs: Vec<&str> = required.iter().map(String::as_str).collect();
        upgrade_runtime(&package_root, &mut package, "xc2", &required_refs);
        package.python_payload = Some(payload);
        package.toolchain = Some(crate::platform::manifests::PackageToolchain {
            zig: PackageZig {
                version: "0.17.0".into(),
                archive: "share/toolchain/zig.zip".into(),
                archive_sha256: "0".repeat(64),
                archive_size: 1,
                license: "licenses/zig-LICENSE".into(),
            },
        });
        let runtime_root = package_root.join("share/runtime-native");
        fs::create_dir_all(runtime_root.join("recomp/include/nxrecomp")).unwrap();
        fs::write(
            runtime_root.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        )
        .unwrap();
        fs::create_dir_all(runtime_root.join("include/nxrt")).unwrap();
        fs::write(
            runtime_root.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        )
        .unwrap();
        let zig_dir = install.join("work/native-windows/tools/zig-0.17.0");
        fs::create_dir_all(zig_dir.join("lib")).unwrap();
        fs::write(zig_dir.join("zig.exe"), b"fake-zig-0.17.0").unwrap();
        LinkFixture {
            install,
            package_root,
            package,
            sources,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LinkRunnerMode {
        Success,
        FailCompile,
        FailParallelBatch,
        FailLink,
        CancelOnCompile,
        CancelOnLink,
    }

    struct LinkRunner {
        mode: std::cell::RefCell<LinkRunnerMode>,
        calls: std::cell::RefCell<Vec<AdapterCommand>>,
        cancel: Option<CancelToken>,
    }

    impl LinkRunner {
        fn new(mode: LinkRunnerMode) -> Self {
            Self {
                mode: std::cell::RefCell::new(mode),
                calls: std::cell::RefCell::new(Vec::new()),
                cancel: None,
            }
        }

        fn with_cancel(mode: LinkRunnerMode, cancel: CancelToken) -> Self {
            Self {
                mode: std::cell::RefCell::new(mode),
                calls: std::cell::RefCell::new(Vec::new()),
                cancel: Some(cancel),
            }
        }

        fn set_mode(&self, mode: LinkRunnerMode) {
            *self.mode.borrow_mut() = mode;
        }

        fn take_calls(&self) -> Vec<AdapterCommand> {
            std::mem::take(&mut *self.calls.borrow_mut())
        }
    }

    fn arg_after(args: &[String], name: &str) -> Option<String> {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    }

    fn rewrite_marker_to_old_inline_define(marker_path: &Path) -> ObjectMarker {
        let marker: ObjectMarker = serde_json::from_slice(&fs::read(marker_path).unwrap()).unwrap();
        assert!(marker.defines.is_empty());
        let mut identity = marker.to_identity();
        identity.defines = vec!["-DNX_INLINE_INDIRECT".into()];
        assert_ne!(identity.key(), marker.key);
        let old_marker = ObjectMarker::from_identity(
            &identity,
            marker.object_size,
            marker.object_sha256.clone(),
        );
        let mut bytes = serde_json::to_vec_pretty(&old_marker).unwrap();
        bytes.push(b'\n');
        fs::write(marker_path, bytes).unwrap();
        old_marker
    }

    impl CommandRunner for LinkRunner {
        fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
            self.calls.borrow_mut().push(command.clone());
            if command.args.iter().any(|arg| arg == "-c") {
                match *self.mode.borrow() {
                    LinkRunnerMode::FailCompile => {
                        return Ok(CommandOutput {
                            status: 1,
                            stdout: "compiler stdout".into(),
                            stderr: "compiler failure detail".into(),
                        });
                    }
                    LinkRunnerMode::CancelOnCompile => {
                        if let Some(cancel) = &self.cancel {
                            cancel.cancel();
                        }
                        return Err("interrupted while compile was running".into());
                    }
                    _ => {}
                }
                let source = arg_after(&command.args, "-c")
                    .ok_or_else(|| "compile command has no source".to_string())?;
                let temp_object = arg_after(&command.args, "-o")
                    .ok_or_else(|| "compile command has no object".to_string())?;
                let temp_dep = arg_after(&command.args, "-MF")
                    .ok_or_else(|| "compile command has no depfile".to_string())?;
                let source_path = PathBuf::from(&source);
                let content = fs::read_to_string(&source_path).unwrap_or_default();
                fs::write(&temp_object, coff_object(&format!("{source}:{content}")))
                    .map_err(|error| format!("could not write {temp_object}: {error}"))?;
                let header = source_path
                    .parent()
                    .map(|parent| parent.join("header.h"))
                    .unwrap_or_default();
                let dep_text = format!(
                    "{}: {} {}\n",
                    dep_escape(&temp_object),
                    dep_escape(&source),
                    dep_escape(&header.to_string_lossy())
                );
                fs::write(&temp_dep, dep_text)
                    .map_err(|error| format!("could not write {temp_dep}: {error}"))?;
                return Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                });
            }
            match *self.mode.borrow() {
                LinkRunnerMode::FailLink => {
                    return Ok(CommandOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "undefined symbol: missing_symbol".into(),
                    });
                }
                LinkRunnerMode::CancelOnLink => {
                    if let Some(cancel) = &self.cancel {
                        cancel.cancel();
                    }
                    return Err("interrupted while the link was running".into());
                }
                _ => {}
            }
            let output = arg_after(&command.args, "-o")
                .ok_or_else(|| "link command has no output".to_string())?;
            let mut hasher = Sha256::new();
            for arg in &command.args {
                hasher.update(arg.as_bytes());
                hasher.update(b"\0");
                if let Some(response) = arg.strip_prefix('@') {
                    if let Ok(text) = fs::read_to_string(response) {
                        hasher.update(text.as_bytes());
                        for line in text.lines() {
                            let object = line.trim().trim_matches('"');
                            if let Ok(bytes) = fs::read(object) {
                                hasher.update(&bytes);
                            }
                        }
                    }
                }
            }
            let mut exe = minimal_pe_image(3, true, false);
            exe.extend_from_slice(&hasher.finalize()[..16]);
            fs::write(&output, exe)
                .map_err(|error| format!("could not write {output}: {error}"))?;
            Ok(CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        fn run_batch(
            &self,
            commands: &[AdapterCommand],
            _jobs: u32,
            cancel: &CancelToken,
            log: &mut dyn Write,
            on_progress: &mut dyn FnMut(usize, usize, usize),
        ) -> Result<Vec<CommandOutput>, BatchFailure> {
            if !matches!(*self.mode.borrow(), LinkRunnerMode::FailParallelBatch) {
                let mut outputs = Vec::with_capacity(commands.len());
                for (index, command) in commands.iter().enumerate() {
                    if cancel.is_cancelled() {
                        return Err(BatchFailure {
                            index: None,
                            message: "interrupted while the batch was running".into(),
                            interrupted: true,
                            status: None,
                            stderr_tail: None,
                        });
                    }
                    let output = self.run(command).map_err(|message| BatchFailure {
                        index: Some(index),
                        interrupted: cancel.is_cancelled() || message.contains("interrupted"),
                        message,
                        status: None,
                        stderr_tail: None,
                    })?;
                    if output.status != 0 {
                        return Err(BatchFailure {
                            index: Some(index),
                            message: format!(
                                "{} exited with status {}; {}",
                                command.program.display(),
                                output.status,
                                output.stderr.trim()
                            ),
                            interrupted: false,
                            status: Some(output.status),
                            stderr_tail: Some(output.stderr.clone()),
                        });
                    }
                    outputs.push(output);
                    on_progress(index, outputs.len(), commands.len());
                }
                return Ok(outputs);
            }
            let last = commands.len().saturating_sub(1);
            let mut outputs = Vec::with_capacity(commands.len());
            for (index, command) in commands.iter().enumerate() {
                if index < last {
                    let output = self.run(command).map_err(|message| BatchFailure {
                        index: Some(index),
                        interrupted: false,
                        message,
                        status: None,
                        stderr_tail: None,
                    })?;
                    let _ = log.write_all(output.stdout.as_bytes());
                    outputs.push(output);
                    on_progress(index, outputs.len(), commands.len());
                    continue;
                }
                self.calls.borrow_mut().push(command.clone());
                let temp_object = arg_after(&command.args, "-o").ok_or_else(|| BatchFailure {
                    index: Some(index),
                    interrupted: false,
                    message: "compile command has no object".into(),
                    status: None,
                    stderr_tail: None,
                })?;
                fs::write(&temp_object, b"MZpartial").unwrap();
                return Err(BatchFailure {
                    index: Some(index),
                    message: format!(
                        "{} exited with status 1; clang frontend command failed due to signal; zig: note: diagnostic msg: Error generating preprocessed source(s).",
                        command.program.display()
                    ),
                    interrupted: false,
                    status: Some(1),
                    stderr_tail: Some(
                        "clang frontend command failed due to signal\nzig: note: diagnostic msg: Error generating preprocessed source(s).".into(),
                    ),
                });
            }
            Ok(outputs)
        }
    }

    fn link_engine_for<'a>(
        game: GameKind,
        runner: &'a LinkRunner,
        fixture: &LinkFixture,
        jobs: u32,
    ) -> NativeWindowsSetup<'a> {
        NativeWindowsSetup {
            runner,
            paths: WindowsSetupPaths::new(&fixture.install, &fixture.package_root),
            package: fixture.package.clone(),
            game,
            jobs,
            jobs_reason: String::new(),
        }
    }

    fn link_engine<'a>(
        runner: &'a LinkRunner,
        fixture: &LinkFixture,
        jobs: u32,
    ) -> NativeWindowsSetup<'a> {
        link_engine_for(GameKind::Xc2, runner, fixture, jobs)
    }

    fn generation_snapshot(install: &Path) -> BTreeMap<String, Vec<u8>> {
        let names = [
            "xc2_boot.exe",
            "xc2_rt.dll",
            "runtime/xc2_rt.lib",
            "runtime/xc2_rt.map",
            "build/install-manifest.json",
            "build/native-windows/install-manifest.json",
        ];
        let mut out = BTreeMap::new();
        for name in names {
            if let Ok(bytes) = fs::read(install.join(name)) {
                out.insert(name.to_string(), bytes);
            }
        }
        out
    }

    fn tree_snapshot(root: &Path, directories: &[&str]) -> BTreeMap<String, Vec<u8>> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                if path.is_dir() {
                    walk(base, &path, out);
                } else if path.is_file() {
                    let relative = path
                        .strip_prefix(base)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    if let Ok(bytes) = fs::read(&path) {
                        out.insert(relative, bytes);
                    }
                }
            }
        }
        let mut out = BTreeMap::new();
        for directory in directories {
            let root_dir = root.join(directory);
            if root_dir.is_dir() {
                walk(&root_dir, &root_dir, &mut out);
            }
        }
        out
    }

    fn temp_outputs(install: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let root = install.join(WINDOWS_OBJECTS_REL);
        let Ok(modules) = fs::read_dir(&root) else {
            return out;
        };
        for module in modules.flatten() {
            if !module.path().is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(module.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains(".tmp-") {
                    out.push(entry.path());
                }
            }
        }
        out
    }

    fn progress_done_total(line: &str) -> (usize, usize) {
        let rest = line.strip_prefix("@progress link ").unwrap();
        let mut parts = rest.split_whitespace();
        let done = parts.next().unwrap().parse().unwrap();
        let total = parts.next().unwrap().parse().unwrap();
        (done, total)
    }

    fn compile_call_count(calls: &[AdapterCommand]) -> usize {
        calls
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "-c"))
            .count()
    }

    fn compile_call_sources(calls: &[AdapterCommand]) -> Vec<String> {
        calls
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "-c"))
            .filter_map(|call| arg_after(&call.args, "-c"))
            .map(|source| {
                let path = PathBuf::from(source);
                let module = path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                let file = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                format!("{module}/{file}")
            })
            .collect()
    }

    #[test]
    fn compile_job_resolver_matches_the_linux_policy() {
        let explicit = resolve_compile_jobs(4, 16, Some(64 * GIB), None);
        assert_eq!(explicit.jobs, 4);
        assert!(explicit.reason.contains("explicit"), "{}", explicit.reason);
        let clamped = resolve_compile_jobs(99, 16, Some(64 * GIB), None);
        assert_eq!(clamped.jobs, 32);
        assert!(clamped.reason.contains("clamped"), "{}", clamped.reason);
        let auto = resolve_compile_jobs(0, 8, Some(64 * GIB), None);
        assert_eq!(auto.jobs, 7, "CPU minus one wins under the memory cap");
        assert!(auto.reason.contains("auto"), "{}", auto.reason);
        assert!(auto.reason.contains("8 effective"), "{}", auto.reason);
        assert_eq!(auto.memory_budget_bytes, 24 * GIB);
        let memory = resolve_compile_jobs(0, 8, Some(8 * GIB), None);
        assert_eq!(memory.jobs, 4);
        assert_eq!(resolve_compile_jobs(0, 8, Some(GIB + 1), None).jobs, 1);
        assert_eq!(resolve_compile_jobs(0, 8, Some(0), None).jobs, 1);
        assert_eq!(resolve_compile_jobs(0, 1, Some(64 * GIB), None).jobs, 1);
        assert_eq!(resolve_compile_jobs(0, 64, Some(64 * GIB), None).jobs, 12);
        let configured = resolve_compile_jobs(0, 8, Some(16 * GIB), Some(6 * GIB));
        assert_eq!(configured.jobs, 3);
        assert_eq!(configured.memory_budget_bytes, 6 * GIB);
        let unknown_memory = resolve_compile_jobs(0, 8, None, None);
        assert_eq!(unknown_memory.jobs, 7);
        assert!(host_effective_cpus() >= 1);
    }

    #[test]
    fn depfile_parser_handles_windows_paths_escapes_and_continuations() {
        let text = "C:\\build\\out\\a.o: \\\r\n  C:\\work\\a\\ b\\src\\a\\ c.cpp \\\r\n  C:\\build\\inc\\x.h\r\nC:\\build\\inc\\x.h:\r\n";
        assert_eq!(
            parse_depfile(text).unwrap(),
            vec![
                "C:\\work\\a b\\src\\a c.cpp".to_string(),
                "C:\\build\\inc\\x.h".to_string()
            ]
        );
        let escaped = parse_depfile("out.o: one\\ two.cpp hash\\#file.h dollar$$file.h\n").unwrap();
        assert_eq!(
            escaped,
            vec![
                "one two.cpp".to_string(),
                "hash#file.h".to_string(),
                "dollar$file.h".to_string()
            ]
        );
        assert!(parse_depfile("not a rule").is_err());
    }

    fn sample_identity() -> ObjectIdentity {
        ObjectIdentity {
            schema: OBJECT_MARKER_SCHEMA.into(),
            module: "main".into(),
            stem: "module_main".into(),
            target: COMPILE_TARGET.into(),
            compiler: CompilerIdentity {
                version: "0.17.0".into(),
                executable_sha256: "a".repeat(64),
                executable_size: 1234,
                target: COMPILE_TARGET.into(),
            },
            flags: compile_flags(),
            defines: compile_defines(),
            include_roots: vec!["/recomp".into(), "/nxrt".into(), "/lift/main".into()],
            source: "/lift/main/module_main.cpp".into(),
            source_sha256: "b".repeat(64),
            dependencies: DependencyIdentity {
                strategy: DEPFILE_STRATEGY.into(),
                entries: vec![DependencyHash {
                    path: "/lift/main/header.h".into(),
                    sha256: "c".repeat(64),
                }],
                digest: None,
            },
        }
    }

    #[test]
    fn object_identity_and_marker_invalidation_matrix() {
        let base = sample_identity();
        let key = base.key();
        assert_eq!(key.len(), 64);
        assert_eq!(base.key(), key, "identity key is deterministic");
        let marker = ObjectMarker::from_identity(&base, 64, "d".repeat(64));
        assert_eq!(marker.key, key);
        assert_eq!(marker.to_identity(), base);
        assert_eq!(marker.object_size, 64);
        let mut changed = base.clone();
        changed.compiler.version = "0.17.1".into();
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.compiler.executable_sha256 = "e".repeat(64);
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.compiler.executable_size += 1;
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.flags.swap(0, 1);
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.defines.push("-DNX_OTHER".into());
        assert_ne!(changed.key(), key);
        let mut old_policy = base.clone();
        old_policy.defines = vec!["-DNX_INLINE_INDIRECT".into()];
        assert_ne!(old_policy.key(), key);
        assert!(base.defines.is_empty());
        let mut changed = base.clone();
        changed.include_roots.reverse();
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.source_sha256 = "f".repeat(64);
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.dependencies.entries[0].sha256 = "0".repeat(64);
        assert_ne!(changed.key(), key);
        let mut changed = base.clone();
        changed.dependencies.entries[0].path = "/lift/main/other.h".into();
        assert_ne!(changed.key(), key);
    }

    #[test]
    fn lift_sources_require_the_title_module_set_and_sort_deterministically() {
        let root = temp("lift-order");
        let lift_root = root.join("build/lift");
        let profile = GameKind::Xc2.profile();
        for module in profile.modules {
            let dir = lift_root.join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"//\n").unwrap();
        }
        fs::write(lift_root.join("main/zz.cpp"), b"//\n").unwrap();
        fs::write(lift_root.join("main/aa.cpp"), b"//\n").unwrap();
        fs::create_dir_all(lift_root.join("unexpected")).unwrap();
        let error = collect_lift_sources(&lift_root, profile.modules).unwrap_err();
        assert!(error.contains("outside the title profile"), "{error}");
        fs::remove_dir(lift_root.join("unexpected")).unwrap();
        let sources = collect_lift_sources(&lift_root, profile.modules).unwrap();
        let labels: Vec<String> = sources
            .iter()
            .map(|path| {
                let module = path
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy();
                format!("{module}/{}", path.file_name().unwrap().to_string_lossy())
            })
            .collect();
        assert_eq!(labels[0], "main/aa.cpp");
        assert_eq!(labels[1], "main/module_main.cpp");
        assert_eq!(labels[2], "main/zz.cpp");
        assert_eq!(labels[3], "sdk/module_sdk.cpp");
        assert_eq!(labels[6], "subsdk2/module_subsdk2.cpp");
        assert_eq!(labels.last().unwrap(), "rtld/module_rtld.cpp");
        fs::remove_file(lift_root.join("rtld/module_rtld.cpp")).unwrap();
        let error = collect_lift_sources(&lift_root, profile.modules).unwrap_err();
        assert!(error.contains("lift is incomplete"), "{error}");
        fs::remove_dir_all(lift_root.join("rtld")).unwrap();
        let error = collect_lift_sources(&lift_root, profile.modules).unwrap_err();
        assert!(error.contains("is missing"), "{error}");
    }

    #[test]
    fn link_hash_v2_changes_with_every_identity_component() {
        let mut input = LinkHashInput {
            schema: "native-windows-link-v2".into(),
            game: "xb2".into(),
            target: COMPILE_TARGET.into(),
            cpu: WINDOWS_CPU_VARIANT.into(),
            compiler: CompilerIdentity {
                version: "0.17.0".into(),
                executable_sha256: "a".repeat(64),
                executable_size: 100,
                target: COMPILE_TARGET.into(),
            },
            flags: compile_flags(),
            defines: compile_defines(),
            include_roots: vec!["/recomp".into(), "/nxrt".into()],
            objects: vec![LinkObjectIdentity {
                module: "main".into(),
                stem: "module_main".into(),
                identity_key: "1".repeat(64),
                object_sha256: "2".repeat(64),
                object_size: 64,
            }],
            stub_sha256: "3".repeat(64),
            runtime_dll_sha256: "4".repeat(64),
            runtime_import_lib_sha256: "5".repeat(64),
            abi_sha256: "6".repeat(64),
            abi_version: 3,
            k_abi_version: 3,
            runtime_abi_version: 3,
            lift_tool: "7".repeat(64),
            lift_modules: BTreeMap::from([("main".to_string(), "8".repeat(64))]),
        };
        let base = link_hash_v2(&input);
        assert_eq!(base.len(), 64);
        assert_eq!(link_hash_v2(&input), base);
        let mutate = |apply: &dyn Fn(&mut LinkHashInput)| {
            let mut copy = input.clone();
            apply(&mut copy);
            assert_ne!(link_hash_v2(&copy), base);
        };
        mutate(&|value| value.compiler.executable_sha256 = "b".repeat(64));
        mutate(&|value| value.flags.push("-O2".into()));
        mutate(&|value| value.defines.push("-DNX_OTHER".into()));
        let mut old_policy = input.clone();
        old_policy.defines = vec!["-DNX_INLINE_INDIRECT".into()];
        assert_ne!(link_hash_v2(&old_policy), base);
        assert_ne!(
            executable_link_hash(&old_policy),
            executable_link_hash(&input)
        );
        mutate(&|value| value.include_roots.push("/lift/main".into()));
        mutate(&|value| {
            value.objects[0].object_sha256 = "9".repeat(64);
        });
        mutate(&|value| {
            value.objects[0].identity_key = "a".repeat(64);
        });
        mutate(&|value| value.stub_sha256 = "b".repeat(64));
        mutate(&|value| value.runtime_dll_sha256 = "b".repeat(64));
        mutate(&|value| value.runtime_import_lib_sha256 = "b".repeat(64));
        mutate(&|value| value.abi_sha256 = "b".repeat(64));
        mutate(&|value| {
            value.lift_modules.insert("main".into(), "b".repeat(64));
        });
        input.objects.push(LinkObjectIdentity {
            module: "sdk".into(),
            stem: "module_sdk".into(),
            identity_key: "b".repeat(64),
            object_sha256: "c".repeat(64),
            object_size: 64,
        });
        assert_ne!(link_hash_v2(&input), base);
    }

    #[test]
    fn link_publishes_verifies_reuses_objects_and_keeps_lift_untouched() {
        let root = temp("link-success");
        let fixture = link_fixture(&root);
        let protected = tree_snapshot(&fixture.install, &["build/lift", "app", "exefs"]);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        let mut log = Vec::new();
        let mut progress = Vec::new();
        let outcome = engine
            .link_with_progress(
                &cancel,
                &mut log,
                Some(&mut |line| progress.push(line.to_string())),
            )
            .unwrap();
        assert_eq!(
            progress_done_total(progress.last().unwrap()),
            (fixture.sources.len(), fixture.sources.len())
        );
        let mut last_done = 0;
        for line in &progress {
            let (done, total) = progress_done_total(line);
            assert_eq!(total, fixture.sources.len());
            assert!(done >= last_done && done <= total, "{line}");
            last_done = done;
        }
        assert_eq!(
            compile_call_count(&runner.calls.borrow()),
            fixture.sources.len()
        );
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(crate::platform::native_windows::native_ready(
            &fixture.install,
            GameKind::Xc2
        ));
        let manifest =
            crate::platform::persistence::read_windows_install_manifest(&fixture.install).unwrap();
        assert_eq!(manifest.link, outcome.link);
        assert_eq!(manifest.link.len(), 64);
        manifest.verify_on_disk(&fixture.install).unwrap();
        assert_eq!(manifest.artifact.sha256, outcome.artifact_sha256);
        let marker_path = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/module_main.o.identity.json");
        let marker: ObjectMarker =
            serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        assert_eq!(marker.schema, OBJECT_MARKER_SCHEMA);
        assert_eq!(marker.module, "main");
        assert_eq!(marker.stem, "module_main");
        assert_eq!(marker.key.len(), 64);
        assert_eq!(marker.dependency_strategy, DEPFILE_STRATEGY);
        assert!(!marker.dependencies.is_empty());
        assert_eq!(
            marker.object_sha256,
            sha256_file(
                &fixture
                    .install
                    .join(WINDOWS_OBJECTS_REL)
                    .join("main/module_main.o")
            )
            .unwrap()
        );
        let rsp =
            fs::read_to_string(fixture.install.join(WINDOWS_WORK_REL).join("objects.rsp")).unwrap();
        let expected: Vec<String> = fixture
            .sources
            .iter()
            .map(|source| {
                let module = source
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy();
                let stem = source.file_stem().unwrap().to_string_lossy();
                format!(
                    "\"{}\"\n",
                    fixture
                        .install
                        .join(WINDOWS_OBJECTS_REL)
                        .join(module.as_ref())
                        .join(format!("{stem}.o"))
                        .to_string_lossy()
                )
            })
            .collect();
        assert_eq!(rsp, expected.join(""));

        runner.take_calls();
        let mut second_log = Vec::new();
        let mut second_progress = Vec::new();
        let second = engine
            .link_with_progress(
                &cancel,
                &mut second_log,
                Some(&mut |line| second_progress.push(line.to_string())),
            )
            .unwrap();
        assert_eq!(second.link, outcome.link);
        assert_eq!(
            compile_call_count(&runner.calls.borrow()),
            0,
            "unchanged objects are reused"
        );
        assert!(second_progress.iter().any(|line| line.contains("reusing")));
        assert_eq!(
            progress_done_total(second_progress.last().unwrap()),
            (fixture.sources.len(), fixture.sources.len())
        );
        assert_eq!(
            tree_snapshot(&fixture.install, &["build/lift", "app", "exefs"]),
            protected
        );
        assert!(temp_outputs(&fixture.install).is_empty());
        assert!(link_complete(&fixture.install, GameKind::Xc2));
    }

    #[test]
    fn compile_failure_reports_source_output_and_preserves_generation_and_objects() {
        let root = temp("link-compile-fail");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        let generation = generation_snapshot(&fixture.install);
        let object_path = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/module_main.o");
        let marker_path = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/module_main.o.identity.json");
        let object_before = fs::read(&object_path).unwrap();
        let marker_before = fs::read(&marker_path).unwrap();
        let source = fixture.install.join("build/lift/main/module_main.cpp");
        fs::write(&source, b"// changed source\n").unwrap();
        runner.set_mode(LinkRunnerMode::FailCompile);
        let error = engine.link(&cancel, &mut Vec::new()).unwrap_err();
        assert!(error.contains("main/module_main.cpp"), "{error}");
        assert!(error.contains("compiler failure detail"), "{error}");
        assert!(error.contains("status 1"), "{error}");
        assert_eq!(generation_snapshot(&fixture.install), generation);
        assert_eq!(fs::read(&object_path).unwrap(), object_before);
        assert_eq!(fs::read(&marker_path).unwrap(), marker_before);
        assert!(temp_outputs(&fixture.install).is_empty());
        assert!(link_complete(&fixture.install, GameKind::Xc2));
    }

    #[test]
    fn failed_parallel_batch_preserves_verified_objects_and_records_the_failing_unit() {
        let root = temp("link-compile-partial");
        let fixture = link_fixture(&root);
        let total = fixture.sources.len();
        assert!(total > 2, "fixture has several lifted units");
        let failing_source = fixture.sources.last().unwrap();
        let failing_module = failing_source
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        let failing_name = failing_source.file_name().unwrap().to_string_lossy();
        let failing_label = format!("{failing_module}/{failing_name}");
        let runner = LinkRunner::new(LinkRunnerMode::FailParallelBatch);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();

        let mut log = Vec::new();
        let error = engine.link(&cancel, &mut log).unwrap_err();
        assert!(error.contains(&failing_label), "{error}");
        assert!(error.contains("status 1"), "{error}");
        assert!(error.contains("clang frontend command failed"), "{error}");
        assert!(
            error.contains(&format!("preserved {} compiled object(s)", total - 1)),
            "{error}"
        );
        assert!(error.contains("diagnostic record"), "{error}");
        assert!(temp_outputs(&fixture.install).is_empty());
        let objects = fixture.install.join(WINDOWS_OBJECTS_REL);
        for source in &fixture.sources[..total - 1] {
            let module = source
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy();
            let stem = source.file_stem().unwrap().to_string_lossy();
            let dir = objects.join(module.as_ref());
            assert!(dir.join(format!("{stem}.o")).is_file(), "{module}/{stem}");
            assert!(dir.join(format!("{stem}.o.d")).is_file(), "{module}/{stem}");
            assert!(
                dir.join(format!("{stem}.o.{OBJECT_MARKER_SUFFIX}"))
                    .is_file(),
                "{module}/{stem}"
            );
        }
        let failed_object = objects.join(failing_module.as_ref()).join(format!(
            "{}.o",
            failing_source.file_stem().unwrap().to_string_lossy()
        ));
        assert!(
            !failed_object.exists(),
            "the failed unit's partial object must not be published"
        );
        assert!(!link_current(&fixture.install, GameKind::Xc2));

        let failure_path = fixture.install.join(WINDOWS_COMPILE_FAILURE_REL);
        let record: Value = serde_json::from_slice(&fs::read(&failure_path).unwrap()).unwrap();
        assert_eq!(record["unit"], failing_label.as_str());
        assert_eq!(record["status"], 1);
        assert_eq!(record["jobs"], 2);
        assert_eq!(record["compiler_version"], "0.17.0");
        let failing_sha = sha256_file(failing_source).unwrap();
        assert_eq!(record["source_sha256"], failing_sha.as_str());
        assert!(record["command"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .any(|part| part == "-c"));
        assert!(record["command"].as_str().unwrap().contains(&*failing_name));
        assert!(!record["command"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .any(|part| part == "-DNX_INLINE_INDIRECT"));
        assert_eq!(record["defines"], serde_json::json!([]));
        assert_eq!(
            record["source"].as_str(),
            Some(failing_source.to_string_lossy().as_ref())
        );
        assert_eq!(record["compiler_target"].as_str(), Some(COMPILE_TARGET));
        let zig_sha = sha256_file(
            &fixture
                .install
                .join("work/native-windows/tools/zig-0.17.0/zig.exe"),
        )
        .unwrap();
        assert_eq!(record["compiler_sha256"].as_str(), Some(zig_sha.as_str()));
        assert_eq!(
            record["stderr_tail"].as_str().unwrap(),
            "clang frontend command failed due to signal\nzig: note: diagnostic msg: Error generating preprocessed source(s)."
        );
        assert!(record["previous"].is_null());
        assert_eq!(record["repeat"]["same_unit"], false);
        let log_text = String::from_utf8_lossy(&log).to_string();
        assert!(
            log_text.contains(&format!("compile failure: unit {failing_label}")),
            "{log_text}"
        );
        assert!(record["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|flag| flag.as_str() == Some("-O1")));

        // A second failure on the same unit records the repetition without requiring a full dump.
        runner.take_calls();
        let mut second_log = Vec::new();
        let error = engine.link(&cancel, &mut second_log).unwrap_err();
        assert!(error.contains(&failing_label), "{error}");
        let record: Value = serde_json::from_slice(&fs::read(&failure_path).unwrap()).unwrap();
        assert_eq!(record["previous"]["unit"], failing_label.as_str());
        assert_eq!(record["repeat"]["same_unit"], true);
        assert_eq!(record["repeat"]["same_source_sha256"], true);
        assert!(String::from_utf8_lossy(&second_log).contains("repeated unit"));

        // A successful rerun reuses every preserved object and compiles only the failed unit.
        runner.set_mode(LinkRunnerMode::Success);
        runner.take_calls();
        let outcome = engine.link(&cancel, &mut Vec::new()).unwrap();
        assert!(!outcome.link.is_empty());
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec![failing_label]
        );
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(
            !failure_path.exists(),
            "a successful compile clears the failure record"
        );
        assert!(temp_outputs(&fixture.install).is_empty());
    }

    #[test]
    fn failed_batch_reuses_compatible_objects_and_recompiles_an_old_define_object() {
        let root = temp("failed-batch-old-define");
        let fixture = link_fixture(&root);
        let total = fixture.sources.len();
        let failing_source = fixture.sources.last().unwrap();
        let failing_label = format!(
            "{}/{}",
            failing_source
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            failing_source.file_name().unwrap().to_string_lossy()
        );
        let old_define_source = &fixture.sources[0];
        let old_define_label = format!(
            "{}/{}",
            old_define_source
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            old_define_source.file_name().unwrap().to_string_lossy()
        );
        let reused_source = &fixture.sources[1];
        let reused_module = reused_source
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let reused_stem = reused_source
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let runner = LinkRunner::new(LinkRunnerMode::FailParallelBatch);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        let error = engine.link(&cancel, &mut Vec::new()).unwrap_err();
        assert!(
            error.contains(&format!("preserved {} compiled object(s)", total - 1)),
            "{error}"
        );
        let objects = fixture.install.join(WINDOWS_OBJECTS_REL);
        let old_marker_path = objects
            .join(old_define_source.parent().unwrap().file_name().unwrap())
            .join(format!(
                "{}.o.{OBJECT_MARKER_SUFFIX}",
                old_define_source.file_stem().unwrap().to_string_lossy()
            ));
        let old_marker = rewrite_marker_to_old_inline_define(&old_marker_path);
        let reused_marker_path = objects
            .join(&reused_module)
            .join(format!("{reused_stem}.o.{OBJECT_MARKER_SUFFIX}"));
        let reused_object_path = objects
            .join(&reused_module)
            .join(format!("{reused_stem}.o"));
        let reused_marker_before = fs::read(&reused_marker_path).unwrap();
        let reused_object_before = fs::read(&reused_object_path).unwrap();

        runner.set_mode(LinkRunnerMode::Success);
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        let compiled = compile_call_sources(&runner.calls.borrow());
        assert_eq!(compiled.len(), 2, "{compiled:?}");
        assert!(compiled.contains(&failing_label), "{compiled:?}");
        assert!(compiled.contains(&old_define_label), "{compiled:?}");
        assert_eq!(
            fs::read(&reused_marker_path).unwrap(),
            reused_marker_before,
            "a compatible preserved object and marker are reused unchanged"
        );
        assert_eq!(fs::read(&reused_object_path).unwrap(), reused_object_before);
        let marker: ObjectMarker =
            serde_json::from_slice(&fs::read(&old_marker_path).unwrap()).unwrap();
        assert!(marker.defines.is_empty());
        assert_ne!(marker.key, old_marker.key);
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(!fixture.install.join(WINDOWS_COMPILE_FAILURE_REL).exists());
        assert!(temp_outputs(&fixture.install).is_empty());
    }

    #[test]
    fn old_inline_define_markers_are_rejected_and_recompiled() {
        let root = temp("old-define-marker");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        let first = engine.link(&cancel, &mut Vec::new()).unwrap();
        let marker_path = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/module_main.o.identity.json");
        let old_marker = rewrite_marker_to_old_inline_define(&marker_path);
        runner.take_calls();
        let second = engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec!["main/module_main.cpp"]
        );
        assert_eq!(
            second.link, first.link,
            "recompiling the old-policy unit produces the current-policy link identity"
        );
        let marker: ObjectMarker =
            serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
        assert!(marker.defines.is_empty());
        assert_ne!(marker.key, old_marker.key);
        for call in runner
            .calls
            .borrow()
            .iter()
            .filter(|call| call.args.iter().any(|arg| arg == "-c"))
        {
            assert!(!call.args.iter().any(|arg| arg == "-DNX_INLINE_INDIRECT"));
        }
    }

    #[test]
    fn a_preserved_object_requires_its_dependency_file() {
        let root = temp("preserve-no-dep");
        let object = root.join("main").join("unit.o");
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        let temp_object = root.join("main").join(".unit.o.tmp");
        fs::write(&temp_object, coff_object("valid object without depfile")).unwrap();
        let task = BuildTask {
            module: "main".into(),
            stem: "unit".into(),
            source: root.join("main/unit.cpp"),
            source_label: root.join("main/unit.cpp").to_string_lossy().into_owned(),
            source_sha256: "a".repeat(64),
            include_roots: Vec::new(),
            object: object.clone(),
            dep: root.join("main/unit.o.d"),
            marker: root.join("main/unit.o.identity.json"),
            temp_object: temp_object.clone(),
            temp_dep: root.join("main/.unit.o.d.tmp"),
        };
        let compiler = CompilerIdentity {
            version: "0.17.0".into(),
            executable_sha256: "b".repeat(64),
            executable_size: 1,
            target: COMPILE_TARGET.into(),
        };
        let error = publish_build_task(
            &task,
            &root,
            &compiler,
            &compile_flags(),
            &compile_defines(),
            &mut FileHashCache::default(),
            &mut Vec::new(),
            true,
        )
        .unwrap_err();
        assert!(error.contains("no readable depfile"), "{error}");
        assert!(!object.exists());
        assert!(temp_object.is_file());
        cleanup_task_temp(&task);
    }

    #[test]
    fn link_failure_and_cancellation_preserve_the_previous_generation() {
        let root = temp("link-fail-cancel");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        let generation = generation_snapshot(&fixture.install);

        let source = fixture.install.join("build/lift/main/module_main.cpp");
        fs::write(&source, b"// force main rebuild\n").unwrap();
        runner.set_mode(LinkRunnerMode::FailLink);
        let error = engine.link(&cancel, &mut Vec::new()).unwrap_err();
        assert!(error.contains("did not link"), "{error}");
        assert!(error.contains("missing_symbol"), "{error}");
        assert_eq!(generation_snapshot(&fixture.install), generation);
        assert!(temp_outputs(&fixture.install).is_empty());
        assert!(link_complete(&fixture.install, GameKind::Xc2));

        fs::write(&source, b"// force another main rebuild\n").unwrap();
        let link_cancel = CancelToken::new();
        let cancel_runner =
            LinkRunner::with_cancel(LinkRunnerMode::CancelOnLink, link_cancel.clone());
        let cancel_engine = link_engine(&cancel_runner, &fixture, 2);
        let error = cancel_engine
            .link(&CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert_eq!(generation_snapshot(&fixture.install), generation);
        assert!(temp_outputs(&fixture.install).is_empty());

        fs::write(&source, b"// force compile cancellation\n").unwrap();
        let compile_cancel = CancelToken::new();
        let cancel_runner =
            LinkRunner::with_cancel(LinkRunnerMode::CancelOnCompile, compile_cancel.clone());
        let cancel_engine = link_engine(&cancel_runner, &fixture, 2);
        let error = cancel_engine
            .link(&CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert_eq!(generation_snapshot(&fixture.install), generation);
        assert!(temp_outputs(&fixture.install).is_empty());

        let pre_cancel = CancelToken::new();
        pre_cancel.cancel();
        let error = engine.link(&pre_cancel, &mut Vec::new()).unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert_eq!(generation_snapshot(&fixture.install), generation);
        assert!(link_complete(&fixture.install, GameKind::Xc2));
    }

    #[test]
    fn object_cache_handles_marker_dependency_size_and_tamper_checks() {
        let root = temp("object-cache");
        let fixture = link_fixture(&root);
        fs::write(
            fixture.install.join("build/lift/main/extra.cpp"),
            b"// extra source\n",
        )
        .unwrap();
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(compile_call_count(&runner.calls.borrow()), 8);

        fs::remove_file(fixture.install.join("build/lift/main/extra.cpp")).unwrap();
        let stale_object = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/extra.o");
        let stale_marker = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/extra.o.identity.json");
        assert!(stale_object.is_file());
        assert!(stale_marker.is_file());
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(compile_call_count(&runner.calls.borrow()), 0);
        assert!(!stale_object.exists());
        assert!(!stale_marker.exists());

        let header = fixture.install.join("build/lift/main/header.h");
        fs::write(&header, b"#pragma once // changed header\n").unwrap();
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec!["main/module_main.cpp"]
        );

        let sdk_source = fixture.install.join("build/lift/sdk/module_sdk.cpp");
        fs::write(&sdk_source, b"// changed sdk source\n").unwrap();
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec!["sdk/module_sdk.cpp"]
        );

        let main_marker = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("main/module_main.o.identity.json");
        fs::remove_file(&main_marker).unwrap();
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec!["main/module_main.cpp"]
        );
        assert!(main_marker.is_file());

        let sdk_object = fixture
            .install
            .join(WINDOWS_OBJECTS_REL)
            .join("sdk/module_sdk.o");
        fs::write(&sdk_object, coff_object("tampered sdk object")).unwrap();
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec!["sdk/module_sdk.cpp"]
        );

        let rtld_dir = fixture.install.join(WINDOWS_OBJECTS_REL).join("rtld");
        fs::remove_file(rtld_dir.join("module_rtld.o.identity.json")).unwrap();
        fs::write(rtld_dir.join("module_rtld.o"), coff_object("legacy")).unwrap();
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(
            compile_call_sources(&runner.calls.borrow()),
            vec!["rtld/module_rtld.cpp"]
        );
        assert!(rtld_dir.join("module_rtld.o.identity.json").is_file());

        let zig = fixture
            .install
            .join("work/native-windows/tools/zig-0.17.0/zig.exe");
        fs::write(&zig, b"fake-zig-0.17.1").unwrap();
        runner.take_calls();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(compile_call_count(&runner.calls.borrow()), 7);
        assert!(temp_outputs(&fixture.install).is_empty());
    }

    #[test]
    fn link_rejects_a_stale_lift_and_never_relifts() {
        let root = temp("link-stale-lift");
        let fixture = link_fixture(&root);
        fs::write(fixture.install.join("exefs/main"), b"changed module").unwrap();
        let protected = tree_snapshot(&fixture.install, &["build/lift", "app", "exefs"]);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let error = engine
            .link(&CancelToken::new(), &mut Vec::new())
            .unwrap_err();
        assert!(error.contains("recorded lift does not match"), "{error}");
        assert!(
            runner.calls.borrow().is_empty(),
            "no compiler or linker process starts for a stale lift"
        );
        assert!(!fixture.install.join(WINDOWS_OBJECTS_REL).exists());
        assert_eq!(
            tree_snapshot(&fixture.install, &["build/lift", "app", "exefs"]),
            protected,
            "the lift, app and ExeFS inputs stay byte-identical"
        );
    }

    #[test]
    fn publish_generation_rolls_back_on_failure_and_cancellation() {
        let root = temp("publish-rollback");
        let target_one = root.join("target-one");
        let target_two = root.join("target-two");
        let target_three = root.join("target-three");
        let target_four = root.join("target-four");
        fs::write(&target_one, b"old-one").unwrap();
        fs::write(&target_two, b"old-two").unwrap();
        let staged_one = root.join("staged-one");
        let staged_three = root.join("staged-three");
        let missing_staged = root.join("missing-staged");
        fs::write(&staged_one, b"new-one").unwrap();
        fs::write(&staged_three, b"new-three").unwrap();
        let targets = vec![
            (staged_one.clone(), target_one.clone()),
            (missing_staged.clone(), target_two.clone()),
        ];
        let error =
            publish_generation(&targets, &root.join("backup"), &CancelToken::new()).unwrap_err();
        assert!(error.contains("could not publish"), "{error}");
        assert!(
            error.contains("previous generation was restored"),
            "{error}"
        );
        assert_eq!(fs::read(&target_one).unwrap(), b"old-one");
        assert_eq!(fs::read(&target_two).unwrap(), b"old-two");

        let targets = vec![
            (staged_three.clone(), target_three.clone()),
            (missing_staged, target_four.clone()),
        ];
        let error =
            publish_generation(&targets, &root.join("backup2"), &CancelToken::new()).unwrap_err();
        assert!(
            error.contains("previous generation was restored"),
            "{error}"
        );
        assert!(!target_three.exists());
        assert!(!target_four.exists());

        let staged_cancel = root.join("staged-cancel");
        fs::write(&staged_cancel, b"new-cancel").unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = publish_generation(
            &[(staged_cancel, target_one.clone())],
            &root.join("backup3"),
            &cancel,
        )
        .unwrap_err();
        assert!(error.contains("interrupted"), "{error}");
        assert!(
            error.contains("previous generation was restored"),
            "{error}"
        );
        assert_eq!(fs::read(&target_one).unwrap(), b"old-one");

        let unchanged_staged = root.join("unchanged-staged");
        let unchanged_target = root.join("unchanged-target");
        fs::write(&unchanged_staged, b"same-bytes").unwrap();
        fs::write(&unchanged_target, b"same-bytes").unwrap();
        let published = publish_generation(
            &[(unchanged_staged.clone(), unchanged_target.clone())],
            &root.join("backup4"),
            &CancelToken::new(),
        )
        .unwrap();
        assert!(published.is_empty(), "identical target is not replaced");
        assert_eq!(fs::read(&unchanged_target).unwrap(), b"same-bytes");
        assert!(unchanged_staged.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn link_publish_failure_restores_the_previous_generation() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("link-publish-rollback");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        let generation = generation_snapshot(&fixture.install);
        fs::write(
            fixture.install.join("build/lift/main/module_main.cpp"),
            b"// force a new linked executable\n",
        )
        .unwrap();
        let build_dir = fixture.install.join("build");
        let original = fs::metadata(&build_dir).unwrap().permissions();
        fs::set_permissions(&build_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let result = engine.link(&cancel, &mut Vec::new());
        fs::set_permissions(&build_dir, original).unwrap();
        let error = result.unwrap_err();
        assert!(error.contains("could not publish"), "{error}");
        assert!(
            error.contains("previous generation was restored"),
            "{error}"
        );
        assert_eq!(generation_snapshot(&fixture.install), generation);
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(crate::platform::native_windows::native_ready(
            &fixture.install,
            GameKind::Xc2
        ));
        assert!(temp_outputs(&fixture.install).is_empty());
    }

    fn install_legacy_objects(fixture: &LinkFixture) {
        let objects = fixture.install.join(WINDOWS_OBJECTS_REL);
        for source in &fixture.sources {
            let module = source
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy();
            let stem = source.file_stem().unwrap().to_string_lossy();
            let dir = objects.join(module.as_ref());
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(format!("{stem}.o")),
                coff_object(&format!("legacy {module}/{stem}")),
            )
            .unwrap();
        }
    }

    fn write_legacy_generation(fixture: &LinkFixture, stub_sha: &str) -> String {
        let lift = read_lift(&fixture.install).unwrap();
        let runtime_root = fixture.package_root.join("share/runtime-native");
        let abi = abi_section(&runtime_root).unwrap();
        let runtime_lib = fs::read(
            fixture
                .package_root
                .join("share/windows-runtime/xc2_rt.lib"),
        )
        .unwrap();
        let runtime_dll = fs::read(
            fixture
                .package_root
                .join("share/windows-runtime/xc2_rt.dll"),
        )
        .unwrap();
        let runtime_lib_sha = sha256_bytes(&runtime_lib);
        let link = legacy_link_hash_v1(&lift, stub_sha, &runtime_lib_sha, &abi.sha256);
        let map_source = fs::read_to_string(
            fixture
                .package_root
                .join("share/windows-runtime/xc2_rt.map"),
        )
        .unwrap();
        let (sanitized, _) = sanitize_map_text(&map_source);
        let exe_bytes = minimal_pe_image(3, false, false);
        fs::write(fixture.install.join("xc2_boot.exe"), &exe_bytes).unwrap();
        let exports = required_runtime_exports("xc2");
        let profile = GameKind::Xc2.profile();
        let manifest = WindowsInstallManifest {
            version: 1,
            target: "native-windows".into(),
            game: "xb2".into(),
            lift: LiftSection {
                tool: lift.tool.clone(),
                modules: profile
                    .modules
                    .iter()
                    .filter_map(|module| {
                        lift.modules
                            .get(*module)
                            .map(|hash| ((*module).to_string(), hash.clone()))
                    })
                    .collect(),
            },
            link: link.clone(),
            abi,
            cpu: WINDOWS_CPU_VARIANT.into(),
            stub: stub_sha.to_string(),
            closure: link.clone(),
            runtime: RuntimeSection {
                dll: RuntimeDll {
                    path: "xc2_rt.dll".into(),
                    size: runtime_dll.len() as u64,
                    sha256: sha256_bytes(&runtime_dll),
                    machine: "0x8664".into(),
                    format: "PE32+".into(),
                    exports_sha256: sha256_bytes(exports.join("\n").as_bytes()),
                    build_stamp: None,
                },
                import_lib: RuntimeImportLib {
                    path: "runtime/xc2_rt.lib".into(),
                    sha256: runtime_lib_sha,
                },
                map: Some(RuntimeMap {
                    path: "runtime/xc2_rt.map".into(),
                    sha256: sha256_bytes(sanitized.as_bytes()),
                    sanitized: true,
                }),
                abi_version: 3,
                runtime_dlls: vec!["xc2_rt.dll".into()],
                exports,
            },
            artifact: ArtifactSection {
                path: "xc2_boot.exe".into(),
                format: "PE32+".into(),
                machine: "0x8664".into(),
                subsystem: "console".into(),
                high_entropy_va: false,
                size: exe_bytes.len() as u64,
                sha256: sha256_bytes(&exe_bytes),
            },
            lift_reused_from: None,
            executable_link: None,
            package: None,
        };
        let mut bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        bytes.push(b'\n');
        fs::create_dir_all(fixture.install.join("build/native-windows")).unwrap();
        fs::write(
            fixture
                .install
                .join("build/native-windows/install-manifest.json"),
            &bytes,
        )
        .unwrap();
        assert!(WindowsInstallManifest::parse(&bytes).is_ok());
        link
    }

    fn prepare_legacy_install(fixture: &LinkFixture) -> String {
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, fixture, 2);
        let stub = engine
            .write_stub(&fixture.install.join(WINDOWS_APP_REL))
            .unwrap();
        let stub_sha = sha256_file(&stub).unwrap();
        install_legacy_objects(fixture);
        let old_link = write_legacy_generation(fixture, &stub_sha);
        let _ = fs::remove_file(fixture.install.join("xc2_rt.dll"));
        let _ = fs::remove_dir_all(fixture.install.join("runtime"));
        assert!(!link_complete(&fixture.install, GameKind::Xc2));
        old_link
    }

    #[test]
    fn legacy_v1_markerless_objects_are_recompiled_under_the_safe_dispatch_policy() {
        let root = temp("legacy-recompile");
        let fixture = link_fixture(&root);
        let old_link = prepare_legacy_install(&fixture);
        let old_object = fs::read(
            fixture
                .install
                .join(WINDOWS_OBJECTS_REL)
                .join("main/module_main.o"),
        )
        .unwrap();
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        let mut log = Vec::new();
        let outcome = engine.link(&cancel, &mut log).unwrap();
        let log_text = String::from_utf8_lossy(&log);
        assert!(!log_text.contains("adopted"), "{log_text}");
        let calls = runner.calls.borrow();
        assert_eq!(compile_call_count(&calls), 7);
        assert_eq!(
            calls.len(),
            8,
            "all lifted units compile before the link command runs"
        );
        drop(calls);
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(crate::platform::native_windows::native_ready(
            &fixture.install,
            GameKind::Xc2
        ));
        let manifest =
            crate::platform::persistence::read_windows_install_manifest(&fixture.install).unwrap();
        assert_ne!(manifest.link, old_link);
        assert_eq!(manifest.link, outcome.link);
        assert!(fixture.install.join(&manifest.runtime.dll.path).is_file());
        assert!(fixture
            .install
            .join(&manifest.runtime.import_lib.path)
            .is_file());
        assert!(fixture
            .install
            .join(&manifest.runtime.map.as_ref().unwrap().path)
            .is_file());
        assert_ne!(
            fs::read(
                fixture
                    .install
                    .join(WINDOWS_OBJECTS_REL)
                    .join("main/module_main.o")
            )
            .unwrap(),
            old_object,
            "the markerless legacy object is replaced by a fresh compile"
        );
        for source in &fixture.sources {
            let module = source
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy();
            let stem = source.file_stem().unwrap().to_string_lossy();
            let marker_path = fixture
                .install
                .join(WINDOWS_OBJECTS_REL)
                .join(module.as_ref())
                .join(format!("{stem}.o.identity.json"));
            let marker: ObjectMarker =
                serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
            assert_eq!(marker.dependency_strategy, DEPFILE_STRATEGY);
            assert!(marker.defines.is_empty());
            assert_eq!(marker.key.len(), 64);
            let object = marker_path.with_file_name(format!("{stem}.o"));
            assert_eq!(marker.object_sha256, sha256_file(&object).unwrap());
        }

        runner.take_calls();
        let mut second_log = Vec::new();
        let second = engine.link(&cancel, &mut second_log).unwrap();
        assert_eq!(second.link, outcome.link);
        assert_eq!(compile_call_count(&runner.calls.borrow()), 0);
        assert!(!String::from_utf8_lossy(&second_log).contains("adopted"));
    }

    #[test]
    fn verified_legacy_v1_objects_are_not_adopted_without_the_old_inline_define() {
        assert!(compile_defines().is_empty());
        assert_eq!(LEGACY_V1_COMPILE_DEFINES, ["-DNX_INLINE_INDIRECT"]);
        let root = temp("legacy-policy");
        let fixture = link_fixture(&root);
        prepare_legacy_install(&fixture);
        let lift = read_lift(&fixture.install).unwrap();
        let stub = fixture.install.join(WINDOWS_STUB_REL).join("xc2_stub.cpp");
        let stub_sha = sha256_file(&stub).unwrap();
        let runtime_lib = fs::read(
            fixture
                .package_root
                .join("share/windows-runtime/xc2_rt.lib"),
        )
        .unwrap();
        let runtime_lib_sha = sha256_bytes(&runtime_lib);
        let abi = abi_section(&fixture.package_root.join("share/runtime-native")).unwrap();
        assert!(!legacy_adoption_eligible(
            &fixture.install,
            GameKind::Xc2,
            &lift,
            &stub_sha,
            &runtime_lib_sha,
            &abi,
        ));
    }

    #[test]
    fn link_publish_satisfies_shaders_done_and_play_contracts_and_resumes_runtime_only() {
        let root = temp("link-contracts");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        let error = engine.shaders(&cancel, &mut Vec::new()).unwrap_err();
        assert!(
            error.contains("not a verified native Windows artifact"),
            "{error}"
        );
        engine.link(&cancel, &mut Vec::new()).unwrap();
        runner.take_calls();
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(crate::platform::native_windows::native_ready(
            &fixture.install,
            GameKind::Xc2
        ));
        let manifest =
            crate::platform::persistence::read_windows_install_manifest(&fixture.install).unwrap();
        for relative in [
            manifest.runtime.dll.path.clone(),
            manifest.runtime.import_lib.path.clone(),
            manifest.runtime.map.as_ref().unwrap().path.clone(),
        ] {
            assert!(
                fixture.install.join(&relative).is_file(),
                "{relative} is visible at the manifest path"
            );
        }
        let shared: Value = serde_json::from_slice(
            &fs::read(fixture.install.join("build/install-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(shared["link"], Value::String(manifest.link.clone()));
        assert_eq!(shared["runtime_dlls"], serde_json::json!(["xc2_rt.dll"]));
        assert!(shared["lift"].is_object());
        let done = engine.done(&cancel, &mut Vec::new()).unwrap();
        assert!(done.contains("verifies"), "{done}");
        assert!(done_complete(&fixture.install, GameKind::Xc2));
        let error = engine.shaders(&cancel, &mut Vec::new()).unwrap_err();
        assert!(
            !error.contains("not a verified native Windows artifact"),
            "{error}"
        );
        let layout = crate::platform::native_windows::NativeWindowsLayout::for_game(
            GameKind::Xc2,
            &fixture.install,
        );
        let backend = crate::platform::native_windows::NativeWindowsBackend::new();
        let capability = backend.capability(&layout.launch_target());
        assert!(capability.available, "{:?}", capability.reason);
        let plan = backend.plan(
            &layout.launch_target(),
            &crate::backend::LaunchRequest::default(),
        );
        assert!(plan.is_ok(), "{:?}", plan.err());

        fs::remove_file(fixture.install.join(&manifest.runtime.dll.path)).unwrap();
        fs::remove_file(fixture.install.join(&manifest.runtime.import_lib.path)).unwrap();
        fs::remove_file(
            fixture
                .install
                .join(&manifest.runtime.map.as_ref().unwrap().path),
        )
        .unwrap();
        assert!(!link_complete(&fixture.install, GameKind::Xc2));
        let error = engine.shaders(&cancel, &mut Vec::new()).unwrap_err();
        assert!(
            error.contains("not a verified native Windows artifact"),
            "{error}"
        );
        runner.take_calls();
        let second = engine.link(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(second.link, manifest.link);
        assert_eq!(compile_call_count(&runner.calls.borrow()), 0);
        assert!(link_complete(&fixture.install, GameKind::Xc2));
        assert!(crate::platform::native_windows::native_ready(
            &fixture.install,
            GameKind::Xc2
        ));
        for relative in [
            manifest.runtime.dll.path.clone(),
            manifest.runtime.import_lib.path.clone(),
            manifest.runtime.map.as_ref().unwrap().path.clone(),
        ] {
            assert!(fixture.install.join(&relative).is_file());
        }
        let error = engine.shaders(&cancel, &mut Vec::new()).unwrap_err();
        assert!(
            !error.contains("not a verified native Windows artifact"),
            "{error}"
        );
        assert!(done_complete(&fixture.install, GameKind::Xc2));
        let capability = backend.capability(&layout.launch_target());
        assert!(capability.available, "{:?}", capability.reason);
    }

    #[test]
    fn native_ready_and_link_current_reject_a_manifest_lift_mismatch() {
        let root = temp("lift-mismatch");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        assert!(link_current(&fixture.install, GameKind::Xc2));
        assert!(crate::platform::native_windows::native_ready(
            &fixture.install,
            GameKind::Xc2
        ));

        let shared_path = fixture.install.join("build/install-manifest.json");
        let shared_original = fs::read(&shared_path).unwrap();
        let mut shared: Value = serde_json::from_slice(&shared_original).unwrap();
        shared["lift"]["modules"]["main"] = Value::String("f".repeat(64));
        fs::write(&shared_path, serde_json::to_vec(&shared).unwrap()).unwrap();
        assert!(
            !crate::platform::native_windows::native_ready(&fixture.install, GameKind::Xc2),
            "native_ready must compare the native and shared lift records"
        );
        assert!(!link_current(&fixture.install, GameKind::Xc2));
        fs::write(&shared_path, &shared_original).unwrap();

        let native_path = fixture
            .install
            .join("build/native-windows/install-manifest.json");
        let native_original = fs::read(&native_path).unwrap();
        let mut native: Value = serde_json::from_slice(&native_original).unwrap();
        native["lift"]["modules"]["main"] = Value::String("e".repeat(64));
        fs::write(&native_path, serde_json::to_vec(&native).unwrap()).unwrap();
        assert!(
            !crate::platform::native_windows::native_ready(&fixture.install, GameKind::Xc2),
            "native_ready must reject a different native lift hash"
        );
        assert!(!link_current(&fixture.install, GameKind::Xc2));
        fs::write(&native_path, &native_original).unwrap();

        // A changed ExeFS makes the current lift stale and forces a relink even though both
        // manifests still agree with each other.
        fs::write(fixture.install.join("exefs/main"), b"changed-main").unwrap();
        assert!(!link_current(&fixture.install, GameKind::Xc2));
        let layout = crate::platform::native_windows::NativeWindowsLayout::for_game(
            GameKind::Xc2,
            &fixture.install,
        );
        let capability = crate::platform::native_windows::NativeWindowsBackend::new()
            .capability(&layout.launch_target());
        assert!(!capability.available);
        assert!(capability.reason.unwrap().contains("lift"));
    }

    #[test]
    fn xb2_ingest_links_the_dump_dlc_into_the_normalized_view() {
        let root = temp("xb2-ingest-dlc");
        let install = root.join("install");
        let source = root.join("dump");
        write_xb2_link_source(&source);
        let addon = source.join("dlc/0100E95004038000/romfs");
        fs::create_dir_all(&addon).unwrap();
        fs::write(addon.join("bf2.ard"), b"dlc").unwrap();
        let ns2 = source.join("dlc/0100E95004039062/romfs");
        fs::create_dir_all(&ns2).unwrap();
        fs::write(ns2.join("bf2.ard"), b"upgrade").unwrap();
        let package_root = root.join("pkg");
        let package = synthetic_package(&package_root, &[]);
        let engine = NativeWindowsSetup {
            runner: &crate::setup::native_link::SystemRunner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package,
            game: GameKind::Xc2,
            jobs: 1,
            jobs_reason: String::new(),
        };
        let input = GameInput::Exefs {
            exefs: source.join("exefs"),
            romfs: source.join("romfs"),
        };
        let mut log = Vec::new();
        engine
            .ingest(&input, &CancelToken::new(), &mut log)
            .expect("ingest with add-on content");
        assert!(install
            .join("game/dlc-301/0100e95004038000/romfs/bf2.ard")
            .is_file());
        assert!(!install.join("game/dlc-301/0100e95004039062").exists());
        assert!(addon.is_dir());
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("XB2 DLC: linked 1 add-on(s)"), "{log}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn xb2_dlc_link_normalizes_nested_addons_and_skips_the_ns2_pack() {
        let root = temp("xb2-dlc");
        let install = root.join("install");
        let source = root.join("dump/dlc");
        let ns2 = source.join("0100E95004039062/romfs");
        fs::create_dir_all(&ns2).unwrap();
        fs::write(ns2.join("bf2.ard"), b"upgrade").unwrap();
        let addon = source.join("0100E95004038000");
        let old = addon.join("0/updates/100/program/0/romfs");
        let newer = addon.join("0/updates/65536/program/0/romfs");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&newer).unwrap();
        fs::write(old.join("bf2.ard"), b"old").unwrap();
        fs::write(newer.join("bf2.ard"), b"new").unwrap();
        let deep = source.join("0100e95004038001/0/data/0/romfs");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("content.bin"), b"data").unwrap();

        // Direct raw folder validation skips the NS2 pack and needs a direct add-on.
        assert_eq!(
            crate::platform::native_windows::windows_aoc_dir(&install, GameKind::Xc2),
            None
        );
        let direct = install.join("nup_dump/dlc/0100E95004038000/romfs");
        fs::create_dir_all(&direct).unwrap();
        assert_eq!(
            crate::platform::native_windows::windows_aoc_dir(&install, GameKind::Xc2),
            Some(install.join("nup_dump/dlc"))
        );
        fs::remove_dir_all(&direct).unwrap();

        let outcome = link_xb2_dlc(&install, std::slice::from_ref(&source)).unwrap();
        assert_eq!(outcome.source, Some(source.clone()));
        assert_eq!(outcome.linked.len(), 2, "{outcome:?}");
        assert!(!outcome.linked.contains(&"0100e95004039062".to_string()));
        assert_eq!(
            fs::read(install.join("game/dlc-301/0100e95004038000/romfs/bf2.ard")).unwrap(),
            b"new"
        );
        assert!(install
            .join("game/dlc-301/0100e95004038001/romfs/content.bin")
            .is_file());
        assert!(!install.join("game/dlc-301/0100e95004039062").exists());
        assert_eq!(
            crate::platform::native_windows::windows_aoc_dir(&install, GameKind::Xc2),
            Some(install.join("game/dlc-301"))
        );
        assert!(newer.is_dir(), "the source tree stays untouched");
        assert!(old.is_dir());
        assert!(deep.is_dir());

        // Idempotent: a second run reuses every link and creates nothing.
        let again = link_xb2_dlc(&install, std::slice::from_ref(&source)).unwrap();
        assert!(again.linked.is_empty(), "{again:?}");
        assert_eq!(again.reused.len(), 2, "{again:?}");

        // A stale link to another directory is replaced without touching that directory.
        let wrong = root.join("wrong-dlc");
        fs::create_dir_all(&wrong).unwrap();
        fs::write(wrong.join("keep.bin"), b"keep").unwrap();
        let link = install.join("game/dlc-301/0100e95004038000/romfs");
        SystemHostFs.remove_link(&link).unwrap();
        SystemHostFs.link_dir(&wrong, &link).unwrap();
        let replaced = link_xb2_dlc(&install, std::slice::from_ref(&source)).unwrap();
        assert!(replaced.linked.contains(&"0100e95004038000".to_string()));
        assert_eq!(fs::read(link.join("bf2.ard")).unwrap(), b"new");
        assert_eq!(fs::read(wrong.join("keep.bin")).unwrap(), b"keep");

        // An empty directory is replaced by a link; a non-empty real directory is reused.
        SystemHostFs.remove_link(&link).unwrap();
        fs::create_dir_all(&link).unwrap();
        let empty = link_xb2_dlc(&install, std::slice::from_ref(&source)).unwrap();
        assert!(empty.linked.contains(&"0100e95004038000".to_string()));
        assert!(inspect_path_entry(&link).unwrap().is_link());
        SystemHostFs.remove_link(&link).unwrap();
        fs::create_dir_all(&link).unwrap();
        fs::write(link.join("player.bin"), b"player").unwrap();
        let kept = link_xb2_dlc(&install, std::slice::from_ref(&source)).unwrap();
        assert!(kept.reused.contains(&"0100e95004038000".to_string()));
        assert_eq!(fs::read(link.join("player.bin")).unwrap(), b"player");

        // A file where the romfs link belongs is an actionable error.
        let _ = fs::remove_dir_all(&link);
        fs::write(&link, b"file").unwrap();
        let error = link_xb2_dlc(&install, &[source]).unwrap_err();
        assert!(error.contains("move it aside"), "{error}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn done_links_xb2_dlc_and_writes_the_resolved_romfs_and_aoc_paths() {
        let root = temp("done-dlc");
        let fixture = link_fixture(&root);
        let runner = LinkRunner::new(LinkRunnerMode::Success);
        let engine = link_engine(&runner, &fixture, 2);
        let cancel = CancelToken::new();
        engine.link(&cancel, &mut Vec::new()).unwrap();
        let addon = fixture.install.join("nup_dump/dlc/0100E95004038000/romfs");
        fs::create_dir_all(&addon).unwrap();
        fs::write(addon.join("bf2.ard"), b"dlc").unwrap();
        let done = engine.done(&cancel, &mut Vec::new()).unwrap();
        assert!(done.contains("verifies"), "{done}");
        assert!(fixture
            .install
            .join("game/dlc-301/0100e95004038000/romfs/bf2.ard")
            .is_file());
        let ini = fs::read_to_string(fixture.install.join("nxrt.ini")).unwrap();
        assert!(
            ini.contains(&format!(
                "romfs = {}",
                fixture.install.join("romfs").display()
            )),
            "{ini}"
        );
        assert!(
            ini.contains(&format!(
                "dir = {}",
                fixture.install.join("game/dlc-301").display()
            )),
            "{ini}"
        );
        // A second done reuses the link and leaves the ini unchanged.
        let before = fs::read(fixture.install.join("nxrt.ini")).unwrap();
        engine.done(&cancel, &mut Vec::new()).unwrap();
        assert_eq!(fs::read(fixture.install.join("nxrt.ini")).unwrap(), before);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prepare_command_uses_the_play_romfs_and_aoc_paths_for_every_title() {
        let root = temp("prepare-play-consistency");
        let package_root = root.join("pkg");
        let package = synthetic_package(&package_root, &[]);
        for game in GameKind::ALL {
            let install = root.join(format!("install-{game}"));
            let profile = game.profile();
            fs::create_dir_all(install.join("exefs")).unwrap();
            for module in profile.modules {
                fs::write(install.join("exefs").join(module), b"NSO0").unwrap();
            }
            fs::create_dir_all(install.join("romfs")).unwrap();
            match profile.romfs_archive {
                Some(archive) => {
                    fs::write(install.join("romfs").join(archive), b"archive").unwrap();
                }
                None => {
                    fs::write(install.join("romfs/data.bin"), b"data").unwrap();
                }
            }
            let dlc = install.join("nup_dump/dlc/0100000000000001/romfs");
            fs::create_dir_all(&dlc).unwrap();
            let engine = NativeWindowsSetup {
                runner: &crate::setup::native_link::SystemRunner,
                paths: WindowsSetupPaths::new(&install, &package_root),
                package: package.clone(),
                game,
                jobs: 1,
                jobs_reason: String::new(),
            };
            let harness = install.join(WINDOWS_HARNESS_REL).join("spirv_harness.exe");
            let log = install.join("work/native-windows/logs/prepare.log");
            let command = engine.prepare_command(&harness, &log, false).unwrap();
            let env: BTreeMap<&str, &str> = command
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            assert_eq!(
                env.get("NXRT_FS_ROMFS").copied(),
                Some(install.join("romfs").to_string_lossy().as_ref()),
                "{game}"
            );
            let expected_aoc = crate::platform::native_windows::windows_aoc_dir(&install, game)
                .expect("fixture DLC is valid");
            assert_eq!(
                env.get("NXRT_AOC_DIR").copied(),
                Some(expected_aoc.to_string_lossy().as_ref()),
                "{game}"
            );
            let _ = engine.write_nxrt_ini().unwrap();
            let ini = fs::read_to_string(install.join("nxrt.ini")).unwrap();
            assert!(
                ini.contains(&format!("romfs = {}", install.join("romfs").display())),
                "{game}: {ini}"
            );
            assert!(
                ini.contains(&format!("dir = {}", expected_aoc.display())),
                "{game}: {ini}"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fresh_xb3_nxrt_ini_seeds_the_baseline_template() {
        let root = temp("xb3-ini-fresh");
        let package_root = root.join("pkg");
        let package = synthetic_package(&package_root, &[]);
        let install = root.join("install");
        fs::create_dir_all(&install).unwrap();
        let engine = NativeWindowsSetup {
            runner: &crate::setup::native_link::SystemRunner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package,
            game: GameKind::Xc3,
            jobs: 1,
            jobs_reason: String::new(),
        };
        engine.write_nxrt_ini().unwrap();
        let text = fs::read_to_string(install.join("nxrt.ini")).unwrap();
        for expected in [
            "operation_mode = docked",
            "resolution = 1920x1080",
            "present_mode = fifo",
            "upscaler = taau",
            "frame_gen = 0",
            "render_quality = native",
            "lock_render_size = 1",
            "fps = 60",
            "; nxrt.ini: settings of the XC2 NS2 recomp runtime.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        let ini = crate::config::writer::Ini::parse(&text);
        for (section, key, path) in [
            ("fs", "exefs", install.join("exefs")),
            ("fs", "romfs", install.join("romfs")),
            ("fs", "mods", install.join("mods")),
            ("aoc", "dir", install.join("dlc")),
        ] {
            assert_eq!(
                ini.get(section, key),
                Some(path.to_string_lossy().into_owned()),
                "{section}.{key}: {text}"
            );
        }
        assert_eq!(
            ini.get("system", "language"),
            Some(
                GameKind::Xc3
                    .profile()
                    .unburger
                    .required_language
                    .to_string()
            ),
            "{text}"
        );
        assert_eq!(
            ini.get("mods", "order").as_deref(),
            Some("UNBURGER"),
            "{text}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn existing_minimal_xb3_nxrt_ini_keeps_its_body_without_the_baseline_seed() {
        let root = temp("xb3-ini-existing");
        let package_root = root.join("pkg");
        let package = synthetic_package(&package_root, &[]);
        let install = root.join("install");
        fs::create_dir_all(&install).unwrap();
        let original = "[system]\nlanguage = Japanese\n";
        fs::write(install.join("nxrt.ini"), original).unwrap();
        let engine = NativeWindowsSetup {
            runner: &crate::setup::native_link::SystemRunner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package,
            game: GameKind::Xc3,
            jobs: 1,
            jobs_reason: String::new(),
        };
        engine.write_nxrt_ini().unwrap();
        let text = fs::read_to_string(install.join("nxrt.ini")).unwrap();
        assert!(text.starts_with(original), "{text}");
        for absent in [
            "operation_mode = ",
            "resolution = ",
            "present_mode = ",
            "upscaler = ",
            "frame_gen = ",
            "render_quality = ",
            "lock_render_size = ",
            "fps = ",
            "order = ",
        ] {
            assert!(!text.contains(absent), "unexpected {absent:?} in {text}");
        }
        for (section, key, path) in [
            ("fs", "exefs", install.join("exefs")),
            ("fs", "romfs", install.join("romfs")),
            ("fs", "mods", install.join("mods")),
            ("aoc", "dir", install.join("dlc")),
        ] {
            assert_eq!(
                crate::config::writer::Ini::parse(&text).get(section, key),
                Some(path.to_string_lossy().into_owned()),
                "{section}.{key}: {text}"
            );
        }
        assert_eq!(
            crate::config::writer::Ini::parse(&text)
                .get("system", "language")
                .as_deref(),
            Some("Japanese"),
            "{text}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn second_xb3_nxrt_ini_write_keeps_player_edited_baseline_keys() {
        let root = temp("xb3-ini-edited");
        let package_root = root.join("pkg");
        let package = synthetic_package(&package_root, &[]);
        let install = root.join("install");
        fs::create_dir_all(&install).unwrap();
        let engine = NativeWindowsSetup {
            runner: &crate::setup::native_link::SystemRunner,
            paths: WindowsSetupPaths::new(&install, &package_root),
            package,
            game: GameKind::Xc3,
            jobs: 1,
            jobs_reason: String::new(),
        };
        engine.write_nxrt_ini().unwrap();
        let path = install.join("nxrt.ini");
        let first = fs::read_to_string(&path).unwrap();
        let edited = first
            .replace("operation_mode = docked", "operation_mode = handheld")
            .replace("resolution = 1920x1080", "resolution = 3840x2160")
            .replace("render_quality = native", "render_quality = quality")
            .replace("fps = 60", "fps = 120");
        assert_ne!(edited, first);
        fs::write(&path, &edited).unwrap();
        engine.write_nxrt_ini().unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert_eq!(second, edited, "{second}");
        for kept in [
            "operation_mode = handheld",
            "resolution = 3840x2160",
            "render_quality = quality",
            "fps = 120",
        ] {
            assert!(second.contains(kept), "missing {kept:?} in {second}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fresh_non_xb3_windows_nxrt_ini_does_not_seed_the_baseline_template() {
        let root = temp("ini-fresh-non-xb3");
        let package_root = root.join("pkg");
        let package = synthetic_package(&package_root, &[]);
        for game in [GameKind::Xc2, GameKind::Xc1, GameKind::Xcx] {
            let install = root.join(format!("install-{game}"));
            fs::create_dir_all(&install).unwrap();
            let engine = NativeWindowsSetup {
                runner: &crate::setup::native_link::SystemRunner,
                paths: WindowsSetupPaths::new(&install, &package_root),
                package: package.clone(),
                game,
                jobs: 1,
                jobs_reason: String::new(),
            };
            engine.write_nxrt_ini().unwrap();
            let text = fs::read_to_string(install.join("nxrt.ini")).unwrap();
            for absent in [
                "operation_mode = ",
                "resolution = ",
                "present_mode = ",
                "upscaler = ",
                "frame_gen = ",
                "render_quality = ",
                "lock_render_size = ",
                "fps = ",
            ] {
                assert!(
                    !text.contains(absent),
                    "{game}: unexpected {absent:?} in {text}"
                );
            }
            let ini = crate::config::writer::Ini::parse(&text);
            assert_eq!(
                ini.get("system", "language"),
                Some(game.profile().unburger.required_language.to_string()),
                "{game}: {text}"
            );
            assert_eq!(
                ini.get("mods", "order").as_deref(),
                Some("UNBURGER"),
                "{game}: {text}"
            );
            assert!(
                text.contains(&format!("exefs = {}", install.join("exefs").display())),
                "{game}: {text}"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn windows_stale_readiness_passes_force_prepare() {
        use crate::setup::archive_shaders::{stamp_for, write_stamp, ArchiveShaderTools};
        use std::cell::RefCell;

        struct CaptureRunner {
            calls: RefCell<Vec<AdapterCommand>>,
        }
        impl CommandRunner for CaptureRunner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                self.calls.borrow_mut().push(command.clone());
                if command.args.iter().any(|arg| arg == "--blocks") {
                    return Ok(CommandOutput {
                        status: 0,
                        stdout:
                            "{\"translated\":0,\"installed\":0,\"rejected\":0,\"event\":\"done\"}\n"
                                .into(),
                        stderr: String::new(),
                    });
                }
                if command.args.iter().any(|arg| arg == "--prepare-shaders") {
                    let cache = arg_after(&command.args, "--cache")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| command.cwd.join("shader_cache/spirv"));
                    fs::create_dir_all(&cache).unwrap();
                    fs::write(
                        cache.parent().unwrap().join("prepare.state"),
                        b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
                    )
                    .unwrap();
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        for game in [GameKind::Xc1, GameKind::Xc2, GameKind::Xc3, GameKind::Xcx] {
            let root = temp(&format!("stale-force-{}", game.label()));
            let package_root = root.join("pkg");
            let install = root.join("install");
            let package = synthetic_package(&package_root, &[]);
            fs::create_dir_all(install.join("romfs")).unwrap();
            if let Some(archive) = game.profile().romfs_archive {
                fs::write(install.join("romfs").join(archive), b"archive").unwrap();
            }
            fs::create_dir_all(install.join("exefs")).unwrap();
            for module in game.profile().modules {
                fs::write(install.join("exefs").join(module), b"NSO0").unwrap();
            }
            let exe = native_executable(&install, game);
            fs::write(&exe, b"\x7fELF\x02\x01\x01\x00old").unwrap();
            fs::create_dir_all(install.join("shader_cache")).unwrap();
            fs::write(
                install.join("shader_cache/prepare.state"),
                b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
            )
            .unwrap();
            fs::write(install.join("pipeline_cache.bin"), b"cache").unwrap();
            if game == GameKind::Xc1 {
                fs::write(
                    install.join("pipeline_keys.bin"),
                    b"NXPKEYS2\x00\x00\x00\x00\x00\x00\x00\x00record",
                )
                .unwrap();
            }
            let cache = install.join("shader_cache/spirv");
            fs::create_dir_all(&cache).unwrap();
            fs::write(cache.join("0000000000000001.spv"), b"spv").unwrap();
            fs::write(
                cache.join("results.tsv"),
                b"hash\tresources\n0000000000000001\t\n",
            )
            .unwrap();
            let harness = install.join("harness/spirv_harness.exe");
            fs::create_dir_all(harness.parent().unwrap()).unwrap();
            fs::write(&harness, b"\x7fELF\x02\x01\x01\x00harness").unwrap();
            let tools = ArchiveShaderTools {
                payload_root: install.join("app"),
                shader_dir: install.join("app/tools/shader/cache"),
            };
            let layout = shader_layout(&install, game).unwrap();
            let stamp = stamp_for(&tools, &layout, &harness);
            write_stamp(&install.join("build/shader-cache-stamp.json"), &stamp).unwrap();
            let prepare_layout = prepare_layout(&install, game);
            crate::setup::prepare_signature::write_signature_with_layout(
                game,
                &install,
                &exe,
                &prepare_layout,
            )
            .unwrap();
            fs::write(&exe, b"\x7fELF\x02\x01\x01\x00new").unwrap();
            assert!(matches!(
                crate::setup::prepare_signature::readiness_with_layout(
                    game,
                    &install,
                    &exe,
                    &prepare_layout
                ),
                crate::setup::prepare_signature::PrepareReadiness::Stale(_)
            ));

            let runner = CaptureRunner {
                calls: RefCell::new(Vec::new()),
            };
            let engine = NativeWindowsSetup {
                runner: &runner,
                paths: WindowsSetupPaths::new(&install, &package_root),
                package,
                game,
                jobs: 1,
                jobs_reason: String::new(),
            };
            let mut log = Vec::new();
            engine
                .run_shader_pipeline(
                    &install.join("app/tools/python/python.exe"),
                    &harness,
                    &tools,
                    &CancelToken::new(),
                    &mut log,
                )
                .unwrap_or_else(|error| panic!("{game}: {error}"));
            let calls = runner.calls.borrow();
            let prepare = calls
                .iter()
                .find(|call| call.args.iter().any(|arg| arg == "--prepare-shaders"))
                .unwrap_or_else(|| {
                    panic!(
                        "{game}: no prepare command\n{}",
                        String::from_utf8_lossy(&log)
                    )
                });
            assert!(
                prepare.args.iter().any(|arg| arg == "--force-prepare"),
                "{game}: stale readiness must pass --force-prepare: {:?}",
                prepare.args
            );
            let text = String::from_utf8_lossy(&log);
            assert!(
                text.contains("preparation inputs changed") && text.contains("forcing a rebuild"),
                "{game}: {text}"
            );
        }
    }
}
