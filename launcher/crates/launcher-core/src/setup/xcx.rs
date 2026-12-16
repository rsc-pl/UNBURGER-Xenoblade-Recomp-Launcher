// SPDX-License-Identifier: GPL-3.0-or-later
//! Xenoblade X Definitive Edition ingest and native target.
//!
//! The Switch 2 `.nup` import writes the program ExeFS and RomFS under `nup_dump/`. Setup must
//! expose that tree at `<install>/exefs` and `<install>/romfs` before any later step reads it.
//! The dump is proven by the profile's four module Build IDs and `romfs/sts.ard`; the install-root
//! view is a read-only directory link, never a copy or a re-extraction.
//!
//! The native `xcx_boot` build script owns the lift, compile and link. This module only plans the
//! boot, recomputes the lift and link evidence the resume gate compares, and writes the
//! launcher-owned native manifest. It never starts a process and never reads game data.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::game::GameKind;
use crate::setup::manifest::link_present;
use crate::setup::native_artifacts::{file_fingerprint, hash_named_files, LiftInputs};
use crate::setup::native_build::{
    elf_identity_named, native_abi, native_link_hash_with_closure, NativeBuildCapability,
    NativeBuildReason, NativeManifestOutcome, NATIVE_CPU_VARIANT,
};
use crate::setup::native_link::{is_elf, AdapterCommand};
use crate::setup::GameInput;

/// The native boot executable the XBX build script writes at the install root.
pub const XCX_EXECUTABLE: &str = "xcx_boot";
/// The launcher-owned native manifest, separate from the Windows `build/install-manifest.json`.
pub const XCX_NATIVE_MANIFEST_REL: &str = "build/native/install-manifest.json";
/// The shared shader cache directory every native target uses.
pub const XCX_SHADER_CACHE_REL: &str = "shader_cache/spirv";
/// The runtime language slot the UNBURGER Switch 2 package expects.
pub const XCX_REQUIRED_LANGUAGE: &str = "Japanese";
/// Relative path of the XBX native build driver inside the launcher source tree.
pub const XCX_NATIVE_BUILD_SCRIPT_REL: &str =
    "runtime-native/targets/xcxns2/native/build_native_boot.sh";
/// The per-module lift record the XBX lift driver writes.
pub const XCX_LIFT_RECORDS_REL: &str = "work/native/logs/lift-records.json";
/// The staging ExeFS the lift and link steps read.
pub const XCX_PATCHED_EXEFS_REL: &str = "build/exefs-patched";
/// The data archive that proves the RomFS half of the dump.
pub const XCX_ROMFS_ARCHIVE: &str = "sts.ard";

fn profile() -> &'static crate::game::GameProfile {
    GameKind::Xcx.profile()
}

fn modules() -> &'static [&'static str] {
    profile().modules
}

// ---------------------------------------------------------------------------------------------
// Ingest
// ---------------------------------------------------------------------------------------------

/// The sources an ingest resolved, and the links this call created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxIngestReport {
    pub exefs_source: PathBuf,
    pub romfs_source: PathBuf,
    /// Link names created by this call (`exefs`, `romfs`); an existing valid view is reused.
    pub created: Vec<&'static str>,
}

/// Prove the profile's ExeFS modules, `main` Build ID and `romfs/sts.ard`, then expose them at
/// `<install>/exefs` and `<install>/romfs` without copying the dump.
pub fn xcx_ingest(install_root: &Path, input: &GameInput) -> Result<XcxIngestReport, String> {
    let (exefs_source, romfs_source) = resolve_xcx_sources(input, install_root)?;
    validate_xcx_exefs(&exefs_source)?;
    validate_xcx_romfs(&romfs_source)?;
    let mut created = Vec::new();
    if ensure_directory_link(install_root, "exefs", &exefs_source, exefs_has_main)? {
        created.push("exefs");
    }
    if ensure_directory_link(install_root, "romfs", &romfs_source, romfs_has_archive)? {
        created.push("romfs");
    }
    // Later steps read the install-root view, so validate that view and not only the source.
    validate_xcx_exefs(&install_root.join("exefs"))?;
    validate_xcx_romfs(&install_root.join("romfs"))?;
    Ok(XcxIngestReport {
        exefs_source,
        romfs_source,
        created,
    })
}

/// True when the install root already exposes a complete and coherent XBX ExeFS and the
/// `sts.ard` RomFS. Presence alone is not enough: a root left by an older import must not skip the
/// program identity check.
pub fn xcx_ingest_complete(install_root: &Path) -> bool {
    let exefs = install_root.join("exefs");
    let romfs = install_root.join("romfs");
    validate_xcx_exefs(&exefs).is_ok() && romfs_has_archive(&romfs)
}

fn validate_xcx_exefs(exefs: &Path) -> Result<(), String> {
    for module in modules() {
        let path = exefs.join(module);
        if !path.is_file() {
            return Err(format!(
                "the XBX ExeFS is incomplete: {} is missing",
                path.display()
            ));
        }
    }
    for module in modules() {
        let path = exefs.join(module);
        let Some(build_id) = crate::setup::doctor::read_nso_build_id(&path) else {
            return Err(format!(
                "{} is not an NSO0 module; the XBX dump must contain a decrypted ExeFS",
                path.display()
            ));
        };
        if !profile().matches_module_build_id(module, &build_id) {
            return Err(format!(
                "{} has {} Build ID {build_id}; that is not the supported XBX program identity (expected {}). The ExeFS mixes executable sets or belongs to another version.",
                path.display(),
                module,
                profile().module_build_id(module).unwrap_or("<unrecorded>")
            ));
        }
    }
    Ok(())
}

fn validate_xcx_romfs(romfs: &Path) -> Result<(), String> {
    if !romfs.join(XCX_ROMFS_ARCHIVE).is_file() {
        return Err(format!(
            "{} is missing {XCX_ROMFS_ARCHIVE}; the XBX RomFS archive is required",
            romfs.display()
        ));
    }
    Ok(())
}

fn resolve_xcx_sources(
    input: &GameInput,
    install_root: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
    match input {
        GameInput::Exefs { exefs, romfs } => pairs.push((exefs.clone(), romfs.clone())),
        GameInput::Dump(root) => pairs.extend(candidate_pairs(root)),
        GameInput::Nup(path) => {
            return Err(format!(
                "{} is a .nup archive; extract it with the launcher's .nup import first (XBX Setup reads the extracted nup_dump/exefs and nup_dump/romfs, never the archive)",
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
        "no XBX ExeFS main module was found; looked for exefs/main in {}",
        looked.join(", ")
    ))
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

fn romfs_has_archive(dir: &Path) -> bool {
    dir.join(XCX_ROMFS_ARCHIVE).is_file()
}

#[cfg(unix)]
fn link_directory(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn link_directory(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(not(any(unix, windows)))]
fn link_directory(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this host has no directory-link primitive",
    ))
}

/// Make `<install>/<name>` a read-only link to `source`. An existing valid link or directory is
/// kept (the player's own layout wins); an empty directory is replaced; anything else is refused
/// instead of being deleted.
fn ensure_directory_link(
    install_root: &Path,
    name: &'static str,
    source: &Path,
    valid: impl Fn(&Path) -> bool,
) -> Result<bool, String> {
    let link = install_root.join(name);
    match fs::symlink_metadata(&link) {
        Ok(meta) => {
            if valid(&link) {
                return Ok(false);
            }
            if meta.is_dir() && !meta.file_type().is_symlink() {
                let empty = fs::read_dir(&link)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if empty {
                    fs::remove_dir(&link)
                        .map_err(|error| format!("could not remove {}: {error}", link.display()))?;
                } else {
                    return Err(format!(
                        "{} already exists but does not contain the expected XBX data; move it aside and run Setup again",
                        link.display()
                    ));
                }
            } else {
                return Err(format!(
                    "{} already exists but is not a usable XBX {name} link; move it aside and run Setup again",
                    link.display()
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect {}: {error}", link.display())),
    }
    fs::create_dir_all(install_root)
        .map_err(|error| format!("could not create {}: {error}", install_root.display()))?;
    link_directory(source, &link).map_err(|error| {
        format!(
            "could not link {} -> {}: {error}",
            link.display(),
            source.display()
        )
    })?;
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Install tree, boot plan and native evidence
// ---------------------------------------------------------------------------------------------

/// The XBX install tree. Every path is derived from the install root, so an XBX install can live
/// beside another title's install without sharing `dump/`, `mods/`, config or artifacts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxPaths {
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

impl XcxPaths {
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        let root: PathBuf = install_root.into();
        let work = root.join("work").join("native");
        Self {
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            dump_dlc: root.join("dump").join("dlc"),
            mods: root.join("mods"),
            ini: root.join("nxrt.ini"),
            patched_exefs: root.join(XCX_PATCHED_EXEFS_REL),
            lift: root.join("build").join("lift"),
            native_manifest: root.join(XCX_NATIVE_MANIFEST_REL),
            boot: root.join(XCX_EXECUTABLE),
            shader_cache: root.join(XCX_SHADER_CACHE_REL),
            save: root.join("save"),
            logs: work.join("logs"),
            work: work.clone(),
            missing_shaders: work.join("missing"),
            root,
        }
    }

    /// The RomFS root the runtime receives in `NXRT_FS_ROMFS`.
    pub fn romfs_source(&self) -> PathBuf {
        if romfs_has_archive(&self.romfs) {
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

    /// The add-on root `NXRT_AOC_DIR` points at, when the install has one. XBX does not require
    /// an add-on for Setup; a player-provided one is exposed rather than invented.
    pub fn aoc_dir(&self) -> Option<PathBuf> {
        [
            self.dump_dlc.clone(),
            self.root.join("nup_dump").join("dlc"),
            self.root.join("game").join("dlc-301"),
        ]
        .into_iter()
        .find(|candidate| candidate.is_dir())
    }
}

/// Presentation mode for the boot plan. Every variant is native; none implies Proton.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XcxGfx {
    Window,
    Headless,
}

impl XcxGfx {
    pub const fn as_str(self) -> &'static str {
        match self {
            XcxGfx::Window => "window",
            XcxGfx::Headless => "headless",
        }
    }
}

/// A resolved native invocation. `program` is a path, never a shell string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxBootPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub notes: Vec<String>,
    /// Missing prerequisites; empty means ready.
    pub missing: Vec<String>,
}

impl XcxBootPlan {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }
}

/// The environment every XBX runtime process receives. Paths, the Japanese language slot and the
/// player's own RomFS/add-on root; no Proton/UMU/Wine variable. It deliberately does not pin a
/// front-face mode or presentation cadence: those are the runtime defaults the title's own
/// settings own.
fn xcx_runtime_env(paths: &XcxPaths, log: &Path) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
    if paths.ini.is_file() {
        env.insert("NXRT_INI".into(), paths.ini.to_string_lossy().into_owned());
    }
    env.insert(
        "NXRT_SYSTEM_LANGUAGE".into(),
        XCX_REQUIRED_LANGUAGE.to_string(),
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
    crate::setup::host_env::HostEnvironment::apply_runtime_env(&mut env);
    env
}

/// Build the native `xcx_boot` invocation. Planner only: no process is started and nothing is
/// written.
pub fn boot_plan(install_root: &Path, gfx: XcxGfx, session_stamp: u64) -> XcxBootPlan {
    let paths = XcxPaths::new(install_root);
    let log = paths.logs.join(format!("play-{session_stamp}.log"));

    let mut missing = Vec::new();
    for module in modules() {
        if !paths.patched_exefs.join(module).is_file() {
            missing.push(format!(
                "{XCX_PATCHED_EXEFS_REL}/{module} is missing (run the lift step)"
            ));
        }
    }
    if !paths.boot.is_file() || !is_elf(&paths.boot) {
        missing.push(format!(
            "{XCX_EXECUTABLE} is not a native ELF (run the native link)"
        ));
    }
    if !link_present(&paths.native_manifest) {
        missing.push(format!(
            "{XCX_NATIVE_MANIFEST_REL} has no completed `link` entry (run the native link)"
        ));
    }

    let mut env = xcx_runtime_env(&paths, &log);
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
        notes.push("no add-on folder: NXRT_AOC_DIR is omitted (DLC is not claimed)".into());
    }

    XcxBootPlan {
        program: paths.boot,
        args,
        cwd: paths.root,
        env,
        notes,
        missing,
    }
}

/// The bounded headless discovery or pipeline-preparation invocation. It is the same boot as Play
/// with the environment the shader step needs.
pub fn xcx_native_run_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    discovery: bool,
    pipeline: bool,
) -> AdapterCommand {
    let paths = XcxPaths::new(install_root);
    let mut env = xcx_runtime_env(&paths, log);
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

/// The XBX offline pipeline preparation.
pub fn xcx_prepare_command(
    install_root: &Path,
    executable: &Path,
    log: &Path,
    force: bool,
) -> AdapterCommand {
    let mut command = xcx_native_run_command(install_root, executable, log, false, true);
    if force {
        command.args.push("--force-prepare".into());
    }
    command
}

/// Resolve the XBX native build script from an explicit path, the repository root, the current
/// working directory or the source closure a packaged launcher carries beside its executable.
pub fn resolve_xcx_build_script(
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
            let candidate = ancestor.join(XCX_NATIVE_BUILD_SCRIPT_REL);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Locate the XBX lift sites directory. The build script stages `<install>/app/xcx/sites`; an
/// older layout may use `app/sites`. Only a directory that holds `sites-main.txt` is accepted.
pub fn xcx_sites_dir(install_root: &Path) -> Option<PathBuf> {
    let app = install_root.join("app");
    [
        app.join("xcx").join("sites"),
        app.join("sites"),
        app.join("xcxns2").join("sites"),
    ]
    .into_iter()
    .find(|candidate| candidate.join("sites-main.txt").is_file())
}

/// Per-module lift inputs for the XBX module set. The shared [`lift_inputs_hash`] is written for
/// the seven-module dumps; XBX has four, so this uses the same fingerprint formula with the
/// profile's own list instead of inventing empty entries for modules the dump never had.
pub fn xcx_lift_inputs(repo: &Path, exefs_dir: &Path, sites_dir: &Path) -> LiftInputs {
    let tool = crate::setup::native_artifacts::lift_tool_hash(repo);
    let mut modules_out = BTreeMap::new();
    for module in modules() {
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest;
        hasher.update(file_fingerprint(&exefs_dir.join(module)).as_bytes());
        hasher.update(b"\n");
        let sites = sites_dir.join(format!("sites-{module}.txt"));
        if sites.is_file() {
            match fs::read(&sites) {
                Ok(bytes) => {
                    let mut inner = sha2::Sha256::new();
                    inner.update(&bytes);
                    hasher.update(format!("{:x}", inner.finalize()).as_bytes());
                }
                Err(_) => hasher.update(b"unreadable"),
            }
        }
        modules_out.insert(module.to_string(), format!("{:x}", hasher.finalize()));
    }
    LiftInputs {
        tool,
        modules: modules_out,
    }
}

/// Recompute the lift entry from the exact patched ExeFS, the XBX sites and the installed lifter.
pub fn xcx_native_lift(install_root: &Path) -> Result<LiftInputs, String> {
    let payload = install_root.join("app");
    let exefs = install_root.join(XCX_PATCHED_EXEFS_REL);
    if !modules().iter().all(|module| exefs.join(module).is_file()) {
        return Err(format!(
            "{} is incomplete; run the lift step first",
            exefs.display()
        ));
    }
    let sites = xcx_sites_dir(install_root).ok_or_else(|| {
        format!(
            "no XBX lift sites under {}/xcx/sites, {}/sites or {}/xcxns2/sites (sites-main.txt is required)",
            payload.display(),
            payload.display(),
            payload.display()
        )
    })?;
    Ok(xcx_lift_inputs(&payload, &exefs, &sites))
}

/// Read the per-module lift record the XBX lift driver wrote.
pub fn xcx_lift_record(install_root: &Path) -> Option<Value> {
    let path = install_root.join(XCX_LIFT_RECORDS_REL);
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Recompute the lift and prove every module matches the recorded per-module input.
pub fn xcx_verified_lift(install_root: &Path) -> Result<LiftInputs, String> {
    let records = xcx_lift_record(install_root).ok_or_else(|| {
        format!(
            "{} is missing or unreadable; the XBX lift driver did not record its inputs",
            install_root.join(XCX_LIFT_RECORDS_REL).display()
        )
    })?;
    let recorded = records
        .get("modules")
        .and_then(Value::as_object)
        .filter(|modules| !modules.is_empty())
        .ok_or_else(|| "the XBX lift record has no per-module inputs".to_string())?;
    let current = xcx_native_lift(install_root)?;
    for module in modules() {
        let wanted = current.modules.get(*module).map(String::as_str);
        let found = recorded
            .get(*module)
            .and_then(|entry| entry.get("input"))
            .and_then(Value::as_str);
        if wanted != found {
            return Err(format!(
                "lift mismatch for {module}: the recorded input ({}) does not describe the current patched ExeFS and sites ({})",
                found.unwrap_or("<missing>"),
                wanted.unwrap_or("<missing>")
            ));
        }
    }
    Ok(current)
}

/// True when every module's lifted C++ is present.
pub fn xcx_lift_complete(install_root: &Path) -> bool {
    let lift = install_root.join("build").join("lift");
    modules().iter().all(|module| {
        lift.join(module)
            .join(format!("module_{module}.cpp"))
            .is_file()
    })
}

/// True when the recorded XBX lift still describes the current patched ExeFS, sites and lifter.
pub fn xcx_lift_current(install_root: &Path) -> bool {
    xcx_lift_complete(install_root) && xcx_verified_lift(install_root).is_ok()
}

/// True when the staging ExeFS holds every module and the patch state the link consumes.
pub fn xcx_patched_exefs_complete(install_root: &Path) -> bool {
    let exefs = install_root.join(XCX_PATCHED_EXEFS_REL);
    modules().iter().all(|module| exefs.join(module).is_file())
        && exefs.join("m3_state.json").is_file()
}

/// True when any ExeFS patch (IPS or pchtxt) is staged under `mods/`.
pub fn xcx_patch_present(mods: &Path) -> bool {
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
pub fn xcx_staging_command(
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
    let paths = XcxPaths::new(install_root);
    let app_id = format!("{:016X}", profile().program_title_id);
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
pub fn stage_xcx_vanilla_exefs(install_root: &Path) -> Result<(), String> {
    let paths = XcxPaths::new(install_root);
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
    let mut modules_state = serde_json::Map::new();
    for module in modules() {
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
        modules_state.insert(module.to_string(), Value::String(String::new()));
    }
    let state = json!({
        "active": false,
        "modules": modules_state,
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
pub fn ensure_xcx_nxrt_ini(install_root: &Path) -> Result<Option<PathBuf>, String> {
    let paths = XcxPaths::new(install_root);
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
        ini.set("system", "language", XCX_REQUIRED_LANGUAGE);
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
/// driver reads. The lift runs inside the build script, so a not-yet-lifted install is valid
/// input.
pub fn probe_xcx_native_build(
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
            "the launcher could not find runtime-native/targets/xcxns2/native/build_native_boot.sh; the native ELF target needs the launcher source tree",
        );
    };
    if !script.is_file() {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingScript,
            format!("native build script {} does not exist", script.display()),
        );
    }
    let exefs = install_root.join(XCX_PATCHED_EXEFS_REL);
    if modules()
        .iter()
        .any(|module| !exefs.join(*module).is_file())
    {
        return NativeBuildCapability::unavailable(
            NativeBuildReason::MissingPatchedExefs,
            "build/exefs-patched is missing one or more modules; the native build reads that staging copy read-only",
        );
    }
    NativeBuildCapability::available(script.to_path_buf())
}

/// The explicit XBX build command. `XCX_INSTALL` is the only game-specific input; the script
/// derives its runtime/upstream paths from its own location.
pub fn xcx_native_build_command(script: &Path, install_root: &Path, jobs: u32) -> AdapterCommand {
    let mut env = vec![
        (
            "XCX_INSTALL".to_string(),
            install_root.to_string_lossy().into_owned(),
        ),
        // The lifter imports the target's `config.py`; a bytecode cache would appear in the
        // source tree, which is a generated artifact.
        ("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()),
    ];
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

/// The XBX stub hash. A monolithic ELF has no DLL border, so the stable hand-off identity is the
/// boot body, the game identity/adapter and its play-defaults table.
pub fn xcx_stub_hash(runtime_native: &Path) -> String {
    let games = runtime_native.join("games").join("xcxns2");
    let target = runtime_native.join("targets").join("xcxns2").join("native");
    let mut pairs: Vec<(String, PathBuf)> = Vec::new();
    collect_tree(&games, "games/xcxns2", &["tests"], &mut pairs);
    collect_tree(&target, "target", &["__pycache__"], &mut pairs);
    if pairs.is_empty() {
        // A build without the adapter sources must still produce a stable, non-empty identity so
        // a manifest written by an older/other target cannot compare equal by accident.
        pairs.push(("missing".to_string(), games.join("missing")));
    }
    hash_named_files(&mut pairs)
}

/// The shared runtime archives the XBX build script links into `xcx_boot`.
pub const XCX_RUNTIME_ARCHIVES: [&str; 8] = [
    "libnxrt_gfx.a",
    "libnxrt.a",
    "libnxrt_imgui.a",
    "libnxrt_volk.a",
    "libnxrt_tiling.a",
    "libnxrt_astc2bc7.a",
    "libnxrt_zstd.a",
    "_deps/sdl3-build/libSDL3.a",
];

/// The upstream translation units the XBX build script compiles into the boot. XBX uses the same
/// Nintendo SDK audio/Opus shims as the other Switch 2 titles.
pub const XCX_BOOT_UPSTREAM_SOURCES: [&str; 2] = ["x2_opus301.cpp", "x2_audio301.cpp"];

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
pub fn xcx_runtime_build_dir(_runtime_native: &Path) -> Option<PathBuf> {
    crate::setup::native_runtime::runtime_build_dir()
}

/// Everything that decides the `xcx_boot` ELF apart from the lift.
pub fn xcx_native_closure_hash(runtime_native: &Path, upstream: &Path) -> String {
    xcx_native_closure_hash_in(
        runtime_native,
        upstream,
        xcx_runtime_build_dir(runtime_native).as_deref(),
    )
}

pub fn xcx_native_closure_hash_in(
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
        &runtime_native.join("games").join("xcxns2"),
        "games/xcxns2",
        &["tests"],
        &mut pairs,
    );
    collect_tree(
        &runtime_native.join("targets").join("xcxns2").join("native"),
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
    for name in XCX_BOOT_UPSTREAM_SOURCES {
        pairs.push((
            format!("upstream/src/{name}"),
            upstream.join("src").join(name),
        ));
    }
    if let Some(build) = runtime_build {
        for name in XCX_RUNTIME_ARCHIVES {
            pairs.push((format!("runtime/{name}"), build.join(name)));
        }
        if let Some(archive) = crate::upscaler::ngx_link_archive(Some(build)) {
            pairs.push(("runtime/ngx/libnvsdk_ngx.a".to_string(), archive));
        }
    }
    hash_named_files(&mut pairs)
}

/// The link identity the XBX reuse gate is computed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XcxLinkIdentity {
    pub stub: String,
    pub closure: String,
    pub compiler: String,
}

impl XcxLinkIdentity {
    pub fn compute(runtime_native: &Path, upstream: &Path) -> Self {
        Self::compute_in(
            runtime_native,
            upstream,
            xcx_runtime_build_dir(runtime_native).as_deref(),
        )
    }

    pub fn compute_in(
        runtime_native: &Path,
        upstream: &Path,
        runtime_build: Option<&Path>,
    ) -> Self {
        let compiler = crate::setup::native_build::native_compiler_identity_from_env();
        Self {
            stub: xcx_stub_hash(runtime_native),
            closure: xcx_native_closure_hash_in(runtime_native, upstream, runtime_build),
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
pub fn write_xcx_native_manifest(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
) -> Result<NativeManifestOutcome, String> {
    write_xcx_native_manifest_in(
        install_root,
        runtime_native,
        upstream,
        xcx_runtime_build_dir(runtime_native).as_deref(),
    )
}

pub fn write_xcx_native_manifest_in(
    install_root: &Path,
    runtime_native: &Path,
    upstream: &Path,
    runtime_build: Option<&Path>,
) -> Result<NativeManifestOutcome, String> {
    let lift = xcx_verified_lift(install_root)?;
    let computed = serde_json::to_value(&lift).expect("lift serializes");

    let state_path = install_root.join("build").join("lift-state.json");
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut state_text = serde_json::to_string_pretty(&computed)
        .map_err(|error| format!("could not serialize the XBX lift state: {error}"))?;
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
    let identity = XcxLinkIdentity::compute_in(runtime_native, upstream, runtime_build);
    let stub = identity.stub.clone();
    let compiler = crate::setup::native_build::native_compiler_identity_from_env();
    let compiler_identity = compiler
        .get("identity")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let link = native_link_hash_with_closure(&abi, &stub, &identity.closure, &lift, &compiler);

    let exe = install_root.join(XCX_EXECUTABLE);
    let artifact = elf_identity_named(&exe, XCX_EXECUTABLE)?;
    let build_id = artifact
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let artifact_size = artifact
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();

    let manifest = install_root.join(XCX_NATIVE_MANIFEST_REL);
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
        "target": "xcxns2",
        "lift": computed,
        "link": link,
        "abi": abi,
        "cpu": NATIVE_CPU_VARIANT,
        "stub": stub,
        "closure": identity.closure,
        "artifact": artifact,
        "lift_reused_from": format!("{XCX_LIFT_RECORDS_REL} (per-module inputs verified)"),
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
pub fn xcx_native_ready(install_root: &Path) -> bool {
    let exe = install_root.join(XCX_EXECUTABLE);
    exe.is_file()
        && is_elf(&exe)
        && link_present(&install_root.join(XCX_NATIVE_MANIFEST_REL))
        && crate::setup::native_build::manifest_artifact_matches(
            install_root,
            XCX_EXECUTABLE,
            XCX_NATIVE_MANIFEST_REL,
        )
}

fn xcx_manifest_field(install_root: &Path, key: &str) -> Option<Value> {
    let bytes = fs::read(install_root.join(XCX_NATIVE_MANIFEST_REL)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get(key).cloned()
}

/// True when the native manifest's recorded lift still matches the current patched ExeFS, sites
/// and installed lifter.
pub fn xcx_native_link_inputs_current(install_root: &Path) -> bool {
    let Some(recorded) = xcx_manifest_field(install_root, "lift") else {
        return false;
    };
    let Ok(recorded) = serde_json::from_value::<LiftInputs>(recorded) else {
        return false;
    };
    match xcx_native_lift(install_root) {
        Ok(current) => recorded == current,
        Err(_) => false,
    }
}

pub fn xcx_native_stub_current(install_root: &Path, current_stub: &str) -> bool {
    xcx_manifest_field(install_root, "stub")
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|recorded| recorded == current_stub)
}

pub fn xcx_native_closure_current(install_root: &Path, current_closure: &str) -> bool {
    xcx_manifest_field(install_root, "closure")
        .and_then(|value| value.as_str().map(str::to_string))
        .is_some_and(|recorded| recorded == current_closure)
}

/// The complete XBX native link-reuse predicate.
pub fn xcx_native_link_reusable(install_root: &Path, current_stub: Option<&str>) -> bool {
    if !(xcx_native_ready(install_root)
        && xcx_native_link_inputs_current(install_root)
        && xcx_lift_current(install_root))
    {
        return false;
    }
    current_stub.is_none_or(|stub| xcx_native_stub_current(install_root, stub))
}

pub fn xcx_native_link_reusable_with(
    install_root: &Path,
    current: &crate::setup::native_build::LinkIdentityState<XcxLinkIdentity>,
) -> bool {
    match current {
        crate::setup::native_build::LinkIdentityState::Current(identity) => {
            xcx_native_link_reusable(install_root, Some(&identity.stub))
                && xcx_native_closure_current(install_root, &identity.closure)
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
            xcx_native_link_reusable(install_root, None)
                && crate::setup::native_build::native_compiler_current(install_root, current)
        }
        crate::setup::native_build::LinkIdentityState::Invalid(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUILD_ID: &str = "cecd404955035a51747c746cfa652e10d3ebbbb2";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-xcx-ingest-{}-{tag}-{}",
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
        fs::create_dir_all(&romfs).unwrap();
        for module in modules() {
            let identity = if *module == "main" {
                build_id
            } else {
                profile().module_build_id(module).unwrap()
            };
            fs::write(exefs.join(module), fake_main(identity)).unwrap();
        }
        fs::write(romfs.join(XCX_ROMFS_ARCHIVE), b"archive").unwrap();
    }

    fn ready_boot_install(root: &Path) -> XcxPaths {
        let paths = XcxPaths::new(root);
        fs::create_dir_all(&paths.patched_exefs).unwrap();
        for module in modules() {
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
    fn ingest_links_the_four_module_dump_at_the_install_root() {
        let temp = TempDir::new("links");
        let install = temp.0.join("install");
        let dump = install.join("nup_dump");
        write_dump(&dump, BUILD_ID);

        let report = xcx_ingest(&install, &GameInput::Dump(dump.clone())).expect("ingest");
        assert_eq!(report.exefs_source, dump.join("exefs"));
        assert_eq!(report.romfs_source, dump.join("romfs"));
        assert_eq!(report.created, vec!["exefs", "romfs"]);
        assert!(install.join("exefs").join("main").is_file());
        assert!(install.join("romfs").join(XCX_ROMFS_ARCHIVE).is_file());
        assert!(xcx_ingest_complete(&install));
        assert!(!install.join("exefs").join("subsdk1").exists());

        // A second run reuses the links instead of failing on the existing ones.
        let again = xcx_ingest(&install, &GameInput::Dump(dump)).expect("reuse");
        assert!(again.created.is_empty());
    }

    #[test]
    fn a_complete_view_is_rechecked_for_the_program_identity() {
        let temp = TempDir::new("complete-identity");
        let install = temp.0.join("install");
        let dump = install.join("nup_dump");
        write_dump(&dump, BUILD_ID);
        xcx_ingest(&install, &GameInput::Dump(dump)).expect("ingest");
        assert!(xcx_ingest_complete(&install));

        fs::write(
            install.join("exefs").join("sdk"),
            fake_main("cff74470477c5fc65bb2538fd4a72441e613b40c"),
        )
        .unwrap();
        assert!(!xcx_ingest_complete(&install));
    }

    #[test]
    fn a_dump_for_another_title_is_refused() {
        let temp = TempDir::new("wrong-id");
        let install = temp.0.join("install");
        let dump = temp.0.join("dump");
        write_dump(&dump, "8bef68ed1eebc24bf7278040e63b83f6e417e2e2");
        let error = xcx_ingest(&install, &GameInput::Dump(dump)).expect_err("wrong game");
        assert!(error.contains("program identity"), "{error}");
        assert!(!install.join("exefs").exists());
    }

    #[test]
    fn a_module_from_the_switch1_set_is_refused_instead_of_mixed() {
        let temp = TempDir::new("mixed-set");
        let install = temp.0.join("install");
        let dump = temp.0.join("dump");
        write_dump(&dump, BUILD_ID);
        // The Switch 1 base sdk does not belong to the Switch 2 program's executable set.
        fs::write(
            dump.join("exefs").join("sdk"),
            fake_main("cff74470477c5fc65bb2538fd4a72441e613b40c"),
        )
        .unwrap();
        let error = xcx_ingest(&install, &GameInput::Dump(dump)).expect_err("mixed set");
        assert!(error.contains("sdk Build ID"), "{error}");
        assert!(error.contains("mixes executable sets"), "{error}");
    }

    #[test]
    fn an_incomplete_module_set_is_refused() {
        let temp = TempDir::new("modules");
        let install = temp.0.join("install");
        let dump = temp.0.join("dump");
        write_dump(&dump, BUILD_ID);
        fs::remove_file(dump.join("exefs").join("sdk")).unwrap();
        let error = xcx_ingest(&install, &GameInput::Dump(dump)).expect_err("missing module");
        assert!(error.contains("ExeFS is incomplete"), "{error}");
    }

    #[test]
    fn a_romfs_without_sts_is_refused() {
        let temp = TempDir::new("no-sts");
        let install = temp.0.join("install");
        let dump = temp.0.join("dump");
        write_dump(&dump, BUILD_ID);
        fs::remove_file(dump.join("romfs").join(XCX_ROMFS_ARCHIVE)).unwrap();
        fs::write(dump.join("romfs").join("other.ard"), b"other").unwrap();
        let error = xcx_ingest(&install, &GameInput::Dump(dump)).expect_err("no sts");
        assert!(error.contains(XCX_ROMFS_ARCHIVE), "{error}");
    }

    #[test]
    fn stub_hash_binds_the_adapter_and_its_defaults() {
        let temp = TempDir::new("stub");
        let runtime_native = temp.0.join("runtime-native");
        let games = runtime_native.join("games").join("xcxns2");
        let target = runtime_native
            .join("targets")
            .join("xcxns2")
            .join("native")
            .join("xcx_boot.cpp");
        fs::create_dir_all(&games).unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"// boot\n").unwrap();
        fs::write(games.join("xcxns2_play_defaults.h"), b"// defaults rev 4\n").unwrap();

        let base = xcx_stub_hash(&runtime_native);
        assert_eq!(base.len(), 64);
        assert_eq!(base, xcx_stub_hash(&runtime_native));

        // A table-only play-defaults revision must force a relink even though the lift is unchanged.
        fs::write(games.join("xcxns2_play_defaults.h"), b"// defaults rev 5\n").unwrap();
        let changed = xcx_stub_hash(&runtime_native);
        assert_ne!(base, changed);
    }

    #[test]
    fn boot_plan_uses_the_four_module_staging_copy() {
        let temp = TempDir::new("boot");
        ready_boot_install(&temp.0);
        let plan = boot_plan(&temp.0, XcxGfx::Window, 7);
        assert!(plan.ready(), "{:?}", plan.missing);
        assert_eq!(plan.program, temp.0.join(XCX_EXECUTABLE));
        assert_eq!(plan.cwd, temp.0);
        // The title's own runtime defaults decide front-face and present cadence; the launcher
        // must not transplant another title's value.
        assert!(!plan.env.contains_key("NXRT_NVN_FRONT_FACE_MODE"));
        assert_eq!(
            plan.env.get("NXRT_SYSTEM_LANGUAGE").map(String::as_str),
            Some(XCX_REQUIRED_LANGUAGE)
        );
    }

    #[test]
    fn the_extracted_addon_titles_reach_the_boot_environment() {
        let temp = TempDir::new("aoc");
        ready_boot_install(&temp.0);
        let dlc = temp.0.join("nup_dump").join("dlc");
        let title = dlc.join("0100453019AA9001").join("romfs");
        fs::create_dir_all(&title).unwrap();
        fs::write(title.join("data.bin"), b"addon").unwrap();

        let paths = XcxPaths::new(&temp.0);
        assert_eq!(paths.aoc_dir(), Some(dlc.clone()));
        let plan = boot_plan(&temp.0, XcxGfx::Window, 9);
        assert!(plan.ready(), "{:?}", plan.missing);
        assert_eq!(
            plan.env.get("NXRT_AOC_DIR").map(String::as_str),
            Some(dlc.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn four_module_lift_record_matches_the_profile() {
        let temp = TempDir::new("lift");
        let root = temp.0.join("install");
        let exefs = root.join(XCX_PATCHED_EXEFS_REL);
        let sites = root.join("app").join("xcx").join("sites");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&sites).unwrap();
        for module in modules() {
            fs::write(exefs.join(module), b"module").unwrap();
            fs::write(sites.join(format!("sites-{module}.txt")), b"").unwrap();
        }
        let lift = xcx_native_lift(&root).expect("lift inputs");
        assert_eq!(lift.modules.len(), 4);
        for module in modules() {
            assert!(lift.modules.contains_key(*module), "{module}");
        }
    }
    #[test]
    fn xcx_native_build_command_propagates_the_selected_job_count() {
        let root = TempDir::new("command-jobs");
        let root = &root.0;
        let command = xcx_native_build_command(
            Path::new("/repo/runtime-native/targets/xcxns2/native/build_native_boot.sh"),
            root,
            6,
        );
        assert_eq!(command.program, PathBuf::from("bash"));
        assert_eq!(
            command.env.first(),
            Some(&(
                "XCX_INSTALL".to_string(),
                root.to_string_lossy().into_owned()
            ))
        );
        let env: BTreeMap<String, String> = command.env.into_iter().collect();
        assert_eq!(env.get("NXRT_LIFT_JOBS").map(String::as_str), Some("6"));
        assert_eq!(env.get("NXRT_BUILD_JOBS").map(String::as_str), Some("6"));
    }
}
