// SPDX-License-Identifier: GPL-3.0-or-later
//! Production orchestration test.
//!
//! Unlike `setup_integration.rs`, this test does **not** substitute a controlled engine. It runs
//! the real pinned `xc2_setup.py` (through the prepared adapter) with a real managed venv from a
//! prepared install named by `XC2_ORCHESTRATION_INSTALL`. Two dump shapes are exercised: a shapeless `exefs/main` (the
//! negative ingest path) and a synthetic `.nup` extraction root (`nup_dump/base/exefs` with all
//! seven NSO0 modules). It covers the launcher's `--skip` and input contracts:
//!
//! * `doctor` must be invoked with `--skip ingest,lift,link,shaders,done`, so the engine cannot
//!   run `doctor → link` (link without lift exits 1 "nothing was lifted");
//! * a shapeless dump fails with `DumpInvalid` ("no NSO modules"), never `Permission denied` and
//!   never a missing script;
//! * a `.nup` extraction root is passed as `--dump <root>/base`, ingests successfully, and links
//!   `exefs`/`romfs`/DLC into the install as symlinks rather than copies;
//! * the launcher-owned native link is never started (`link_calls == 0`);
//! * every child is the managed venv interpreter, cwd is the payload root (`app`), and
//!   `XC2_PYTHON` names the same venv;
//! * no child program or argument names a Windows `.exe` tool.
//!
//! The prepared-install cases are compiled with the `external-upstream` feature; the canonical
//! runner supplies `XC2_ORCHESTRATION_INSTALL` and fails when the install is absent. The synthetic
//! resume case stays in the hermetic suite. It never opens a socket.
#![cfg_attr(not(feature = "external-upstream"), allow(dead_code, unused_imports))]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use launcher_core::setup::bootstrap::BootstrapSource;
use launcher_core::setup::{
    adapter_work_path, AdapterCommand, CancelToken, CommandOutput, CommandRunner, GameInput,
    NativeLinuxSetup, SetupFailure, SetupMode, SetupOrchestrator, SetupRequest, SetupRunOptions,
    SetupRunState, StepRunState, SystemRunner,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// The two tests share one prepared install (the real package and venv), so they must not run
/// concurrently: one creates the ingest links, the other asserts an empty dump is rejected.
static INSTALL_LOCK: Mutex<()> = Mutex::new(());

fn real_install() -> PathBuf {
    std::env::var_os("XC2_ORCHESTRATION_INSTALL")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn venv_python(install: &Path) -> PathBuf {
    install.join("work/python-venv/bin/python")
}

/// Records every command and executes it with the production runner. This is not a fake engine:
/// `SystemRunner` starts the real Python/venv/adapter processes.
struct RecordingRunner {
    inner: SystemRunner,
    commands: Mutex<Vec<AdapterCommand>>,
}

impl RecordingRunner {
    fn new() -> Self {
        Self {
            inner: SystemRunner,
            commands: Mutex::new(Vec::new()),
        }
    }

    fn commands(&self) -> Vec<AdapterCommand> {
        self.commands.lock().unwrap().clone()
    }

    fn record(&self, command: &AdapterCommand) {
        self.commands.lock().unwrap().push(command.clone());
    }
}

impl CommandRunner for RecordingRunner {
    fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
        self.record(command);
        self.inner.run(command)
    }

    fn run_cancellable(
        &self,
        command: &AdapterCommand,
        cancel: &CancelToken,
        log: &mut dyn Write,
    ) -> Result<CommandOutput, String> {
        self.record(command);
        self.inner.run_cancellable(command, cancel, log)
    }
}

/// A dump that passes the launcher's native doctor but cannot be ingested: `exefs/main` carries
/// a valid NSO0 header (so the dump check accepts the shape) while the sibling modules
/// (`sdk`, `subsdk0`…`subsdk3`, `rtld`) are absent, so the upstream engine's `have_modules`
/// rejects it with "no NSO modules". This is the exact upstream failure this test covers; the point
/// is that it must be reported by `ingest`, after a successful `doctor`, with no `link` in between.
fn shapeless_dump() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "xc2-orchestration-empty-dump-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(path.join("exefs")).unwrap();
    fs::create_dir_all(path.join("romfs")).unwrap();
    // 0x60 bytes: NSO0 magic + a zero Build ID. Enough for `read_nso_build_id`, not enough for
    // the upstream `have_modules` check (which needs every ExeFS module).
    let mut header = vec![0u8; 0x60];
    header[..4].copy_from_slice(b"NSO0");
    fs::write(path.join("exefs/main"), header).unwrap();
    path
}

fn skip_value(command: &AdapterCommand) -> Option<&str> {
    let index = command.args.iter().position(|arg| arg == "--skip")?;
    command.args.get(index + 1).map(String::as_str)
}

fn production_options(install: &Path) -> SetupRunOptions {
    SetupRunOptions {
        mode: SetupMode::Package,
        translation: false,
        resume: false,
        jobs: 2,
        install_root_explicit: true,
        run_upstream_doctor: true,
        free_data_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 4),
        free_cache_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 4),
        available_memory_override: Some(64 * 1024 * 1024 * 1024),
        data_dir: Some(install.join("work")),
        cache_dir: Some(install.join("work")),
        managed_venv: true,
        bootstrap: BootstrapSource::None,
        bootstrap_expected_sha256: None,
        ..SetupRunOptions::default()
    }
}

#[test]
#[cfg(feature = "external-upstream")]
fn doctor_never_runs_link_and_an_empty_dump_fails_at_ingest() {
    let install = real_install();
    let python = venv_python(&install);
    let engine = install.join("app/engine/xc2_setup.py");
    assert!(
        engine.is_file(),
        "set XC2_ORCHESTRATION_INSTALL to a prepared upstream install; {} is missing",
        engine.display()
    );
    assert!(
        python.is_file(),
        "the prepared install has no work/python-venv/bin/python at {}",
        python.display()
    );
    let zig = launcher_core::setup::find_native_zig(None, true)
        .expect("a native Linux Zig executable is required on PATH");
    let _install_guard = INSTALL_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    // A previous NUP-contract run may have left the ingest symlinks in the fixture; the empty
    // dump must be evaluated on its own, not short-circuited by "already installed".
    clear_ingest_links(&install);
    let dump = shapeless_dump();
    let log_path = install.join("work/setup.log");
    let log_offset = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
    let runner = RecordingRunner::new();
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
    let request = SetupRequest {
        python: PathBuf::new(),
        payload_root: install.join("app"),
        install_root: install.clone(),
        input: GameInput::Dump(dump.clone()),
        jobs: 2,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let report = orchestrator.run(&request, &production_options(&install), &CancelToken::new());

    // Doctor is the real upstream package doctor under the managed venv.
    let doctor = report.step("doctor").expect("doctor step");
    assert_eq!(
        doctor.state,
        StepRunState::Done,
        "doctor must finish before ingest: {:?}",
        report.error
    );
    // The empty dump is rejected by ingest, not by a missing/blocked interpreter.
    let ingest = report.step("ingest").expect("ingest step");
    assert_eq!(ingest.state, StepRunState::Failed);
    let error = report.error.as_ref().expect("an ingest error");
    assert_eq!(error.step, "ingest", "{error}");
    assert_eq!(error.reason, SetupFailure::DumpInvalid, "{error}");
    assert!(
        error.detail.contains("no NSO modules"),
        "ingest must report the dump shape, not a script/Python failure: {error}"
    );
    assert!(
        !error.detail.contains("Permission denied"),
        "the bundled Windows python.exe must not be selected: {error}"
    );
    assert!(!error.detail.contains("MissingScript"), "{error}");
    assert_eq!(report.state, SetupRunState::Failed);

    // No native link process at all.
    let commands = runner.commands();
    let link_calls = commands
        .iter()
        .filter(|command| command.args.iter().any(|arg| arg == "--linux-link"))
        .count();
    assert_eq!(link_calls, 0, "the launcher link must not start");

    let upstream: Vec<&AdapterCommand> = commands
        .iter()
        .filter(|command| !command.args.iter().any(|arg| arg == "--linux-link"))
        .filter(|command| {
            command
                .args
                .get(1)
                .is_some_and(|arg| arg.ends_with("xc2_setup.py"))
        })
        .collect();
    assert_eq!(
        upstream.len(),
        2,
        "exactly doctor + ingest children: {:?}",
        upstream
            .iter()
            .map(|c| c.display_line())
            .collect::<Vec<_>>()
    );

    let doctor_command = upstream[0];
    assert_eq!(
        skip_value(doctor_command),
        Some("ingest,lift,link,shaders,done"),
        "the doctor child must skip link as well: {}",
        doctor_command.display_line()
    );
    let ingest_command = upstream[1];
    assert_eq!(
        skip_value(ingest_command),
        Some("doctor,lift,link,shaders,done"),
        "{}",
        ingest_command.display_line()
    );

    for command in &upstream {
        assert_eq!(
            command.program, python,
            "every package child must be the managed venv"
        );
        let env = command
            .env
            .iter()
            .find(|(key, _)| key == "XC2_PYTHON")
            .map(|(_, value)| value);
        assert_eq!(
            env,
            Some(&python.to_string_lossy().into_owned()),
            "XC2_PYTHON must name the managed venv"
        );
        assert_eq!(
            command.cwd,
            install.join("app"),
            "cwd must be the payload root (app), not the install root"
        );
        assert_eq!(
            command.args.get(1).map(String::as_str),
            Some(adapter_work_path(&install).to_string_lossy().as_ref()),
            "the pinned adapter copy must run, not the payload engine"
        );
    }

    // The technical root-cause line must not appear in this run's output. Only inspect the bytes
    // this run appended: the fixture log is append-only.
    let full_log = fs::read_to_string(&log_path).unwrap_or_default();
    let log = full_log.get(log_offset as usize..).unwrap_or(&full_log);
    assert!(
        !log.contains("nothing was lifted"),
        "the upstream link must never run in the doctor child:\n{log}"
    );
    assert!(log.contains("STEP: doctor done"), "{log}");
    assert!(log.contains("STEP: ingest FAILED"), "{log}");

    let _ = fs::remove_dir_all(dump);
}

// ---------------------------------------------------------------------------------------------
// NUP contract: a `.nup` extraction root (`nup_dump/base/exefs`) must reach upstream ingest.
// ---------------------------------------------------------------------------------------------

const SYNTH_MODULES: [&str; 7] = [
    "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
];

fn synthetic_nso_dump(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "xc2-orchestration-nup-dump-{}-{}-{tag}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    let base = root.join("base");
    fs::create_dir_all(base.join("exefs")).unwrap();
    fs::create_dir_all(base.join("romfs")).unwrap();
    // The extractor writes updates/ and dlc/ beside base/. The upstream `--dump` contract only
    // reads base/exefs, but find_romfs/link_dlc look at dump.parent for the rest.
    fs::create_dir_all(root.join("updates/65536/exefs")).unwrap();
    let dlc = root.join("dlc/0100e95004038000/romfs");
    fs::create_dir_all(&dlc).unwrap();
    fs::write(dlc.join("bf2.ard"), b"").unwrap();
    // Enough for upstream `nso_ok` (first four bytes) and the launcher's `read_nso_build_id`.
    for name in SYNTH_MODULES {
        let mut header = vec![0u8; 0x60];
        header[..4].copy_from_slice(b"NSO0");
        fs::write(base.join("exefs").join(name), header).unwrap();
    }
    // find_romfs() requires bf2.ard directly in the romfs folder.
    fs::write(base.join("romfs/bf2.ard"), b"").unwrap();
    root
}

/// Remove only symlinks this test created, never a real folder the fixture may own.
fn clear_ingest_links(install: &Path) {
    for path in [install.join("exefs"), install.join("romfs")] {
        if fs::symlink_metadata(&path)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = fs::remove_file(&path);
        }
    }
    let dlc = install.join("game/dlc-301/0100e95004038000/romfs");
    if fs::symlink_metadata(&dlc)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = fs::remove_dir_all(install.join("game/dlc-301"));
    }
}

#[test]
#[cfg(feature = "external-upstream")]
fn nup_dump_base_is_ingested_without_copying() {
    let install = real_install();
    let python = venv_python(&install);
    let engine = install.join("app/engine/xc2_setup.py");
    assert!(
        engine.is_file(),
        "set XC2_ORCHESTRATION_INSTALL to a prepared upstream install; {} is missing",
        engine.display()
    );
    assert!(
        python.is_file(),
        "the prepared install has no work/python-venv/bin/python at {}",
        python.display()
    );
    let zig = launcher_core::setup::find_native_zig(None, true)
        .expect("a native Linux Zig executable is required on PATH");
    let _install_guard = INSTALL_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    clear_ingest_links(&install);
    let dump = synthetic_nso_dump("ingest");
    let log_path = install.join("work/setup.log");
    let log_offset = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
    let runner = RecordingRunner::new();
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
    let request = SetupRequest {
        python: PathBuf::new(),
        payload_root: install.join("app"),
        install_root: install.clone(),
        input: GameInput::Dump(dump.clone()),
        jobs: 1,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };
    let report = orchestrator.run(&request, &production_options(&install), &CancelToken::new());

    // The native doctor and the real upstream ingest both accept the extraction shape. The
    // synthetic modules cannot be lifted, so the run may stop at lift; the contract under test is
    // that ingest found the modules instead of reporting "no NSO modules".
    assert_eq!(
        report.step("doctor").expect("doctor step").state,
        StepRunState::Done,
        "{:?}",
        report.error
    );
    assert_eq!(
        report.step("ingest").expect("ingest step").state,
        StepRunState::Done,
        "ingest: {:?}; error: {:?}",
        report.step("ingest"),
        report.error
    );
    if let Some(error) = &report.error {
        assert_ne!(
            error.step, "ingest",
            "ingest must not be the failing step: {error}"
        );
        // The zero Build ID in the synthetic modules may stop a later retail gate (lift/link). It
        // must surface as an artifact/version failure, never as a missing setup script.
        assert!(
            !error.detail.contains("MissingScript"),
            "the pipeline must reach the next entry point, not lose its script: {error}"
        );
    }

    // The child was pointed at nup_dump/base, not nup_dump.
    let commands = runner.commands();
    let ingest_command = commands
        .iter()
        .find(|command| {
            command
                .args
                .get(1)
                .is_some_and(|arg| arg.ends_with("xc2_setup.py"))
                && skip_value(command) == Some("doctor,lift,link,shaders,done")
        })
        .expect("the ingest child");
    let dump_arg = ingest_command
        .args
        .iter()
        .position(|arg| arg == "--dump")
        .map(|index| ingest_command.args[index + 1].clone())
        .expect("ingest was given --dump");
    assert_eq!(PathBuf::from(&dump_arg), dump.join("base"));
    assert_eq!(ingest_command.program, python);

    // Reuse, not a copy: install/exefs and install/romfs are symlinks into the player's dump.
    assert_eq!(
        fs::read_link(install.join("exefs")).unwrap(),
        dump.join("base/exefs")
    );
    assert_eq!(
        fs::read_link(install.join("romfs")).unwrap(),
        dump.join("base/romfs")
    );
    assert_eq!(
        fs::read_link(install.join("game/dlc-301/0100e95004038000/romfs")).unwrap(),
        dump.join("dlc/0100e95004038000/romfs")
    );
    assert_eq!(
        commands
            .iter()
            .filter(|command| command.args.iter().any(|arg| arg == "--linux-link"))
            .count(),
        0,
        "the launcher link must not start"
    );

    // The next entry point (lift) also runs the managed venv, not a Windows executable.
    let lift_command = commands
        .iter()
        .find(|command| skip_value(command) == Some("doctor,ingest,link,shaders,done"))
        .expect("the lift child");
    assert_eq!(lift_command.program, python);
    assert!(lift_command
        .args
        .get(1)
        .is_some_and(|arg| arg.ends_with("xc2_setup.py")));
    // `nxrecomp.config.load_game('xc2ns2')` resolves `games/xc2ns2/config.py` beside the imported
    // package. The venv exposes both through one link directory; the doctor only imports the
    // package, so this closure is what the lift actually needs.
    let link_dir = install.join(launcher_core::setup::venv::VENV_RELATIVE_DIR);
    let link_dir = link_dir.join(launcher_core::setup::venv::NXRECOMP_LINK_DIR);
    assert!(
        link_dir.join("nxrecomp/__init__.py").is_file(),
        "the venv must expose the payload nxrecomp package: {}",
        link_dir.display()
    );
    assert!(
        link_dir.join("games/xc2ns2/config.py").is_file(),
        "the venv must expose games/ as a sibling of nxrecomp: {}",
        link_dir.display()
    );
    for command in &commands {
        let program = command.program.to_string_lossy();
        assert!(
            !program.ends_with(".exe"),
            "no Windows executable may be spawned on Linux: {}",
            command.display_line()
        );
        assert!(
            !command.args.iter().any(|arg| arg.ends_with("zig.exe")
                || arg.ends_with("spirv-val.exe")
                || arg.ends_with("spirv_harness.exe")),
            "effective tools must not name a Windows .exe: {}",
            command.display_line()
        );
    }

    let full_log = fs::read_to_string(&log_path).unwrap_or_default();
    let log = full_log.get(log_offset as usize..).unwrap_or(&full_log);
    assert!(log.contains("STEP: ingest done"), "{log}");
    assert!(
        log.contains("from nxrecomp.program import lift_module"),
        "the lift entry point must be the venv-driven lifter: {log}"
    );
    assert!(!log.contains("no NSO modules"), "{log}");
    assert!(log.contains("dlc: linked 1 add-on(s)"), "{log}");
    assert!(
        log.contains("spirv-val not required in package mode"),
        "the package doctor must not advertise a Windows spirv-val.exe: {log}"
    );
    assert!(
        log.contains("Windows package toolchain"),
        "the package doctor must label zig.exe as the Windows toolchain, not the effective compiler: {log}"
    );
    assert!(
        !log.contains("%USERPROFILE%"),
        "Linux logs must not contain the Windows placeholder: {log}"
    );

    clear_ingest_links(&install);
    let _ = fs::remove_dir_all(dump);
}

// ---------------------------------------------------------------------------------------------
// Resume: a failed doctor after a successful bootstrap must not bootstrap again.
// ---------------------------------------------------------------------------------------------

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-orchestration-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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

fn reference_engine() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../runtime-native/vendor/xc2/setup")
        .join("xc2_setup.py")
}

/// A minimal payload ZIP: the pinned base engine, a runtime import library and the bundled
/// tools directory. Enough for `InstallLayout::payload_present` and `prepare_adapter`; no retail
/// data and no game binaries.
fn write_synthetic_package(path: &Path) -> String {
    use zip::write::SimpleFileOptions;
    let file = fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("engine/xc2_setup.py", options).unwrap();
    writer
        .write_all(&fs::read(reference_engine()).unwrap())
        .unwrap();
    writer.start_file("runtime/xc2_rt.lib", options).unwrap();
    writer.write_all(b"fixture import library").unwrap();
    writer.start_file("tools/python/.keep", options).unwrap();
    writer.write_all(b"fixture\n").unwrap();
    writer.finish().unwrap();
    launcher_core::updates::checksum::sha256_hex(&fs::read(path).unwrap())
}

fn synthetic_options(
    install: &Path,
    free: u64,
    bootstrap: BootstrapSource,
    expected_sha256: Option<String>,
) -> SetupRunOptions {
    SetupRunOptions {
        mode: SetupMode::Package,
        translation: false,
        resume: true,
        jobs: 1,
        install_root_explicit: true,
        run_upstream_doctor: false,
        free_data_bytes_override: Some(free),
        free_cache_bytes_override: Some(free),
        available_memory_override: Some(64 * 1024 * 1024 * 1024),
        data_dir: Some(install.join("work")),
        cache_dir: Some(install.join("work")),
        managed_venv: false,
        bootstrap,
        bootstrap_expected_sha256: expected_sha256,
        ..SetupRunOptions::default()
    }
}

#[test]
fn resume_after_a_failed_doctor_does_not_repeat_bootstrap() {
    assert!(
        reference_engine().is_file(),
        "the pinned reference engine is absent at {}",
        reference_engine().display()
    );
    let temp = TempDir::new("resume-bootstrap");
    let install = temp.0.join("install");
    fs::create_dir_all(&install).unwrap();
    let archive = temp.0.join("payload.zip");
    let sha = write_synthetic_package(&archive);
    let dump = temp.0.join("dump");
    fs::create_dir_all(dump.join("exefs")).unwrap();
    fs::create_dir_all(dump.join("romfs")).unwrap();
    let zig = temp.0.join("zig");
    fs::write(&zig, b"\x7fELF\x02\x01\x01\x00").unwrap();

    let runner = RecordingRunner::new();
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
    let request = SetupRequest {
        python: PathBuf::new(),
        payload_root: install.join("app"),
        install_root: install.clone(),
        input: GameInput::Dump(dump),
        jobs: 1,
        dry_run: false,
        skip: Vec::new(),
        aoc_dir: None,
    };

    // First run: bootstrap succeeds; the native doctor then fails on the forced free-space check.
    let first = orchestrator.run(
        &request,
        &synthetic_options(
            &install,
            1,
            BootstrapSource::Archive {
                path: archive.clone(),
                sums: None,
            },
            Some(sha),
        ),
        &CancelToken::new(),
    );
    assert_eq!(
        first.step("bootstrap").expect("bootstrap step").state,
        StepRunState::Done,
        "{:?}",
        first.error
    );
    assert_eq!(first.step("doctor").unwrap().state, StepRunState::Failed);
    assert_eq!(
        first.error.as_ref().unwrap().reason,
        SetupFailure::DiskSpace
    );
    assert!(install.join("app/engine/xc2_setup.py").is_file());

    // Second run: the payload is present, so `bootstrap_active` must be false even though the
    // previous run failed after the payload was installed.
    let second = orchestrator.run(
        &request,
        &synthetic_options(
            &install,
            launcher_core::setup::MIN_FREE_BYTES * 4,
            BootstrapSource::None,
            None,
        ),
        &CancelToken::new(),
    );
    assert!(
        second.steps.iter().all(|step| step.id != "bootstrap"),
        "resume must not run bootstrap again: {:?}",
        second.steps.iter().map(|step| step.id).collect::<Vec<_>>()
    );
    assert_eq!(second.steps.first().map(|step| step.id), Some("doctor"));
}
