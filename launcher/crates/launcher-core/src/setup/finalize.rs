// SPDX-License-Identifier: GPL-3.0-or-later
//! Finalise the M3 link state only after a *verified* link.
//!
//! Upstream `finalize_m3_state()` (`xc2_setup.py:418-448`) promotes
//! `build/m3_pending.json` to `build/m3_applied.json` and clears `[mods] pending_rebuild` after a
//! successful link. The launcher-owned native link (`NativeLinuxSetup`) replaces the upstream
//! `link` step; its legacy "seed from an existing executable" path returns before upstream can
//! finalise, so the launcher must own the promotion.
//!
//! The XB3 native link reads `build/exefs-patched/m3_state.json` directly and no upstream
//! `prepare_patched_exefs` runs, so no `m3_pending.json` is ever staged. If the applied document
//! is missing too, a verified link seeds it from the state document the link consumed, the same
//! promotion upstream performs in its "not changed and no applied_file" branch
//! (`xc2_setup.py:405-409`). That is not a fabricated fingerprint: the document is the patched
//! ExeFS's own state, and the caller has proven the executable was linked from it. The
//! conservative [`finalize_link_state`] never overwrites an existing `m3_applied.json`, because
//! it records what an *earlier* link consumed. A caller with proof that the executable was built
//! from the current patched ExeFS (the native link writers recompute the lift and refuse a
//! mismatch) uses [`finalize_link_state_with`], which reconciles a stale applied document with
//! that state.
//!
//! Call [`finalize_link_state`] only after the link has been proven: the executable exists **and**
//! the manifest `link` entry is non-empty. Refresh/readiness must never call it.

use std::fs;
use std::io;
use std::path::Path;

use crate::mods::state::{read_mods_state, write_mods_state};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FinalizeReport {
    /// `m3_applied.json` was written from a validated source (the staged pending document or, for
    /// a verified native link, the patched ExeFS state the executable was built from).
    pub promoted: bool,
    /// `[mods] pending_rebuild` was cleared in `nxrt.ini`.
    pub pending_cleared: bool,
}

/// True when both files parse to the same JSON document. An unreadable or invalid document is
/// never equal: a *verified* link repairs it from the patched state.
fn same_document(left: &Path, right: &Path) -> bool {
    let read = |path: &Path| {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    };
    match (read(left), read(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// Validate one source document and atomically replace `m3_applied.json` with it.
///
/// The shared M3 document is the patch state written by `prepare_patched_exefs` /
/// `exefs_patch.py` (`active`/`modules`/`applied`/`unmatched`), whose `modules` values are
/// patch-source fingerprints. The manual recompile marker is a `LiftInputs`
/// (`{"tool","modules"}`). The two are not interchangeable: promoting the latter makes the
/// snapshot compare lift fingerprints with patch fingerprints and reports a rebuild forever.
/// Fail loudly instead of writing a fabricated document.
fn promote_document(
    build: &Path,
    applied: &Path,
    source: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("{} is not valid JSON: {error}", source.display()))?;
    if !value.is_object() {
        return Err(format!(
            "{} is not a JSON object; refusing to promote it to {}",
            source.display(),
            applied.display()
        ));
    }
    if value.get("tool").is_some() {
        return Err(format!(
            "{} is a lift-inputs document (it has a `tool` entry), not the M3 patch state; refusing to promote it to {}",
            source.display(),
            applied.display()
        ));
    }
    if let Some(modules) = value.get("modules") {
        let Some(modules) = modules.as_object() else {
            return Err(format!(
                "{} has a non-object `modules` entry; refusing to promote it to {}",
                source.display(),
                applied.display()
            ));
        };
        if modules.values().any(|fingerprint| !fingerprint.is_string()) {
            return Err(format!(
                "{} has a non-string module fingerprint; refusing to promote it to {}",
                source.display(),
                applied.display()
            ));
        }
    }
    fs::create_dir_all(build)
        .map_err(|error| format!("could not create {}: {error}", build.display()))?;
    let temporary = applied.with_extension("json.tmp");
    fs::write(&temporary, bytes)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, applied).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        format!(
            "could not replace {} with {}: {error}",
            applied.display(),
            temporary.display()
        )
    })
}

/// The patch-state document for an Original link: no active patch, every known module empty.
///
/// The module names come from the fixed title contract plus any keys already present in the
/// applied document, so a title with a smaller module list never gains a fabricated key that its
/// own scanner would not produce.
fn inactive_patch_state(applied: &Path) -> serde_json::Value {
    let mut names: std::collections::BTreeSet<String> = crate::setup::native_artifacts::MODULES
        .iter()
        .map(|module| (*module).to_string())
        .collect();
    if let Ok(bytes) = fs::read(applied) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let Some(modules) = value.get("modules").and_then(serde_json::Value::as_object) {
                names.extend(modules.keys().cloned());
            }
        }
    }
    let modules: serde_json::Map<String, serde_json::Value> = names
        .into_iter()
        .map(|module| (module, serde_json::Value::String(String::new())))
        .collect();
    serde_json::json!({
        "active": false,
        "modules": modules,
        "applied": Vec::<serde_json::Value>::new(),
        "unmatched": Vec::<serde_json::Value>::new(),
    })
}

/// Promote the staged M3 state and clear the mods pending flag, without proof of the link inputs.
///
/// Use this only where the caller has not verified that the executable was built from the current
/// patched ExeFS. It promotes `build/m3_pending.json` when present and, when both the pending and
/// applied documents are missing, seeds the applied state from the patched ExeFS's own state (see
/// the module docs). It never overwrites an existing applied document. The source document is
/// validated as a JSON object before the atomic replace, so a truncated or hand-edited file is an
/// error instead of a fabricated `m3_applied.json`. Nothing is created when there is no source
/// document at all; the INI line is only rewritten when it actually carries a pending value,
/// preserving unrelated sections, comments and order.
pub fn finalize_link_state(install_root: &Path) -> Result<FinalizeReport, String> {
    finalize_link_state_with(install_root, false)
}

/// [`finalize_link_state`] with the caller's proof that the executable was linked from the
/// *current* patched ExeFS (`inputs_proven`).
///
/// The native link writers recompute the lift from the patched ExeFS and refuse the manifest when
/// it differs from the recorded one, so a verified native link has this proof. Only then may an
/// existing `m3_applied.json` be reconciled with a newer patched state: without the proof it
/// records what the executable really consumed, and overwriting it would claim a rebuild that did
/// not happen.
pub fn finalize_link_state_with(
    install_root: &Path,
    inputs_proven: bool,
) -> Result<FinalizeReport, String> {
    let build = install_root.join("build");
    let pending = build.join("m3_pending.json");
    let applied = build.join("m3_applied.json");
    let mut report = FinalizeReport::default();

    if pending.is_file() {
        let bytes = fs::read(&pending)
            .map_err(|error| format!("could not read {}: {error}", pending.display()))?;
        promote_document(&build, &applied, &pending, &bytes)?;
        match fs::remove_file(&pending) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "promoted {} but could not remove {}: {error}",
                    applied.display(),
                    pending.display()
                ))
            }
        }
        report.promoted = true;
    } else if !applied.is_file() || inputs_proven {
        // The XB3 native link reads the patched ExeFS directly; no upstream
        // `prepare_patched_exefs` runs, so no pending document was staged. A verified link may
        // seed (or, when it proved the inputs, reconcile) the applied state from the state the
        // link consumed (upstream's "not changed and no applied_file" initialization).
        let patched = build.join("exefs-patched").join("m3_state.json");
        let write = !applied.is_file() || (inputs_proven && !same_document(&applied, &patched));
        if write && patched.is_file() {
            let bytes = fs::read(&patched)
                .map_err(|error| format!("could not read {}: {error}", patched.display()))?;
            promote_document(&build, &applied, &patched, &bytes)?;
            report.promoted = true;
        } else if inputs_proven && !patched.is_file() {
            // A verified native link that consumed the original ExeFS has no patch-state
            // document to promote. Record the inactive set so the Mods screen does not keep
            // reporting a rebuild for patches the executable does not contain.
            let state = inactive_patch_state(&applied);
            let current = fs::read(&applied)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
            if current.as_ref() != Some(&state) {
                let bytes = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
                promote_document(&build, &applied, &applied, &bytes)?;
                report.promoted = true;
            }
        }
    }

    let ini = install_root.join("nxrt.ini");
    if ini.is_file() {
        let mut state = read_mods_state(&ini);
        if state.pending_all || !state.pending_rebuild.is_empty() {
            state.pending_all = false;
            state.pending_rebuild.clear();
            write_mods_state(&ini, &state)?;
            report.pending_cleared = true;
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-finalize-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn promotes_pending_and_clears_the_mods_flag_without_touching_other_lines() {
        let root = temp("promote");
        write(
            &root.join("nxrt.ini"),
            "# player comment\n[system]\nlanguage = Japanese\nfps = 60\n\n[mods]\norder = UNBURGER,Other\npending_rebuild = 1\n",
        );
        write(
            &root.join("build/m3_pending.json"),
            "{\"modules\":{\"main\":\"fingerprint\"}}\n",
        );

        let report = finalize_link_state(&root).unwrap();
        assert_eq!(
            report,
            FinalizeReport {
                promoted: true,
                pending_cleared: true
            }
        );
        assert!(!root.join("build/m3_pending.json").exists());
        let applied = fs::read_to_string(root.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"fingerprint\""), "{applied}");
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(ini.contains("# player comment"), "{ini}");
        assert!(ini.contains("language = Japanese"), "{ini}");
        assert!(ini.contains("order = UNBURGER,Other"), "{ini}");
        assert!(!ini.contains("pending_rebuild = 1"), "{ini}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seeds_applied_from_the_patched_exefs_when_no_pending_was_staged() {
        // The XB3 native link reads the patched ExeFS directly, so `exefs_patch.py` wrote only
        // `build/exefs-patched/m3_state.json` and no `m3_pending.json`. A verified link must
        // still record what it consumed, or the mods snapshot reports a rebuild forever.
        let root = temp("seed-patched");
        write(
            &root.join("nxrt.ini"),
            "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\npending_rebuild = 1\n",
        );
        write(
            &root.join("build/exefs-patched/m3_state.json"),
            "{\"active\":true,\"modules\":{\"main\":\"298e1d86\"},\"applied\":[],\"unmatched\":[]}\n",
        );

        let report = finalize_link_state(&root).unwrap();
        assert_eq!(
            report,
            FinalizeReport {
                promoted: true,
                pending_cleared: true
            }
        );
        let applied = fs::read_to_string(root.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"298e1d86\""), "{applied}");
        // The shared state document is evidence, not a staging file: it stays in place.
        assert!(root.join("build/exefs-patched/m3_state.json").is_file());
        assert!(!root.join("build/m3_pending.json").exists());
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = 1"), "{ini}");
        assert!(ini.contains("language = Japanese"), "{ini}");

        // Idempotent: a second verified link must not rewrite the seed.
        let second = finalize_link_state(&root).unwrap();
        assert_eq!(second, FinalizeReport::default());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seeding_never_overwrites_an_existing_applied_state() {
        // An existing applied document records an earlier link. A newer patched state (for
        // example a patch the player enabled but did not relink) must not be silently promoted:
        // the snapshot has to report the rebuild and Setup has to relink.
        let root = temp("seed-keeps-applied");
        write(
            &root.join("build/m3_applied.json"),
            "{\"modules\":{\"main\":\"old\"}}\n",
        );
        write(
            &root.join("build/exefs-patched/m3_state.json"),
            "{\"modules\":{\"main\":\"new\"}}\n",
        );

        let report = finalize_link_state(&root).unwrap();
        assert_eq!(report, FinalizeReport::default());
        let applied = fs::read_to_string(root.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"old\""), "{applied}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_verified_original_link_records_an_inactive_patch_state() {
        // The patcher removes the staging copy when no patch is active, so an Original link has no
        // state document to promote. Without an explicit inactive set, the previous patched
        // fingerprints would make the Mods screen report a rebuild forever.
        let root = temp("original-inactive");
        write(
            &root.join("nxrt.ini"),
            "[mods]\norder = UNBURGER\npending_rebuild = 1\n",
        );
        write(
            &root.join("build/m3_applied.json"),
            "{\"active\":true,\"modules\":{\"main\":\"unburger\",\"sdk\":\"unburger\"},\"applied\":[],\"unmatched\":[]}\n",
        );

        let report = finalize_link_state_with(&root, true).unwrap();
        assert_eq!(
            report,
            FinalizeReport {
                promoted: true,
                pending_cleared: true
            }
        );
        let applied: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("build/m3_applied.json")).unwrap()).unwrap();
        assert_eq!(applied["active"], false);
        assert_eq!(applied["modules"]["main"], "");
        assert_eq!(applied["modules"]["sdk"], "");
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = 1"), "{ini}");

        // Idempotent: the same Original link does not rewrite the document.
        let second = finalize_link_state_with(&root, true).unwrap();
        assert_eq!(second, FinalizeReport::default());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unverified_original_install_does_not_fabricate_an_applied_state() {
        let root = temp("original-unverified");
        let report = finalize_link_state(&root).unwrap();
        assert_eq!(report, FinalizeReport::default());
        assert!(!root.join("build/m3_applied.json").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_patched_state_is_validated_before_it_is_seeded() {
        let root = temp("seed-invalid");
        write(
            &root.join("nxrt.ini"),
            "[mods]\norder = Patch\npending_rebuild = Patch\n",
        );
        write(
            &root.join("build/exefs-patched/m3_state.json"),
            "{\"tool\":\"abc\",\"modules\":{\"main\":\"lift-fingerprint\"}}\n",
        );

        let error = finalize_link_state(&root).unwrap_err();
        assert!(error.contains("lift-inputs"), "{error}");
        assert!(!root.join("build/m3_applied.json").exists());
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(ini.contains("pending_rebuild = Patch"), "{ini}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_verified_link_reconciles_a_stale_applied_state_with_the_patched_exefs() {
        // A patch enabled after the first link makes the patched state newer than the applied
        // document. The conservative finaliser must not claim it; a link that proved the
        // executable was rebuilt from it must reconcile, or `pending_rebuild` survives forever.
        let root = temp("reconcile");
        write(
            &root.join("nxrt.ini"),
            "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\npending_rebuild = UNBURGER\n",
        );
        write(
            &root.join("build/m3_applied.json"),
            "{\"modules\":{\"main\":\"old\"}}\n",
        );
        write(
            &root.join("build/exefs-patched/m3_state.json"),
            "{\"modules\":{\"main\":\"new\"}}\n",
        );

        // No proof: the applied document records what the old executable consumed.
        let conservative = finalize_link_state(&root).unwrap();
        assert!(!conservative.promoted);
        let applied = fs::read_to_string(root.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"old\""), "{applied}");
        // (The conservative finaliser still clears a stale pending flag; restore it so the proven
        // call below can be checked for both effects.)
        write(
            &root.join("nxrt.ini"),
            "[system]\nlanguage = Japanese\n\n[mods]\norder = UNBURGER\npending_rebuild = UNBURGER\n",
        );

        // A verified native link rebuilt from the current patched ExeFS: reconcile.
        let report = finalize_link_state_with(&root, true).unwrap();
        assert_eq!(
            report,
            FinalizeReport {
                promoted: true,
                pending_cleared: true
            }
        );
        let applied = fs::read_to_string(root.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"new\""), "{applied}");
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(!ini.contains("pending_rebuild = UNBURGER"), "{ini}");

        // Already equal: a second verified finalise is a no-op.
        assert_eq!(
            finalize_link_state_with(&root, true).unwrap(),
            FinalizeReport::default()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_verified_link_repairs_an_unreadable_applied_document() {
        let root = temp("reconcile-corrupt");
        write(&root.join("build/m3_applied.json"), "{not json");
        write(
            &root.join("build/exefs-patched/m3_state.json"),
            "{\"modules\":{\"main\":\"new\"}}\n",
        );
        let report = finalize_link_state_with(&root, true).unwrap();
        assert!(report.promoted, "{report:?}");
        let applied = fs::read_to_string(root.join("build/m3_applied.json")).unwrap();
        assert!(applied.contains("\"main\":\"new\""), "{applied}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nothing_pending_is_a_read_only_no_op() {
        let root = temp("noop");
        let ini = "# keep\n[mods]\norder = A\npending_rebuild =\n";
        write(&root.join("nxrt.ini"), ini);
        let before = fs::read(root.join("nxrt.ini")).unwrap();

        let report = finalize_link_state(&root).unwrap();
        assert_eq!(report, FinalizeReport::default());
        assert!(!root.join("build/m3_applied.json").exists());
        assert_eq!(fs::read(root.join("nxrt.ini")).unwrap(), before);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn malformed_pending_is_refused_and_leaves_the_apply_state_untouched() {
        let root = temp("malformed");
        write(
            &root.join("nxrt.ini"),
            "[mods]\norder = Patch\npending_rebuild = 1\n",
        );
        write(&root.join("build/m3_pending.json"), "{not json");

        let error = finalize_link_state(&root).unwrap_err();
        assert!(error.contains("not valid JSON"), "{error}");
        assert!(!root.join("build/m3_applied.json").exists());
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(ini.contains("pending_rebuild = 1"), "{ini}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_lift_inputs_document_is_never_promoted_as_the_m3_patch_state() {
        let root = temp("lift-not-m3");
        write(
            &root.join("nxrt.ini"),
            "[mods]\norder = Patch\npending_rebuild = Patch\n",
        );
        // Exactly the shape `native_artifacts::LiftInputs` serializes. It must not be mistaken
        // for the patch state `prepare_patched_exefs` writes.
        write(
            &root.join("build/m3_pending.json"),
            "{\"tool\":\"abc\",\"modules\":{\"main\":\"lift-fingerprint\"}}\n",
        );

        let error = finalize_link_state(&root).unwrap_err();
        assert!(error.contains("lift-inputs"), "{error}");
        assert!(!root.join("build/m3_applied.json").exists());
        assert!(root.join("build/m3_pending.json").is_file());
        let ini = fs::read_to_string(root.join("nxrt.ini")).unwrap();
        assert!(ini.contains("pending_rebuild = Patch"), "{ini}");
        let _ = fs::remove_dir_all(&root);
    }
}
