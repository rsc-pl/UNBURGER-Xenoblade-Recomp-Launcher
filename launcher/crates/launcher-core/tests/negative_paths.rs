// SPDX-License-Identifier: GPL-3.0-or-later
//! Section 17 negative paths that were not already covered by the module-level suites.
//!
//! Every fixture lives under `/tmp`; nothing here reads `$HOME`, opens a socket or writes to an
//! install that the test did not create. The transport is deliberately fake.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::diagnostics::{
    collect_diagnostics, export_zip, DiagnosticRequest, DiagnosticsError, ExportOptions, SystemInfo,
};
use launcher_core::mods::importer::ImportError;
use launcher_core::mods::{ModsError, ModsManager};
use launcher_core::proton_manager::{
    ensure_disk_space, is_safe_relative, DownloadControl, DownloadOutcome, DownloadProgress,
    HttpTransport, ManagerError, ProtonManager, ProtonPaths, XdgRoots,
};
use launcher_core::setup::doctor::read_nso_build_id;
use launcher_core::setup::{evaluate_doctor, DoctorInputs, GameInput, SetupFailure};
use launcher_core::storage::StorageLayout;
use launcher_core::voice::{VoiceError, VoiceManager};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-neg-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp dir");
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
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(path, bytes).expect("fixture");
}

struct OfflineTransport;

impl HttpTransport for OfflineTransport {
    fn get_text(&self, _url: &str) -> Result<String, String> {
        Err("network unreachable (offline test transport)".into())
    }

    fn download(
        &self,
        _url: &str,
        _resume_from: u64,
        _destination: &Path,
        _progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<DownloadOutcome, String> {
        Err("network unreachable (offline test transport)".into())
    }
}

fn roots(base: &Path) -> XdgRoots {
    XdgRoots::resolve(
        base,
        Some(&base.join("config")),
        Some(&base.join("data")),
        Some(&base.join("cache")),
        Some(&base.join("state")),
    )
}

#[test]
fn no_internet_is_reported_and_writes_no_proton_manifest() {
    let temp = TempDir::new("offline-proton");
    let manager = ProtonManager::with_transport(
        ProtonPaths::new(roots(temp.path())),
        Box::new(OfflineTransport),
    );
    let error = manager.catalog().expect_err("offline transport must fail");
    assert!(matches!(error, ManagerError::Http(_)));
    assert!(error.to_string().contains("network unreachable"));
    assert!(!manager.paths().manifest.exists());
}

#[test]
fn corrupt_zip_is_rejected_before_a_mod_folder_is_created() {
    let temp = TempDir::new("corrupt-zip");
    let archive = temp.path().join("broken.zip");
    write(&archive, b"PK\x03\x04this is not a zip central directory");
    let manager = ModsManager::for_root(temp.path());
    let error = manager
        .import_zip(&archive, None, false)
        .expect_err("corrupt zip must fail");
    assert!(matches!(error, ModsError::Import(ImportError::Zip(_))));
    assert!(manager.snapshot().mods.is_empty());
    assert!(!temp.path().join("mods").join("broken").exists());
}

#[test]
fn missing_native_python_is_reported_as_python_missing() {
    let temp = TempDir::new("no-python");
    let dump = temp.path().join("dump.nup");
    write(&dump, b"nup");
    let input = GameInput::Nup(dump);
    let mut doctor = DoctorInputs::new(temp.path(), &input);
    doctor.host_is_linux = true;
    doctor.python = None;
    doctor.search_python = false;
    doctor.data_dir = temp.path();
    doctor.cache_dir = temp.path();
    doctor.free_data_override = Some(launcher_core::setup::MIN_FREE_BYTES * 2);
    doctor.free_cache_override = Some(launcher_core::setup::MIN_FREE_BYTES * 2);
    let report = evaluate_doctor(&doctor);
    assert_eq!(report.reason, Some(SetupFailure::PythonMissing));
    assert!(!report.ok);
}

#[test]
fn missing_native_zig_is_reported_separately_from_python() {
    let temp = TempDir::new("no-zig");
    let python = temp.path().join("python3");
    write(&python, b"\x7fELFnot-really-a-python");
    let dump = temp.path().join("dump.nup");
    write(&dump, b"nup");
    let input = GameInput::Nup(dump);
    let mut doctor = DoctorInputs::new(temp.path(), &input);
    doctor.host_is_linux = true;
    doctor.python = Some(&python);
    doctor.search_python = false;
    doctor.zig = None;
    doctor.search_zig = false;
    doctor.data_dir = temp.path();
    doctor.cache_dir = temp.path();
    doctor.free_data_override = Some(launcher_core::setup::MIN_FREE_BYTES * 2);
    doctor.free_cache_override = Some(launcher_core::setup::MIN_FREE_BYTES * 2);
    let report = evaluate_doctor(&doctor);
    assert_eq!(report.reason, Some(SetupFailure::MissingZig));
    assert!(report
        .checks
        .iter()
        .any(|check| check.id == "zig" && check.detail.contains("Windows zig.exe")));
}

#[test]
fn insufficient_disk_space_names_required_and_available_bytes() {
    let temp = TempDir::new("disk");
    let error = ensure_disk_space(temp.path(), u64::MAX).expect_err("must refuse");
    match error {
        launcher_core::proton_manager::ArchiveError::InsufficientSpace {
            required,
            available,
            path,
        } => {
            assert_eq!(required, u64::MAX);
            assert!(available < required);
            assert_eq!(path, temp.path());
        }
        other => panic!("unexpected archive error: {other:?}"),
    }
}

#[test]
fn payload_paths_with_parent_components_are_never_safe() {
    assert!(!is_safe_relative(Path::new("../outside")));
    assert!(!is_safe_relative(Path::new("a/../../outside")));
    assert!(!is_safe_relative(Path::new("/absolute")));
    assert!(is_safe_relative(Path::new("runtime/xc2_rt.dll")));
}

#[test]
fn mod_folder_names_with_spaces_and_unicode_are_scoped_inside_mods() {
    let temp = TempDir::new("unicode-mods");
    let source = temp.path().join("source");
    write(&source.join("romfs").join("a.txt"), b"a");
    let manager = ModsManager::for_root(temp.path());
    let result = manager
        .import_folder(&source, Some("Mód 中文"), false)
        .expect("unicode folder name");
    assert_eq!(result.folder, "Mód 中文");
    assert!(temp.path().join("mods").join("Mód 中文").is_dir());
    assert!(!temp.path().join("Mód 中文").exists());
}

#[test]
fn incompatible_voice_pack_schema_is_refused_and_not_copied() {
    let temp = TempDir::new("voice-schema");
    let manager = VoiceManager::for_install_root(temp.path());
    fs::create_dir_all(manager.paths().root.clone()).unwrap();
    let pack = temp.path().join("future.json");
    write(
        &pack,
        br#"{"format_version":99,"cues":[{"start":0.0,"end":1.0,"text":"x","speaker":"y"}]}"#,
    );
    let error = manager
        .import_json(&pack, false)
        .expect_err("unsupported schema");
    assert!(matches!(
        error,
        VoiceError::UnsupportedVersion { found: 99, .. }
    ));
    assert!(manager.status().packs.is_empty());
}

#[test]
fn a_bad_nso_build_id_is_reported_as_unknown_not_invented() {
    let temp = TempDir::new("bad-build-id");
    let main = temp.path().join("main");
    write(&main, b"NSO0\x00\x00\x00\x00truncated");
    assert_eq!(read_nso_build_id(&main), None);
    let not_nso = temp.path().join("not-nso");
    write(&not_nso, b"NOPE\x00\x00\x00\x00");
    assert_eq!(read_nso_build_id(&not_nso), None);
}

#[test]
fn diagnostics_export_refuses_to_overwrite_a_user_file_outside_the_install() {
    let temp = TempDir::new("export-outside");
    let install = temp.path().join("install");
    let outside = temp.path().join("Documents").join("report.zip");
    fs::create_dir_all(&install).unwrap();
    write(&outside, b"user data");
    let layout = StorageLayout::proton_package(&install, install.join("prefix"));
    let request = DiagnosticRequest::for_layout(&layout, launcher_core::game::GameKind::Xc2)
        .with_system(SystemInfo {
            os: "TestOS".into(),
            kernel: "test".into(),
            arch: "x86_64".into(),
            gpu: "none".into(),
            gpu_driver: None,
        });
    let report = collect_diagnostics(&request);
    let error = export_zip(&report, &layout, &outside, &ExportOptions::default())
        .expect_err("must not clobber user data");
    assert!(matches!(error, DiagnosticsError::OverwriteRefused(_)));
    assert_eq!(fs::read(&outside).unwrap(), b"user data");
}

#[test]
fn unknown_proton_version_is_refused_without_touching_the_manifest() {
    let temp = TempDir::new("unknown-proton");
    let manager = ProtonManager::new(ProtonPaths::new(roots(temp.path())));
    let error = manager
        .runner_path("GE-Proton9-20")
        .expect_err("unknown version must fail");
    assert!(matches!(error, ManagerError::UnknownVersion(_)));
    assert!(!manager.paths().manifest.exists());
}
