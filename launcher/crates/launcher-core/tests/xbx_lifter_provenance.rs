// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression for the XBX bounded-discovery lifter correction in native Windows Setup.
//!
//! The shared managed Python payload ships the earlier-corrected `nxrecomp/program.py` without the
//! XBX bounded-discovery correction. Setup applies the maintained correction to the installed
//! payload before the lift driver imports it, and its lift/link identity must reject an old lift
//! produced by the uncorrected lifter even when the package path and module inputs are otherwise
//! unchanged. The fixture uses the real public `patch_nxrecomp.py`, both pinned diffs and the
//! shared payload base file, so the test proves the patch chain, the launcher identity and the
//! scoped second lift rather than a marker or a re-read of the same manifest.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::game::GameKind;
use launcher_core::platform::manifests::{
    NoticedDigest, NoticedPath, PackageHarness, PackageLauncher, PackageNotices,
    PackagePythonPayload, PackageRuntimeSources, PackageRuntimeTitle, PackageToolchain,
    PackageWindowsRuntime, PackageZig, RuntimeNativeNotices, WindowsPackageManifest,
};
use launcher_core::platform::toolchain::sha256_bytes;
use launcher_core::setup::native_artifacts::{file_fingerprint, lift_inputs_hash};
use launcher_core::setup::native_link::{AdapterCommand, CommandOutput, CommandRunner};
use launcher_core::setup::native_windows::{
    lift_complete_at, lift_recorded_current, verify_python_payload, NativeWindowsSetup,
    WindowsSetupPaths, WINDOWS_APP_REL,
};
use launcher_core::setup::CancelToken;
use launcher_core::version::LAUNCHER_PRODUCT_VERSION;

static NEXT: AtomicU64 = AtomicU64::new(0);

const SHARED_BASE: &str = "86bdc6765b93a7f045a54ffdefd87fccae44309e74fc43b3db0ab2cca96883d8";
const SHARED_RESULT: &str = "dadfec9210eae6e1f065636779b3c849e5dec0924e8d65f0d9fbe8d79793fdb8";
const CRLF_FAILURE_HASH: &str = "870774c236ceb2087b16144cd49c1c05abb7767698edd236c4c55b9a5b9ed441";
const XCX_MODULES: [&str; 4] = ["main", "sdk", "subsdk0", "rtld"];

fn temp_dir(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-xbx-lifter-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn copy(source: &Path, destination: &Path) {
    write(destination, fs::read(source).unwrap());
}

fn sha256_file(path: &Path) -> String {
    sha256_bytes(&fs::read(path).unwrap())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn nso_module(build_id: &str, module: &str) -> Vec<u8> {
    let mut bytes = vec![0_u8; 0x100];
    bytes[..4].copy_from_slice(b"NSO0");
    for index in 0..20 {
        bytes[0x40 + index] =
            u8::from_str_radix(&build_id[index * 2..index * 2 + 2], 16).unwrap_or(0);
    }
    bytes.extend_from_slice(module.as_bytes());
    bytes
}

fn write_exefs(install: &Path, game: GameKind) {
    let profile = game.profile();
    for module in profile.modules {
        let build_id = profile
            .module_build_id(module)
            .unwrap_or_else(|| profile.main_build_id());
        write(
            &install.join("exefs").join(module),
            nso_module(build_id, module),
        );
    }
}

fn write_sites(directory: &Path, modules: &[&str]) {
    for module in modules {
        let text = if *module == "main" {
            "0x1000 main-hook v1\n".to_string()
        } else {
            format!("0x2000 {module}-site v1\n")
        };
        write(&directory.join(format!("sites-{module}.txt")), text);
    }
}

/// Write the public XBX correction files into the portable package's runtime source closure.
fn write_package_correction(package_root: &Path) {
    let repo = repo_root();
    let native = package_root.join("share/runtime-native/targets/xcxns2/native");
    write_sites(&native.join("sites"), &XCX_MODULES);
    copy(
        &repo.join("runtime-native/targets/xcxns2/native/games/xcxns2/config.py"),
        &native.join("games/xcxns2/config.py"),
    );
    copy(
        &repo.join("runtime-native/targets/xcxns2/native/patch_nxrecomp.py"),
        &native.join("patch_nxrecomp.py"),
    );
    for diff in [
        "nxrecomp-bounded-discovery.diff",
        "nxrecomp-bounded-discovery-shared.diff",
    ] {
        copy(
            &repo
                .join("runtime-native/targets/xcxns2/native/patches")
                .join(diff),
            &native.join("patches").join(diff),
        );
    }
    copy(
        &repo.join("runtime-native/targets/xc2ns2/native/apply_upstream_patch.py"),
        &package_root.join("share/runtime-native/targets/xc2ns2/native/apply_upstream_patch.py"),
    );
}

fn build_app_payload(app: &Path, program: &[u8]) -> PackagePythonPayload {
    let package = app.join("tools/python/Lib/site-packages/nxrecomp");
    write(&package.join("program.py"), program);
    write(&package.join("__init__.py"), b"# nxrecomp\n");
    let files = [
        (
            "tools/python/Lib/site-packages/nxrecomp/__init__.py".to_string(),
            b"# nxrecomp\n".to_vec(),
        ),
        (
            "tools/python/Lib/site-packages/nxrecomp/program.py".to_string(),
            program.to_vec(),
        ),
    ];
    let manifest_files: Vec<serde_json::Value> = files
        .iter()
        .map(|(path, bytes)| {
            serde_json::json!({
                "path": path,
                "size": bytes.len() as u64,
                "sha256": sha256_bytes(bytes),
            })
        })
        .collect();
    let total: u64 = files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    let manifest = serde_json::json!({
        "schema": 1,
        "kind": "managed-python-payload",
        "version": "3.13.18",
        "platform": "windows-x86_64",
        "machine": "x86_64",
        "bits": 64,
        "abi": "cp313-win_amd64",
        "files": manifest_files,
        "file_count": files.len(),
        "total_bytes": total,
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    write(&app.join("manifest.json"), &manifest_bytes);
    let manifest_sha256 = sha256_bytes(&manifest_bytes);
    let mut rows: Vec<(String, String)> = files
        .iter()
        .map(|(path, bytes)| (path.clone(), sha256_bytes(bytes)))
        .collect();
    rows.push(("manifest.json".to_string(), manifest_sha256.clone()));
    rows.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    let mut text = String::new();
    for (path, digest) in rows {
        text.push_str(&format!("{digest}  {path}\n"));
    }
    PackagePythonPayload {
        version: "3.13.18".into(),
        abi: "cp313-win_amd64".into(),
        archive: "share/python-payload/python-payload-win-x64-3.13.18.zip".into(),
        archive_sha256: "0".repeat(64),
        archive_size: 1,
        manifest: "share/python-payload/manifest.json".into(),
        manifest_sha256,
        tree_digest: sha256_bytes(text.as_bytes()),
        licenses_digest: "0".repeat(64),
    }
}

/// Add the verified payload archive beside the package manifest so a CRLF-corrupted app tree can
/// be re-extracted exactly as the next Setup does for the failed Windows install.
fn build_app_payload_with_archive(
    package_root: &Path,
    app: &Path,
    program: &[u8],
) -> PackagePythonPayload {
    let mut payload = build_app_payload(app, program);
    let manifest_bytes = fs::read(app.join("manifest.json")).unwrap();
    let archive = package_root.join(&payload.archive);
    write(&package_root.join(&payload.manifest), &manifest_bytes);
    let file = fs::File::create(&archive).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    for (rel, bytes) in [
        (
            "tools/python/Lib/site-packages/nxrecomp/__init__.py",
            b"# nxrecomp\n".to_vec(),
        ),
        (
            "tools/python/Lib/site-packages/nxrecomp/program.py",
            program.to_vec(),
        ),
        ("manifest.json", manifest_bytes),
    ] {
        writer
            .start_file(format!("python-payload-win-x64-3.13.18/{rel}"), options)
            .unwrap();
        writer.write_all(&bytes).unwrap();
    }
    writer.finish().unwrap();
    let archive_bytes = fs::read(&archive).unwrap();
    payload.archive_sha256 = sha256_bytes(&archive_bytes);
    payload.archive_size = archive_bytes.len() as u64;
    payload
}

/// Run the real public patcher once to produce the canonical combined program bytes for a fixture.
fn canonical_shared_result_bytes(work: &Path) -> Vec<u8> {
    let package_root = work.join("canonical-package");
    write_package_correction(&package_root);
    let package = work.join("canonical-nxrecomp");
    fs::create_dir_all(&package).unwrap();
    let fixture = repo_root()
        .join("runtime-native/targets/xcxns2/native/tests/fixtures/nxrecomp-program-shared.py");
    copy(&fixture, &package.join("program.py"));
    let output = Command::new("python3")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .arg("-B")
        .arg(package_root.join("share/runtime-native/targets/xcxns2/native/patch_nxrecomp.py"))
        .arg("--apply")
        .arg("--package")
        .arg(&package)
        .output()
        .expect("host python runner for canonical fixture");
    assert!(
        output.status.success(),
        "canonical patcher failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = fs::read(package.join("program.py")).unwrap();
    assert_eq!(sha256_bytes(&bytes), SHARED_RESULT);
    bytes
}

fn package_manifest(payload: PackagePythonPayload) -> WindowsPackageManifest {
    let mut titles = BTreeMap::new();
    for prefix in ["xc2", "xc3", "xc1", "xcx"] {
        titles.insert(
            prefix.to_string(),
            PackageRuntimeTitle {
                dll: format!("share/windows-runtime/{prefix}_rt.dll"),
                import_lib: format!("share/windows-runtime/{prefix}_rt.lib"),
                map: format!("share/windows-runtime/{prefix}_rt.map"),
                dll_sha256: "1".repeat(64),
                import_lib_sha256: "2".repeat(64),
                map_sha256: "3".repeat(64),
            },
        );
    }
    WindowsPackageManifest {
        schema: 1,
        version: LAUNCHER_PRODUCT_VERSION.into(),
        platform: "windows-x86_64".into(),
        launcher: PackageLauncher {
            path: "xenoblade-launcher.exe".into(),
            sha256: "4".repeat(64),
        },
        shader_harness: PackageHarness {
            version: "0.3.6-p18".into(),
            contract: 1,
            archive: "share/shader-harness/spirv-harness-win-x64-0.3.6-p18.zip".into(),
            archive_sha256: "5".repeat(64),
            manifest: "share/shader-harness/manifest.json".into(),
            manifest_sha256: "6".repeat(64),
            source_digest: "7".repeat(64),
            runtime_identifier: "win-x64".into(),
            executable: "spirv_harness.exe".into(),
        },
        runtime_sources: PackageRuntimeSources {
            path: "share/runtime-native".into(),
            digest: "8".repeat(64),
        },
        windows_runtime: PackageWindowsRuntime {
            abi_version: 3,
            titles,
        },
        notices: PackageNotices {
            license: NoticedPath {
                path: "licenses/LICENSE".into(),
                sha256: "9".repeat(64),
            },
            third_party: NoticedPath {
                path: "licenses/THIRD_PARTY_NOTICES.md".into(),
                sha256: "a".repeat(64),
            },
            shader_harness_licenses: NoticedDigest {
                path: "licenses/shader-harness".into(),
                digest: "b".repeat(64),
            },
            runtime_native: RuntimeNativeNotices {
                license: "licenses/runtime-native/LICENSE".into(),
                third_party: "licenses/runtime-native/THIRD_PARTY_NOTICES.md".into(),
                codec_notices: "licenses/runtime-native/CODECS_NOTE.md".into(),
            },
        },
        python_payload: Some(payload),
        toolchain: Some(PackageToolchain {
            zig: PackageZig {
                version: "0.17.0".into(),
                archive: "share/toolchain/zig-x86_64-windows-0.17.0.zip".into(),
                archive_sha256: "c".repeat(64),
                archive_size: 1,
                license: "licenses/zig-LICENSE".into(),
            },
        }),
    }
}

fn package_python_files(package: &Path) -> Vec<(String, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "py")
            {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, sha256_file(&path)));
            }
        }
    }
    let mut out = Vec::new();
    walk(package, package, &mut out);
    out.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    out
}

fn lifter_fingerprint(package: &Path) -> String {
    let mut hasher = Vec::new();
    for (rel, digest) in package_python_files(package) {
        hasher.extend_from_slice(rel.as_bytes());
        hasher.push(0);
        hasher.extend_from_slice(digest.as_bytes());
        hasher.push(b'\n');
    }
    sha256_bytes(&hasher)
}

fn lifted_input(exefs: &Path, sites: &Path, module: &str) -> String {
    let mut text = file_fingerprint(&exefs.join(module));
    text.push('\n');
    let site_file = sites.join(format!("sites-{module}.txt"));
    if site_file.is_file() {
        text.push_str(&sha256_file(&site_file));
    }
    sha256_bytes(text.as_bytes())
}

fn write_lift_record(install: &Path, package: &Path, exefs: &Path, sites: &Path) -> Vec<String> {
    let records_path = install.join("work/native-windows/state/lift-records.json");
    let previous: serde_json::Value = fs::read(&records_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let previous_modules = previous
        .get("modules")
        .and_then(|value| value.as_object())
        .cloned()
        .unwrap_or_default();
    let lifter = lifter_fingerprint(package);
    let same_lifter =
        previous.get("lifter").and_then(|value| value.as_str()) == Some(lifter.as_str());
    let mut modules = serde_json::Map::new();
    let mut newly_lifted = Vec::new();
    for module in XCX_MODULES {
        let want = lifted_input(exefs, sites, module);
        let module_dir = install.join("build/lift").join(module);
        let source = module_dir.join(format!("module_{module}.cpp"));
        let prior_input = previous_modules
            .get(module)
            .and_then(|value| value.get("input"))
            .and_then(|value| value.as_str());
        let reusable = source.is_file() && same_lifter && prior_input == Some(want.as_str());
        if reusable {
            modules.insert(
                module.to_string(),
                serde_json::json!({"reused": true, "input": want}),
            );
            continue;
        }
        let marker = if module == "main" {
            format!("// bounded-discovery lift lifter={lifter} input={want}\n")
        } else {
            format!("// lifted {module} lifter={lifter} input={want}\n")
        };
        write(&source, marker.as_bytes());
        if module == "main" {
            write(
                &module_dir.join("c_0051.cpp"),
                format!("// bounded c_0051.cpp lifter={lifter}\n").as_bytes(),
            );
        }
        modules.insert(
            module.to_string(),
            serde_json::json!({"reused": false, "input": want}),
        );
        newly_lifted.push(module.to_string());
    }
    write_json_value(
        &records_path,
        &serde_json::json!({
            "producer": "launcher/windows_lift.py",
            "bucket": "0x40000",
            "game": "xcxns2",
            "lifter": lifter,
            "modules": modules,
        }),
    );
    newly_lifted
}

fn write_json_value(path: &Path, value: &serde_json::Value) {
    let mut text = serde_json::to_string_pretty(value).unwrap();
    text.push('\n');
    write(path, text);
}

struct LiftRunner {
    calls: RefCell<Vec<AdapterCommand>>,
    newly_lifted: RefCell<Vec<String>>,
    imported_lifter: RefCell<Vec<String>>,
    imported_config: RefCell<Vec<String>>,
    patch_calls: Cell<usize>,
}

impl LiftRunner {
    fn new() -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            newly_lifted: RefCell::new(Vec::new()),
            imported_lifter: RefCell::new(Vec::new()),
            imported_config: RefCell::new(Vec::new()),
            patch_calls: Cell::new(0),
        }
    }
}

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&path, &target);
        } else {
            copy(&path, &target);
        }
    }
}

fn write_import_source_marker(install: &Path) {
    let resolved = fs::canonicalize(install).unwrap_or_else(|_| install.to_path_buf());
    let package = resolved
        .join(WINDOWS_APP_REL)
        .join("tools/python/Lib/site-packages/nxrecomp");
    let games = package.parent().unwrap().join("games");
    write_json_value(
        &resolved
            .join("work/native-windows/python-import")
            .join(".source.json"),
        &serde_json::json!({
            "nxrecomp": package.to_string_lossy().to_string(),
            "games": games.to_string_lossy().to_string(),
        }),
    );
}

impl CommandRunner for LiftRunner {
    fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
        self.calls.borrow_mut().push(command.clone());
        if command
            .args
            .iter()
            .any(|arg| arg.ends_with("patch_nxrecomp.py"))
        {
            self.patch_calls.set(self.patch_calls.get() + 1);
            // Run the real staged patch script with the host interpreter. The fixture uses the
            // real public script, pinned diffs and shared payload program file.
            let script = command.args.first().cloned().unwrap_or_default();
            let mut child = Command::new("python3");
            child.env("PYTHONDONTWRITEBYTECODE", "1");
            child.arg("-B").arg(&script).args(&command.args[1..]);
            let output = child.output().map_err(|error| error.to_string())?;
            return Ok(CommandOutput {
                status: output.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        if command
            .args
            .iter()
            .any(|arg| arg.ends_with("windows_lift.py"))
        {
            let arg_after = |name: &str| {
                command
                    .args
                    .windows(2)
                    .find(|pair| pair[0] == name)
                    .map(|pair| pair[1].clone())
            };
            let install = PathBuf::from(arg_after("--install").unwrap());
            let exefs = PathBuf::from(arg_after("--exefs").unwrap());
            let sites = PathBuf::from(arg_after("--sites").unwrap());
            let game = arg_after("--game").unwrap_or_default();
            let game_dir = match game.as_str() {
                "xb2" => "xc2ns2",
                "xb3" => "xc3ns2",
                "xb1" => "xc1de",
                "xbx" => "xcxns2",
                other => panic!("unexpected lift game {other:?}"),
            };
            let app = install.join(WINDOWS_APP_REL);
            let site_packages = app.join("tools/python/Lib/site-packages");
            let package = site_packages.join("nxrecomp");
            let driver_script = command
                .args
                .iter()
                .find(|arg| arg.ends_with("windows_lift.py"))
                .cloned()
                .unwrap();
            let resolved_install = fs::canonicalize(&install).unwrap_or_else(|_| install.clone());
            let resolved_package = resolved_install
                .join(WINDOWS_APP_REL)
                .join("tools/python/Lib/site-packages/nxrecomp");
            // Run the real driver's `import_root` with directory links unavailable, as on a
            // Windows host without link privilege. It copies the payload package and games
            // directory and reuses that copy while the recorded source paths stay the same.
            let output = Command::new("python3")
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .arg("-B")
                .arg("-c")
                .arg(
                    "import importlib.util, os, sys\n\
from pathlib import Path\n\
script, package, install = map(Path, sys.argv[1:4])\n\
def unavailable(*_args, **_kwargs): raise OSError('directory links are unavailable in this fixture')\n\
os.symlink = unavailable\n\
spec = importlib.util.spec_from_file_location('windows_lift_fixture', script)\n\
module = importlib.util.module_from_spec(spec)\n\
assert spec.loader is not None\n\
spec.loader.exec_module(module)\n\
module.import_root(package, install)\n",
                )
                .arg(&driver_script)
                .arg(&resolved_package)
                .arg(&resolved_install)
                .output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Ok(CommandOutput {
                    status: output.status.code().unwrap_or(1),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                });
            }
            let import_root = resolved_install.join("work/native-windows/python-import");
            self.imported_lifter
                .borrow_mut()
                .push(sha256_file(&import_root.join("nxrecomp/program.py")));
            self.imported_config.borrow_mut().push(sha256_file(
                &import_root.join("games").join(game_dir).join("config.py"),
            ));
            let newly = write_lift_record(&install, &package, &exefs, &sites);
            self.newly_lifted.borrow_mut().extend(newly);
            return Ok(CommandOutput {
                status: 0,
                stdout: "LIFT_OK\n".into(),
                stderr: String::new(),
            });
        }
        Ok(CommandOutput {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn old_lift_manifest(install: &Path, app: &Path, exefs: &Path, sites: &Path) {
    let old = lift_inputs_hash(app, exefs, sites);
    write_json_value(
        &install.join("build/install-manifest.json"),
        &serde_json::json!({"version": 1, "lift": old}),
    );
    write_json_value(
        &install.join("work/native-windows/state/lift.json"),
        &serde_json::to_value(&old).unwrap(),
    );
}

fn setup_fixture(
    root: &Path,
    game: GameKind,
) -> (
    PathBuf,
    PathBuf,
    WindowsPackageManifest,
    PackagePythonPayload,
) {
    let package_root = root.join("package");
    let install = root.join("install");
    fs::create_dir_all(package_root.join("share/runtime-native/targets")).unwrap();
    fs::create_dir_all(&install).unwrap();
    write_exefs(&install, game);
    write_package_correction(&package_root);
    let app = install.join(WINDOWS_APP_REL);
    let fixture = repo_root()
        .join("runtime-native/targets/xcxns2/native/tests/fixtures/nxrecomp-program-shared.py");
    let program = fs::read(&fixture).unwrap();
    let payload = build_app_payload(&app, &program);
    let manifest = package_manifest(payload.clone());
    write_json_value(
        &package_root.join("manifest.json"),
        &serde_json::to_value(&manifest).unwrap(),
    );
    // The old install has the same ExeFS and sites, and the app's lifter is the uncorrected
    // shared payload. Its recorded lift entry came from the old raw-package tool formula.
    let sites = app.join("xc2/sites");
    write_sites(&sites, game.profile().modules);
    let exefs = install.join("exefs");
    old_lift_manifest(&install, &app, &exefs, &sites);
    let old_records = install.join("work/native-windows/state/lift-records.json");
    write_json_value(
        &old_records,
        &serde_json::json!({
            "producer": "launcher/windows_lift.py",
            "bucket": "0x40000",
            "game": match game {
                GameKind::Xcx => "xcxns2",
                _ => "xc2ns2",
            },
            "lifter": lifter_fingerprint(&app.join("tools/python/Lib/site-packages/nxrecomp")),
            "modules": game.profile().modules.iter().map(|module| {
                (
                    (*module).to_string(),
                    serde_json::json!({
                        "reused": false,
                        "input": lifted_input(&exefs, &sites, module),
                    }),
                )
            }).collect::<serde_json::Map<String, serde_json::Value>>(),
        }),
    );
    let lift_root = install.join("build/lift");
    for module in game.profile().modules {
        let dir = lift_root.join(module);
        write(
            &dir.join(format!("module_{module}.cpp")),
            b"// generated by the uncorrected lifter\n",
        );
        if *module == "main" {
            write(
                &dir.join("c_0051.cpp"),
                b"// generated by the uncorrected lifter\n",
            );
        }
    }
    (package_root, install, manifest, payload)
}

#[test]
fn old_uncorrected_xbx_install_is_refused_and_corrected_with_real_patch_chain() {
    let root = temp_dir("migration");
    let (package_root, install, manifest, payload) = setup_fixture(&root, GameKind::Xcx);
    let app = install.join(WINDOWS_APP_REL);
    let program = app.join("tools/python/Lib/site-packages/nxrecomp/program.py");

    assert_eq!(
        sha256_file(&program),
        SHARED_BASE,
        "fixture starts at the shared base"
    );
    let old_lift: serde_json::Value = {
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(install.join("build/install-manifest.json")).unwrap())
                .unwrap();
        manifest["lift"].clone()
    };
    assert!(
        !lift_complete_at(&install, GameKind::Xcx, Some(&package_root)),
        "a lift produced by the uncorrected lifter is not accepted under the corrected tool identity"
    );
    assert!(!lift_recorded_current(&install, GameKind::Xcx));

    // A previous Setup on a host without directory-link privilege left a copied, uncorrected
    // lifter in `python-import` at the same source path. The corrected Setup must not let the
    // driver import that copy.
    let stale_import = install.join("work/native-windows/python-import/nxrecomp");
    copy_tree(
        &app.join("tools/python/Lib/site-packages/nxrecomp"),
        &stale_import,
    );
    assert_eq!(sha256_file(&stale_import.join("program.py")), SHARED_BASE);

    let runner = LiftRunner::new();
    let engine = NativeWindowsSetup {
        runner: &runner,
        paths: WindowsSetupPaths::new(&install, &package_root),
        package: manifest.clone(),
        game: GameKind::Xcx,
        jobs: 2,
        jobs_reason: String::new(),
    };
    let cancel = CancelToken::new();
    let mut log = Vec::new();
    engine
        .lift(&cancel, &mut log)
        .unwrap_or_else(|error| panic!("lift failed: {error}\n{}", String::from_utf8_lossy(&log)));

    assert_eq!(
        runner.patch_calls.get(),
        1,
        "the real patch script runs once"
    );
    assert_eq!(
        sha256_file(&program),
        SHARED_RESULT,
        "the installed lifter is corrected"
    );
    assert_eq!(
        runner.imported_lifter.borrow().as_slice(),
        &[SHARED_RESULT.to_string()],
        "the lift imports the corrected lifter, not the stale copied program"
    );
    assert_eq!(
        sha256_file(&install.join("work/native-windows/python-import/nxrecomp/program.py")),
        SHARED_RESULT
    );
    verify_python_payload(&app, &payload).expect("the patched payload still verifies");
    let all_lifted: Vec<String> = XCX_MODULES
        .iter()
        .map(|module| module.to_string())
        .collect();
    assert_eq!(
        runner.newly_lifted.borrow().as_slice(),
        all_lifted.as_slice(),
        "a changed lifter relifts all four XBX modules; no uncorrected record is reused"
    );
    let main_source = fs::read_to_string(install.join("build/lift/main/module_main.cpp")).unwrap();
    assert!(main_source.contains(&lifter_fingerprint(
        &app.join("tools/python/Lib/site-packages/nxrecomp")
    )));
    assert!(main_source.contains("bounded-discovery"), "{main_source}");
    assert_eq!(
        fs::read_to_string(install.join("build/lift/main/c_0051.cpp")).unwrap(),
        format!(
            "// bounded c_0051.cpp lifter={}\n",
            lifter_fingerprint(&app.join("tools/python/Lib/site-packages/nxrecomp"))
        )
    );
    assert!(lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));
    assert!(lift_recorded_current(&install, GameKind::Xcx));
    let new_lift: serde_json::Value = {
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(install.join("build/install-manifest.json")).unwrap())
                .unwrap();
        manifest["lift"].clone()
    };
    assert_ne!(
        new_lift["tool"], old_lift["tool"],
        "the corrected lifter replaces the raw uncorrected tool identity"
    );

    // A site-list change after the correction reuses the corrected lifter and relifts only the
    // module whose input changed. The patch script is not run again and the other modules' files
    // stay untouched.
    let sites_main =
        package_root.join("share/runtime-native/targets/xcxns2/native/sites/sites-main.txt");
    write(&sites_main, "0x1000 main-hook v2\n0x9000 inline v2\n");
    let sdk_before = fs::read(install.join("build/lift/sdk/module_sdk.cpp")).unwrap();
    runner.newly_lifted.borrow_mut().clear();
    let mut second_log = Vec::new();
    engine
        .lift(&cancel, &mut second_log)
        .unwrap_or_else(|error| {
            panic!(
                "second lift failed: {error}\n{}",
                String::from_utf8_lossy(&second_log)
            )
        });
    assert_eq!(
        runner.patch_calls.get(),
        1,
        "an already-corrected lifter is not re-patched"
    );
    assert_eq!(
        runner.newly_lifted.borrow().as_slice(),
        &["main".to_string()],
        "only the module with the changed site list is relifted"
    );
    assert_eq!(
        fs::read(install.join("build/lift/sdk/module_sdk.cpp")).unwrap(),
        sdk_before,
        "unaffected module output stays byte-identical"
    );
    assert_eq!(
        runner.imported_lifter.borrow().as_slice(),
        &[SHARED_RESULT.to_string(), SHARED_RESULT.to_string()],
        "the corrected imported lifter is reused without re-copying on the next lift"
    );
    assert!(lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn windows_crlf_failed_correction_is_re_extracted_and_recovered_by_next_setup() {
    let root = temp_dir("crlf-recovery");
    let (package_root, install, mut manifest, _old_payload) = setup_fixture(&root, GameKind::Xcx);
    let app = install.join(WINDOWS_APP_REL);
    let program = app.join("tools/python/Lib/site-packages/nxrecomp/program.py");
    let fixture = repo_root()
        .join("runtime-native/targets/xcxns2/native/tests/fixtures/nxrecomp-program-shared.py");
    let base = fs::read(&fixture).unwrap();
    let payload = build_app_payload_with_archive(&package_root, &app, &base);
    manifest.python_payload = Some(payload.clone());
    write_json_value(
        &package_root.join("manifest.json"),
        &serde_json::to_value(&manifest).unwrap(),
    );

    let canonical = canonical_shared_result_bytes(&root);
    let mut crlf = Vec::with_capacity(canonical.len() + canonical.len() / 40);
    for byte in &canonical {
        if *byte == b'\n' {
            crlf.extend_from_slice(b"\r\n");
        } else {
            crlf.push(*byte);
        }
    }
    assert_eq!(
        sha256_bytes(&crlf),
        CRLF_FAILURE_HASH,
        "the CRLF result hash is the canonical LF bytes with translated newlines"
    );
    write(&program, &crlf);

    // Reproduce the failed Windows state: CRLF program.py, the marker the old patcher wrote, and
    // an older copied import cache at the same source path.
    let stale_marker = app
        .join("tools/python/Lib/site-packages")
        .join(".nxrecomp-patch.json");
    write(
        &stale_marker,
        b"{\r\n  \"correction\": \"nxrecomp-bounded-discovery-shared\"\r\n}\r\n",
    );
    let stale_import = install
        .join("work/native-windows/python-import")
        .join("nxrecomp");
    write(&stale_import.join("program.py"), &crlf);
    write(&stale_import.join("__init__.py"), b"# nxrecomp\n");

    let error = verify_python_payload(&app, &payload)
        .expect_err("the CRLF result is not a pinned canonical payload state");
    assert!(error.contains("program.py"), "{error}");
    assert_eq!(sha256_file(&program), CRLF_FAILURE_HASH);
    assert!(
        !lift_complete_at(&install, GameKind::Xcx, Some(&package_root)),
        "the failed CRLF state is not a complete lift"
    );

    let runner = LiftRunner::new();
    let engine = NativeWindowsSetup {
        runner: &runner,
        paths: WindowsSetupPaths::new(&install, &package_root),
        package: manifest.clone(),
        game: GameKind::Xcx,
        jobs: 2,
        jobs_reason: String::new(),
    };
    let cancel = CancelToken::new();
    let mut log = Vec::new();
    engine.lift(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "recovery lift failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    let recovery_log = String::from_utf8_lossy(&log).into_owned();
    assert!(
        recovery_log.contains("installing the managed Python"),
        "Setup re-extracts the verified payload when the CRLF result fails verification:\n{recovery_log}"
    );
    assert_eq!(runner.patch_calls.get(), 1, "the fixed patcher runs once");
    assert_eq!(sha256_file(&program), SHARED_RESULT);
    assert_eq!(fs::read(&program).unwrap(), canonical);
    assert!(
        !fs::read(&program)
            .unwrap()
            .windows(2)
            .any(|pair| pair == b"\r\n"),
        "the recovered installed program is canonical LF bytes"
    );
    verify_python_payload(&app, &payload).expect("the recovered payload verifies");
    let marker_bytes = fs::read(&stale_marker).unwrap();
    assert!(
        !marker_bytes.windows(2).any(|pair| pair == b"\r\n"),
        "the replaced marker is canonical LF bytes"
    );
    let marker_text = String::from_utf8_lossy(&marker_bytes).into_owned();
    assert!(marker_text.contains(SHARED_RESULT), "{marker_text}");
    assert!(
        marker_text.contains("nxrecomp-bounded-discovery-shared"),
        "{marker_text}"
    );
    assert_eq!(
        runner.imported_lifter.borrow().as_slice(),
        &[SHARED_RESULT.to_string()],
        "the stale copied import cache is discarded and the corrected lifter is imported"
    );
    assert_eq!(
        sha256_file(&install.join("work/native-windows/python-import/nxrecomp/program.py")),
        SHARED_RESULT
    );
    assert_eq!(
        runner.newly_lifted.borrow().len(),
        XCX_MODULES.len(),
        "the corrected lifter relifts all four modules instead of reusing the old lift"
    );
    assert!(lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));

    // The following Setup reuses the re-extracted and corrected payload, skips the patch and
    // keeps the canonical imported package without re-running the lifter.
    runner.newly_lifted.borrow_mut().clear();
    runner.imported_lifter.borrow_mut().clear();
    let mut second_log = Vec::new();
    engine
        .lift(&cancel, &mut second_log)
        .unwrap_or_else(|error| {
            panic!(
                "second recovered lift failed: {error}\n{}",
                String::from_utf8_lossy(&second_log)
            )
        });
    let second_text = String::from_utf8_lossy(&second_log).into_owned();
    assert!(second_text.contains("already installed"), "{second_text}");
    assert!(second_text.contains("already present"), "{second_text}");
    assert_eq!(
        runner.patch_calls.get(),
        1,
        "already-corrected lifter is not re-patched"
    );
    assert!(
        runner.newly_lifted.borrow().is_empty(),
        "the recovered lift records are reused on the next Setup"
    );
    assert_eq!(
        runner.imported_lifter.borrow().as_slice(),
        &[SHARED_RESULT.to_string()],
        "the canonical copied import cache is kept"
    );
    assert_eq!(sha256_file(&program), SHARED_RESULT);
    verify_python_payload(&app, &payload).expect("the recovered payload still verifies");
    assert!(lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn stale_copied_program_and_game_config_are_refreshed_then_reused() {
    let root = temp_dir("config-copy");
    let (package_root, install, manifest, payload) = setup_fixture(&root, GameKind::Xcx);
    let app = install.join(WINDOWS_APP_REL);
    let site_packages = app.join("tools/python/Lib/site-packages");
    let package = site_packages.join("nxrecomp");
    let program = package.join("program.py");
    let app_config = site_packages.join("games/xcxns2/config.py");
    let package_config =
        package_root.join("share/runtime-native/targets/xcxns2/native/games/xcxns2/config.py");
    let current_config = fs::read(&package_config).unwrap();
    let stale_config = b"# stale copied game config\n".to_vec();
    assert_ne!(current_config, stale_config);
    write(&app_config, &stale_config);

    let import_root = install.join("work/native-windows/python-import");
    let stale_nxrecomp = import_root.join("nxrecomp");
    write(
        &stale_nxrecomp.join("program.py"),
        b"# stale copied uncorrected program\n",
    );
    write(&stale_nxrecomp.join("__init__.py"), b"# stale init\n");
    write(&stale_nxrecomp.join("stale-only.txt"), b"stale\n");
    let stale_games = import_root.join("games");
    write(&stale_games.join("xcxns2/config.py"), &stale_config);
    write_import_source_marker(&install);

    let old_main = fs::read(install.join("build/lift/main/module_main.cpp")).unwrap();
    let old_lift: serde_json::Value = {
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(install.join("build/install-manifest.json")).unwrap())
                .unwrap();
        manifest["lift"].clone()
    };
    assert!(!lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));

    let runner = LiftRunner::new();
    let engine = NativeWindowsSetup {
        runner: &runner,
        paths: WindowsSetupPaths::new(&install, &package_root),
        package: manifest.clone(),
        game: GameKind::Xcx,
        jobs: 2,
        jobs_reason: String::new(),
    };
    let cancel = CancelToken::new();
    let mut log = Vec::new();
    engine.lift(&cancel, &mut log).unwrap_or_else(|error| {
        panic!(
            "config-copy lift failed: {error}\n{}",
            String::from_utf8_lossy(&log)
        )
    });
    let log_text = String::from_utf8_lossy(&log).into_owned();
    assert_eq!(
        log_text
            .matches("removing stale copied Python import cache")
            .count(),
        2,
        "the stale copied package and games trees are removed before the driver:\n{log_text}"
    );
    assert!(
        log_text.contains(&stale_nxrecomp.display().to_string())
            && log_text.contains(&stale_games.display().to_string()),
        "{log_text}"
    );
    assert!(
        !stale_nxrecomp.join("stale-only.txt").exists(),
        "the stale copied package tree is recreated, not updated in place"
    );
    assert_eq!(
        fs::read(&app_config).unwrap(),
        current_config,
        "stage_game_config copies the current package config before the import cache refresh"
    );
    assert_eq!(sha256_file(&program), SHARED_RESULT);
    let imported_program = import_root.join("nxrecomp/program.py");
    let imported_config = import_root.join("games/xcxns2/config.py");
    assert_eq!(
        fs::read(&imported_program).unwrap(),
        fs::read(&program).unwrap()
    );
    assert_eq!(
        sha256_file(&imported_program),
        SHARED_RESULT,
        "the copied import cache holds the corrected lifter bytes"
    );
    assert_eq!(
        fs::read(&imported_config).unwrap(),
        current_config,
        "the copied import cache holds the current game config bytes"
    );
    assert_eq!(
        runner.imported_lifter.borrow().as_slice(),
        &[SHARED_RESULT.to_string()],
        "the driver imports the corrected copied lifter"
    );
    assert_eq!(
        runner.imported_config.borrow().as_slice(),
        &[sha256_bytes(&current_config)],
        "the driver imports the current copied game config"
    );
    assert_eq!(
        runner.patch_calls.get(),
        1,
        "the real patch script runs once"
    );
    let all_lifted: Vec<String> = XCX_MODULES
        .iter()
        .map(|module| module.to_string())
        .collect();
    assert_eq!(
        runner.newly_lifted.borrow().as_slice(),
        all_lifted.as_slice(),
        "a changed lifter relifts every module instead of reusing the old output"
    );
    let new_main = fs::read(install.join("build/lift/main/module_main.cpp")).unwrap();
    assert_ne!(new_main, old_main);
    assert!(String::from_utf8_lossy(&new_main).contains("bounded-discovery"));
    assert!(lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));
    let new_lift: serde_json::Value = {
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(install.join("build/install-manifest.json")).unwrap())
                .unwrap();
        manifest["lift"].clone()
    };
    assert_ne!(
        new_lift["tool"], old_lift["tool"],
        "the corrected lifter replaces the old tool identity"
    );
    let marker: serde_json::Value =
        serde_json::from_slice(&fs::read(import_root.join(".source.json")).unwrap()).unwrap();
    let resolved_package = fs::canonicalize(&install)
        .unwrap_or_else(|_| install.clone())
        .join(WINDOWS_APP_REL)
        .join("tools/python/Lib/site-packages/nxrecomp");
    assert_eq!(
        marker["nxrecomp"],
        resolved_package.to_string_lossy().to_string()
    );
    assert_eq!(
        marker["games"],
        resolved_package
            .parent()
            .unwrap()
            .join("games")
            .to_string_lossy()
            .to_string()
    );

    let mut outputs = BTreeMap::new();
    for module in GameKind::Xcx.profile().modules {
        outputs.insert(
            module.to_string(),
            fs::read(
                install
                    .join("build/lift")
                    .join(module)
                    .join(format!("module_{module}.cpp")),
            )
            .unwrap(),
        );
    }
    let program_before = fs::metadata(&imported_program).unwrap();
    let config_before = fs::metadata(&imported_config).unwrap();
    runner.newly_lifted.borrow_mut().clear();
    runner.imported_lifter.borrow_mut().clear();
    runner.imported_config.borrow_mut().clear();
    let mut second_log = Vec::new();
    engine
        .lift(&cancel, &mut second_log)
        .unwrap_or_else(|error| {
            panic!(
                "second config-copy lift failed: {error}\n{}",
                String::from_utf8_lossy(&second_log)
            )
        });
    let second_text = String::from_utf8_lossy(&second_log).into_owned();
    assert!(second_text.contains("already installed"), "{second_text}");
    assert!(
        !second_text.contains("removing stale copied Python import cache"),
        "an unchanged copied import cache is kept:\n{second_text}"
    );
    assert_eq!(
        runner.patch_calls.get(),
        1,
        "the corrected lifter is not re-patched on the unchanged second lift"
    );
    assert!(
        runner.newly_lifted.borrow().is_empty(),
        "unchanged lift outputs are reused"
    );
    assert_eq!(
        runner.imported_lifter.borrow().as_slice(),
        &[SHARED_RESULT.to_string()],
        "the second lift imports the reused corrected lifter"
    );
    assert_eq!(
        runner.imported_config.borrow().as_slice(),
        &[sha256_bytes(&current_config)],
        "the second lift imports the reused current game config"
    );
    let program_after = fs::metadata(&imported_program).unwrap();
    let config_after = fs::metadata(&imported_config).unwrap();
    assert_eq!(
        program_after.modified().unwrap(),
        program_before.modified().unwrap(),
        "the copied lifter file is reused"
    );
    assert_eq!(
        config_after.modified().unwrap(),
        config_before.modified().unwrap(),
        "the copied game config file is reused"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            program_after.ino(),
            program_before.ino(),
            "the copied lifter file is reused"
        );
        assert_eq!(
            config_after.ino(),
            config_before.ino(),
            "the copied game config file is reused"
        );
    }
    for (module, expected) in &outputs {
        let current = fs::read(
            install
                .join("build/lift")
                .join(module)
                .join(format!("module_{module}.cpp")),
        )
        .unwrap();
        assert_eq!(&current, expected, "unchanged lift output for {module}");
    }
    assert_eq!(sha256_file(&program), SHARED_RESULT);
    assert_eq!(fs::read(&imported_config).unwrap(), current_config);
    verify_python_payload(&app, &payload).expect("the refreshed payload verifies");
    assert!(lift_complete_at(
        &install,
        GameKind::Xcx,
        Some(&package_root)
    ));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_xbx_patched_payload_verifies_and_an_unchanged_xb2_lift_keeps_the_shared_identity() {
    let root = temp_dir("parity");
    // XBX: the exact patched program hash is the only non-base payload content accepted by the
    // payload verification gate.
    let (package_root, install, _manifest, payload) = setup_fixture(&root, GameKind::Xcx);
    let app = install.join(WINDOWS_APP_REL);
    let program = app.join("tools/python/Lib/site-packages/nxrecomp/program.py");
    let runner = LiftRunner::new();
    let engine = NativeWindowsSetup {
        runner: &runner,
        paths: WindowsSetupPaths::new(&install, &package_root),
        package: _manifest,
        game: GameKind::Xcx,
        jobs: 2,
        jobs_reason: String::new(),
    };
    let cancel = CancelToken::new();
    let mut log = Vec::new();
    engine.lift(&cancel, &mut log).expect("fixture lift");
    assert_eq!(sha256_file(&program), SHARED_RESULT);
    verify_python_payload(&app, &payload).expect("corrected payload verifies");
    // A different edit is still rejected by the payload verifier.
    let original = fs::read(&program).unwrap();
    let mut tampered = original.clone();
    tampered.push(b'\n');
    write(&program, &tampered);
    let error = verify_python_payload(&app, &payload).unwrap_err();
    assert!(error.contains("program.py"), "{error}");
    write(&program, original);

    // XB2 uses the shared payload's lifter identity unchanged: an old raw manifest lift entry for
    // the same app, ExeFS and sites remains current. This proves the XBX correction identity is
    // scoped to XBX and does not blanket-relift the other Windows titles.
    let xb2_root = root.join("xb2");
    let xb2_package = xb2_root.join("package");
    let xb2_install = xb2_root.join("install");
    fs::create_dir_all(xb2_package.join("share/runtime-native/targets")).unwrap();
    fs::create_dir_all(&xb2_install).unwrap();
    write_exefs(&xb2_install, GameKind::Xc2);
    let xb2_app = xb2_install.join(WINDOWS_APP_REL);
    let xb2_program = repo_root()
        .join("runtime-native/targets/xcxns2/native/tests/fixtures/nxrecomp-program-shared.py");
    let xb2_payload = build_app_payload(&xb2_app, &fs::read(&xb2_program).unwrap());
    let xb2_manifest = package_manifest(xb2_payload);
    write_json_value(
        &xb2_package.join("manifest.json"),
        &serde_json::to_value(&xb2_manifest).unwrap(),
    );
    let xb2_sites_root = xb2_package.join("share/runtime-native/targets/xc2ns2/native/sites");
    write_sites(&xb2_sites_root, GameKind::Xc2.profile().modules);
    let xb2_install_sites = xb2_app.join("xc2/sites");
    write_sites(&xb2_install_sites, GameKind::Xc2.profile().modules);
    let xb2_exefs = xb2_install.join("exefs");
    let xb2_lift = lift_inputs_hash(&xb2_app, &xb2_exefs, &xb2_install_sites);
    write_json_value(
        &xb2_install.join("build/install-manifest.json"),
        &serde_json::json!({"version": 1, "lift": xb2_lift}),
    );
    write_json_value(
        &xb2_install.join("work/native-windows/state/lift.json"),
        &serde_json::to_value(&xb2_lift).unwrap(),
    );
    for module in GameKind::Xc2.profile().modules {
        write(
            &xb2_install
                .join("build/lift")
                .join(module)
                .join(format!("module_{module}.cpp")),
            b"// xb2 lift\n",
        );
    }
    assert!(
        lift_complete_at(&xb2_install, GameKind::Xc2, Some(&xb2_package)),
        "a non-XBX title keeps the shared lift identity"
    );
    let _ = fs::remove_dir_all(&root);
}
