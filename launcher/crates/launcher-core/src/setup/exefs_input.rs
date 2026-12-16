// SPDX-License-Identifier: GPL-3.0-or-later
//! The single ExeFS input identity for lift, link, manifest and Play.
//!
//! Upstream `prepare_patched_exefs` lifts the staging copy (`build/exefs-patched`) only while at
//! least one ExeFS code patch is active; otherwise it returns the original `exefs/` directory
//! and removes the staging copy. A clean Original install therefore has no `build/exefs-patched`
//! at all. Every consumer must use the same rule: the presence of a directory is not evidence
//! that it is the lift input.
//!
//! The `m3_state.json` document written by `tools/mods/exefs_patch.py` is authoritative. A state
//! with `active: true` makes the staging copy the only valid input; a missing module there is a
//! hard error, never a reason to fall back to the original modules. A state with `active: false`,
//! or no state at all, makes the original `exefs/` the input; a staging directory left by an
//! earlier install is ignored rather than consumed. The lift fingerprint comparison in
//! [`super::native_build::native_lift_current`] then proves the recorded lift was produced from
//! that exact tree.

use std::fs;
use std::path::{Path, PathBuf};

use super::native_artifacts::MODULES;

/// Relative location of the staging copy the upstream patcher writes.
pub const PATCHED_EXEFS_REL: &str = "build/exefs-patched";
/// The upstream patch-state document inside [`PATCHED_EXEFS_REL`].
pub const PATCH_STATE_FILE: &str = "m3_state.json";

/// Which ExeFS tree a lift or link consumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExefsInputKind {
    /// The player's dumped `exefs/` directory.
    Original,
    /// `build/exefs-patched`, produced by an active ExeFS code patch.
    Patched,
}

impl ExefsInputKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Patched => "patched",
        }
    }
}

/// One resolved ExeFS input. `path` is the directory to read; it is never guessed by callers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExefsInput {
    pub path: PathBuf,
    pub kind: ExefsInputKind,
}

impl ExefsInput {
    pub fn patched(&self) -> bool {
        self.kind == ExefsInputKind::Patched
    }
}

/// A module list suitable for the module names the active title expects.
fn missing_modules(dir: &Path, modules: &[&str]) -> Vec<String> {
    modules
        .iter()
        .filter(|module| !dir.join(module).is_file())
        .map(|module| (*module).to_string())
        .collect()
}

/// Read `active` from `m3_state.json`.
///
/// `Ok(None)` means the document is absent. A document without an `active` key is treated as
/// active: every state written by the upstream patcher names an active set, and older launcher
/// fixtures wrote only the document. A malformed document is an error because choosing either
/// tree from it would be a guess.
fn patch_state_active(install_root: &Path) -> Result<Option<bool>, String> {
    let path = install_root.join(PATCHED_EXEFS_REL).join(PATCH_STATE_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "could not read the ExeFS patch state {}: {error}",
                path.display()
            ))
        }
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "the ExeFS patch state {} is not valid JSON: {error}; refusing to choose the lift input",
            path.display()
        )
    })?;
    let Some(object) = value.as_object() else {
        return Err(format!(
            "the ExeFS patch state {} is not a JSON object; refusing to choose the lift input",
            path.display()
        ));
    };
    match object.get("active") {
        None => Ok(Some(true)),
        Some(serde_json::Value::Bool(active)) => Ok(Some(*active)),
        Some(other) => Err(format!(
            "the ExeFS patch state {} has a non-boolean `active` value ({other}); refusing to choose the lift input",
            path.display()
        )),
    }
}

fn original_input(
    install_root: &Path,
    modules: &[&str],
    reason: &str,
) -> Result<ExefsInput, String> {
    let vanilla = install_root.join("exefs");
    let missing = missing_modules(&vanilla, modules);
    if missing.is_empty() {
        return Ok(ExefsInput {
            path: vanilla,
            kind: ExefsInputKind::Original,
        });
    }
    Err(format!(
        "the original ExeFS at {} is incomplete ({reason}); missing {}; run the ingest step",
        vanilla.display(),
        missing.join(", ")
    ))
}

/// Resolve the ExeFS tree for an install, using the title's module list.
///
/// The caller must pass the selected title's exact modules. XC1 and XBX stage a vanilla copy
/// themselves and do not call this resolver; XC2 and XC3 use it because upstream's patcher may
/// hand the lift the original tree.
pub fn resolve_with(install_root: &Path, modules: &[&str]) -> Result<ExefsInput, String> {
    let patched = install_root.join(PATCHED_EXEFS_REL);
    match patch_state_active(install_root)? {
        Some(true) => {
            let missing = missing_modules(&patched, modules);
            if !missing.is_empty() {
                return Err(format!(
                    "the ExeFS patch state at {} says code patches are active but the staging copy is missing {}; refusing to fall back to the original ExeFS",
                    patched.join(PATCH_STATE_FILE).display(),
                    missing.join(", ")
                ));
            }
            Ok(ExefsInput {
                path: patched,
                kind: ExefsInputKind::Patched,
            })
        }
        Some(false) => original_input(
            install_root,
            modules,
            "the ExeFS patch state records no active code patch",
        ),
        None => original_input(
            install_root,
            modules,
            "build/exefs-patched has no m3_state.json",
        ),
    }
}

/// [`resolve_with`] for the XC2 seven-module contract.
pub fn resolve(install_root: &Path) -> Result<ExefsInput, String> {
    resolve_with(install_root, &MODULES)
}

/// True when an active patch state names the staging copy as the ExeFS input.
///
/// Play, prefill and diagnostics use this read-only probe. A missing or malformed state is
/// `false`: the original tree stays playable, while the link gate reports the exact reason through
/// [`resolve`].
pub fn staged_patch_is_active(install_root: &Path) -> bool {
    matches!(patch_state_active(install_root), Ok(Some(true)))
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
                "xc2-exefs-input-{}-{tag}-{}",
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

    fn write_modules(dir: &Path, modules: &[&str], prefix: &str) {
        fs::create_dir_all(dir).unwrap();
        for module in modules {
            fs::write(dir.join(module), format!("{prefix}-{module}")).unwrap();
        }
    }

    fn modules() -> [&'static str; 3] {
        ["main", "sdk", "rtld"]
    }

    #[test]
    fn an_install_without_a_staging_copy_resolves_the_original_exefs() {
        let root = TempDir::new("original");
        write_modules(&root.path().join("exefs"), &modules(), "original");
        let input = resolve_with(root.path(), &modules()).unwrap();
        assert_eq!(input.kind, ExefsInputKind::Original);
        assert_eq!(input.path, root.path().join("exefs"));
        assert!(!staged_patch_is_active(root.path()));
    }

    #[test]
    fn an_active_state_selects_the_complete_staging_copy() {
        let root = TempDir::new("active");
        write_modules(&root.path().join("exefs"), &modules(), "original");
        let patched = root.path().join(PATCHED_EXEFS_REL);
        write_modules(&patched, &modules(), "patched");
        fs::write(patched.join(PATCH_STATE_FILE), br#"{"active":true}"#).unwrap();
        let input = resolve_with(root.path(), &modules()).unwrap();
        assert_eq!(input.kind, ExefsInputKind::Patched);
        assert_eq!(input.path, patched);
        assert!(staged_patch_is_active(root.path()));
    }

    #[test]
    fn an_active_state_with_a_missing_module_never_falls_back() {
        let root = TempDir::new("active-incomplete");
        write_modules(&root.path().join("exefs"), &modules(), "original");
        let patched = root.path().join(PATCHED_EXEFS_REL);
        write_modules(&patched, &["main", "rtld"], "patched");
        fs::write(patched.join(PATCH_STATE_FILE), br#"{"active":true}"#).unwrap();
        let error = resolve_with(root.path(), &modules()).unwrap_err();
        assert!(error.contains("refusing to fall back"), "{error}");
        assert!(error.contains("sdk"), "{error}");
        assert!(staged_patch_is_active(root.path()));
    }

    #[test]
    fn an_inactive_state_ignores_a_stale_staging_copy() {
        let root = TempDir::new("inactive");
        write_modules(&root.path().join("exefs"), &modules(), "original");
        let patched = root.path().join(PATCHED_EXEFS_REL);
        write_modules(&patched, &modules(), "stale");
        fs::write(patched.join(PATCH_STATE_FILE), br#"{"active":false}"#).unwrap();
        let input = resolve_with(root.path(), &modules()).unwrap();
        assert_eq!(input.kind, ExefsInputKind::Original);
        assert_eq!(input.path, root.path().join("exefs"));
        assert!(!staged_patch_is_active(root.path()));
    }

    #[test]
    fn a_staging_copy_without_its_state_is_ignored() {
        let root = TempDir::new("no-state");
        write_modules(&root.path().join("exefs"), &modules(), "original");
        write_modules(&root.path().join(PATCHED_EXEFS_REL), &modules(), "stale");
        let input = resolve_with(root.path(), &modules()).unwrap();
        assert_eq!(input.kind, ExefsInputKind::Original);
    }

    #[test]
    fn an_unreadable_state_is_an_error_instead_of_a_guess() {
        let root = TempDir::new("bad-state");
        write_modules(&root.path().join("exefs"), &modules(), "original");
        let patched = root.path().join(PATCHED_EXEFS_REL);
        fs::create_dir_all(&patched).unwrap();
        fs::write(patched.join(PATCH_STATE_FILE), b"not json").unwrap();
        let error = resolve_with(root.path(), &modules()).unwrap_err();
        assert!(error.contains("not valid JSON"), "{error}");
        assert!(!staged_patch_is_active(root.path()));
    }

    #[test]
    fn a_missing_original_module_names_the_ingest_step() {
        let root = TempDir::new("original-incomplete");
        write_modules(&root.path().join("exefs"), &["main"], "original");
        let error = resolve_with(root.path(), &modules()).unwrap_err();
        assert!(error.contains("run the ingest step"), "{error}");
        assert!(error.contains("sdk"), "{error}");
    }
}
