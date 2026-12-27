// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared archive shader translation and cache validation for the profile RomFS archives
//! (`bf2.ard` for XC2, `bf3.ard` for XC3 and `sts.ard` for XBX), plus the archive-less XB1 cache
//! path.
//!
//! The module builds the command lines for the payload's
//! `build_cache.py`/`extract_embedded.py`/`patch_ds_samplers.py`, extracts the archive's embedded
//! code/control blocks, translates them with the selected harness and validates the `.spv` cache,
//! `results.tsv`, programs and stamp. The Linux and native Windows targets share these commands
//! and checks; each platform chooses the harness executable it runs (ELF on Linux,
//! `spirv_harness.exe` on Windows).
//!
//! Cache validation is incremental. A changed translator input invalidates cached translations,
//! while an archive identity change refreshes translations in place. XC3 reconciles and audits
//! stage-mismatched control records against the census. On Windows, a changed package shader
//! repair-policy identity runs the shaders step once without discarding translations whose
//! translator identity is unchanged, and a legacy Windows stamp that recorded only the harness
//! file identity is adopted once and migrated to the manifest source identity. The explicit
//! Rebuild Shader Cache action is [`reset_translated_cache`].
//!
//! The module never spawns a process. The orchestrator owns the [`CommandRunner`], so the same
//! command builders can be exercised hermetically with a fake runner.
//!
//! [`CommandRunner`]: super::native_link::CommandRunner

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::native_link::AdapterCommand;

/// Directories inside the upstream payload that hold the archive translation scripts. The
/// reference moved from `tools/shader/cache` to `tools/shader-cache`; both are accepted.
pub const SHADER_CACHE_TOOL_DIRS: [&str; 2] = ["tools/shader/cache", "tools/shader-cache"];

pub const BUILD_CACHE_SCRIPT: &str = "build_cache.py";
pub const EXTRACT_EMBEDDED_SCRIPT: &str = "extract_embedded.py";
pub const ARD_INDEX_SCRIPT: &str = "ard_index.py";
pub const PATCH_DS_SAMPLERS_SCRIPT: &str = "patch_ds_samplers.py";

/// Current stamp schema. Bump when the translation inputs recorded here change.
///
/// `version: 3` records the harness cache identity from its generated manifest
/// (`contract:source_digest`) instead of the apphost's `size:mtime`. The digest covers the
/// translator sources, the Ampere decoder, the applied patches and the pinned dependencies, so a
/// translator change invalidates every cached block while an equivalent rebuild with another
/// compatible .NET 10 SDK does not: rebuild timestamps, PDB content and archive compression are
/// not translation inputs. When a harness manifest is unavailable, the legacy ELF uses its
/// installed file's `size:mtime_ns` identity. The archive's own name, size and mtime are recorded
/// in the same stamp but are not translator inputs: a change there may reuse every translation
/// whose code hash is still present.
pub const SHADER_STAMP_VERSION: u32 = 3;

/// One script directory inside the payload (`<payload>/tools/shader-cache` or the legacy
/// `<payload>/tools/shader/cache`). `payload_root` is the child working directory, which is what
/// the reference engine uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveShaderTools {
    pub payload_root: PathBuf,
    pub shader_dir: PathBuf,
}

impl ArchiveShaderTools {
    /// Resolve the first script directory that carries `build_cache.py`. A payload without one is
    /// reported by the caller as a concrete missing-script failure, never guessed.
    pub fn resolve(payload_root: &Path) -> Option<Self> {
        for relative in SHADER_CACHE_TOOL_DIRS {
            let shader_dir = payload_root.join(relative);
            if shader_dir.join(BUILD_CACHE_SCRIPT).is_file() {
                return Some(Self {
                    payload_root: payload_root.to_path_buf(),
                    shader_dir,
                });
            }
        }
        None
    }

    pub fn build_cache(&self) -> PathBuf {
        self.shader_dir.join(BUILD_CACHE_SCRIPT)
    }

    pub fn extract_embedded(&self) -> PathBuf {
        self.shader_dir.join(EXTRACT_EMBEDDED_SCRIPT)
    }

    pub fn ard_index(&self) -> PathBuf {
        self.shader_dir.join(ARD_INDEX_SCRIPT)
    }

    /// `tools/shader/patch_ds_samplers.py` (not inside the cache tool directory).
    pub fn patch_ds_samplers(&self) -> PathBuf {
        self.payload_root
            .join("tools")
            .join("shader")
            .join(PATCH_DS_SAMPLERS_SCRIPT)
    }

    /// `python -u <script> ...`, run from the payload root exactly like the reference engine.
    fn python_command(&self, python: &Path, script: PathBuf, args: Vec<String>) -> AdapterCommand {
        let mut full = vec!["-u".to_string(), script.to_string_lossy().into_owned()];
        full.extend(args);
        AdapterCommand {
            program: python.to_path_buf(),
            args: full,
            cwd: self.payload_root.clone(),
            env: vec![
                ("XC2_PYTHON".into(), python.to_string_lossy().into_owned()),
                ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
            ],
        }
    }

    /// Index → extract → translate → install → pack for one archive. `--refresh` re-translates
    /// the archive blocks in place without deleting the runtime-generated prefill entries.
    pub fn translate_archive_command(
        &self,
        python: &Path,
        layout: &ArchiveShaderLayout,
        harness: &Path,
        jobs: u32,
        refresh: bool,
    ) -> AdapterCommand {
        let mut args = vec![
            "--ard".into(),
            layout.archive.to_string_lossy().into_owned(),
            "--cache".into(),
            layout.cache.to_string_lossy().into_owned(),
            "--harness".into(),
            harness.to_string_lossy().into_owned(),
            "--work".into(),
            layout.work.to_string_lossy().into_owned(),
            "--programs".into(),
            layout.programs.to_string_lossy().into_owned(),
            "--jobs".into(),
            jobs.max(1).to_string(),
            // The native harness is ELF and has no `spirv-val.exe` next to it. Validation
            // stays a developer/CI concern; the runtime gate is the translated `.spv` itself.
            "--no-val".into(),
        ];
        if refresh {
            args.push("--refresh".into());
        }
        self.python_command(python, self.build_cache(), args)
    }

    /// Regenerate only `programs.bin` when the archive walk already produced `files.tsv`.
    pub fn extract_programs_command(
        &self,
        python: &Path,
        layout: &ArchiveShaderLayout,
        jobs: u32,
    ) -> AdapterCommand {
        let args = vec![
            "--ard".into(),
            layout.archive.to_string_lossy().into_owned(),
            "--tsv".into(),
            layout.files_tsv().to_string_lossy().into_owned(),
            "--programs".into(),
            layout.programs.to_string_lossy().into_owned(),
            "--programs-only".into(),
            "--jobs".into(),
            jobs.max(1).to_string(),
        ];
        self.python_command(python, self.extract_embedded(), args)
    }

    /// Translate the blocks the headless prefill discovered (the ones no archive file contains).
    ///
    /// `--json` is deliberate: this call must distinguish a translator that ran to the end and
    /// rejected every block from a run that failed. The prose output only ends with
    /// `ERROR: not one shader came out of the translator`, which is the same string for both, so
    /// the machine-readable event is the authority ([`parse_block_translation`]).
    pub fn translate_blocks_command(
        &self,
        python: &Path,
        layout: &ArchiveShaderLayout,
        harness: &Path,
        blocks: &Path,
        jobs: u32,
    ) -> AdapterCommand {
        let args = vec![
            "--blocks".into(),
            blocks.to_string_lossy().into_owned(),
            "--cache".into(),
            layout.cache.to_string_lossy().into_owned(),
            // Without `--work` the script stages next to the cache (`shader_cache/shader-cache-work`);
            // keep the scratch tree in the same `build/shader-cache` the archive walk uses.
            "--work".into(),
            layout.work.to_string_lossy().into_owned(),
            "--harness".into(),
            harness.to_string_lossy().into_owned(),
            "--jobs".into(),
            jobs.max(1).to_string(),
            "--no-val".into(),
            "--json".into(),
        ];
        self.python_command(python, self.build_cache(), args)
    }

    /// `patch_ds_samplers.py --cache <spirv> --log <prefill log>`; `None` when the payload does
    /// not carry the patcher (older packages), which the caller logs and continues.
    pub fn retype_ds_samplers_command(
        &self,
        python: &Path,
        layout: &ArchiveShaderLayout,
    ) -> Option<AdapterCommand> {
        let script = self.patch_ds_samplers();
        if !script.is_file() {
            return None;
        }
        let args = vec![
            "--cache".into(),
            layout.cache.to_string_lossy().into_owned(),
            "--log".into(),
            layout.prefill_log.to_string_lossy().into_owned(),
        ];
        Some(self.python_command(python, script, args))
    }
}

/// Every path one archive translation reads or writes. The archive itself is explicit, so the
/// same struct works for `bf2.ard` and `bf3.ard` without a backend or a game branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveShaderLayout {
    pub install_root: PathBuf,
    pub archive: PathBuf,
    /// `<install>/shader_cache/spirv`: the `.spv`/`results.tsv` translation cache, extended in
    /// place by a refresh and rebuilt when its translator inputs change.
    pub cache: PathBuf,
    /// `<install>/build/shader-cache`: scratch index/blocks directory.
    pub work: PathBuf,
    /// `<install>/shader_cache/programs.bin`, consumed by `--prepare-shaders`.
    pub programs: PathBuf,
    /// `<install>/build/prefilled`: the marker that the headless discovery pass ran.
    pub prefilled: PathBuf,
    /// `<install>/work/native/missing`: the blocks the prefill named.
    pub missing: PathBuf,
    /// `<install>/work/native/logs/prefill.log`.
    pub prefill_log: PathBuf,
    /// `<install>/build/shader-cache-stamp.json`.
    pub stamp: PathBuf,
}

impl ArchiveShaderLayout {
    /// Resolve the archive by the profile table (`bf2.ard` for XC2, `bf3.ard` for XC3). A RomFS
    /// with neither is a hard error; the module never picks an unrelated `.ard`.
    pub fn resolve(install_root: &Path) -> Result<Self, String> {
        Self::resolve_for(crate::game::GameKind::Xc2, install_root)
    }

    /// Game-aware resolve. XB1 has no profile archive, so its layout keeps the shared paths and an
    /// empty archive field. XB2, XB3 and XBX require exactly the archive their profile names; a
    /// different title's archive is never selected.
    pub fn resolve_for(game: crate::game::GameKind, install_root: &Path) -> Result<Self, String> {
        if game == crate::game::GameKind::Xc1 {
            return Ok(Self::with_archive(install_root, PathBuf::new()));
        }
        let romfs = match game {
            crate::game::GameKind::Xc3 => {
                crate::setup::xb3::Xb3Paths::new(install_root).romfs_source()
            }
            crate::game::GameKind::Xc2 => install_root.join("romfs"),
            crate::game::GameKind::Xcx => install_root.join("romfs"),
            crate::game::GameKind::Xc1 => unreachable!("XB1 returned the no-archive layout above"),
        };
        let name = game.profile().romfs_archive.ok_or_else(|| {
            format!(
                "{} has no RomFS archive in its profile",
                game.profile().label
            )
        })?;
        let archive = romfs.join(name);
        if !archive.is_file() {
            return Err(format!(
                "no RomFS archive was found under {}; expected {name}",
                romfs.display()
            ));
        }
        Ok(Self::with_archive(install_root, archive))
    }

    /// Resolve the layout for one execution target. The Windows-native target uses its own
    /// runtime discovery inbox and log folder; the shared cache, scratch, prefill marker and stamp
    /// paths stay the same.
    pub fn for_target(
        game: crate::game::GameKind,
        install_root: &Path,
        target: crate::runtime::BuildTarget,
    ) -> Result<Self, String> {
        let mut layout = Self::resolve_for(game, install_root)?;
        if target == crate::runtime::BuildTarget::WindowsNative {
            layout.missing =
                install_root.join(crate::setup::native_windows::WINDOWS_SHADER_MISSING_REL);
            layout.prefill_log = install_root
                .join("work")
                .join("native-windows")
                .join("logs")
                .join("prefill.log");
        }
        Ok(layout)
    }

    /// Paths for an explicit archive. Used by tests and by a caller that already resolved the
    /// profile archive; it performs no filesystem probe.
    pub fn with_archive(install_root: &Path, archive: PathBuf) -> Self {
        let root = install_root.to_path_buf();
        Self {
            archive,
            cache: root.join("shader_cache").join("spirv"),
            work: root.join("build").join("shader-cache"),
            programs: root.join("shader_cache").join("programs.bin"),
            prefilled: root.join("build").join("prefilled"),
            missing: root.join("work").join("native").join("missing"),
            prefill_log: root
                .join("work")
                .join("native")
                .join("logs")
                .join("prefill.log"),
            stamp: root.join("build").join("shader-cache-stamp.json"),
            install_root: root,
        }
    }

    pub fn files_tsv(&self) -> PathBuf {
        self.work.join("files.tsv")
    }

    /// Where `build_cache.py --blocks` stages its harness output when it is not given `--stage`.
    ///
    /// The script defaults the stage to `<cache>/../shader-cache-work/build_cache` and writes the
    /// harness `results.tsv` (with a `status` per block) into its `out/` child. The launcher reads
    /// that file to tell a translator that ran to the end and rejected every block apart from a
    /// translator that failed.
    pub fn block_stage_results(&self) -> PathBuf {
        self.cache
            .parent()
            .unwrap_or(&self.cache)
            .join("shader-cache-work")
            .join("build_cache")
            .join("out")
            .join("results.tsv")
    }

    /// The literal `exefs\<module>` link folder the native boot opens.
    pub fn native_work(&self) -> PathBuf {
        self.install_root.join("work").join("native")
    }
}

/// The archive names the profiles declare, in profile order.
pub fn known_archive_names() -> Vec<&'static str> {
    crate::game::PROFILES
        .iter()
        .filter_map(|profile| profile.romfs_archive)
        .collect()
}

/// The first profile archive present under `romfs`. This is a read-only probe.
pub fn discover_archive(romfs: &Path) -> Option<PathBuf> {
    for name in known_archive_names() {
        let candidate = romfs.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Identity of the translator inputs. The archive is multi-GB, so its size + mtime are used
/// instead of hashing it; the harness and the scripts are small enough to hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShaderStamp {
    pub version: u32,
    pub harness: String,
    pub archive: String,
    pub archive_size: u64,
    pub archive_mtime_ns: u128,
    pub scripts: String,
    /// The installed harness file's `size:mtime_ns` identity when `harness` is the manifest
    /// translator identity. An older Windows launcher could not parse the win-x64 manifest and
    /// recorded this timestamp identity as `harness`; a stamp carrying it is adopted once without
    /// retranslating unchanged shaders. It is not a translator identity of its own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub harness_file_identity: String,
}

fn timestamp_file_identity(value: &str) -> bool {
    let Some((size, mtime)) = value.split_once(':') else {
        return false;
    };
    !size.is_empty()
        && !mtime.is_empty()
        && size.len() <= 20
        && mtime.len() <= 25
        && size.bytes().all(|byte| byte.is_ascii_digit())
        && mtime.bytes().all(|byte| byte.is_ascii_digit())
}

fn harness_identities_match(left: &ShaderStamp, right: &ShaderStamp) -> bool {
    if left.harness == right.harness {
        return true;
    }
    let legacy_left = left.harness_file_identity.is_empty()
        && timestamp_file_identity(&left.harness)
        && !right.harness_file_identity.is_empty()
        && left.harness == right.harness_file_identity;
    let legacy_right = right.harness_file_identity.is_empty()
        && timestamp_file_identity(&right.harness)
        && !left.harness_file_identity.is_empty()
        && right.harness == left.harness_file_identity;
    legacy_left || legacy_right
}

impl ShaderStamp {
    /// A different archive, harness or script set invalidates the archive translation.
    pub fn matches(&self, other: &Self) -> bool {
        self.equivalent(other)
    }

    /// Whether two stamps describe the same archive and translator inputs. A timestamp harness
    /// identity written by an older Windows launcher is equivalent to the current manifest source
    /// identity only when it equals the installed harness file identity recorded beside it.
    pub fn equivalent(&self, other: &Self) -> bool {
        self.version == other.version
            && self.archive == other.archive
            && self.archive_size == other.archive_size
            && self.archive_mtime_ns == other.archive_mtime_ns
            && self.scripts == other.scripts
            && harness_identities_match(self, other)
    }

    /// The inputs that decide the generated SPIR-V: the stamp schema, the harness source digest
    /// and the launcher's translation scripts. A change here invalidates every translated block,
    /// including the ones the archive walk never produced.
    pub fn translator_identity(&self) -> (&u32, &str, &str) {
        (&self.version, &self.harness, &self.scripts)
    }

    /// Whether a previous stamp was produced by different translator inputs.
    pub fn translator_changed(&self, other: &Self) -> bool {
        self.version != other.version
            || self.scripts != other.scripts
            || !harness_identities_match(self, other)
    }

    /// Whether only the archive identity changed. The block hashes already in the cache stay
    /// valid because a translation is keyed by the code hash, so this may use the append-only
    /// refresh instead of a full invalidation.
    pub fn archive_changed(&self, other: &Self) -> bool {
        self.archive != other.archive
            || self.archive_size != other.archive_size
            || self.archive_mtime_ns != other.archive_mtime_ns
    }
}

/// Build the stamp for the current inputs. A missing file contributes an empty identity rather
/// than failing: the caller verifies the harness and scripts separately.
pub fn stamp_for(
    tools: &ArchiveShaderTools,
    layout: &ArchiveShaderLayout,
    harness: &Path,
) -> ShaderStamp {
    let archive = fs::metadata(&layout.archive).ok();
    let mut scripts = Sha256::new();
    for path in [
        tools.build_cache(),
        tools.extract_embedded(),
        tools.ard_index(),
        tools.patch_ds_samplers(),
    ] {
        match fs::read(&path) {
            Ok(bytes) => {
                scripts.update(
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                        .as_bytes(),
                );
                scripts.update(&bytes);
            }
            Err(_) => scripts.update(b"missing"),
        }
    }
    let (harness, harness_file_identity) = harness_cache_identity_for_stamp(harness);
    ShaderStamp {
        version: SHADER_STAMP_VERSION,
        harness,
        archive: layout
            .archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        archive_size: archive.as_ref().map(|meta| meta.len()).unwrap_or(0),
        archive_mtime_ns: archive
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0),
        scripts: format!("{:x}", scripts.finalize()),
        harness_file_identity,
    }
}

/// The translation-relevant identity of the harness.
///
/// When the installed bundle carries `manifest.json`, its `contract:source_digest` names the
/// translator source, patches and dependency pins that decide the generated SPIR-V. Two builds of
/// the same source with different compatible SDKs share it, so a rebuild does not force a full
/// retranslation. Without a manifest, the installed harness file's `size:mtime_ns` identity is
/// used. The bundle's file hashes are verified separately by
/// [`crate::toolchain::ensure_harness`]; they prove integrity, not translation compatibility.
#[cfg(test)]
fn harness_cache_identity(harness: &Path) -> String {
    harness_cache_identity_for_stamp(harness).0
}

/// The current manifest translator identity and, when the identity comes from a manifest, the
/// installed harness file identity used to adopt a pre-manifest Windows stamp once.
fn harness_cache_identity_for_stamp(harness: &Path) -> (String, String) {
    let manifest = harness.with_file_name(crate::toolchain::HARNESS_MANIFEST_FILE);
    if let Ok(bytes) = fs::read(&manifest) {
        if let Ok(parsed) = crate::toolchain::HarnessManifest::parse(&bytes) {
            return (
                format!("{}:{}", parsed.contract, parsed.source_digest),
                file_identity(harness),
            );
        }
        // The native Windows bundle keeps the `.exe` executable name, which the ELF-oriented
        // `HarnessManifest::parse` rejects. Its contract and source digest are the same translator
        // identity; parse them without the host-specific executable check so the cache key never
        // falls back to a timestamp.
        if let Ok(view) = crate::platform::toolchain::HarnessManifestView::parse(&bytes) {
            if view.schema == 1 && !view.source_digest.trim().is_empty() {
                return (
                    format!("{}:{}", view.contract, view.source_digest),
                    file_identity(harness),
                );
            }
        }
    }
    (file_identity(harness), String::new())
}

/// `"<size>:<mtime_ns>"`, the file identity used only for a manifest-less legacy harness.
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

/// Read the previous stamp. A missing/corrupt stamp is `None`, never an error.
pub fn read_stamp(path: &Path) -> Option<ShaderStamp> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_stamp(path: &Path, stamp: &ShaderStamp) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(stamp)
        .map_err(|error| format!("could not serialize the shader stamp: {error}"))?;
    text.push('\n');
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))
}

/// Read-only view of the cache and the prefill marker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaderArtifacts {
    pub spv: usize,
    /// Data rows in `results.tsv` (header excluded).
    pub rows: usize,
    /// `.spv` files with no `results.tsv` row. A non-zero count means the cache holds shaders the
    /// replay cannot describe; they must be invalidated and translated again.
    pub orphans: usize,
    pub results: bool,
    pub prefilled: bool,
    pub programs: bool,
}

impl ShaderArtifacts {
    /// The archive walk wrote at least one shader, its result rows and no orphan `.spv`.
    ///
    /// The orphan term catches a half-written cache: the writer copies a `.spv` and appends its row
    /// as two steps, so an interrupted append leaves a shader the replay cannot bind. Treating
    /// that cache as scanned would let it resume as done forever (the append-only translator sees
    /// the `.spv` and never writes the missing row).
    pub fn scanned(&self) -> bool {
        self.spv > 0 && self.results && self.orphans == 0
    }

    /// The native `shaders` step is complete only with all three. A directory alone would let a
    /// failed or empty run resume as done.
    pub fn native_complete(&self) -> bool {
        self.scanned() && self.prefilled
    }
}

fn artifacts_for_layout(layout: &ArchiveShaderLayout) -> ShaderArtifacts {
    let results = layout.cache.join("results.tsv").is_file();
    // A cache with no `results.tsv` is not classified here: the caller restarts the whole
    // translation, so counting every `.spv` as an orphan would be bogus.
    let (rows, orphans) = if results {
        (count_results(&layout.cache), count_orphans(&layout.cache))
    } else {
        (0, 0)
    };
    ShaderArtifacts {
        spv: count_spv(&layout.cache),
        rows,
        orphans,
        results,
        prefilled: layout.prefilled.is_file(),
        programs: layout.programs.is_file(),
    }
}

/// Scan an install without requiring the archive to exist (resume/status queries).
pub fn scan(install_root: &Path) -> ShaderArtifacts {
    // Resolve the archive name only when the file exists; `with_archive` does not probe.
    let archive = discover_archive(&install_root.join("romfs")).unwrap_or_default();
    artifacts_for_layout(&ArchiveShaderLayout::with_archive(install_root, archive))
}

/// Scan a layout that already resolved the archive.
pub fn scan_layout(layout: &ArchiveShaderLayout) -> ShaderArtifacts {
    artifacts_for_layout(layout)
}

/// The pipeline-preparation marker `<install>/shader_cache/prepare.state`. It is written by the
/// runtime's `--prepare-shaders` pass, next to `programs.bin`, and never by the build script. The
/// path lives in [`crate::setup::prepare_signature`] so the gate and the writer cannot disagree.
pub fn prepare_state_path(install_root: &Path) -> PathBuf {
    crate::setup::prepare_signature::prepare_state_path(install_root)
}

/// True when `prepare.state` alone records a structurally finished preparation.
///
/// This is the runtime's own half of the contract: the `key:` line, the counts and
/// `complete: 1`. It deliberately does not compare the scheme, GPU, driver or key-file digest,
/// because duplicating the runtime's key in Rust would silently stop matching on the next runtime
/// revision. The full readiness decision (this marker plus the launcher signature and the input
/// identity) is [`native_shaders_ready`].
pub fn prepare_state_complete(install_root: &Path) -> bool {
    crate::setup::prepare_signature::state_valid(install_root)
}

/// Remove `shader_cache/prepare.state` (and the launcher signature) after a successful XB2
/// relink, so the `shaders` gate cannot reuse the preparation the previous executable wrote.
/// Returns whether a file was removed. Never touches the `.spv` cache, `results.tsv`,
/// `programs.bin` or the pipeline keys.
pub fn invalidate_prepare_state(install_root: &Path) -> Result<bool, String> {
    crate::setup::prepare_signature::invalidate(install_root)
}

/// The strict native preparation predicate: the translated cache, its result rows, the prefill
/// marker **and** a finished pipeline preparation are all present and current. Setup's `shaders`
/// step uses [`native_shaders_step_complete`], because the pipeline prewarm is optional; this
/// function remains for callers and tests that need the preparation itself proven.
///
/// `install_root` alone does not name the game, so this compatibility wrapper infers it from the
/// profile executable; Setup and the GUI card that already know the game call
/// [`native_shaders_ready`] directly.
pub fn native_shaders_complete(install_root: &Path) -> bool {
    native_shaders_ready(infer_game(install_root), install_root).is_ready()
}

/// The Play gate for the native shader cache. Same evidence as [`native_shaders_complete`], but
/// runtime-discovered growth (new programs, keys or a rewritten marker for the same GPU/driver)
/// stays playable: the runtime prepares only the new entries during the next launch.
pub fn native_shaders_playable(install_root: &Path) -> bool {
    native_shaders_ready(infer_game(install_root), install_root).playable()
}

fn infer_game(install_root: &Path) -> crate::game::GameKind {
    for game in [
        crate::game::GameKind::Xc3,
        crate::game::GameKind::Xc1,
        crate::game::GameKind::Xcx,
        crate::game::GameKind::Xc2,
    ] {
        if install_root.join(game.profile().executable).is_file() {
            return game;
        }
    }
    crate::game::GameKind::Xc2
}

/// True when `pipeline_keys` carries at least one record past its 16-byte header. The XB1
/// preparation has no `programs.bin`, so this is the only static evidence that there is anything
/// to prepare.
pub fn pipeline_keys_recorded(game: crate::game::GameKind, install_root: &Path) -> bool {
    let layout = crate::setup::prepare_signature::PrepareLayout::for_work_dir(
        crate::setup::prepare_signature::runtime_work_dir(game, install_root),
    );
    pipeline_keys_recorded_with_layout(game, install_root, &layout)
}

/// [`pipeline_keys_recorded`] for an explicit runtime working directory.
pub fn pipeline_keys_recorded_with_layout(
    _game: crate::game::GameKind,
    install_root: &Path,
    layout: &crate::setup::prepare_signature::PrepareLayout,
) -> bool {
    let (keys, _) = crate::setup::prepare_signature::prepare_paths_with_work_dir(
        &layout.work_dir,
        install_root,
    );
    fs::metadata(&keys)
        .map(|meta| meta.len() > 16)
        .unwrap_or(false)
}

fn default_prepare_layout(
    game: crate::game::GameKind,
    install_root: &Path,
) -> crate::setup::prepare_signature::PrepareLayout {
    crate::setup::prepare_signature::PrepareLayout::for_work_dir(
        crate::setup::prepare_signature::runtime_work_dir(game, install_root),
    )
}

/// The authoritative native shaders gate: the translated cache and the launcher's preparation
/// readiness for `game` under the shared Linux layout.
pub fn native_shaders_ready(
    game: crate::game::GameKind,
    install_root: &Path,
) -> crate::setup::prepare_signature::PrepareReadiness {
    let shader_layout = match ArchiveShaderLayout::resolve_for(game, install_root) {
        Ok(layout) => layout,
        Err(detail) => {
            return crate::setup::prepare_signature::PrepareReadiness::InvalidState(detail)
        }
    };
    let executable = crate::setup::prepare_signature::executable_path(game, install_root);
    let prepare_layout = default_prepare_layout(game, install_root);
    native_shaders_ready_with_layout(game, &shader_layout, &executable, &prepare_layout)
}

/// The shared native shaders gate for an explicit executable, shader layout and runtime working
/// directory. The platform helpers pass the Windows `.exe`, Windows inbox and root working
/// directory here so every target uses one lifecycle decision.
pub fn native_shaders_ready_with_layout(
    game: crate::game::GameKind,
    shader_layout: &ArchiveShaderLayout,
    executable: &Path,
    prepare_layout: &crate::setup::prepare_signature::PrepareLayout,
) -> crate::setup::prepare_signature::PrepareReadiness {
    use crate::setup::prepare_signature::PrepareReadiness;
    if !scan_layout(shader_layout).native_complete() {
        return PrepareReadiness::InvalidState(
            "the translated shader cache (`.spv` + `results.tsv` + prefill marker) is incomplete"
                .into(),
        );
    }
    let install_root = &shader_layout.install_root;
    // XB1 has no archive program list and no `programs.bin`; the runtime translates any block it
    // still needs on demand. Before a pipeline key exists there is nothing offline to prepare, so
    // the translated cache is the whole condition. Once keys are recorded the shared preparation
    // applies: a finished marker is Ready, a missing one is playable Maintenance (the next Setup
    // prepares it), and a device, scheme or executable change is Stale.
    if game == crate::game::GameKind::Xc1 {
        if !pipeline_keys_recorded_with_layout(game, install_root, prepare_layout) {
            return PrepareReadiness::Ready;
        }
        return match crate::setup::prepare_signature::readiness_with_layout(
            game,
            install_root,
            executable,
            prepare_layout,
        ) {
            PrepareReadiness::MissingState | PrepareReadiness::MissingSignature => {
                PrepareReadiness::Maintenance(
                    "recorded pipeline keys await the Setup preparation pass".into(),
                )
            }
            other => other,
        };
    }
    crate::setup::prepare_signature::readiness_with_layout(
        game,
        install_root,
        executable,
        prepare_layout,
    )
}

/// Whether Setup's `shaders` step still has work to do under the shared Linux layout.
///
/// A complete translation allows Play while optional pipeline preparation is pending. For XB1,
/// recorded pipeline keys require an initial preparation attempt; subsequent compatible cache
/// growth is maintenance and does not repeat the shader step.
pub fn native_shaders_step_complete(game: crate::game::GameKind, install_root: &Path) -> bool {
    let Ok(shader_layout) = ArchiveShaderLayout::resolve_for(game, install_root) else {
        return false;
    };
    let executable = crate::setup::prepare_signature::executable_path(game, install_root);
    let prepare_layout = default_prepare_layout(game, install_root);
    native_shaders_step_complete_with_layout(game, &shader_layout, &executable, &prepare_layout)
}

/// [`native_shaders_step_complete`] for an explicit executable, shader layout and runtime working
/// directory.
pub fn native_shaders_step_complete_with_layout(
    game: crate::game::GameKind,
    shader_layout: &ArchiveShaderLayout,
    executable: &Path,
    prepare_layout: &crate::setup::prepare_signature::PrepareLayout,
) -> bool {
    let readiness =
        native_shaders_ready_with_layout(game, shader_layout, executable, prepare_layout);
    if game == crate::game::GameKind::Xc1 {
        let install_root = &shader_layout.install_root;
        if !pipeline_keys_recorded_with_layout(game, install_root, prepare_layout) {
            return readiness.translation_complete();
        }
        // No prepare attempt yet: the first Setup run records one. After an attempt, cache and key
        // growth is incremental maintenance (`Maintenance`/`PrecompilePending`), so ordinary Play
        // must not loop the shaders step; only a genuinely stale or invalid preparation does.
        let attempted = crate::setup::prepare_signature::prepare_state_path(install_root).is_file()
            || crate::setup::prepare_signature::prepare_signature_path(install_root).is_file()
            || crate::setup::prepare_signature::prepare_failure_path(install_root).is_file();
        if !attempted {
            return false;
        }
        return readiness.translation_complete();
    }
    readiness.translation_complete()
}

/// Whether runtime-discovered blocks are still queued for translation (their `.spv` is not in
/// the cache). A Play session fills the inbox with every block it could not translate; the next
/// Setup must not treat the shaders step as complete while that work is pending, or the queue
/// would never drain after the first successful run.
pub fn shaders_pending(install_root: &Path, game: crate::game::GameKind) -> bool {
    let Ok(layout) = ArchiveShaderLayout::resolve_for(game, install_root) else {
        return false;
    };
    shaders_pending_with_layout(&layout, game)
}

/// [`shaders_pending`] for an explicit shader layout, including a platform-specific inbox.
pub fn shaders_pending_with_layout(
    layout: &ArchiveShaderLayout,
    game: crate::game::GameKind,
) -> bool {
    if !pending_blocks(&layout.missing, &layout.cache).is_empty() {
        return true;
    }
    // A complete runtime queue is not complete coverage: the static census must exist for the
    // current archive and every block it names must be in the cache. Without this the resume gate
    // would skip the very step that translates the records the zlib-only walk dropped.
    if game == crate::game::GameKind::Xc3 && layout.archive.is_file() {
        let census = layout.work.join("census");
        let sources = crate::setup::shader_census::sources_for_base_archive(&layout.archive);
        if !crate::setup::shader_census::is_current_sources(&sources, &census) {
            return true;
        }
        return !crate::setup::shader_census::pending(&census, &layout.cache).is_empty();
    }
    // XB1 has no `.ard`, but it has static shader carriers (the `.wishp` packs, or the full
    // model/map inventory when `XC2_XB1_FULL_SHADER_CENSUS` is set). A missing or stale census,
    // or a census block without a `.spv`, is Setup work: the runtime would otherwise translate
    // the menu and field shaders on demand during Play.
    if game == crate::game::GameKind::Xc1 {
        if let Ok(sources) = crate::setup::shader_census::sources_for(game, &layout.install_root) {
            if !sources.is_empty() {
                let census = layout.work.join("census");
                if !crate::setup::shader_census::is_current_sources(&sources, &census) {
                    return true;
                }
                return !crate::setup::shader_census::pending(&census, &layout.cache).is_empty();
            }
        }
    }
    false
}

pub fn count_spv(cache: &Path) -> usize {
    fs::read_dir(cache)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("spv"))
                })
                .count()
        })
        .unwrap_or(0)
}

/// Data rows in `<cache>/results.tsv` (the header is not counted). A missing file is 0.
pub fn count_results(cache: &Path) -> usize {
    fs::read_to_string(cache.join("results.tsv"))
        .map(|text| text.lines().count().saturating_sub(1))
        .unwrap_or(0)
}

/// The `hash` column values of `<cache>/results.tsv`. `None` when the file is absent or has no
/// header; the caller then cannot classify the `.spv` files and must not delete them.
fn results_hashes(cache: &Path) -> Option<HashSet<String>> {
    let text = fs::read_to_string(cache.join("results.tsv")).ok()?;
    let mut lines = text.lines();
    let header = lines.next()?;
    // The archive writer always puts `hash` first; be tolerant of a reordered header anyway.
    let hash_at = header
        .split('\t')
        .position(|column| column == "hash")
        .unwrap_or(0);
    let mut hashes = HashSet::new();
    for line in lines {
        if let Some(hash) = line.split('\t').nth(hash_at) {
            if !hash.is_empty() {
                hashes.insert(hash.to_string());
            }
        }
    }
    Some(hashes)
}

fn is_spv(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("spv"))
}

/// The actual `.spv` paths in `cache` that have no `results.tsv` row, sorted for deterministic
/// logs and tests. An absent `results.tsv` yields an empty list: without the row file the cache
/// cannot be classified, and the caller restarts the translation instead.
fn orphan_paths(cache: &Path) -> Vec<PathBuf> {
    let Some(hashes) = results_hashes(cache) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(cache) else {
        return Vec::new();
    };
    let mut orphans: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_spv(path))
        .filter(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| !hashes.contains(stem))
        })
        .collect();
    orphans.sort_unstable();
    orphans.dedup();
    orphans
}

/// `.spv` stems that have no `results.tsv` row, sorted.
pub fn orphan_spv(cache: &Path) -> Vec<String> {
    orphan_paths(cache)
        .iter()
        .filter_map(|path| path.file_stem()?.to_str().map(str::to_string))
        .collect()
}

pub fn count_orphans(cache: &Path) -> usize {
    orphan_paths(cache).len()
}

/// Delete `.spv` files that have no `results.tsv` row, so the append-only translator recreates
/// both the translation and the row. Returns how many files were removed.
///
/// A missing `results.tsv` is a no-op: there is no row set to compare against, and the caller
/// starts a fresh translation rather than deleting a cache it cannot classify. A `.spv` that
/// vanishes between the scan and the delete is tolerated (it is already gone).
pub fn invalidate_orphan_spv(cache: &Path) -> Result<usize, String> {
    if !cache.join("results.tsv").is_file() {
        return Ok(0);
    }
    let mut removed = 0;
    for path in orphan_paths(cache) {
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not remove the orphan shader {}: {error}",
                    path.display()
                ))
            }
        }
    }
    Ok(removed)
}

/// What [`audit_translations`] changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranslationAudit {
    /// Installed blocks whose control record named a stage their code does not implement.
    pub implausible_blocks: usize,
    /// Walk or inbox control records replaced with the census's validated pair for the same code.
    pub repaired_controls: usize,
    /// `.spv` files removed because of that mismatch.
    pub removed_spv: usize,
    /// `results.tsv` data rows removed with them.
    pub removed_rows: usize,
    /// Programs in `programs.bin` before and after the consistency filter.
    pub programs_before: usize,
    pub programs_after: usize,
}

impl TranslationAudit {
    pub fn changed(&self) -> bool {
        self.removed_spv > 0
            || self.removed_rows > 0
            || self.repaired_controls > 0
            || self.programs_after < self.programs_before
    }

    pub fn dropped_programs(&self) -> usize {
        self.programs_before.saturating_sub(self.programs_after)
    }
}

/// Reconcile the installed translations with the source blocks they came from.
///
/// `extract_embedded.py` treats `ctrl[0x56]` as the shader stage and never checks the code's SPH
/// word. It also dedupes blocks by code hash across worker threads, so when two records carry the
/// same code with different control sections, the control record that survives depends on thread
/// scheduling. A record from the other stage translates the code under the wrong execution model.
/// The census scan is deterministic and keeps only a pair whose code and control agree.
///
/// [`repair_translations`] compares every installed module's recorded stage with the census's
/// validated stage for the same code hash, replaces a conflicting walk or inbox control record with
/// the census pair, and removes the stale `.spv`, its `results.tsv` row and the preload pack that
/// would otherwise keep serving it. The following translation pass then installs the block again
/// from the census. [`audit_translations`] additionally removes the programs that name a shader the
/// preparation cannot use.
///
/// A block whose translation the audit drops is not a lost game program. When the census holds a
/// validated pair for its code, Setup translates it again in the same run. When it does not, the
/// runtime reports the program's stage as missing and skips the draw, and the draw path translates
/// an unknown shader on demand.
pub fn audit_translations(layout: &ArchiveShaderLayout) -> Result<TranslationAudit, String> {
    let mut repair = reconcile_translations(layout)?;
    let (before, after) = filter_programs(layout, &repair.removed)?;
    repair.audit.programs_before = before;
    repair.audit.programs_after = after;
    Ok(repair.audit)
}

/// Reconcile the installed translations without touching `programs.bin`.
///
/// This runs before the census fills the cache, so a block whose walk translation is rejected is
/// translated again in the same Setup. [`audit_translations`] runs after that pass and filters the
/// program list with the corrected stages.
pub fn repair_translations(layout: &ArchiveShaderLayout) -> Result<TranslationAudit, String> {
    Ok(reconcile_translations(layout)?.audit)
}

struct Reconcile {
    audit: TranslationAudit,
    removed: BTreeSet<String>,
}

fn reconcile_translations(layout: &ArchiveShaderLayout) -> Result<Reconcile, String> {
    if !layout.cache.is_dir() {
        return Ok(Reconcile {
            audit: TranslationAudit::default(),
            removed: BTreeSet::new(),
        });
    }
    let census_dir = layout.work.join("census");
    let census = manifest_hash_set(&census_dir);
    let census_stages = hash_stage_map(&census_dir.join("manifest.tsv"), "code_sha1_16");
    let installed: HashSet<String> = fs::read_dir(&layout.cache)
        .map_err(|error| format!("cannot read {}: {error}", layout.cache.display()))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.strip_suffix(".spv").map(str::to_string)
        })
        .collect();
    if installed.is_empty() {
        return Ok(Reconcile {
            audit: TranslationAudit::default(),
            removed: BTreeSet::new(),
        });
    }

    let mut audit = TranslationAudit::default();
    let mut removed: BTreeSet<String> = BTreeSet::new();
    // A module translated from the wrong control record records the stage that record named. The
    // census's stage is the one its code's SPH word implements, so the two must agree.
    let recorded = result_stages(&layout.cache.join("results.tsv"));
    for hash in &installed {
        match (recorded.get(hash), census_stages.get(hash)) {
            (Some(recorded), Some(validated)) if recorded != validated => {
                removed.insert(hash.clone());
            }
            _ => {}
        }
    }

    // The walk directory and the runtime inbox are the only sources that bypass the census check.
    // A pair that disagrees with its code is discarded, unless the census holds the same code with
    // a valid pair: then the census pair replaces it and the stale translation above is translated
    // again. The census pair is authoritative because its scan is deterministic and validated.
    let mut implausible: BTreeSet<String> = BTreeSet::new();
    for dir in [layout.work.join("blocks"), layout.missing.clone()] {
        for block in queued_blocks(&dir) {
            if !installed.contains(&block.hash) && dir != layout.missing {
                continue;
            }
            let (Ok(code), Ok(ctrl)) = (fs::read(&block.code), fs::read(&block.ctrl)) else {
                continue;
            };
            if crate::setup::shader_census::verified_stage(&code, &ctrl).is_some() {
                continue;
            }
            if census.contains(&block.hash) && repair_control_from_census(&census_dir, &block)? {
                audit.repaired_controls += 1;
                continue;
            }
            implausible.insert(block.hash);
        }
    }
    audit.implausible_blocks = implausible.len();
    removed.extend(implausible.iter().cloned());

    for hash in &removed {
        let path = layout.cache.join(format!("{hash}.spv"));
        match fs::remove_file(&path) {
            Ok(()) => audit.removed_spv += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not remove the implausible shader {}: {error}",
                    path.display()
                ))
            }
        }
    }
    audit.removed_rows = prune_result_rows(&layout.cache.join("results.tsv"), &removed)?;
    purge_inbox(&layout.missing, &implausible)?;
    // The preload pack is read before the loose `.spv` files and is keyed by code hash. Keeping it
    // would serve the words the repair just replaced.
    if audit.removed_spv > 0 || audit.removed_rows > 0 {
        drop_preload_pack(layout)?;
    }
    Ok(Reconcile { audit, removed })
}

/// Replace a walk or inbox control record with the census pair for the same code hash. The code is
/// identical by construction (the hash is its SHA-1), so only the control section is copied.
fn repair_control_from_census(census: &Path, block: &QueuedBlock) -> Result<bool, String> {
    let code = census.join(format!("code_{}.bin", block.hash));
    let ctrl = census.join(format!("ctrl_{}.bin", block.hash));
    let (Ok(code), Ok(ctrl)) = (fs::read(&code), fs::read(&ctrl)) else {
        return Ok(false);
    };
    if crate::setup::shader_census::verified_stage(&code, &ctrl).is_none() {
        return Ok(false);
    }
    if fs::read(&block.ctrl).is_ok_and(|current| current == ctrl) {
        return Ok(false);
    }
    let temporary = block.ctrl.with_extension("bin.tmp");
    fs::write(&temporary, &ctrl)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &block.ctrl)
        .map_err(|error| format!("could not replace {}: {error}", block.ctrl.display()))?;
    Ok(true)
}

/// Remove the generated preload pack. It caches SPIR-V by code hash, so a replaced translation
/// would stay invisible until the pack was rebuilt; without it the runtime reads the loose files
/// (and writes a new pack from them).
fn drop_preload_pack(layout: &ArchiveShaderLayout) -> Result<(), String> {
    for path in [
        layout.cache.join("spirv.preload.pack"),
        layout
            .cache
            .parent()
            .unwrap_or(&layout.cache)
            .join("spirv.preload.pack"),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not remove the stale shader pack {}: {error}",
                    path.display()
                ))
            }
        }
    }
    Ok(())
}

/// The `code_sha1_16` values a manifest lists. A missing or malformed manifest yields an empty
/// set, which makes the caller validate more blocks rather than fewer.
fn manifest_hash_set(dir: &Path) -> HashSet<String> {
    let Ok(text) = fs::read_to_string(dir.join("manifest.tsv")) else {
        return HashSet::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return HashSet::new();
    };
    let Some(at) = header
        .split('\t')
        .position(|column| column == "code_sha1_16")
    else {
        return HashSet::new();
    };
    lines
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split('\t').nth(at))
        .filter(|hash| !hash.is_empty())
        .map(str::to_string)
        .collect()
}

/// Remove the `results.tsv` rows of the named hashes. Returns how many rows were removed.
fn prune_result_rows(path: &Path, hashes: &BTreeSet<String>) -> Result<usize, String> {
    if hashes.is_empty() {
        return Ok(0);
    }
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(0);
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Ok(0);
    };
    let Some(hash_at) = header.split('\t').position(|column| column == "hash") else {
        return Ok(0);
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(header);
    out.push('\n');
    let mut removed = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let hash = line.split('\t').nth(hash_at).unwrap_or_default();
        if hashes.contains(hash) {
            removed += 1;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if removed == 0 {
        return Ok(0);
    }
    let temporary = path.with_extension("tsv.tmp");
    fs::write(&temporary, out)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    Ok(removed)
}

/// Drop implausible blocks from the runtime discovery inbox. They can never translate safely, so
/// keeping their rows would leave the shader gate waiting on them on every later Setup run.
fn purge_inbox(dir: &Path, hashes: &BTreeSet<String>) -> Result<(), String> {
    if hashes.is_empty() {
        return Ok(());
    }
    let manifest = dir.join("manifest.tsv");
    let Ok(text) = fs::read_to_string(&manifest) else {
        return Ok(());
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Ok(());
    };
    let Some((hash_at, code_at, ctrl_at, _)) = manifest_columns(header) else {
        return Ok(());
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(header);
    out.push('\n');
    let mut removed = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        let hash = fields.get(hash_at).copied().unwrap_or_default();
        if hashes.contains(hash) {
            for at in [code_at, ctrl_at] {
                if let Some(name) = fields.get(at) {
                    let _ = fs::remove_file(dir.join(name));
                }
            }
            removed = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !removed {
        return Ok(());
    }
    let temporary = dir.join("manifest.tsv.tmp");
    fs::write(&temporary, out)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &manifest)
        .map_err(|error| format!("could not replace {}: {error}", manifest.display()))?;
    Ok(())
}

/// Remove `programs.bin` records that name a shader the preparation cannot use: a block removed as
/// implausible, a hash with no translated `.spv`, or a hash whose stage contradicts its slot
/// (`vs` must be vertex, `fs` fragment, `gs` geometry). Returns `(before, after)`.
///
/// A dropped record is not a lost game program. The runtime's preparation reports a program whose
/// stage has no translated shader as `missing` and skips it; the draw path translates an unknown
/// shader on demand. Keeping such a record only makes the prewarm hand an invalid module to the
/// driver.
fn filter_programs(
    layout: &ArchiveShaderLayout,
    implausible: &BTreeSet<String>,
) -> Result<(usize, usize), String> {
    let path = &layout.programs;
    let Ok(bytes) = fs::read(path) else {
        return Ok((0, 0));
    };
    if bytes.len() < 16 || !bytes.starts_with(b"MPRPRG01") {
        return Ok((0, 0));
    }
    let count = u32::from_le_bytes(
        bytes[8..12]
            .try_into()
            .map_err(|_| "the programs header is truncated".to_string())?,
    ) as usize;
    let expected = 16usize.saturating_add(count.saturating_mul(24));
    if bytes.len() < expected {
        return Ok((0, 0));
    }
    let stages = result_stages(&layout.cache.join("results.tsv"));
    let slots = ["vertex", "fragment", "geometry"];
    let mut kept = Vec::with_capacity(expected);
    kept.extend_from_slice(&bytes[..16]);
    let mut after = 0usize;
    for index in 0..count {
        let record = &bytes[16 + index * 24..16 + (index + 1) * 24];
        let mut keep = true;
        for (slot, bytes_at) in [(0usize, 0usize), (1, 8), (2, 16)] {
            let value = u64::from_le_bytes(
                record[bytes_at..bytes_at + 8]
                    .try_into()
                    .map_err(|_| "a program record is truncated".to_string())?,
            );
            if value == 0 {
                continue;
            }
            let hash = format!("{value:016x}");
            if implausible.contains(&hash) || !layout.cache.join(format!("{hash}.spv")).is_file() {
                keep = false;
                break;
            }
            if let Some(stage) = stages.get(&hash) {
                if stage != slots[slot] {
                    keep = false;
                    break;
                }
            }
        }
        if keep {
            kept.extend_from_slice(record);
            after += 1;
        }
    }
    if after == count {
        return Ok((count, count));
    }
    kept[8..12].copy_from_slice(&(after as u32).to_le_bytes());
    let temporary = path.with_extension("bin.tmp");
    fs::write(&temporary, &kept)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    Ok((count, after))
}

/// The `hash -> stage` map of a `results.tsv`, empty when the file or columns are absent.
fn result_stages(path: &Path) -> BTreeMap<String, String> {
    hash_stage_map(path, "hash")
}

/// The `hash -> stage` map of a tab-separated manifest, empty when the file or columns are absent.
fn hash_stage_map(path: &Path, hash_column: &str) -> BTreeMap<String, String> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return BTreeMap::new();
    };
    let columns: Vec<&str> = header.split('\t').collect();
    let (Some(hash_at), Some(stage_at)) = (
        columns.iter().position(|column| *column == hash_column),
        columns.iter().position(|column| *column == "stage"),
    ) else {
        return BTreeMap::new();
    };
    let mut stages = BTreeMap::new();
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        if let (Some(hash), Some(stage)) = (fields.get(hash_at), fields.get(stage_at)) {
            stages.insert((*hash).to_string(), (*stage).to_string());
        }
    }
    stages
}

/// What [`invalidate_translated_cache`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TranslationReset {
    pub spv: usize,
    pub results: bool,
}

/// Remove every translated artifact after the translator inputs changed.
///
/// A block hash names the code bytes only; the translation is the translator's output. When the
/// harness source digest or the translation scripts change, every cached `.spv` was produced by
/// inputs that no longer exist, including the runtime-discovered blocks that the append-only
/// archive refresh preserves. The preparation marker and the prefill marker describe the old
/// modules too, so they go with them; the next run discovers and translates the runtime blocks
/// again. `programs.bin` and `pipeline_keys.bin` are inputs, not translations: they stay and are
/// audited again before the next preparation.
pub fn invalidate_translated_cache(
    install_root: &Path,
    layout: &ArchiveShaderLayout,
) -> Result<TranslationReset, String> {
    let cancel = crate::setup::CancelToken::new();
    invalidate_translated_cache_with_cancel(install_root, layout, &cancel, &mut |_| {})
}

/// [`invalidate_translated_cache`] with cooperative cancellation and per-file progress callbacks.
/// Returns `Ok(reset)` when finished or `Err("cancelled")` when stopped mid-deletion.
pub fn invalidate_translated_cache_with_cancel(
    install_root: &Path,
    layout: &ArchiveShaderLayout,
    cancel: &crate::setup::CancelToken,
    on_progress: &mut dyn FnMut(usize),
) -> Result<TranslationReset, String> {
    let mut reset = TranslationReset::default();
    if layout.cache.is_dir() {
        for entry in fs::read_dir(&layout.cache)
            .map_err(|error| format!("cannot read {}: {error}", layout.cache.display()))?
        {
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            let entry = entry.map_err(|error| format!("cannot read a cache entry: {error}"))?;
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "spv") {
                match fs::remove_file(&path) {
                    Ok(()) => {
                        reset.spv += 1;
                        on_progress(reset.spv);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("could not remove {}: {error}", path.display()))
                    }
                }
            }
        }
    }
    for path in [
        layout.cache.join("results.tsv"),
        layout.cache.join("results.tsv.bak-before-build"),
        layout.cache.join("spirv.preload.pack"),
        layout
            .cache
            .parent()
            .unwrap_or(&layout.cache)
            .join("spirv.preload.pack"),
        layout.work.join("census").join("unresolved.tsv"),
        // The prefill marker describes the cache the previous translator produced. After a full
        // translation reset it must not mark the rebuilt cache as complete, or the bounded
        // discovery pass is skipped and the runtime-only blocks are not re-discovered.
        layout.prefilled.clone(),
    ] {
        match fs::remove_file(&path) {
            Ok(()) => {
                if path.file_name().is_some_and(|name| name == "results.tsv") {
                    reset.results = true;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not remove {}: {error}", path.display())),
        }
    }
    let _ = install_root;
    crate::setup::prepare_signature::invalidate(install_root)?;
    crate::setup::prepare_signature::clear_failure(install_root)?;
    Ok(reset)
}

/// Rebuild the shader cache from the archive and the runtime inbox: remove every translation and
/// preparation artifact and the scratch that describes the old blocks. The installed game files,
/// `programs.bin`, `pipeline_keys.bin` and the driver's persisted `pipeline_cache.bin` stay.
///
/// This is the explicit "Rebuild Shader Cache" action. It is destructive on purpose: the player
/// asks for it when a cache built from different scripts or a broken translator must be replaced
/// wholesale, and a partial retranslation would keep the artifact that caused the failure.
pub fn reset_translated_cache(
    game: crate::game::GameKind,
    install_root: &Path,
) -> Result<TranslationReset, String> {
    reset_translated_cache_for_target(game, install_root, crate::runtime::BuildTarget::LinuxGnu)
}

/// [`reset_translated_cache`] for an explicit target. The Windows-native target removes its
/// `work/native-windows/missing` inbox; the Linux and upstream layouts remove
/// `work/native/missing`.
pub fn reset_translated_cache_for_target(
    game: crate::game::GameKind,
    install_root: &Path,
    target: crate::runtime::BuildTarget,
) -> Result<TranslationReset, String> {
    let cancel = crate::setup::CancelToken::new();
    reset_translated_cache_for_target_with_cancel(game, install_root, target, &cancel, &mut |_| {})
}

/// [`reset_translated_cache_for_target`] with cooperative cancellation and per-file progress.
pub fn reset_translated_cache_for_target_with_cancel(
    game: crate::game::GameKind,
    install_root: &Path,
    target: crate::runtime::BuildTarget,
    cancel: &crate::setup::CancelToken,
    on_progress: &mut dyn FnMut(usize),
) -> Result<TranslationReset, String> {
    let layout = ArchiveShaderLayout::for_target(game, install_root, target)?;
    let reset = invalidate_translated_cache_with_cancel(install_root, &layout, cancel, on_progress)?;
    for path in [
        layout.work.clone(),
        layout.missing.clone(),
        layout.prefilled.clone(),
    ] {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("could not remove {}: {error}", path.display()))
                    }
                }
            }
            Err(error) => return Err(format!("could not remove {}: {error}", path.display())),
        }
    }
    Ok(reset)
}

pub fn count_missing_blocks(missing: &Path) -> usize {
    fs::read_dir(missing)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("code_") && name.ends_with(".bin")
                })
                .count()
        })
        .unwrap_or(0)
}

/// The three `manifest.tsv` columns the runtime writes and `build_cache.py` reads.
fn manifest_columns(header: &str) -> Option<(usize, usize, usize, usize)> {
    let columns: Vec<&str> = header.split('\t').collect();
    let at = |name: &str| columns.iter().position(|column| *column == name);
    Some((
        at("code_sha1_16")?,
        at("code_file")?,
        at("ctrl_file")?,
        at("stage")?,
    ))
}

/// One queued block from the runtime discovery inbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedBlock {
    pub hash: String,
    pub code: PathBuf,
    pub ctrl: PathBuf,
}

/// The blocks `manifest.tsv` queues, one row per hash, whose code/control pair is on disk.
///
/// The runtime appends a row every time it meets a block the cache has no translation for; a Play
/// session therefore queues the same hash again on its next run. Keeping the last row per hash
/// makes the queue idempotent without touching the block bytes.
pub fn queued_blocks(dir: &Path) -> Vec<QueuedBlock> {
    let Ok(text) = fs::read_to_string(dir.join("manifest.tsv")) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let Some((hash_at, code_at, ctrl_at, _stage_at)) = manifest_columns(header) else {
        return Vec::new();
    };
    let mut rows: BTreeMap<String, QueuedBlock> = BTreeMap::new();
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        let (Some(hash), Some(code), Some(ctrl)) = (
            fields.get(hash_at),
            fields.get(code_at),
            fields.get(ctrl_at),
        ) else {
            continue;
        };
        if hash.is_empty() {
            continue;
        }
        let code = dir.join(code);
        let ctrl = dir.join(ctrl);
        if !code.is_file() || !ctrl.is_file() {
            continue;
        }
        rows.insert(
            (*hash).to_string(),
            QueuedBlock {
                hash: (*hash).to_string(),
                code,
                ctrl,
            },
        );
    }
    rows.into_values().collect()
}

/// Rewrite `manifest.tsv` with exactly [`queued_blocks`], dropping stale/duplicate rows. Returns
/// the number of distinct queued blocks. A missing manifest is 0, never an error: the inbox is
/// created by the runtime and simply has nothing in it before the first discovery run.
pub fn compact_missing(dir: &Path) -> Result<usize, String> {
    let manifest = dir.join("manifest.tsv");
    let Ok(text) = fs::read_to_string(&manifest) else {
        return Ok(0);
    };
    let Some(header) = text.lines().next() else {
        return Ok(0);
    };
    let Some((hash_at, code_at, ctrl_at, _stage_at)) = manifest_columns(header) else {
        return Ok(0);
    };
    let mut rows: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split('\t').collect();
        let (Some(hash), Some(code), Some(ctrl)) = (
            fields.get(hash_at),
            fields.get(code_at),
            fields.get(ctrl_at),
        ) else {
            continue;
        };
        if hash.is_empty() || !dir.join(code).is_file() || !dir.join(ctrl).is_file() {
            continue;
        }
        rows.insert((*hash).to_string(), line.to_string());
    }
    let mut out = String::with_capacity(text.len().max(64));
    out.push_str(header);
    out.push('\n');
    for line in rows.values() {
        out.push_str(line);
        out.push('\n');
    }
    let temporary = dir.join("manifest.tsv.tmp");
    fs::write(&temporary, out)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &manifest)
        .map_err(|error| format!("could not replace {}: {error}", manifest.display()))?;
    Ok(rows.len())
}

/// The queued blocks whose `.spv` the cache does not have yet.
pub fn pending_blocks(dir: &Path, cache: &Path) -> Vec<QueuedBlock> {
    queued_blocks(dir)
        .into_iter()
        .filter(|block| !cache.join(format!("{}.spv", block.hash)).is_file())
        .collect()
}

/// Remove the code/control pair and the manifest rows of every queued block whose `.spv` the
/// cache now has. A block the translator rejected stays queued (its files are the evidence).
/// Returns `(pruned, remaining)`.
pub fn prune_translated(dir: &Path, cache: &Path) -> Result<(usize, usize), String> {
    let manifest = dir.join("manifest.tsv");
    let Ok(text) = fs::read_to_string(&manifest) else {
        return Ok((0, 0));
    };
    let Some(header) = text.lines().next() else {
        return Ok((0, 0));
    };
    let Some((hash_at, code_at, ctrl_at, _stage_at)) = manifest_columns(header) else {
        return Ok((0, 0));
    };
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    let mut pruned = 0usize;
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split('\t').collect();
        let (Some(hash), Some(code), Some(ctrl)) = (
            fields.get(hash_at),
            fields.get(code_at),
            fields.get(ctrl_at),
        ) else {
            continue;
        };
        if hash.is_empty() {
            continue;
        }
        if cache.join(format!("{hash}.spv")).is_file() {
            for path in [dir.join(code), dir.join(ctrl)] {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("could not remove {}: {error}", path.display()))
                    }
                }
            }
            pruned += 1;
            continue;
        }
        kept.insert((*hash).to_string(), line.to_string());
    }
    let mut out = String::with_capacity(text.len().max(64));
    out.push_str(header);
    out.push('\n');
    for line in kept.values() {
        out.push_str(line);
        out.push('\n');
    }
    let temporary = dir.join("manifest.tsv.tmp");
    fs::write(&temporary, out)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &manifest)
        .map_err(|error| format!("could not replace {}: {error}", manifest.display()))?;
    Ok((pruned, kept.len()))
}

/// Create the discovery inbox without touching blocks an earlier run already queued.
pub fn ensure_inbox(missing: &Path) -> Result<(), String> {
    fs::create_dir_all(missing)
        .map_err(|error| format!("could not create {}: {error}", missing.display()))
}

/// One `build_cache.py --json` terminal event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockTranslationOutcome {
    /// The stage ended and installed at least one translated block.
    Installed { translated: usize, installed: usize },
    /// The stage ran to completion and the harness rejected every block it was given.
    AllRejected { translated: usize, rejected: usize },
    /// Every queued block was already in the cache: the run had nothing to translate.
    NothingMissing,
    /// The stage did not reach a `done` event: the exit status is the authority.
    Failed,
}

/// Parse the `--json` stream `build_cache.py --blocks` writes.
///
/// The script emits one object per step and ends with a `done` event carrying
/// `translated`/`installed`/`rejected`; a failure ends with `{"event":"error",...}` instead. The
/// prose mode prints `ERROR: not one shader came out of the translator` for *both* the "harness
/// rejected every block" and the "nothing at all came out" cases, so it cannot be used to decide
/// whether the step failed. Only a `done` event proves the translator finished every block.
pub fn parse_block_translation(stdout: &str) -> BlockTranslationOutcome {
    let mut outcome = BlockTranslationOutcome::Failed;
    let mut finished = false;
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match value.get("event").and_then(|event| event.as_str()) {
            Some("done") => {
                finished = true;
                let field = |name: &str| {
                    value
                        .get(name)
                        .and_then(|number| number.as_u64())
                        .unwrap_or(0) as usize
                };
                outcome = if field("installed") > 0 {
                    BlockTranslationOutcome::Installed {
                        translated: field("translated"),
                        installed: field("installed"),
                    }
                } else if field("translated") == 0 {
                    // `--blocks` with every queued block already cached: `build_cache.py` prints
                    // `done(translated=0, installed=0, rejected=0)` and exits 0. This is a
                    // completed run, not an all-rejected one.
                    BlockTranslationOutcome::NothingMissing
                } else {
                    BlockTranslationOutcome::AllRejected {
                        translated: field("translated"),
                        rejected: field("rejected"),
                    }
                };
            }
            // `build_cache.py` emits the `done` event *before* its `copied == 0` guard, so an
            // all-rejected run always carries a trailing `error` event. Once `done` has been
            // seen, that companion event no longer decides the outcome; the counts do. Every
            // other failure path returns before `done`, so an `error` with no `done` is fatal.
            Some("error") if !finished => outcome = BlockTranslationOutcome::Failed,
            _ => {}
        }
    }
    outcome
}

/// The rows a `build_cache.py` run produced without a `.spv`, read from the harness
/// `results.tsv` in the stage directory.
///
/// `build_cache.py` only reports counts; Setup's log and a developer need the hashes and the
/// harness status to tell an unimplemented instruction form from a translator bug. Returns
/// `(hash, status, message)` for every row that carries no `.spv`.
pub fn rejected_block_rows(results: &Path) -> Vec<(String, String, String)> {
    let Ok(text) = fs::read_to_string(results) else {
        return Vec::new();
    };
    let mut lines = text.lines();
    let Some(header) = lines.next() else {
        return Vec::new();
    };
    let columns: Vec<&str> = header.split('\t').collect();
    // The harness owns this header (`Program.cs` `WriteResults`); if the layout changes, return
    // nothing rather than misreading a column.
    let (Some(hash_at), Some(status_at)) = (
        columns.iter().position(|column| *column == "hash"),
        columns.iter().position(|column| *column == "status"),
    ) else {
        return Vec::new();
    };
    let message_at = columns.iter().position(|column| *column == "error");
    let mut rows = Vec::new();
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        let Some(hash) = fields.get(hash_at) else {
            continue;
        };
        let status = fields.get(status_at).copied().unwrap_or("").to_string();
        // A translated block has status `ok`/`ok-retry`; everything else produced no `.spv`.
        if status == "ok" || status == "ok-retry" {
            continue;
        }
        let message = message_at
            .and_then(|index| fields.get(index))
            .copied()
            .unwrap_or("")
            .to_string();
        rows.push(((*hash).to_string(), status, message));
    }
    rows
}

/// Number of `ds_debug:` lines the prefill has written so far. Reads only the bytes appended
/// since `position`; the caller keeps the position between polls.
pub fn read_ds_debug(log: &Path, position: &mut u64) -> usize {
    let Ok(mut file) = fs::File::open(log) else {
        return 0;
    };
    if file.seek(SeekFrom::Start(*position)).is_err() {
        return 0;
    }
    let mut buffer = Vec::new();
    if file.read_to_end(&mut buffer).is_err() {
        return 0;
    }
    *position += buffer.len() as u64;
    buffer
        .windows(b"ds_debug:".len())
        .filter(|window| *window == b"ds_debug:")
        .count()
}

/// The runtime's own crash line from a prefill log, if the run died instead of finishing.
///
/// A boot that loses its launch switches faults before it names any block: the log ends
/// with `crash: HOST EXCEPTION 0xC0000005 ...` and `crash:   reading address ...`. Setup reports
/// that line instead of only "exited non-zero without naming a block", which reads like a
/// completed cache with nothing missing. The note is read from the last 64 KiB and is only used
/// for the failure detail; it never changes a step result.
pub fn prefill_crash_note(log: &Path) -> Option<String> {
    const TAIL: u64 = 64 * 1024;
    let mut file = fs::File::open(log).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let after = |needle: &str| {
        text.lines().find_map(|line| {
            let index = line.find(needle)?;
            // Keep the text after the `crash: ` prefix, not after the needle: the needle is only
            // a locator, so `HOST EXCEPTION` stays in the note.
            let note = line[index + "crash: ".len()..].trim();
            (!note.is_empty()).then(|| note.to_string())
        })
    };
    let host = after("crash: HOST EXCEPTION")?;
    Some(match after("crash:   reading address") {
        // The parenthetical repeats the whole reservation; the address is the useful part.
        Some(detail) => {
            let short = detail.split(" (").next().unwrap_or(&detail).trim();
            format!("{host}; {short}")
        }
        None => host,
    })
}

/// The runtime's own explanation for a prefill that named no block and had to be stopped by the
/// 120 s cap.
///
/// A healthy run whose cache already has every runtime-generated block names nothing and is the
/// normal "0 collected" second run; it must not be reported as a timeout. A run that actually
/// died, or that never reached the renderer, must not be reported as "nothing was missing"
/// either. This mirrors the upstream `prefill_failure` split: the crash tail, then the last
/// error/fatal line, then a run whose log stops before 5 s.
pub fn prefill_timeout_note(log: &Path) -> Option<String> {
    if let Some(note) = prefill_crash_note(log) {
        return Some(note);
    }
    const TAIL: u64 = 64 * 1024;
    let mut file = fs::File::open(log).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let message = |line: &str| {
        line.split_once("] ")
            .map(|(_, rest)| rest.trim())
            .unwrap_or_else(|| line.trim())
            .to_string()
    };
    for line in text.lines().rev() {
        let body = message(line);
        if body.is_empty()
            || body.starts_with("frame times:")
            || body.starts_with("no frame presented")
        {
            continue;
        }
        // The runtime writes `[ 1.234 E t123 main] ...`; a healthy run only has I/W lines.
        if line.starts_with('[') && (line.contains(" E ") || line.contains(" F ")) {
            return Some(body);
        }
    }
    let last = text.lines().rev().find_map(|line| {
        let rest = line.strip_prefix('[')?;
        rest.split_whitespace().next()?.parse::<f64>().ok()
    })?;
    (last < 5.0)
        .then(|| format!("the run stopped {last:.1} s in, before the renderer drew anything"))
}

/// Write `<install>/build/prefilled`. The note is for the Setup log and the step detail; it is
/// not parsed, so the value is always a short human sentence.
pub fn write_prefilled(install_root: &Path, note: &str) -> Result<(), String> {
    let path = install_root.join("build").join("prefilled");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = note.trim().to_string();
    text.push('\n');
    fs::write(&path, text).map_err(|error| format!("could not write {}: {error}", path.display()))
}

/// Environment for a native headless run (discovery or `--prepare-shaders`).
///
/// It uses the reference environment: the RomFS is `<install>/romfs` (not the Proton
/// `game/romfs-301` junction, which `done` creates *after* the shaders step), the audio sink is
/// silent but paced, and every Proton/Wine-only variable is removed even when a shared
/// `launch.env` carries one. `launch.env` still wins over the base switches.
pub fn native_runtime_environment(
    install_root: &Path,
    log: &Path,
    discovery: bool,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
    let ini = install_root.join("nxrt.ini");
    if ini.is_file() {
        env.insert("NXRT_INI".into(), ini.to_string_lossy().into_owned());
    }
    env.insert(
        "NXRT_FS_ROMFS".into(),
        install_root.join("romfs").to_string_lossy().into_owned(),
    );
    env.insert(
        "NXRT_FS_SAVE_DIR".into(),
        install_root.join("save").to_string_lossy().into_owned(),
    );
    env.insert(
        "NXRT_NVN_SHADER_CACHE".into(),
        install_root
            .join("shader_cache")
            .join("spirv")
            .to_string_lossy()
            .into_owned(),
    );
    if discovery {
        env.insert(
            "NXRT_NVN_DUMP_MISSING".into(),
            install_root
                .join("work")
                .join("native")
                .join("missing")
                .to_string_lossy()
                .into_owned(),
        );
        // Names the samplers that read the stencil plane through a float sampler; the patcher
        // turns those into legal uint samplers. A fresh cache has no such lines without this.
        env.insert("NXRT_NVN_DS_DEBUG".into(), "1".into());
        // The prefill is a real run without a window: it initialises audio, and a silent paced
        // sink keeps the player from hearing the title music during Setup.
        env.insert("NXRT_AUDIO_SINK".into(), "paced".into());
    }
    for (key, value) in crate::backend::native_linux::NATIVE_BASE_ENV {
        env.insert(key.to_string(), value.to_string());
    }
    crate::setup::host_env::HostEnvironment::apply_runtime_env(&mut env);
    if let Some(shared) = crate::backend::proton::read_launch_env(&install_root.join("launch.env"))
    {
        for (key, value) in shared {
            env.insert(key, value);
        }
    }
    env.retain(|key, _| !crate::backend::native_linux::is_proton_only_variable(key));
    env.remove("XC2_SHADER_HARNESS");
    env
}

/// The native headless command. `cwd` is `<install>/work/native` and `--exefs` is the bare
/// `exefs` name: the unchanged boot appends `\module`, so the literal `exefs\<module>` links are
/// the only shape that resolves on Linux.
pub fn native_run_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    discovery: bool,
    pipeline: bool,
) -> AdapterCommand {
    let mut args = vec![
        "--exefs".into(),
        crate::backend::native_linux::NATIVE_EXEFS_ARG.into(),
        "--link".into(),
        "host".into(),
        "--gfx".into(),
        "headless".into(),
        "--log".into(),
        log.to_string_lossy().into_owned(),
    ];
    if pipeline {
        args.push("--prepare-shaders".into());
    }
    AdapterCommand {
        program: executable.to_path_buf(),
        args,
        cwd: native_work_dir(install_root),
        env: native_runtime_environment(install_root, log, discovery)
            .into_iter()
            .collect(),
    }
}

pub fn native_work_dir(install_root: &Path) -> PathBuf {
    install_root.join("work").join("native")
}

/// The bounded `--prepare-shaders` command. `force` asks the runtime to rebuild instead of
/// reporting "cache already ready"; the launcher only passes it when a persisted cache the marker
/// claims is missing, because the runtime's own key check cannot see that.
pub fn native_prepare_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    force: bool,
) -> AdapterCommand {
    let mut command = native_run_command(install_root, executable, log, false, true);
    if force {
        command.args.push("--force-prepare".into());
    }
    command
}

/// XB3 counterpart of [`native_run_command`]. The XB3 boot takes an **absolute**
/// `--exefs build/exefs-patched` and runs from the install root: unlike the XB2 build script it
/// does not create the literal `work/native/exefs\<module>` links. The environment is the XB3
/// planner's contract (`XC2_301_BOOTPARAM/VAMM`, Japanese language, `NXRT_AOC_DIR`, the player's
/// own `romfs_source()`), never the XB2 `launch.env` or the XB2 `game/romfs-301` junction.
pub fn xb3_native_run_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    discovery: bool,
    pipeline: bool,
) -> AdapterCommand {
    let paths = crate::setup::xb3::Xb3Paths::new(install_root);
    let mut env = BTreeMap::new();
    env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
    if paths.ini.is_file() {
        env.insert("NXRT_INI".into(), paths.ini.to_string_lossy().into_owned());
    }
    for (key, value) in crate::setup::xb3::XB3_LAUNCH_SET {
        env.insert(key.to_string(), value.to_string());
    }
    env.insert(
        "NXRT_SYSTEM_LANGUAGE".into(),
        crate::setup::xb3::XB3_REQUIRED_LANGUAGE.to_string(),
    );
    env.insert(
        "NXRT_FS_ROMFS".into(),
        paths.romfs_source().to_string_lossy().into_owned(),
    );
    env.insert(
        "NXRT_FS_SAVE_DIR".into(),
        paths.save.to_string_lossy().into_owned(),
    );
    env.insert(
        "NXRT_NVN_SHADER_CACHE".into(),
        paths.shader_cache.to_string_lossy().into_owned(),
    );
    env.insert(
        "NXRT_FS_MODS".into(),
        paths.mods.to_string_lossy().into_owned(),
    );
    if let Some(aoc) = paths.aoc_dir() {
        env.insert("NXRT_AOC_DIR".into(), aoc.to_string_lossy().into_owned());
    }
    if discovery {
        env.insert(
            "NXRT_NVN_DUMP_MISSING".into(),
            paths.missing_shaders.to_string_lossy().into_owned(),
        );
        env.insert("NXRT_NVN_DS_DEBUG".into(), "1".into());
        env.insert("NXRT_AUDIO_SINK".into(), "paced".into());
    }
    crate::setup::host_env::HostEnvironment::apply_runtime_env(&mut env);
    let mut args = vec![
        "--exefs".into(),
        paths.patched_exefs.to_string_lossy().into_owned(),
        "--link".into(),
        "host".into(),
        "--gfx".into(),
        "headless".into(),
        "--log".into(),
        log.to_string_lossy().into_owned(),
    ];
    if pipeline {
        args.push("--prepare-shaders".into());
    }
    AdapterCommand {
        program: executable.to_path_buf(),
        args,
        cwd: install_root.to_path_buf(),
        env: env.into_iter().collect(),
    }
}

/// XB3 counterpart of [`native_prepare_command`].
pub fn xb3_prepare_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    force: bool,
) -> AdapterCommand {
    let mut command = xb3_native_run_command(install_root, executable, log, false, true);
    if force {
        command.args.push("--force-prepare".into());
    }
    command
}

// ---- optional bounded headless discovery ---------------------------------------------------------------------------------------
// A first complete shader cache only names the blocks the archive walk can reach. The blocks the game generates at runtime are found
// by playing, and the raster states and runtime-only programs a Play session draws are recorded in `pipeline_keys.bin`. Setup can run
// one bounded headless pass to collect both ahead of the pipeline precompile, but only when the user drops a script into the
// install or points `XC2_DISCOVERY_SCRIPT` at one. Without either, Setup does nothing here: the player never has to
// walk the game by hand, and a normal Setup does not run the pass.
//
// The pass never touches the real save: it copies `save/` to `work/native/discovery-save` and points `NXRT_FS_SAVE_DIR` there, so the
// scripted traversal can load a slot and move without writing the player's data. The copy is a scratch folder inside the install.

/// `<install>/work/native/discovery`: scratch save copy, output folder and the stamp of the last pass.
pub fn discovery_dir(install_root: &Path) -> PathBuf {
    native_work_dir(install_root).join("discovery")
}

/// The save copy the discovery pass loads from (never the real `save/`).
pub fn discovery_save_dir(install_root: &Path) -> PathBuf {
    discovery_dir(install_root).join("save")
}

/// `<install>/work/native/discovery.stamp`: the inputs of the last completed pass, so an unchanged save + script + build is not
/// replayed on every Setup.
pub fn discovery_stamp(install_root: &Path) -> PathBuf {
    discovery_dir(install_root).join("discovery.stamp")
}

/// The opt-in script for the discovery pass. `XC2_DISCOVERY_SCRIPT` wins when it names an existing file; otherwise a
/// `work/native/discovery.nxs` in the install opts in. `None` means the pass is skipped.
pub fn discovery_script(install_root: &Path) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("XC2_DISCOVERY_SCRIPT") {
        let path = PathBuf::from(explicit);
        if !path.as_os_str().is_empty() && path.is_file() {
            return Some(path);
        }
    }
    let local = native_work_dir(install_root).join("discovery.nxs");
    local.is_file().then_some(local)
}

fn fnv64(bytes: &[u8], mut hash: u64) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn discovery_path_identity(path: &Path) -> String {
    let meta = fs::metadata(path);
    match meta {
        Ok(meta) => {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            format!("{}:{}:{}", path.display(), meta.len(), modified)
        }
        Err(_) => format!("{}:missing", path.display()),
    }
}

fn tree_identity(root: &Path, out: &mut String) {
    let mut entries: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                entries.push(path);
            }
        }
    }
    entries.sort();
    for path in entries {
        out.push_str(&discovery_path_identity(&path));
        out.push('\n');
    }
}

/// Identity of one discovery pass: the script bytes, the save tree, the executable, and the shader cache stamp. Play appending keys
/// does not invalidate it, so a second Setup with the same inputs skips the pass instead of replaying an unchanged traversal.
pub fn discovery_signature(install_root: &Path, executable: &Path, script: &Path) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    if let Ok(bytes) = fs::read(script) {
        hash = fnv64(&bytes, hash);
    }
    let mut tree = String::new();
    tree.push_str(&discovery_path_identity(executable));
    tree.push('\n');
    tree_identity(&install_root.join("save"), &mut tree);
    hash = fnv64(tree.as_bytes(), hash);
    hash = fnv64(
        discovery_path_identity(&install_root.join("build").join("shader-cache-stamp.json"))
            .as_bytes(),
        hash,
    );
    format!("{hash:016x}")
}

/// Copy a save tree to the discovery scratch folder, replacing the previous copy. Symlinks are skipped (a save folder has none),
/// and the destination is always inside `work/native`, never the real save.
pub fn refresh_discovery_save(source: &Path, destination: &Path) -> Result<u64, String> {
    if destination.exists() {
        fs::remove_dir_all(destination)
            .map_err(|error| format!("could not clear {}: {error}", destination.display()))?;
    }
    fs::create_dir_all(destination)
        .map_err(|error| format!("could not create {}: {error}", destination.display()))?;
    if !source.is_dir() {
        return Ok(0);
    }
    let mut copied = 0u64;
    let mut stack = vec![(source.to_path_buf(), destination.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        let read = fs::read_dir(&from)
            .map_err(|error| format!("could not read {}: {error}", from.display()))?;
        for entry in read {
            let entry =
                entry.map_err(|error| format!("could not read {}: {error}", from.display()))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("could not stat {}: {error}", entry.path().display()))?;
            let target = to.join(entry.file_name());
            if kind.is_dir() {
                fs::create_dir_all(&target)
                    .map_err(|error| format!("could not create {}: {error}", target.display()))?;
                stack.push((entry.path(), target));
            } else if kind.is_file() {
                fs::copy(entry.path(), &target).map_err(|error| {
                    format!(
                        "could not copy {} to {}: {error}",
                        entry.path().display(),
                        target.display()
                    )
                })?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

/// The bounded headless discovery command. Same boot shape as Play (`headless`, the install's own ExeFS), but it loads the scratch
/// save copy and runs the opt-in script through the runtime's test harness. `game` picks the working directory Play uses, so the
/// `pipeline_keys.bin` the pass appends is the file the next Play reads (install root for XB3, `work/native` for XB2).
pub fn discovery_run_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    script: &Path,
    save_dir: &Path,
    game: crate::game::GameKind,
) -> AdapterCommand {
    let mut command = match game {
        crate::game::GameKind::Xc3 => {
            xb3_native_run_command(install_root, executable, log, false, false)
        }
        crate::game::GameKind::Xc2 => {
            native_run_command(install_root, executable, log, false, false)
        }
        // The XB1 shader step runs its own bounded headless command; this branch keeps the same
        // shape so a scripted pass would still start `xc1_boot` correctly.
        crate::game::GameKind::Xc1 => {
            crate::setup::xb1::xb1_native_run_command(install_root, executable, log, true, false)
        }
        // XBX uses its own boot environment and the same bounded headless shape.
        crate::game::GameKind::Xcx => {
            crate::setup::xcx::xcx_native_run_command(install_root, executable, log, true, false)
        }
    };
    let out = discovery_dir(install_root).join("out");
    let missing = native_work_dir(install_root).join("missing");
    let overrides = [
        (
            "NXRT_FS_SAVE_DIR".to_string(),
            save_dir.to_string_lossy().into_owned(),
        ),
        (
            "NXRT_TEST_SCRIPT".to_string(),
            script.to_string_lossy().into_owned(),
        ),
        (
            "NXRT_TEST_OUT".to_string(),
            out.to_string_lossy().into_owned(),
        ),
        (
            "NXRT_TEST_SHOT_DIR".to_string(),
            discovery_dir(install_root)
                .join("out")
                .join("shots")
                .to_string_lossy()
                .into_owned(),
        ),
        ("NXRT_TEST_TRACE".to_string(), "none".to_string()),
        ("NXRT_TEST_FRAME_SOURCE".to_string(), "tick".to_string()),
        ("NXRT_TEST_WALL_TIMEOUT_S".to_string(), "85".to_string()),
        ("NXRT_TEST_FREEZE_EXIT".to_string(), "0".to_string()),
        (
            "NXRT_NVN_DUMP_MISSING".to_string(),
            missing.to_string_lossy().into_owned(),
        ),
        ("NXRT_AUDIO_SINK".to_string(), "paced".to_string()),
    ];
    for (key, value) in overrides {
        if let Some(slot) = command.env.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value;
        } else {
            command.env.push((key, value));
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-archive-shaders-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn payload(root: &Path, relative: &str) -> ArchiveShaderTools {
        let dir = root.join(relative);
        fs::create_dir_all(&dir).unwrap();
        for script in [
            BUILD_CACHE_SCRIPT,
            EXTRACT_EMBEDDED_SCRIPT,
            ARD_INDEX_SCRIPT,
        ] {
            fs::write(dir.join(script), b"print('fixture')\n").unwrap();
        }
        ArchiveShaderTools::resolve(root).unwrap()
    }

    #[test]
    fn tools_resolve_both_reference_layouts_and_prefer_the_legacy_shader_path() {
        let root = TempDir::new("tools");
        let legacy = payload(&root.0, "tools/shader/cache");
        assert_eq!(legacy.shader_dir, root.0.join("tools/shader/cache"));
        assert!(legacy.build_cache().is_file());

        let modern_root = TempDir::new("tools-modern");
        let dir = modern_root.0.join("tools/shader-cache");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(BUILD_CACHE_SCRIPT), b"").unwrap();
        let modern = ArchiveShaderTools::resolve(&modern_root.0).unwrap();
        assert_eq!(modern.shader_dir, modern_root.0.join("tools/shader-cache"));
        assert!(ArchiveShaderTools::resolve(&root.0.join("missing")).is_none());
    }

    #[test]
    fn the_archive_is_discovered_from_the_profile_not_from_an_unrelated_ard() {
        let root = TempDir::new("archive");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("junk.ard"), b"x").unwrap();
        assert!(discover_archive(&root.0.join("romfs")).is_none());
        fs::write(root.0.join("romfs").join("bf2.ard"), b"x").unwrap();
        assert_eq!(
            discover_archive(&root.0.join("romfs")).unwrap(),
            root.0.join("romfs").join("bf2.ard")
        );
        let xc3 = TempDir::new("archive-xc3");
        fs::create_dir_all(xc3.0.join("romfs")).unwrap();
        fs::write(xc3.0.join("romfs").join("bf3.ard"), b"x").unwrap();
        assert_eq!(
            discover_archive(&xc3.0.join("romfs")).unwrap(),
            xc3.0.join("romfs").join("bf3.ard")
        );
    }

    #[test]
    fn profile_layout_uses_only_its_own_archive_and_xb1_needs_none() {
        use crate::game::GameKind;
        use crate::runtime::BuildTarget;

        let xb1 = TempDir::new("layout-xb1");
        fs::create_dir_all(xb1.0.join("romfs")).unwrap();
        let layout = ArchiveShaderLayout::resolve_for(GameKind::Xc1, &xb1.0).unwrap();
        assert!(layout.archive.as_os_str().is_empty());
        assert_eq!(layout.cache, xb1.0.join("shader_cache/spirv"));
        assert_eq!(layout.work, xb1.0.join("build/shader-cache"));
        assert_eq!(layout.prefilled, xb1.0.join("build/prefilled"));
        assert_eq!(layout.stamp, xb1.0.join("build/shader-cache-stamp.json"));
        // Even a different title's archive does not become the XB1 input.
        fs::write(xb1.0.join("romfs/bf2.ard"), b"wrong title").unwrap();
        let layout = ArchiveShaderLayout::resolve_for(GameKind::Xc1, &xb1.0).unwrap();
        assert!(layout.archive.as_os_str().is_empty());
        assert!(
            crate::setup::shader_census::sources_for(GameKind::Xc1, &xb1.0)
                .unwrap()
                .is_empty()
        );

        for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xcx] {
            let root = TempDir::new(&format!("layout-{}", game.profile().label));
            let romfs = root.0.join("romfs");
            fs::create_dir_all(&romfs).unwrap();
            let expected = game.profile().romfs_archive.unwrap();
            for other in ["bf2.ard", "bf3.ard", "sts.ard"]
                .into_iter()
                .filter(|name| *name != expected)
            {
                fs::write(romfs.join(other), b"wrong title").unwrap();
            }
            let error = ArchiveShaderLayout::resolve_for(game, &root.0).unwrap_err();
            assert!(error.contains(expected), "{game}: {error}");
            assert!(!error.contains("expected one of"), "{game}: {error}");
            assert!(
                crate::setup::shader_census::sources_for(game, &root.0).is_err(),
                "{game}: census must not adopt another title's archive"
            );
            fs::write(romfs.join(expected), b"profile archive").unwrap();
            let layout = ArchiveShaderLayout::resolve_for(game, &root.0).unwrap();
            assert_eq!(layout.archive, romfs.join(expected), "{game}");
        }

        let no_archive = TempDir::new("layout-windows-xb1");
        fs::create_dir_all(no_archive.0.join("romfs")).unwrap();
        let layout = ArchiveShaderLayout::for_target(
            GameKind::Xc1,
            &no_archive.0,
            BuildTarget::WindowsNative,
        )
        .unwrap();
        assert!(layout.archive.as_os_str().is_empty());
        assert_eq!(
            layout.missing,
            no_archive.0.join("work/native-windows/missing")
        );
        assert_eq!(
            layout.prefill_log,
            no_archive.0.join("work/native-windows/logs/prefill.log")
        );
    }

    #[test]
    fn target_reset_clears_only_the_selected_platform_inbox_for_every_title() {
        use crate::game::GameKind;
        use crate::runtime::BuildTarget;

        for game in [GameKind::Xc2, GameKind::Xc3, GameKind::Xc1, GameKind::Xcx] {
            for target in [BuildTarget::WindowsNative, BuildTarget::LinuxGnu] {
                let root = TempDir::new(&format!("reset-{}-{target:?}", game.profile().label));
                let romfs = root.0.join("romfs");
                fs::create_dir_all(&romfs).unwrap();
                if let Some(name) = game.profile().romfs_archive {
                    fs::write(romfs.join(name), b"archive").unwrap();
                }
                let layout = ArchiveShaderLayout::for_target(game, &root.0, target).unwrap();
                let windows_inbox = root.0.join("work/native-windows/missing");
                let linux_inbox = root.0.join("work/native/missing");
                let seed = || {
                    fs::create_dir_all(&layout.cache).unwrap();
                    fs::write(layout.cache.join("aaaa.spv"), b"spv").unwrap();
                    fs::write(
                        layout.cache.join("results.tsv"),
                        b"hash\tstage\naaaa\tvertex\n",
                    )
                    .unwrap();
                    fs::create_dir_all(&layout.work).unwrap();
                    fs::write(layout.work.join("scratch"), b"x").unwrap();
                    write_prefilled(&root.0, "old").unwrap();
                    fs::create_dir_all(&windows_inbox).unwrap();
                    fs::write(windows_inbox.join("windows.block"), b"win").unwrap();
                    fs::create_dir_all(&linux_inbox).unwrap();
                    fs::write(linux_inbox.join("linux.block"), b"linux").unwrap();
                };

                seed();
                let reset = reset_translated_cache_for_target(game, &root.0, target).unwrap();
                assert_eq!(reset.spv, 1, "{game} {target:?}");
                assert!(!layout.cache.join("aaaa.spv").exists());
                assert!(!layout.cache.join("results.tsv").exists());
                assert!(!layout.work.exists());
                assert!(!layout.prefilled.exists());
                match target {
                    BuildTarget::WindowsNative => {
                        assert!(!windows_inbox.exists(), "{game} Windows inbox cleared");
                        assert!(linux_inbox.is_dir(), "{game} Linux inbox preserved");
                    }
                    BuildTarget::LinuxGnu => {
                        assert!(!linux_inbox.exists(), "{game} Linux inbox cleared");
                        assert!(windows_inbox.is_dir(), "{game} Windows inbox preserved");
                    }
                    BuildTarget::WindowsGnu => {}
                }
            }
        }
    }

    #[test]
    fn commands_carry_the_archive_and_never_a_proton_or_backend_argument() {
        let root = TempDir::new("commands");
        let tools = payload(&root.0, "tools/shader-cache");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("bf2.ard"), b"ard").unwrap();
        let layout = ArchiveShaderLayout::resolve(&root.0).unwrap();
        let harness = root.0.join("spirv_harness");
        fs::write(&harness, b"\x7fELF").unwrap();
        let python = Path::new("/usr/bin/python3");

        let archive = tools.translate_archive_command(python, &layout, &harness, 8, false);
        assert_eq!(archive.program, python);
        assert!(archive.args.contains(&"--ard".into()));
        assert!(archive
            .args
            .contains(&layout.archive.to_string_lossy().into_owned()));
        assert!(archive.args.contains(&"--no-val".into()));
        assert!(!archive.args.iter().any(|arg| arg.contains("proton")));
        assert!(!archive.args.iter().any(|arg| arg.contains("umu")));
        let refresh = tools.translate_archive_command(python, &layout, &harness, 8, true);
        assert!(refresh.args.contains(&"--refresh".into()));

        let blocks = tools.translate_blocks_command(python, &layout, &harness, &layout.missing, 4);
        assert!(blocks.args.contains(&"--blocks".into()));
        assert!(blocks
            .args
            .contains(&layout.missing.to_string_lossy().into_owned()));
        assert!(blocks.args.contains(&"--work".into()));
        assert!(blocks
            .args
            .contains(&layout.work.to_string_lossy().into_owned()));
        assert!(!blocks.args.contains(&"--ard".into()));

        let programs = tools.extract_programs_command(python, &layout, 8);
        assert!(programs.args.contains(&"--programs-only".into()));
        assert!(programs
            .args
            .contains(&layout.programs.to_string_lossy().into_owned()));
    }

    #[test]
    fn stamp_mismatch_is_a_different_stamp_and_a_corrupt_file_is_ignored() {
        let root = TempDir::new("stamp");
        let tools = payload(&root.0, "tools/shader-cache");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("bf2.ard"), b"one").unwrap();
        let layout = ArchiveShaderLayout::resolve(&root.0).unwrap();
        let harness = root.0.join("spirv_harness");
        fs::write(&harness, b"\x7fELF-one").unwrap();
        let first = stamp_for(&tools, &layout, &harness);

        fs::write(&harness, b"\x7fELF-two-different").unwrap();
        let second = stamp_for(&tools, &layout, &harness);
        assert_ne!(first.harness, second.harness);

        write_stamp(&layout.stamp, &first).unwrap();
        assert_eq!(read_stamp(&layout.stamp), Some(first));
        fs::write(&layout.stamp, b"{not json").unwrap();
        assert!(read_stamp(&layout.stamp).is_none());
    }

    #[test]
    fn harness_cache_identity_follows_the_manifest_not_the_build_timestamp() {
        let root = TempDir::new("stamp-manifest");
        let tools = payload(&root.0, "tools/shader-cache");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("bf2.ard"), b"one").unwrap();
        let layout = ArchiveShaderLayout::resolve(&root.0).unwrap();
        let dir = root.0.join("harness");
        fs::create_dir_all(&dir).unwrap();
        let harness = dir.join(crate::toolchain::HARNESS_EXECUTABLE);

        let write_manifest = |executable: &[u8], digest: &str| {
            fs::write(&harness, executable).unwrap();
            let sha = format!("{:x}", Sha256::digest(executable));
            let manifest = crate::toolchain::HarnessManifest {
                schema: 1,
                contract: crate::toolchain::HARNESS_CONTRACT_VERSION,
                version: crate::toolchain::HARNESS_VERSION.into(),
                source_digest: digest.into(),
                sdk: Some("10.0.114".into()),
                framework: Some("net10.0".into()),
                runtime_identifier: Some("linux-x64".into()),
                ryubing_commit: None,
                executable: crate::toolchain::HARNESS_EXECUTABLE.into(),
                executable_sha256: sha.clone(),
                files: vec![crate::toolchain::HarnessFile {
                    path: crate::toolchain::HARNESS_EXECUTABLE.into(),
                    size: executable.len() as u64,
                    sha256: sha,
                }],
            };
            fs::write(
                dir.join(crate::toolchain::HARNESS_MANIFEST_FILE),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
        };

        write_manifest(b"\x7fELF-build-one", "source-a");
        let first = stamp_for(&tools, &layout, &harness);
        // A rebuild on another compatible SDK changes the executable bytes and timestamps while
        // the translator source identity stays the same.
        write_manifest(b"\x7fELF-build-two-different", "source-a");
        let second = stamp_for(&tools, &layout, &harness);
        assert_eq!(first.harness, second.harness);
        assert_eq!(first.harness, "1:source-a");

        // A changed patch or dependency pin changes the source digest and invalidates the cache.
        write_manifest(b"\x7fELF-build-two-different", "source-b");
        let third = stamp_for(&tools, &layout, &harness);
        assert_ne!(first.harness, third.harness);
    }

    #[test]
    fn windows_exe_harness_manifest_uses_the_source_identity_not_a_timestamp() {
        let root = TempDir::new("stamp-windows-manifest");
        let dir = root.0.join("harness");
        fs::create_dir_all(&dir).unwrap();
        let harness = dir.join("spirv_harness.exe");
        fs::write(&harness, b"MZ-windows-harness").unwrap();
        let sha = format!("{:x}", Sha256::digest(fs::read(&harness).unwrap()));
        let manifest = serde_json::json!({
            "schema": 1,
            "contract": crate::toolchain::HARNESS_CONTRACT_VERSION,
            "version": crate::toolchain::HARNESS_VERSION,
            "source_digest": "source-windows",
            "runtime_identifier": "win-x64",
            "executable": "spirv_harness.exe",
            "executable_sha256": sha,
            "files": [{
                "path": "spirv_harness.exe",
                "size": fs::metadata(&harness).unwrap().len(),
                "sha256": sha,
            }],
        });
        fs::write(
            dir.join(crate::toolchain::HARNESS_MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert_eq!(harness_cache_identity(&harness), "1:source-windows");
    }

    #[test]
    fn completion_requires_spv_results_and_the_prefill_marker() {
        let root = TempDir::new("complete");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs/bf2.ard"), b"archive").unwrap();
        let cache = root.0.join("shader_cache").join("spirv");
        fs::create_dir_all(&cache).unwrap();
        assert!(!native_shaders_complete(&root.0));

        // A `.spv` without its `results.tsv` row is an orphan and is not "scanned".
        fs::write(cache.join("results.tsv"), b"hash\tresources\n").unwrap();
        fs::write(cache.join("one.spv"), b"spv").unwrap();
        let orphan = scan(&root.0);
        assert_eq!(orphan.spv, 1);
        assert_eq!(orphan.rows, 0);
        assert_eq!(orphan.orphans, 1);
        assert!(orphan.results);
        assert!(!orphan.scanned());

        fs::write(cache.join("results.tsv"), b"hash\tresources\none\t\n").unwrap();
        let partial = scan(&root.0);
        assert_eq!(partial.spv, 1);
        assert_eq!(partial.rows, 1);
        assert_eq!(partial.orphans, 0);
        assert!(partial.results);
        assert!(partial.scanned());
        assert!(!partial.prefilled);
        assert!(!partial.native_complete());

        write_prefilled(&root.0, "1 collected and translated").unwrap();
        // The translated cache and prefill marker alone are not complete: the pipeline
        // preparation the executable runs after a relink must have finished too.
        assert!(!native_shaders_complete(&root.0));
        let exe = root.0.join("xc2_boot");
        fs::write(&exe, b"\x7fELFfixture").unwrap();
        fs::write(
            root.0.join("shader_cache").join("prepare.state"),
            b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\ncomplete: 0\n",
        )
        .unwrap();
        assert!(!native_shaders_complete(&root.0));
        fs::write(
            root.0.join("shader_cache").join("prepare.state"),
            b"key: scheme=3 programs=1 rasters=2 keys=0123456789abcdef keyrecords=1 gpu=GPU driver=1 api=2 cache=abc salt=\n\
programs: 1\nprepared: 1\nmissing: 0\nfailed: 0\ncomplete: 1\n",
        )
        .unwrap();
        // A structurally finished marker without the launcher signature is not reusable: the
        // inputs it was written for are unproven.
        assert!(!native_shaders_complete(&root.0));
        crate::setup::prepare_signature::write_signature(crate::game::GameKind::Xc2, &root.0, &exe)
            .unwrap();
        assert!(native_shaders_complete(&root.0));
        // The link-step invalidation removes the marker and the signature; the cache stays.
        assert!(invalidate_prepare_state(&root.0).unwrap());
        assert!(!root.0.join("shader_cache").join("prepare.state").exists());
        assert!(!native_shaders_complete(&root.0));
        assert!(!invalidate_prepare_state(&root.0).unwrap());
        assert!(cache.join("one.spv").is_file());
        assert_eq!(
            fs::read_to_string(root.0.join("build").join("prefilled")).unwrap(),
            "1 collected and translated\n"
        );
    }

    #[test]
    fn orphan_spv_are_counted_and_invalidated_but_an_unclassifiable_cache_is_kept() {
        let root = TempDir::new("orphans");
        let cache = root.0.join("shader_cache").join("spirv");
        fs::create_dir_all(&cache).unwrap();

        // No `results.tsv`: the cache cannot be classified, so nothing is counted or deleted.
        fs::write(cache.join("a.spv"), b"a").unwrap();
        assert_eq!(count_orphans(&cache), 0);
        assert_eq!(invalidate_orphan_spv(&cache).unwrap(), 0);
        assert!(cache.join("a.spv").is_file());

        // `a` has a row (and a later duplicate row is harmless); `b` and `c` do not.
        fs::write(
            cache.join("results.tsv"),
            b"hash\tgroup\tresources\na\t.\t\na\t.\tb\n",
        )
        .unwrap();
        fs::write(cache.join("b.spv"), b"b").unwrap();
        fs::write(cache.join("c.SPV"), b"c").unwrap();
        assert_eq!(count_results(&cache), 2);
        assert_eq!(orphan_spv(&cache), vec!["b".to_string(), "c".to_string()]);
        assert_eq!(count_orphans(&cache), 2);
        assert!(
            !artifacts_for_layout(&ArchiveShaderLayout::with_archive(&root.0, PathBuf::new()))
                .scanned()
        );

        assert_eq!(invalidate_orphan_spv(&cache).unwrap(), 2);
        assert!(cache.join("a.spv").is_file());
        assert!(!cache.join("b.spv").exists());
        assert!(!cache.join("c.SPV").exists());
        assert_eq!(count_orphans(&cache), 0);
    }

    #[test]
    fn the_discovery_inbox_keeps_every_queued_block_and_dedupes_the_manifest() {
        let root = TempDir::new("inbox");
        let missing = root.0.join("work/native/missing");
        fs::create_dir_all(&missing).unwrap();
        fs::write(missing.join("code_aaa.bin"), b"code").unwrap();
        fs::write(missing.join("ctrl_aaa.bin"), b"ctrl").unwrap();
        fs::write(missing.join("code_bbb.bin"), b"code").unwrap();
        fs::write(missing.join("ctrl_bbb.bin"), b"ctrl").unwrap();
        fs::write(
            missing.join("manifest.tsv"),
            "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
             run_1\tfragment\taaa\tcode_aaa.bin\tctrl_aaa.bin\n\
             run_2\tfragment\taaa\tcode_aaa.bin\tctrl_aaa.bin\n\
             run_3\tvertex\tbbb\tcode_bbb.bin\tctrl_bbb.bin\n\
             run_4\tvertex\tgone\tcode_gone.bin\tctrl_gone.bin\n",
        )
        .unwrap();

        // Creating the inbox never touches blocks an earlier run queued.
        ensure_inbox(&missing).unwrap();
        assert!(missing.join("code_aaa.bin").is_file());
        assert!(missing.join("ctrl_bbb.bin").is_file());

        assert_eq!(compact_missing(&missing).unwrap(), 2);
        let manifest = fs::read_to_string(missing.join("manifest.tsv")).unwrap();
        assert_eq!(manifest.lines().count(), 3, "{manifest}");
        assert_eq!(queued_blocks(&missing).len(), 2);
    }

    #[test]
    fn pending_and_prune_only_retire_blocks_the_cache_already_has() {
        let root = TempDir::new("inbox-cache");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs/bf2.ard"), b"archive").unwrap();
        let missing = root.0.join("work/native/missing");
        let cache = root.0.join("shader_cache/spirv");
        fs::create_dir_all(&missing).unwrap();
        fs::create_dir_all(&cache).unwrap();
        for hash in ["aaa", "bbb"] {
            fs::write(missing.join(format!("code_{hash}.bin")), b"code").unwrap();
            fs::write(missing.join(format!("ctrl_{hash}.bin")), b"ctrl").unwrap();
        }
        fs::write(
            missing.join("manifest.tsv"),
            "id\tstage\tcode_sha1_16\tcode_file\tctrl_file\n\
             run_1\tfragment\taaa\tcode_aaa.bin\tctrl_aaa.bin\n\
             run_2\tfragment\tbbb\tcode_bbb.bin\tctrl_bbb.bin\n",
        )
        .unwrap();

        // `aaa` was translated by a run that did not get to prune; only `bbb` still needs work.
        fs::write(cache.join("aaa.spv"), b"spv").unwrap();
        let pending = pending_blocks(&missing, &cache);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].hash, "bbb");

        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc2));
        assert_eq!(prune_translated(&missing, &cache).unwrap(), (1, 1));
        assert!(!missing.join("code_aaa.bin").exists());
        assert!(missing.join("code_bbb.bin").is_file());
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc2));

        fs::write(cache.join("bbb.spv"), b"spv").unwrap();
        assert!(!shaders_pending(&root.0, crate::game::GameKind::Xc2));
        assert_eq!(prune_translated(&missing, &cache).unwrap(), (1, 0));
        assert!(!missing.join("code_bbb.bin").exists());
        assert_eq!(queued_blocks(&missing).len(), 0);
        // The valid cache entry is never deleted, only the queued copies.
        assert!(cache.join("aaa.spv").is_file());
        assert!(cache.join("bbb.spv").is_file());
    }

    #[test]
    fn an_xc3_install_without_a_current_census_is_always_pending() {
        let root = TempDir::new("xc3-census-gate");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        let archive = root.0.join("romfs").join("bf3.ard");
        fs::write(&archive, b"\0\0\0\0").unwrap();
        let cache = root.0.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();

        // No census yet: the resume gate must not skip the one shaders run that writes it, or the
        // records the zlib-only walk drops are never translated.
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc3));
        // The XB2 path is untouched by the XB3 census gate.
        assert!(!shaders_pending(&root.0, crate::game::GameKind::Xc2));

        let census = crate::setup::shader_census::ensure_census(
            &archive,
            &root.0.join("build/shader-cache/census"),
        )
        .unwrap();
        assert_eq!(census.summary.blocks, 0);
        // A census that describes no block is complete coverage.
        assert!(!shaders_pending(&root.0, crate::game::GameKind::Xc3));

        // A block the census names but the cache misses is pending work even with an empty runtime
        // inbox: the prefill marker alone is not coverage.
        fs::write(
            census.dir.join("manifest.tsv"),
            "id\tstage\tcode_off\tcode_size\tctrl_off\tctrl_size\tprogram_start\tprogram_bytes\tconst_off\tconst_size\tcode_sha1_16\tcode_file\tctrl_file\n\
             run_dropped\tvertex\t0x0\t0x100\t0x0\t0xd8\t0x0\t0x100\t0x0\t0x0\tdropped0000000000\tcode_dropped0000000000.bin\tctrl_dropped0000000000.bin\n",
        )
        .unwrap();
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc3));
        fs::write(cache.join("dropped0000000000.spv"), b"spv").unwrap();
        assert!(!shaders_pending(&root.0, crate::game::GameKind::Xc3));

        // A stale stamp (the archive changed under it) forces the scan again.
        let mut grown = fs::read(&archive).unwrap();
        grown.push(0);
        fs::write(&archive, &grown).unwrap();
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc3));
    }

    #[test]
    fn an_xb1_install_without_a_current_census_is_always_pending() {
        let root = TempDir::new("xb1-census-gate");
        let romfs = root.0.join("romfs");
        let shader_dir = romfs.join("monolib/shader");
        fs::create_dir_all(&shader_dir).unwrap();
        let cache = root.0.join("shader_cache/spirv");
        fs::create_dir_all(&cache).unwrap();

        // One raw `.wishp` pack with a single valid fragment block: header, control at 0x100,
        // shared code at 0x400. This is the XB1 shape the census has to reach without an `.ard`.
        let code = {
            let word: u32 = 2 | (4 << 5) | (5 << 10);
            let mut code = vec![0_u8; 0x60];
            code[..4].copy_from_slice(&word.to_le_bytes());
            code
        };
        let mut pack = vec![0_u8; 0x400];
        pack[..4].copy_from_slice(b"HCPS");
        pack[0x20..0x24].copy_from_slice(&0x400u32.to_le_bytes());
        pack[0x28..0x2c].copy_from_slice(&0x100u32.to_le_bytes());
        pack[0x100..0x104].copy_from_slice(&[0x34, 0x12, 0x76, 0x98]);
        pack[0x104..0x108].copy_from_slice(&201u32.to_le_bytes());
        pack[0x144..0x148].copy_from_slice(&(code.len() as u32).to_le_bytes());
        pack[0x156..0x158].copy_from_slice(&1u16.to_le_bytes());
        pack.resize(0x400 + code.len(), 0);
        pack[0x400..0x400 + code.len()].copy_from_slice(&code);
        fs::write(shader_dir.join("shd_menu.wishp"), &pack).unwrap();

        // No census yet: the resume gate must not skip the one shaders run that writes it.
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc1));
        // The XB2 path is untouched by the XB1 census gate.
        assert!(!shaders_pending(&root.0, crate::game::GameKind::Xc2));

        let sources = crate::setup::shader_census::sources_for_xb1(&romfs).unwrap();
        assert_eq!(sources.len(), 1);
        let census = crate::setup::shader_census::ensure_census_sources(
            &sources,
            &root.0.join("build/shader-cache/census"),
        )
        .unwrap();
        assert_eq!(census.summary.blocks, 1);
        // The static block is not cached yet, so the step still has work.
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc1));
        for hash in crate::setup::shader_census::pending(&census.dir, &cache) {
            fs::write(cache.join(format!("{hash}.spv")), b"spv").unwrap();
        }
        assert!(!shaders_pending(&root.0, crate::game::GameKind::Xc1));

        // A changed source invalidates the census stamp and forces one rescan.
        let mut grown = fs::read(shader_dir.join("shd_menu.wishp")).unwrap();
        grown.push(0);
        fs::write(shader_dir.join("shd_menu.wishp"), grown).unwrap();
        assert!(shaders_pending(&root.0, crate::game::GameKind::Xc1));
    }

    #[test]
    fn the_native_command_uses_the_bare_exefs_name_and_no_proton_variable() {
        let root = TempDir::new("native-command");
        fs::write(root.0.join("launch.env"), b"WINEPREFIX=/nope\nNXRT_X=1\n").unwrap();
        let log = root.0.join("work/native/logs/prefill.log");
        let command = native_run_command(&root.0, &root.0.join("xc2_boot"), &log, true, false);
        assert_eq!(command.cwd, root.0.join("work/native"));
        assert!(command
            .args
            .windows(2)
            .any(|pair| pair == ["--exefs", "exefs"]));
        assert!(command.args.contains(&"--gfx".into()));
        let env: BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("NXRT_FS_ROMFS").map(String::as_str),
            Some(root.0.join("romfs").to_string_lossy().as_ref())
        );
        assert!(!env.contains_key("WINEPREFIX"));
        assert!(!env.contains_key("XC2_SHADER_HARNESS"));
        assert_eq!(env.get("NXRT_NVN_DS_DEBUG").map(String::as_str), Some("1"));
        assert_eq!(env.get("XC2_301_BOOTPARAM").map(String::as_str), Some("1"));
        assert_eq!(env.get("NXRT_X").map(String::as_str), Some("1"));
        // `shaders` runs before `done` writes launch.env, so the SDK switches must come from the
        // base set. Missing `NXRT_PROCESS_SYSTEM_RESOURCE_SIZE` is the VAMM null-region crash.
        assert_eq!(
            env.get("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE")
                .map(String::as_str),
            Some("0x6000000")
        );
        assert_eq!(
            env.get("NXRT_MEMORY_LIMIT_GB").map(String::as_str),
            Some("24")
        );
        assert_eq!(
            env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
            Some("2")
        );
        assert_eq!(
            env.get("NXRT_TITLE_SUPPORTED_LANGUAGES")
                .map(String::as_str),
            Some(
                "Japanese,BritishEnglish,French,German,Italian,Spanish,\
Chinese,Taiwanese,Korean,SimplifiedChinese,TraditionalChinese"
            )
        );
    }

    /// The shader prefill is the same XB3 runtime contract as Play: a single `XB3_LAUNCH_SET`
    /// feeds both, so the no-flip front face cannot drift between the
    /// `--prepare-shaders` pass and a Play run.
    #[test]
    fn the_xb3_prepare_command_carries_the_pinned_front_face_mode() {
        let root = TempDir::new("xb3-prepare-front-face");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs").join("bf3.ard"), b"\0\0\0\0").unwrap();
        let log = root.0.join("work/native/logs/prepare.log");
        let command = xb3_prepare_command(&root.0, &root.0.join("xc3_boot"), &log, false);
        let env: BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
            Some("2")
        );
        assert_eq!(env.get("XC2_301_BOOTPARAM").map(String::as_str), Some("1"));
        assert_eq!(env.get("XC2_301_VAMM").map(String::as_str), Some("1"));
        assert!(command.args.contains(&"--prepare-shaders".into()));
        assert!(command
            .args
            .windows(2)
            .any(|pair| pair == ["--gfx", "headless"]));
    }

    #[test]
    fn launch_env_still_overrides_the_native_base_environment() {
        let root = TempDir::new("native-command-override");
        fs::write(
            root.0.join("launch.env"),
            b"NXRT_PROCESS_SYSTEM_RESOURCE_SIZE=0x1000\n",
        )
        .unwrap();
        let log = root.0.join("work/native/logs/prefill.log");
        let command = native_run_command(&root.0, &root.0.join("xc2_boot"), &log, false, false);
        let env: BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("NXRT_PROCESS_SYSTEM_RESOURCE_SIZE")
                .map(String::as_str),
            Some("0x1000")
        );
        assert_eq!(
            env.get("NXRT_MEMORY_LIMIT_GB").map(String::as_str),
            Some("24")
        );
    }

    #[test]
    fn the_discovery_pass_is_opt_in_and_copies_the_save_instead_of_using_it() {
        let root = TempDir::new("discovery-opt-in");
        // No script in the install and no environment override: the pass is skipped.
        assert_eq!(discovery_script(&root.0), None);

        let save = root.0.join("save/account");
        fs::create_dir_all(&save).unwrap();
        fs::write(save.join("slot.sav"), b"player save").unwrap();
        let script = root.0.join("work/native/discovery.nxs");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, b"@sleep 1000\n@end\n").unwrap();
        assert_eq!(discovery_script(&root.0), Some(script.clone()));

        let copy = discovery_save_dir(&root.0);
        assert_eq!(copy, root.0.join("work/native/discovery/save"));
        assert_eq!(
            refresh_discovery_save(&root.0.join("save"), &copy).unwrap(),
            1
        );
        assert_eq!(
            fs::read(copy.join("account/slot.sav")).unwrap(),
            b"player save"
        );
        // The real save is read-only here.
        assert_eq!(fs::read(save.join("slot.sav")).unwrap(), b"player save");

        // A second refresh replaces the scratch copy instead of merging into it.
        fs::write(copy.join("stale.sav"), b"old").unwrap();
        assert_eq!(
            refresh_discovery_save(&root.0.join("save"), &copy).unwrap(),
            1
        );
        assert!(!copy.join("stale.sav").exists());
        assert!(copy.join("account/slot.sav").is_file());
    }

    #[test]
    fn the_discovery_stamp_changes_with_the_script_or_save_and_survives_a_key_append() {
        let root = TempDir::new("discovery-signature");
        let script = root.0.join("work/native/discovery.nxs");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, b"@sleep 1000\n@end\n").unwrap();
        fs::create_dir_all(root.0.join("save")).unwrap();
        fs::write(root.0.join("save/slot.sav"), b"one").unwrap();
        let exe = root.0.join("xc2_boot");
        fs::write(&exe, b"\x7fELF").unwrap();

        let first = discovery_signature(&root.0, &exe, &script);
        assert_eq!(first, discovery_signature(&root.0, &exe, &script));
        // The key file a Play session appends is not an input: the next Setup may skip the pass.
        fs::write(root.0.join("pipeline_keys.bin"), b"NXPKEYS2").unwrap();
        assert_eq!(first, discovery_signature(&root.0, &exe, &script));
        // A changed script or a changed save is a different pass.
        fs::write(&script, b"@sleep 2000\n@end\n").unwrap();
        let changed_script = discovery_signature(&root.0, &exe, &script);
        assert_ne!(first, changed_script);
        fs::write(root.0.join("save/slot.sav"), b"two save").unwrap();
        assert_ne!(changed_script, discovery_signature(&root.0, &exe, &script));
    }

    #[test]
    fn the_discovery_command_loads_the_save_copy_and_runs_the_script_headless() {
        let root = TempDir::new("discovery-command");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs/bf2.ard"), b"").unwrap();
        let script = root.0.join("work/native/discovery.nxs");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, b"@end\n").unwrap();
        let save = discovery_save_dir(&root.0);
        let log = root.0.join("work/native/logs/discovery.log");
        let command = discovery_run_command(
            &root.0,
            &root.0.join("xc2_boot"),
            &log,
            &script,
            &save,
            crate::game::GameKind::Xc2,
        );
        let env: BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("NXRT_FS_SAVE_DIR").map(String::as_str),
            Some(save.to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("NXRT_TEST_SCRIPT").map(String::as_str),
            Some(script.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("NXRT_TEST_TRACE").map(String::as_str), Some("none"));
        assert_eq!(
            env.get("NXRT_TEST_FRAME_SOURCE").map(String::as_str),
            Some("tick")
        );
        assert!(command.args.iter().any(|arg| arg == "--gfx"));
        assert!(!command.args.iter().any(|arg| arg == "--prepare-shaders"));
        // XB2 Play runs from `work/native`; the very same directory keeps the next Play's keys.
        assert_eq!(command.cwd, root.0.join("work/native"));

        let xb3 = discovery_run_command(
            &root.0,
            &root.0.join("xc3_boot"),
            &log,
            &script,
            &save,
            crate::game::GameKind::Xc3,
        );
        // XB3 Play runs from the install root, so the keys the pass appends are the ones Play reads.
        assert_eq!(xb3.cwd, root.0);

        let xb1 = discovery_run_command(
            &root.0,
            &root.0.join("xc1_boot"),
            &log,
            &script,
            &save,
            crate::game::GameKind::Xc1,
        );
        let xb1_env: BTreeMap<_, _> = xb1.env.iter().cloned().collect();
        assert_eq!(
            xb1_env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
            Some("2"),
            "the XB1 shader prefill must pin the no-flip front face"
        );
        assert_eq!(xb1.cwd, root.0);
    }

    #[test]
    fn a_crash_before_the_first_block_is_named_from_the_log_tail() {
        let root = TempDir::new("crash-note");
        let log = root.0.join("prefill.log");
        assert_eq!(prefill_crash_note(&log), None);
        fs::write(&log, b"[ 0.1 I main] boot: started\n").unwrap();
        assert_eq!(prefill_crash_note(&log), None);
        fs::write(
            &log,
            b"[ 0.6 E main] crash: HOST EXCEPTION 0xC0000005 at host address 0x57cc231 on thread main (tid 1)\n\
              [ 0.6 E main] crash:   reading address 0xc8 (MapPhysicalMemory says never granted; host: state 0x0)\n",
        )
        .unwrap();
        assert_eq!(
            prefill_crash_note(&log).as_deref(),
            Some(
                "HOST EXCEPTION 0xC0000005 at host address 0x57cc231 on thread main (tid 1); \
                 reading address 0xc8"
            )
        );
    }

    #[test]
    fn a_capped_run_that_named_nothing_is_a_failure_only_when_its_log_says_so() {
        let root = TempDir::new("timeout-note");
        let log = root.0.join("prefill.log");

        // A healthy capped run: the log is past the renderer and has no E/F line.
        fs::write(
            &log,
            b"[  0.500000 I main] play: play mode started\n\
              [ 60.000000 W nvn-render] frame times: 60.0 fps\n\
              [120.000000 I main] nvn: present 7200\n",
        )
        .unwrap();
        assert_eq!(prefill_timeout_note(&log), None);

        // A run that stopped before the renderer: no error, but the last timestamp is < 5 s.
        fs::write(
            &log,
            b"[  0.400000 I main] loader: mapped main at 0x7100000000\n",
        )
        .unwrap();
        assert_eq!(
            prefill_timeout_note(&log).as_deref(),
            Some("the run stopped 0.4 s in, before the renderer drew anything")
        );

        // An error line is named even when the process did not exit on its own.
        fs::write(
            &log,
            b"[  1.000000 W gfx] gfx: probing\n\
              [  1.200000 E gfx] gfx: device creation failed: no usable Vulkan 1.3 GPU\n\
              [  1.300000 W gfx] gfx: retrying\n",
        )
        .unwrap();
        assert_eq!(
            prefill_timeout_note(&log).as_deref(),
            Some("gfx: device creation failed: no usable Vulkan 1.3 GPU")
        );
    }

    #[test]
    fn a_block_run_that_finished_and_rejected_everything_is_not_a_failure() {
        // The real XB3 shape: the archive half is complete, the prefill names two compute blocks,
        // and the shared harness rejects both (`unsupported`). `build_cache.py` still exits 5.
        // The `done` event is the authority that the translator finished every block.
        let done = r#"{"blocks": 2, "cached": 17253, "missing": 2, "refresh": false, "event": "step", "step": "plan"}
{"folder": "/tmp/i/work/native/missing", "mode": "direct", "event": "step", "step": "stage"}
{"count": 2, "jobs": 2, "event": "step", "step": "translate"}
{"cache": "/tmp/i/shader_cache/spirv", "event": "step", "step": "install"}
{"translated": 2, "installed": 0, "results_rows": 0, "cache_entries": 17253, "rejected": 2, "event": "done"}
{"event": "error", "code": 5, "message": "not one shader came out of the translator"}
"#;
        assert_eq!(
            parse_block_translation(done),
            BlockTranslationOutcome::AllRejected {
                translated: 2,
                rejected: 2
            }
        );

        // A translator that installed at least one block is a plain success, whatever the counts.
        let installed = r#"{"translated": 2487, "installed": 2485, "rejected": 2, "event": "done"}
"#;
        assert_eq!(
            parse_block_translation(installed),
            BlockTranslationOutcome::Installed {
                translated: 2487,
                installed: 2485
            }
        );

        // No `done` event means the child died in the middle: never tolerated, even with exit 0.
        assert_eq!(
            parse_block_translation(
                "{\"count\": 2, \"event\": \"step\", \"step\": \"translate\"}\n"
            ),
            BlockTranslationOutcome::Failed
        );
        // An error event *before* `done` is a failure; a trailing one after `done` is the
        // script's own `copied == 0` guard on an all-rejected run, which the counts decide.
        assert_eq!(
            parse_block_translation(
                "{\"event\": \"error\", \"code\": 4, \"message\": \"no shader harness\"}\n"
            ),
            BlockTranslationOutcome::Failed
        );
        assert_eq!(
            parse_block_translation(
                "{\"translated\": 2, \"installed\": 0, \"rejected\": 2, \"event\": \"done\"}\n\
                 {\"event\": \"error\", \"code\": 5, \"message\": \"boom\"}\n"
            ),
            BlockTranslationOutcome::AllRejected {
                translated: 2,
                rejected: 2
            }
        );
        // Prose output (older callers) carries no event and is never read as success.
        assert_eq!(
            parse_block_translation("  rejected: 2\nERROR: not one shader came out\n"),
            BlockTranslationOutcome::Failed
        );
    }

    #[test]
    fn rejected_rows_carry_the_harness_status_so_only_a_harness_gap_is_tolerated() {
        let root = TempDir::new("rejected-rows");
        let results = root.0.join("results.tsv");
        fs::write(
            &results,
            b"hash\tgroup\tstage\tstatus\tms\tspv_bytes\terror\n\
              aaaa\t.\tcompute\tunsupported\t89.5\t0\tunsupported: .UNKNOWN_59f: not handled\n\
              bbbb\t.\tvertex\tok\t12.0\t1024\t\n\
              cccc\t.\tfragment\texception\t3.0\t0\tNullReferenceException\n",
        )
        .unwrap();
        let rows = rejected_block_rows(&results);
        assert_eq!(
            rows,
            vec![
                (
                    "aaaa".to_string(),
                    "unsupported".to_string(),
                    "unsupported: .UNKNOWN_59f: not handled".to_string()
                ),
                (
                    "cccc".to_string(),
                    "exception".to_string(),
                    "NullReferenceException".to_string()
                ),
            ],
            "an `ok` row is not a reject; every other status is reported with its own status"
        );
        // Only the whole set being `unsupported` is tolerable; one exception must fail the step.
        assert!(!rows.iter().all(|(_, status, _)| status == "unsupported"));

        // A missing file or an unknown header yields no rows, which the caller treats as a failure.
        assert!(rejected_block_rows(&root.0.join("absent.tsv")).is_empty());
        fs::write(&results, b"who\tknows\n").unwrap();
        assert!(rejected_block_rows(&results).is_empty());
    }

    const BLOCK_MANIFEST_HEADER: &str = "id\tstage\tcode_off\tcode_size\tctrl_off\tctrl_size\tprogram_start\tprogram_bytes\tconst_off\tconst_size\tcode_sha1_16\tcode_file\tctrl_file";

    /// A code/control pair. `stage_raw` is what the control record claims; `fragment_code` decides
    /// whether the code's SPH word describes a fragment or a vertex shader.
    fn stage_block(stage_raw: u16, fragment_code: bool) -> (Vec<u8>, Vec<u8>) {
        let mut ctrl = vec![0u8; 0xd8];
        ctrl[0x56..0x58].copy_from_slice(&stage_raw.to_le_bytes());
        let word: u32 = if fragment_code {
            // SphType 2 (fragment), version 4, ShaderType 5 (pixel).
            2 | (4 << 5) | (5 << 10)
        } else {
            // SphType 1, version 4, ShaderType 1 (vertex).
            1 | (4 << 5) | (1 << 10)
        };
        let mut code = vec![0u8; 0x80];
        code[..4].copy_from_slice(&word.to_le_bytes());
        (code, ctrl)
    }

    fn write_block(
        dir: &Path,
        hash: &str,
        stage: &str,
        (code, ctrl): (Vec<u8>, Vec<u8>),
    ) -> String {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(format!("code_{hash}.bin")), &code).unwrap();
        fs::write(dir.join(format!("ctrl_{hash}.bin")), &ctrl).unwrap();
        format!(
            "run_{hash}\t{stage}\t0x0\t0x80\t0x0\t0xd8\t0x0\t0x0\t0x0\t0x0\t{hash}\tcode_{hash}.bin\tctrl_{hash}.bin"
        )
    }

    fn programs(records: &[(u64, u64, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MPRPRG01");
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        for (vs, fs, gs) in records {
            for value in [vs, fs, gs] {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        out
    }

    fn write_manifest(dir: &Path, rows: &[String]) {
        fs::create_dir_all(dir).unwrap();
        let mut text = String::from(BLOCK_MANIFEST_HEADER);
        text.push('\n');
        for row in rows {
            text.push_str(row);
            text.push('\n');
        }
        fs::write(dir.join("manifest.tsv"), text).unwrap();
    }

    fn stage_name(raw: u16) -> &'static str {
        match raw {
            1 => "fragment",
            2 => "geometry",
            3 => "tess_control",
            4 => "tess_eval",
            5 => "compute",
            _ => "vertex",
        }
    }

    fn write_translation(cache: &Path, hash: &str, stage: &str, bytes: &[u8]) {
        fs::create_dir_all(cache).unwrap();
        fs::write(cache.join(format!("{hash}.spv")), bytes).unwrap();
        let path = cache.join("results.tsv");
        let mut text = fs::read_to_string(&path).unwrap_or_else(|_| "hash\tstage\n".to_string());
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("{hash}\t{stage}\n"));
        fs::write(&path, text).unwrap();
    }

    fn spv_names(cache: &Path) -> BTreeSet<String> {
        fs::read_dir(cache)
            .unwrap()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".spv").map(str::to_string)
            })
            .collect()
    }

    fn translation_state(
        layout: &ArchiveShaderLayout,
    ) -> (BTreeSet<String>, BTreeMap<String, String>, Vec<u8>) {
        (
            spv_names(&layout.cache),
            result_stages(&layout.cache.join("results.tsv")),
            fs::read(&layout.programs).unwrap(),
        )
    }

    #[test]
    fn a_stage_mismatched_walk_block_is_removed_with_its_row_and_programs() {
        let root = TempDir::new("audit");
        let layout = ArchiveShaderLayout::with_archive(&root.0, root.0.join("romfs/bf3.ard"));
        let good: u64 = 0x1111_1111_1111_1111;
        let bad: u64 = 0x2222_2222_2222_2222;
        let missing: u64 = 0x9999_9999_9999_9999;
        let good_hash = format!("{good:016x}");
        let bad_hash = format!("{bad:016x}");
        let blocks = layout.work.join("blocks");
        // The good pair agrees (vertex control, vertex SPH). The bad pair claims vertex but its
        // code carries a fragment SPH word, exactly the upstream walk defect.
        let good_row = write_block(&blocks, &good_hash, "vertex", stage_block(0, false));
        let bad_row = write_block(&blocks, &bad_hash, "vertex", stage_block(0, true));
        fs::write(
            blocks.join("manifest.tsv"),
            format!("{BLOCK_MANIFEST_HEADER}\n{good_row}\n{bad_row}\n"),
        )
        .unwrap();

        fs::create_dir_all(&layout.cache).unwrap();
        fs::write(layout.cache.join(format!("{good_hash}.spv")), b"spv").unwrap();
        fs::write(layout.cache.join(format!("{bad_hash}.spv")), b"spv").unwrap();
        fs::write(
            layout.cache.join("results.tsv"),
            format!(
                "hash\tgroup\tstage\tstatus\n{good_hash}\t.\tvertex\tok\n{bad_hash}\t.\tvertex\tok\n"
            ),
        )
        .unwrap();
        fs::write(
            &layout.programs,
            programs(&[(good, 0, 0), (bad, 0, 0), (0, good, 0), (good, missing, 0)]),
        )
        .unwrap();

        let audit = audit_translations(&layout).unwrap();
        assert_eq!(audit.implausible_blocks, 1);
        assert_eq!(audit.removed_spv, 1);
        assert_eq!(audit.removed_rows, 1);
        assert_eq!((audit.programs_before, audit.programs_after), (4, 1));
        assert!(layout.cache.join(format!("{good_hash}.spv")).is_file());
        assert!(!layout.cache.join(format!("{bad_hash}.spv")).exists());
        let rows = fs::read_to_string(layout.cache.join("results.tsv")).unwrap();
        assert!(rows.contains(&good_hash));
        assert!(!rows.contains(&bad_hash));
        let bytes = fs::read(&layout.programs).unwrap();
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), good);

        // A second run changes nothing.
        let again = audit_translations(&layout).unwrap();
        assert!(!again.changed());
    }

    #[test]
    fn a_census_pair_replaces_a_conflicting_walk_control_and_drops_the_stale_module() {
        let root = TempDir::new("census-repair");
        let layout = ArchiveShaderLayout::with_archive(&root.0, root.0.join("romfs/bf3.ard"));
        let hash = "3333333333333333";
        // The walk paired this vertex code with a fragment control record, the record that won the
        // hash dedupe between its workers. The installed module was translated from that pair.
        let blocks = layout.work.join("blocks");
        let walk_row = write_block(&blocks, hash, "fragment", stage_block(1, false));
        fs::write(
            blocks.join("manifest.tsv"),
            format!("{BLOCK_MANIFEST_HEADER}\n{walk_row}\n"),
        )
        .unwrap();
        // The census validated the same code bytes with their vertex control record.
        let census = layout.work.join("census");
        let census_row = write_block(&census, hash, "vertex", stage_block(0, false));
        fs::write(
            census.join("manifest.tsv"),
            format!("{BLOCK_MANIFEST_HEADER}\n{census_row}\n"),
        )
        .unwrap();

        fs::create_dir_all(&layout.cache).unwrap();
        fs::write(layout.cache.join(format!("{hash}.spv")), b"spv").unwrap();
        fs::write(
            layout.cache.join("results.tsv"),
            format!("hash\tstage\n{hash}\tfragment\n"),
        )
        .unwrap();
        let pack = layout.cache.parent().unwrap().join("spirv.preload.pack");
        fs::write(&pack, b"pack").unwrap();

        let audit = repair_translations(&layout).unwrap();
        assert_eq!(audit.repaired_controls, 1);
        assert_eq!(audit.removed_spv, 1);
        assert_eq!(audit.removed_rows, 1);
        assert!(!layout.cache.join(format!("{hash}.spv")).exists());
        assert!(!pack.exists());
        let ctrl = fs::read(blocks.join(format!("ctrl_{hash}.bin"))).unwrap();
        assert_eq!(u16::from_le_bytes(ctrl[0x56..0x58].try_into().unwrap()), 0);

        // The census translation installs the module again under the validated stage; the second
        // audit has nothing left to change.
        fs::write(layout.cache.join(format!("{hash}.spv")), b"spv").unwrap();
        fs::write(
            layout.cache.join("results.tsv"),
            format!("hash\tstage\n{hash}\tvertex\n"),
        )
        .unwrap();
        let again = audit_translations(&layout).unwrap();
        assert!(!again.changed());
    }

    #[test]
    fn the_walk_control_choice_does_not_change_the_repaired_translation_set() {
        let clean: u64 = 0x5555_5555_5555_5555;
        let conflict: u64 = 0x6666_6666_6666_6666;
        let fragment: u64 = 0x7777_7777_7777_7777;
        let sentinel: u64 = 0xaaaa_aaaa_aaaa_aaaa;
        let clean_hash = format!("{clean:016x}");
        let conflict_hash = format!("{conflict:016x}");
        let fragment_hash = format!("{fragment:016x}");
        let sentinel_hash = format!("{sentinel:016x}");
        let valid = stage_block(0, false);
        let program_file = programs(&[(clean, fragment, 0), (conflict, clean, 0)]);
        let mut outcomes = Vec::new();

        for raw in [1u16, 2, 3, 4] {
            let root = TempDir::new(&format!("scheduling-{raw}"));
            let layout = ArchiveShaderLayout::with_archive(&root.0, root.0.join("romfs/bf3.ard"));
            let census = layout.work.join("census");
            write_manifest(
                &census,
                &[
                    write_block(&census, &clean_hash, "vertex", valid.clone()),
                    write_block(&census, &conflict_hash, "vertex", valid.clone()),
                ],
            );
            let blocks = layout.work.join("blocks");
            let mut wrong = stage_block(raw, false);
            wrong.1[0x3c..0x40].copy_from_slice(&(raw as u32).to_le_bytes());
            write_manifest(
                &blocks,
                &[
                    write_block(&blocks, &clean_hash, "vertex", valid.clone()),
                    write_block(&blocks, &conflict_hash, stage_name(raw), wrong),
                ],
            );
            write_translation(&layout.cache, &clean_hash, "vertex", b"translated");
            write_translation(
                &layout.cache,
                &conflict_hash,
                stage_name(raw),
                b"stale-conflict",
            );
            write_translation(&layout.cache, &sentinel_hash, "vertex", b"sentinel");
            write_translation(&layout.cache, &fragment_hash, "fragment", b"unrelated");
            fs::write(layout.cache.join("notes.txt"), b"keep").unwrap();
            fs::write(layout.cache.join("results.tsv.bak-before-build"), b"keep").unwrap();
            fs::write(
                layout.cache.parent().unwrap().join("spirv.preload.pack"),
                b"stale",
            )
            .unwrap();
            fs::write(&layout.programs, &program_file).unwrap();

            let repair = repair_translations(&layout).unwrap();
            assert_eq!(repair.repaired_controls, 1, "stage {raw}");
            assert_eq!(repair.removed_spv, 1, "stage {raw}");
            assert_eq!(repair.removed_rows, 1, "stage {raw}");
            assert_eq!(repair.implausible_blocks, 0, "stage {raw}");
            assert_eq!(
                fs::read(blocks.join(format!("ctrl_{conflict_hash}.bin"))).unwrap(),
                valid.1,
                "the census control replaces the walk control for stage {raw}"
            );
            assert_eq!(
                crate::setup::shader_census::pending(&census, &layout.cache),
                vec![conflict_hash.clone()],
                "only the conflicting block is translated again for stage {raw}"
            );
            assert!(layout.cache.join(format!("{clean_hash}.spv")).is_file());
            assert!(layout.cache.join(format!("{fragment_hash}.spv")).is_file());
            assert!(layout.cache.join(format!("{sentinel_hash}.spv")).is_file());
            assert!(layout.cache.join("notes.txt").is_file());
            assert!(layout.cache.join("results.tsv.bak-before-build").is_file());
            assert!(!layout
                .cache
                .parent()
                .unwrap()
                .join("spirv.preload.pack")
                .exists());
            assert!(!repair_translations(&layout).unwrap().changed());

            write_translation(&layout.cache, &conflict_hash, "vertex", b"translated");
            let audit = audit_translations(&layout).unwrap();
            assert_eq!(audit.removed_spv, 0, "stage {raw}");
            assert_eq!(audit.dropped_programs(), 1, "stage {raw}");
            outcomes.push(translation_state(&layout));
        }

        let root = TempDir::new("scheduling-clean");
        let layout = ArchiveShaderLayout::with_archive(&root.0, root.0.join("romfs/bf3.ard"));
        let census = layout.work.join("census");
        write_manifest(
            &census,
            &[
                write_block(&census, &clean_hash, "vertex", valid.clone()),
                write_block(&census, &conflict_hash, "vertex", valid.clone()),
            ],
        );
        let blocks = layout.work.join("blocks");
        write_manifest(
            &blocks,
            &[
                write_block(&blocks, &clean_hash, "vertex", valid.clone()),
                write_block(&blocks, &conflict_hash, "vertex", valid.clone()),
            ],
        );
        write_translation(&layout.cache, &clean_hash, "vertex", b"translated");
        write_translation(&layout.cache, &conflict_hash, "vertex", b"translated");
        write_translation(&layout.cache, &fragment_hash, "fragment", b"unrelated");
        write_translation(&layout.cache, &sentinel_hash, "vertex", b"sentinel");
        fs::write(&layout.programs, &program_file).unwrap();
        fs::write(
            layout.cache.parent().unwrap().join("spirv.preload.pack"),
            b"current",
        )
        .unwrap();

        assert!(!repair_translations(&layout).unwrap().changed());
        assert!(crate::setup::shader_census::pending(&census, &layout.cache).is_empty());
        let audit = audit_translations(&layout).unwrap();
        assert_eq!(audit.dropped_programs(), 1);
        assert!(layout
            .cache
            .parent()
            .unwrap()
            .join("spirv.preload.pack")
            .is_file());
        let clean_state = translation_state(&layout);
        for outcome in &outcomes {
            assert_eq!(outcome, &clean_state);
        }
    }

    #[test]
    fn translator_inputs_and_the_archive_identity_are_classified_separately() {
        let base = ShaderStamp {
            version: SHADER_STAMP_VERSION,
            harness: "1:abc".into(),
            archive: "bf3.ard".into(),
            archive_size: 1,
            archive_mtime_ns: 1,
            scripts: "def".into(),
            harness_file_identity: String::new(),
        };
        let mut archive_only = base.clone();
        archive_only.archive_mtime_ns = 2;
        assert!(!base.translator_changed(&archive_only));
        assert!(base.archive_changed(&archive_only));

        let mut translator = base.clone();
        translator.harness = "1:changed".into();
        assert!(base.translator_changed(&translator));
        translator.harness = base.harness.clone();
        translator.scripts = "changed".into();
        assert!(base.translator_changed(&translator));
    }

    #[test]
    fn a_legacy_timestamp_harness_stamp_is_adopted_once_without_retranslation() {
        let current = ShaderStamp {
            version: SHADER_STAMP_VERSION,
            harness: format!("1:{}", "a".repeat(64)),
            archive: "bf3.ard".into(),
            archive_size: 1,
            archive_mtime_ns: 1,
            scripts: "def".into(),
            harness_file_identity: "12345:678901234567890123".into(),
        };
        let mut legacy = current.clone();
        legacy.harness = current.harness_file_identity.clone();
        legacy.harness_file_identity.clear();
        assert!(!legacy.translator_changed(&current));
        assert!(legacy.equivalent(&current));

        // A genuinely different translator source remains a different identity even when the
        // installed harness file identity is unchanged.
        let mut changed_source = current.clone();
        changed_source.harness = format!("1:{}", "b".repeat(64));
        changed_source.harness_file_identity = "99999:111111111111111111".into();
        assert!(legacy.translator_changed(&changed_source));
        assert!(!legacy.equivalent(&changed_source));

        // A changed translation script still invalidates the legacy stamp.
        let mut changed_scripts = current.clone();
        changed_scripts.scripts = "changed".into();
        assert!(legacy.translator_changed(&changed_scripts));

        // A manifest change with an unchanged legacy-looking harness string is not adopted.
        let legacy_file = ShaderStamp {
            harness: "12345:678901234567890123".into(),
            harness_file_identity: String::new(),
            ..current.clone()
        };
        let other_file = ShaderStamp {
            harness: "12345:678901234567890124".into(),
            harness_file_identity: String::new(),
            ..current
        };
        assert!(legacy_file.translator_changed(&other_file));
    }

    #[test]
    fn a_full_reset_removes_translations_and_preparation_but_keeps_the_inputs() {
        let root = TempDir::new("reset");
        fs::create_dir_all(root.0.join("romfs")).unwrap();
        fs::write(root.0.join("romfs/bf2.ard"), b"archive").unwrap();
        let layout = ArchiveShaderLayout::with_archive(&root.0, root.0.join("romfs/bf2.ard"));
        fs::create_dir_all(&layout.cache).unwrap();
        fs::write(layout.cache.join("aaaa.spv"), b"spv").unwrap();
        fs::write(
            layout.cache.join("results.tsv"),
            b"hash\tstage\naaaa\tvertex\n",
        )
        .unwrap();
        fs::write(&layout.programs, programs(&[])).unwrap();
        fs::create_dir_all(root.0.join("work/native")).unwrap();
        fs::write(
            root.0.join("work/native/pipeline_keys.bin"),
            b"NXPKEYS2 keys",
        )
        .unwrap();
        fs::write(
            crate::setup::prepare_signature::prepare_state_path(&root.0),
            b"state",
        )
        .unwrap();
        fs::write(
            crate::setup::prepare_signature::prepare_signature_path(&root.0),
            b"signature",
        )
        .unwrap();
        fs::create_dir_all(layout.work.join("blocks")).unwrap();
        fs::write(layout.work.join("blocks/manifest.tsv"), b"x").unwrap();
        fs::create_dir_all(&layout.missing).unwrap();
        fs::write(layout.missing.join("manifest.tsv"), b"x").unwrap();

        let reset = reset_translated_cache(crate::game::GameKind::Xc2, &root.0).unwrap();
        assert_eq!(reset.spv, 1);
        assert!(!layout.cache.join("aaaa.spv").exists());
        assert!(!layout.cache.join("results.tsv").exists());
        assert!(!layout.work.exists());
        assert!(!layout.missing.exists());
        assert!(!crate::setup::prepare_signature::prepare_state_path(&root.0).exists());
        assert!(layout.programs.is_file());
        assert!(root.0.join("work/native/pipeline_keys.bin").is_file());
    }

    #[test]
    fn translator_invalidation_removes_the_prefill_marker_but_keeps_the_inputs() {
        let root = TempDir::new("translator-invalidate");
        let layout = ArchiveShaderLayout::with_archive(&root.0, PathBuf::new());
        fs::create_dir_all(&layout.cache).unwrap();
        fs::write(layout.cache.join("aaaa.spv"), b"spv").unwrap();
        fs::write(
            layout.cache.join("results.tsv"),
            b"hash\tstage\naaaa\tvertex\n",
        )
        .unwrap();
        write_prefilled(&root.0, "old translation").unwrap();
        fs::write(&layout.programs, programs(&[])).unwrap();
        fs::create_dir_all(root.0.join("work/native")).unwrap();
        fs::write(root.0.join("work/native/pipeline_keys.bin"), b"keys").unwrap();

        let reset = invalidate_translated_cache(&root.0, &layout).unwrap();
        assert_eq!(reset.spv, 1);
        assert!(reset.results);
        assert!(!layout.cache.join("aaaa.spv").exists());
        assert!(!layout.cache.join("results.tsv").exists());
        assert!(
            !layout.prefilled.exists(),
            "a stale prefill marker would skip the discovery pass that renames the runtime blocks"
        );
        assert!(layout.programs.is_file());
        assert!(root.0.join("work/native/pipeline_keys.bin").is_file());
    }
}
