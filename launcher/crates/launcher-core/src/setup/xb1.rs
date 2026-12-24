// SPDX-License-Identifier: GPL-3.0-or-later
//! Xenoblade 1 Definitive Edition ingest.
//!
//! The Switch 2 `.nup` import writes the program-title ExeFS and the program index 0 RomFS under
//! `nup_dump/`. Setup must expose that tree at `<install>/exefs` and `<install>/romfs` before any
//! later step reads it. Unlike XB2, XB1 does not use the upstream XC2 engine's `step_ingest`,
//! which is hard-coded to `bf2.ard`; this module validates the profile's module set and the
//! `main` Build ID, then creates read-only directory links without copying or re-extracting the
//! dump.

use std::fs;
use std::path::{Path, PathBuf};

use crate::game::GameKind;
use crate::setup::GameInput;

/// The sources an ingest resolved, and the links this call created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1IngestReport {
    pub exefs_source: PathBuf,
    pub romfs_source: PathBuf,
    /// Link names created by this call (`exefs`, `romfs`); an existing valid view is reused.
    pub created: Vec<&'static str>,
}

/// The shared XB1 DE ingest. It validates the profile's ExeFS modules, the `main` Build ID and
/// the non-empty program-0 RomFS, then exposes them at `<install>/exefs` and `<install>/romfs`.
pub fn xb1_ingest(install_root: &Path, input: &GameInput) -> Result<Xb1IngestReport, String> {
    let (exefs_source, romfs_source) = xb1_ingest_sources(install_root, input)?;
    validate_xb1_exefs(&exefs_source)?;
    validate_xb1_romfs(&romfs_source)?;
    let mut created = Vec::new();
    if crate::platform::fs::ensure_directory_link(
        install_root,
        "exefs",
        &exefs_source,
        exefs_has_main,
        "XB1 DE",
    )? {
        created.push("exefs");
    }
    if crate::platform::fs::ensure_directory_link(
        install_root,
        "romfs",
        &romfs_source,
        romfs_has_content,
        "XB1 DE",
    )? {
        created.push("romfs");
    }
    // Later steps read the install-root view, so validate that view and not only the source.
    validate_xb1_exefs(&install_root.join("exefs"))?;
    validate_xb1_romfs(&install_root.join("romfs"))?;
    Ok(Xb1IngestReport {
        exefs_source,
        romfs_source,
        created,
    })
}

/// True when the install root already exposes the complete XB1 DE ExeFS and a non-empty RomFS.
/// The gate requires the install-root view so a bare `nup_dump` still runs the ingest step once.
pub fn xb1_ingest_complete(install_root: &Path) -> bool {
    let exefs = install_root.join("exefs");
    let romfs = install_root.join("romfs");
    validates_xb1_exefs(&exefs) && romfs_has_content(&romfs)
}

/// The cheap completeness gate. Identity and Build ID belong to the ingest step, which runs
/// `validate_xb1_exefs` before it links anything; this only answers "is the install-root view
/// already there".
fn validates_xb1_exefs(exefs: &Path) -> bool {
    GameKind::Xc1
        .profile()
        .modules
        .iter()
        .all(|module| exefs.join(module).is_file())
}

fn validate_xb1_exefs(exefs: &Path) -> Result<(), String> {
    let profile = GameKind::Xc1.profile();
    for module in profile.modules {
        let path = exefs.join(module);
        if !path.is_file() {
            return Err(format!(
                "the XB1 DE ExeFS is incomplete: {} is missing",
                path.display()
            ));
        }
    }
    let main = exefs.join("main");
    let Some(build_id) = crate::setup::doctor::read_nso_build_id(&main) else {
        return Err(format!(
            "{} is not an NSO0 module; the XB1 DE dump must contain a decrypted ExeFS",
            main.display()
        ));
    };
    if !profile.matches_build_id(&build_id) {
        return Err(format!(
            "{} has main Build ID {build_id}; that is not an XB1 DE build (expected {}). This dump belongs to another title.",
            main.display(),
            profile.main_build_id()
        ));
    }
    Ok(())
}

fn validate_xb1_romfs(romfs: &Path) -> Result<(), String> {
    if !romfs_has_content(romfs) {
        return Err(format!(
            "{} is missing or empty; the XB1 DE program index 0 RomFS is required",
            romfs.display()
        ));
    }
    Ok(())
}

fn resolve_xb1_sources(
    input: &GameInput,
    install_root: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
    match input {
        GameInput::Exefs { exefs, romfs } => pairs.push((exefs.clone(), romfs.clone())),
        GameInput::Dump(root) => pairs.extend(candidate_pairs(root)),
        GameInput::Nup(path) => {
            return Err(format!(
                "{} is a .nup archive; extract it with the launcher's .nup import first (XB1 DE Setup reads the extracted nup_dump/exefs and nup_dump/romfs, never the archive)",
                path.display()
            ))
        }
    }
    pairs.extend(candidate_pairs(install_root));
    let mut looked = Vec::new();
    for (exefs, romfs) in pairs {
        looked.push(exefs.display().to_string());
        if exefs.join("main").is_file() {
            return Ok((exefs, romfs));
        }
    }
    Err(format!(
        "no XB1 DE ExeFS main module was found; looked for exefs/main in {}",
        looked.join(", ")
    ))
}

fn xb1_ingest_sources(
    install_root: &Path,
    input: &GameInput,
) -> Result<(PathBuf, PathBuf), String> {
    resolve_xb1_sources(input, install_root)
}

fn candidate_pairs(base: &Path) -> Vec<(PathBuf, PathBuf)> {
    [
        base.join("exefs"),
        base.join("nup_dump").join("exefs"),
        base.join("dump").join("exefs"),
        base.join("base").join("exefs"),
    ]
    .into_iter()
    .map(|exefs| {
        let romfs = exefs
            .parent()
            .map(|parent| parent.join("romfs"))
            .unwrap_or_else(|| base.join("romfs"));
        (exefs, romfs)
    })
    .collect()
}

fn exefs_has_main(dir: &Path) -> bool {
    dir.join("main").is_file()
}

fn romfs_has_content(dir: &Path) -> bool {
    dir.is_dir()
        && fs::read_dir(dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------
// Native build, lift evidence and boot plan
// ---------------------------------------------------------------------------------------------

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::setup::manifest::link_present;
use crate::setup::native_artifacts::{hash_named_files, lift_inputs_hash, LiftInputs, MODULES};
use crate::setup::native_build::{
    elf_identity_named, native_abi, native_link_hash_with_closure, NativeBuildCapability,
    NativeBuildReason, NativeManifestOutcome, NATIVE_CPU_VARIANT,
};
use crate::setup::native_link::{is_elf, AdapterCommand};

/// The native boot executable the XB1 build script writes at the install root.
pub const XB1_EXECUTABLE: &str = "xc1_boot";
/// The launcher-owned native manifest, separate from the shared legacy
/// `build/install-manifest.json`.
pub const XB1_NATIVE_MANIFEST_REL: &str = "build/native/install-manifest.json";
/// The shared shader cache directory every native target uses.
pub const XB1_SHADER_CACHE_REL: &str = "shader_cache/spirv";
/// The runtime language slot required by the UNBURGER Switch 2 translation.
pub const XB1_REQUIRED_LANGUAGE: &str = "Japanese";
/// Relative path of the XB1 native build driver inside the launcher source tree.
pub const XB1_NATIVE_BUILD_SCRIPT_REL: &str =
    "runtime-native/targets/xc1de/native/build_native_boot.sh";
/// The per-module lift record the XB1 lift driver writes.
pub const XB1_LIFT_RECORDS_REL: &str = "work/native/logs/lift-records.json";
/// The staging ExeFS the lift and link steps read.
pub const XB1_PATCHED_EXEFS_REL: &str = "build/exefs-patched";

/// The XB1 install tree. Every path is derived from the install root, so an XB1 install can live
/// beside an XB2 or XB3 install without sharing `dump/`, `mods/`, config or artifacts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1Paths {
    pub root: PathBuf,
    pub exefs: PathBuf,
    pub romfs: PathBuf,
    pub dump_dlc: PathBuf,
    pub mods: PathBuf,
    pub ini: PathBuf,
    pub patched_exefs: PathBuf,
    pub lift: PathBuf,
    pub native_manifest: PathBuf,
    pub boot: PathBuf,
    pub shader_cache: PathBuf,
    pub save: PathBuf,
    pub work: PathBuf,
    pub logs: PathBuf,
    pub missing_shaders: PathBuf,
}

impl Xb1Paths {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        let work = root.join("work").join("native");
        Self {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            dump_dlc: root.join("dump").join("dlc"),
            mods: root.join("mods"),
            ini: root.join("nxrt.ini"),
            patched_exefs: root.join(XB1_PATCHED_EXEFS_REL),
            lift: root.join("build").join("lift"),
            native_manifest: root.join(XB1_NATIVE_MANIFEST_REL),
            boot: root.join(XB1_EXECUTABLE),
            shader_cache: root.join(XB1_SHADER_CACHE_REL),
            save: root.join("save"),
            logs: work.join("logs"),
            work: work.clone(),
            missing_shaders: work.join("missing"),
            root,
        }
    }

    /// The RomFS root the runtime receives in `NXRT_FS_ROMFS`. The import links
    /// `<install>/romfs` at the program index-0 dump; a promoted install keeps it at the root.
    pub fn romfs_source(&self) -> PathBuf {
        if fs::read_dir(&self.romfs)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
        {
            self.romfs.clone()
        } else {
            let candidate = self.root.join("nup_dump").join("romfs");
            if candidate.is_dir() {
                candidate
            } else {
                self.romfs.clone()
            }
        }
    }

    /// The add-on root `NXRT_AOC_DIR` points at, when the install has one.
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
        let resolved = fs::canonicalize(&self.romfs).ok()?;
        let title = resolved.parent()?;
        let dlc = title.parent()?;
        if dlc.file_name().and_then(|name| name.to_str()) == Some("dlc") {
            return Some(dlc.to_path_buf());
        }
        None
    }
}

/// Presentation mode for the boot plan. Every variant is native; none implies Proton.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Xb1Gfx {
    Window,
    Headless,
}

impl Xb1Gfx {
    pub const fn as_str(self) -> &'static str {
        match self {
            Xb1Gfx::Window => "window",
            Xb1Gfx::Headless => "headless",
        }
    }
}

/// A resolved native invocation. `program` is a path, never a shell string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1BootPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub notes: Vec<String>,
    /// Missing prerequisites; empty means ready.
    pub missing: Vec<String>,
}

impl Xb1BootPlan {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }
}

/// The environment every XB1 runtime process receives. Paths, the Japanese language slot and the
/// player's own RomFS/add-on root; no Proton/UMU/Wine variable.
fn xb1_runtime_env(paths: &Xb1Paths, log: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
    if paths.ini.is_file() {
        env.insert("NXRT_INI".into(), paths.ini.to_string_lossy().into_owned());
    }
    env.insert(
        "NXRT_SYSTEM_LANGUAGE".into(),
        XB1_REQUIRED_LANGUAGE.to_string(),
    );
    // The runtime default flips the front face for the upper-left window origin. XB1's one-sided
    // terrain and character G-buffer geometry are authored for the no-flip convention, so Play and
    // the headless shader prefill both pin the value the XC2 and XB3 plans use.
    env.insert("NXRT_NVN_FRONT_FACE_MODE".into(), "2".into());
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
    crate::setup::host_env::HostEnvironment::apply_runtime_env(&mut env);
    env
}

/// Build the native `xc1_boot` invocation. Planner only: no process is started and nothing is
/// written.
pub fn boot_plan(install_root: &Path, gfx: Xb1Gfx, session_stamp: u64) -> Xb1BootPlan {
    let paths = Xb1Paths::new(install_root);
    let log = paths.logs.join(format!("play-{session_stamp}.log"));

    let mut missing = Vec::new();
    for module in MODULES {
        if !paths.patched_exefs.join(module).is_file() {
            missing.push(format!(
                "{XB1_PATCHED_EXEFS_REL}/{module} is missing (run the lift step)"
            ));
        }
    }
    if !paths.boot.is_file() || !is_elf(&paths.boot) {
        missing.push(format!(
            "{XB1_EXECUTABLE} is not a native ELF (run the native link)"
        ));
    }
    if !link_present(&paths.native_manifest) {
        missing.push(format!(
            "{XB1_NATIVE_MANIFEST_REL} has no completed `link` entry (run the native link)"
        ));
    }

    let mut env = xb1_runtime_env(&paths, &log);
    env.insert(
        "NXRT_NVN_DUMP_MISSING".into(),
        paths.missing_shaders.to_string_lossy().into_owned(),
    );

    let args = vec![
        "--exefs".to_string(),
        paths.patched_exefs.to_string_lossy().into_owned(),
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
    ];
    if paths.aoc_dir().is_none() {
        notes.push("No add-on directory found; NXRT_AOC_DIR is unset".into());
    }

    Xb1BootPlan {
        program: paths.boot,
        args,
        cwd: paths.root,
        env,
        notes,
        missing,
    }
}

/// The bounded headless discovery or pipeline-preparation invocation. It is the same boot as Play
/// with the environment the shader step needs. `pipeline` adds `--prepare-shaders`; the pass reads
/// the shader cache and the recorded `pipeline_keys.bin`, so it does not enter the guest.
pub fn xb1_native_run_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    discovery: bool,
    pipeline: bool,
) -> AdapterCommand {
    let paths = Xb1Paths::new(install_root);
    let mut env = xb1_runtime_env(&paths, log);
    if discovery {
        env.insert(
            "NXRT_NVN_DUMP_MISSING".into(),
            paths.missing_shaders.to_string_lossy().into_owned(),
        );
        env.insert("NXRT_NVN_DS_DEBUG".into(), "1".into());
        env.insert("NXRT_AUDIO_SINK".into(), "paced".into());
    }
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
        cwd: paths.root,
        env: env.into_iter().collect(),
    }
}

/// The XB1 offline pipeline preparation. `force` rebuilds instead of asking the runtime's marker,
/// which cannot see that a persisted cache the marker claims has since disappeared.
pub fn xb1_prepare_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    force: bool,
) -> AdapterCommand {
    let mut command = xb1_native_run_command(install_root, executable, log, false, true);
    if force {
        command.args.push("--force-prepare".into());
    }
    command
}

/// Resolve the XB1 native build script from an explicit path, the repository root, the current
/// working directory or the source closure a packaged launcher carries beside its executable.
pub fn resolve_xb1_build_script(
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
            roots.extend(crate::setup::native_build::packaged_runtime_roots(parent));
            roots.push(parent.to_path_buf());
        }
    }
    for root in roots {
        for ancestor in root.ancestors() {
            let candidate = ancestor.join(XB1_NATIVE_BUILD_SCRIPT_REL);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Locate the XB1 lift sites directory. The build script stages `<install>/app/xc1/sites`; an
/// older layout may use `app/sites`. Only a directory that holds `sites-main.txt` is accepted, so
/// a wrong guess cannot silently hash an empty site list.
pub fn xb1_sites_dir(install_root: &Path) -> Option<PathBuf> {
    let app = install_root.join("app");
    [
        app.join("xc1").join("sites"),
        app.join("sites"),
        app.join("xc1de").join("sites"),
    ]
    .into_iter()
    .find(|candidate| candidate.join("sites-main.txt").is_file())
}

/// Recompute the lift entry from the exact patched ExeFS, the XB1 sites and the installed lifter.
pub fn xb1_native_lift(install_root: &Path) -> Result<LiftInputs, String> {
    let payload = install_root.join("app");
    let exefs = install_root.join(XB1_PATCHED_EXEFS_REL);
    if !MODULES.iter().all(|module| exefs.join(module).is_file()) {
        return Err(format!(
            "{} is incomplete; run the lift step first",
            exefs.display()
        ));
    }
    let sites = xb1_sites_dir(install_root).ok_or_else(|| {
        format!(
            "no XB1 lift sites under {}/xc1/sites, {}/sites or {}/xc1de/sites (sites-main.txt is required)",
            payload.display(),
            payload.display(),
            payload.display()
        )
    })?;
    Ok(lift_inputs_hash(&payload, &exefs, &sites))
}

/// Read the per-module lift record the XB1 lift driver wrote.
pub fn xb1_lift_record(install_root: &Path) -> Option<Value> {
    let path = install_root.join(XB1_LIFT_RECORDS_REL);
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Recompute the lift and prove every module matches the recorded per-module input.
///
/// The recorded `lifter` value uses the Python driver's own package fingerprint, which is not the
/// Rust `lift_inputs_hash` tool formula. The authoritative comparison is the per-module `input`,
/// which both sides compute from the same module fingerprint and sites hash.
pub fn xb1_verified_lift(install_root: &Path) -> Result<LiftInputs, String> {
    let records = xb1_lift_record(install_root).ok_or_else(|| {
        format!(
            "{} is missing or unreadable; the XB1 lift driver did not record its inputs",
            install_root.join(XB1_LIFT_RECORDS_REL).display()
        )
    })?;
    let recorded = records
        .get("modules")
        .and_then(Value::as_object)
        .filter(|modules| !modules.is_empty())
        .ok_or_else(|| "the XB1 lift record has no per-module inputs".to_string())?;
    let current = xb1_native_lift(install_root)?;
    for module in MODULES {
        let wanted = current.modules.get(module).map(String::as_str);
        let found = recorded
            .get(module)
            .and_then(|entry| entry.get("input"))
            .and_then(Value::as_str);
        if wanted != found {
            return Err(format!(
                "Native lift verification failed for {module}: recorded lift input does not match current patched ExeFS or sites. Native link cannot be verified or reused; run the lift step again. Recorded: {}; current: {}",
                found.unwrap_or("<missing>"),
                wanted.unwrap_or("<missing>")
            ));
        }
    }
    Ok(current)
}

/// True when every module's lifted C++ is present.
pub fn xb1_lift_complete(install_root: &Path) -> bool {
    let lift = install_root.join("build").join("lift");
    MODULES.iter().all(|module| {
        lift.join(module)
            .join(format!("module_{module}.cpp"))
            .is_file()
    })
}

/// True when the recorded XB1 lift still describes the current patched ExeFS, sites and lifter.
pub fn xb1_lift_current(install_root: &Path) -> bool {
    xb1_lift_complete(install_root) && xb1_verified_lift(install_root).is_ok()
}

/// True when the staging ExeFS holds every module and the patch state the link consumes.
pub fn xb1_patched_exefs_complete(install_root: &Path) -> bool {
    let exefs = install_root.join(XB1_PATCHED_EXEFS_REL);
    MODULES.iter().all(|module| exefs.join(module).is_file())
        && exefs.join("m3_state.json").is_file()
}

/// True when any ExeFS patch (IPS or pchtxt) is staged under `mods/`.
pub fn xb1_patch_present(mods: &Path) -> bool {
    fn walk(dir: &Path, depth: u32) -> bool {
        if depth > 6 {
            return false;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if walk(&path, depth + 1) {
                    return true;
                }
                continue;
            }
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            if extension.eq_ignore_ascii_case("ips") || extension.eq_ignore_ascii_case("pchtxt") {
                return true;
            }
        }
        false
    }
    walk(mods, 0)
}

/// The command that applies the staged IPS (and any other enabled ExeFS patch) to the staging
/// copy. `None` means the payload carries no `tools/mods/exefs_patch.py`.
pub fn xb1_staging_command(
    python: &Path,
    payload_root: &Path,
    install_root: &Path,
) -> Option<AdapterCommand> {
    let script = payload_root
        .join("tools")
        .join("mods")
        .join("exefs_patch.py");
    if !script.is_file() {
        return None;
    }
    let paths = Xb1Paths::new(install_root);
    let app_id = format!(
        "{:016X}",
        crate::game::GameKind::Xc1.profile().program_title_id
    );
    let mut args = vec![
        "-u".to_string(),
        script.to_string_lossy().into_owned(),
        "--exefs".to_string(),
        paths.exefs.to_string_lossy().into_owned(),
        "--mods".to_string(),
        paths.mods.to_string_lossy().into_owned(),
        "--out".to_string(),
        paths.patched_exefs.to_string_lossy().into_owned(),
        "--app-id".to_string(),
        app_id,
    ];
    if paths.ini.is_file() {
        args.push("--ini".to_string());
        args.push(paths.ini.to_string_lossy().into_owned());
    }
    Some(AdapterCommand {
        program: python.to_path_buf(),
        args,
        cwd: payload_root.to_path_buf(),
        env: vec![
            (
                "XC2_PYTHON".to_string(),
                python.to_string_lossy().into_owned(),
            ),
            ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
        ],
    })
}

/// Write the vanilla staging copy the link reads when no enabled patch matched. The patcher
/// deletes its output in that case, so this restores one directory shape for the link.
pub fn stage_xb1_vanilla_exefs(install_root: &Path) -> Result<(), String> {
    let paths = Xb1Paths::new(install_root);
    if paths.patched_exefs.exists() {
        fs::remove_dir_all(&paths.patched_exefs).map_err(|error| {
            format!("could not clear {}: {error}", paths.patched_exefs.display())
        })?;
    }
    fs::create_dir_all(&paths.patched_exefs).map_err(|error| {
        format!(
            "could not create {}: {error}",
            paths.patched_exefs.display()
        )
    })?;
    let mut modules = serde_json::Map::new();
    for module in MODULES {
        let source = paths.exefs.join(module);
        if !source.is_file() {
            return Err(format!(
                "the ingested ExeFS has no {module} module at {}",
                source.display()
            ));
        }
        fs::copy(&source, paths.patched_exefs.join(module)).map_err(|error| {
            format!(
                "could not copy {} to {}: {error}",
                source.display(),
                paths.patched_exefs.display()
            )
        })?;
        modules.insert(module.to_string(), Value::String(String::new()));
    }
    let state = json!({
        "active": false,
        "modules": modules,
        "applied": Vec::<Value>::new(),
        "unmatched": Vec::<Value>::new(),
    });
    let mut text = serde_json::to_string_pretty(&state)
        .map_err(|error| format!("could not serialize the vanilla patch state: {error}"))?;
    text.push('\n');
    fs::write(paths.patched_exefs.join("m3_state.json"), text).map_err(|error| {
        format!(
            "could not write {}: {error}",
            paths.patched_exefs.join("m3_state.json").display()
        )
    })
}

/// Write or complete `nxrt.ini`. An existing file keeps every line the player or the settings
/// page wrote; only the paths the runtime needs are filled in.
pub fn ensure_xb1_nxrt_ini(install_root: &Path) -> Result<Option<PathBuf>, String> {
    let paths = Xb1Paths::new(install_root);
    let previous = fs::read_to_string(&paths.ini).unwrap_or_default();
    let mut ini = crate::config::writer::Ini::parse(&previous);
    ini.set("fs", "exefs", &paths.exefs.to_string_lossy());
    ini.set("fs", "romfs", &paths.romfs_source().to_string_lossy());
    ini.set("fs", "mods", &paths.mods.to_string_lossy());
    if let Some(aoc) = paths.aoc_dir() {
        ini.set("aoc", "dir", &aoc.to_string_lossy());
    }
    ini.set("nvn", "shader_cache", &paths.shader_cache.to_string_lossy());
    ini.set(
        "nvn",
        "bc7_cache",
        &install_root
            .join("shader_cache")
            .join("bc7")
            .to_string_lossy(),
    );
    if previous.trim().is_empty() {
        ini.set("system", "language", XB1_REQUIRED_LANGUAGE);
        ini.set("mods", "order", "UNBURGER");
    }
    let text = ini.to_text();
    if text == previous {
        return Ok(None);
    }
    if let Some(parent) = paths.ini.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let temporary = paths.ini.with_extension("ini.tmp");
    fs::write(&temporary, text)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &paths.ini)
        .map_err(|error| format!("could not replace {}: {error}", paths.ini.display()))?;
    Ok(Some(paths.ini))
}

/// Probe the real prerequisites for the native build: host, script and the patched ExeFS the lift
/// driver reads. The lift runs inside the build script for XB1, so a not-yet-lifted install is
/// valid input.
pub fn probe_xb1_native_build(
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
            "the launcher could not find runtime-native/targets/xc1de/native/build_native_boot.sh; the native ELF target needs the launcher source tree",
        );
    };
    if !script.is_file() {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingScript,
            format!("native build script {} does not exist", script.display()),
        );
    }
    let exefs = install_root.join(XB1_PATCHED_EXEFS_REL);
    if MODULES.iter().any(|module| !exefs.join(module).is_file()) {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingPatchedExefs,
            "build/exefs-patched is missing one or more modules; the native build reads that staging copy read-only",
        );
    }
    NativeBuildCapability::available(script.to_path_buf())
}

/// The explicit XB1 build command. `XC1_INSTALL` is the install root and `XC1_PYTHON` names the
/// resolved launcher interpreter; the script derives its runtime/upstream paths from its own
/// location.
pub fn xb1_native_build_command(
    script: &Path,
    install_root: &Path,
    python: &Path,
    jobs: u32,
) -> AdapterCommand {
    let mut env = vec![
        (
            "XC1_INSTALL".to_string(),
            install_root.to_string_lossy().into_owned(),
        ),
        // The lifter imports the target's `config.py`; a bytecode cache would appear in the
        // source tree, which is a generated artifact.
        ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
    ];
    super::native_build::append_native_python_env(&mut env, "XC1_PYTHON", python);
    super::native_build::append_native_job_env(&mut env, jobs);
    if let Some(pair) = crate::setup::native_runtime::runtime_build_env() {
        env.push(pair);
    }
    env.extend(crate::setup::host_env::HostEnvironment::build_env_pairs());
    AdapterCommand {
        program: PathBuf::from("bash"),
        args: vec![script.to_string_lossy().into_owned()],
        cwd: install_root.to_path_buf(),
        env,
    }
}

/// The XB1 stub hash. A monolithic ELF has no DLL border, so the stable hand-off identity is the
/// boot body and the game identity/adapter it compiles in.
pub fn xb1_stub_hash(runtime_native: &Path) -> String {
    let games = runtime_native.join("games").join("xc1de");
    let target = runtime_native.join("targets").join("xc1de").join("native");
    let mut pairs = vec![
        (
            "target/xc1_boot.cpp".to_string(),
            target.join("xc1_boot.cpp"),
        ),
        (
            "games/xc1de/xc1de_data.cpp".to_string(),
            games.join("xc1de_data.cpp"),
        ),
        (
            "games/xc1de/xc1de_core.cpp".to_string(),
            games.join("xc1de_core.cpp"),
        ),
        (
            "games/xc1de/xc1de_game.h".to_string(),
            games.join("xc1de_game.h"),
        ),
        (
            "games/xc1de/xc1de_play_defaults.h".to_string(),
            games.join("xc1de_play_defaults.h"),
        ),
    ];
    hash_named_files(&mut pairs)
}

/// The shared runtime archives the XB1 build script links into `xc1_boot`.
pub const XB1_RUNTIME_ARCHIVES: [&str; 8] = [
    "libnxrt_gfx.a",
    "libnxrt.a",
    "libnxrt_imgui.a",
    "libnxrt_volk.a",
    "libnxrt_tiling.a",
    "libnxrt_astc2bc7.a",
    "libnxrt_zstd.a",
    "_deps/sdl3-build/libSDL3.a",
];

/// The upstream translation units the XB1 build script compiles into the boot.
pub const XB1_BOOT_UPSTREAM_SOURCES: [&str; 2] = ["x2_opus301.cpp", "x2_audio301.cpp"];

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

/// The directory the shared runtime archives are linked from.
pub fn xb1_runtime_build_dir(_runtime_native: &Path) -> Option<PathBuf> {
    crate::setup::native_runtime::runtime_build_dir()
}

/// Everything that decides the `xc1_boot` ELF apart from the lift.
pub fn xb1_native_closure_hash(runtime_native: &Path, upstream: &Path) -> String {
    xb1_native_closure_hash_in(
        runtime_native,
        upstream,
        xb1_runtime_build_dir(runtime_native).as_deref(),
    )
}

pub fn xb1_native_closure_hash_in(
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
        &runtime_native.join("games").join("xc1de"),
        "games/xc1de",
        &["tests"],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("targets").join("xc1de").join("native"),
        "target",
        &["__pycache__"],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("targets").join("shared"),
        "target/shared",
        &[],
        &mut pairs,
    );
    for name in XB1_BOOT_UPSTREAM_SOURCES {
        pairs.push((
            format!("upstream/src/{name}"),
            upstream.join("src").join(name),
        ));
    }
    if let Some(build) = runtime_build {
        for name in XB1_RUNTIME_ARCHIVES {
            pairs.push((format!("runtime/{name}"), build.join(name)));
        }
        if let Some(archive) = crate::upscaler::ngx_link_archive(Some(build)) {
            pairs.push(("runtime/ngx/libnvsdk_ngx.a".to_string(), archive));
        }
    }
    hash_named_files(&mut pairs)
}

/// The link identity the XB1 reuse gate is computed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xb1LinkIdentity {
    pub stub: String,
    pub closure: String,
    pub compiler: String,
}

impl Xb1LinkIdentity {
    pub fn compute(runtime_native: &Path, upstream: &Path) -> Self {
        Self::compute_in(
            runtime_native,
            upstream,
            xb1_runtime_build_dir(runtime_native).as_deref(),
        )
    }

    pub fn compute_in(
        runtime_native: &Path,
        upstream: &Path,
        runtime_build: Option<&Path>,
    ) -> Self {
        let compiler = crate::setup::native_build::native_compiler_identity_from_env();
        Self {
            stub: xb1_stub_hash(runtime_native),
            closure: xb1_native_closure_hash_in(runtime_native, upstream, runtime_build),
            compiler: compiler
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }
}

/// Write `<install>/build/native/install-manifest.json` and the launcher-owned lift record after
/// proving the lift matches the lift driver's per-module inputs and the artifact is an ELF.
pub fn write_xb1_native_manifest(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
) -> Result<NativeManifestOutcome, String> {
    write_xb1_native_manifest_in(
        install_root,
        runtime_native,
        upstream,
        xb1_runtime_build_dir(runtime_native).as_deref(),
    )
}

pub fn write_xb1_native_manifest_in(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
    runtime_build: Option<&Path>,
) -> Result<NativeManifestOutcome, String> {
    let lift = xb1_verified_lift(install_root)?;
    let computed = serde_json::to_value(&lift).expect("lift serializes");

    // The build script writes only the per-module lift records. Record the same `{tool, modules}`
    // entry the other native targets keep in `build/lift-state.json`, so a reader that looks for
    // the shared evidence finds one shape on every title.
    let state_path = install_root.join("build").join("lift-state.json");
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut state_text = serde_json::to_string_pretty(&computed)
        .map_err(|error| format!("could not serialize the XB1 lift state: {error}"))?;
    state_text.push('\n');
    fs::write(&state_path, state_text)
        .map_err(|error| format!("could not write {}: {error}", state_path.display()))?;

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
    let identity = Xb1LinkIdentity::compute_in(runtime_native, upstream, runtime_build);
    let stub = identity.stub.clone();
    let compiler = crate::setup::native_build::native_compiler_identity_from_env();
    let compiler_identity = compiler
        .get("identity")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let link = native_link_hash_with_closure(&abi, &stub, &identity.closure, &lift, &compiler);

    let exe = install_root.join(XB1_EXECUTABLE);
    let artifact = elf_identity_named(&exe, XB1_EXECUTABLE)?;
    let build_id = artifact
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let artifact_size = artifact
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();

    let manifest = install_root.join(XB1_NATIVE_MANIFEST_REL);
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
                            "runtime closure changed after the build script's link (recorded {recorded}, current runtime is {}); rerun Setup so the executable is linked against the current archives.",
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
                            "compiler identity changed after the build script's link (recorded {recorded}, current is {compiler_identity}); rerun Setup so the executable is linked with the current compiler."
                        ));
                    }
                }
            }
        }
    }
    let mut document = json!({
        "version": 1_u64,
        "target": "xc1de",
        "lift": computed,
        "link": link,
        "abi": abi,
        "cpu": NATIVE_CPU_VARIANT,
        "stub": stub,
        "closure": identity.closure,
        "artifact": artifact,
        "lift_reused_from": format!("{XB1_LIFT_RECORDS_REL} (per-module inputs verified)"),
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

/// Readiness predicate: the ELF, a non-empty native manifest `link` and an `artifact` block that
/// names the executable on disk.
pub fn xb1_native_ready(install_root: &Path) -> bool {
    let exe = install_root.join(XB1_EXECUTABLE);
    exe.is_file()
        && is_elf(&exe)
        && link_present(&install_root.join(XB1_NATIVE_MANIFEST_REL))
        && crate::setup::native_build::manifest_artifact_matches(
            install_root,
            XB1_EXECUTABLE,
            XB1_NATIVE_MANIFEST_REL,
        )
}

fn xb1_manifest_field(install_root: &Path, key: &str) -> Option<Value> {
    let bytes = fs::read(install_root.join(XB1_NATIVE_MANIFEST_REL)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get(key).cloned()
}

/// True when the native manifest's recorded lift still matches the current patched ExeFS, sites
/// and installed lifter.
pub fn xb1_native_link_inputs_current(install_root: &Path) -> bool {
    let Some(recorded) = xb1_manifest_field(install_root, "lift") else {
        return false;
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded) else {
        return false;
    };
    match xb1_native_lift(install_root) {
        Ok(current) => recorded == current,
        Err(_) => false,
    }
}

pub fn xb1_native_stub_current(install_root: &Path, current_stub: &str) -> bool {
    xb1_manifest_field(install_root, "stub")
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|recorded| recorded == current_stub)
}

pub fn xb1_native_closure_current(install_root: &Path, current_closure: &str) -> bool {
    xb1_manifest_field(install_root, "closure")
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|recorded| recorded == current_closure)
}

/// The complete XB1 native link-reuse predicate.
pub fn xb1_native_link_reusable(install_root: &Path, current_stub: Option<&str>) -> bool {
    if !(xb1_native_ready(install_root)
        && xb1_native_link_inputs_current(install_root)
        && xb1_lift_current(install_root))
    {
        return false;
    }
    current_stub.is_none_or(|stub| xb1_native_stub_current(install_root, stub))
}

pub fn xb1_native_link_reusable_with(
    install_root: &Path,
    current: &crate::setup::native_build::LinkIdentityState<Xb1LinkIdentity>,
) -> bool {
    match current {
        crate::setup::native_build::LinkIdentityState::Current(identity) => {
            xb1_native_link_reusable(install_root, Some(&identity.stub))
                && xb1_native_closure_current(install_root, &identity.closure)
                && crate::setup::native_build::native_compiler_current(
                    install_root,
                    &identity.compiler,
                )
        }
        crate::setup::native_build::LinkIdentityState::Unavailable(_) => {
            let compiler = crate::setup::native_build::native_compiler_identity_from_env();
            let current = compiler
                .get("identity")
                .and_then(Value::as_str)
                .unwrap_or_default();
            xb1_native_link_reusable(install_root, None)
                && crate::setup::native_build::native_compiler_current(install_root, current)
        }
        crate::setup::native_build::LinkIdentityState::Invalid(_) => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const BUILD_ID: &str = "bb7b2f62784f5faa1282aa5f5c61ef168763dcd7";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-xb1-ingest-{}-{tag}-{}",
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
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fake_main(build_id: &str) -> Vec<u8> {
        let mut header = vec![0_u8; 0x60];
        header[..4].copy_from_slice(b"NSO0");
        let raw: Vec<u8> = (0..20)
            .map(|index| u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap())
            .collect();
        header[0x40..0x54].copy_from_slice(&raw);
        header
    }

    fn write_dump(root: &Path, build_id: &str) {
        let exefs = root.join("exefs");
        let romfs = root.join("romfs");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(romfs.join("map")).unwrap();
        for module in GameKind::Xc1.profile().modules {
            let bytes = if *module == "main" {
                fake_main(build_id)
            } else {
                b"NSO0".to_vec()
            };
            fs::write(exefs.join(module), bytes).unwrap();
        }
        fs::write(romfs.join("map").join("ma01a.wilay"), b"map").unwrap();
    }

    /// The smallest install `boot_plan` accepts: the patched modules, an ELF boot and a manifest
    /// with a completed `link` entry.
    fn ready_boot_install(root: &Path) -> Xb1Paths {
        let paths = Xb1Paths::new(root);
        fs::create_dir_all(&paths.patched_exefs).unwrap();
        for module in MODULES {
            fs::write(paths.patched_exefs.join(module), b"patched").unwrap();
        }
        fs::write(&paths.boot, b"\x7fELF\x02\x01\x01\x00native").unwrap();
        fs::create_dir_all(paths.native_manifest.parent().unwrap()).unwrap();
        fs::write(
            &paths.native_manifest,
            br#"{"version":1,"link":"0123456789abcdef"}"#,
        )
        .unwrap();
        paths
    }

    #[test]
    fn ingest_links_the_nup_dump_at_the_install_root() {
        let temp = TempDir::new("links");
        let install = temp.0.join("install");
        let dump = install.join("nup_dump");
        write_dump(&dump, BUILD_ID);

        let report = xb1_ingest(&install, &GameInput::Dump(dump.clone())).expect("ingest");
        assert_eq!(report.exefs_source, dump.join("exefs"));
        assert_eq!(report.romfs_source, dump.join("romfs"));
        assert_eq!(report.created, vec!["exefs", "romfs"]);
        assert!(install.join("exefs").join("main").is_file());
        assert!(install
            .join("romfs")
            .join("map")
            .join("ma01a.wilay")
            .is_file());
        assert!(xb1_ingest_complete(&install));

        // A second run reuses the links instead of failing on the existing ones.
        let again = xb1_ingest(&install, &GameInput::Dump(dump)).expect("reuse");
        assert!(again.created.is_empty());
    }

    #[test]
    fn ingest_recovers_empty_link_directories_and_refuses_foreign_content() {
        let temp = TempDir::new("links-recover");
        let install = temp.0.join("install");
        let dump = install.join("nup_dump");
        write_dump(&dump, BUILD_ID);
        fs::create_dir_all(install.join("exefs")).unwrap();
        fs::create_dir_all(install.join("romfs")).unwrap();
        let report = xb1_ingest(&install, &GameInput::Dump(dump.clone())).expect("ingest");
        assert_eq!(report.created, vec!["exefs", "romfs"]);
        assert!(xb1_ingest_complete(&install));

        let other = TempDir::new("links-foreign");
        let install = other.0.join("install");
        write_dump(&other.0.join("nup_dump"), BUILD_ID);
        fs::create_dir_all(install.join("exefs")).unwrap();
        fs::write(install.join("exefs").join("foreign"), b"keep").unwrap();
        let error = xb1_ingest(&install, &GameInput::Dump(other.0.join("nup_dump")))
            .expect_err("foreign directory");
        assert!(
            error.contains("does not contain the expected XB1 DE data"),
            "{error}"
        );
        assert_eq!(
            fs::read(install.join("exefs").join("foreign")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn a_dump_for_another_title_is_refused() {
        let temp = TempDir::new("wrong-id");
        let install = temp.0.join("install");
        let dump = temp.0.join("dump");
        // A Build ID that is not the XB1 DE one must never be accepted as an XB1 dump.
        write_dump(&dump, "d93b70bcb9347c11c815f29b6f18bda0c4acbef1");
        let error = xb1_ingest(&install, &GameInput::Dump(dump)).expect_err("wrong game");
        assert!(error.contains("not an XB1 DE build"), "{error}");
        assert!(!install.join("exefs").exists());
    }

    #[test]
    fn an_incomplete_module_set_is_refused() {
        let temp = TempDir::new("modules");
        let install = temp.0.join("install");
        let dump = temp.0.join("dump");
        write_dump(&dump, BUILD_ID);
        fs::remove_file(dump.join("exefs").join("sdk")).unwrap();
        let error = xb1_ingest(&install, &GameInput::Dump(dump)).expect_err("missing module");
        assert!(error.contains("ExeFS is incomplete"), "{error}");
    }

    #[test]
    fn stub_hash_binds_the_game_identity_and_the_play_defaults() {
        let temp = TempDir::new("stub");
        let runtime_native = temp.0.join("runtime-native");
        let target = runtime_native
            .join("targets")
            .join("xc1de")
            .join("native")
            .join("xc1_boot.cpp");
        let games = runtime_native.join("games").join("xc1de");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::create_dir_all(&games).unwrap();
        for (name, bytes) in [
            ("xc1_boot.cpp", b"// boot\n".as_slice()),
            ("xc1de_data.cpp", b"// data\n".as_slice()),
            ("xc1de_core.cpp", b"// core\n".as_slice()),
            ("xc1de_game.h", b"// header\n".as_slice()),
            ("xc1de_play_defaults.h", b"// defaults rev 4\n".as_slice()),
        ] {
            let path = if name == "xc1_boot.cpp" {
                target.clone()
            } else {
                games.join(name)
            };
            fs::write(path, bytes).unwrap();
        }

        let base = xb1_stub_hash(&runtime_native);
        assert_eq!(base.len(), 64);
        assert_eq!(base, xb1_stub_hash(&runtime_native));

        // A table-only play-defaults revision must force a relink even though the lift is unchanged.
        fs::write(games.join("xc1de_play_defaults.h"), b"// defaults rev 5\n").unwrap();
        let changed = xb1_stub_hash(&runtime_native);
        assert_ne!(base, changed);
        fs::write(games.join("xc1de_play_defaults.h"), b"// defaults rev 4\n").unwrap();
        assert_eq!(base, xb1_stub_hash(&runtime_native));
    }

    /// XB1's one-sided terrain and character G-buffer geometry are back-face culled by the compiled
    /// `front_face_mode=1` default. Play and the headless shader prefill must both pin the no-flip
    /// value, and the same environment function feeds them.
    #[test]
    fn boot_plan_pins_the_no_flip_front_face_mode() {
        let temp = TempDir::new("front-face");
        let paths = ready_boot_install(&temp.0);
        for gfx in [Xb1Gfx::Window, Xb1Gfx::Headless] {
            let plan = boot_plan(&temp.0, gfx, 3);
            assert!(plan.ready(), "{:?}", plan.missing);
            assert_eq!(
                plan.env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
                Some("2"),
                "{} boot lost the no-flip front face",
                gfx.as_str()
            );
        }
        let command = xb1_native_run_command(
            &temp.0,
            &paths.boot,
            &paths.logs.join("discovery.log"),
            true,
            false,
        );
        let env: BTreeMap<_, _> = command.env.iter().cloned().collect();
        assert_eq!(
            env.get("NXRT_NVN_FRONT_FACE_MODE").map(String::as_str),
            Some("2"),
            "the shader prefill lost the no-flip front face"
        );

        // The offline preparation is the same boot with `--prepare-shaders`, still headless and
        // still carrying the title's no-flip front face; it runs the shared preparation pass.
        let prepare =
            xb1_prepare_command(&temp.0, &paths.boot, &paths.logs.join("prepare.log"), true);
        assert!(prepare.args.iter().any(|arg| arg == "--prepare-shaders"));
        assert!(prepare.args.iter().any(|arg| arg == "--force-prepare"));
        assert_eq!(prepare.cwd, temp.0);
        let prepare_env: BTreeMap<_, _> = prepare.env.iter().cloned().collect();
        assert_eq!(
            prepare_env
                .get("NXRT_NVN_FRONT_FACE_MODE")
                .map(String::as_str),
            Some("2"),
            "the offline preparation lost the no-flip front face"
        );
    }
    #[test]
    fn xb1_native_build_command_propagates_the_selected_job_count() {
        let root = TempDir::new("command-jobs");
        let root = &root.0;
        let python = root.join("python-payload/bin/python3");
        let command = xb1_native_build_command(
            Path::new("/repo/runtime-native/targets/xc1de/native/build_native_boot.sh"),
            root,
            &python,
            6,
        );
        assert_eq!(command.program, PathBuf::from("bash"));
        let env: BTreeMap<String, String> = command.env.into_iter().collect();
        assert_eq!(
            env.get("XC1_INSTALL").map(String::as_str),
            Some(root.to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("XC1_PYTHON").map(String::as_str),
            Some(python.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("NXRT_LIFT_JOBS").map(String::as_str), Some("6"));
        assert_eq!(env.get("NXRT_BUILD_JOBS").map(String::as_str), Some("6"));
    }

    #[test]
    fn xb1_native_build_command_exports_the_resolved_python() {
        let root = TempDir::new("command-python");
        let python = root.0.join("python-payload/bin/python3");
        let command = xb1_native_build_command(
            Path::new("/repo/runtime-native/targets/xc1de/native/build_native_boot.sh"),
            &root.0,
            &python,
            4,
        );
        let env: BTreeMap<String, String> = command.env.into_iter().collect();
        assert_eq!(
            env.get("XC1_PYTHON").map(String::as_str),
            Some(python.to_string_lossy().as_ref())
        );
    }

    /// The renderer defaults come from the runtime's title and vendor layer, so a fresh install
    /// must not pin either key. A value the player wrote survives the path rewrite.
    #[test]
    fn nxrt_ini_leaves_renderer_defaults_to_the_runtime() {
        let temp = TempDir::new("ini-renderer-defaults");
        let root = &temp.0;
        ensure_xb1_nxrt_ini(root).unwrap();
        let text = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(!text.contains("mirror_capture"), "{text}");
        assert!(!text.contains("present_ahead"), "{text}");

        fs::write(
            root.join("nxrt.ini"),
            "[nvn]\nmirror_capture = off\npresent_ahead = 0\n",
        )
        .unwrap();
        ensure_xb1_nxrt_ini(root).unwrap();
        let text = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(text.contains("mirror_capture = off"), "{text}");
        assert!(text.contains("present_ahead = 0"), "{text}");
    }
}
