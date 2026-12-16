// SPDX-License-Identifier: GPL-3.0-or-later
//! Automatic provenance records for the upstream XB2 lift step.
//!
//! The native build scripts verify generated sources against `lift-provenance.json`. For XB1,
//! XB3 and XBX the embedded lifter driver records its own regeneration proof. XB2 runs the
//! upstream engine's lift step, so the launcher snapshots the generated tree around that step
//! and persists the same schema atomically when the lift changed or created generated sources.
//! An existing complete record that still describes the current tree is left byte-identical.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::native_artifacts::sha256_of_file;

fn platform_namespace() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux-elf"
    } else if cfg!(target_os = "windows") {
        "windows-pe-coff"
    } else if cfg!(target_os = "macos") {
        "darwin-macho"
    } else {
        "generic-unknown"
    }
}

fn canonical_digest(value: &Value) -> String {
    let bytes = serde_json::to_string(value).expect("canonical value serializes");
    let mut hasher = Sha256::new();
    hasher.update(bytes.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[derive(Clone, Debug)]
pub(crate) struct ModuleSnapshot {
    pub files: Vec<(String, String)>,
    pub count: u64,
    pub digest: String,
}

#[derive(Clone, Debug)]
pub(crate) struct LiftTreeSnapshot {
    pub root_digest: String,
    pub root_files: Vec<(String, String)>,
    pub modules: BTreeMap<String, ModuleSnapshot>,
}

fn collect_files(root: &Path) -> Vec<(String, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                if let Ok(relative) = path.strip_prefix(base) {
                    let rel = relative.to_string_lossy().replace('\\', "/");
                    out.push((rel, sha256_of_file(&path)));
                }
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn inventory_digest(root_label: &str, files: &[(String, String)], include_status: bool) -> String {
    let entries: Vec<Value> = files
        .iter()
        .map(|(path, sha)| json!({"path": path, "sha256": sha}))
        .collect();
    let mut document = json!({
        "schema": "nxrt.generated-source-inventory/1",
        "platform_namespace": platform_namespace(),
        "root_label": root_label,
        "files": entries,
    });
    if include_status {
        document
            .as_object_mut()
            .expect("inventory is an object")
            .insert("status".into(), Value::String("ok".into()));
    }
    canonical_digest(&document)
}

pub(crate) fn snapshot_lift_tree(
    install_root: &Path,
    modules: &[&str],
) -> Option<LiftTreeSnapshot> {
    let generated = install_root.join("build").join("lift");
    if !generated.is_dir() {
        return None;
    }
    let root_files = collect_files(&generated);
    if root_files.is_empty() {
        return None;
    }
    let root_digest = inventory_digest("install/build/lift", &root_files, true);
    let mut module_map = BTreeMap::new();
    for module in modules {
        let module_dir = generated.join(module);
        let mut files: Vec<(String, String)> = collect_files(&module_dir)
            .into_iter()
            .filter(|(path, _)| path.ends_with(".cpp") || path.ends_with(".h"))
            .collect();
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let digest = inventory_digest(&format!("install/build/lift/{module}"), &files, false);
        module_map.insert(
            (*module).to_string(),
            ModuleSnapshot {
                count: files.len() as u64,
                files,
                digest,
            },
        );
    }
    Some(LiftTreeSnapshot {
        root_digest,
        root_files,
        modules: module_map,
    })
}

fn existing_module_statuses(
    record: &Value,
    before: Option<&LiftTreeSnapshot>,
    after: &LiftTreeSnapshot,
    modules: &[&str],
) -> BTreeMap<String, &'static str> {
    let mut statuses = BTreeMap::new();
    let existing_tree_matches_before = before.is_some_and(|snapshot| {
        record.get("complete") == Some(&Value::Bool(true))
            && record
                .pointer("/tree/sha256")
                .and_then(Value::as_str)
                .is_some_and(|digest| digest == snapshot.root_digest)
    });
    let recorded_modules = record.get("modules").and_then(Value::as_object);
    for module in modules {
        let current = after.modules.get(*module);
        let Some(current) = current else { continue };
        if let Some(entry) = recorded_modules.and_then(|map| map.get(*module)) {
            let files_list = entry
                .get("files_list")
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|item| {
                            item.get("path")
                                .and_then(Value::as_str)
                                .zip(item.get("sha256").and_then(Value::as_str))
                                .map(|(path, sha)| (path.to_string(), sha.to_string()))
                        })
                        .collect::<Vec<_>>()
                });
            let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
            if files_list.as_deref() == Some(current.files.as_slice()) {
                if status == "verified-complete" {
                    statuses.insert((*module).to_string(), "verified-complete");
                } else if status == "verified-reproduced" {
                    let proof = entry.get("proof");
                    let valid = proof.is_some_and(|proof| {
                        proof.get("lifter_invoked") == Some(&Value::String("true".into()))
                            && proof.get("lifter_regenerated")
                                == Some(&Value::String("true".into()))
                            && proof
                                .get("lifter_before")
                                .and_then(Value::as_str)
                                .is_some_and(|v| !v.is_empty())
                            && proof
                                .get("lifter_after")
                                .and_then(Value::as_str)
                                .is_some_and(|v| !v.is_empty())
                            && (proof.get("lifter_before") != proof.get("lifter_after")
                                || proof.get("forced") == Some(&Value::String("true".into())))
                    });
                    if valid {
                        statuses.insert((*module).to_string(), "verified-reproduced");
                    }
                }
            }
        }
        if !statuses.contains_key(*module) && existing_tree_matches_before {
            statuses.insert((*module).to_string(), "verified-complete");
        }
    }
    statuses
}

pub(crate) fn record_xb2_lift_provenance(
    install_root: &Path,
    before: Option<&LiftTreeSnapshot>,
    modules: &[&str],
) -> Result<bool, String> {
    let after = snapshot_lift_tree(install_root, modules).ok_or_else(|| {
        "the lift step produced no generated sources under build/lift".to_string()
    })?;
    let path = install_root
        .join("work")
        .join("native")
        .join("logs")
        .join("lift-provenance.json");
    let existing = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if let Some(record) = existing.as_ref() {
        let complete = record.get("complete") == Some(&Value::Bool(true));
        let tree_matches = record
            .pointer("/tree/sha256")
            .and_then(Value::as_str)
            .is_some_and(|digest| digest == after.root_digest);
        if complete && tree_matches {
            return Ok(false);
        }
    }
    let before_digest = before
        .map(|snapshot| snapshot.root_digest.clone())
        .unwrap_or_else(|| "absent".to_string());
    if before_digest == after.root_digest {
        return Ok(false);
    }
    let existing_statuses = existing
        .as_ref()
        .map(|record| existing_module_statuses(record, before, &after, modules))
        .unwrap_or_default();
    let proof = json!({
        "lifter_invoked": "true",
        "lifter_regenerated": "true",
        "lifter_before": before_digest,
        "lifter_after": after.root_digest,
        "forced": "false",
    });
    let mut module_entries = serde_json::Map::new();
    let mut statuses = BTreeMap::new();
    for module in modules {
        let Some(current) = after.modules.get(*module) else {
            continue;
        };
        let changed = before
            .and_then(|snapshot| snapshot.modules.get(*module))
            .map(|old| old.digest != current.digest)
            .unwrap_or(true);
        let status = if changed {
            "verified-reproduced"
        } else if let Some(status) = existing_statuses.get(*module) {
            status
        } else {
            continue;
        };
        let files_list: Vec<Value> = current
            .files
            .iter()
            .map(|(path, sha)| json!({"path": path, "sha256": sha}))
            .collect();
        let mut entry = json!({
            "status": status,
            "files": current.count,
            "sha256": current.digest,
            "files_list": files_list,
        });
        if status == "verified-reproduced" {
            entry
                .as_object_mut()
                .expect("module entry is an object")
                .insert("proof".into(), proof.clone());
        }
        module_entries.insert((*module).to_string(), entry);
        statuses.insert((*module).to_string(), status);
    }
    if statuses.len() != modules.len() || module_entries.len() != modules.len() {
        return Ok(false);
    }
    let tree_files: Vec<Value> = after
        .root_files
        .iter()
        .map(|(path, sha)| json!({"path": path, "sha256": sha}))
        .collect();
    let evidence = json!({
        "source": "launcher upstream lift step",
        "lifter_invoked": "true",
        "lifter_regenerated": "true",
        "lifter_before": before_digest,
        "lifter_after": after.root_digest,
    });
    let document = json!({
        "schema": "nxrt.lift-provenance/1",
        "title": "xc2ns2",
        "complete": true,
        "modules": Value::Object(module_entries),
        "tree": {
            "files": after.root_files.len(),
            "sha256": after.root_digest,
            "files_list": tree_files,
        },
        "evidence": evidence,
    });
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&document)
        .map_err(|error| format!("could not serialize provenance: {error}"))?;
    text.push('\n');
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, text)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-provenance-{}-{tag}-{}",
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

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn fresh_xb2_lift_records_and_reuses_provenance_atomically() {
        let root = TempDir::new("xb2");
        let rt_root = TempDir::new("xb2-rt");
        write(&root.0.join("build/lift/main/c_0000.cpp"), b"// main\n");
        write(&root.0.join("build/lift/main/c_0000.h"), b"// header\n");
        write(&root.0.join("build/lift/sdk/c_0000.cpp"), b"// sdk\n");
        let modules = ["main", "sdk"];
        assert!(snapshot_lift_tree(&root.0, &modules).is_some());
        assert!(record_xb2_lift_provenance(&root.0, None, &modules).unwrap());
        let path = root.0.join("work/native/logs/lift-provenance.json");
        let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(record["schema"], "nxrt.lift-provenance/1");
        assert_eq!(record["title"], "xc2ns2");
        assert_eq!(record["complete"], true);
        assert_eq!(record["modules"]["main"]["status"], "verified-reproduced");
        assert_eq!(
            record["modules"]["main"]["proof"]["lifter_regenerated"],
            "true"
        );
        assert_eq!(record["tree"]["files"], 3);
        let before = fs::read(&path).unwrap();
        let snapshot = snapshot_lift_tree(&root.0, &modules);
        assert!(!record_xb2_lift_provenance(&root.0, snapshot.as_ref(), &modules).unwrap());
        assert_eq!(fs::read(&path).unwrap(), before);

        let before_change = snapshot_lift_tree(&root.0, &modules);
        write(
            &root.0.join("build/lift/main/c_0000.cpp"),
            b"// changed main\n",
        );
        assert!(record_xb2_lift_provenance(&root.0, before_change.as_ref(), &modules).unwrap());
        let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(updated["modules"]["main"]["status"], "verified-reproduced");
        assert_eq!(updated["modules"]["sdk"]["status"], "verified-reproduced");
        assert_ne!(updated["tree"]["sha256"], record["tree"]["sha256"]);

        // The Python identity library used by all four build scripts accepts the record and
        // authenticates both modules on the current tree.
        let runtime_rt = rt_root.0.join("runtime-native");
        fs::create_dir_all(&runtime_rt).unwrap();
        let shared =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../runtime-native/targets/shared");
        let script = "import pathlib, sys\nsys.path.insert(0, sys.argv[1])\nimport build_identity_lib as BI\nrt = pathlib.Path(sys.argv[2])\ninstall = pathlib.Path(sys.argv[3])\nroots = BI.Roots(rt, install, None)\naudit = BI.assess_provenance(install / 'build/lift', ['main', 'sdk'], str(install / 'work/native/logs/lift-provenance.json'), roots, 'xc2ns2')\nassert audit['status'] in ('verified-complete', 'verified-reproduced'), audit\nassert all(BI.provenance_is_verified(value) for value in audit['module_status'].values()), audit\n";
        let status = std::process::Command::new("python3")
            .arg("-B")
            .arg("-c")
            .arg(script)
            .arg(shared)
            .arg(&runtime_rt)
            .arg(&root.0)
            .status()
            .expect("python3 available");
        assert!(
            status.success(),
            "Python assess_provenance rejected the Rust record"
        );
    }
}
