// SPDX-License-Identifier: GPL-3.0-or-later
//! Native build artifacts: runtime DLL deployment and patched-ExeFS invalidation.
//!
//! Ports two internal upstream steps that the native Linux path also needs:
//!
//! * `native.runtime_dll_deploy`: copy every `runtime/*.dll` and `*.map` beside the executable;
//!   remove only previously shipped DLLs that are no longer in `runtime/`; never touch a DLL the
//!   player added; record the shipped names in `build/install-manifest.json` (`runtime_dlls`).
//! * `native.exe_patch_recompile`: hash each ExeFS module (`main`, `sdk`, `subsdk0-3`, `rtld`)
//!   plus its sites file. A changed code patch changes the lift hash and invalidates only that
//!   module's lift/object output; the link hash changes, so Setup must relink. The plan is pure
//!   and tested; applying it removes only the stale build products.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::storage::StorageLayout;

pub const MODULES: [&str; 7] = [
    "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
];

/// Per-backend marker that a manual recompile invalidated lift/link products.
///
/// It deliberately does **not** use the name `m3_pending.json`: that file is the *shared* M3
/// patch-state document written by `prepare_patched_exefs` and promoted to `m3_applied.json` by
/// [`crate::setup::finalize::finalize_link_state`]. The manual recompile document is a
/// `LiftInputs` (`{"tool","modules"}`) with a different meaning; writing it under the M3 name
/// made a link finalize promote lift fingerprints as if they were patch fingerprints, after which
/// the mods snapshot compared two incompatible schemas and reported a rebuild forever.
pub const RECOMPILE_PENDING_FILE: &str = "recompile_pending.json";

/// The ExeFS copy the headless prefill reads. Same rule as Play and the link: the staged copy
/// only while `m3_state.json` records an active patch, otherwise the vanilla dump. Read-only.
pub fn exefs_for_prefill(install_root: &Path) -> PathBuf {
    let patched = install_root.join("build").join("exefs-patched");
    if super::exefs_input::staged_patch_is_active(install_root) && patched.join("main").is_file() {
        patched
    } else {
        install_root.join("exefs")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DllDeployReport {
    pub copied: Vec<String>,
    pub maps: Vec<String>,
    pub removed: Vec<String>,
    pub manifest_updated: bool,
    pub dry_run: bool,
}

fn manifest_path(layout: &StorageLayout) -> PathBuf {
    layout.platform.build_dir.join("install-manifest.json")
}

/// Read the previously shipped `runtime_dlls` list. A missing/invalid manifest is an empty list,
/// not an error: a fresh install still gets the DLLs.
pub fn previous_runtime_dlls(layout: &StorageLayout) -> Vec<String> {
    let text = fs::read_to_string(manifest_path(layout)).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    value
        .get("runtime_dlls")
        .and_then(|value| value.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn update_manifest(layout: &StorageLayout, dlls: &[String]) -> Result<(), String> {
    let path = manifest_path(layout);
    let text = fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let mut value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
    if !value.is_object() {
        return Err(format!("{} is not a JSON object", path.display()));
    }
    value["runtime_dlls"] = serde_json::Value::Array(
        dlls.iter()
            .map(|name| serde_json::Value::String(name.clone()))
            .collect(),
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut pretty = serde_json::to_string_pretty(&value)
        .map_err(|error| format!("could not serialize manifest: {error}"))?;
    pretty.push('\n');
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, pretty)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    fs::rename(&temporary, &path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))
}

fn files_with_extension(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .filter(|path| {
                    path.extension()
                        .and_then(|value| value.to_str())
                        .is_some_and(|value| value.eq_ignore_ascii_case(extension))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Copy the package runtime beside the exe. `layout.platform.runtime_dir` is the package's
/// `runtime/`; a checkout may point it at `third_party/.../runtime`.
pub fn deploy_runtime_dlls(
    layout: &StorageLayout,
    dry_run: bool,
) -> Result<DllDeployReport, String> {
    let runtime_dir = layout.platform.runtime_dir.clone();
    if !runtime_dir.is_dir() {
        return Err(format!(
            "runtime folder {} does not exist",
            runtime_dir.display()
        ));
    }
    let destination = layout
        .platform
        .executable
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| layout.shared.root.clone());
    let dlls = files_with_extension(&runtime_dir, "dll");
    let maps = files_with_extension(&runtime_dir, "map");
    let current: Vec<String> = dlls
        .iter()
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    let mut copied = Vec::new();
    let mut copied_maps = Vec::new();
    let mut removed = Vec::new();
    let previous = previous_runtime_dlls(layout);

    if !dry_run {
        fs::create_dir_all(&destination)
            .map_err(|error| format!("could not create {}: {error}", destination.display()))?;
    }
    for path in &dlls {
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if !dry_run {
            fs::copy(path, destination.join(&name)).map_err(|error| {
                format!("could not copy {} beside the exe: {error}", path.display())
            })?;
        }
        copied.push(name);
    }
    for path in &maps {
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        if !dry_run {
            fs::copy(path, destination.join(&name)).map_err(|error| {
                format!("could not copy {} beside the exe: {error}", path.display())
            })?;
        }
        copied_maps.push(name);
    }
    let current_lower: Vec<String> = current.iter().map(|name| name.to_lowercase()).collect();
    for old in &previous {
        if current_lower.contains(&old.to_lowercase()) {
            continue;
        }
        // Only a DLL this launcher previously shipped can be obsolete. A player-added DLL is
        // never in `previous`, so it is untouched.
        let target = destination.join(old);
        if target.is_file() {
            if !dry_run {
                fs::remove_file(&target).map_err(|error| {
                    format!("could not remove obsolete {}: {error}", target.display())
                })?;
            }
            removed.push(old.clone());
        }
    }
    if !dry_run {
        update_manifest(layout, &current)?;
    }
    Ok(DllDeployReport {
        copied,
        maps: copied_maps,
        removed,
        manifest_updated: !dry_run,
        dry_run,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LiftInputs {
    pub tool: String,
    pub modules: BTreeMap<String, String>,
}

/// O(1) content fingerprint for a multi-GB module: `"<size>:<sha256>"`, where the digest is over
/// the whole file when it is at most 256 KiB, otherwise over its first and last 64 KiB.
///
/// This is the exact upstream format (`xc2_setup.py::file_fingerprint_fast`, `:933-948`). The
/// manifest's `lift` entry is written by upstream, so a different format here would make every
/// module look stale forever.
pub fn file_fingerprint(path: &Path) -> String {
    let Ok(metadata) = fs::metadata(path) else {
        return String::new();
    };
    let size = metadata.len();
    if size <= 256 * 1024 {
        return format!("{size}:{}", sha256_of_file(path));
    }
    let mut hasher = Sha256::new();
    if let Ok(mut file) = fs::File::open(path) {
        let mut first = vec![0_u8; 64 * 1024];
        let read = file.read(&mut first).unwrap_or(0);
        hasher.update(&first[..read]);
        if file.seek(SeekFrom::Start(size - 64 * 1024)).is_ok() {
            let mut last = vec![0_u8; 64 * 1024];
            let read = file.read(&mut last).unwrap_or(0);
            hasher.update(&last[..read]);
        }
    }
    format!("{size}:{}", hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Stream a file through SHA-256. Missing/unreadable files hash as the empty digest, never block.
pub(crate) fn sha256_of_file(path: &Path) -> String {
    let mut hasher = Sha256::new();
    if let Ok(mut file) = fs::File::open(path) {
        let mut buffer = vec![0_u8; 1 << 20];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => hasher.update(&buffer[..read]),
                Err(_) => break,
            }
        }
    }
    hex(&hasher.finalize())
}

pub(crate) fn collect_python_files(root: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_python_files(&path, base, out);
        } else if path.extension().and_then(|value| value.to_str()) == Some("py") {
            if let Ok(relative) = path.strip_prefix(base) {
                out.push((
                    format!("nxrecomp/{}", relative.to_string_lossy().replace('\\', "/")),
                    path,
                ));
            }
        }
    }
}

/// Upstream's `_hash_named_files` (`xc2_setup.py:951-960`): sorted `label\0sha256\n` lines.
pub(crate) fn hash_named_files(pairs: &mut [(String, PathBuf)]) -> String {
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    for (label, path) in pairs {
        if path.is_file() {
            hasher.update(label.as_bytes());
            hasher.update(b"\0");
            hasher.update(sha256_of_file(path).as_bytes());
            hasher.update(b"\n");
        }
    }
    hex(&hasher.finalize())
}

/// The upstream `lift_inputs_hash` tool component (`xc2_setup.py:1158-1189`): the nxrecomp Python
/// sources plus the fixed package bucket. In a package `repo` is `<install>/app`.
pub(crate) fn lift_tool_hash(repo: &Path) -> String {
    const PACKAGE_BUCKET: u32 = 0x40000;
    let roots = [
        repo.join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("nxrecomp"),
        repo.join("third_party")
            .join("nxrecomp")
            .join("recomp")
            .join("nxrecomp"),
    ];
    let mut pairs = Vec::new();
    for root in roots {
        if root.is_dir() {
            collect_python_files(&root, &root, &mut pairs);
            break;
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(format!("bucket=0x{PACKAGE_BUCKET:x}\n").as_bytes());
    hasher.update(hash_named_files(&mut pairs).as_bytes());
    hex(&hasher.finalize())
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Per-module lift input hash, matching upstream `lift_inputs_hash`: module fingerprint + sites
/// file hash, plus the nxrecomp tool hash. `repo` is the payload root (`<install>/app` for a
/// package).
pub fn lift_inputs_hash(repo: &Path, exefs_dir: &Path, sites_dir: &Path) -> LiftInputs {
    let tool = lift_tool_hash(repo);
    let mut modules = BTreeMap::new();
    for module in MODULES {
        let mut hasher = Sha256::new();
        hasher.update(file_fingerprint(&exefs_dir.join(module)).as_bytes());
        hasher.update(b"\n");
        let sites = sites_dir.join(format!("sites-{module}.txt"));
        if sites.is_file() {
            match fs::read(&sites) {
                Ok(bytes) => hasher.update(sha256_bytes(&bytes).as_bytes()),
                Err(_) => hasher.update(b"unreadable"),
            }
        }
        modules.insert(
            module.to_string(),
            hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        );
    }
    LiftInputs { tool, modules }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecompilePlan {
    pub previous: Option<LiftInputs>,
    pub wanted: LiftInputs,
    /// Modules whose lift/object outputs must be removed before re-lifting.
    pub stale_modules: Vec<String>,
    /// True when the link hash changed (or a code-patch rebuild is pending), so the exe must be
    /// rebuilt after the stale modules are lifted.
    pub relink: bool,
    pub patch_pending: bool,
}

/// Compare the manifest's `lift` entry with the current patched ExeFS. Pure: no file is removed.
pub fn plan_recompile(
    layout: &StorageLayout,
    repo: &Path,
    exefs_dir: &Path,
    sites_dir: &Path,
    patch_pending: bool,
) -> Result<RecompilePlan, String> {
    let previous = previous_lift(layout)?;
    let wanted = lift_inputs_hash(repo, exefs_dir, sites_dir);
    let mut stale_modules = Vec::new();
    let tool_changed = previous
        .as_ref()
        .is_some_and(|previous| previous.tool != wanted.tool);
    for module in MODULES {
        let changed = previous
            .as_ref()
            .map(|previous| {
                tool_changed || previous.modules.get(module) != wanted.modules.get(module)
            })
            .unwrap_or(true);
        if changed {
            stale_modules.push(module.to_string());
        }
    }
    let relink = patch_pending || !stale_modules.is_empty() || previous.is_none();
    Ok(RecompilePlan {
        previous,
        wanted,
        stale_modules,
        relink,
        patch_pending,
    })
}

fn previous_lift(layout: &StorageLayout) -> Result<Option<LiftInputs>, String> {
    let path = manifest_path(layout);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
    let Some(lift) = value.get("lift") else {
        return Ok(None);
    };
    serde_json::from_value(lift.clone())
        .map(Some)
        .map_err(|error| format!("could not parse lift entry: {error}"))
}

/// Apply a plan: remove stale `build/lift/<m>`, `build/obj-zig/<m>` and the executable, then
/// record the wanted lift inputs as pending. Only build products are touched.
pub fn apply_recompile_plan(
    layout: &StorageLayout,
    plan: &RecompilePlan,
) -> Result<Vec<PathBuf>, String> {
    let mut removed = Vec::new();
    for module in &plan.stale_modules {
        for dir in [
            layout.platform.build_dir.join("lift").join(module),
            layout.platform.build_dir.join("obj-zig").join(module),
        ] {
            if dir.exists() {
                fs::remove_dir_all(&dir)
                    .map_err(|error| format!("could not remove {}: {error}", dir.display()))?;
                removed.push(dir);
            }
        }
    }
    if plan.relink && layout.platform.executable.is_file() {
        fs::remove_file(&layout.platform.executable).map_err(|error| {
            format!(
                "could not remove {}: {error}",
                layout.platform.executable.display()
            )
        })?;
        removed.push(layout.platform.executable.clone());
    }
    let pending = layout.platform.build_dir.join(RECOMPILE_PENDING_FILE);
    if let Some(parent) = pending.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&plan.wanted)
        .map_err(|error| format!("could not serialize lift inputs: {error}"))?;
    text.push('\n');
    fs::write(&pending, text)
        .map_err(|error| format!("could not write {}: {error}", pending.display()))?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-native-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn layout(root: &Path) -> StorageLayout {
        StorageLayout::proton_package(root, root.join("prefix"))
    }

    /// Minimal payload root whose nxrecomp sources feed the upstream tool hash.
    fn repo(root: &Path) -> PathBuf {
        let dir = root
            .join("app")
            .join("tools")
            .join("python")
            .join("Lib")
            .join("site-packages")
            .join("nxrecomp");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("__init__.py"), b"# nxrecomp fixture\n").unwrap();
        root.join("app")
    }

    #[test]
    fn runtime_dlls_are_copied_obsolete_shipped_dlls_removed_and_player_dlls_kept() {
        let root = temp("dll");
        let mut layout = layout(&root);
        // The package `runtime/` is separate from the install root in this fixture, so the root
        // can also hold player-added DLLs.
        layout.platform.runtime_dir = root.join("package-runtime");
        let runtime = layout.platform.runtime_dir.clone();
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&layout.platform.build_dir).unwrap();
        fs::write(runtime.join("xc2_rt.dll"), b"rt").unwrap();
        fs::write(runtime.join("avcodec-63.dll"), b"ffmpeg").unwrap();
        fs::write(runtime.join("xc2_rt.map"), b"map").unwrap();
        // Previous manifest ships old.dll, which is no longer in runtime/.
        fs::write(
            layout.platform.manifest.clone(),
            r#"{"version":3,"runtime_dlls":["xc2_rt.dll","old.dll"],"keep":true}"#,
        )
        .unwrap();
        fs::write(root.join("old.dll"), b"old").unwrap();
        fs::write(root.join("player.dll"), b"player").unwrap();

        let report = deploy_runtime_dlls(&layout, false).unwrap();
        assert_eq!(report.copied.len(), 2);
        assert_eq!(report.maps, vec!["xc2_rt.map".to_string()]);
        assert_eq!(report.removed, vec!["old.dll".to_string()]);
        assert_eq!(fs::read(root.join("xc2_rt.dll")).unwrap(), b"rt");
        assert_eq!(fs::read(root.join("avcodec-63.dll")).unwrap(), b"ffmpeg");
        assert!(!root.join("old.dll").exists());
        assert_eq!(fs::read(root.join("player.dll")).unwrap(), b"player");
        let manifest = fs::read_to_string(layout.platform.manifest).unwrap();
        assert!(manifest.contains("\"xc2_rt.dll\""));
        assert!(manifest.contains("\"avcodec-63.dll\""));
        assert!(manifest.contains("\"keep\": true"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn runtime_deploy_dry_run_writes_nothing() {
        let root = temp("dll-dry");
        let mut layout = layout(&root);
        layout.platform.runtime_dir = root.join("package-runtime");
        fs::create_dir_all(&layout.platform.runtime_dir).unwrap();
        fs::write(layout.platform.runtime_dir.join("xc2_rt.dll"), b"rt").unwrap();
        let report = deploy_runtime_dlls(&layout, true).unwrap();
        assert_eq!(report.copied, vec!["xc2_rt.dll".to_string()]);
        assert!(report.dry_run);
        assert!(!root.join("xc2_rt.dll").exists());
        assert!(!layout.platform.manifest.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn file_fingerprint_matches_upstream_size_colon_sha_format() {
        let root = temp("fingerprint");
        let small = root.join("small");
        fs::write(&small, b"abc").unwrap();
        assert_eq!(
            file_fingerprint(&small),
            format!("3:{}", sha256_bytes(b"abc"))
        );
        let big = root.join("big");
        let size = 300 * 1024;
        fs::write(&big, vec![b'x'; size]).unwrap();
        let fingerprint = file_fingerprint(&big);
        assert!(fingerprint.starts_with(&format!("{size}:")));
        assert_eq!(fingerprint.len(), format!("{size}:").len() + 64);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lift_tool_hash_covers_the_nxrecomp_sources_and_is_stable() {
        let root = temp("tool-hash");
        let payload = repo(&root);
        let first = lift_tool_hash(&payload);
        assert_eq!(first, lift_tool_hash(&payload));
        fs::write(
            payload.join("tools/python/Lib/site-packages/nxrecomp/new.py"),
            b"pass\n",
        )
        .unwrap();
        assert_ne!(lift_tool_hash(&payload), first);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lift_hash_changes_only_for_the_changed_module() {
        let root = temp("lift-hash");
        let payload = repo(&root);
        let exefs = root.join("exefs");
        let sites = root.join("sites");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&sites).unwrap();
        for module in MODULES {
            fs::write(exefs.join(module), format!("module-{module}")).unwrap();
        }
        fs::write(sites.join("sites-main.txt"), b"main-sites").unwrap();
        let first = lift_inputs_hash(&payload, &exefs, &sites);
        let same = lift_inputs_hash(&payload, &exefs, &sites);
        assert_eq!(first, same);
        // Pinned against upstream `lift_inputs_hash` (size:sha fingerprint + "\n" + sites sha).
        assert_eq!(
            first.modules["main"],
            "ef42237f50d40c1203d1b4e4d18e327b66e75a93bacb4258c3c620d3d962e258"
        );
        assert_eq!(
            first.modules["sdk"],
            "14324494db235cb425abec84f9e7355ed3261e2bd5e8d1e6f58bbbeea4d4bf0a"
        );
        fs::write(exefs.join("main"), b"patched-main").unwrap();
        let changed = lift_inputs_hash(&payload, &exefs, &sites);
        assert_eq!(
            changed.modules["main"],
            "ab2a62e1ca48e9ed40febba34a09585a667a88c0e0b2274f4960bd7285bbe41d"
        );
        assert_ne!(first.modules["main"], changed.modules["main"]);
        assert_eq!(first.modules["sdk"], changed.modules["sdk"]);
        fs::write(sites.join("sites-sdk.txt"), b"new-sites").unwrap();
        let sites_changed = lift_inputs_hash(&payload, &exefs, &sites);
        assert_ne!(changed.modules["sdk"], sites_changed.modules["sdk"]);
        assert_eq!(changed.modules["main"], sites_changed.modules["main"]);
        assert_ne!(first.modules["main"], changed.modules["main"]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recompile_plan_invalidates_stale_modules_and_relinks() {
        let root = temp("recompile");
        let layout = layout(&root);
        let payload = repo(&root);
        let exefs = root.join("patched-exefs");
        let sites = root.join("sites");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&sites).unwrap();
        for module in MODULES {
            fs::write(exefs.join(module), b"v1").unwrap();
        }
        let first = lift_inputs_hash(&payload, &exefs, &sites);
        fs::create_dir_all(&layout.platform.build_dir).unwrap();
        fs::write(
            layout.platform.manifest.clone(),
            serde_json::to_string(&serde_json::json!({"lift": first})).unwrap(),
        )
        .unwrap();
        let unchanged = plan_recompile(&layout, &payload, &exefs, &sites, false).unwrap();
        assert!(unchanged.stale_modules.is_empty());
        assert!(!unchanged.relink);

        fs::write(exefs.join("subsdk1"), b"v2").unwrap();
        let plan = plan_recompile(&layout, &payload, &exefs, &sites, false).unwrap();
        assert_eq!(plan.stale_modules, vec!["subsdk1".to_string()]);
        assert!(plan.relink);

        // Apply removes only build products and writes the pending state.
        fs::create_dir_all(layout.platform.build_dir.join("lift/subsdk1")).unwrap();
        fs::create_dir_all(layout.platform.build_dir.join("obj-zig/subsdk1")).unwrap();
        fs::write(layout.platform.executable.clone(), b"exe").unwrap();
        let removed = apply_recompile_plan(&layout, &plan).unwrap();
        assert!(removed.iter().any(|path| path.ends_with("lift/subsdk1")));
        assert!(!layout.platform.build_dir.join("lift/subsdk1").exists());
        assert!(!layout.platform.executable.exists());
        assert!(layout
            .platform
            .build_dir
            .join(RECOMPILE_PENDING_FILE)
            .is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_sites_lines_relift_only_that_module_and_relink() {
        // An upgraded payload adds hook and inline sites to `sites-main.txt`. The sites file is
        // part of that module's lift fingerprint, so the module is re-lifted and the executable
        // re-linked; the other modules keep their lift. Restoring the exact bytes restores the
        // fingerprint, so an install that did not change is never rebuilt.
        let root = temp("recompile-sites");
        let layout = layout(&root);
        let payload = repo(&root);
        let exefs = root.join("patched-exefs");
        let sites = root.join("sites");
        fs::create_dir_all(&exefs).unwrap();
        fs::create_dir_all(&sites).unwrap();
        for module in MODULES {
            fs::write(exefs.join(module), format!("module-{module}")).unwrap();
        }
        let original_sites = b"0x1000 entry\n";
        fs::write(sites.join("sites-main.txt"), original_sites).unwrap();
        let first = lift_inputs_hash(&payload, &exefs, &sites);
        fs::create_dir_all(&layout.platform.build_dir).unwrap();
        fs::write(
            layout.platform.manifest.clone(),
            serde_json::to_string(&serde_json::json!({"lift": first})).unwrap(),
        )
        .unwrap();

        let unchanged = plan_recompile(&layout, &payload, &exefs, &sites, false).unwrap();
        assert!(unchanged.stale_modules.is_empty());
        assert!(!unchanged.relink);

        fs::write(
            sites.join("sites-main.txt"),
            b"0x1000 entry\n0x8000 entryhook\n0x9000 inline\n",
        )
        .unwrap();
        let plan = plan_recompile(&layout, &payload, &exefs, &sites, false).unwrap();
        assert_eq!(plan.stale_modules, vec!["main".to_string()]);
        assert!(plan.relink);

        fs::write(sites.join("sites-main.txt"), original_sites).unwrap();
        let restored = plan_recompile(&layout, &payload, &exefs, &sites, false).unwrap();
        assert!(restored.stale_modules.is_empty());
        assert!(!restored.relink);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pending_code_patches_force_a_relink_even_when_hashes_match() {
        let root = temp("pending");
        let layout = layout(&root);
        let payload = repo(&root);
        let exefs = root.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        for module in MODULES {
            fs::write(exefs.join(module), b"v1").unwrap();
        }
        let plan = plan_recompile(&layout, &payload, &exefs, &root, true).unwrap();
        assert!(plan.patch_pending);
        assert!(plan.relink);
        assert_eq!(plan.stale_modules.len(), MODULES.len());
        let _ = fs::remove_dir_all(root);
    }
}
