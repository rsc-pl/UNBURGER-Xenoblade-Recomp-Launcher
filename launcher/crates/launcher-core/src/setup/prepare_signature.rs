// SPDX-License-Identifier: GPL-3.0-or-later
//! The launcher half of the runtime's pipeline-preparation marker contract.
//!
//! The runtime (`--prepare-shaders`, `nvn_gpl.cpp:prepare_key`) owns the authoritative signature:
//! it is the only side that can see the physical device, the driver version and the
//! `pipelineCacheUUID`, and it is the only side that knows the preparation scheme. Duplicating
//! that key in Rust would silently stop matching on the next runtime revision, so this module
//! never rebuilds it.
//!
//! What the launcher *can* prove without a GPU is that the marker the runtime wrote is internally
//! complete and that the inputs the runtime consumed have not changed since it wrote it. It does
//! that with two files:
//!
//! * `shader_cache/prepare.state`: written by the runtime, the authoritative `key:` plus counts.
//!   The key itself carries the GPU name, driver version, API version, `pipelineCacheUUID` and the
//!   `spirv_salt`, so a device or driver change makes the runtime rewrite it;
//! * `shader_cache/prepare.signature.json`: written by the launcher after a successful prepare
//!   run, holding the SHA-256 of the exact `prepare.state` bytes and the identity of every input
//!   the runtime read (executable, `programs.bin`, `pipeline_keys.bin`, `spirv_salt`, and whether
//!   a persisted pipeline cache existed).
//!
//! The readiness rule is therefore: the runtime's `key:` is complete, the counts show no failed or
//! empty preparation, the marker still hashes to what the signature recorded, and every recorded
//! input still matches. A new key file (Play appended keys), a new executable (relink), a new salt
//! or a runtime that rewrote the marker (for example its own `auto_prepare` after a device change)
//! all invalidate it and the next Setup prepares again. The runtime then revalidates the GPU,
//! driver and cache UUID itself, exactly once, with its own key.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::game::GameKind;

/// Bumped when the launcher-side signature shape changes. The runtime scheme lives only in
/// `nvn_gpl.cpp` and is never mirrored here.
pub const PREPARE_SIGNATURE_VERSION: u32 = 1;

/// Bumped when the shape of the optional-failure record changes.
pub const PREPARE_FAILURE_VERSION: u32 = 1;

/// One parsed `prepare.state`. The `key` is kept opaque: its individual terms are the runtime's
/// contract, not this module's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareState {
    pub key: String,
    pub programs: u64,
    pub prepared: u64,
    pub missing: u64,
    pub failed: u64,
    /// The whole-only pass a later runtime revision adds. Absent on an older marker; when present
    /// it must also account for its own set.
    pub whole: Option<u64>,
    pub whole_prepared: Option<u64>,
    pub whole_missing: Option<u64>,
    pub whole_failed: Option<u64>,
    /// The compute-pipeline pass. Absent on a marker written before compute records were prepared.
    pub compute: Option<u64>,
    pub compute_prepared: Option<u64>,
    pub compute_missing: Option<u64>,
    pub compute_failed: Option<u64>,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareStateError {
    Unreadable(String),
    Malformed(String),
    Incomplete(String),
}

impl std::fmt::Display for PrepareStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(detail) => write!(f, "prepare.state is unreadable: {detail}"),
            Self::Malformed(detail) => write!(f, "prepare.state is malformed: {detail}"),
            Self::Incomplete(detail) => {
                write!(
                    f,
                    "prepare.state does not describe a finished preparation: {detail}"
                )
            }
        }
    }
}

impl PrepareState {
    /// The runtime writes `key: …`, then one `name: value` line per field. A field that is absent
    /// is an error: a truncated marker must never look finished.
    pub fn parse(text: &str) -> Result<Self, PrepareStateError> {
        let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r').trim();
            if line.is_empty() {
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                return Err(PrepareStateError::Malformed(format!(
                    "line `{line}` has no `name: value` shape"
                )));
            };
            fields.insert(name.trim(), value.trim());
        }
        let key = fields
            .get("key")
            .filter(|value| !value.is_empty())
            .map(|value| (*value).to_string())
            .ok_or_else(|| PrepareStateError::Malformed("no `key:` line".into()))?;
        // The terms the runtime promises to put in the key. Their *values* (scheme number, GPU name,
        // driver number, cache UUID, salt) stay the runtime's business; the launcher only requires
        // that the key actually names them, so a state file from another tool or an older shape is
        // not treated as this contract.
        for term in ["scheme=", "gpu=", "driver=", "api=", "cache=", "salt="] {
            if !key.contains(term) {
                return Err(PrepareStateError::Malformed(format!(
                    "the key does not name `{term}`"
                )));
            }
        }
        let number = |name: &str| -> Result<u64, PrepareStateError> {
            fields
                .get(name)
                .ok_or_else(|| PrepareStateError::Malformed(format!("no `{name}:` line")))
                .and_then(|value| {
                    value.parse::<u64>().map_err(|_| {
                        PrepareStateError::Malformed(format!("`{name}: {value}` is not a number"))
                    })
                })
        };
        let optional_number = |name: &str| -> Option<u64> {
            fields.get(name).and_then(|value| value.parse::<u64>().ok())
        };
        let complete = match fields.get("complete") {
            Some(value) if *value == "1" => true,
            Some(value) if *value == "0" => false,
            Some(value) => {
                return Err(PrepareStateError::Malformed(format!(
                    "`complete: {value}` is not 0 or 1"
                )))
            }
            None => return Err(PrepareStateError::Malformed("no `complete:` line".into())),
        };
        Ok(Self {
            key,
            programs: number("programs")?,
            prepared: number("prepared")?,
            missing: number("missing")?,
            failed: number("failed")?,
            whole: optional_number("whole"),
            whole_prepared: optional_number("whole_prepared"),
            whole_missing: optional_number("whole_missing"),
            whole_failed: optional_number("whole_failed"),
            compute: optional_number("compute"),
            compute_prepared: optional_number("compute_prepared"),
            compute_missing: optional_number("compute_missing"),
            compute_failed: optional_number("compute_failed"),
            complete,
        })
    }

    /// A marker may only be accepted when the runtime finished, nothing failed, and every program
    /// in its set was either prepared or recorded as missing (a program with no translated stage).
    /// `missing > 0` is permitted: that is a shader the runtime reports at the draw, not a failed
    /// preparation. `prepared == 0` with a non-empty set is not.
    pub fn is_ready(&self) -> bool {
        let counts_cover = self.prepared.saturating_add(self.missing) == self.programs;
        // A title without a static program list (XB1) may prepare only whole-only or compute records, in
        // which case there are no part programs; one of those passes then carries the set. An empty
        // preparation with no program, whole-only or compute record is not finished.
        let programs_ok = self.complete
            && self.failed == 0
            && counts_cover
            && if self.programs > 0 {
                self.prepared > 0
            } else {
                self.whole.unwrap_or(0) > 0 || self.compute.unwrap_or(0) > 0
            };
        programs_ok && self.optional_passes_cover()
    }

    /// A finished optional preparation that built nothing because every recorded program was
    /// missing from the translated cache. It is not `Ready`: the marker still says the prewarm
    /// has work. It is also not corruption, so readiness reports `PrecompilePending` (playable,
    /// runtime prepares on launch) instead of blocking Play.
    pub fn is_finished_but_empty(&self) -> bool {
        self.complete
            && self.failed == 0
            && self.prepared == 0
            && self.prepared.saturating_add(self.missing) == self.programs
            && (self.programs > 0 || self.whole.unwrap_or(0) > 0 || self.compute.unwrap_or(0) > 0)
            && self.optional_passes_cover()
    }

    /// The whole-only and compute passes account for their own sets and nothing in them failed.
    fn optional_passes_cover(&self) -> bool {
        // A newer marker also accounts for the whole-only pass (the recorded pipelines a Play session
        // drew). When the runtime emits those fields the same rule applies; a truncated or failed
        // whole pass is not a finished preparation. Unlike the program list, a whole-only set may
        // legitimately contain records whose translated shader the cache does not have yet (an
        // unknown pipeline the draw discovers at first use): `missing` accounts for them, so it is
        // enough that prepared + missing cover the set with nothing failed.
        let whole_ok = match (self.whole, self.whole_prepared, self.whole_missing) {
            (None, None, None) => true,
            (Some(total), Some(prepared), Some(missing)) => {
                self.whole_failed.unwrap_or(0) == 0 && prepared.saturating_add(missing) == total
            }
            _ => false,
        };
        if !whole_ok {
            return false;
        }
        // The compute pass follows the same rule. A record whose translated compute shader is missing
        // is an unknown pipeline the dispatch discovers, not a failed preparation.
        match (self.compute, self.compute_prepared, self.compute_missing) {
            (None, None, None) => true,
            (Some(total), Some(prepared), Some(missing)) => {
                self.compute_failed.unwrap_or(0) == 0 && prepared.saturating_add(missing) == total
            }
            _ => false,
        }
    }
}

/// The launcher-visible identity of everything the runtime consumed. Any change means the marker
/// was written for a different input set and must be refreshed by a prepare run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareInputs {
    pub version: u32,
    /// `size:mtime_ns` of the executable that ran the prepare.
    pub executable: String,
    /// SHA-256 of the executable. A relink that writes byte-identical output only changes the
    /// timestamp; that is not a different preparation input. Empty on a signature written by an
    /// older launcher, which falls back to the timestamp identity.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executable_sha256: String,
    /// SHA-256 of `shader_cache/programs.bin` (or `missing`).
    pub programs: String,
    /// SHA-256 of the resolved `pipeline_keys.bin` (or `missing`).
    pub key_file: String,
    /// The path the key file was resolved at, so switching roots invalidates.
    pub key_file_path: String,
    /// `[nvn] spirv_salt`, the translator input that changes every SPIR-V hash. The runtime also
    /// records it in `prepare.state`'s key.
    pub salt: String,
    /// Whether a persisted `pipeline_cache.bin` existed. Its *content* changes on every run, so its
    /// size/hash must not be part of the identity; only disappearance has to force a rebuild.
    pub pipeline_cache: String,
    /// `[nvn] prepare_cache`; `false` means the prepare does not persist, so the cache presence
    /// term is not meaningful and the launcher must not force a rebuild for it.
    pub prepare_cache: bool,
    /// Identity of an out-of-executable runtime library the preparation loaded, such as the shared
    /// native Windows runtime DLL. Empty on the Linux target, where the executable contains the
    /// runtime. An older Windows signature has no value and is stale once.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runtime_library: String,
}

/// What the launcher recorded after a successful prepare. `state_sha256` is the exact bytes of
/// `prepare.state`; if the runtime rewrites it (its own auto_prepare, a device change) it no longer
/// matches and the next Setup prepares again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareSignature {
    pub version: u32,
    pub state_sha256: String,
    /// The runtime's own `key:` from the marker. Its compatibility terms (scheme, GPU, driver,
    /// API, pipeline-cache UUID, salt) decide whether a rewritten marker is a device/runtime
    /// change (stale) or normal growth (playable). Empty on signatures written before the term
    /// was recorded; the launcher then cannot classify a rewrite and keeps the strict rule.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_key: String,
    pub inputs: PrepareInputs,
}

/// What the launcher records after the optional prewarm failed for the current inputs.
///
/// The marker is a bounded-retry record, not a readiness claim: it lets [`readiness`] report
/// [`PrepareReadiness::PrecompilePending`] (playable, prewarm unfinished) instead of the
/// permanently blocking `Stale`/`MissingState` a crashed or timed-out pass leaves behind. Any
/// input change, a successful prepare, or an explicit cache rebuild removes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareFailure {
    pub version: u32,
    pub reason: String,
    pub inputs: PrepareInputs,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareReadiness {
    /// The marker and signature describe the current inputs.
    Ready,
    /// The marker is finished and compatible, but Play (or the runtime) has since added shader
    /// programs, pipeline keys or preparation records. That is cache growth, not a broken
    /// installation: the runtime prepares the new entries on demand during Play. Setup may still
    /// precompute them, but Play must not be blocked.
    Maintenance(String),
    /// The translation is complete and valid, but the optional pipeline prewarm did not finish for
    /// the current inputs. Preparation is a performance pass (`auto_prepare` runs it on launch),
    /// so this is not a broken installation; it stays a maintenance item Setup may retry, and Play
    /// is allowed.
    PrecompilePending(String),
    MissingState,
    InvalidState(String),
    MissingSignature,
    /// A compatibility input changed (executable, translator salt, key path, GPU/driver/cache
    /// identity or preparation scheme). This needs a preparation run before Play is claimed.
    Stale(String),
}

impl PrepareReadiness {
    /// The setup/resume gate: everything the marker promised is present.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// The Play gate: a finished, compatible preparation. Incremental cache growth and an
    /// optional prewarm that the runtime performs itself are playable.
    pub fn playable(&self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Maintenance(_) | Self::PrecompilePending(_)
        )
    }

    /// Whether the shader cache permits Play, including compatible caches with optional
    /// pipeline preparation pending.
    pub fn translation_complete(&self) -> bool {
        self.playable()
    }
}

impl std::fmt::Display for PrepareReadiness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready => write!(f, "prepared"),
            Self::Maintenance(detail) => write!(
                f,
                "prepared, with new runtime entries Play will prepare on demand ({detail})"
            ),
            Self::PrecompilePending(detail) => write!(
                f,
                "translated; the optional pipeline prewarm has not finished ({detail})"
            ),
            Self::MissingState => write!(f, "no prepare.state"),
            Self::InvalidState(detail) => {
                write!(f, "prepare.state is not a finished preparation ({detail})")
            }
            Self::MissingSignature => write!(f, "no launcher prepare signature"),
            Self::Stale(detail) => write!(f, "the preparation inputs changed ({detail})"),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn file_sha256(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => sha256_hex(&bytes),
        Err(_) => "missing".into(),
    }
}

/// SHA-256 of a file read in bounded chunks. The boot executable is 160–200 MB, so hashing it
/// must not require a second full copy in memory.
fn file_sha256_streaming(path: &Path) -> String {
    use std::io::Read;

    let Ok(mut file) = fs::File::open(path) else {
        return "missing".into();
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => hasher.update(&buffer[..count]),
            Err(_) => return "missing".into(),
        }
    }
    format!("{:x}", hasher.finalize())
}

/// `size:mtime_ns`, the cheap identity used for the (large) executable. A content hash of a
/// 160–200 MB boot on every Setup resume would not be a cheap no-op.
fn file_identity(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return "missing".into();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}:{mtime}", meta.len())
}

/// `<install>/shader_cache`, where the runtime writes `prepare.state`.
pub fn shader_cache_dir(install_root: &Path) -> PathBuf {
    install_root.join("shader_cache")
}

pub fn prepare_state_path(install_root: &Path) -> PathBuf {
    shader_cache_dir(install_root).join("prepare.state")
}

pub fn prepare_signature_path(install_root: &Path) -> PathBuf {
    shader_cache_dir(install_root).join("prepare.signature.json")
}

/// The executable the preparation inputs describe. Named after the game profile, exactly like
/// [`crate::storage::StorageLayout::native_package_for`] does.
pub fn executable_path(game: GameKind, install_root: &Path) -> PathBuf {
    install_root.join(game.profile().executable)
}

/// The directory the runtime resolves relative `[nvn] pipeline_cache` / `pipeline_keys` against:
/// the Play working directory. XB2 runs from `work/native` (the literal `exefs\<module>` links),
/// XB1, XB3 and XBX from the install root.
pub fn runtime_work_dir(game: GameKind, install_root: &Path) -> PathBuf {
    match game {
        GameKind::Xc2 => install_root.join("work").join("native"),
        GameKind::Xc3 => install_root.to_path_buf(),
        // The XB1 boot runs with the install root as its working directory (see `xb1::boot_plan`),
        // so its `pipeline_keys.bin` and `pipeline_cache.bin` sit beside `xc1_boot`.
        GameKind::Xc1 => install_root.to_path_buf(),
        // The XBX boot uses the same install-root working directory.
        GameKind::Xcx => install_root.to_path_buf(),
    }
}

/// The runtime working directory and the earlier directories whose recorded key-file path still
/// names the same file. A platform whose Play working directory differs from the Linux default
/// passes its own layout explicitly; the legacy entry accepts a signature written before that
/// layout was corrected without accepting a change to the configured key file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareLayout {
    pub work_dir: PathBuf,
    pub legacy_work_dirs: Vec<PathBuf>,
    /// Recorded identity of the shared runtime library the preparation loaded, when the platform
    /// keeps the runtime outside the executable (native Windows). `None` leaves the field empty.
    pub runtime_library: Option<String>,
}

impl PrepareLayout {
    pub fn for_work_dir(work_dir: impl Into<PathBuf>) -> Self {
        Self {
            work_dir: work_dir.into(),
            legacy_work_dirs: Vec::new(),
            runtime_library: None,
        }
    }

    pub fn with_legacy_work_dir(mut self, work_dir: impl Into<PathBuf>) -> Self {
        self.legacy_work_dirs.push(work_dir.into());
        self
    }

    pub fn with_runtime_library(mut self, identity: impl Into<String>) -> Self {
        self.runtime_library = Some(identity.into());
        self
    }
}

fn default_layout(game: GameKind, install_root: &Path) -> PrepareLayout {
    PrepareLayout::for_work_dir(runtime_work_dir(game, install_root))
}

fn ini_value(install_root: &Path, section: &str, key: &str) -> Option<String> {
    let path = install_root.join("nxrt.ini");
    let text = fs::read_to_string(path).ok()?;
    crate::config::writer::Ini::parse(&text).get(section, key)
}

fn bool_value(value: Option<String>, default: bool) -> bool {
    match value.as_deref().map(str::trim) {
        Some("0") | Some("false") | Some("no") | Some("off") => false,
        Some("1") | Some("true") | Some("yes") | Some("on") => true,
        _ => default,
    }
}

fn resolve_relative(work: &Path, install_root: &Path, configured: &str) -> PathBuf {
    let path = Path::new(configured);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let in_work = work.join(path);
    if in_work.exists() {
        return in_work;
    }
    // The runtime's prepare has the same fallback: when run from elsewhere it looks at the install
    // root (the grandparent of `shader_cache/programs.bin`).
    let in_install = install_root.join(path);
    if in_install.exists() {
        return in_install;
    }
    in_work
}

fn configured_value(install_root: &Path, key: &str, default: &str) -> String {
    ini_value(install_root, "nvn", key)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// Resolve the files the runtime reads for preparation, using the same defaults and the same
/// relative-root rule as `nvn_gpl.cpp`, against an explicit working directory.
pub fn prepare_paths_with_work_dir(work: &Path, install_root: &Path) -> (PathBuf, PathBuf) {
    let configured = configured_value(install_root, "pipeline_keys", "pipeline_keys.bin");
    let keys = resolve_relative(work, install_root, &configured);
    let cache_name = configured_value(install_root, "pipeline_cache", "pipeline_cache.bin");
    let cache = resolve_relative(work, install_root, &cache_name);
    (keys, cache)
}

/// Resolve the files the runtime reads for preparation, using the same defaults and the same
/// relative-root rule as `nvn_gpl.cpp`.
pub fn prepare_paths(game: GameKind, install_root: &Path) -> (PathBuf, PathBuf) {
    prepare_paths_with_work_dir(&runtime_work_dir(game, install_root), install_root)
}

/// The identity of the inputs as they are right now.
pub fn prepare_inputs(game: GameKind, install_root: &Path, executable: &Path) -> PrepareInputs {
    prepare_inputs_with_layout(
        game,
        install_root,
        executable,
        &default_layout(game, install_root),
    )
}

/// The identity of the inputs under an explicit runtime working directory.
pub fn prepare_inputs_with_layout(
    _game: GameKind,
    install_root: &Path,
    executable: &Path,
    layout: &PrepareLayout,
) -> PrepareInputs {
    let (keys, cache) = prepare_paths_with_work_dir(&layout.work_dir, install_root);
    let salt = ini_value(install_root, "nvn", "spirv_salt").unwrap_or_default();
    let prepare_cache = bool_value(ini_value(install_root, "nvn", "prepare_cache"), true);
    PrepareInputs {
        version: PREPARE_SIGNATURE_VERSION,
        executable: file_identity(executable),
        executable_sha256: String::new(),
        programs: file_sha256(&install_root.join("shader_cache").join("programs.bin")),
        key_file: file_sha256(&keys),
        key_file_path: keys.to_string_lossy().into_owned(),
        salt,
        pipeline_cache: if cache.is_file() {
            "present".into()
        } else {
            "missing".into()
        },
        prepare_cache,
        runtime_library: layout.runtime_library.clone().unwrap_or_default(),
    }
}

/// The identity to record after a successful prepare. The content hash distinguishes a genuine
/// relink from a timestamp-only rewrite, so a later resume does not ask for preparation the
/// executable does not need.
fn prepare_inputs_recorded_with_layout(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
    layout: &PrepareLayout,
) -> PrepareInputs {
    let mut inputs = prepare_inputs_with_layout(game, install_root, executable, layout);
    if inputs.executable != "missing" {
        inputs.executable_sha256 = file_sha256_streaming(executable);
    }
    inputs
}

/// Path spellings recorded by the pre-layout launcher for the same configured key file. These
/// describe the same file only; a different configured path remains an incompatibility.
fn legacy_key_file_paths(layout: &PrepareLayout, install_root: &Path) -> Vec<String> {
    let configured = configured_value(install_root, "pipeline_keys", "pipeline_keys.bin");
    let path = Path::new(&configured);
    if path.is_absolute() {
        return Vec::new();
    }
    layout
        .legacy_work_dirs
        .iter()
        .map(|work| work.join(path).to_string_lossy().into_owned())
        .collect()
}

/// A recorded executable identity still describes the current file. The `size:mtime_ns` term is
/// the cheap fast path. When only the timestamp differs, the recorded content hash decides: the
/// same bytes are the same prepare input, a different file is a genuine change. A signature from
/// an older launcher has no content hash and keeps the original strict rule.
fn executable_matches(
    recorded: &PrepareInputs,
    current: &PrepareInputs,
    executable: &Path,
) -> bool {
    if recorded.executable == current.executable {
        return true;
    }
    if recorded.executable_sha256.is_empty() {
        return false;
    }
    let recorded_size = recorded.executable.split(':').next().unwrap_or_default();
    let current_size = current.executable.split(':').next().unwrap_or_default();
    if recorded_size != current_size {
        return false;
    }
    file_sha256_streaming(executable) == recorded.executable_sha256
}

/// Every preparation input that is a *compatibility* requirement. The program list and the key
/// file hash are deliberately excluded: Play appends both while it draws, and that growth is
/// prepared on demand by the runtime rather than by a new Setup run.
fn compatibility_inputs_match(
    recorded: &PrepareInputs,
    current: &PrepareInputs,
    executable: &Path,
    legacy_key_file_paths: &[String],
) -> bool {
    let key_path_matches = recorded.key_file_path == current.key_file_path
        || legacy_key_file_paths
            .iter()
            .any(|legacy| legacy == &recorded.key_file_path);
    recorded.version == current.version
        && key_path_matches
        && recorded.salt == current.salt
        && recorded.pipeline_cache == current.pipeline_cache
        && recorded.prepare_cache == current.prepare_cache
        && recorded.runtime_library == current.runtime_library
        && executable_matches(recorded, current, executable)
}

/// The terms of the runtime's `key:` that describe the device, driver, cache identity and
/// preparation scheme. The program and key-file counts are growth terms, not compatibility
/// terms: a new draw recording is not a new GPU. The GPU name can contain spaces, so each value
/// is delimited by the next known term rather than by whitespace.
fn prepare_key_compatibility(key: &str) -> Option<Vec<&str>> {
    let between = |start: &str, end: &str| -> Option<&str> {
        let after = key.find(start)? + start.len();
        let rest = &key[after..];
        let stop = rest.find(end)?;
        Some(&rest[..stop])
    };
    let scheme = between("scheme=", " programs=")?;
    let gpu = between(" gpu=", " driver=")?;
    let driver = between(" driver=", " api=")?;
    let api = between(" api=", " cache=")?;
    let cache = between(" cache=", " salt=")?;
    let salt = key.rsplit_once(" salt=").map(|(_, value)| value)?;
    Some(vec![scheme, gpu, driver, api, cache, salt])
}

fn prepare_key_compatible(recorded: &str, current: &str) -> bool {
    match (
        prepare_key_compatibility(recorded),
        prepare_key_compatibility(current),
    ) {
        (Some(recorded), Some(current)) => recorded == current,
        _ => false,
    }
}

/// True when a persisted pipeline cache should exist but does not. The runtime's own
/// `prepare_state_ready` would say "already ready" and skip rebuilding, so the launcher has to ask
/// for `--force-prepare` in exactly this case (and only when the prepare actually persists).
pub fn pipeline_cache_missing(game: GameKind, install_root: &Path) -> bool {
    pipeline_cache_missing_with_layout(game, install_root, &default_layout(game, install_root))
}

/// [`pipeline_cache_missing`] for an explicit runtime working directory.
pub fn pipeline_cache_missing_with_layout(
    _game: GameKind,
    install_root: &Path,
    layout: &PrepareLayout,
) -> bool {
    if !bool_value(ini_value(install_root, "nvn", "prepare_cache"), true) {
        return false;
    }
    let (_, cache) = prepare_paths_with_work_dir(&layout.work_dir, install_root);
    !cache.is_file()
}

fn read_state_bytes(install_root: &Path) -> Option<Vec<u8>> {
    fs::read(prepare_state_path(install_root)).ok()
}

/// Read and validate only the marker's own fields.
pub fn state_valid(install_root: &Path) -> bool {
    match read_state_bytes(install_root) {
        Some(bytes) => match std::str::from_utf8(&bytes) {
            Ok(text) => PrepareState::parse(text)
                .map(|state| state.is_ready())
                .unwrap_or(false),
            Err(_) => false,
        },
        None => false,
    }
}

fn read_signature(install_root: &Path) -> Option<PrepareSignature> {
    let text = fs::read_to_string(prepare_signature_path(install_root)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Record the current inputs and marker bytes after a prepare run that the runtime reported as
/// successful. Returns the inputs it recorded so the caller can log them. Refuses to stamp a marker
/// that is not internally complete, so a failed or truncated preparation can never acquire a
/// launcher signature that a later resume would trust.
pub fn write_signature(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
) -> Result<PrepareInputs, String> {
    write_signature_with_layout(
        game,
        install_root,
        executable,
        &default_layout(game, install_root),
    )
}

/// [`write_signature`] for an explicit runtime working directory.
pub fn write_signature_with_layout(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
    layout: &PrepareLayout,
) -> Result<PrepareInputs, String> {
    let state = read_state_bytes(install_root).ok_or_else(|| {
        format!(
            "{} does not exist",
            prepare_state_path(install_root).display()
        )
    })?;
    let text = std::str::from_utf8(&state).map_err(|_| "prepare.state is not UTF-8".to_string())?;
    let parsed = PrepareState::parse(text).map_err(|error| format!("prepare.state: {error}"))?;
    if !parsed.is_ready() {
        return Err(format!(
            "prepare.state is not a finished preparation (complete {}, failed {}, prepared {}/{}, missing {})",
            parsed.complete, parsed.failed, parsed.prepared, parsed.programs, parsed.missing
        ));
    }
    let inputs = prepare_inputs_recorded_with_layout(game, install_root, executable, layout);
    let signature = PrepareSignature {
        version: PREPARE_SIGNATURE_VERSION,
        state_sha256: sha256_hex(&state),
        state_key: parsed.key.clone(),
        inputs: inputs.clone(),
    };
    let path = prepare_signature_path(install_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&signature)
        .map_err(|error| format!("could not serialize the prepare signature: {error}"))?;
    text.push('\n');
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    // A successful pass supersedes any earlier failure record.
    clear_failure(install_root)?;
    Ok(inputs)
}

pub fn prepare_failure_path(install_root: &Path) -> PathBuf {
    shader_cache_dir(install_root).join("prepare.failure.json")
}

/// Record that the optional prewarm failed for the current inputs. The caller keeps the failure
/// non-fatal; the record turns the resulting `MissingState`/`Stale` into `PrecompilePending`: the
/// translation is complete, the prewarm is pending, Play is not blocked and a retry is bounded.
pub fn write_failure(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
    reason: &str,
) -> Result<(), String> {
    write_failure_with_layout(
        game,
        install_root,
        executable,
        reason,
        &default_layout(game, install_root),
    )
}

/// [`write_failure`] for an explicit runtime working directory.
pub fn write_failure_with_layout(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
    reason: &str,
    layout: &PrepareLayout,
) -> Result<(), String> {
    let failure = PrepareFailure {
        version: PREPARE_FAILURE_VERSION,
        reason: reason.to_string(),
        inputs: prepare_inputs_recorded_with_layout(game, install_root, executable, layout),
    };
    let path = prepare_failure_path(install_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&failure)
        .map_err(|error| format!("could not serialize the prepare failure: {error}"))?;
    text.push('\n');
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    Ok(())
}

pub fn read_failure(install_root: &Path) -> Option<PrepareFailure> {
    let text = fs::read_to_string(prepare_failure_path(install_root)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Remove the optional-failure record. The next readiness check uses the real marker/signature
/// state again, and the next Setup run may attempt the prewarm.
pub fn clear_failure(install_root: &Path) -> Result<bool, String> {
    match fs::remove_file(prepare_failure_path(install_root)) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "could not remove {}: {error}",
            prepare_failure_path(install_root).display()
        )),
    }
}

/// Every input the failed attempt consumed, including the program and key-file contents. A change
/// to any of them is a different attempt, so the pending state no longer describes the current
/// installation and Setup may try again.
fn failure_matches(
    failure: &PrepareFailure,
    current: &PrepareInputs,
    executable: &Path,
    legacy_key_file_paths: &[String],
) -> bool {
    // The optional-pass record describes a preparation attempt, not a translation. Play appending
    // programs or pipeline keys after the attempt is growth: the same compatibility inputs still
    // describe the installation, and the runtime prepares the new entries on launch. Only a
    // deleted program list or key file is a missing artifact that invalidates the record.
    compatibility_inputs_match(&failure.inputs, current, executable, legacy_key_file_paths)
        && failure.version == PREPARE_FAILURE_VERSION
        && (current.programs != "missing" || failure.inputs.programs == "missing")
        && (current.key_file != "missing" || failure.inputs.key_file == "missing")
}

/// The complete readiness decision used by the Setup resume/artifact gate.
pub fn readiness(game: GameKind, install_root: &Path, executable: &Path) -> PrepareReadiness {
    readiness_with_layout(
        game,
        install_root,
        executable,
        &default_layout(game, install_root),
    )
}

/// [`readiness`] for an explicit runtime working directory.
pub fn readiness_with_layout(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
    layout: &PrepareLayout,
) -> PrepareReadiness {
    let raw = readiness_raw_with_layout(game, install_root, executable, layout);
    if raw.playable() {
        return raw;
    }
    // A failed optional pass leaves no finished marker (or a stale one). When the recorded failure
    // names the same inputs, report `PrecompilePending` instead of a permanent blocker.
    if let Some(failure) = read_failure(install_root) {
        let current = prepare_inputs_with_layout(game, install_root, executable, layout);
        let legacy = legacy_key_file_paths(layout, install_root);
        if failure_matches(&failure, &current, executable, &legacy) {
            return PrepareReadiness::PrecompilePending(failure.reason);
        }
    }
    raw
}

fn readiness_raw_with_layout(
    game: GameKind,
    install_root: &Path,
    executable: &Path,
    layout: &PrepareLayout,
) -> PrepareReadiness {
    let Some(bytes) = read_state_bytes(install_root) else {
        return PrepareReadiness::MissingState;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return PrepareReadiness::InvalidState("the marker is not UTF-8".into());
    };
    let state = match PrepareState::parse(text) {
        Ok(state) => state,
        Err(error) => return PrepareReadiness::InvalidState(error.to_string()),
    };
    let current = prepare_inputs_with_layout(game, install_root, executable, layout);
    let legacy = legacy_key_file_paths(layout, install_root);
    if !state.is_ready() {
        // A signature that recorded this installation still governs compatibility. A device or
        // scheme change stays Stale even when the runtime wrote an empty marker; an empty marker
        // for the same identity is only the optional prewarm having nothing to build.
        if let Some(signature) = read_signature(install_root) {
            if signature.version != PREPARE_SIGNATURE_VERSION {
                return PrepareReadiness::Stale(format!(
                    "signature version {} (expected {PREPARE_SIGNATURE_VERSION})",
                    signature.version
                ));
            }
            if !compatibility_inputs_match(&signature.inputs, &current, executable, &legacy) {
                return PrepareReadiness::Stale(describe_input_change(
                    &signature.inputs,
                    &current,
                    executable,
                ));
            }
            if signature.state_sha256 != sha256_hex(&bytes) {
                if signature.state_key.is_empty() {
                    return PrepareReadiness::Stale(
                        "prepare.state was rewritten after the signature, and the older signature does not record the runtime preparation identity"
                            .into(),
                    );
                }
                if !prepare_key_compatible(&signature.state_key, &state.key) {
                    return PrepareReadiness::Stale(
                        "the runtime preparation identity changed (GPU, driver, pipeline-cache UUID, scheme or salt)"
                            .into(),
                    );
                }
            }
        }
        if state.is_finished_but_empty() {
            return PrepareReadiness::PrecompilePending(
                "the optional preparation ran but built no pipelines; the runtime prepares them on launch"
                    .into(),
            );
        }
        return PrepareReadiness::InvalidState(format!(
            "complete {}, failed {}, prepared {}/{}, missing {}",
            state.complete, state.failed, state.prepared, state.programs, state.missing
        ));
    }
    let Some(signature) = read_signature(install_root) else {
        return PrepareReadiness::MissingSignature;
    };
    if signature.version != PREPARE_SIGNATURE_VERSION {
        return PrepareReadiness::Stale(format!(
            "signature version {} (expected {PREPARE_SIGNATURE_VERSION})",
            signature.version
        ));
    }
    let state_sha = sha256_hex(&bytes);
    if !compatibility_inputs_match(&signature.inputs, &current, executable, &legacy) {
        return PrepareReadiness::Stale(describe_input_change(
            &signature.inputs,
            &current,
            executable,
        ));
    }
    let records_missing = (current.programs == "missing" && signature.inputs.programs != "missing")
        || (current.key_file == "missing" && signature.inputs.key_file != "missing");
    if signature.state_sha256 != state_sha {
        // The runtime rewrote the marker after the launcher stamped it. That is normal after a
        // Play session prepared the shader programs and pipeline keys it discovered. It is a
        // genuine incompatibility only when the runtime's own device/driver/cache identity or
        // preparation scheme changed.
        if signature.state_key.is_empty() {
            // A signature from an older launcher did not record the runtime's own identity, so a
            // rewrite cannot be classified as growth. Keep the strict rule rather than guess.
            return PrepareReadiness::Stale(
                "prepare.state was rewritten after the signature, and the older signature does not record the runtime preparation identity"
                    .into(),
            );
        }
        if !prepare_key_compatible(&signature.state_key, &state.key) {
            return PrepareReadiness::Stale(
                "the runtime preparation identity changed (GPU, driver, pipeline-cache UUID, scheme or salt)"
                    .into(),
            );
        }
        if records_missing {
            return PrepareReadiness::Stale(
                "programs.bin or pipeline_keys.bin is missing; the shader records must be prepared again"
                    .into(),
            );
        }
        return PrepareReadiness::Maintenance(
            "the runtime prepared new shader or pipeline data after Setup wrote its signature"
                .into(),
        );
    }
    if signature.inputs.programs != current.programs
        || signature.inputs.key_file != current.key_file
    {
        // A deleted program list or key file is not growth: the runtime would have to rebuild the
        // records the preparation promised. Only an added or changed file is prepared on demand.
        if records_missing {
            return PrepareReadiness::Stale(
                "programs.bin or pipeline_keys.bin is missing; the shader records must be prepared again"
                    .into(),
            );
        }
        return PrepareReadiness::Maintenance(
            "new shader programs or pipeline keys appeared after the last preparation".into(),
        );
    }
    PrepareReadiness::Ready
}

/// [`readiness`] with the executable derived from the game profile.
pub fn readiness_for_install(game: GameKind, install_root: &Path) -> PrepareReadiness {
    readiness(game, install_root, &executable_path(game, install_root))
}

fn describe_input_change(
    recorded: &PrepareInputs,
    current: &PrepareInputs,
    executable: &Path,
) -> String {
    let mut changed = Vec::new();
    if !executable_matches(recorded, current, executable) {
        changed.push("executable");
    }
    if recorded.programs != current.programs {
        changed.push("programs.bin");
    }
    if recorded.key_file != current.key_file || recorded.key_file_path != current.key_file_path {
        changed.push("pipeline_keys.bin");
    }
    if recorded.salt != current.salt {
        changed.push("spirv_salt");
    }
    if recorded.pipeline_cache != current.pipeline_cache {
        changed.push("pipeline_cache.bin");
    }
    if recorded.prepare_cache != current.prepare_cache {
        changed.push("prepare_cache");
    }
    if recorded.runtime_library != current.runtime_library {
        if recorded.runtime_library.is_empty() {
            changed.push("runtime library identity (not recorded by the older signature)");
        } else {
            changed.push("runtime library identity");
        }
    }
    if changed.is_empty() {
        "the signature no longer matches".into()
    } else {
        changed.join(", ")
    }
}

/// Remove the runtime marker and the launcher signature. The next `--prepare-shaders` therefore
/// rebuilds for the current executable instead of reusing a marker the previous one wrote. Never
/// touches the `.spv` cache, `results.tsv`, `programs.bin`, the pipeline keys or the persisted
/// pipeline cache.
pub fn invalidate(install_root: &Path) -> Result<bool, String> {
    let mut removed = false;
    for path in [
        prepare_state_path(install_root),
        prepare_signature_path(install_root),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => removed = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not remove {}: {error}", path.display())),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-prepare-signature-{}-{tag}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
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

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    const GOOD_STATE: &str = "key: scheme=4 programs=2 rasters=2 keys=0123456789abcdef keyrecords=7 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 2\nprepared: 2\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n";

    fn installed(tag: &str) -> (TempDir, PathBuf) {
        let root = TempDir::new(tag);
        let exe = root.path().join("xc2_boot");
        write(&exe, b"\x7fELFfixture");
        write(
            &root.path().join("shader_cache/programs.bin"),
            b"MPRPRG01\x00\x00\x00\x00\x00\x00\x00\x00",
        );
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE.as_bytes(),
        );
        write(&root.path().join("nxrt.ini"), b"[nvn]\nprepare_cache = 1\n");
        (root, exe)
    }

    #[test]
    fn a_complete_marker_with_a_failed_or_empty_preparation_is_rejected() {
        let mut state = PrepareState::parse(GOOD_STATE).unwrap();
        assert!(state.is_ready());
        state.failed = 1;
        assert!(!state.is_ready());
        state.failed = 0;
        state.prepared = 0;
        state.missing = 2;
        assert!(!state.is_ready());
        state.prepared = 1;
        state.missing = 0;
        assert!(!state.is_ready(), "prepared + missing must cover programs");
        state.prepared = 1;
        state.missing = 1;
        state.complete = false;
        assert!(!state.is_ready());
    }

    #[test]
    fn a_failed_whole_only_pass_is_rejected_when_the_runtime_reports_one() {
        let state = PrepareState::parse(&format!(
            "{GOOD_STATE}whole: 3\nwhole_prepared: 1\nwhole_missing: 1\nwhole_failed: 1\n"
        ))
        .unwrap();
        assert!(!state.is_ready(), "a failed whole pass is not finished");
        let state = PrepareState::parse(&format!(
            "{GOOD_STATE}whole: 3\nwhole_prepared: 3\nwhole_missing: 0\nwhole_failed: 0\n"
        ))
        .unwrap();
        assert!(state.is_ready());
        // Every whole-only record may legitimately name a shader the cache does not have: that is
        // an unknown pipeline the draw discovers, accounted for as missing, not a failed run.
        let state = PrepareState::parse(&format!(
            "{GOOD_STATE}whole: 3\nwhole_prepared: 0\nwhole_missing: 3\nwhole_failed: 0\n"
        ))
        .unwrap();
        assert!(state.is_ready());
        // But a set the counts do not cover is not finished.
        let state = PrepareState::parse(&format!(
            "{GOOD_STATE}whole: 3\nwhole_prepared: 1\nwhole_missing: 1\nwhole_failed: 0\n"
        ))
        .unwrap();
        assert!(!state.is_ready());
        // A truncated whole block is malformed, never silently treated as absent.
        let state = PrepareState::parse(&format!("{GOOD_STATE}whole: 3\n")).unwrap();
        assert!(!state.is_ready());
    }

    #[test]
    fn a_marker_without_the_runtime_terms_or_counts_is_malformed() {
        assert!(
            PrepareState::parse("key: scheme=3 programs=1\nprograms: 1\ncomplete: 1\n").is_err()
        );
        assert!(PrepareState::parse(
            "key: scheme=3 gpu=x driver=1 api=2 cache=c salt=\nprograms: 1\nprepared: 1\ncomplete: 1\n"
        )
        .is_err());
        assert!(PrepareState::parse(
            "key: scheme=3 gpu=x driver=1 api=2 cache=c salt=\nprograms: 1\nprepared: 1\nmissing: 0\nfailed: 0\ncomplete: maybe\n"
        )
        .is_err());
    }

    #[test]
    fn readiness_needs_the_signature_and_the_current_inputs() {
        let (root, exe) = installed("readiness");
        assert_eq!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::MissingSignature
        );
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert_eq!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::Ready
        );

        // A new key file (Play appended a draw) is cache growth, not a broken installation. The
        // runtime prepares the new entries itself during the next launch.
        write(
            &root.path().join("work/native/pipeline_keys.bin"),
            b"NXPKEYS2more",
        );
        let growth = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(matches!(growth, PrepareReadiness::Maintenance(_)));
        assert!(growth.playable());
        assert!(!growth.is_ready());
        // Stamping the current growth makes the artifact complete again.
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());

        // A salt change is a translator input change and needs a real preparation run.
        write(
            &root.path().join("nxrt.ini"),
            b"[nvn]\nprepare_cache = 1\nspirv_salt = new\n",
        );
        assert!(matches!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::Stale(detail) if detail.contains("spirv_salt")
        ));
    }

    #[test]
    fn a_failed_prewarm_is_playable_through_growth_but_not_a_missing_artifact() {
        let (root, exe) = installed("precompile-pending");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());

        // A crashed or timed-out optional pass leaves no current marker. The launcher records the
        // attempt; readiness then reports `PrecompilePending` instead of a permanent block.
        invalidate(root.path()).unwrap();
        write_failure(
            GameKind::Xc2,
            root.path(),
            &exe,
            "the optional prewarm crashed",
        )
        .unwrap();
        let pending = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(
            matches!(&pending, PrepareReadiness::PrecompilePending(detail) if detail.contains("crashed")),
            "{pending:?}"
        );
        assert!(pending.playable());
        assert!(pending.translation_complete());
        assert!(!pending.is_ready());

        // A different program list after a Play session is growth, not a different failed attempt:
        // the optional prewarm stays pending and Play must not be blocked.
        write(
            &root.path().join("shader_cache/programs.bin"),
            b"MPRPRG01-changed",
        );
        let grown = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(
            matches!(&grown, PrepareReadiness::PrecompilePending(detail) if detail.contains("crashed")),
            "{grown:?}"
        );
        assert!(grown.playable());
        // A deleted program list is a missing artifact, not growth: the shader records must be
        // prepared again before Play is claimed.
        fs::remove_file(root.path().join("shader_cache/programs.bin")).unwrap();
        let missing = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(!missing.playable(), "{missing:?}");

        // A successful pass supersedes the failure record.
        write(
            &root.path().join("shader_cache/programs.bin"),
            b"MPRPRG01\x00\x00\x00\x00\x00\x00\x00\x00",
        );
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE.as_bytes(),
        );
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(read_failure(root.path()).is_none());
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());
    }

    #[test]
    fn an_empty_optional_preparation_is_pending_not_invalid() {
        let (root, exe) = installed("empty-prepare");
        // A finished marker that built no pipelines because every recorded program was missing from
        // the translated cache is a pending optional prewarm, not a broken installation.
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE
                .replace("prepared: 2\nmissing: 0", "prepared: 0\nmissing: 2")
                .as_bytes(),
        );
        let pending = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(
            matches!(&pending, PrepareReadiness::PrecompilePending(detail) if detail.contains("built no pipelines")),
            "{pending:?}"
        );
        assert!(pending.playable());
        assert!(!pending.is_ready());
        // A genuinely truncated marker is still invalid.
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE.replace("complete: 1", "complete: 0").as_bytes(),
        );
        assert!(!readiness(GameKind::Xc2, root.path(), &exe).playable());
    }

    #[test]
    fn a_windows_install_root_key_file_is_play_growth() {
        let (root, exe) = installed("windows-root-keys");
        let layout = PrepareLayout::for_work_dir(root.path())
            .with_legacy_work_dir(root.path().join("work/native"));
        write_signature_with_layout(GameKind::Xc2, root.path(), &exe, &layout).unwrap();
        let recorded = read_signature(root.path()).unwrap();
        assert_eq!(
            recorded.inputs.key_file_path,
            root.path().join("pipeline_keys.bin").to_string_lossy()
        );
        assert!(readiness_with_layout(GameKind::Xc2, root.path(), &exe, &layout).is_ready());

        // Play creates the key file in the Windows install-root working directory and rewrites the
        // marker for the same device, driver and cache identity.
        write(&root.path().join("pipeline_keys.bin"), b"NXPKEYS2play");
        let growth = readiness_with_layout(GameKind::Xc2, root.path(), &exe, &layout);
        assert!(
            matches!(growth, PrepareReadiness::Maintenance(_)),
            "{growth:?}"
        );
        assert!(growth.playable());
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE
                .replace("programs=2 rasters=2", "programs=3 rasters=2")
                .replace("keyrecords=7", "keyrecords=9")
                .replace("keys=0123456789abcdef", "keys=ffffffffffffffff")
                .replace("programs: 2\nprepared: 2", "programs: 3\nprepared: 3")
                .as_bytes(),
        );
        let rewritten = readiness_with_layout(GameKind::Xc2, root.path(), &exe, &layout);
        assert!(
            matches!(rewritten, PrepareReadiness::Maintenance(_)),
            "{rewritten:?}"
        );
        assert!(rewritten.playable());
    }

    #[test]
    fn a_legacy_windows_key_file_path_is_accepted_only_for_the_same_file() {
        let (root, exe) = installed("windows-legacy-key-path");
        let legacy = PrepareLayout::for_work_dir(root.path().join("work/native"));
        write_signature_with_layout(GameKind::Xc2, root.path(), &exe, &legacy).unwrap();
        assert!(read_signature(root.path())
            .unwrap()
            .inputs
            .key_file_path
            .ends_with("work/native/pipeline_keys.bin"));
        write(&root.path().join("pipeline_keys.bin"), b"NXPKEYS2play");
        let fixed = PrepareLayout::for_work_dir(root.path())
            .with_legacy_work_dir(root.path().join("work/native"));
        let grown = readiness_with_layout(GameKind::Xc2, root.path(), &exe, &fixed);
        assert!(
            matches!(grown, PrepareReadiness::Maintenance(_)),
            "{grown:?}"
        );
        assert!(grown.playable());
        let plain = PrepareLayout::for_work_dir(root.path());
        let stale = readiness_with_layout(GameKind::Xc2, root.path(), &exe, &plain);
        assert!(matches!(stale, PrepareReadiness::Stale(_)), "{stale:?}");
        // Changing the configured key file is a real key-path change, not the legacy alias.
        write(
            &root.path().join("nxrt.ini"),
            b"[nvn]\nprepare_cache = 1\npipeline_keys = other_keys.bin\n",
        );
        write(&root.path().join("other_keys.bin"), b"NXPKEYS2other");
        let changed = readiness_with_layout(GameKind::Xc2, root.path(), &exe, &fixed);
        assert!(
            matches!(&changed, PrepareReadiness::Stale(detail) if detail.contains("pipeline_keys.bin")),
            "{changed:?}"
        );
        assert!(!changed.playable());
    }

    #[test]
    fn a_missing_key_file_stays_stale_after_a_marker_rewrite() {
        let (root, exe) = installed("missing-after-rewrite");
        write(
            &root.path().join("work/native/pipeline_keys.bin"),
            b"NXPKEYS2setup",
        );
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE
                .replace("programs=2 rasters=2", "programs=3 rasters=2")
                .as_bytes(),
        );
        fs::remove_file(root.path().join("work/native/pipeline_keys.bin")).unwrap();
        let missing = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(
            matches!(&missing, PrepareReadiness::Stale(detail) if detail.contains("missing")),
            "{missing:?}"
        );
        assert!(!missing.playable());
    }

    #[test]
    fn a_runtime_rewrite_for_the_same_device_is_incremental() {
        let (root, exe) = installed("runtime-growth");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());
        // The runtime finished a Play session and stamped a marker with more programs and a new
        // key-file build set on the same GPU, driver and cache identity.
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE
                .replace("programs=2 rasters=2", "programs=5 rasters=2")
                .replace("keyrecords=7", "keyrecords=9")
                .replace("keys=0123456789abcdef", "keys=ffffffffffffffff")
                .replace("programs: 2\nprepared: 2", "programs: 5\nprepared: 5")
                .as_bytes(),
        );
        write(
            &root.path().join("shader_cache/programs.bin"),
            b"MPRPRG01-new-programs",
        );
        let growth = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(
            matches!(&growth, PrepareReadiness::Maintenance(detail) if detail.contains("runtime prepared")),
            "{growth:?}"
        );
        assert!(growth.playable());
        // The translated cache and the pipeline keys are untouched by this decision.
        assert!(root.path().join("shader_cache/programs.bin").is_file());
    }

    #[test]
    fn a_deleted_program_or_key_file_is_not_growth() {
        for name in ["shader_cache/programs.bin", "work/native/pipeline_keys.bin"] {
            let (root, exe) = installed("deleted-records");
            // Record a key file beside the program list, then remove the record under test.
            write(
                &root.path().join("work/native/pipeline_keys.bin"),
                b"NXPKEYS2setup",
            );
            write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
            assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());
            fs::remove_file(root.path().join(name)).unwrap();
            let missing = readiness(GameKind::Xc2, root.path(), &exe);
            assert!(
                matches!(&missing, PrepareReadiness::Stale(detail) if detail.contains("missing")),
                "{name}: {missing:?}"
            );
            assert!(!missing.playable(), "{name}");
        }
    }

    #[test]
    fn a_device_change_in_the_marker_requires_preparation() {
        let (root, exe) = installed("rewrite");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE.replace("gpu=GPU", "gpu=OTHER-GPU").as_bytes(),
        );
        let changed = readiness(GameKind::Xc2, root.path(), &exe);
        assert!(
            matches!(changed, PrepareReadiness::Stale(ref detail) if detail.contains("identity")),
            "{changed:?}"
        );
        assert!(!changed.playable());
    }

    #[test]
    fn a_signature_never_accepts_a_truncated_or_failed_marker() {
        let (root, exe) = installed("truncated");
        write(
            &root.path().join("shader_cache/prepare.state"),
            GOOD_STATE.replace("complete: 1", "complete: 0").as_bytes(),
        );
        assert!(write_signature(GameKind::Xc2, root.path(), &exe).is_err());
        assert!(!prepare_signature_path(root.path()).exists());
        // The old signature (if any) is not trusted either: the marker is invalid on its own.
        assert!(matches!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::MissingSignature | PrepareReadiness::InvalidState(_)
        ));
    }

    #[test]
    fn a_missing_persisted_cache_asks_for_a_forced_prepare() {
        let (root, exe) = installed("cache");
        write(
            &root.path().join("work/native/pipeline_cache.bin"),
            b"cache",
        );
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());
        assert!(!pipeline_cache_missing(GameKind::Xc2, root.path()));
        fs::remove_file(root.path().join("work/native/pipeline_cache.bin")).unwrap();
        assert!(matches!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::Stale(detail) if detail.contains("pipeline_cache")
        ));
        assert!(pipeline_cache_missing(GameKind::Xc2, root.path()));
        // A prepare that does not persist must not be forced into a rebuild loop.
        write(&root.path().join("nxrt.ini"), b"[nvn]\nprepare_cache = 0\n");
        assert!(!pipeline_cache_missing(GameKind::Xc2, root.path()));
    }

    #[test]
    fn a_timestamp_only_rewrite_keeps_the_preparation_current() {
        let (root, exe) = installed("timestamp");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());

        // Rewriting the same bytes (a copy, a timestamp restoration after a deterministic relink)
        // changes `size:mtime_ns` but not the content the runtime prepared for.
        let bytes = fs::read(&exe).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        fs::write(&exe, &bytes).unwrap();
        let current = prepare_inputs(GameKind::Xc2, root.path(), &exe);
        let recorded = read_signature(root.path()).unwrap().inputs;
        assert_ne!(recorded.executable, current.executable);
        assert!(readiness(GameKind::Xc2, root.path(), &exe).is_ready());
    }

    #[test]
    fn a_genuine_executable_change_is_stale_even_at_the_same_size() {
        let (root, exe) = installed("content");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        let size = fs::metadata(&exe).unwrap().len();
        let mut bytes = fs::read(&exe).unwrap();
        bytes[0] ^= 0xff;
        fs::write(&exe, bytes).unwrap();
        assert_eq!(fs::metadata(&exe).unwrap().len(), size);
        assert!(matches!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::Stale(detail) if detail.contains("executable")
        ));
    }

    #[test]
    fn an_older_signature_without_a_content_hash_stays_strict() {
        let (root, exe) = installed("legacy-signature");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        // Replace the signature with the pre-content-hash shape: the recorded executable identity
        // is the only exe term, so a timestamp change must still invalidate it.
        let mut signature = read_signature(root.path()).unwrap();
        signature.inputs.executable_sha256.clear();
        let text = serde_json::to_string_pretty(&signature).unwrap();
        fs::write(prepare_signature_path(root.path()), text + "\n").unwrap();

        let bytes = fs::read(&exe).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        fs::write(&exe, bytes).unwrap();
        assert!(matches!(
            readiness(GameKind::Xc2, root.path(), &exe),
            PrepareReadiness::Stale(detail) if detail.contains("executable")
        ));
    }

    #[test]
    fn invalidation_removes_only_the_two_launcher_visible_markers() {
        let (root, exe) = installed("invalidate");
        write_signature(GameKind::Xc2, root.path(), &exe).unwrap();
        assert!(invalidate(root.path()).unwrap());
        assert!(!prepare_state_path(root.path()).exists());
        assert!(!prepare_signature_path(root.path()).exists());
        assert!(!invalidate(root.path()).unwrap());
        // The translated cache and the pipeline keys are never touched.
        assert!(root.path().join("shader_cache/programs.bin").is_file());
        // The launcher never invents a device fingerprint: the runtime's key carries the device
        // identity and a rewritten marker is caught by the state hash.
        assert!(!root.path().join("shader_cache/device.state").exists());
    }

    #[test]
    fn xb3_prepare_paths_resolve_against_the_install_root_not_work_native() {
        let (root, _) = installed("xb3");
        write(&root.path().join("pipeline_keys.bin"), b"NXPKEYS2root");
        let (keys, cache) = prepare_paths(GameKind::Xc3, root.path());
        assert_eq!(keys, root.path().join("pipeline_keys.bin"));
        assert_eq!(cache, root.path().join("pipeline_cache.bin"));
    }

    #[test]
    fn a_compute_pass_is_accounted_for_when_the_runtime_writes_it() {
        let ready = PrepareState::parse(&format!(
            "{GOOD_STATE}compute: 2\ncompute_prepared: 1\ncompute_missing: 1\ncompute_failed: 0\n"
        ))
        .unwrap();
        assert!(ready.is_ready());
        let failed = PrepareState::parse(&format!(
            "{GOOD_STATE}compute: 2\ncompute_prepared: 1\ncompute_missing: 1\ncompute_failed: 1\n"
        ))
        .unwrap();
        assert!(!failed.is_ready());
        let uncovered = PrepareState::parse(&format!(
            "{GOOD_STATE}compute: 2\ncompute_prepared: 1\ncompute_missing: 0\ncompute_failed: 0\n"
        ))
        .unwrap();
        assert!(!uncovered.is_ready());
        // A truncated block is malformed, never silently ignored.
        let truncated = PrepareState::parse(&format!("{GOOD_STATE}compute: 2\n")).unwrap();
        assert!(!truncated.is_ready());
        // A marker without the block (an older runtime) keeps the older rule.
        let older = PrepareState::parse(GOOD_STATE).unwrap();
        assert!(older.is_ready());

        // A compute-only preparation has no part programs and no whole-only records; the compute pass is the set.
        let compute_only = PrepareState::parse(
            "key: scheme=5 programs=0 rasters=1 keys=0123456789abcdef keyrecords=1 whole=0 compute=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
             programs: 0\nprepared: 0\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n\
             compute: 1\ncompute_prepared: 1\ncompute_missing: 0\ncompute_failed: 0\n",
        )
        .unwrap();
        assert!(compute_only.is_ready());
    }

    #[test]
    fn xcx_prepare_paths_follow_the_install_root_working_directory() {
        let (root, _) = installed("xcx");
        write(&root.path().join("pipeline_keys.bin"), b"NXPKEYS2root");
        let (keys, cache) = prepare_paths(GameKind::Xcx, root.path());
        assert_eq!(keys, root.path().join("pipeline_keys.bin"));
        assert_eq!(cache, root.path().join("pipeline_cache.bin"));
        // The XBX boot runs from the install root, so the prefill watches the same file Play
        // appends and the preparation reads.
        assert!(!keys.starts_with(root.path().join("work")));
    }

    #[test]
    fn xb1_prepare_paths_follow_the_install_root_working_directory() {
        let (root, _) = installed("xb1");
        write(&root.path().join("pipeline_keys.bin"), b"NXPKEYS2root");
        let (keys, cache) = prepare_paths(GameKind::Xc1, root.path());
        assert_eq!(keys, root.path().join("pipeline_keys.bin"));
        assert_eq!(cache, root.path().join("pipeline_cache.bin"));
        // The XB1 boot runs from the install root, so a key file placed there is the one the
        // runtime appends; the XB2 work folder is not involved.
        assert!(!keys.starts_with(root.path().join("work")));
    }

    #[test]
    fn a_whole_only_preparation_with_no_part_programs_is_finished() {
        let state = PrepareState::parse(
            "key: scheme=4 programs=0 rasters=1 keys=0123456789abcdef keyrecords=2 gpu=GPU driver=1 api=2 cache=abc salt=\n\
             programs: 0\nprepared: 0\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n\
             whole: 2\nwhole_prepared: 1\nwhole_missing: 1\nwhole_failed: 0\n",
        )
        .unwrap();
        assert!(state.is_ready());
        // Without any whole record the same counts describe an empty, unfinished pass.
        let empty = PrepareState::parse(
            "key: scheme=4 programs=0 rasters=1 keys=0123456789abcdef keyrecords=0 gpu=GPU driver=1 api=2 cache=abc salt=\n\
             programs: 0\nprepared: 0\nmissing: 0\nfailed: 0\nseconds: 0.1\ncomplete: 1\n",
        )
        .unwrap();
        assert!(!empty.is_ready());
    }
}
