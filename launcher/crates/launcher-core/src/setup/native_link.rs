// SPDX-License-Identifier: GPL-3.0-or-later
//! Internal native-hosted Zig link adapter.
//!
//! The upstream reference adds a `--linux-link` entry point to `xc2_setup.py`. It compiles
//! the already-lifted game code with a **native Linux ELF Zig**, still targeting
//! `x86_64-windows-gnu`, and links `xc2_boot.exe` without running `zig.exe` under Wine/Proton.
//!
//! This module is the Rust side of that contract:
//!
//! * [`prepare_adapter`] reads the installed upstream base, selects the adapter revision whose
//!   pinned base hash matches it, applies the stacked patches to a generated copy under
//!   `<install>/work/adapters/native-linux/<version>/`, and verifies every result hash. The
//!   v0.3.6 and v0.4.0 engines are both accepted so an existing install keeps working after a
//!   launcher update.
//! * [`probe_native_link`] decides whether the native link can run. Missing Zig, a non-ELF Zig,
//!   an incomplete lift or a broken manifest produce a concrete reason; there is no fallback to
//!   the Windows Zig compiler.
//! * [`NativeLinuxSetup`] exposes the adapter as the `NativeLinux` [`SetupEngine`]. The normal
//!   GUI path calls [`link_command`] internally; `--linux-link` is never a user-facing flag.
//! * [`run_native_link`] captures stdout/stderr into the caller's log, maps the adapter's
//!   progress lines onto a checklist and reports `idle`/`done`.
//! * [`LinkOutputPlan`] encodes the reference's atomic replace: a temporary
//!   `xc2_boot.native-tmp.exe` may only replace `xc2_boot.exe` after ABI validation.
//!
//! The adapter lives outside the replaceable upstream tree (`UpdateLayout::replaceable` excludes
//! `work/adapters/` because it is not under `upstream/`/`app/`), so an upstream update can be
//! diagnosed as [`AdapterError::AdapterIncompatible`] instead of silently overwriting it.

use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::platform::process::{
    ManagedChild, ProcessHost, ProcessSpec, StdioMode, SystemProcessHost,
};
use crate::setup::{
    ArtifactScope, CancelToken, SetupCapability, SetupEngine, SetupEngineId, SetupInvocation,
    SetupMode, SetupRequest, SetupStepSpec,
};
use crate::storage::StorageLayout;
use crate::updates::{AdapterPatchPin, AdapterPin};

/// Upstream release the adapter was first written against.
///
/// This is the legacy baseline, not the only accepted engine: [`SUPPORTED_ADAPTERS`] lists every
/// upstream base the launcher can patch, newest first. The active revision is chosen from the
/// installed engine's SHA-256, so a v0.3.6 install keeps its verified adapter and a v0.4.0
/// payload gets the rebased one.
pub const NATIVE_LINK_UPSTREAM_VERSION: &str = "0.3.6";

/// One upstream engine revision and the three stacked patches verified against it.
///
/// The link diff adds the native entry point (`--linux-link`). The Python-resolution patch makes
/// every upstream Python child use a native interpreter, and the native-host patch carries the
/// Linux host corrections: a symlink junction, no Windows tool execution, the explicit
/// shader-harness/Proton contract and the content-based native PCH cache. Every stage is verified
/// by hash, so a patch that no longer applies to its base fails before a process starts.
#[derive(Clone, Copy, Debug)]
pub struct NativeLinkAdapter {
    /// Upstream release this revision was verified against.
    pub upstream_version: &'static str,
    /// Adapter interface version recorded in the pin.
    pub adapter_version: u32,
    /// SHA-256 of the upstream `xc2_setup.py` the first patch applies to.
    pub base_sha256: &'static str,
    /// The embedded reference diff.
    pub link_diff: &'static str,
    /// SHA-256 of [`Self::link_diff`].
    pub link_diff_sha256: &'static str,
    /// SHA-256 of the working copy after the link diff only.
    pub link_result_sha256: &'static str,
    /// Second patch, stacked on [`Self::link_result_sha256`].
    pub python_patch: &'static str,
    /// SHA-256 of [`Self::python_patch`].
    pub python_patch_sha256: &'static str,
    /// SHA-256 of the working copy after the Python-resolution patch.
    pub python_result_sha256: &'static str,
    /// Third patch, stacked on [`Self::python_result_sha256`].
    pub host_patch: &'static str,
    /// SHA-256 of [`Self::host_patch`].
    pub host_patch_sha256: &'static str,
    /// SHA-256 of the fully patched working copy the launcher runs.
    pub result_sha256: &'static str,
}

/// The v0.4.0 engine and its rebased patches.
const ADAPTER_0_4_0: NativeLinkAdapter = NativeLinkAdapter {
    upstream_version: "0.4.0",
    adapter_version: 7,
    base_sha256: "2f48fd476588722e2480c592fb122db58bef61b1931cdb5703667579734689b3",
    link_diff: include_str!("../../assets/native-linux/0.4.0/linux-link.diff"),
    link_diff_sha256: "5f2b73fc0ed1544dce47c84a404b9fa1da7feb1bff551cac85c200f1054fa30e",
    link_result_sha256: "859b4eb28ee92d69c45b8af13679a811442ec8734653c984b122a41d96c130f7",
    python_patch: include_str!("../../assets/native-linux/0.4.0/python-resolve.patch"),
    python_patch_sha256: "249f8f8a8ea1749edcaa749c6acc103d4f16c0a5376e0f35e57015c58b875ba1",
    python_result_sha256: "ef78384267bb757d7575707208b96cc091985c2d54e192988497218675a5286b",
    host_patch: include_str!("../../assets/native-linux/0.4.0/native-host.patch"),
    host_patch_sha256: "7f82de5463a19c0c9fd36528a6880cf8fadd2f308f75734da00aa6612cf6f3ad",
    result_sha256: "47f83d185cdf9dd4c3f63291a26961fda2282eecd69531969618134911262f3b",
};

/// The v0.3.6 engine and the originally verified patches.
const ADAPTER_0_3_6: NativeLinkAdapter = NativeLinkAdapter {
    upstream_version: "0.3.6",
    adapter_version: 7,
    base_sha256: "4996010a062395c9ec16a8b6e580d38ded086a45b36304fbcf58201411c9a9d1",
    link_diff: include_str!("../../assets/native-linux/0.3.6/linux-link.diff"),
    link_diff_sha256: "9b21c2b4c365456d6b783ad39067f00bbd39ba6b687d124bab35ea83aa3ff871",
    link_result_sha256: "2650ebfa7558de1ff4dd1e4e03afbbda067e7902fa09351fde8fa46141d7dcdb",
    python_patch: include_str!("../../assets/native-linux/0.3.6/python-resolve.patch"),
    python_patch_sha256: "dad02a6766cbdde3d3980d03789b6618921445c3395d1ebbe3d35ee1c6c28663",
    python_result_sha256: "054f0ef1920b5dcade50cd72a36b67c33b1cb2fc23e033a7ca9e8a4f4cf750c3",
    host_patch: include_str!("../../assets/native-linux/0.3.6/native-host.patch"),
    host_patch_sha256: "a01b5bc0929cb99c0958789883398e77e201299cfc437c8105f19a351218500d",
    result_sha256: "c95c4b916a00ec9238d1977547d17b8633cf1929ead94b6002edf4907387cc1e",
};

/// Every upstream engine the launcher can patch, newest first.
///
/// The order is the fallback order for an unknown payload: the newest prepared adapter directory
/// wins when the base script cannot be read. [`prepare_adapter`] always selects by base hash, so a
/// known engine never depends on the directory that happens to exist.
pub const SUPPORTED_ADAPTERS: &[NativeLinkAdapter] = &[ADAPTER_0_4_0, ADAPTER_0_3_6];

/// Upstream release the launcher currently targets: the newest prepared adapter, and the version
/// About reports as the upstream component. The active adapter is still selected from the
/// installed engine's SHA-256, so an existing v0.3.6 install keeps working.
pub const CURRENT_NATIVE_LINK_UPSTREAM_VERSION: &str = ADAPTER_0_4_0.upstream_version;

/// Legacy alias: SHA-256 of the v0.3.6 upstream `xc2_setup.py`.
pub const BASE_SHA256: &str = ADAPTER_0_3_6.base_sha256;

/// Legacy alias: SHA-256 of the v0.3.6 link diff.
pub const DIFF_SHA256: &str = ADAPTER_0_3_6.link_diff_sha256;

/// Legacy alias: SHA-256 of the v0.3.6 working copy after the link patch only.
pub const LINK_RESULT_SHA256: &str = ADAPTER_0_3_6.link_result_sha256;

/// Legacy alias: SHA-256 of the v0.3.6 Python-resolution patch.
pub const PYTHON_PATCH_SHA256: &str = ADAPTER_0_3_6.python_patch_sha256;

/// Legacy alias: SHA-256 of the v0.3.6 working copy after the Python-resolution patch.
pub const PYTHON_RESULT_SHA256: &str = ADAPTER_0_3_6.python_result_sha256;

/// Legacy alias: the v0.3.6 native-host patch. See [`NativeLinkAdapter`] for the contract.
pub const HOST_PATCH: &str = ADAPTER_0_3_6.host_patch;

/// Legacy alias: SHA-256 of the v0.3.6 native-host patch.
pub const HOST_PATCH_SHA256: &str = ADAPTER_0_3_6.host_patch_sha256;

/// Legacy alias: SHA-256 of the fully patched v0.3.6 working copy.
pub const RESULT_SHA256: &str = ADAPTER_0_3_6.result_sha256;

/// Adapter directory name below `<install>/work/adapters`.
pub const ADAPTER_DIR: &str = "native-linux";

/// Legacy alias: the embedded v0.3.6 reference diff. The upstream script itself is not copied
/// into the launcher; it is read from the installed payload and patched in memory.
pub const EMBEDDED_DIFF: &str = ADAPTER_0_3_6.link_diff;

/// Legacy alias: the v0.3.6 Python-resolution patch.
pub const PYTHON_PATCH: &str = ADAPTER_0_3_6.python_patch;

/// Modules the reference requires before it will link (`MODULES` in `xc2_setup.py`).
pub const EXPECTED_MODULES: &[&str] = &[
    "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
];

/// The single pipeline step this adapter implements. The surrounding ingest/lift/shaders/done
/// steps stay with the normal setup engine.
pub const NATIVE_LINK_STEP: SetupStepSpec = SetupStepSpec {
    id: "link",
    title: "Link the game with native Linux Zig",
    requires: &["lift"],
    scope: ArtifactScope::PlatformArtifacts,
};

pub const NATIVE_LINK_STEPS: &[SetupStepSpec] = &[NATIVE_LINK_STEP];

/// Errors that must stay visible to the GUI. `AdapterIncompatible` is deliberately its own
/// variant: an upstream update must be a rebase warning, not a silent rewrite or fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdapterError {
    AdapterIncompatible { expected: String, actual: String },
    Diff(String),
    AbiMismatch(String),
    Unavailable(String),
    Process(String),
    Io(String),
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdapterError::AdapterIncompatible { expected, actual } => write!(
                f,
                "native-link adapter is incompatible: expected SHA-256 {expected}, found {actual}"
            ),
            AdapterError::Diff(s) => write!(f, "native-link patch could not be applied: {s}"),
            AdapterError::AbiMismatch(s) => {
                write!(f, "native-link output failed ABI validation: {s}")
            }
            AdapterError::Unavailable(s) => write!(f, "native-link adapter cannot run: {s}"),
            AdapterError::Process(s) => write!(f, "native-link adapter failed: {s}"),
            AdapterError::Io(s) => write!(f, "native-link adapter I/O error: {s}"),
        }
    }
}

impl std::error::Error for AdapterError {}

fn io_error(context: &str, error: impl fmt::Display) -> AdapterError {
    AdapterError::Io(format!("{context}: {error}"))
}

/// SHA-256 as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// The newest adapter pin used by diagnostics and the About page.
///
/// Use [`native_link_pins`] when deciding whether an installed engine is supported: the check
/// must accept either pinned base, not only the newest one.
pub fn native_link_pin() -> AdapterPin {
    native_link_pin_for(&SUPPORTED_ADAPTERS[0])
}

/// Every supported adapter pin, newest first.
pub fn native_link_pins() -> Vec<AdapterPin> {
    SUPPORTED_ADAPTERS.iter().map(native_link_pin_for).collect()
}

fn native_link_pin_for(adapter: &NativeLinkAdapter) -> AdapterPin {
    AdapterPin {
        name: "native-linux-setup".into(),
        upstream_version: adapter.upstream_version.into(),
        adapter_version: adapter.adapter_version,
        entry: PathBuf::from(ADAPTER_DIR)
            .join(adapter.upstream_version)
            .join("xc2_setup.py"),
        base_sha256: Some(adapter.base_sha256.into()),
        diff_sha256: Some(adapter.link_diff_sha256.into()),
        result_sha256: Some(adapter.link_result_sha256.into()),
        python_patch: Some(AdapterPatchPin {
            diff: PathBuf::from("python-resolve.patch"),
            base_sha256: Some(adapter.link_result_sha256.into()),
            diff_sha256: Some(adapter.python_patch_sha256.into()),
            result_sha256: Some(adapter.python_result_sha256.into()),
        }),
        host_patch: Some(AdapterPatchPin {
            diff: PathBuf::from("native-host.patch"),
            base_sha256: Some(adapter.python_result_sha256.into()),
            diff_sha256: Some(adapter.host_patch_sha256.into()),
            result_sha256: Some(adapter.result_sha256.into()),
        }),
    }
}

/// The adapter revision whose pinned base hash matches `base_sha256`.
pub fn adapter_for_base(base_sha256: &str) -> Option<&'static NativeLinkAdapter> {
    SUPPORTED_ADAPTERS
        .iter()
        .find(|adapter| adapter.base_sha256.eq_ignore_ascii_case(base_sha256))
}

/// The supported adapter revision for an upstream version string.
pub fn adapter_for_version(upstream_version: &str) -> Option<&'static NativeLinkAdapter> {
    SUPPORTED_ADAPTERS
        .iter()
        .find(|adapter| adapter.upstream_version == upstream_version)
}

/// `<install>/work/adapters/native-linux/<version>/xc2_setup.py`.
pub fn adapter_work_path_for_version(install_root: &Path, upstream_version: &str) -> PathBuf {
    install_root
        .join("work")
        .join("adapters")
        .join(ADAPTER_DIR)
        .join(upstream_version)
        .join("xc2_setup.py")
}

/// The prepared working copy for the install.
///
/// An existing prepared copy wins over an absent one; the newest supported revision is the
/// fallback before the first prepare. Callers that know the payload should use
/// [`prepared_adapter_path`], which selects by the installed engine's hash instead.
pub fn adapter_work_path(install_root: &Path) -> PathBuf {
    for adapter in SUPPORTED_ADAPTERS {
        let path = adapter_work_path_for_version(install_root, adapter.upstream_version);
        if path.is_file() {
            return path;
        }
    }
    adapter_work_path_for_version(install_root, SUPPORTED_ADAPTERS[0].upstream_version)
}

/// The prepared working copy that corresponds to the installed package engine.
///
/// The base script is read and hashed, then the matching adapter revision is selected. When the
/// engine is unreadable or unrecognised, the existing/newest prepared copy is returned so the
/// failure stays with [`prepare_adapter`] (which reports the incompatible base and writes
/// nothing).
pub fn prepared_adapter_path(payload_root: &Path, install_root: &Path) -> PathBuf {
    let base = base_script_path(payload_root, SetupMode::Package);
    if let Ok(bytes) = fs::read(&base) {
        if let Some(adapter) = adapter_for_base(&sha256_hex(&bytes)) {
            return adapter_work_path_for_version(install_root, adapter.upstream_version);
        }
    }
    adapter_work_path(install_root)
}

/// Where the unmodified upstream engine lives for a package or checkout payload.
pub fn base_script_path(payload_root: &Path, mode: SetupMode) -> PathBuf {
    match mode {
        SetupMode::Package => payload_root.join("engine").join("xc2_setup.py"),
        SetupMode::Checkout => payload_root
            .join("tools")
            .join("setup")
            .join("xc2_setup.py"),
    }
}

fn supported_bases() -> String {
    SUPPORTED_ADAPTERS
        .iter()
        .map(|adapter| format!("v{} {}", adapter.upstream_version, adapter.base_sha256))
        .collect::<Vec<_>>()
        .join(", ")
}

fn verify_sha256(bytes: &[u8], expected: &str, what: &str) -> Result<(), AdapterError> {
    let actual = sha256_hex(bytes);
    if actual != expected {
        return Err(AdapterError::AdapterIncompatible {
            expected: format!("{what} {expected}"),
            actual,
        });
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedAdapter {
    pub working_copy: PathBuf,
    pub pin: AdapterPin,
}

/// Read the installed upstream engine, select the adapter revision whose pinned base hash matches,
/// apply the stacked patches and write the copy into `<install>/work/adapters/<version>/`. Nothing
/// is written until the base and every patch result match their pinned hashes, so a changed or
/// unknown upstream file fails closed.
pub fn prepare_adapter(
    base_script: &Path,
    install_root: &Path,
) -> Result<PreparedAdapter, AdapterError> {
    let base = fs::read(base_script)
        .map_err(|e| io_error(&format!("could not read {}", base_script.display()), e))?;
    let base_hash = sha256_hex(&base);
    let adapter =
        adapter_for_base(&base_hash).ok_or_else(|| AdapterError::AdapterIncompatible {
            expected: format!("a supported upstream base ({})", supported_bases()),
            actual: base_hash,
        })?;

    let diff_bytes = adapter.link_diff.as_bytes();
    verify_sha256(diff_bytes, adapter.link_diff_sha256, "embedded link diff")?;

    let base_text = String::from_utf8(base)
        .map_err(|e| AdapterError::Diff(format!("upstream engine is not UTF-8: {e}")))?;
    let linked = apply_unified_diff(&base_text, adapter.link_diff)?;
    // The second patch is stacked on the link result, so a mismatch here means the link patch
    // itself produced something unexpected, before the Python patch is even considered.
    verify_sha256(
        linked.as_bytes(),
        adapter.link_result_sha256,
        "link-patched working copy",
    )?;

    let python_patch = adapter.python_patch.as_bytes();
    verify_sha256(
        python_patch,
        adapter.python_patch_sha256,
        "embedded python patch",
    )?;
    let patched = apply_unified_diff(&linked, adapter.python_patch)?;
    verify_sha256(
        patched.as_bytes(),
        adapter.python_result_sha256,
        "python-resolved working copy",
    )?;

    let host_patch = adapter.host_patch.as_bytes();
    verify_sha256(
        host_patch,
        adapter.host_patch_sha256,
        "embedded native-host patch",
    )?;
    let final_script = apply_unified_diff(&patched, adapter.host_patch)?;
    verify_sha256(
        final_script.as_bytes(),
        adapter.result_sha256,
        "fully patched working copy",
    )?;

    let working_copy = adapter_work_path_for_version(install_root, adapter.upstream_version);
    if let Some(parent) = working_copy.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| io_error(&format!("could not create {}", parent.display()), e))?;
    }
    let temp = working_copy.with_file_name("xc2_setup.py.tmp");
    fs::write(&temp, final_script.as_bytes())
        .map_err(|e| io_error(&format!("could not write {}", temp.display()), e))?;
    fs::rename(&temp, &working_copy)
        .map_err(|e| io_error(&format!("could not install {}", working_copy.display()), e))?;

    Ok(PreparedAdapter {
        working_copy,
        pin: native_link_pin_for(adapter),
    })
}

/// Minimal unified-diff applier for the adapter patch format. It is deliberately strict: every
/// context and removal line must match the base exactly, otherwise the result would be a silent
/// corruption. Only line hunks are supported, which is all the adapter patch and the tests use.
pub fn apply_unified_diff(base: &str, diff: &str) -> Result<String, AdapterError> {
    let base_lines: Vec<&str> = base.split_inclusive('\n').collect();
    let mut cursor = 0usize;
    let mut out = String::with_capacity(base.len());
    let mut diff_lines = diff.split_inclusive('\n').peekable();
    let mut saw_hunk = false;

    while let Some(line) = diff_lines.next() {
        if line.starts_with("@@") {
            saw_hunk = true;
            let (old_start, old_len, _new_start, _new_len) = parse_hunk_header(line)?;
            let target = old_start.saturating_sub(1);
            if target < cursor || target > base_lines.len() {
                return Err(AdapterError::Diff(format!(
                    "hunk starts at old line {old_start}, outside the base file"
                )));
            }
            while cursor < target {
                out.push_str(base_lines[cursor]);
                cursor += 1;
            }

            let mut consumed = 0usize;
            let mut emitted = 0usize;
            while let Some(next) = diff_lines.peek() {
                if next.starts_with("@@") || next.starts_with("--- ") || next.starts_with("+++ ") {
                    break;
                }
                let next = diff_lines.next().expect("peeked line exists");
                let (prefix, content) = split_diff_line(next)?;
                match prefix {
                    ' ' => {
                        require_line(&base_lines, cursor, content)?;
                        out.push_str(content);
                        cursor += 1;
                        consumed += 1;
                        emitted += 1;
                    }
                    '-' => {
                        require_line(&base_lines, cursor, content)?;
                        cursor += 1;
                        consumed += 1;
                    }
                    '+' => {
                        out.push_str(content);
                        emitted += 1;
                    }
                    '\\' => {}
                    other => {
                        return Err(AdapterError::Diff(format!(
                            "unexpected diff line prefix {other:?}"
                        )))
                    }
                }
            }
            if consumed != old_len {
                return Err(AdapterError::Diff(format!(
                    "hunk consumed {consumed} old lines, header says {old_len}"
                )));
            }
            if emitted != _new_len {
                return Err(AdapterError::Diff(format!(
                    "hunk emitted {emitted} new lines, header says {_new_len}"
                )));
            }
        }
    }

    if !saw_hunk {
        return Err(AdapterError::Diff("diff contains no hunks".into()));
    }
    while cursor < base_lines.len() {
        out.push_str(base_lines[cursor]);
        cursor += 1;
    }
    Ok(out)
}

fn split_diff_line(line: &str) -> Result<(char, &str), AdapterError> {
    let mut chars = line.chars();
    match chars.next() {
        Some(prefix @ (' ' | '+' | '-' | '\\')) => Ok((prefix, chars.as_str())),
        _ => Err(AdapterError::Diff(format!(
            "diff line has no valid prefix: {line:?}"
        ))),
    }
}

fn require_line(base: &[&str], cursor: usize, expected: &str) -> Result<(), AdapterError> {
    match base.get(cursor) {
        Some(actual) if *actual == expected => Ok(()),
        Some(actual) => Err(AdapterError::Diff(format!(
            "context mismatch at old line {}: expected {:?}, found {:?}",
            cursor + 1,
            expected,
            actual
        ))),
        None => Err(AdapterError::Diff(format!(
            "diff refers to old line {} beyond the end of the base file",
            cursor + 1
        ))),
    }
}

fn parse_hunk_header(line: &str) -> Result<(usize, usize, usize, usize), AdapterError> {
    let head = line
        .strip_prefix("@@ -")
        .ok_or_else(|| AdapterError::Diff(format!("invalid hunk header: {line:?}")))?;
    let (old_part, rest) = head
        .split_once(" +")
        .ok_or_else(|| AdapterError::Diff(format!("invalid hunk header: {line:?}")))?;
    let rest = rest
        .strip_suffix(" @@\n")
        .or_else(|| rest.strip_suffix(" @@"))
        .ok_or_else(|| AdapterError::Diff(format!("invalid hunk header: {line:?}")))?;

    let parse_range = |part: &str| -> Result<(usize, usize), AdapterError> {
        let (start, len) = match part.split_once(',') {
            Some((start, len)) => (start, len),
            None => (part, "1"),
        };
        let start = start
            .parse()
            .map_err(|_| AdapterError::Diff(format!("invalid hunk range: {part:?}")))?;
        let len = len
            .parse()
            .map_err(|_| AdapterError::Diff(format!("invalid hunk range: {part:?}")))?;
        Ok((start, len))
    };
    let (old_start, old_len) = parse_range(old_part)?;
    let (new_start, new_len) = parse_range(rest)?;
    Ok((old_start, old_len, new_start, new_len))
}

/// Why the native link is unavailable. Each variant maps to a user-visible explanation; none of
/// them means "fall back to the Windows compiler".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeLinkReason {
    UnsupportedHost,
    MissingZig,
    NotElf,
    IncompleteLift,
    ManifestMismatch,
}

impl NativeLinkReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            NativeLinkReason::UnsupportedHost => "UnsupportedHost",
            NativeLinkReason::MissingZig => "MissingZig",
            NativeLinkReason::NotElf => "NotElf",
            NativeLinkReason::IncompleteLift => "IncompleteLift",
            NativeLinkReason::ManifestMismatch => "ManifestMismatch",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeLinkCapability {
    pub available: bool,
    pub reason: Option<NativeLinkReason>,
    pub detail: String,
    pub zig: Option<PathBuf>,
}

impl NativeLinkCapability {
    fn unavailable(reason: NativeLinkReason, detail: impl Into<String>) -> Self {
        Self {
            available: false,
            reason: Some(reason),
            detail: detail.into(),
            zig: None,
        }
    }

    fn available(zig: PathBuf) -> Self {
        Self {
            available: true,
            reason: None,
            detail: format!(
                "native Linux Zig and a completed lift were found ({})",
                zig.display()
            ),
            zig: Some(zig),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NativeLinkProbe<'a> {
    pub host_is_linux: bool,
    /// Explicit Zig path. `None` with `search_path` uses `PATH`.
    pub zig: Option<&'a Path>,
    pub search_path: bool,
    pub install_root: &'a Path,
}

/// Probe the real prerequisites. Order matters for the reason the user sees: host, compiler,
/// lift, manifest.
pub fn probe_native_link(probe: &NativeLinkProbe<'_>) -> NativeLinkCapability {
    if !probe.host_is_linux {
        return NativeLinkCapability::unavailable(
            NativeLinkReason::UnsupportedHost,
            "the native-link adapter only runs on a Linux host; no Windows-Zig-under-Proton fallback is attempted",
        );
    }

    let zig = match probe.zig {
        Some(path) => path.to_path_buf(),
        None if probe.search_path => match find_zig_on_path() {
            Some(path) => path,
            None => {
                return NativeLinkCapability::unavailable(
                    NativeLinkReason::MissingZig,
                    "no native Linux Zig found on PATH; install Zig or configure its path. Windows zig.exe under Wine/Proton is not a fallback",
                )
            }
        },
        None => {
            return NativeLinkCapability::unavailable(
                NativeLinkReason::MissingZig,
                "no native Linux Zig was configured; Windows zig.exe under Wine/Proton is not a fallback",
            )
        }
    };

    if !zig.is_file() {
        return NativeLinkCapability::unavailable(
            NativeLinkReason::MissingZig,
            format!(
                "configured native Zig does not exist: {}; a Windows zig.exe under Wine/Proton is not a fallback",
                zig.display()
            ),
        );
    }
    if !is_elf(&zig) {
        return NativeLinkCapability::unavailable(
            NativeLinkReason::NotElf,
            format!(
                "{} is not a native Linux ELF executable (magic 0x7fELF); a Windows zig.exe is rejected",
                zig.display()
            ),
        );
    }

    if let Some(module) = missing_lift_module(probe.install_root) {
        return NativeLinkCapability::unavailable(
            NativeLinkReason::IncompleteLift,
            format!(
                "the lift stage is incomplete: build/lift/{module}/module_{module}.cpp is missing; finish Setup's lift step first"
            ),
        );
    }

    if let Err(error) = manifest_has_lift(probe.install_root) {
        return NativeLinkCapability::unavailable(NativeLinkReason::ManifestMismatch, error);
    }

    NativeLinkCapability::available(zig)
}

fn find_zig_on_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("zig");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// True only for a native Linux ELF. A PE/Windows `zig.exe` starts with `MZ` and is rejected.
pub fn is_elf(path: &Path) -> bool {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).is_ok() && &magic == b"\x7fELF"
}

fn missing_lift_module(install_root: &Path) -> Option<&'static str> {
    let lift = install_root.join("build").join("lift");
    EXPECTED_MODULES.iter().copied().find(|module| {
        !lift
            .join(module)
            .join(format!("module_{module}.cpp"))
            .is_file()
    })
}

fn manifest_has_lift(install_root: &Path) -> Result<(), String> {
    let path = install_root.join("build").join("install-manifest.json");
    let bytes = fs::read(&path).map_err(|e| {
        format!(
            "{} is missing or unreadable ({e}); a completed lift manifest is required",
            path.display()
        )
    })?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} is not valid JSON ({e})", path.display()))?;
    match value.get("lift") {
        Some(serde_json::Value::Object(map)) if !map.is_empty() => Ok(()),
        _ => Err(format!(
            "{} has no non-empty `lift` entry; run the lift step before linking",
            path.display()
        )),
    }
}

/// Native-hosted link engine. It deliberately implements only the `link` step; ingest, lift,
/// shaders and done remain owned by the normal package engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeLinuxSetup {
    pub zig: Option<PathBuf>,
    pub host_is_linux: bool,
    pub search_path: bool,
}

impl NativeLinuxSetup {
    pub fn detected() -> Self {
        Self {
            zig: None,
            host_is_linux: cfg!(target_os = "linux"),
            search_path: true,
        }
    }

    pub fn with_zig(zig: impl Into<PathBuf>) -> Self {
        Self {
            zig: Some(zig.into()),
            host_is_linux: cfg!(target_os = "linux"),
            search_path: false,
        }
    }

    fn resolved_zig(&self) -> Option<PathBuf> {
        if let Some(zig) = &self.zig {
            return Some(zig.clone());
        }
        if self.search_path {
            return find_zig_on_path();
        }
        None
    }

    pub fn probe(&self, install_root: &Path) -> NativeLinkCapability {
        probe_native_link(&NativeLinkProbe {
            host_is_linux: self.host_is_linux,
            zig: self.zig.as_deref(),
            search_path: self.search_path,
            install_root,
        })
    }
}

impl Default for NativeLinuxSetup {
    fn default() -> Self {
        Self::detected()
    }
}

impl SetupEngine for NativeLinuxSetup {
    fn id(&self) -> SetupEngineId {
        SetupEngineId::NativeLinux
    }

    fn mode(&self) -> SetupMode {
        SetupMode::Package
    }

    fn steps(&self) -> &'static [SetupStepSpec] {
        NATIVE_LINK_STEPS
    }

    fn capability(&self, layout: &StorageLayout) -> SetupCapability {
        let capability = self.probe(&layout.shared.root);
        if capability.available {
            SetupCapability::available(SetupMode::Package)
        } else {
            SetupCapability::unavailable(capability.detail)
        }
    }

    fn invocation(&self, request: &SetupRequest) -> Result<SetupInvocation, String> {
        let command = link_command(self, request)?;
        Ok(SetupInvocation {
            program: command.program,
            args: command.args,
            cwd: command.cwd,
            env: command.env,
        })
    }
}

/// A process invocation for one adapter run. Kept separate from [`SetupInvocation`] so the
/// orchestrator can be tested with a fake runner without touching the setup trait.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Explicit child environment. The orchestrator exports `XC2_PYTHON` here so the upstream
    /// engine and every Python child it spawns select the managed native venv.
    pub env: Vec<(String, String)>,
}

impl AdapterCommand {
    /// Human-readable command line for the setup log. Arguments are quoted only for display.
    pub fn display_line(&self) -> String {
        let mut out = String::new();
        for (key, value) in &self.env {
            out.push_str(key);
            out.push('=');
            out.push_str(value);
            out.push(' ');
        }
        out.push_str(&self.program.display().to_string());
        for arg in &self.args {
            out.push(' ');
            if arg.contains(char::is_whitespace) {
                out.push('"');
                out.push_str(arg);
                out.push('"');
            } else {
                out.push_str(arg);
            }
        }
        out
    }

    /// Apply the explicit environment to a `std::process::Command`.
    pub fn apply_env(&self, command: &mut Command) {
        for (key, value) in &self.env {
            command.env(key, value);
        }
    }
}

/// Build the internal invocation. `--linux-link` is added here, never requested from the user.
pub fn link_command(
    engine: &NativeLinuxSetup,
    request: &SetupRequest,
) -> Result<AdapterCommand, String> {
    let zig = engine.resolved_zig().ok_or_else(|| {
        "no native Linux Zig is available; refusing to fall back to Windows Zig under Proton"
            .to_string()
    })?;
    let script = prepared_adapter_path(&request.payload_root, &request.install_root);
    let jobs = request.jobs.max(1);
    let args = vec![
        "-u".to_string(),
        script.to_string_lossy().into_owned(),
        "--linux-link".to_string(),
        "--install".to_string(),
        request.install_root.to_string_lossy().into_owned(),
        "--jobs".to_string(),
        jobs.to_string(),
        "--zig".to_string(),
        zig.to_string_lossy().into_owned(),
    ];
    Ok(AdapterCommand {
        program: request.python.clone(),
        args,
        cwd: request.install_root.clone(),
        env: vec![
            (
                "XC2_PYTHON".into(),
                request.python.to_string_lossy().into_owned(),
            ),
            ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
        ],
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Why a bounded run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundedStop {
    /// The child exited on its own.
    Completed,
    /// The caller's settle predicate asked to stop; the process group was killed.
    Settled,
    /// The wall-clock bound elapsed; the process group was killed.
    TimedOut,
}

/// A bounded run's captured output and the reason it ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedRun {
    pub output: CommandOutput,
    pub stop: BoundedStop,
}

/// Why a parallel batch stopped before every command completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchFailure {
    /// Zero-based command index that failed, when one command failed.
    pub index: Option<usize>,
    /// The failing command's status and captured output, or the interruption reason.
    pub message: String,
    /// True when cancellation stopped the batch.
    pub interrupted: bool,
    /// Exit status when a command exited non-zero; `None` for spawn, wait or interruption errors.
    pub status: Option<i32>,
    /// Last lines of the failing command's stderr, when it produced any.
    pub stderr_tail: Option<String>,
}

impl fmt::Display for BatchFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.index {
            Some(index) => write!(f, "command {index}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Last lines of a failed command's output, matching the single-command error shape.
fn failure_detail(output: &CommandOutput) -> String {
    let detail = if output.stderr.trim().is_empty() {
        output.stdout.trim()
    } else {
        output.stderr.trim()
    };
    if detail.is_empty() {
        "no output".into()
    } else {
        detail
            .lines()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn stderr_tail(output: &CommandOutput) -> Option<String> {
    let tail = output
        .stderr
        .lines()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    if tail.trim().is_empty() {
        return None;
    }
    let limit = 16 * 1024;
    if tail.len() <= limit {
        return Some(tail);
    }
    Some(String::from_utf8_lossy(&tail.as_bytes()[tail.len() - limit..]).into_owned())
}

fn batch_output_failure(command: &AdapterCommand, output: &CommandOutput) -> BatchFailure {
    BatchFailure {
        index: None,
        message: format!(
            "{} exited with status {}; {}",
            command.program.display(),
            output.status,
            failure_detail(output)
        ),
        interrupted: false,
        status: Some(output.status),
        stderr_tail: stderr_tail(output),
    }
}

/// Process boundary. Tests inject a fake; production uses [`SystemRunner`].
pub trait CommandRunner {
    fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String>;

    /// Run with cancellation and append both streams to `log`.
    ///
    /// The default implementation keeps the simple capture path (used by fakes and by callers
    /// that do not own a log) and checks the token before and after the process. [`SystemRunner`]
    /// overrides it to stream lines, kill the child's process group on cancellation and never
    /// deadlock on a full pipe.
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
        if !output.stdout.is_empty() {
            let _ = log.write_all(output.stdout.as_bytes());
            if !output.stdout.ends_with('\n') {
                let _ = writeln!(log);
            }
        }
        if !output.stderr.is_empty() {
            let _ = writeln!(log, "[stderr]");
            let _ = log.write_all(output.stderr.as_bytes());
            if !output.stderr.ends_with('\n') {
                let _ = writeln!(log);
            }
        }
        if cancel.is_cancelled() {
            return Err("interrupted after the process exited".into());
        }
        Ok(output)
    }

    /// Run a command that may not terminate on its own (the native headless prefill).
    ///
    /// `stop` is polled while the child runs and `timeout` bounds the whole call. The default
    /// implementation is for fakes: it runs to completion and reports [`BoundedStop::Completed`].
    /// [`SystemRunner`] enforces both bounds and kills the process group.
    fn run_bounded(
        &self,
        command: &AdapterCommand,
        cancel: &CancelToken,
        _timeout: Duration,
        _stop: &mut dyn FnMut() -> bool,
        log: &mut dyn Write,
    ) -> Result<BoundedRun, String> {
        let output = self.run_cancellable(command, cancel, log)?;
        Ok(BoundedRun {
            output,
            stop: BoundedStop::Completed,
        })
    }

    /// Run independent commands with at most `jobs` concurrent children.
    ///
    /// `on_progress` receives the zero-based command index, the completed count and the total
    /// after each successful command. The default implementation is sequential through
    /// [`Self::run_cancellable`], so fake and test runners keep their existing behavior.
    /// [`SystemRunner`] overrides it with bounded concurrent children through the shared process
    /// seam. A non-zero exit or a spawn error stops new work, terminates and reaps active
    /// children, and reports the failing command index.
    fn run_batch(
        &self,
        commands: &[AdapterCommand],
        _jobs: u32,
        cancel: &CancelToken,
        log: &mut dyn Write,
        on_progress: &mut dyn FnMut(usize, usize, usize),
    ) -> Result<Vec<CommandOutput>, BatchFailure> {
        let total = commands.len();
        let mut outputs = Vec::with_capacity(total);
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
            let output = self
                .run_cancellable(command, cancel, log)
                .map_err(|message| BatchFailure {
                    index: Some(index),
                    interrupted: cancel.is_cancelled() || message.contains("interrupted"),
                    message,
                    status: None,
                    stderr_tail: None,
                })?;
            if output.status != 0 {
                let mut failure = batch_output_failure(command, &output);
                failure.index = Some(index);
                return Err(failure);
            }
            outputs.push(output);
            on_progress(index, index + 1, total);
        }
        Ok(outputs)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRunner;

impl SystemRunner {
    /// Start the child through the platform process helper.
    ///
    /// On Windows it creates a Job Object with `KILL_ON_JOB_CLOSE` and starts the process
    /// suspended before assigning it, so the Python → Zig/harness tree is owned by the launcher.
    /// On Linux it puts the child in its own process group. Either way Pause and Cancel kill the
    /// whole tree instead of only the direct interpreter.
    fn spawn_in_group(command: &AdapterCommand) -> Result<ManagedChild, String> {
        let mut spec = ProcessSpec::new(
            command.program.clone().into_os_string(),
            command.cwd.clone(),
        );
        for argument in &command.args {
            spec = spec.arg(argument);
        }
        for (key, value) in &command.env {
            spec = spec.env(key, value);
        }
        spec.stdin = StdioMode::Null;
        spec.stdout = StdioMode::Piped;
        spec.stderr = StdioMode::Piped;
        SystemProcessHost
            .spawn(&spec)
            .map_err(|error| format!("could not start {}: {error}", command.program.display()))
    }

    /// The exit code after the process tree was stopped and reaped.
    fn reaped_code(child: &mut ManagedChild) -> i32 {
        child
            .try_wait()
            .ok()
            .flatten()
            .and_then(|status| status.code)
            .unwrap_or(-1)
    }

    /// Shared streaming loop. `deadline`/`stop` bound a run that may never exit on its own; both
    /// are optional so `run_cancellable` can run with cancellation alone.
    fn run_inner(
        command: &AdapterCommand,
        cancel: &CancelToken,
        deadline: Option<Instant>,
        stop: &mut dyn FnMut() -> bool,
        log: &mut dyn Write,
    ) -> Result<BoundedRun, String> {
        if cancel.is_cancelled() {
            return Err("interrupted before start".into());
        }
        let mut child = Self::spawn_in_group(command)?;
        let stdout = child.take_stdout().expect("stdout is piped");
        let stderr = child.take_stderr().expect("stderr is piped");

        #[derive(Clone, Copy)]
        enum Stream {
            Out,
            Err,
        }
        let (tx, rx) = mpsc::channel::<(Stream, String)>();
        let reader =
            |reader: Box<dyn Read + Send>, kind: Stream, tx: mpsc::Sender<(Stream, String)>| {
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(reader);
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line) {
                            Ok(0) => break,
                            Ok(_) => {
                                let text = String::from_utf8_lossy(&line)
                                    .trim_end_matches(&['\r', '\n'][..])
                                    .to_string();
                                if tx.send((kind, text)).is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
        let out_handle = reader(Box::new(stdout), Stream::Out, tx.clone());
        let err_handle = reader(Box::new(stderr), Stream::Err, tx);

        let mut captured_out = String::new();
        let mut captured_err = String::new();
        let (status, reason) = loop {
            if cancel.is_cancelled() {
                let _ = child.terminate_tree(Duration::from_secs(2));
                drop(rx);
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err("interrupted while the process was running".into());
            }
            match rx.recv_timeout(Duration::from_millis(75)) {
                Ok((Stream::Out, line)) => {
                    let _ = writeln!(log, "{line}");
                    captured_out.push_str(&line);
                    captured_out.push('\n');
                }
                Ok((Stream::Err, line)) => {
                    let _ = writeln!(log, "[stderr] {line}");
                    captured_err.push_str(&line);
                    captured_err.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
            if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
                break (status.code.unwrap_or(-1), BoundedStop::Completed);
            }
            if stop() {
                let _ = child.terminate_tree(Duration::from_secs(2));
                break (Self::reaped_code(&mut child), BoundedStop::Settled);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                let _ = child.terminate_tree(Duration::from_secs(2));
                break (Self::reaped_code(&mut child), BoundedStop::TimedOut);
            }
        };
        // Drain lines the reader threads sent between the last try_wait and process exit.
        while let Ok((kind, line)) = rx.recv_timeout(Duration::from_millis(20)) {
            match kind {
                Stream::Out => {
                    let _ = writeln!(log, "{line}");
                    captured_out.push_str(&line);
                    captured_out.push('\n');
                }
                Stream::Err => {
                    let _ = writeln!(log, "[stderr] {line}");
                    captured_err.push_str(&line);
                    captured_err.push('\n');
                }
            }
        }
        let _ = out_handle.join();
        let _ = err_handle.join();
        Ok(BoundedRun {
            output: CommandOutput {
                status,
                stdout: captured_out,
                stderr: captured_err,
            },
            stop: reason,
        })
    }
}

struct BatchChild {
    index: usize,
    child: ManagedChild,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    out_reader: Option<JoinHandle<()>>,
    err_reader: Option<JoinHandle<()>>,
}

impl BatchChild {
    fn spawn(index: usize, command: &AdapterCommand) -> Result<Self, String> {
        let mut child = SystemRunner::spawn_in_group(command)?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| format!("{} has no stdout pipe", command.program.display()))?;
        let stderr = child
            .take_stderr()
            .ok_or_else(|| format!("{} has no stderr pipe", command.program.display()))?;
        let out_buffer = Arc::new(Mutex::new(Vec::new()));
        let err_buffer = Arc::new(Mutex::new(Vec::new()));
        let out_reader = spawn_batch_reader(stdout, Arc::clone(&out_buffer));
        let err_reader = spawn_batch_reader(stderr, Arc::clone(&err_buffer));
        Ok(Self {
            index,
            child,
            stdout: out_buffer,
            stderr: err_buffer,
            out_reader: Some(out_reader),
            err_reader: Some(err_reader),
        })
    }

    fn join_readers(&mut self) {
        if let Some(handle) = self.out_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.err_reader.take() {
            let _ = handle.join();
        }
    }

    fn finish(mut self, status: i32) -> CommandOutput {
        self.join_readers();
        let stdout = take_buffer(&self.stdout);
        let stderr = take_buffer(&self.stderr);
        CommandOutput {
            status,
            stdout,
            stderr,
        }
    }

    fn terminate_and_reap(&mut self) {
        let _ = self.child.terminate_tree(Duration::from_secs(2));
        self.join_readers();
    }
}

fn spawn_batch_reader(
    mut reader: Box<dyn Read + Send>,
    buffer: Arc<Mutex<Vec<u8>>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0_u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    if let Ok(mut bytes) = buffer.lock() {
                        bytes.extend_from_slice(&chunk[..read]);
                    }
                }
                Err(_) => break,
            }
        }
    })
}

fn take_buffer(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = buffer
        .lock()
        .map(|mut bytes| std::mem::take(&mut *bytes))
        .unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn write_batch_log(log: &mut dyn Write, command: &AdapterCommand, output: &CommandOutput) {
    let _ = writeln!(log, "$ {}", command.display_line());
    if !output.stdout.is_empty() {
        let _ = log.write_all(output.stdout.as_bytes());
        if !output.stdout.ends_with('\n') {
            let _ = writeln!(log);
        }
    }
    if !output.stderr.is_empty() {
        let _ = writeln!(log, "[stderr]");
        let _ = log.write_all(output.stderr.as_bytes());
        if !output.stderr.ends_with('\n') {
            let _ = writeln!(log);
        }
    }
}

fn terminate_batch_children(active: &mut Vec<BatchChild>) {
    for child in active.iter_mut() {
        child.terminate_and_reap();
    }
    active.clear();
}

impl CommandRunner for SystemRunner {
    fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
        // Use the same process-tree management as cancellable runs (a Job Object on Windows).
        let mut sink = Vec::new();
        Self::run_inner(command, &CancelToken::new(), None, &mut || false, &mut sink)
            .map(|run| run.output)
    }

    fn run_cancellable(
        &self,
        command: &AdapterCommand,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<CommandOutput, String> {
        Self::run_inner(command, cancel, None, &mut || false, log).map(|run| run.output)
    }

    fn run_bounded(
        &self,
        command: &AdapterCommand,
        cancel: &CancelToken,
        timeout: Duration,
        stop: &mut dyn FnMut() -> bool,
        log: &mut dyn Write,
    ) -> Result<BoundedRun, String> {
        let deadline = Instant::now().checked_add(timeout);
        Self::run_inner(command, cancel, deadline, stop, log)
    }

    fn run_batch(
        &self,
        commands: &[AdapterCommand],
        jobs: u32,
        cancel: &CancelToken,
        log: &mut dyn Write,
        on_progress: &mut dyn FnMut(usize, usize, usize),
    ) -> Result<Vec<CommandOutput>, BatchFailure> {
        let total = commands.len();
        if total == 0 {
            return Ok(Vec::new());
        }
        let limit = jobs.max(1) as usize;
        let mut outputs: Vec<Option<CommandOutput>> = (0..total).map(|_| None).collect();
        let mut active: Vec<BatchChild> = Vec::new();
        let mut next = 0_usize;
        let mut completed = 0_usize;
        let mut failure: Option<BatchFailure> = None;
        let mut interrupted = false;

        while next < total || !active.is_empty() {
            if cancel.is_cancelled() {
                interrupted = true;
                break;
            }
            while active.len() < limit && next < total {
                match BatchChild::spawn(next, &commands[next]) {
                    Ok(child) => {
                        active.push(child);
                        next += 1;
                    }
                    Err(message) => {
                        failure = Some(BatchFailure {
                            index: Some(next),
                            message,
                            interrupted: false,
                            status: None,
                            stderr_tail: None,
                        });
                        break;
                    }
                }
            }
            if failure.is_some() {
                break;
            }
            let mut index = 0_usize;
            while index < active.len() {
                let status = match active[index].child.try_wait() {
                    Ok(status) => status,
                    Err(error) => {
                        failure = Some(BatchFailure {
                            index: Some(active[index].index),
                            message: error.to_string(),
                            interrupted: cancel.is_cancelled(),
                            status: None,
                            stderr_tail: None,
                        });
                        break;
                    }
                };
                let Some(status) = status else {
                    index += 1;
                    continue;
                };
                let child = active.remove(index);
                let command_index = child.index;
                let output = child.finish(status.code.unwrap_or(-1));
                write_batch_log(log, &commands[command_index], &output);
                if output.status != 0 {
                    let mut item = batch_output_failure(&commands[command_index], &output);
                    item.index = Some(command_index);
                    failure = Some(item);
                    break;
                }
                outputs[command_index] = Some(output);
                completed += 1;
                on_progress(command_index, completed, total);
            }
            if failure.is_some() || cancel.is_cancelled() {
                if cancel.is_cancelled() {
                    interrupted = true;
                }
                break;
            }
            if next < total || !active.is_empty() {
                std::thread::sleep(Duration::from_millis(15));
            }
        }

        if interrupted || cancel.is_cancelled() {
            terminate_batch_children(&mut active);
            return Err(BatchFailure {
                index: None,
                message: "interrupted while the batch was running".into(),
                interrupted: true,
                status: None,
                stderr_tail: None,
            });
        }
        if let Some(failure) = failure {
            terminate_batch_children(&mut active);
            return Err(failure);
        }
        Ok(outputs
            .into_iter()
            .map(|output| output.expect("every completed command has an output"))
            .collect())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProgressCheckpoint {
    pub done: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressSummary {
    pub checkpoints: Vec<ProgressCheckpoint>,
    pub completed: usize,
    pub total: Option<usize>,
}

impl ProgressSummary {
    /// The adapter logs `native compile <done>/<total>` on unit 1, every tenth unit and the last
    /// unit. Duplicate `1/1` style lines are collapsed.
    pub fn from_text(text: &str) -> Self {
        let mut checkpoints = Vec::new();
        for line in text.lines() {
            let Some(rest) = line.trim().strip_prefix("native compile ") else {
                continue;
            };
            let Some((done, total)) = parse_fraction(rest) else {
                continue;
            };
            if total == 0 || (done != 1 && done % 10 != 0 && done != total) {
                continue;
            }
            if checkpoints.last() != Some(&ProgressCheckpoint { done, total }) {
                checkpoints.push(ProgressCheckpoint { done, total });
            }
        }
        let completed = checkpoints.last().map_or(0, |c| c.done);
        let total = checkpoints.last().map(|c| c.total);
        Self {
            checkpoints,
            completed,
            total,
        }
    }

    /// Checklist lines the GUI can show next to the `link` step.
    pub fn checklist(&self) -> Vec<String> {
        self.checkpoints
            .iter()
            .map(|c| format!("native compile {}/{}", c.done, c.total))
            .collect()
    }
}

fn parse_fraction(text: &str) -> Option<(usize, usize)> {
    let (done, rest) = text.split_once('/')?;
    let total = rest.split_whitespace().next()?;
    Some((done.trim().parse().ok()?, total.trim().parse().ok()?))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStatus {
    /// No adapter run has happened yet (planning/diagnostics).
    Idle,
    /// The adapter completed successfully.
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkOutcome {
    pub status: LinkStatus,
    pub progress: ProgressSummary,
}

impl LinkOutcome {
    pub fn idle() -> Self {
        Self {
            status: LinkStatus::Idle,
            progress: ProgressSummary {
                checkpoints: Vec::new(),
                completed: 0,
                total: None,
            },
        }
    }
}

/// Run the adapter and capture both streams into `log`. Capability is checked *before* the
/// runner is called, so a missing prerequisite can never fall through to another compiler.
pub fn run_native_link(
    runner: &dyn CommandRunner,
    probe: &NativeLinkProbe<'_>,
    command: &AdapterCommand,
    log: &mut dyn Write,
) -> Result<LinkOutcome, AdapterError> {
    let capability = probe_native_link(probe);
    if !capability.available {
        let _ = writeln!(log, "native link not run: {}", capability.detail);
        return Err(AdapterError::Unavailable(capability.detail));
    }

    writeln!(log, "$ {}", command.display_line()).map_err(|e| io_error("setup log", e))?;
    let output = runner.run(command).map_err(|e| {
        let _ = writeln!(log, "native link could not start: {e}");
        AdapterError::Process(e)
    })?;

    append_stream(log, &output.stdout)?;
    if !output.stderr.is_empty() {
        writeln!(log, "[stderr]").map_err(|e| io_error("setup log", e))?;
        append_stream(log, &output.stderr)?;
    }

    let combined = format!("{}\n{}", output.stdout, output.stderr);
    let progress = ProgressSummary::from_text(&combined);
    if output.status != 0 {
        return Err(AdapterError::Process(format!(
            "adapter exited with status {}; see the setup log",
            output.status
        )));
    }

    Ok(LinkOutcome {
        status: LinkStatus::Done,
        progress,
    })
}

fn append_stream(log: &mut dyn Write, text: &str) -> Result<(), AdapterError> {
    if text.is_empty() {
        return Ok(());
    }
    log.write_all(text.as_bytes())
        .map_err(|e| io_error("setup log", e))?;
    if !text.ends_with('\n') {
        writeln!(log).map_err(|e| io_error("setup log", e))?;
    }
    Ok(())
}

/// Orchestrator entry point used by the Setup layer: prepare/verify the adapter first, then
/// build the internal command and run it. A base mismatch therefore cannot reach the runner.
pub fn run_for_request(
    runner: &dyn CommandRunner,
    base_script: &Path,
    engine: &NativeLinuxSetup,
    request: &SetupRequest,
    log: &mut dyn Write,
) -> Result<(PreparedAdapter, LinkOutcome), AdapterError> {
    let prepared = prepare_adapter(base_script, &request.install_root)?;
    let command = link_command(engine, request).map_err(AdapterError::Unavailable)?;
    let probe = NativeLinkProbe {
        host_is_linux: engine.host_is_linux,
        zig: engine.zig.as_deref(),
        search_path: engine.search_path,
        install_root: &request.install_root,
    };
    let outcome = run_native_link(runner, &probe, &command, log)?;
    Ok((prepared, outcome))
}

/// Production convenience: append the captured streams to `<install>/work/setup.log`.
pub fn run_native_link_to_setup_log(
    runner: &dyn CommandRunner,
    probe: &NativeLinkProbe<'_>,
    command: &AdapterCommand,
    install_root: &Path,
) -> Result<LinkOutcome, AdapterError> {
    let path = crate::setup::setup_log_path(install_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| io_error(&format!("could not create {}", parent.display()), e))?;
    }
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| io_error(&format!("could not open {}", path.display()), e))?;
    run_native_link(runner, probe, command, &mut log)
}

/// The reference writes `xc2_boot.native-tmp.exe`, validates ABI imports against `xc2_rt.dll`,
/// and only then `os.replace`s it over `xc2_boot.exe`. The adapter needs the same rule in
/// Rust even though the actual PE parsing stays in the Python adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkOutputPlan {
    pub temp_executable: PathBuf,
    pub final_executable: PathBuf,
}

impl LinkOutputPlan {
    pub fn for_install(install_root: &Path) -> Self {
        Self {
            temp_executable: install_root.join("xc2_boot.native-tmp.exe"),
            final_executable: install_root.join("xc2_boot.exe"),
        }
    }

    /// Replace the final executable only when ABI validation passed. On failure the temporary
    /// output is intentionally left for inspection, matching the reference behaviour.
    pub fn commit(&self, abi_compatible: bool) -> Result<(), AdapterError> {
        if !abi_compatible {
            return Err(AdapterError::AbiMismatch(
                "native output is missing the expected xc2_rt.dll imports or its ABI does not match; xc2_boot.exe was not replaced"
                    .into(),
            ));
        }
        fs::rename(&self.temp_executable, &self.final_executable).map_err(|e| {
            io_error(
                &format!(
                    "could not replace {} with {}",
                    self.final_executable.display(),
                    self.temp_executable.display()
                ),
                e,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("xc2-native-link-{}-{tag}-{n}", std::process::id()));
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

    fn real_reference_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../runtime-native/vendor/xc2/setup")
    }

    fn write_elf(path: &Path) {
        fs::write(path, b"\x7fELF\x02\x01\x01\x00rest").expect("elf");
    }

    fn complete_lift(root: &Path) {
        for module in EXPECTED_MODULES {
            let dir = root.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).expect("lift dir");
            fs::write(dir.join(format!("module_{module}.cpp")), b"// lifted\n").expect("module");
        }
        fs::write(
            root.join("build").join("install-manifest.json"),
            br#"{"lift":{"main":"deadbeef"}}"#,
        )
        .expect("manifest");
    }

    fn available_probe<'a>(root: &'a Path, zig: &'a Path) -> NativeLinkProbe<'a> {
        NativeLinkProbe {
            host_is_linux: true,
            zig: Some(zig),
            search_path: false,
            install_root: root,
        }
    }

    fn command() -> AdapterCommand {
        AdapterCommand {
            program: PathBuf::from("/usr/bin/python3"),
            args: vec!["--linux-link".into()],
            cwd: PathBuf::from("/g"),
            env: Vec::new(),
        }
    }

    struct FakeRunner {
        status: i32,
        stdout: String,
        stderr: String,
        calls: RefCell<usize>,
        last: RefCell<Option<AdapterCommand>>,
    }

    impl FakeRunner {
        fn new(status: i32, stdout: &str, stderr: &str) -> Self {
            Self {
                status,
                stdout: stdout.into(),
                stderr: stderr.into(),
                calls: RefCell::new(0),
                last: RefCell::new(None),
            }
        }

        fn calls(&self) -> usize {
            *self.calls.borrow()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
            *self.calls.borrow_mut() += 1;
            *self.last.borrow_mut() = Some(command.clone());
            Ok(CommandOutput {
                status: self.status,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
            })
        }
    }

    #[test]
    fn synthetic_patch_fixture_round_trips() {
        let base = "alpha\nbeta\ngamma\n";
        let diff = "--- a.txt\n+++ b.txt\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma\n";
        assert_eq!(
            apply_unified_diff(base, diff).unwrap(),
            "alpha\nBETA\ngamma\n"
        );
    }

    #[test]
    fn wrong_patch_context_is_rejected() {
        let diff = "--- a.txt\n+++ b.txt\n@@ -1,2 +1,2 @@\n alpha\n-missing\n+present\n";
        let error = apply_unified_diff("alpha\nbeta\n", diff).unwrap_err();
        assert!(matches!(error, AdapterError::Diff(_)));
    }

    #[test]
    fn real_reference_base_and_diffs_produce_the_pinned_script() {
        let dir = real_reference_dir();
        let base = fs::read(dir.join("xc2_setup.py")).expect("vendored upstream base");

        // Read-only identity checks: no file is written by this test.
        assert_eq!(sha256_hex(&base), BASE_SHA256);
        assert_eq!(sha256_hex(EMBEDDED_DIFF.as_bytes()), DIFF_SHA256);
        assert_eq!(sha256_hex(PYTHON_PATCH.as_bytes()), PYTHON_PATCH_SHA256);
        assert_eq!(sha256_hex(HOST_PATCH.as_bytes()), HOST_PATCH_SHA256);

        let patched =
            apply_unified_diff(std::str::from_utf8(&base).unwrap(), EMBEDDED_DIFF).unwrap();
        assert_eq!(sha256_hex(patched.as_bytes()), LINK_RESULT_SHA256);

        let combined = apply_unified_diff(&patched, PYTHON_PATCH).unwrap();
        assert_eq!(sha256_hex(combined.as_bytes()), PYTHON_RESULT_SHA256);
        assert!(combined.contains("def _is_native_executable"));
        assert!(combined.contains("if os.name == \"nt\" and cand.is_file()"));

        let final_script = apply_unified_diff(&combined, HOST_PATCH).unwrap();
        assert_eq!(sha256_hex(final_script.as_bytes()), RESULT_SHA256);
        assert!(final_script.contains("native Linux Zig"));
        assert!(final_script.contains("spirv-val not required in package mode"));
        assert!(
            final_script.contains("os.symlink(str(target), str(link), target_is_directory=True)")
        );
        assert!(final_script.contains("Windows llvm-cxxfilt.exe is not executed on Linux"));
        assert!(final_script.contains(
            "return text.replace(home, \"%USERPROFILE%\" if os.name == \"nt\" else \"~\")"
        ));
        // Manifest finalization: the adapter records the validated link itself and never
        // tells the player to resume in Heroic.
        assert!(final_script.contains("def write_link_manifest("));
        assert!(final_script.contains("manifest[\"link\"] = want_link"));
        assert!(final_script.contains("manifest: seeded link from existing xc2_boot.exe"));
        assert!(final_script.contains("note=\"native link complete\""));
        // Shader-harness contract: the effective harness comes from the launcher, the
        // Windows package .exe is never run directly, and the Windows headless runner is only
        // ever started through the explicit Proton runner.
        assert!(final_script.contains("XC2_SHADER_HARNESS"));
        assert!(final_script.contains("XC2_PROTON_RUNNER"));
        assert!(final_script.contains("def proton_wrapped(argv):"));
        assert!(final_script.contains("the launcher must set XC2_SHADER_HARNESS"));
        // Native PCH contract: content/mtime/tool validity, a cache-busting define with
        // clang timestamps disabled, and one bounded retry after rebuilding only the PCH.
        assert!(final_script.contains("def native_pch_is_current("));
        assert!(final_script.contains("def _native_pch_mtime_error("));
        assert!(final_script.contains("-Xclang"));
        assert!(final_script.contains("-fno-pch-timestamp"));
        assert!(final_script.contains("NX_NATIVE_PCH_BUILD"));
        assert!(final_script.contains("stale PCH detected for %s; rebuilding only that PCH"));
        assert!(final_script.contains("\"schema\": 2, \"lift\": manifest_lift"));
        assert!(!final_script.contains("Heroic"));
        assert!(!final_script.contains("resume Setup in the Windows launcher"));
    }

    #[test]
    fn current_adapter_assets_and_result_are_pinned() {
        // The v0.4.0 base is read from the installed package, not vendored, so its patch stack
        // is verified against the real archive by `tests/upstream_package.rs`. Here every
        // embedded artifact and the expected final result stay pinned, so a changed patch cannot
        // pass unnoticed.
        let current = &SUPPORTED_ADAPTERS[0];
        assert_eq!(current.upstream_version, "0.4.0");
        assert_eq!(
            sha256_hex(current.link_diff.as_bytes()),
            current.link_diff_sha256
        );
        assert_eq!(
            sha256_hex(current.python_patch.as_bytes()),
            current.python_patch_sha256
        );
        assert_eq!(
            sha256_hex(current.host_patch.as_bytes()),
            current.host_patch_sha256
        );
        assert_eq!(
            current.base_sha256,
            "2f48fd476588722e2480c592fb122db58bef61b1931cdb5703667579734689b3"
        );
    }

    #[test]
    fn prepare_adapter_writes_the_verified_working_copy() {
        let root = TempDir::new("prepare");
        let base = real_reference_dir().join("xc2_setup.py");
        let prepared = prepare_adapter(&base, root.path()).unwrap();
        assert_eq!(prepared.working_copy, adapter_work_path(root.path()));
        assert_eq!(
            sha256_hex(&fs::read(&prepared.working_copy).unwrap()),
            RESULT_SHA256
        );
        assert_eq!(prepared.pin.base_sha256.as_deref(), Some(BASE_SHA256));
    }

    #[test]
    fn changed_upstream_base_is_adapter_incompatible_and_writes_nothing() {
        let root = TempDir::new("mismatch");
        let base = root.path().join("xc2_setup.py");
        fs::write(&base, b"upstream updated\n").unwrap();
        let error = prepare_adapter(&base, root.path()).unwrap_err();
        assert!(matches!(error, AdapterError::AdapterIncompatible { .. }));
        assert!(!adapter_work_path(root.path()).exists());
    }

    #[test]
    fn orchestrator_prepares_the_adapter_before_any_process_call() {
        let root = TempDir::new("prepare-order");
        let base = root.path().join("xc2_setup.py");
        fs::write(&base, b"upstream updated\n").unwrap();
        let zig = root.path().join("zig");
        write_elf(&zig);
        let engine = NativeLinuxSetup {
            zig: Some(zig),
            host_is_linux: true,
            search_path: false,
        };
        let request = SetupRequest {
            python: PathBuf::from("/usr/bin/python3"),
            payload_root: root.path().join("app"),
            install_root: root.path().to_path_buf(),
            input: crate::setup::GameInput::Dump("/dump".into()),
            jobs: 4,
            dry_run: false,
            skip: vec![],
            aoc_dir: None,
        };
        let runner = FakeRunner::new(0, "", "");
        let mut log = Vec::new();
        let error = run_for_request(&runner, &base, &engine, &request, &mut log).unwrap_err();
        assert!(matches!(error, AdapterError::AdapterIncompatible { .. }));
        assert_eq!(runner.calls(), 0);
    }

    #[test]
    fn capability_reports_each_concrete_reason() {
        let root = TempDir::new("capability");
        let zig = root.path().join("zig");
        write_elf(&zig);

        let unsupported = probe_native_link(&NativeLinkProbe {
            host_is_linux: false,
            zig: Some(&zig),
            search_path: false,
            install_root: root.path(),
        });
        assert_eq!(unsupported.reason, Some(NativeLinkReason::UnsupportedHost));

        let missing = probe_native_link(&NativeLinkProbe {
            host_is_linux: true,
            zig: None,
            search_path: false,
            install_root: root.path(),
        });
        assert_eq!(missing.reason, Some(NativeLinkReason::MissingZig));
        assert!(missing.detail.contains("not a fallback"));

        let windows = root.path().join("zig.exe");
        fs::write(&windows, b"MZ\x90\x00windows").unwrap();
        let not_elf = probe_native_link(&available_probe(root.path(), &windows));
        assert_eq!(not_elf.reason, Some(NativeLinkReason::NotElf));

        let incomplete = probe_native_link(&available_probe(root.path(), &zig));
        assert_eq!(incomplete.reason, Some(NativeLinkReason::IncompleteLift));

        complete_lift(root.path());
        assert!(probe_native_link(&available_probe(root.path(), &zig)).available);

        fs::write(
            root.path().join("build").join("install-manifest.json"),
            b"{}",
        )
        .unwrap();
        let mismatch = probe_native_link(&available_probe(root.path(), &zig));
        assert_eq!(mismatch.reason, Some(NativeLinkReason::ManifestMismatch));
    }

    #[test]
    fn invocation_is_internal_and_never_asks_for_game_inputs() {
        let root = TempDir::new("invocation");
        let zig = root.path().join("zig");
        write_elf(&zig);
        let engine = NativeLinuxSetup {
            zig: Some(zig.clone()),
            host_is_linux: true,
            search_path: false,
        };
        let request = SetupRequest {
            python: PathBuf::from("/usr/bin/python3"),
            payload_root: root.path().join("app"),
            install_root: root.path().to_path_buf(),
            input: crate::setup::GameInput::Exefs {
                exefs: PathBuf::from("/dump/exefs"),
                romfs: PathBuf::from("/dump/romfs"),
            },
            jobs: 8,
            dry_run: false,
            skip: vec![],
            aoc_dir: None,
        };
        let invocation = engine.invocation(&request).unwrap();
        assert_eq!(
            invocation.args[1],
            adapter_work_path(root.path()).to_string_lossy()
        );
        assert!(invocation.args.iter().any(|a| a == "--linux-link"));
        assert!(invocation
            .args
            .windows(2)
            .any(|w| w[0] == "--install" && w[1] == root.path().to_string_lossy()));
        assert!(invocation
            .args
            .windows(2)
            .any(|w| w[0] == "--jobs" && w[1] == "8"));
        assert!(invocation
            .args
            .windows(2)
            .any(|w| w[0] == "--zig" && w[1] == zig.to_string_lossy()));
        for forbidden in ["--exefs", "--romfs", "--nup", "--dump", "--repo"] {
            assert!(
                !invocation.args.iter().any(|a| a == forbidden),
                "{forbidden}"
            );
        }
        assert_eq!(
            invocation
                .args
                .iter()
                .filter(|a| a.as_str() == "--linux-link")
                .count(),
            1
        );
    }

    #[test]
    fn engine_exposes_only_the_link_step() {
        let engine = NativeLinuxSetup::default();
        assert_eq!(engine.id(), SetupEngineId::NativeLinux);
        assert_eq!(engine.steps(), NATIVE_LINK_STEPS);
        assert_eq!(
            engine.steps().iter().map(|s| s.id).collect::<Vec<_>>(),
            ["link"]
        );
    }

    #[test]
    fn orchestrator_logs_both_streams_and_maps_progress() {
        let root = TempDir::new("orchestrator");
        let zig = root.path().join("zig");
        write_elf(&zig);
        complete_lift(root.path());
        let probe = available_probe(root.path(), &zig);
        let stdout = "native compile 1/109\nnative compile 9/109\nnative compile 10/109\nnative compile 11/109\nnative compile 109/109\n";
        let runner = FakeRunner::new(0, stdout, "one warning\n");
        let mut log = Vec::new();
        let outcome = run_native_link(&runner, &probe, &command(), &mut log).unwrap();

        assert_eq!(runner.calls(), 1);
        assert_eq!(outcome.status, LinkStatus::Done);
        assert_eq!(
            outcome.progress.checkpoints,
            vec![
                ProgressCheckpoint {
                    done: 1,
                    total: 109
                },
                ProgressCheckpoint {
                    done: 10,
                    total: 109
                },
                ProgressCheckpoint {
                    done: 109,
                    total: 109
                },
            ]
        );
        assert_eq!(
            outcome.progress.checklist(),
            vec![
                "native compile 1/109",
                "native compile 10/109",
                "native compile 109/109"
            ]
        );
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("native compile 10/109"));
        assert!(text.contains("one warning"));
    }

    #[test]
    fn production_log_helper_appends_to_work_setup_log() {
        let root = TempDir::new("setup-log");
        let zig = root.path().join("zig");
        write_elf(&zig);
        complete_lift(root.path());
        let probe = available_probe(root.path(), &zig);
        let runner = FakeRunner::new(0, "native compile 1/1\n", "");
        let outcome =
            run_native_link_to_setup_log(&runner, &probe, &command(), root.path()).unwrap();
        assert_eq!(outcome.status, LinkStatus::Done);
        let log = fs::read_to_string(crate::setup::setup_log_path(root.path())).unwrap();
        assert!(log.contains("native compile 1/1"));
    }

    #[test]
    fn unavailable_capability_never_invokes_the_runner() {
        let root = TempDir::new("never-run");
        let probe = NativeLinkProbe {
            host_is_linux: true,
            zig: None,
            search_path: false,
            install_root: root.path(),
        };
        let runner = FakeRunner::new(0, "", "");
        let mut log = Vec::new();
        let error = run_native_link(&runner, &probe, &command(), &mut log).unwrap_err();
        assert!(matches!(error, AdapterError::Unavailable(_)));
        assert_eq!(runner.calls(), 0);
        assert!(!runner.last.borrow().is_some());
        assert!(String::from_utf8(log)
            .unwrap()
            .contains("native link not run"));
    }

    #[test]
    fn adapter_failure_is_visible_and_logged() {
        let root = TempDir::new("failure");
        let zig = root.path().join("zig");
        write_elf(&zig);
        complete_lift(root.path());
        let probe = available_probe(root.path(), &zig);
        let runner = FakeRunner::new(2, "partial\n", "the exe did not link\n");
        let mut log = Vec::new();
        let error = run_native_link(&runner, &probe, &command(), &mut log).unwrap_err();
        assert!(matches!(error, AdapterError::Process(_)));
        assert_eq!(runner.calls(), 1);
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("partial"));
        assert!(text.contains("the exe did not link"));
    }

    #[test]
    fn temporary_executable_replaces_the_final_only_after_abi_validation() {
        let root = TempDir::new("atomic");
        let plan = LinkOutputPlan::for_install(root.path());
        fs::write(&plan.temp_executable, b"new exe").unwrap();

        let failed = plan.commit(false).unwrap_err();
        assert!(matches!(failed, AdapterError::AbiMismatch(_)));
        assert!(plan.temp_executable.exists());
        assert!(!plan.final_executable.exists());

        plan.commit(true).unwrap();
        assert_eq!(fs::read(&plan.final_executable).unwrap(), b"new exe");
        assert!(!plan.temp_executable.exists());
    }

    #[test]
    fn idle_outcome_is_distinct_from_done() {
        let idle = LinkOutcome::idle();
        assert_eq!(idle.status, LinkStatus::Idle);
        assert!(idle.progress.checkpoints.is_empty());
    }

    #[test]
    fn adapter_work_copy_is_outside_the_replaceable_tree() {
        use crate::updates::{PayloadSource, UpdateLayout};
        let layout = UpdateLayout::new("/g", PayloadSource::Package);
        assert!(layout.replaceable(Path::new("/g/app/engine/xc2_setup.py")));
        assert!(!layout.replaceable(&adapter_work_path(Path::new("/g"))));
    }

    #[test]
    fn pin_records_all_hashes_and_the_stacked_linux_patches() {
        let pin = native_link_pin();
        let newest = &SUPPORTED_ADAPTERS[0];
        assert_eq!(newest.upstream_version, "0.4.0");
        assert!(pin.matches(newest.upstream_version));
        assert_eq!(pin.adapter_version, 7);
        assert_eq!(
            pin.entry,
            PathBuf::from(format!(
                "native-linux/{}/xc2_setup.py",
                newest.upstream_version
            ))
        );
        assert!(pin.hashes_match(
            newest.base_sha256,
            newest.link_diff_sha256,
            newest.link_result_sha256
        ));
        assert!(!pin.hashes_match(newest.base_sha256, newest.link_diff_sha256, "different"));
        assert!(pin.python_patch_hashes_match(
            newest.link_result_sha256,
            newest.python_patch_sha256,
            newest.python_result_sha256
        ));
        assert!(!pin.python_patch_hashes_match(
            newest.link_result_sha256,
            newest.python_patch_sha256,
            "different"
        ));
        assert!(pin.host_patch_hashes_match(
            newest.python_result_sha256,
            newest.host_patch_sha256,
            newest.result_sha256
        ));
        assert!(!pin.host_patch_hashes_match(
            newest.python_result_sha256,
            newest.host_patch_sha256,
            "different"
        ));
        assert_eq!(
            pin.python_patch.as_ref().unwrap().diff,
            PathBuf::from("python-resolve.patch")
        );
        assert_eq!(
            pin.host_patch.as_ref().unwrap().diff,
            PathBuf::from("native-host.patch")
        );
    }

    #[test]
    fn both_supported_engines_select_their_own_adapter_and_pin() {
        let pins = native_link_pins();
        assert_eq!(
            pins.iter()
                .map(|pin| pin.upstream_version.as_str())
                .collect::<Vec<_>>(),
            ["0.4.0", "0.3.6"]
        );
        let legacy = adapter_for_base(BASE_SHA256).expect("the retained v0.3.6 base");
        assert_eq!(legacy.upstream_version, "0.3.6");
        assert_eq!(
            adapter_for_version("0.4.0").map(|adapter| adapter.base_sha256),
            Some(SUPPORTED_ADAPTERS[0].base_sha256)
        );
        assert!(pins[1].hashes_match(BASE_SHA256, DIFF_SHA256, LINK_RESULT_SHA256));
        assert_eq!(
            adapter_work_path_for_version(Path::new("/g"), "0.4.0"),
            Path::new("/g/work/adapters/native-linux/0.4.0/xc2_setup.py")
        );
        assert!(adapter_for_base("unknown").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_bounded_run_settles_and_leaves_no_process_behind() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let root = TempDir::new("bounded");
        let script = root.path().join("prefill.sh");
        let pid_file = root.path().join("pid");
        fs::write(
            &script,
            format!("#!/bin/sh\necho $$ > '{}'\nsleep 30\n", pid_file.display()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let command = AdapterCommand {
            program: PathBuf::from("/bin/sh"),
            args: vec![script.to_string_lossy().into_owned()],
            cwd: root.path().to_path_buf(),
            env: Vec::new(),
        };
        let started = Instant::now();
        let mut stop = || pid_file.is_file() && started.elapsed() >= Duration::from_millis(250);
        let mut log = Vec::new();
        let run = SystemRunner
            .run_bounded(
                &command,
                &CancelToken::new(),
                Duration::from_secs(30),
                &mut stop,
                &mut log,
            )
            .expect("bounded run");
        assert_eq!(run.stop, BoundedStop::Settled);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the settle predicate must stop the child promptly"
        );
        let pid = fs::read_to_string(&pid_file).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty());
        assert!(
            !Path::new("/proc").join(pid).exists(),
            "the child process group must be gone, not left behind"
        );
    }

    #[cfg(unix)]
    fn shell_command(cwd: &Path, script: String) -> AdapterCommand {
        AdapterCommand {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), script],
            cwd: cwd.to_path_buf(),
            env: Vec::new(),
        }
    }

    #[test]
    fn run_batch_default_is_sequential_and_reports_progress() {
        struct SequentialRunner;
        impl CommandRunner for SequentialRunner {
            fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
                Ok(CommandOutput {
                    status: 0,
                    stdout: command.args.first().cloned().unwrap_or_default(),
                    stderr: String::new(),
                })
            }
        }
        let commands: Vec<AdapterCommand> = ["a", "b", "c"]
            .iter()
            .map(|label| AdapterCommand {
                program: PathBuf::from("fake"),
                args: vec![(*label).to_string()],
                cwd: PathBuf::from("."),
                env: Vec::new(),
            })
            .collect();
        let mut progress = Vec::new();
        let mut log = Vec::new();
        let outputs = SequentialRunner
            .run_batch(
                &commands,
                4,
                &CancelToken::new(),
                &mut log,
                &mut |index, done, total| progress.push((index, done, total)),
            )
            .unwrap();
        assert_eq!(outputs.len(), 3);
        assert_eq!(outputs[0].stdout, "a");
        assert_eq!(outputs[2].stdout, "c");
        assert_eq!(progress, vec![(0, 1, 3), (1, 2, 3), (2, 3, 3)]);
    }

    #[cfg(unix)]
    #[test]
    fn run_batch_bounds_concurrency_and_returns_command_order() {
        use std::time::Duration;

        let root = TempDir::new("batch-bounds");
        let commands: Vec<AdapterCommand> = (0..4)
            .map(|index| {
                shell_command(
                    root.path(),
                    format!(
                        "touch started-{index}; while [ ! -f release ]; do sleep 0.02; done; printf 'out-{index}'"
                    ),
                )
            })
            .collect();
        let watcher_root = root.path().to_path_buf();
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(watcher_root.join("started-0").exists()
                && watcher_root.join("started-1").exists())
            {
                assert!(Instant::now() < deadline, "two children did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(150));
            assert!(
                !watcher_root.join("started-2").exists(),
                "a third child started with jobs=2"
            );
            assert!(
                !watcher_root.join("started-3").exists(),
                "a fourth child started with jobs=2"
            );
            fs::write(watcher_root.join("release"), b"go").unwrap();
        });
        let mut progress = Vec::new();
        let mut log = Vec::new();
        let outputs = SystemRunner
            .run_batch(
                &commands,
                2,
                &CancelToken::new(),
                &mut log,
                &mut |index, done, total| progress.push((index, done, total)),
            )
            .unwrap();
        watcher.join().unwrap();
        assert_eq!(outputs.len(), 4);
        for (index, output) in outputs.iter().enumerate() {
            assert_eq!(output.stdout, format!("out-{index}"));
        }
        let done: Vec<usize> = progress.iter().map(|call| call.1).collect();
        assert_eq!(done, vec![1, 2, 3, 4]);
        assert!(progress.iter().all(|call| call.2 == 4));
        assert_eq!(progress.len(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn run_batch_returns_outputs_in_command_order_when_completion_order_differs() {
        let root = TempDir::new("batch-order");
        let commands = vec![
            shell_command(root.path(), "sleep 0.15; printf 'slow'".into()),
            shell_command(root.path(), "sleep 0.01; printf 'fast'".into()),
        ];
        let mut completion = Vec::new();
        let mut log = Vec::new();
        let outputs = SystemRunner
            .run_batch(
                &commands,
                2,
                &CancelToken::new(),
                &mut log,
                &mut |index, done, total| completion.push((index, done, total)),
            )
            .unwrap();
        assert_eq!(outputs[0].stdout, "slow");
        assert_eq!(outputs[1].stdout, "fast");
        assert_eq!(completion.len(), 2);
        assert_eq!(completion[0].1, 1);
        assert_eq!(completion[1].1, 2);
        assert!(completion.iter().all(|call| call.2 == 2));
        assert!(
            completion[0].0 == 1,
            "the fast command completed first: {completion:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_batch_failure_stops_new_work_and_reaps_active_children() {
        let root = TempDir::new("batch-fail");
        let commands = vec![
            shell_command(root.path(), "echo $$ > pid-0; sleep 30".into()),
            shell_command(
                root.path(),
                "while [ ! -f pid-0 ]; do sleep 0.01; done; printf 'bad stderr' >&2; exit 3".into(),
            ),
            shell_command(root.path(), "touch started-2; printf 'out-2'".into()),
        ];
        let mut progress = Vec::new();
        let mut log = Vec::new();
        let failure = SystemRunner
            .run_batch(
                &commands,
                2,
                &CancelToken::new(),
                &mut log,
                &mut |index, done, total| progress.push((index, done, total)),
            )
            .expect_err("the second command fails");
        assert_eq!(failure.index, Some(1));
        assert!(!failure.interrupted);
        assert_eq!(failure.status, Some(3));
        assert!(
            failure
                .stderr_tail
                .as_deref()
                .is_some_and(|tail| tail.contains("bad stderr")),
            "{:?}",
            failure.stderr_tail
        );
        assert!(failure.message.contains("status 3"), "{}", failure.message);
        assert!(
            failure.message.contains("bad stderr"),
            "{}",
            failure.message
        );
        assert!(
            !root.path().join("started-2").exists(),
            "the third command must not be scheduled after the failure"
        );
        let pid = fs::read_to_string(root.path().join("pid-0")).unwrap();
        let pid = pid.trim();
        assert!(!pid.is_empty());
        assert!(
            !Path::new("/proc").join(pid).exists(),
            "an active child was left behind"
        );
        assert!(progress.len() <= 1);
    }

    #[cfg(unix)]
    #[test]
    fn run_batch_cancellation_terminates_and_reaps_every_child() {
        use std::time::Duration;

        let root = TempDir::new("batch-cancel");
        let commands: Vec<AdapterCommand> = (0..2)
            .map(|index| shell_command(root.path(), format!("echo $$ > pid-{index}; sleep 30")))
            .collect();
        let cancel = CancelToken::new();
        let cancel_clone = cancel.clone();
        let watcher_root = root.path().to_path_buf();
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(watcher_root.join("pid-0").exists() && watcher_root.join("pid-1").exists()) {
                assert!(Instant::now() < deadline, "children did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel_clone.cancel();
        });
        let mut log = Vec::new();
        let started = Instant::now();
        let result = SystemRunner.run_batch(&commands, 2, &cancel, &mut log, &mut |_, _, _| {});
        watcher.join().unwrap();
        let failure = result.expect_err("cancellation must stop the batch");
        assert!(failure.interrupted, "{failure:?}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "cancellation waited too long"
        );
        for index in 0..2 {
            let pid = fs::read_to_string(root.path().join(format!("pid-{index}"))).unwrap();
            let pid = pid.trim();
            assert!(!pid.is_empty());
            assert!(
                !Path::new("/proc").join(pid).exists(),
                "cancelled child {index} was not reaped"
            );
        }
    }
}
