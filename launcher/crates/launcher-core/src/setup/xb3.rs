// SPDX-License-Identifier: GPL-3.0-or-later
//! XB3 (Xenoblade 3 - Nintendo Switch 2 Edition) production workflow contracts.
//!
//! The XB3 workflow reuses the production XB2 foundation instead of duplicating it: the same
//! `runtime-native` runtime, the same native ELF link shape, the same NUP reader, the same
//! shader translation and the same backend planner. Only the game facts change (identity,
//! module Build IDs, RomFS archive, UNBURGER release, language slot). This module owns the
//! XB3-specific *plan*:
//!
//! * [`plan_workflow`] returns the ordered production steps. The rule is fixed:
//!   `ingest -> UNBURGER IPS32 -> lift -> link -> shaders -> boot`; the IPS is applied to the
//!   staging ExeFS **before** lift, never after it.
//! * [`boot_plan`] produces the native ELF invocation and environment. The executable is
//!   `xc3_boot`, there is no Proton/UMU/Wine prerequisite, the language slot is Japanese and
//!   the RomFS archive is the player's own `bf3.ard`.
//! * [`Xb3Paths`] keeps the XB3 install tree separate from an XB2 install: its own install
//!   root, its own `dump/dlc`, its own `mods/UNBURGER`, its own native manifest.
//!
//! This module starts no process and downloads nothing. The planner and native target validation
//! read paths, file presence, NSO headers and the linked ELF identity so the GUI can report
//! missing prerequisites and the manifest writer can record the link.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::game::{GameKind, GameProfile};
use crate::setup::manifest::link_present;
use crate::setup::native_artifacts::{hash_named_files, lift_inputs_hash, LiftInputs, MODULES};
use crate::setup::native_build::{
    elf_identity_named, native_abi, native_link_hash_with_closure, windows_lift,
    NativeBuildCapability, NativeBuildReason, NativeManifestOutcome, NATIVE_CPU_VARIANT,
};
use crate::setup::native_link::{is_elf, AdapterCommand};
use crate::setup::GameInput;

/// Native executable written at the install root (no `.exe`, no runtime DLL).
pub const XB3_EXECUTABLE: &str = "xc3_boot";
/// The isolated native manifest, separate from the shared legacy
/// `build/install-manifest.json`.
pub const XB3_NATIVE_MANIFEST_REL: &str = "build/native/install-manifest.json";
/// The shared shader cache directory. A launcher update reuses it; only a changed translator input
/// or the explicit Rebuild Shader Cache action discards its translations.
pub const XB3_SHADER_CACHE_REL: &str = "shader_cache/spirv";
/// The runtime language slot required by the UNBURGER Switch 2 translation (the Switch name,
/// not `ja`).
pub const XB3_REQUIRED_LANGUAGE: &str = "Japanese";
/// The UNBURGER mod folder name. The other providers use the same name.
pub const XB3_MOD_DIR_NAME: &str = "UNBURGER";
/// The NUP `--dlc` add-on directory relative to the XB3 install root.
pub const XB3_DLC_REL: &str = "dump/dlc";
/// The measured retail launch set the XB3 boot needs before the guest is allowed to run.
/// Without `XC2_301_BOOTPARAM`/`XC2_301_VAMM` the run dies ~11 ms after guest entry
/// (`svcBreak reason 0x0 arg 0x7e000fff1c`) before any IPC.
/// They are injected by the planner, not inherited from a Windows-only `launch.env`.
///
/// `NXRT_NVN_FRONT_FACE_MODE=2` is the same *no-flip* choice XB2's production launch already
/// carries (`backend/native_linux.rs` `NATIVE_BASE_ENV`) and the upstream XC3 reference ini's
/// `front_face_mode = 0` makes under the upper-left origin. The compiled default `1` was verified
/// on XC2 and back-face-culls XB3's large one-sided rock/terrain layer, which shows as sky through
/// the ground; `2` renders it correctly.
///
/// This one table feeds both Play (`boot_plan`) and the headless shader prefill
/// (`archive_shaders.rs` `xb3_native_run_command`), so the key cannot drift between the two.
pub const XB3_LAUNCH_SET: [(&str, &str); 3] = [
    ("XC2_301_BOOTPARAM", "1"),
    ("XC2_301_VAMM", "1"),
    ("NXRT_NVN_FRONT_FACE_MODE", "2"),
];

/// Relative path of the executed XB3 native build script inside the launcher source tree.
pub const XB3_NATIVE_BUILD_SCRIPT_REL: &str =
    "runtime-native/targets/xc3ns2/native/build_native_boot.sh";

/// The production step order. Declared as one array so no caller can reorder it accidentally.
pub const XB3_STEP_ORDER: [Xb3Step; 6] = [
    Xb3Step::Ingest,
    Xb3Step::UnburgerIps,
    Xb3Step::Lift,
    Xb3Step::Link,
    Xb3Step::Shaders,
    Xb3Step::Boot,
];

/// One production step. The ids match the orchestrator's step names where one exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Xb3Step {
    /// Identify the `.nup` and extract the Switch 2 `--dlc` layout.
    Ingest,
    /// Install the UNBURGER Switch 2 archive and apply its IPS32 to the staging ExeFS.
    UnburgerIps,
    /// Lift the resolved ExeFS input.
    Lift,
    /// Compile and link the native `xc3_boot` ELF + `build/native/install-manifest.json`.
    Link,
    /// Translate/prepare the player's `bf3.ard` shaders into the shared cache.
    Shaders,
    /// Run `xc3_boot` natively.
    Boot,
}

impl Xb3Step {
    pub const fn id(self) -> &'static str {
        match self {
            Xb3Step::Ingest => "ingest",
            Xb3Step::UnburgerIps => "unburger",
            Xb3Step::Lift => "lift",
            Xb3Step::Link => "link",
            Xb3Step::Shaders => "shaders",
            Xb3Step::Boot => "boot",
        }
    }
}

/// Presentation mode for the boot plan. Both are native; neither implies Proton.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Xb3Gfx {
    Window,
    Headless,
}

impl Xb3Gfx {
    pub const fn as_str(self) -> &'static str {
        match self {
            Xb3Gfx::Window => "window",
            Xb3Gfx::Headless => "headless",
        }
    }
}

/// The XB3 install tree. Every path is derived from the install root, so an XB3 install can
/// live beside an XB2 install without sharing `dump/`, `mods/`, config or artifacts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3Paths {
    pub root: PathBuf,
    pub exefs: PathBuf,
    pub romfs: PathBuf,
    pub dump: PathBuf,
    pub dump_dlc: PathBuf,
    pub mods: PathBuf,
    pub mod_dir: PathBuf,
    pub ini: PathBuf,
    pub patched_exefs: PathBuf,
    pub lift: PathBuf,
    pub native_manifest: PathBuf,
    pub boot: PathBuf,
    pub shader_cache: PathBuf,
    pub shader_pack: PathBuf,
    pub save: PathBuf,
    pub work: PathBuf,
    pub logs: PathBuf,
    pub missing_shaders: PathBuf,
}

impl Xb3Paths {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        let work = root.join("work").join("native");
        Self {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            dump: root.join("dump"),
            dump_dlc: root.join(XB3_DLC_REL),
            mods: root.join("mods"),
            mod_dir: root.join("mods").join(XB3_MOD_DIR_NAME),
            ini: root.join("nxrt.ini"),
            patched_exefs: root.join("build").join("exefs-patched"),
            lift: root.join("build").join("lift"),
            native_manifest: root.join(XB3_NATIVE_MANIFEST_REL),
            boot: root.join(XB3_EXECUTABLE),
            shader_cache: root.join(XB3_SHADER_CACHE_REL),
            shader_pack: root.join("shader_cache").join("shader_cache.xc3ns2shc"),
            save: root.join("save"),
            logs: work.join("logs"),
            missing_shaders: work.join("missing"),
            work,
            root,
        }
    }

    /// The DLC root the runtime must receive in `NXRT_AOC_DIR`. The Switch 2 `--dlc` import
    /// writes `<install>/nup_dump/dlc`; an install that was promoted in place may use
    /// `<install>/dump/dlc`; a legacy layout may still use `game/dlc-301`. Only an existing
    /// directory is returned, and the per-title `romfs` folders stay inside it.
    pub fn aoc_dir(&self) -> Option<PathBuf> {
        let direct = [
            self.dump_dlc.clone(),
            self.root.join("nup_dump").join("dlc"),
            self.root.join("game").join("dlc-301"),
        ]
        .into_iter()
        .find(|candidate| candidate.is_dir());
        if direct.is_some() {
            return direct;
        }
        // The Switch 2 `--dlc` import links `<install>/romfs` at
        // `<dump>/dlc/<title-id>/romfs`. When the add-on folder itself was not copied into the
        // install, the runtime still needs that served `dlc` root for `NXRT_AOC_DIR`; derive it
        // from the resolved symlink so the player's own dump is used without hard-coding a path.
        let resolved = fs::canonicalize(&self.romfs).ok()?;
        let title = resolved.parent()?;
        let dlc = title.parent()?;
        if dlc.file_name().and_then(|name| name.to_str()) == Some("dlc") {
            return Some(dlc.to_path_buf());
        }
        None
    }

    /// The RomFS root the runtime must receive in `NXRT_FS_ROMFS`. The Switch 2 import writes it
    /// under `<install>/nup_dump/romfs`; a promoted install uses `<install>/romfs`. The first
    /// candidate that actually holds the game archive wins, so a leftover empty directory is not
    /// mistaken for the dump.
    pub fn romfs_source(&self) -> PathBuf {
        let archive = GameKind::Xc3.profile().romfs_archive;
        let root_romfs = self.romfs.clone();
        [root_romfs.clone(), self.root.join("nup_dump").join("romfs")]
            .into_iter()
            .find(|candidate| match archive {
                Some(name) => candidate.join(name).is_file(),
                None => candidate.is_dir(),
            })
            .unwrap_or(root_romfs)
    }

    fn exefs_source(&self) -> PathBuf {
        // The Switch 2 `--dlc` import writes the base ExeFS under `nup_dump/`; a promoted install
        // keeps it at the root. Legacy dumps may use `base/exefs` or `dump/exefs`.
        [
            self.exefs.join("main"),
            self.root.join("nup_dump").join("exefs").join("main"),
            self.root
                .join("nup_dump")
                .join("base")
                .join("exefs")
                .join("main"),
            self.dump.join("exefs").join("main"),
        ]
        .into_iter()
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| candidate.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| self.exefs.clone())
    }
}

/// The read-only source folders an XB3 ingest resolved. Kept separate from [`Xb3Paths`] because
/// the profile layout (`nup_dump/exefs` + `nup_dump/romfs`) is an input fact, not an artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3IngestSources {
    pub exefs: PathBuf,
    pub romfs: PathBuf,
}

/// What an ingest actually linked, for the setup log. Nothing is copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3IngestReport {
    pub exefs_source: PathBuf,
    pub romfs_source: PathBuf,
    /// Install-root links created by this run (`exefs`, `romfs`).
    pub created: Vec<&'static str>,
}

fn xb3_archive_name() -> &'static str {
    GameKind::Xc3
        .profile()
        .romfs_archive
        .expect("the XB3 profile declares bf3.ard")
}

fn exefs_has_main(dir: &Path) -> bool {
    dir.join("main").is_file()
}

fn romfs_has_archive(dir: &Path) -> bool {
    dir.join(xb3_archive_name()).is_file()
}

/// Candidate `(exefs, romfs)` pairs for one root, ordered from the most specific/normalised
/// layout to the legacy dumps. The profile's `NupLayout::Switch2Dlc` import writes
/// `nup_dump/exefs` and `nup_dump/romfs`; a promoted install keeps them at the root; an older
/// dump may still use `base/` or `dump/`.
fn ingest_layout_pairs(base: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = Vec::with_capacity(6);
    if base.join("main").is_file() {
        // The caller selected the ExeFS folder itself; RomFS is its sibling.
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

/// Find the first candidate pair with an ExeFS `main` and the profile archive. A pair that has
/// an ExeFS but the wrong/missing archive returns the exact RomFS folder in the error, so the
/// XB3 message never repeats upstream's `bf2.ard` wording.
fn resolve_ingest_pairs(
    pairs: &[(PathBuf, PathBuf)],
    archive: &str,
) -> Result<Option<Xb3IngestSources>, String> {
    let mut exefs_without_archive: Option<PathBuf> = None;
    for (exefs, romfs) in pairs {
        if !exefs_has_main(exefs) {
            continue;
        }
        if romfs_has_archive(romfs) {
            return Ok(Some(Xb3IngestSources {
                exefs: exefs.clone(),
                romfs: romfs.clone(),
            }));
        }
        if exefs_without_archive.is_none() {
            exefs_without_archive = Some(romfs.clone());
        }
    }
    match exefs_without_archive {
        Some(romfs) => Err(format!(
            "no {archive} in {}; Xenoblade 3 requires {archive} directly in its RomFS folder (bf2.ard belongs to XB2, not XB3)",
            romfs.display()
        )),
        None => Ok(None),
    }
}

/// Resolve the XB3 ExeFS/RomFS source folders without writing anything. The explicit
/// [`GameInput`] wins; the install root is only consulted when the selected input has no ExeFS
/// at all (a resumed install whose links already exist). A selected ExeFS with the wrong archive
/// is a hard error instead of silently falling back to another tree.
pub fn xb3_ingest_sources(
    install_root: &Path,
    input: &GameInput,
) -> Result<Xb3IngestSources, String> {
    let archive = xb3_archive_name();
    let explicit: Vec<(PathBuf, PathBuf)> = match input {
        GameInput::Exefs { exefs, romfs } => vec![(exefs.clone(), romfs.clone())],
        GameInput::Dump(root) => ingest_layout_pairs(root),
        GameInput::Nup(path) => {
            return Err(format!(
                "{} is a .nup archive; extract it with the launcher's .nup import first (XB3 Setup reads the extracted nup_dump/exefs and nup_dump/romfs, never the archive)",
                path.display()
            ))
        }
    };
    if let Some(sources) = resolve_ingest_pairs(&explicit, archive)? {
        return Ok(sources);
    }
    if let Some(sources) = resolve_ingest_pairs(&ingest_layout_pairs(install_root), archive)? {
        return Ok(sources);
    }
    let looked: Vec<String> = explicit
        .iter()
        .chain(ingest_layout_pairs(install_root).iter())
        .map(|(exefs, _)| exefs.display().to_string())
        .collect();
    Err(format!(
        "no XB3 ExeFS main module was found; looked for exefs/main in {}",
        looked.join(", ")
    ))
}

/// Validate the seven XB3 modules and the `main` Build ID. A dump for another title is refused
/// before any link is created.
fn validate_xb3_exefs(exefs: &Path) -> Result<(), String> {
    let profile = GameKind::Xc3.profile();
    for module in profile.modules {
        let path = exefs.join(module);
        if !path.is_file() {
            return Err(format!(
                "the XB3 ExeFS is incomplete: {} is missing",
                path.display()
            ));
        }
    }
    let main = exefs.join("main");
    let Some(build_id) = crate::setup::doctor::read_nso_build_id(&main) else {
        return Err(format!(
            "{} is not an NSO0 module; the XB3 dump must contain a decrypted ExeFS",
            main.display()
        ));
    };
    if !profile.matches_build_id(&build_id) {
        return Err(format!(
            "{} has main Build ID {build_id}; that is not an XB3 build (expected {}). This dump belongs to another title.",
            main.display(),
            profile.main_build_id()
        ));
    }
    Ok(())
}

/// The shared XB3 ingest: prove the profile's ExeFS/RomFS (including `bf3.ard`) and expose them
/// at `<install>/exefs` and `<install>/romfs` as read-only links. No copy, no re-extraction, no
/// write to the player's dump. This replaces the upstream XC2 `step_ingest` for XB3, whose
/// `find_romfs` is hard-coded to `bf2.ard`.
pub fn xb3_ingest(install_root: &Path, input: &GameInput) -> Result<Xb3IngestReport, String> {
    let sources = xb3_ingest_sources(install_root, input)?;
    validate_xb3_exefs(&sources.exefs)?;
    let mut created = Vec::new();
    if crate::platform::fs::ensure_directory_link(
        install_root,
        "exefs",
        &sources.exefs,
        exefs_has_main,
        "XB3",
    )? {
        created.push("exefs");
    }
    if crate::platform::fs::ensure_directory_link(
        install_root,
        "romfs",
        &sources.romfs,
        romfs_has_archive,
        "XB3",
    )? {
        created.push("romfs");
    }
    // The effective install-root view is what every later step reads; validate that, not only
    // the source the player selected.
    validate_xb3_exefs(&install_root.join("exefs"))?;
    if !romfs_has_archive(&install_root.join("romfs")) {
        return Err(format!(
            "{}/romfs does not expose {} after the link",
            install_root.display(),
            xb3_archive_name()
        ));
    }
    Ok(Xb3IngestReport {
        exefs_source: sources.exefs,
        romfs_source: sources.romfs,
        created,
    })
}

/// True when the install root already exposes the XB3 ExeFS and RomFS archive. Used by the
/// resume/artifact gates; it deliberately requires the install-root view so a bare `nup_dump`
/// still runs the ingest step once and gets its links.
pub fn xb3_ingest_complete(install_root: &Path) -> bool {
    let profile = GameKind::Xc3.profile();
    let exefs = install_root.join("exefs");
    let romfs = install_root.join("romfs");
    profile
        .modules
        .iter()
        .all(|module| exefs.join(module).is_file())
        && profile
            .romfs_archive
            .is_some_and(|archive| romfs.join(archive).is_file())
}

/// A path as the ini should carry it: relative to the install root when possible, so the whole
/// tree can be moved. The runtime resolves relative paths against its working directory, which
/// the native backend sets to the install root.
fn ini_path_value(value: &Path, install_root: &Path) -> String {
    let text = match value.strip_prefix(install_root) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.to_string_lossy().into_owned(),
        Ok(_) => ".".into(),
        Err(_) => value.to_string_lossy().into_owned(),
    };
    text.replace('\\', "/")
}

/// Write (or complete) `<install>/nxrt.ini` from the payload template with the profile paths.
/// Unlike the upstream XC2 writer this is also safe after the UNBURGER step created a minimal
/// `[system]`-only file: only the launcher-owned path keys are set, every other line and the
/// player's language choice survive. Returns `Some(path)` when the file changed.
pub fn ensure_xb3_nxrt_ini(
    install_root: &Path,
    payload_root: &Path,
) -> Result<Option<PathBuf>, String> {
    let ini_path = install_root.join("nxrt.ini");
    let template = [
        payload_root.join("engine").join("nxrt.ini.in"),
        payload_root.join("config").join("nxrt.ini.in"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
    .ok_or_else(|| {
        format!(
            "the payload {} has no engine/nxrt.ini.in or config/nxrt.ini.in; the XB3 runtime configuration cannot be rendered",
            payload_root.display()
        )
    })?;
    let template_text = fs::read_to_string(&template)
        .map_err(|error| format!("could not read {}: {error}", template.display()))?;
    let previous = fs::read_to_string(&ini_path).unwrap_or_default();
    let base = if previous.trim().is_empty() {
        template_text
    } else {
        previous.clone()
    };
    let mut ini = crate::config::writer::Ini::parse(&base);
    let paths = Xb3Paths::new(install_root);
    let dlc = paths.aoc_dir().unwrap_or_else(|| install_root.join("dlc"));
    let values = [
        ("fs", "exefs", install_root.join("exefs")),
        ("fs", "romfs", install_root.join("romfs")),
        ("fs", "mods", install_root.join("mods")),
        ("aoc", "dir", dlc),
        ("nvn", "shader_cache", paths.shader_cache.clone()),
        (
            "nvn",
            "bc7_cache",
            install_root.join("shader_cache").join("bc7"),
        ),
    ];
    for (section, key, value) in values {
        ini.set(section, key, &ini_path_value(&value, install_root));
    }
    let text = ini.to_text();
    if text == previous {
        return Ok(None);
    }
    if let Some(parent) = ini_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let temporary = ini_path.with_extension("ini.tmp");
    fs::write(&temporary, text)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &ini_path)
        .map_err(|error| format!("could not replace {}: {error}", ini_path.display()))?;
    Ok(Some(ini_path))
}

/// A single ordered step plus the paths it reads/writes, for the GUI checklist and the setup log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3WorkflowStep {
    pub step: Xb3Step,
}

/// The static production plan plus the facts this install currently satisfies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3Workflow {
    pub steps: Vec<Xb3WorkflowStep>,
    /// Always true: the IPS is applied to `build/exefs-patched` before `lift`.
    pub ips_before_lift: bool,
    pub aoc_dir: Option<PathBuf>,
    /// Concrete missing prerequisites, in player-facing order. Empty means "ready to boot".
    pub missing: Vec<String>,
    pub notes: Vec<String>,
}

impl Xb3Workflow {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }

    pub fn step_ids(&self) -> Vec<&'static str> {
        self.steps.iter().map(|step| step.step.id()).collect()
    }
}

/// Scan the XB3 install tree and produce the ordered workflow + the missing prerequisites.
///
/// Read-only: only `is_file`/`is_dir`/ELF magic and the native manifest `link` entry are read.
/// The module list comes from the shared [`GameProfile`]; it is never re-typed here.
pub fn plan_workflow(install_root: &Path) -> Xb3Workflow {
    let paths = Xb3Paths::new(install_root);
    let profile = GameKind::Xc3.profile();
    let mut missing = Vec::new();
    let mut notes = Vec::new();

    // 1. Game files. The GUI `.nup` import writes the Switch 2 layout under `<install>/nup_dump`
    // (`exefs/`, a `romfs` link and `dlc/<title>/romfs/`); a promoted install may instead keep
    // `exefs/` and `romfs/` at the root. Both are read, never copied.
    let exefs = paths.exefs_source();
    for module in profile.modules {
        if !exefs.join(module).is_file() {
            missing.push(format!("exefs/{module} is missing"));
        }
    }
    if let Some(archive) = profile.romfs_archive {
        let romfs = paths.romfs_source();
        if !romfs.join(archive).is_file() {
            missing.push(format!(
                "romfs/{archive} is missing (extract the Switch 2 data title with --dlc)"
            ));
        }
    }

    // 2. UNBURGER. Either the extracted mod or the staging ExeFS proves the IPS step ran.
    let has_ips = has_any_ips(&paths.mod_dir)
        || fs::read_dir(&paths.patched_exefs)
            .ok()
            .is_some_and(|entries| entries.flatten().any(|entry| entry.path().is_file()))
            && paths.patched_exefs.join("m3_state.json").is_file();
    if !has_ips {
        notes.push(
            "UNBURGER is optional: without the Switch 2 archive the Japanese script is used and the IPS step is skipped."
                .into(),
        );
    }

    // 3. Lift + resolved ExeFS input. The XB3 build script lifts the tree the patch state selects
    // (the staged copy while a patch is active, otherwise the original modules).
    if is_module_lift_incomplete(&paths.lift) {
        missing.push("build/lift is incomplete (lift has not finished)".into());
    }
    match crate::setup::exefs_input::resolve_with(install_root, &MODULES) {
        Ok(input) => {
            if !input.path.join("main").is_file() {
                missing.push(format!(
                    "{}/main is missing (run the ingest step)",
                    input.path.display()
                ));
            }
        }
        Err(detail) => missing.push(detail),
    }

    // 4. Native link + manifest.
    if !paths.boot.is_file() || !is_elf(&paths.boot) {
        missing.push(format!(
            "{XB3_EXECUTABLE} is not a native ELF (run the native link)"
        ));
    }
    if !link_present(&paths.native_manifest) {
        missing.push(format!(
            "{XB3_NATIVE_MANIFEST_REL} has no completed `link` entry (run the native link)"
        ));
    }

    // 5. Shader cache is produced by the shader step; it is a warning, not a link blocker.
    if !paths.shader_cache.is_dir() {
        notes.push(
            "shader_cache/spirv does not exist yet; the shader step translates the player's own bf3.ard."
                .into(),
        );
    }

    // 6. Add-on content is optional; NXRT_AOC_DIR is set only when an add-on directory exists.
    let aoc_dir = paths.aoc_dir();
    if let Some(dlc) = &aoc_dir {
        if !dlc.join("romfs").is_dir() && fs::read_dir(dlc).is_err() {
            notes.push(format!(
                "{} exists but could not be read; NXRT_AOC_DIR still points at it",
                dlc.display()
            ));
        }
    }

    Xb3Workflow {
        steps: XB3_STEP_ORDER
            .iter()
            .map(|step| Xb3WorkflowStep { step: *step })
            .collect(),
        ips_before_lift: true,
        aoc_dir,
        missing,
        notes,
    }
}

fn has_any_ips(mod_dir: &Path) -> bool {
    fs::read_dir(mod_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            path.extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("ips"))
                || (path.is_dir() && has_any_ips(&path))
        })
}

fn is_module_lift_incomplete(lift: &Path) -> bool {
    let profile = GameKind::Xc3.profile();
    profile
        .modules
        .iter()
        .any(|module| !lift.join(module).is_dir())
}

/// A resolved native invocation. `program` is a path, never a shell string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3BootPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub notes: Vec<String>,
    /// Missing prerequisites copied from [`plan_workflow`]; empty means ready.
    pub missing: Vec<String>,
}

impl Xb3BootPlan {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }
}

/// Build the native `xc3_boot` invocation. This is a planner: no process is started and nothing
/// is written. The environment deliberately contains no Proton/UMU/Wine variable.
pub fn boot_plan(install_root: &Path, gfx: Xb3Gfx, session_stamp: u64) -> Xb3BootPlan {
    let paths = Xb3Paths::new(install_root);
    let workflow = plan_workflow(install_root);
    let log = paths.logs.join(format!("play-{session_stamp}.log"));

    let mut env = BTreeMap::new();
    env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
    env.insert("NXRT_INI".into(), paths.ini.to_string_lossy().into_owned());
    // The retail launch set is part of the boot contract, not a player preference: the guest
    // aborts without it.
    for (key, value) in XB3_LAUNCH_SET {
        env.insert(key.to_string(), value.to_string());
    }
    env.insert(
        "NXRT_SYSTEM_LANGUAGE".into(),
        XB3_REQUIRED_LANGUAGE.to_string(),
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
        "NXRT_NVN_DUMP_MISSING".into(),
        paths.missing_shaders.to_string_lossy().into_owned(),
    );
    env.insert(
        "NXRT_FS_MODS".into(),
        paths.mods.to_string_lossy().into_owned(),
    );
    if let Some(aoc) = &workflow.aoc_dir {
        env.insert("NXRT_AOC_DIR".into(), aoc.to_string_lossy().into_owned());
    }
    crate::setup::host_env::HostEnvironment::apply_runtime_env(&mut env);

    let exefs = crate::setup::exefs_input::resolve_with(install_root, &MODULES)
        .map(|input| input.path)
        .unwrap_or_else(|_| paths.patched_exefs.clone());

    let args = vec![
        "--exefs".to_string(),
        exefs.to_string_lossy().into_owned(),
        "--link".to_string(),
        "host".to_string(),
        "--gfx".to_string(),
        gfx.as_str().to_string(),
        "--log".to_string(),
        log.to_string_lossy().into_owned(),
    ];

    let mut notes = vec![
        "native Linux ELF; no Proton, UMU or Wine process is involved".into(),
        format!("program: {}", paths.boot.display()),
        format!("args: {}", args.join(" ")),
        format!("cwd: {}", paths.root.display()),
        format!("exefs: {} (the tree the lift consumed)", exefs.display()),
    ];
    if workflow.aoc_dir.is_none() {
        notes.push("No add-on directory found at dump/dlc; NXRT_AOC_DIR is unset".into());
    }

    Xb3BootPlan {
        program: paths.boot,
        args,
        cwd: paths.root,
        env,
        notes,
        missing: workflow.missing,
    }
}

/// The XB3 profile, for callers that only have an install root. Kept here so the game facts
/// stay in one place; it returns the shared `GameProfile` rather than a copied table.
pub fn profile() -> &'static GameProfile {
    GameKind::Xc3.profile()
}

/// True when the executable path is the XB3 native ELF. A static check, never a spawn.
pub fn native_boot_present(install_root: &Path) -> bool {
    let boot = install_root.join(XB3_EXECUTABLE);
    boot.is_file() && is_elf(&boot)
}

/// Resolve the XB3 native build script from an explicit path, the repository root, the current
/// working directory or the source closure a packaged launcher carries beside its executable.
/// `None` means the native build cannot start; no Windows fallback is tried.
pub fn resolve_xb3_build_script(
    explicit: Option<&Path>,
    repo_root: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then(|| path.to_path_buf());
    }
    let mut roots = Vec::new();
    if let Some(root) = repo_root {
        roots.push(root.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.extend(super::native_build::packaged_runtime_roots(parent));
            roots.push(parent.to_path_buf());
        }
    }
    for root in roots {
        for ancestor in root.ancestors() {
            let candidate = ancestor.join(XB3_NATIVE_BUILD_SCRIPT_REL);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// The lift entry this build was compiled from. Prefer the shared legacy
/// `build/install-manifest.json` when an upstream or engine step wrote one; otherwise read the
/// launcher-owned `build/lift-state.json` (written by the XB3 build script) without its
/// `provenance` block. The entry is the same `{tool, modules}` object recomputed from the current
/// ExeFS input, sites and installed lifter; the fallback only changes where the recorded copy
/// lives.
pub fn xb3_lift_evidence(install_root: &Path) -> Result<(Value, &'static str), String> {
    match windows_lift(install_root) {
        Ok(value) => Ok((value, "build/install-manifest.json")),
        Err(windows_error) => {
            let path = install_root.join("build").join("lift-state.json");
            let bytes = fs::read(&path).map_err(|_| {
                format!(
                    "{windows_error}; {} is also missing or unreadable",
                    path.display()
                )
            })?;
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?;
            if let Some(object) = value.as_object_mut() {
                // `provenance` records who lifted and how long it took; it is not part of the
                // `{tool, modules}` fingerprint the manifest describes.
                object.remove("provenance");
            }
            match value.get("modules") {
                Some(Value::Object(map)) if !map.is_empty() => Ok((value, "build/lift-state.json")),
                _ => Err(format!(
                    "{} has no non-empty `modules` entry",
                    path.display()
                )),
            }
        }
    }
}

/// True when every module's lifted C++ is present. Unlike [`super::cache::lift_is_reusable`] this
/// does not require the shared legacy `build/install-manifest.json`; callers that need lift input
/// identity use [`xb3_lift_current`] and [`xb3_lift_evidence`], and the artifact itself is the
/// module file the linker consumes.
pub fn xb3_lift_complete(install_root: &Path) -> bool {
    let lift = install_root.join("build").join("lift");
    GameKind::Xc3.profile().modules.iter().all(|module| {
        lift.join(module)
            .join(format!("module_{module}.cpp"))
            .is_file()
    })
}

/// True when the recorded XB3 lift still describes the current ExeFS input, sites and installed
/// lifter. A payload migration changes the effective sites without touching `build/lift`, so
/// presence alone is not evidence that the lifted C++ matches the current inputs. Read-only.
pub fn xb3_lift_current(install_root: &Path) -> bool {
    let Ok((recorded, _)) = xb3_lift_evidence(install_root) else {
        return false;
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded) else {
        return false;
    };
    match xb3_native_lift(install_root) {
        Ok(current) => current == recorded,
        Err(_) => false,
    }
}

/// Probe the real prerequisites, in the order the player sees them: host, script, reusable lift,
/// resolved ExeFS input, recorded lift evidence. The XB3 target shares the XB2 lift format (the same
/// nxrecomp lifter writes `module_<module>.cpp` and the same `{tool, modules}` entry), so the
/// same evidence is accepted and nothing is guessed.
pub fn probe_xb3_native_build(
    host_is_linux: bool,
    install_root: &Path,
    script: Option<&Path>,
) -> NativeBuildCapability {
    if !host_is_linux {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::UnsupportedHost,
            "the native ELF build only runs on a Linux host",
        );
    }
    let Some(script) = script else {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingScript,
            "the launcher could not find runtime-native/targets/xc3ns2/native/build_native_boot.sh; the native ELF target needs the launcher source tree",
        );
    };
    if !script.is_file() {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingScript,
            format!("native build script {} does not exist", script.display()),
        );
    }
    // The XB3 build script owns the lift (`build_native_boot.sh` stage 0c calls `lift_native.py`
    // on the resolved ExeFS input and the installed sites). A not-yet-lifted install is therefore
    // valid input, not a reason to refuse. The lift artifact is checked after the link, by
    // `xb3_lift_complete`, and the lift record is written by the script itself.
    if let Err(detail) = crate::setup::exefs_input::resolve_with(install_root, &MODULES) {
        return NativeBuildCapability::unavailable(NativeBuildReason::MissingPatchedExefs, detail);
    }
    NativeBuildCapability::available(script.to_path_buf())
}

/// The explicit XB3 build command. `XC3_INSTALL` is the install root, `XC3_EXEFS` names the
/// exact ExeFS tree the lift consumed, and `XC3_PYTHON` names the resolved launcher interpreter.
/// The script derives its runtime/upstream paths from its own location. No shell string is
/// constructed.
pub fn xb3_native_build_command(
    script: &Path,
    install_root: &Path,
    python: &Path,
    jobs: u32,
) -> Result<AdapterCommand, String> {
    let input = crate::setup::exefs_input::resolve_with(install_root, &MODULES)?;
    let mut env = vec![
        (
            "XC3_INSTALL".to_string(),
            install_root.to_string_lossy().into_owned(),
        ),
        (
            "XC3_EXEFS".to_string(),
            input.path.to_string_lossy().into_owned(),
        ),
    ];
    super::native_build::append_native_python_env(&mut env, "XC3_PYTHON", python);
    super::native_build::append_native_job_env(&mut env, jobs);
    if let Some(pair) = crate::setup::native_runtime::runtime_build_env() {
        env.push(pair);
    }
    env.extend(crate::setup::host_env::HostEnvironment::build_env_pairs());
    Ok(AdapterCommand {
        program: PathBuf::from("bash"),
        args: vec![script.to_string_lossy().into_owned()],
        cwd: install_root.to_path_buf(),
        env,
    })
}

/// Locate the XB3 lift sites directory. The package places it under `app/xc3/sites`; an older
/// install may use `app/sites`. A directory is accepted only when it holds `sites-main.txt`, so a
/// wrong guess cannot silently hash an empty site list.
pub fn xb3_sites_dir(install_root: &Path) -> Option<PathBuf> {
    let app = install_root.join("app");
    [
        app.join("xc3").join("sites"),
        app.join("sites"),
        app.join("xc3ns2").join("sites"),
    ]
    .into_iter()
    .find(|candidate| candidate.join("sites-main.txt").is_file())
}

/// Recompute the lift entry from the exact ExeFS input, the XB3 sites and the installed lifter.
pub fn xb3_native_lift(install_root: &Path) -> Result<LiftInputs, String> {
    let payload = install_root.join("app");
    let exefs = crate::setup::exefs_input::resolve_with(install_root, &MODULES)?.path;
    let sites = xb3_sites_dir(install_root).ok_or_else(|| {
        format!(
            "no XB3 lift sites under {}/xc3/sites, {}/sites or {}/xc3ns2/sites (sites-main.txt is required)",
            payload.display(),
            payload.display(),
            payload.display()
        )
    })?;
    Ok(lift_inputs_hash(&payload, &exefs, &sites))
}

/// The XB3 stub hash. A monolithic ELF has no DLL border, so the stable hand-off identity is the
/// module table header (`xc2_modules.h`), the game adapter header (`xc3ns2_game.h`) and the
/// registered game's play-default table (`xc3ns2_play_defaults.h`). The play-defaults header is a
/// pure data table compiled into the boot body, so a revision that only changes bindings leaves
/// the lift untouched; hashing it makes such a change force a relink. This is the same trio the
/// standalone `write_native_manifest.py` hashes; no PE export table is read.
pub fn xb3_stub_hash(runtime_native: &Path, upstream: &Path) -> String {
    let games = runtime_native.join("games").join("xc3ns2");
    let mut pairs = vec![
        (
            "xc3/src/xc2_modules.h".to_string(),
            upstream.join("src").join("xc2_modules.h"),
        ),
        (
            "xc3ns2/xc3ns2_game.h".to_string(),
            games.join("xc3ns2_game.h"),
        ),
        (
            "xc3ns2/xc3ns2_play_defaults.h".to_string(),
            games.join("xc3ns2_play_defaults.h"),
        ),
    ];
    hash_named_files(&mut pairs)
}

/// The shared runtime archives `build_native_boot.sh` links into `xc3_boot`, in its own order.
/// The names are the script's `RUNTIME_ARCHIVES`; the directory is [`xb3_runtime_build_dir`].
pub const XB3_RUNTIME_ARCHIVES: [&str; 8] = [
    "libnxrt_gfx.a",
    "libnxrt.a",
    "libnxrt_imgui.a",
    "libnxrt_volk.a",
    "libnxrt_tiling.a",
    "libnxrt_astc2bc7.a",
    "libnxrt_zstd.a",
    "_deps/sdl3-build/libSDL3.a",
];

/// The upstream translation units the XB3 build script compiles into the boot (`BOOT_SRCS`).
pub const XB3_BOOT_UPSTREAM_SOURCES: [&str; 4] = [
    "xc3_boot.cpp",
    "xc3_fixes.cpp",
    "x2_audio301.cpp",
    "x2_opus301.cpp",
];

/// The fixed files beside the script that decide the produced ELF: the script itself carries the
/// compiler flags, the include paths, the defines and the archive list; the Windows shim and the
/// int64 compatibility header are force-included; the patches rewrite the upstream boot sources.
const XB3_BOOT_TARGET_FILES: [&str; 3] = [
    "build_native_boot.sh",
    "msvc_int64_compat.h",
    "windows_shim/windows.h",
];

/// Append every regular file under `root` as `<label_prefix>/<relative path>`.
///
/// The order does not matter for [`hash_named_files`] (it sorts by label), but directory entries
/// are visited in sorted order anyway so the walk itself is deterministic on every host.
fn collect_tree(
    root: &Path,
    label_prefix: &str,
    skip_dirs: &[&str],
    out: &mut Vec<(String, PathBuf)>,
) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                let name = path.file_name().and_then(|name| name.to_str());
                if skip_dirs.contains(&name.unwrap_or_default()) {
                    continue;
                }
                stack.push(path);
            } else if path.is_file() {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                out.push((
                    format!(
                        "{label_prefix}/{}",
                        relative.to_string_lossy().replace('\\', "/")
                    ),
                    path,
                ));
            }
        }
    }
}

/// The directory the shared runtime archives are linked from. Both adapters and the preparation
/// script resolve the same location: `$NXRT_GFX_BUILD` when set, otherwise the per-user managed
/// cache. See [`super::native_runtime`].
pub fn xb3_runtime_build_dir(_runtime_native: &Path) -> Option<PathBuf> {
    super::native_runtime::runtime_build_dir()
}

/// Everything that decides the `xc3_boot` ELF apart from the lift: the shared runtime sources, the
/// XB3 game adapter, the boot translation units and their maintained patches, the build script
/// (flags/includes/defines/archive list), the shared contracts it sources from `targets/shared/`
/// and the prebuilt runtime archives themselves.
///
/// The recorded `link` identity alone covers only `{abi, cpu, stub, lift}`, and the stub covers
/// three headers. A runtime change (for example the transform-feedback SPIR-V relocation) can
/// alter `libnxrt_gfx.a` without changing any of those values, so an incremental update would
/// reuse the linked `xc3_boot`. Hashing this closure forces a relink whenever one of its inputs
/// changes.
///
/// Missing files contribute nothing (the same rule as [`hash_named_files`]): a deleted archive or
/// absent runtime tree must not make the identity uncomputable, it makes the build script fail
/// with `missing: ...` instead.
pub fn xb3_native_closure_hash(runtime_native: &Path, upstream: &Path) -> String {
    xb3_native_closure_hash_in(
        runtime_native,
        upstream,
        xb3_runtime_build_dir(runtime_native).as_deref(),
    )
}

/// [`xb3_native_closure_hash`] with an explicit archive directory, so a test pins the algorithm
/// without mutating `NXRT_GFX_BUILD` for the rest of the suite.
pub fn xb3_native_closure_hash_in(
    runtime_native: &Path,
    upstream: &Path,
    runtime_build: Option<&Path>,
) -> String {
    let mut pairs: Vec<(String, PathBuf)> = Vec::new();
    collect_tree(&runtime_native.join("src"), "src", &["tests"], &mut pairs);
    collect_tree(
        &runtime_native.join("include"),
        "include",
        &["tests"],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("recomp").join("include"),
        "recomp",
        &[],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("games").join("xc3ns2"),
        "games/xc3ns2",
        &["tests"],
        &mut pairs,
    );

    let native_target = runtime_native.join("targets").join("xc3ns2").join("native");
    for name in XB3_BOOT_TARGET_FILES {
        pairs.push((format!("target/{name}"), native_target.join(name)));
    }
    collect_tree(
        &native_target.join("patches"),
        "target/patches",
        &[],
        &mut pairs,
    );
    // The build script sources two contracts from `targets/shared/` (the runtime archive freshness
    // graph and the lifted-object code-generation signature). Editing one of them changes the
    // produced ELF while leaving the script's own bytes untouched, so an identity that hashed only
    // `build_native_boot.sh` would reuse a link the new contract no longer describes.
    collect_tree(
        &runtime_native.join("targets").join("shared"),
        "target/shared",
        &[],
        &mut pairs,
    );

    for name in XB3_BOOT_UPSTREAM_SOURCES {
        pairs.push((
            format!("upstream/src/{name}"),
            upstream.join("src").join(name),
        ));
    }

    if let Some(build) = runtime_build {
        for name in XB3_RUNTIME_ARCHIVES {
            pairs.push((format!("runtime/{name}"), build.join(name)));
        }
        if let Some(archive) = crate::upscaler::ngx_link_archive(runtime_build) {
            pairs.push(("runtime/ngx/libnvsdk_ngx.a".to_string(), archive));
        }
    }

    hash_named_files(&mut pairs)
}

/// The link identity the XB3 `link` hash and the reuse gate are computed from: the stub hash
/// (module table + adapter + play-defaults headers) and the runtime closure above.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb3LinkIdentity {
    pub stub: String,
    pub closure: String,
    pub compiler: String,
}

impl Xb3LinkIdentity {
    /// Recompute all halves from the current source trees and the effective runtime build
    /// directory ([`xb3_runtime_build_dir`]).
    pub fn compute(runtime_native: &Path, upstream: &Path) -> Self {
        Self::compute_in(
            runtime_native,
            upstream,
            xb3_runtime_build_dir(runtime_native).as_deref(),
        )
    }

    /// [`Xb3LinkIdentity::compute`] with an explicit archive directory. Tests use this so a
    /// fixture does not depend on the host's managed cache.
    pub fn compute_in(
        runtime_native: &Path,
        upstream: &Path,
        runtime_build: Option<&Path>,
    ) -> Self {
        let compiler = super::native_build::native_compiler_identity_from_env();
        Self {
            stub: xb3_stub_hash(runtime_native, upstream),
            closure: xb3_native_closure_hash_in(runtime_native, upstream, runtime_build),
            compiler: compiler
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }
}

/// Write `<install>/build/native/install-manifest.json` after verifying the lift matches the
/// recorded lift evidence and the artifact is an ELF. Mirrors
/// [`crate::setup::native_build::write_native_manifest`] with the XB3 executable label; nothing
/// outside `build/native/` is written.
pub fn write_xb3_native_manifest(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
) -> Result<NativeManifestOutcome, String> {
    write_xb3_native_manifest_in(
        install_root,
        runtime_native,
        upstream,
        xb3_runtime_build_dir(runtime_native).as_deref(),
    )
}

/// [`write_xb3_native_manifest`] with an explicit archive directory. The production path uses the
/// managed cache; tests pass their fixture tree.
pub fn write_xb3_native_manifest_in(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
    runtime_build: Option<&Path>,
) -> Result<NativeManifestOutcome, String> {
    let (previous, reused_from) = xb3_lift_evidence(install_root)?;
    let lift = xb3_native_lift(install_root)?;
    let computed = serde_json::to_value(&lift).expect("lift serializes");
    if computed != previous {
        return Err(format!(
            "Native link verification failed: recorded lift ({reused_from}) does not match current ExeFS input, sites or lifter. Native link cannot be verified or reused; run the lift step again. Recorded: {previous}; current: {computed}"
        ));
    }

    let abi = native_abi(runtime_native)?;
    let abi_signature = abi
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let abi_version = abi
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let identity = Xb3LinkIdentity::compute_in(runtime_native, upstream, runtime_build);
    let stub = identity.stub.clone();
    let compiler = super::native_build::native_compiler_identity_from_env();
    let compiler_identity = compiler
        .get("identity")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let link = native_link_hash_with_closure(&abi, &stub, &identity.closure, &lift, &compiler);

    let exe = install_root.join(XB3_EXECUTABLE);
    let artifact = elf_identity_named(&exe, XB3_EXECUTABLE)?;
    let build_id = artifact
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let artifact_size = artifact
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();

    // The build script writes the manifest immediately after its link and records the closure of
    // the archives it linked. If the archives were replaced between that write and this one (a
    // concurrent cmake/ninja rebuild, a second Setup), the recorded closure and the recomputed
    // one differ: refuse to write a manifest for an executable whose linked archives do not match
    // the current closure. The script itself holds the link lock and re-checks its archive
    // digests; this is the launcher-side half of the same contract.
    let manifest = install_root.join(XB3_NATIVE_MANIFEST_REL);
    if let Ok(bytes) = fs::read(&manifest) {
        if let Ok(existing) = serde_json::from_slice::<Value>(&bytes) {
            let same_executable = existing
                .get("artifact")
                .and_then(|value| value.get("sha256"))
                .and_then(Value::as_str)
                .zip(artifact.get("sha256").and_then(Value::as_str))
                .is_some_and(|(recorded, current)| recorded == current);
            if same_executable {
                if let Some(recorded) = existing.get("closure").and_then(Value::as_str) {
                    if recorded != identity.closure {
                        return Err(format!(
                            "runtime closure changed after the build script's link (script recorded {recorded}, current runtime is {}); a shared runtime archive was rebuilt or replaced during the link. Rerun Setup so the executable is linked against the current archives.",
                            identity.closure
                        ));
                    }
                }
                if let Some(recorded) = existing
                    .get("compiler")
                    .and_then(|value| value.get("identity"))
                    .and_then(Value::as_str)
                {
                    if recorded != compiler_identity {
                        return Err(format!(
                            "compiler identity changed after the build script's link (script recorded {recorded}, current is {compiler_identity}); rerun Setup so the executable is linked with the current compiler."
                        ));
                    }
                }
            }
        }
    }

    let mut document = json!({
        "version": 1_u64,
        "target": "xc3ns2",
        "lift": computed,
        "link": link,
        "abi": abi,
        "cpu": NATIVE_CPU_VARIANT,
        "stub": stub,
        "closure": identity.closure,
        "artifact": artifact,
        "lift_reused_from": if reused_from == "build/install-manifest.json" {
            reused_from.to_string()
        } else {
            format!("{reused_from} (launcher-owned; no upstream lift record present)")
        },
    });
    document
        .as_object_mut()
        .expect("manifest is an object")
        .insert("compiler".into(), compiler);
    if let Some(parent) = manifest.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut pretty = serde_json::to_string_pretty(&document)
        .map_err(|error| format!("could not serialize the native manifest: {error}"))?;
    pretty.push('\n');
    if fs::read(&manifest).ok().as_deref() != Some(pretty.as_bytes()) {
        let temporary = manifest.with_extension("json.tmp");
        fs::write(&temporary, pretty)
            .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
        fs::rename(&temporary, &manifest)
            .map_err(|error| format!("could not replace {}: {error}", manifest.display()))?;
    }

    Ok(NativeManifestOutcome {
        manifest,
        lift,
        link,
        abi_signature,
        abi_version,
        build_id,
        artifact_size,
    })
}

/// Readiness predicate shared by the GUI: XB3 ELF executable, a non-empty native manifest `link`
/// and an `artifact` block that names the executable on disk. A failed manifest write leaves the
/// previous manifest beside the new ELF; the artifact comparison makes that an unverified link.
pub fn xb3_native_ready(install_root: &Path) -> bool {
    let exe = install_root.join(XB3_EXECUTABLE);
    exe.is_file()
        && is_elf(&exe)
        && link_present(&install_root.join(XB3_NATIVE_MANIFEST_REL))
        && super::native_build::manifest_artifact_matches(
            install_root,
            XB3_EXECUTABLE,
            XB3_NATIVE_MANIFEST_REL,
        )
}

/// True when the native manifest's recorded lift still matches the current ExeFS input, sites
/// and installed lifter.
///
/// [`xb3_native_ready`] only proves an executable and a `link` entry exist. A patch the player
/// enabled after the last link changes `build/exefs-patched`, so the executable was built from
/// other code. Resume must not reuse that link, and a verified link must not seed
/// `m3_applied.json` from the newer patch state: the snapshot would record a rebuild that did not
/// occur. This is the same comparison [`write_xb3_native_manifest`] enforces when it writes the
/// manifest (`xb3_native_lift` recomputed vs the recorded `lift`). Read-only.
pub fn xb3_native_link_inputs_current(install_root: &Path) -> bool {
    let manifest = install_root.join(XB3_NATIVE_MANIFEST_REL);
    let Ok(bytes) = fs::read(&manifest) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(recorded) = value.get("lift") else {
        return false;
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded.clone()) else {
        return false;
    };
    match xb3_native_lift(install_root) {
        Ok(current) => recorded == current,
        Err(_) => false,
    }
}

/// True when the stub hash recorded in the native manifest matches `current_stub`, which the
/// caller recomputes with [`xb3_stub_hash`] from the current `xc2_modules.h`,
/// `xc3ns2_game.h` and `xc3ns2_play_defaults.h`.
///
/// The lift only describes the patched ExeFS, sites and lifter. A table-only change to the
/// play-defaults header leaves the lift identical while the linked `xc3_boot` still carries the
/// old bindings, so the recorded stub is the evidence that the executable was linked from the
/// current sources. Read-only.
pub fn xb3_native_stub_current(install_root: &Path, current_stub: &str) -> bool {
    let manifest = install_root.join(XB3_NATIVE_MANIFEST_REL);
    let Ok(bytes) = fs::read(&manifest) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value.get("stub").and_then(Value::as_str) == Some(current_stub)
}

/// True when the runtime closure recorded in the native manifest matches `current_closure`, which
/// the caller recomputes with [`xb3_native_closure_hash`].
///
/// Without this, a shared runtime change (an archive rebuild or a service correction) changes the
/// archives the ELF links but leaves `stub` and `lift` identical, so Setup would report the stale
/// `xc3_boot` as reusable. An older manifest without `closure` fails the check and forces one
/// relink instead of being trusted. Read-only.
pub fn xb3_native_closure_current(install_root: &Path, current_closure: &str) -> bool {
    let manifest = install_root.join(XB3_NATIVE_MANIFEST_REL);
    let Ok(bytes) = fs::read(&manifest) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value.get("closure").and_then(Value::as_str) == Some(current_closure)
}

/// The complete XB3 native link-reuse predicate: the ELF and its `link` entry exist, the recorded
/// lift still matches the ExeFS input/lifter, and (when the caller can recompute them) the
/// recorded stub and runtime closure still match the current sources.
///
/// `current_stub` is `None` only when the launcher cannot locate its `runtime-native` sources
/// (for example a GUI pre-run hint); the gate then falls back to the lift check, exactly as
/// before. Setup always supplies the recomputed value from [`xb3_stub_hash`], so a header-only
/// change forces a relink instead of reusing the stale executable.
pub fn xb3_native_link_reusable(install_root: &Path, current_stub: Option<&str>) -> bool {
    if !(xb3_native_ready(install_root) && xb3_native_link_inputs_current(install_root)) {
        return false;
    }
    current_stub.is_none_or(|stub| xb3_native_stub_current(install_root, stub))
}

/// The full reuse gate including the runtime closure. Setup calls this with the tri-state
/// identity: a packaged deploy keeps the executable as its authority, but a source-backed install
/// whose identity cannot be recomputed must relink (see
/// [`crate::setup::native_build::LinkIdentityState`]).
pub fn xb3_native_link_reusable_with(
    install_root: &Path,
    current: &crate::setup::native_build::LinkIdentityState<Xb3LinkIdentity>,
) -> bool {
    match current {
        crate::setup::native_build::LinkIdentityState::Current(identity) => {
            xb3_native_link_reusable(install_root, Some(&identity.stub))
                && xb3_native_closure_current(install_root, &identity.closure)
                && crate::setup::native_build::native_compiler_current(
                    install_root,
                    &identity.compiler,
                )
        }
        // No sources to hash: the ELF and its manifest are the only evidence available.
        crate::setup::native_build::LinkIdentityState::Unavailable(_) => {
            let compiler = crate::setup::native_build::native_compiler_identity_from_env();
            let current = compiler
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default();
            xb3_native_link_reusable(install_root, None)
                && crate::setup::native_build::native_compiler_current(install_root, current)
        }
        crate::setup::native_build::LinkIdentityState::Invalid(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture tree's archive directory, passed explicitly so the test does not read the
    /// host's managed cache.
    fn write_manifest(
        install_root: &Path,
        runtime_native: &Path,
        upstream: &Path,
    ) -> Result<NativeManifestOutcome, String> {
        write_xb3_native_manifest_in(
            install_root,
            runtime_native,
            upstream,
            Some(&fixture_runtime_build(install_root)),
        )
    }

    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-xb3-contract-{}-{tag}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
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

    /// A synthetic ELF with a GNU build-id note (identity only, not executable code).
    fn elf_with_build_id(build_id: &[u8]) -> Vec<u8> {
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
        data
    }

    fn ready_install(root: &Path) -> Xb3Paths {
        let paths = Xb3Paths::new(root);
        for module in GameKind::Xc3.profile().modules {
            write(&paths.exefs.join(module), b"NSO0");
        }
        write(&paths.romfs.join("bf3.ard"), b"BF3");
        for module in GameKind::Xc3.profile().modules {
            write(&paths.lift.join(module).join("module.cpp"), b"// lifted\n");
            write(&paths.patched_exefs.join(module), b"patched");
        }
        write(&paths.patched_exefs.join("m3_state.json"), b"{}");
        write(&paths.boot, &elf_with_build_id(b"xc3boot"));
        write(
            &paths.native_manifest,
            br#"{"version":1,"link":"0123456789abcdef"}"#,
        );
        fs::create_dir_all(&paths.shader_cache).unwrap();
        write(&paths.ini, b"[system]\nlanguage = Japanese\n");
        paths
    }

    #[test]
    fn workflow_keeps_ips_strictly_before_lift() {
        let workflow = plan_workflow(Path::new("/nonexistent"));
        assert_eq!(
            workflow.step_ids(),
            vec!["ingest", "unburger", "lift", "link", "shaders", "boot"]
        );
        let ips = workflow
            .steps
            .iter()
            .position(|s| s.step == Xb3Step::UnburgerIps)
            .unwrap();
        let lift = workflow
            .steps
            .iter()
            .position(|s| s.step == Xb3Step::Lift)
            .unwrap();
        assert!(ips < lift, "IPS32 must precede lift");
        assert!(workflow.ips_before_lift);
    }

    #[test]
    fn boot_plan_is_native_japanese_and_has_no_proton_prerequisite() {
        let root = TempDir::new("boot-plan");
        let paths = ready_install(root.path());
        // DLC is optional; creating `dump/dlc` is the only thing that turns NXRT_AOC_DIR on.
        let plan = boot_plan(root.path(), Xb3Gfx::Window, 42);
        assert!(plan.ready(), "{:?}", plan.missing);
        assert_eq!(plan.program, paths.boot);
        assert_eq!(plan.cwd, paths.root);
        assert_eq!(plan.env.get("NXRT_SYSTEM_LANGUAGE").unwrap(), "Japanese");
        assert_eq!(
            plan.env.get("NXRT_FS_ROMFS").unwrap(),
            &paths.romfs.to_string_lossy().into_owned()
        );
        assert_eq!(
            plan.env.get("NXRT_NVN_SHADER_CACHE").unwrap(),
            &paths.shader_cache.to_string_lossy().into_owned()
        );
        assert!(!plan.env.contains_key("NXRT_AOC_DIR"));
        assert!(plan
            .args
            .windows(2)
            .any(|w| w[0] == "--gfx" && w[1] == "window"));
        assert!(plan
            .args
            .windows(2)
            .any(|w| w[0] == "--exefs" && w[1] == paths.patched_exefs.to_string_lossy()));
        for key in plan.env.keys() {
            let upper = key.to_ascii_uppercase();
            assert!(
                !upper.contains("PROTON")
                    && !upper.contains("WINE")
                    && !upper.contains("STEAM")
                    && !upper.contains("UMU"),
                "native plan leaked a Proton variable: {key}"
            );
        }
        assert!(!plan.program.to_string_lossy().ends_with(".exe"));
    }

    /// The XB3 rock/terrain layer is one-sided and the compiled default `front_face_mode=1` culls
    /// it. The planner must pin the no-flip value for both presentation modes, and the same table
    /// must feed the shader prefill (`archive_shaders.rs`).
    #[test]
    fn boot_plan_pins_the_no_flip_front_face_mode() {
        assert!(
            XB3_LAUNCH_SET
                .iter()
                .any(|(key, value)| *key == "NXRT_NVN_FRONT_FACE_MODE" && *value == "2"),
            "the XB3 launch set must override the XC2-measured compiled default 1"
        );
        let root = TempDir::new("front-face");
        ready_install(root.path());
        for gfx in [Xb3Gfx::Window, Xb3Gfx::Headless] {
            let plan = boot_plan(root.path(), gfx, 3);
            assert!(plan.ready(), "{:?}", plan.missing);
            assert_eq!(
                plan.env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
                Some("2"),
                "{} boot lost the no-flip front face",
                gfx.as_str()
            );
        }
    }

    #[test]
    fn aoc_is_named_only_when_dump_dlc_exists() {
        let root = TempDir::new("aoc");
        let paths = ready_install(root.path());
        fs::create_dir_all(paths.dump_dlc.join("010074F013263001/romfs")).unwrap();
        let plan = boot_plan(root.path(), Xb3Gfx::Headless, 1);
        assert_eq!(
            plan.env.get("NXRT_AOC_DIR").unwrap(),
            &paths.dump_dlc.to_string_lossy().into_owned()
        );
        // The import creates `dump/dlc` even before the player owns an add-on, so the key is set:
        // the runtime scans the per-title subfolders and simply finds none.
        let empty = TempDir::new("aoc-empty");
        let empty_paths = ready_install(empty.path());
        fs::create_dir_all(&empty_paths.dump_dlc).unwrap();
        let plan = boot_plan(empty.path(), Xb3Gfx::Headless, 1);
        assert!(plan.env.contains_key("NXRT_AOC_DIR"));
    }

    #[test]
    fn switch2_nup_dump_layout_is_read_without_root_links() {
        let root = TempDir::new("nup-dump-layout");
        let paths = ready_install(root.path());
        // Reproduce the GUI `.nup` import: the Switch 2 dump lives under `nup_dump/` and the
        // install root has no `exefs`/`romfs` junctions yet.
        let dump = root.path().join("nup_dump");
        fs::create_dir_all(&dump).unwrap();
        fs::rename(&paths.exefs, dump.join("exefs")).unwrap();
        fs::create_dir_all(dump.join("romfs")).unwrap();
        fs::rename(
            paths.romfs.join("bf3.ard"),
            dump.join("romfs").join("bf3.ard"),
        )
        .unwrap();
        fs::remove_dir_all(&paths.romfs).unwrap();
        fs::create_dir_all(dump.join("dlc").join("010074F013263001").join("romfs")).unwrap();

        let workflow = plan_workflow(root.path());
        assert!(workflow.ready(), "{:?}", workflow.missing);
        assert_eq!(
            workflow.aoc_dir.as_deref(),
            Some(dump.join("dlc").as_path())
        );

        let plan = boot_plan(root.path(), Xb3Gfx::Headless, 7);
        assert_eq!(
            plan.env.get("NXRT_FS_ROMFS").unwrap(),
            &dump.join("romfs").to_string_lossy().into_owned()
        );
        assert_eq!(
            plan.env.get("NXRT_AOC_DIR").unwrap(),
            &dump.join("dlc").to_string_lossy().into_owned()
        );
    }

    #[test]
    fn missing_game_archive_and_boot_are_reported_not_guessed() {
        let root = TempDir::new("missing");
        let paths = Xb3Paths::new(root.path());
        for module in GameKind::Xc3.profile().modules {
            write(&paths.exefs.join(module), b"NSO0");
        }
        let workflow = plan_workflow(root.path());
        assert!(!workflow.ready());
        assert!(workflow.missing.iter().any(|m| m.contains("bf3.ard")));
        assert!(workflow.missing.iter().any(|m| m.contains("xc3_boot")));
        assert!(!workflow
            .missing
            .iter()
            .any(|m| m.starts_with("exefs/") && m.contains("is missing")));
    }

    #[test]
    fn profile_matches_the_pinned_xb3_facts() {
        let profile = profile();
        assert_eq!(profile.kind, GameKind::Xc3);
        assert_eq!(profile.executable, XB3_EXECUTABLE);
        assert_eq!(profile.romfs_archive, Some("bf3.ard"));
        assert_eq!(profile.nup_layout, crate::game::NupLayout::Switch2Dlc);
        assert_eq!(profile.unburger.required_language, XB3_REQUIRED_LANGUAGE);
        assert_eq!(
            profile.unburger.main_build_id_40,
            "d93b70bcb9347c11c815f29b6f18bda0c4acbef1"
        );
    }

    #[test]
    fn native_boot_present_requires_a_real_elf() {
        let root = TempDir::new("elf");
        let paths = Xb3Paths::new(root.path());
        write(&paths.boot, b"MZ\x90\x00");
        assert!(!native_boot_present(root.path()));
        write(&paths.boot, &elf_with_build_id(b"id"));
        assert!(native_boot_present(root.path()));
    }

    /// A synthetic XB3 install: patched ExeFS + lift + sites + runtime headers + upstream header +
    /// shared legacy lift manifest + an ELF identity. Nothing is read from a real dump.
    fn native_fixture(root: &Path) -> (PathBuf, PathBuf, LiftInputs) {
        let payload = root.join("app");
        let nx = payload
            .join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("nxrecomp");
        fs::create_dir_all(&nx).unwrap();
        fs::write(nx.join("__init__.py"), b"# nxrecomp\n").unwrap();
        let sites = payload.join("xc3").join("sites");
        fs::create_dir_all(&sites).unwrap();

        let exefs = root.join("build").join("exefs-patched");
        for module in MODULES {
            write(&exefs.join(module), format!("module-{module}").as_bytes());
            write(
                &sites.join(format!("sites-{module}.txt")),
                format!("site-{module}").as_bytes(),
            );
        }
        write(&exefs.join("m3_state.json"), br#"{"active":true}"#);
        for module in MODULES {
            write(
                &root
                    .join("build")
                    .join("lift")
                    .join(module)
                    .join(format!("module_{module}.cpp")),
                b"// lifted\n",
            );
        }
        let lift = lift_inputs_hash(&payload, &exefs, &sites);
        write(
            &root.join("build/install-manifest.json"),
            serde_json::to_string(&json!({"version": 1, "lift": lift}))
                .unwrap()
                .as_bytes(),
        );

        let runtime_native = root.join("runtime-native");
        write(
            &runtime_native.join("recomp/include/nxrecomp/ctx.h"),
            b"#define NXRECOMP_ABI_VERSION 3\n",
        );
        write(
            &runtime_native.join("recomp/include/nxrecomp/ctx_types.h"),
            b"// types\n",
        );
        write(
            &runtime_native.join("include/nxrt/abi.h"),
            b"constexpr uint32_t kAbiVersion = 3;\n",
        );
        write(
            &runtime_native.join("games/xc3ns2/xc3ns2_game.h"),
            b"// game\n",
        );
        write(
            &runtime_native.join("games/xc3ns2/xc3ns2_play_defaults.h"),
            b"// play defaults rev 4\n",
        );
        let upstream = root.join("upstream/xc3");
        write(&upstream.join("src/xc2_modules.h"), b"// modules\n");
        // The runtime closure inputs: one file per hashed tree, the boot target files, the
        // upstream boot units and the prebuilt runtime archives. `native_fixture` writes them so
        // the manifest writer's `closure` is a real fingerprint instead of the empty digest.
        write(&runtime_native.join("src/runtime_a.cpp"), b"// runtime a\n");
        write(
            &runtime_native.join("include/nxrt/runtime_a.h"),
            b"// header\n",
        );
        write(
            &runtime_native.join("games/xc3ns2/xc3ns2_data.cpp"),
            b"// adapter\n",
        );
        let native_target = runtime_native.join("targets/xc3ns2/native");
        for name in XB3_BOOT_TARGET_FILES {
            write(&native_target.join(name), b"// boot target\n");
        }
        write(&native_target.join("patches/boot.diff"), b"--- a\n+++ b\n");
        for name in XB3_BOOT_UPSTREAM_SOURCES {
            write(&upstream.join("src").join(name), b"// boot\n");
        }
        for name in XB3_RUNTIME_ARCHIVES {
            write(&root.join("runtime-native/build").join(name), b"archive");
        }
        write(&root.join(XB3_EXECUTABLE), &elf_with_build_id(b"xc3id"));
        (runtime_native, upstream, lift)
    }

    /// The archive directory the fixture's closure is computed from. It is passed explicitly to
    /// `xb3_native_closure_hash_in`, so the tests neither read the host's managed cache nor
    /// mutate `NXRT_GFX_BUILD` for the rest of the suite.
    fn fixture_runtime_build(root: &Path) -> PathBuf {
        root.join("runtime-native/build")
    }

    #[test]
    fn xb3_native_manifest_writes_a_string_link_and_labels_the_xc3_artifact() {
        let root = TempDir::new("xb3-manifest");
        let (runtime_native, upstream, lift) = native_fixture(root.path());
        let outcome = write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert_eq!(outcome.lift, lift);
        assert_eq!(outcome.link.len(), 64);
        assert_eq!(outcome.abi_version, 3);
        assert_eq!(outcome.build_id, "7863336964"); // hex of "xc3id"

        let manifest: Value =
            serde_json::from_slice(&fs::read(root.path().join(XB3_NATIVE_MANIFEST_REL)).unwrap())
                .unwrap();
        assert_eq!(manifest["version"], 1);
        assert_eq!(manifest["target"], "xc3ns2");
        assert!(manifest["link"].is_string());
        assert!(manifest["lift"].is_object());
        assert_eq!(manifest["artifact"]["path"], XB3_EXECUTABLE);
        assert_eq!(manifest["artifact"]["build_id"], "7863336964");
        assert_eq!(manifest["lift_reused_from"], "build/install-manifest.json");
        assert!(manifest.get("runtime_dlls").is_none());
        assert!(manifest["stub"].is_string());
        // The runtime closure is recorded, so a manifest can show *why* a link is stale.
        assert!(manifest["closure"].is_string());
        assert_eq!(manifest["closure"].as_str().unwrap().len(), 64);
        assert!(xb3_native_ready(root.path()));

        // The recorded lift and the patched ExeFS must agree, or the native link manifest is not
        // written.
        write(
            &root.path().join("build/exefs-patched/main"),
            b"changed-main",
        );
        let error = write_manifest(root.path(), &runtime_native, &upstream).unwrap_err();
        assert!(error.contains("Native link verification failed"), "{error}");
        assert!(error.contains("Recorded:"), "{error}");
        assert!(error.contains("current:"), "{error}");
    }

    /// A migrated XB3 payload changes one module's sites file. The recorded lift must stop being
    /// reusable, the link writer must reject the stale lift, and a replacement `xc3_boot` must
    /// stay unplayable until a re-lift records the new inputs and the manifest names it again.
    #[test]
    fn a_stale_xb3_lift_blocks_link_reuse_until_the_relift_is_recorded() {
        let root = TempDir::new("xb3-stale-lift");
        let payload = root.path().join("app");
        let sites = payload.join("xc3/sites");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(xb3_native_ready(root.path()));
        assert!(xb3_lift_current(root.path()));

        write(&sites.join("sites-main.txt"), b"v0.4.0-main-hooks");
        assert!(
            xb3_lift_complete(root.path()),
            "the lifted C++ is still on disk"
        );
        assert!(!xb3_lift_current(root.path()));
        assert!(!xb3_native_link_inputs_current(root.path()));
        assert!(!xb3_native_link_reusable(root.path(), Some("stub")));

        // A relink attempt writes a new `xc3_boot` before the manifest writer verifies the lift;
        // the old manifest no longer names it, so Play must refuse the executable.
        write(
            &root.path().join(XB3_EXECUTABLE),
            &elf_with_build_id(b"new"),
        );
        assert!(!xb3_native_ready(root.path()));
        assert!(write_manifest(root.path(), &runtime_native, &upstream).is_err());

        // The link script re-lifts the changed module and records the new lift; the writer then
        // accepts it and binds the executable it produced.
        let refreshed = xb3_native_lift(root.path()).unwrap();
        write(
            &root.path().join("build/install-manifest.json"),
            serde_json::to_vec(&json!({"version": 1, "lift": refreshed}))
                .unwrap()
                .as_slice(),
        );
        assert!(xb3_lift_current(root.path()));
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(xb3_native_ready(root.path()));
        assert!(xb3_native_link_inputs_current(root.path()));
    }

    /// The stub and the closure are independent: a runtime edit moves the closure and leaves the
    /// stub byte-identical. A shared-runtime change that leaves `stub`, `abi` and `lift` untouched
    /// must still force a relink of `xc3_boot`.
    #[test]
    fn a_runtime_source_change_moves_the_closure_and_not_the_stub() {
        let root = TempDir::new("xb3-closure-runtime");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        let build = fixture_runtime_build(root.path());
        let before_stub = xb3_stub_hash(&runtime_native, &upstream);
        let before_closure = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_eq!(before_closure.len(), 64);

        // A runtime fix (an edited service, a rebuilt gfx object: same class as the xfb patch).
        write(
            &runtime_native.join("src/runtime_a.cpp"),
            b"// runtime a, fixed\n",
        );
        assert_eq!(
            before_stub,
            xb3_stub_hash(&runtime_native, &upstream),
            "a runtime source edit must not touch the stub hash"
        );
        let after_closure = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(before_closure, after_closure);

        // Restoring the exact bytes restores the exact fingerprint (no mtime/order input).
        write(&runtime_native.join("src/runtime_a.cpp"), b"// runtime a\n");
        assert_eq!(
            before_closure,
            xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build))
        );
    }

    /// The linked archives are part of the identity: a rebuilt `libnxrt_gfx.a` alone must force a
    /// relink even when every source file is unchanged (an incremental build with a newer archive).
    #[test]
    fn a_rebuilt_runtime_archive_moves_the_closure() {
        let root = TempDir::new("xb3-closure-archive");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        let build = fixture_runtime_build(root.path());
        let before = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        write(&build.join("libnxrt_gfx.a"), b"rebuilt archive");
        let after = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(before, after);
    }

    /// The boot translation units, their patches and the build script decide the ELF too.
    #[test]
    fn the_boot_sources_the_patches_and_the_build_script_move_the_closure() {
        let root = TempDir::new("xb3-closure-boot");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        let build = fixture_runtime_build(root.path());
        let baseline = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        let native_target = runtime_native.join("targets/xc3ns2/native");

        write(
            &upstream.join("src/xc3_boot.cpp"),
            b"// boot, patched upstream\n",
        );
        let after_boot = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(baseline, after_boot);

        write(
            &native_target.join("patches/boot.diff"),
            b"--- a\n+++ b\n+change\n",
        );
        let after_patch = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(after_boot, after_patch);

        // The script carries the compiler flags, include paths and the archive list.
        write(
            &native_target.join("build_native_boot.sh"),
            b"#!/bin/sh\n# flags\n",
        );
        let after_script = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(after_patch, after_script);

        // The force-included Windows shim is part of the boot target files too: a header edit
        // changes the emitted code without touching the script, the patches or the lift inputs.
        write(
            &native_target.join("windows_shim/windows.h"),
            b"// windows shim, edited\n",
        );
        let after_shim = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(after_script, after_shim);

        // The shared contracts the script sources (`targets/shared/{runtime_freshness,
        // codegen_signature}.sh`): they decide what stage 2 recompiles and whether a stale archive
        // is refused, so a shared-script edit must move the closure with the script untouched.
        write(
            &runtime_native.join("targets/shared/codegen_signature.sh"),
            b"#!/bin/sh\n# signature, edited\n",
        );
        let after_shared = xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build));
        assert_ne!(after_shim, after_shared);
        assert_eq!(
            b"#!/bin/sh\n# flags\n",
            fs::read(native_target.join("build_native_boot.sh"))
                .unwrap()
                .as_slice(),
            "the shared-script edit must not need a script edit to move the closure"
        );
    }

    /// The build script records a closure immediately after its link. If a shared archive is
    /// replaced before the launcher writes its own manifest, the executable in the install is no
    /// longer described by the current closure: the launcher must reject the stale closure instead
    /// of recording a fingerprint for libraries the ELF was not linked against.
    #[test]
    fn an_archive_replaced_after_the_script_manifest_is_refused() {
        let root = TempDir::new("xb3-closure-replaced");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();

        // Same executable, a different linked archive: exactly what a concurrent rebuild does.
        write(
            &fixture_runtime_build(root.path()).join("libnxrt_gfx.a"),
            b"a newer archive the executable does not contain",
        );
        let error = write_manifest(root.path(), &runtime_native, &upstream).unwrap_err();
        assert!(
            error.contains("runtime closure changed after the build script's link"),
            "{error}"
        );
        assert!(error.contains("Rerun Setup"), "{error}");
    }

    /// A manifest without `closure` must not be trusted: it has no recorded runtime identity, so
    /// the gate forces exactly one relink instead of reusing an ELF the runtime change never
    /// reached.
    #[test]
    fn a_manifest_without_a_recorded_closure_forces_a_relink() {
        let root = TempDir::new("xb3-closure-legacy");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        let identity = Xb3LinkIdentity::compute_in(
            &runtime_native,
            &upstream,
            Some(&fixture_runtime_build(root.path())),
        );

        // A complete manifest records the closure and is reusable.
        assert!(xb3_native_closure_current(root.path(), &identity.closure));
        assert!(xb3_native_link_reusable_with(
            root.path(),
            &crate::setup::native_build::LinkIdentityState::Current(identity.clone())
        ));
        // A packaged deploy has no sources: the executable/manifest stay authoritative.
        assert!(xb3_native_link_reusable_with(
            root.path(),
            &crate::setup::native_build::LinkIdentityState::Unavailable("packaged deploy".into())
        ));
        assert!(!xb3_native_link_reusable_with(
            root.path(),
            &crate::setup::native_build::LinkIdentityState::Invalid("sources unreadable".into())
        ));
        let mut stale_compiler = identity.clone();
        stale_compiler.compiler = "compiler-before-an-upgrade".to_string();
        assert!(!xb3_native_link_reusable_with(
            root.path(),
            &crate::setup::native_build::LinkIdentityState::Current(stale_compiler)
        ));

        // Drop the key, exactly as an install linked by the previous launcher has it.
        let manifest = root.path().join(XB3_NATIVE_MANIFEST_REL);
        let mut value: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("closure");
        write(&manifest, &serde_json::to_vec(&value).unwrap());

        assert!(!xb3_native_closure_current(root.path(), &identity.closure));
        assert!(
            !xb3_native_link_reusable_with(
                root.path(),
                &crate::setup::native_build::LinkIdentityState::Current(identity.clone())
            ),
            "a pre-closure manifest must force a relink"
        );
    }

    /// The closure algorithm is pinned against the standalone `write_native_manifest.py` on the
    /// exact same synthetic tree. The constant below was produced by that script; if either side
    /// changes its label set, sort order or hashing, this fails instead of letting Setup write a
    /// `link` the other writer would not.
    #[test]
    fn the_closure_matches_the_python_manifest_writer_on_the_same_fixture() {
        let root = TempDir::new("xb3-closure-cross");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        let build = fixture_runtime_build(root.path());
        assert_eq!(
            xb3_stub_hash(&runtime_native, &upstream),
            "b75d7b3949e3be13999d9c7d0707f9b4e073e0989fc782e590e477342e23f6ab"
        );
        assert_eq!(
            xb3_native_closure_hash_in(&runtime_native, &upstream, Some(&build)),
            "3b14328c55d139d4895f5f1df16514ecfd2cb7d1cfb5e656e685be35bddcfb6e"
        );
    }

    #[test]
    fn native_link_inputs_are_current_only_for_the_exact_patched_exefs() {
        let root = TempDir::new("xb3-link-current");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        // No native manifest yet: not reusable.
        assert!(!xb3_native_link_inputs_current(root.path()));
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(xb3_native_link_inputs_current(root.path()));

        // A patch enabled after the link changes the patched ExeFS. The recorded lift no longer
        // describes it, so resume must relink and must not seed the old patch state.
        write(
            &root.path().join("build/exefs-patched/main"),
            b"patched-after-link",
        );
        assert!(!xb3_native_link_inputs_current(root.path()));
    }

    /// Turn the XB3 fixture into a clean Original install: different module bytes in `exefs/`,
    /// no staging copy, and a shared legacy lift entry computed from the original tree.
    fn make_original(root: &Path) -> LiftInputs {
        let patched = root.join("build/exefs-patched");
        let vanilla = root.join("exefs");
        fs::create_dir_all(&vanilla).unwrap();
        for module in MODULES {
            write(
                &vanilla.join(module),
                format!("original-{module}").as_bytes(),
            );
        }
        fs::remove_dir_all(&patched).unwrap();
        let payload = root.join("app");
        let sites = payload.join("xc3").join("sites");
        let lift = lift_inputs_hash(&payload, &vanilla, &sites);
        write(
            &root.join("build/install-manifest.json"),
            serde_json::to_string(&json!({"version": 1, "lift": lift}))
                .unwrap()
                .as_bytes(),
        );
        lift
    }

    #[test]
    fn an_original_xb3_install_without_patched_staging_is_a_valid_native_input() {
        let root = TempDir::new("xb3-original");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        let lift = make_original(root.path());
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");

        let capability = probe_xb3_native_build(true, root.path(), Some(&script));
        assert!(capability.available, "{}", capability.detail);
        assert_eq!(xb3_native_lift(root.path()).unwrap(), lift);
        assert!(!root.path().join("build/exefs-patched").exists());

        let plan = boot_plan(root.path(), Xb3Gfx::Window, 7);
        let exefs = plan.args.iter().position(|arg| arg == "--exefs").unwrap();
        assert_eq!(
            plan.args[exefs + 1],
            root.path().join("exefs").to_string_lossy()
        );
        assert!(
            plan.missing
                .iter()
                .all(|item| !item.contains("exefs-patched")),
            "{:?}",
            plan.missing
        );

        let command = xb3_native_build_command(
            &script,
            root.path(),
            Path::new("/managed/python/bin/python3"),
            4,
        )
        .unwrap();
        let env: std::collections::BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("XC3_EXEFS").map(String::as_str),
            Some(root.path().join("exefs").to_string_lossy().as_ref())
        );

        write_manifest(root.path(), &runtime_native, &upstream).unwrap();
        assert!(xb3_native_link_inputs_current(root.path()));
    }

    #[test]
    fn an_active_xb3_state_with_incomplete_staging_refuses_the_link() {
        let root = TempDir::new("xb3-original-incomplete");
        let (_, _, _) = native_fixture(root.path());
        make_original(root.path());
        let patched = root.path().join("build/exefs-patched");
        write(&patched.join("main"), b"patched-main");
        write(&patched.join("m3_state.json"), br#"{"active":true}"#);
        let error = crate::setup::exefs_input::resolve_with(root.path(), &MODULES).unwrap_err();
        assert!(error.contains("refusing to fall back"), "{error}");
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");
        assert_eq!(
            probe_xb3_native_build(true, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::MissingPatchedExefs)
        );
        assert!(xb3_native_lift(root.path()).is_err());
    }

    #[test]
    fn the_xb3_scripts_consume_the_resolved_exefs_input() {
        let target = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/targets/xc3ns2/native");
        let shell = fs::read_to_string(target.join("build_native_boot.sh")).unwrap();
        assert!(shell.contains("XC3_EXEFS"), "the script names its input");
        assert!(
            shell.contains("--exefs \"$EXEFS\""),
            "the lifter and writer receive it"
        );
        assert!(
            !shell.contains("exefs = game / \"build\" / \"exefs-patched\""),
            "the diagnostic no longer guesses the staging copy"
        );

        let lifter = fs::read_to_string(target.join("lift_native.py")).unwrap();
        assert!(lifter.contains("\"--exefs\""), "the lifter takes the tree");
        assert!(
            !lifter.contains("exefs = install / \"build\" / \"exefs-patched\""),
            "the lifter no longer guesses the staging copy"
        );

        let python = fs::read_to_string(target.join("write_native_manifest.py")).unwrap();
        assert!(
            python.contains("parser.add_argument(\"--exefs\", required=True"),
            "{python}"
        );
        assert!(python.contains("M.build_document("), "{python}");
        let shared =
            fs::read_to_string(target.join("../../shared/native_manifest_lib.py")).unwrap();
        assert!(shared.contains("lift_inputs_hash(payload, exefs, sites"));
        assert!(
            !shared.contains("exefs = install / \"build\" / \"exefs-patched\""),
            "the writer no longer guesses the staging copy"
        );
    }

    #[test]
    fn xb3_native_probe_and_command_use_the_install_root_and_the_xc3_script() {
        let root = TempDir::new("xb3-probe");
        let script = root.path().join("build_native_boot.sh");
        write(&script, b"#!/usr/bin/env bash\n");

        assert_eq!(
            probe_xb3_native_build(false, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::UnsupportedHost)
        );
        assert_eq!(
            probe_xb3_native_build(true, root.path(), None).reason,
            Some(NativeBuildReason::MissingScript)
        );
        assert_eq!(
            probe_xb3_native_build(true, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::MissingPatchedExefs)
        );

        let _ = native_fixture(root.path());
        assert!(probe_xb3_native_build(true, root.path(), Some(&script)).available);

        fs::remove_file(root.path().join("build/exefs-patched/main")).unwrap();
        assert_eq!(
            probe_xb3_native_build(true, root.path(), Some(&script)).reason,
            Some(NativeBuildReason::MissingPatchedExefs)
        );

        let command = xb3_native_build_command(
            Path::new("/repo/runtime-native/targets/xc3ns2/native/build_native_boot.sh"),
            Path::new("/g"),
            Path::new("/managed/python/bin/python3"),
            4,
        );
        assert!(
            command.is_err(),
            "an install with no complete ExeFS input cannot name one"
        );

        let _ = native_fixture(root.path());
        let python = root.path().join("python-payload/bin/python3");
        let command = xb3_native_build_command(
            Path::new("/repo/runtime-native/targets/xc3ns2/native/build_native_boot.sh"),
            root.path(),
            &python,
            4,
        )
        .unwrap();
        assert_eq!(command.program, PathBuf::from("bash"));
        assert_eq!(
            command.args,
            vec!["/repo/runtime-native/targets/xc3ns2/native/build_native_boot.sh"]
        );
        assert_eq!(command.cwd, root.path());
        let env: std::collections::BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("XC3_INSTALL").map(String::as_str),
            Some(root.path().to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("XC3_EXEFS").map(String::as_str),
            Some(
                root.path()
                    .join("build/exefs-patched")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            env.get("XC3_PYTHON").map(String::as_str),
            Some(python.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("NXRT_LIFT_JOBS").map(String::as_str), Some("4"));
        assert_eq!(env.get("NXRT_BUILD_JOBS").map(String::as_str), Some("4"));
        match crate::setup::native_runtime::runtime_build_env() {
            Some(pair) => assert_eq!(env.get(&pair.0), Some(&pair.1)),
            None => assert!(!env.contains_key("NXRT_GFX_BUILD")),
        }
    }

    #[test]
    fn xb3_native_build_command_exports_the_resolved_python() {
        let root = TempDir::new("xb3-command-python");
        let (_, _, _) = native_fixture(root.path());
        let python = root.path().join("python-payload/bin/python3");
        let command = xb3_native_build_command(
            Path::new("/repo/runtime-native/targets/xc3ns2/native/build_native_boot.sh"),
            root.path(),
            &python,
            4,
        )
        .unwrap();
        let env: std::collections::BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("XC3_PYTHON").map(String::as_str),
            Some(python.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn xb3_native_lift_requires_sites_main_and_the_patched_main() {
        let root = TempDir::new("xb3-lift");
        assert!(xb3_native_lift(root.path()).is_err());
        let (_, _, lift) = native_fixture(root.path());
        assert_eq!(xb3_native_lift(root.path()).unwrap(), lift);
        assert_eq!(
            xb3_sites_dir(root.path()).unwrap(),
            root.path().join("app/xc3/sites")
        );

        fs::remove_file(root.path().join("app/xc3/sites/sites-main.txt")).unwrap();
        assert!(xb3_sites_dir(root.path()).is_none());
        let error = xb3_native_lift(root.path()).unwrap_err();
        assert!(error.contains("sites"), "{error}");
    }

    #[test]
    fn xb3_stub_hash_binds_the_module_table_the_game_header_and_the_play_defaults() {
        let root = TempDir::new("xb3-stub");
        let runtime_native = root.path().join("runtime-native");
        let upstream = root.path().join("upstream/xc3");
        let game = runtime_native.join("games/xc3ns2/xc3ns2_game.h");
        let play = runtime_native.join("games/xc3ns2/xc3ns2_play_defaults.h");
        let modules = upstream.join("src/xc2_modules.h");
        write(&game, b"// game\n");
        write(&play, b"// play defaults rev 4\n");
        write(&modules, b"// modules\n");
        let base = xb3_stub_hash(&runtime_native, &upstream);
        assert_eq!(base.len(), 64);
        // Same inputs, same bytes: the hash is content-addressed and stable across calls.
        assert_eq!(base, xb3_stub_hash(&runtime_native, &upstream));

        write(&modules, b"// modules v2\n");
        let modules_changed = xb3_stub_hash(&runtime_native, &upstream);
        assert_ne!(base, modules_changed);

        // A table-only play-defaults revision leaves the lift untouched; the stub must still
        // change so the link gate cannot reuse the executable built from the old bindings.
        write(&play, b"// play defaults rev 5\n");
        let play_changed = xb3_stub_hash(&runtime_native, &upstream);
        assert_ne!(modules_changed, play_changed);

        // Restoring the exact header bytes restores the exact hash (no hidden mtime input).
        write(&play, b"// play defaults rev 4\n");
        assert_eq!(modules_changed, xb3_stub_hash(&runtime_native, &upstream));
    }

    /// A table-only header change must flip the stub recorded in the manifest and make the full
    /// link-reuse predicate reject the installed executable.
    #[test]
    fn xb3_play_defaults_change_invalidates_recorded_link_reuse() {
        let root = TempDir::new("xb3-play-defaults-reuse");
        let (runtime_native, upstream, _) = native_fixture(root.path());
        let play = runtime_native.join("games/xc3ns2/xc3ns2_play_defaults.h");
        write_manifest(root.path(), &runtime_native, &upstream).unwrap();

        let before = xb3_stub_hash(&runtime_native, &upstream);
        assert!(xb3_native_stub_current(root.path(), &before));
        assert!(xb3_native_link_reusable(root.path(), Some(&before)));

        write(&play, b"// play defaults rev 5 (new bindings)\n");
        let after = xb3_stub_hash(&runtime_native, &upstream);
        assert_ne!(before, after);
        assert!(!xb3_native_stub_current(root.path(), &after));
        assert!(
            !xb3_native_link_reusable(root.path(), Some(&after)),
            "a play-defaults table change must force a relink"
        );
        // The lift is unchanged: this is the exact residual the stub check closes.
        assert!(xb3_native_link_inputs_current(root.path()));
    }

    /// The lift entry produced by the standalone `write_native_manifest.py` for the exact same
    /// synthetic fixture. Pinning it here keeps the Rust lift and the Python lifter byte-for-byte
    /// compatible, so the native manifest accepts the lift the Windows side produces.
    const PYTHON_LIFT: &str = r#"{
      "modules": {
        "main": "9b08f057e3f31c48c729af71ac9b2f96012264bbd80bb89900d6c3f31ef9190e",
        "rtld": "6e285ee0229cb4033d1051eb435aa217a38eaff1565a6bdf2aa3355667b60d78",
        "sdk": "f9655e09411aade11e8924961283543e58ec2008d8e39d32bf82fcde967857a0",
        "subsdk0": "10a796283c68a81018a230386dc3b95e890c366cd091cfd845e82b7ef17a3b43",
        "subsdk1": "ec25c357d3ba27849c319e6aa05f1037dac62312c61ea178369df3128677ba24",
        "subsdk2": "6b8397c126fccbf6570baba6f191eec984a60ecb1d546a72686518fb6f2cfab8",
        "subsdk3": "a3267187f0ed9168b8bd4d02b086e5ea28efaca1e362858c7a470a83eee8e754"
      },
      "tool": "5cf211e2d9444e8e85c2159dfe9f4cea07f727e28069647023e74648be42713a"
    }"#;

    #[test]
    fn xb3_lift_matches_the_python_manifest_writer_on_the_same_fixture() {
        let root = TempDir::new("xb3-lift-cross");
        let (_, _, lift) = native_fixture(root.path());
        let expected: Value = serde_json::from_str(PYTHON_LIFT).unwrap();
        assert_eq!(serde_json::to_value(&lift).unwrap(), expected);
    }

    /// An NSO0 module with a Build ID at 0x40. Only the header is meaningful; the identity
    /// reader (and every real module) only needs those 0x60 bytes.
    fn nso(build_id: &str) -> Vec<u8> {
        assert_eq!(build_id.len(), 40);
        let mut data = vec![0_u8; 0x60];
        data[..4].copy_from_slice(b"NSO0");
        for index in 0..20 {
            data[0x40 + index] =
                u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap();
        }
        data
    }

    /// The Switch 2 `--dlc` import layout: `nup_dump/exefs` + `nup_dump/romfs`, no root links.
    fn switch2_dump(root: &Path, archive: &str) -> PathBuf {
        let dump = root.join("nup_dump");
        for module in GameKind::Xc3.profile().modules {
            let bytes = if *module == "main" {
                nso(GameKind::Xc3.profile().main_build_id())
            } else {
                b"NSO0".to_vec()
            };
            write(&dump.join("exefs").join(module), &bytes);
        }
        write(&dump.join("romfs").join(archive), b"archive");
        dump
    }

    /// The native XB3 ingest accepts the profile archive (`bf3.ard`) and exposes it at the install
    /// root without copying or re-extracting. The pinned XC2 engine's `find_romfs` only accepts
    /// `bf2.ard`, so a valid `bf3.ard` dump must not route through it.
    #[test]
    fn xb3_ingest_accepts_a_bf3_dump_and_links_it_at_the_root() {
        let root = TempDir::new("xb3-ingest-bf3");
        let dump = switch2_dump(root.path(), "bf3.ard");
        assert!(!xb3_ingest_complete(root.path()));

        let report = xb3_ingest(root.path(), &GameInput::Dump(dump.clone())).unwrap();
        assert_eq!(report.exefs_source, dump.join("exefs"));
        assert_eq!(report.romfs_source, dump.join("romfs"));
        assert_eq!(report.created, vec!["exefs", "romfs"]);
        assert!(xb3_ingest_complete(root.path()));
        assert!(root.path().join("exefs").join("main").is_file());
        assert!(root.path().join("romfs").join("bf3.ard").is_file());
        // A second run is idempotent: the existing links are reused, not recreated.
        let report = xb3_ingest(root.path(), &GameInput::Dump(dump)).unwrap();
        assert!(report.created.is_empty());
    }

    /// An XC2 dump is rejected with an XB3 message that names `bf3.ard`, and the error does not
    /// tell the player to add `bf2.ard`.
    #[test]
    fn xb3_ingest_rejects_a_bf2_only_dump_with_an_xb3_message() {
        let root = TempDir::new("xb3-ingest-bf2");
        let dump = switch2_dump(root.path(), "bf2.ard");
        let error = xb3_ingest(root.path(), &GameInput::Dump(dump)).unwrap_err();
        assert!(error.contains("bf3.ard"), "{error}");
        assert!(error.contains("XB2"), "{error}");
        assert!(!error.contains("no bf2.ard"), "{error}");
        assert!(!xb3_ingest_complete(root.path()));
    }

    /// A BF3 archive beside an XB2 `main` is still the wrong title. Identity is checked before
    /// any link is created; the mixed tree is not accepted because one of its files looks right.
    #[test]
    fn xb3_ingest_rejects_a_mixed_tree_with_the_wrong_main_build_id() {
        let root = TempDir::new("xb3-ingest-mixed");
        let dump = switch2_dump(root.path(), "bf3.ard");
        write(
            &dump.join("exefs").join("main"),
            &nso(GameKind::Xc2.profile().main_build_id()),
        );
        let error = xb3_ingest(root.path(), &GameInput::Dump(dump)).unwrap_err();
        assert!(error.contains("not an XB3 build"), "{error}");
        assert!(!root.path().join("exefs").exists());
    }

    /// The shared archive probe is title-agnostic: an XC2-only `bf2.ard` fixture still resolves
    /// through the same profile list, so generalising ingest did not break XB2.
    #[test]
    fn archive_discovery_keeps_xb2_working() {
        let xb2 = TempDir::new("archive-xb2");
        write(&xb2.path().join("bf2.ard"), b"archive");
        assert_eq!(
            crate::setup::archive_shaders::discover_archive(xb2.path())
                .as_deref()
                .and_then(Path::file_name),
            Some(std::ffi::OsStr::new("bf2.ard"))
        );
        let xb3 = TempDir::new("archive-xb3");
        write(&xb3.path().join("bf3.ard"), b"archive");
        assert_eq!(
            crate::setup::archive_shaders::discover_archive(xb3.path())
                .as_deref()
                .and_then(Path::file_name),
            Some(std::ffi::OsStr::new("bf3.ard"))
        );
    }

    /// `done` renders the payload template instead of requiring the Windows `launch.env`. The
    /// path keys are relative to the install root and every untouched template line survives.
    #[test]
    fn xb3_done_renders_nxrt_ini_from_the_payload_without_launch_env() {
        let root = TempDir::new("xb3-done");
        let payload = root.path().join("app");
        write(
            &payload.join("engine").join("nxrt.ini.in"),
            b"; template\n[fs]\nexefs = {exefs}\nromfs = {romfs}\nmods = {mods}\nsave_dir = save\n\n[aoc]\ndir = {dlc}\n\n[nvn]\nshader_cache = {shader_cache}\nbc7_cache = {bc7_cache}\n\n[system]\nlanguage = auto\n",
        );
        let written = ensure_xb3_nxrt_ini(root.path(), &payload).unwrap();
        assert_eq!(
            written.as_deref(),
            Some(root.path().join("nxrt.ini").as_path())
        );
        let text = fs::read_to_string(root.path().join("nxrt.ini")).unwrap();
        assert!(text.contains("exefs = exefs"), "{text}");
        assert!(text.contains("romfs = romfs"), "{text}");
        assert!(text.contains("mods = mods"), "{text}");
        assert!(text.contains("shader_cache = shader_cache/spirv"), "{text}");
        assert!(text.contains("language = auto"), "{text}");
        assert!(!root.path().join("launch.env").exists());
        // Nothing changed on a second render: the file is not rewritten.
        assert!(ensure_xb3_nxrt_ini(root.path(), &payload)
            .unwrap()
            .is_none());
    }

    /// The renderer defaults come from the runtime's title and vendor layer, so a fresh render
    /// must not pin either key. A value the player wrote survives the path rewrite.
    #[test]
    fn xb3_nxrt_ini_leaves_renderer_defaults_to_the_runtime() {
        let root = TempDir::new("xb3-renderer-defaults");
        let payload = root.path().join("app");
        write(
            &payload.join("engine").join("nxrt.ini.in"),
            b"[fs]\nexefs = {exefs}\n\n[nvn]\nshader_cache = {shader_cache}\n",
        );
        ensure_xb3_nxrt_ini(root.path(), &payload).unwrap();
        let text = fs::read_to_string(root.path().join("nxrt.ini")).unwrap();
        assert!(!text.contains("mirror_capture"), "{text}");
        assert!(!text.contains("present_ahead"), "{text}");

        fs::write(
            root.path().join("nxrt.ini"),
            "[nvn]\nmirror_capture = off\npresent_ahead = 0\n",
        )
        .unwrap();
        ensure_xb3_nxrt_ini(root.path(), &payload).unwrap();
        let text = fs::read_to_string(root.path().join("nxrt.ini")).unwrap();
        assert!(text.contains("mirror_capture = off"), "{text}");
        assert!(text.contains("present_ahead = 0"), "{text}");
    }
}
