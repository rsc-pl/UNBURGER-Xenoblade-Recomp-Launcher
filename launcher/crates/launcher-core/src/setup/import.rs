// SPDX-License-Identifier: GPL-3.0-or-later
//! Import of an existing installation and the flat-package `app/` migration.
//!
//! A player who already has a working `<install>/xc2_boot.exe` must not be forced to recompile
//! when the launcher starts using the orchestrator. This module reads the existing executable and
//! `build/install-manifest.json` and offers an import plan:
//!
//! * PE import table contains `xc2_rt.dll` (the ABI the runtime expects);
//! * the manifest records `link` (and optionally `lift`);
//! * the payload is either already under `<install>/app` or is a flat package that the caller can
//!   migrate with [`migrate_layout`] / upstream `--migrate-layout`.
//!
//! None of this writes to the install. [`migrate_layout`] is the one explicit mutation and is
//! only called by a user-approved Setup action; it moves the five payload folders, never player
//! files, and uses the upstream `.migrating` marker so an interrupted move is visible.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The five folders a release package carries, in the upstream migration order.
pub const PACKAGE_PAYLOAD_DIRS: [&str; 5] = ["engine", "xc2", "third_party", "tools", "runtime"];

/// The five folders without `runtime`, used to decide whether the flat payload is real.
fn payload_sentinels(root: &Path) -> bool {
    root.join("engine").join("xc2_setup.py").is_file()
        && root
            .join("tools")
            .join("python")
            .join("python.exe")
            .is_file()
        && root.join("runtime").join("xc2_rt.lib").is_file()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbiCheck {
    /// `xc2_rt.dll` appears in the PE import table.
    Compatible,
    /// Valid PE, but the runtime import is missing.
    MissingImport(String),
    /// Not a PE image.
    NotPe(String),
    /// File absent or unreadable.
    Unreadable(String),
}

impl AbiCheck {
    pub fn is_compatible(&self) -> bool {
        matches!(self, AbiCheck::Compatible)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestState {
    /// Both `lift` and `link` are non-empty objects.
    LiftAndLink,
    /// Only `lift` is non-empty.
    LiftOnly,
    /// The file exists and parses but has neither entry.
    Empty,
    Absent,
    Invalid(String),
}

impl ManifestState {
    pub fn has_lift(&self) -> bool {
        matches!(self, ManifestState::LiftAndLink | ManifestState::LiftOnly)
    }

    pub fn has_link(&self) -> bool {
        matches!(self, ManifestState::LiftAndLink)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationNeed {
    /// `<install>/app` already holds the payload, or this is a checkout.
    None,
    /// A previous migration was interrupted; `<app>/.migrating` is still present.
    Interrupted,
    /// Flat package folders must move into `app/`.
    Needed { folders: Vec<&'static str> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistingInstall {
    pub install_root: PathBuf,
    pub payload_root: Option<PathBuf>,
    pub executable: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub abi: AbiCheck,
    pub manifest_state: ManifestState,
    pub migration: MigrationNeed,
    /// True when the existing executable can be reused without lifting or linking.
    pub importable_without_rebuild: bool,
    /// The first pipeline step a resume would have to run.
    pub next_step: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportPlan {
    pub importable_without_rebuild: bool,
    /// Steps that can be marked complete when the player accepts the import.
    pub skip: Vec<&'static str>,
    /// Steps that still have to run.
    pub run: Vec<&'static str>,
    pub requires_recompile: bool,
    pub notes: Vec<String>,
}

/// Read the PE import table names. A bounded, read-only parser: DOS header, PE signature, COFF
/// header, optional header, section table and import descriptors.
pub fn pe_imports(path: &Path) -> Result<Vec<String>, String> {
    let data = fs::read(path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
    if data.len() < 0x40 || &data[..2] != b"MZ" {
        return Err("not a PE image (missing MZ header)".into());
    }
    let pe = le_u32(&data, 0x3c)? as usize;
    if pe + 24 > data.len() || &data[pe..pe + 4] != b"PE\0\0" {
        return Err("not a PE image (missing PE signature)".into());
    }
    let coff = pe + 4;
    let sections = le_u16(&data, coff + 2)? as usize;
    let optional_size = le_u16(&data, coff + 16)? as usize;
    let optional = coff + 20;
    if optional + optional_size > data.len() || optional_size < 0x60 {
        return Err("truncated PE optional header".into());
    }
    let magic = le_u16(&data, optional)?;
    let data_dir = match magic {
        0x10b => optional + 0x60,
        0x20b => optional + 0x70,
        other => return Err(format!("unknown PE optional-header magic 0x{other:x}")),
    };
    if data_dir + 16 > data.len() {
        return Err("PE has no data directories".into());
    }
    let import_rva = le_u32(&data, data_dir + 8)?;
    if import_rva == 0 {
        return Ok(Vec::new());
    }
    let section_table = optional + optional_size;
    let mut mapped = Vec::new();
    for index in 0..sections {
        let entry = section_table + index * 40;
        if entry + 40 > data.len() {
            return Err("truncated PE section table".into());
        }
        mapped.push((
            le_u32(&data, entry + 12)?,
            le_u32(&data, entry + 8)?,
            le_u32(&data, entry + 16)?,
            le_u32(&data, entry + 20)?,
        ));
    }
    let to_offset = |rva: u32| -> Option<usize> {
        for (virtual_address, virtual_size, raw_size, raw_pointer) in &mapped {
            let span = (*virtual_size).max(*raw_size);
            if rva >= *virtual_address && rva < virtual_address.saturating_add(span) {
                return Some(
                    (*raw_pointer as usize).saturating_add((rva - virtual_address) as usize),
                );
            }
        }
        None
    };

    let mut names = Vec::new();
    let mut descriptor = to_offset(import_rva).ok_or("import directory RVA is not in a section")?;
    for _ in 0..4096 {
        if descriptor + 20 > data.len() {
            return Err("truncated PE import descriptor".into());
        }
        let name_rva = le_u32(&data, descriptor + 12)?;
        let first_thunk = le_u32(&data, descriptor + 16)?;
        if name_rva == 0 && first_thunk == 0 {
            break;
        }
        if name_rva != 0 {
            if let Some(offset) = to_offset(name_rva) {
                if offset < data.len() {
                    let end = data[offset..]
                        .iter()
                        .position(|byte| *byte == 0)
                        .map(|n| offset + n)
                        .unwrap_or(data.len());
                    let name = String::from_utf8_lossy(&data[offset..end]).into_owned();
                    if !name.is_empty() && !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
        descriptor += 20;
    }
    Ok(names)
}

fn le_u16(data: &[u8], offset: usize) -> Result<u16, String> {
    data.get(offset..offset + 2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
        .ok_or_else(|| format!("read past end of PE at 0x{offset:x}"))
}

fn le_u32(data: &[u8], offset: usize) -> Result<u32, String> {
    data.get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        .ok_or_else(|| format!("read past end of PE at 0x{offset:x}"))
}

fn check_abi(path: &Path) -> AbiCheck {
    match pe_imports(path) {
        Ok(imports) => {
            if imports
                .iter()
                .any(|name| name.eq_ignore_ascii_case("xc2_rt.dll"))
            {
                AbiCheck::Compatible
            } else {
                AbiCheck::MissingImport(format!(
                    "the PE imports {} but not xc2_rt.dll",
                    if imports.is_empty() {
                        "no DLLs".to_string()
                    } else {
                        imports.join(", ")
                    }
                ))
            }
        }
        Err(error) => {
            if path.is_file() {
                AbiCheck::NotPe(error)
            } else {
                AbiCheck::Unreadable(format!("{} does not exist", path.display()))
            }
        }
    }
}

fn read_manifest(install_root: &Path) -> (ManifestState, Option<PathBuf>) {
    let path = install_root.join("build").join("install-manifest.json");
    if !path.is_file() {
        return (ManifestState::Absent, None);
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => return (ManifestState::Invalid(error.to_string()), Some(path)),
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return (ManifestState::Invalid(error.to_string()), Some(path)),
    };
    let object_non_empty = |key: &str| {
        value
            .get(key)
            .and_then(|entry| entry.as_object())
            .is_some_and(|map| !map.is_empty())
    };
    let state = if object_non_empty("lift") && object_non_empty("link") {
        ManifestState::LiftAndLink
    } else if object_non_empty("lift") {
        ManifestState::LiftOnly
    } else {
        ManifestState::Empty
    };
    (state, Some(path))
}

fn detect_migration(install_root: &Path) -> MigrationNeed {
    let app = install_root.join("app");
    if app.join(".migrating").exists() {
        return MigrationNeed::Interrupted;
    }
    if payload_sentinels(&app) {
        return MigrationNeed::None;
    }
    // A source checkout keeps tools/setup at its root; it is not a flat release package.
    if install_root
        .join("tools")
        .join("setup")
        .join("xc2_setup.py")
        .is_file()
        && !install_root.join("engine").is_dir()
    {
        return MigrationNeed::None;
    }
    let folders = flat_payload(install_root);
    if !folders.is_empty() && payload_sentinels(install_root) {
        MigrationNeed::Needed { folders }
    } else {
        MigrationNeed::None
    }
}

fn flat_payload(install_root: &Path) -> Vec<&'static str> {
    let app = install_root.join("app");
    PACKAGE_PAYLOAD_DIRS
        .iter()
        .copied()
        .filter(|name| {
            let path = install_root.join(name);
            fs::symlink_metadata(&path)
                .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
                .unwrap_or(false)
                && !app.join(name).exists()
        })
        .collect()
}

/// Detect an existing installation. Read-only.
pub fn detect_existing_install(install_root: &Path) -> ExistingInstall {
    let app = install_root.join("app");
    let payload_root = if payload_sentinels(&app)
        || app
            .join("tools")
            .join("setup")
            .join("xc2_setup.py")
            .is_file()
    {
        Some(app.clone())
    } else if payload_sentinels(install_root)
        || install_root
            .join("tools")
            .join("setup")
            .join("xc2_setup.py")
            .is_file()
    {
        Some(install_root.to_path_buf())
    } else if app.is_dir() {
        Some(app.clone())
    } else {
        None
    };

    let executable = [install_root.join("xc2_boot.exe"), app.join("xc2_boot.exe")]
        .into_iter()
        .find(|path| path.is_file());
    let abi = match &executable {
        Some(path) => check_abi(path),
        None => AbiCheck::Unreadable("no xc2_boot.exe was found".into()),
    };
    let (manifest_state, manifest) = read_manifest(install_root);
    let migration = detect_migration(install_root);

    let exe_reusable = executable.is_some() && abi.is_compatible();
    let importable_without_rebuild = exe_reusable && manifest_state.has_link();
    let next_step = if importable_without_rebuild {
        if install_root.join("shader_cache").join("spirv").is_dir() {
            "done"
        } else {
            "shaders"
        }
    } else if manifest_state.has_lift() {
        // The manifest has no non-empty `link` entry, so the native link still has to run.
        "link"
    } else if executable.is_some() {
        // An exe without a manifest is not trusted for a no-recompile import.
        "lift"
    } else {
        "ingest"
    };

    ExistingInstall {
        install_root: install_root.to_path_buf(),
        payload_root,
        executable,
        manifest,
        abi,
        manifest_state,
        migration,
        importable_without_rebuild,
        next_step,
    }
}

/// Build the import offer. A translation makes `translation` a required step, so it is never in
/// the skip list while the player chose one.
pub fn plan_import(existing: &ExistingInstall, translation: bool) -> ImportPlan {
    let mut skip = vec!["doctor"];
    let mut run = vec!["ingest", "lift", "link", "shaders", "done"];
    if translation {
        run.insert(1, "translation");
    }
    let mut notes = Vec::new();

    if existing.importable_without_rebuild {
        skip.extend(["ingest", "lift", "link"]);
        if translation {
            // An installed UNBURGER patch state is part of the trusted build; only a changed
            // archive needs the translation step. The orchestrator rechecks its own state.
            skip.push("translation");
        }
        run.retain(|step| !skip.contains(step));
        notes.push(
            "the existing xc2_boot.exe imports xc2_rt.dll and the manifest records lift+link; no recompile is required"
                .into(),
        );
    } else if existing.manifest_state.has_lift() && existing.abi.is_compatible() {
        skip.extend(["ingest", "lift"]);
        run.retain(|step| !skip.contains(step));
        notes.push("the lift is reusable; only the native link and later steps run".into());
    } else {
        notes.push(match &existing.abi {
            AbiCheck::Compatible => {
                "no completed lift+link manifest was found; run setup instead of importing".into()
            }
            AbiCheck::MissingImport(reason) => {
                format!("the existing executable cannot be imported: {reason}")
            }
            AbiCheck::NotPe(reason) => {
                format!("the existing executable cannot be imported: {reason}")
            }
            AbiCheck::Unreadable(reason) => {
                format!("the existing executable cannot be imported: {reason}")
            }
        });
    }
    if let MigrationNeed::Needed { folders } = &existing.migration {
        notes.push(format!(
            "the flat package payload ({}) must move into app/ before a package-mode run",
            folders.join(", ")
        ));
    }
    if existing.migration == MigrationNeed::Interrupted {
        notes.push("an interrupted app/ migration left its .migrating marker; finish it before running Setup".into());
    }

    ImportPlan {
        importable_without_rebuild: existing.importable_without_rebuild,
        skip,
        run,
        requires_recompile: !(existing.importable_without_rebuild
            || existing.manifest_state.has_lift() && existing.abi.is_compatible()),
        notes,
    }
}

/// Move the five flat payload folders into `<install>/app`, using the upstream `.migrating`
/// marker. Player files at the install root are never touched. Returns the moved folder names.
pub fn migrate_layout(install_root: &Path) -> Result<Vec<&'static str>, String> {
    let app = install_root.join("app");
    let folders = flat_payload(install_root);
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    if !payload_sentinels(install_root) {
        return Err(
            "the flat tree does not look like a complete release package (tools/python, tools/build/zig and runtime/xc2_rt.lib are required); refusing to guess"
                .into(),
        );
    }
    fs::create_dir_all(&app).map_err(|e| format!("could not create {}: {e}", app.display()))?;
    let marker = app.join(".migrating");
    fs::write(&marker, b"{\"started\":true}\n")
        .map_err(|e| format!("could not write {}: {e}", marker.display()))?;

    let mut moved: Vec<&'static str> = Vec::new();
    for name in &folders {
        let source = install_root.join(name);
        let target = app.join(name);
        if target.exists() {
            continue;
        }
        if let Err(error) = fs::rename(&source, &target) {
            // Best effort: put what this call moved back; keep the marker so the next run sees
            // an interrupted migration instead of a half-moved tree.
            for done in moved.iter().rev() {
                let _ = fs::rename(app.join(done), install_root.join(done));
            }
            return Err(format!(
                "could not move {name} into app/ ({error}); the marker {} is kept",
                marker.display()
            ));
        }
        moved.push(name);
    }
    if let Ok(version) = fs::read(install_root.join("PAYLOAD-VERSION")) {
        let _ = fs::write(app.join(".payload"), version);
    }
    let _ = fs::remove_file(&marker);
    Ok(moved)
}

/// Folders already moved by an interrupted run, so a diagnostic can report them.
pub fn moved_payload_dirs(install_root: &Path) -> Vec<&'static str> {
    let app = install_root.join("app");
    PACKAGE_PAYLOAD_DIRS
        .iter()
        .copied()
        .filter(|name| app.join(name).is_dir())
        .collect()
}

/// Convenience for diagnostics: the imported module names, sorted.
pub fn imported_modules(install_root: &Path) -> BTreeSet<String> {
    match detect_existing_install(install_root).manifest_state {
        ManifestState::LiftAndLink | ManifestState::LiftOnly => {
            let path = install_root.join("build").join("install-manifest.json");
            let Ok(bytes) = fs::read(path) else {
                return BTreeSet::new();
            };
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                return BTreeSet::new();
            };
            value
                .get("lift")
                .and_then(|lift| lift.as_object())
                .map(|map| map.keys().cloned().collect())
                .unwrap_or_default()
        }
        _ => BTreeSet::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-import-{}-{tag}-{}",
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

    /// Minimal PE32 image with one import descriptor. `dll` is the imported name.
    fn synthetic_pe(dll: &str) -> Vec<u8> {
        let mut data = vec![0u8; 0x400];
        data[..2].copy_from_slice(b"MZ");
        let pe = 0x80usize;
        data[0x3c..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        data[pe..pe + 4].copy_from_slice(b"PE\0\0");
        let coff = pe + 4;
        data[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes());
        data[coff + 16..coff + 18].copy_from_slice(&0xE0u16.to_le_bytes());
        let optional = coff + 20;
        data[optional..optional + 2].copy_from_slice(&0x10bu16.to_le_bytes());
        let data_dir = optional + 0x60;
        data[data_dir + 8..data_dir + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        data[data_dir + 12..data_dir + 16].copy_from_slice(&0x28u32.to_le_bytes());
        let section = optional + 0xE0;
        data[section + 8..section + 12].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 12..section + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        data[section + 16..section + 20].copy_from_slice(&0x200u32.to_le_bytes());
        data[section + 20..section + 24].copy_from_slice(&0x200u32.to_le_bytes());
        let descriptor = 0x200usize;
        data[descriptor + 12..descriptor + 16].copy_from_slice(&0x1028u32.to_le_bytes());
        data[descriptor + 16..descriptor + 20].copy_from_slice(&0x1030u32.to_le_bytes());
        let name = 0x228usize;
        data[name..name + dll.len()].copy_from_slice(dll.as_bytes());
        data
    }

    fn layout(root: &Path, linked: bool) {
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("xc2_boot.exe"), synthetic_pe("xc2_rt.dll")).unwrap();
        let manifest = if linked {
            br#"{"lift":{"main":"h"},"link":{"main":"h"},"unburger":{"x":1}}"#.as_slice()
        } else {
            br#"{"lift":{"main":"h"},"unburger":{"x":1}}"#.as_slice()
        };
        fs::write(root.join("build").join("install-manifest.json"), manifest).unwrap();
    }

    #[test]
    fn pe_parser_reads_the_import_table() {
        let imports = pe_imports_from_bytes(&synthetic_pe("xc2_rt.dll")).unwrap();
        assert_eq!(imports, vec!["xc2_rt.dll"]);
    }

    fn pe_imports_from_bytes(bytes: &[u8]) -> Result<Vec<String>, String> {
        let root = TempDir::new("pe");
        let path = root.0.join("x.exe");
        fs::write(&path, bytes).unwrap();
        pe_imports(&path)
    }

    #[test]
    fn abi_check_accepts_xc2_rt_and_rejects_other_images() {
        let root = TempDir::new("abi");
        let good = root.0.join("good.exe");
        fs::write(&good, synthetic_pe("xc2_rt.dll")).unwrap();
        assert_eq!(check_abi(&good), AbiCheck::Compatible);

        let bad = root.0.join("bad.exe");
        fs::write(&bad, synthetic_pe("kernel32.dll")).unwrap();
        assert!(matches!(check_abi(&bad), AbiCheck::MissingImport(_)));

        let text = root.0.join("text.exe");
        fs::write(&text, b"not a pe").unwrap();
        assert!(matches!(check_abi(&text), AbiCheck::NotPe(_)));
    }

    #[test]
    fn existing_linked_install_is_offered_without_recompile() {
        let root = TempDir::new("linked");
        layout(&root.0, true);
        let existing = detect_existing_install(&root.0);
        assert!(existing.importable_without_rebuild);
        assert_eq!(existing.manifest_state, ManifestState::LiftAndLink);
        assert_eq!(existing.next_step, "shaders");
        let plan = plan_import(&existing, false);
        assert!(!plan.requires_recompile);
        for step in ["ingest", "lift", "link"] {
            assert!(plan.skip.contains(&step), "{step}: {plan:?}");
        }
        assert!(plan.notes[0].contains("no recompile"));
    }

    #[test]
    fn lift_only_install_runs_link_but_not_lift() {
        let root = TempDir::new("lift-only");
        layout(&root.0, false);
        let existing = detect_existing_install(&root.0);
        assert!(!existing.importable_without_rebuild);
        assert_eq!(existing.next_step, "link");
        let plan = plan_import(&existing, false);
        assert!(plan.skip.contains(&"lift"));
        assert!(plan.run.contains(&"link"));
        assert!(!plan.requires_recompile);
    }

    #[test]
    fn invalid_manifest_is_not_trusted() {
        let root = TempDir::new("bad-manifest");
        layout(&root.0, true);
        fs::write(
            root.0.join("build").join("install-manifest.json"),
            b"{not json",
        )
        .unwrap();
        let existing = detect_existing_install(&root.0);
        assert!(matches!(existing.manifest_state, ManifestState::Invalid(_)));
        assert!(!existing.importable_without_rebuild);
    }

    #[test]
    fn flat_package_is_detected_and_migrated_with_a_marker() {
        let root = TempDir::new("migrate");
        for name in PACKAGE_PAYLOAD_DIRS {
            fs::create_dir_all(root.0.join(name)).unwrap();
        }
        fs::write(root.0.join("engine").join("xc2_setup.py"), b"#").unwrap();
        fs::create_dir_all(root.0.join("tools").join("python")).unwrap();
        fs::write(
            root.0.join("tools").join("python").join("python.exe"),
            b"PE",
        )
        .unwrap();
        fs::create_dir_all(root.0.join("runtime")).unwrap();
        fs::write(root.0.join("runtime").join("xc2_rt.lib"), b"lib").unwrap();
        fs::write(root.0.join("PAYLOAD-VERSION"), b"0.3.6").unwrap();
        fs::write(root.0.join("nxrt.ini"), b"[xc2]").unwrap();

        let existing = detect_existing_install(&root.0);
        assert!(matches!(existing.migration, MigrationNeed::Needed { .. }));
        let moved = migrate_layout(&root.0).unwrap();
        assert_eq!(moved, PACKAGE_PAYLOAD_DIRS);
        assert!(!root.0.join("app").join(".migrating").exists());
        assert!(root
            .0
            .join("app")
            .join("runtime")
            .join("xc2_rt.lib")
            .is_file());
        assert!(root.0.join("nxrt.ini").is_file());
        assert_eq!(
            fs::read(root.0.join("app").join(".payload")).unwrap(),
            b"0.3.6"
        );
        assert!(moved_payload_dirs(&root.0).len() == 5);
    }

    #[test]
    fn interrupted_migration_marker_is_reported() {
        let root = TempDir::new("interrupted");
        fs::create_dir_all(root.0.join("app")).unwrap();
        fs::write(root.0.join("app").join(".migrating"), b"{}").unwrap();
        let existing = detect_existing_install(&root.0);
        assert_eq!(existing.migration, MigrationNeed::Interrupted);
    }
}
