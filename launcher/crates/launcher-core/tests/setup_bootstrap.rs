// SPDX-License-Identifier: GPL-3.0-or-later
//! A missing `<install>/app` is bootstrapped *before* the doctor runs, and an empty dump is
//! reported as `DumpInvalid`, never as a missing script or a generic process failure.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use launcher_core::setup::bootstrap::BootstrapSource;
use launcher_core::setup::{
    GameInput, NativeLinuxSetup, SetupMode, SetupOrchestrator, SetupRequest, SetupRunOptions,
    SetupRunState, SystemRunner,
};

static TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-bootstrap-{}-{tag}-{}",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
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

fn synthetic_package(root: &Path) -> (PathBuf, String) {
    let path = root.join("XC2-package-dist-0.3.6.zip");
    let file = fs::File::create(&path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    let engine = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/vendor/xc2/setup/xc2_setup.py"),
    )
    .unwrap();
    for (name, bytes) in [
        ("engine/xc2_setup.py", engine.as_slice()),
        ("runtime/xc2_rt.lib", b"LIB".as_slice()),
        ("tools/python/python.exe", b"PE".as_slice()),
        ("PAYLOAD-VERSION", b"0.3.6\n".as_slice()),
    ] {
        writer.start_file(name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
    let bytes = fs::read(&path).unwrap();
    (path, launcher_core::updates::checksum::sha256_hex(&bytes))
}

fn native_python() -> PathBuf {
    launcher_core::setup::find_native_python(None, true)
        .unwrap_or_else(|| PathBuf::from("/usr/bin/python3"))
}

fn elf(path: &Path) {
    fs::write(path, b"\x7fELF\x02\x01\x01\x00").unwrap();
}

#[test]
fn bootstrap_runs_before_doctor_and_an_empty_dump_is_dump_invalid() {
    let root = TempDir::new("flow");
    let install = root.0.join("install");
    fs::create_dir_all(&install).unwrap();
    let dump = install.join("dump");
    fs::create_dir_all(dump.join("exefs")).unwrap();
    fs::create_dir_all(dump.join("romfs")).unwrap();
    // Deliberately empty: no exefs/main, so the doctor must reject the dump.
    let (archive, hash) = synthetic_package(&root.0);
    let zig = root.0.join("zig");
    elf(&zig);

    let request = SetupRequest {
        python: native_python(),
        payload_root: install.join("app"),
        install_root: install.clone(),
        input: GameInput::Dump(dump),
        jobs: 1,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let options = SetupRunOptions {
        mode: SetupMode::Package,
        translation: false,
        resume: false,
        jobs: 1,
        install_root_explicit: true,
        run_upstream_doctor: true,
        free_data_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 2),
        free_cache_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 2),
        available_memory_override: Some(64 * 1024 * 1024 * 1024),
        data_dir: Some(root.0.clone()),
        cache_dir: Some(root.0.clone()),
        bootstrap: BootstrapSource::Archive {
            path: archive,
            sums: None,
        },
        bootstrap_expected_sha256: Some(hash),
        managed_venv: false,
        ..SetupRunOptions::default()
    };
    let runner = SystemRunner;
    let orchestrator = SetupOrchestrator {
        runner: &runner,
        native: NativeLinuxSetup {
            zig: Some(zig),
            host_is_linux: true,
            search_path: false,
        },
        translation: None,
        observer: None,
        bootstrap_http: None,
    };

    let report = orchestrator.run(
        &request,
        &options,
        &launcher_core::setup::CancelToken::new(),
    );
    let ids: Vec<&str> = report.steps.iter().map(|step| step.id).collect();
    assert_eq!(
        ids,
        [
            "bootstrap",
            "doctor",
            "ingest",
            "lift",
            "link",
            "shaders",
            "done"
        ]
    );
    assert!(install.join("app/engine/xc2_setup.py").is_file());
    let error = report.error.expect("the empty dump must fail");
    assert_eq!(error.step, "doctor");
    assert_eq!(
        error.reason,
        launcher_core::setup::SetupFailure::DumpInvalid
    );
    assert_eq!(report.state, SetupRunState::Failed);
}

#[test]
fn a_missing_payload_without_a_bootstrap_source_is_missing_upstream_package() {
    let root = TempDir::new("missing-payload");
    let install = root.0.join("install");
    fs::create_dir_all(install.join("dump/exefs")).unwrap();
    fs::create_dir_all(install.join("dump/romfs")).unwrap();
    let zig = root.0.join("zig");
    elf(&zig);
    let request = SetupRequest {
        python: native_python(),
        payload_root: install.join("app"),
        install_root: install.clone(),
        input: GameInput::Dump(install.join("dump")),
        jobs: 1,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let options = SetupRunOptions {
        mode: SetupMode::Package,
        translation: false,
        resume: false,
        jobs: 1,
        install_root_explicit: true,
        run_upstream_doctor: true,
        free_data_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 2),
        free_cache_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 2),
        available_memory_override: Some(64 * 1024 * 1024 * 1024),
        data_dir: Some(root.0.clone()),
        cache_dir: Some(root.0.clone()),
        managed_venv: false,
        ..SetupRunOptions::default()
    };
    let runner = SystemRunner;
    let orchestrator = SetupOrchestrator {
        runner: &runner,
        native: NativeLinuxSetup {
            zig: Some(zig),
            host_is_linux: true,
            search_path: false,
        },
        translation: None,
        observer: None,
        bootstrap_http: None,
    };
    let report = orchestrator.run(
        &request,
        &options,
        &launcher_core::setup::CancelToken::new(),
    );
    let error = report.error.expect("a missing payload must fail");
    assert_eq!(error.step, "bootstrap");
    assert_eq!(
        error.reason,
        launcher_core::setup::SetupFailure::MissingUpstreamPackage
    );
    assert!(error.detail.contains("no upstream payload"));
}
