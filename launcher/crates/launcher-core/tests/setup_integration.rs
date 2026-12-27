// SPDX-License-Identifier: GPL-3.0-or-later
//! Controlled-engine integration tests for [`SetupSession`].
//!
//! These tests run the real `launcher-core` orchestrator and the production [`SystemRunner`] for
//! every upstream step. The *engine* is a controlled Python script under `/tmp`: it prints the
//! same `@progress` lines and creates the same artifact shape as the reference engine, but it is
//! not the retail `xc2_setup.py` and it does not perform a lift, a Zig link or a shader
//! translation. The native `prepare_adapter` hash/diff path is exercised against the read-only
//! reference base copied into the fixture; the link command itself is answered by a controlled
//! adapter because no retail toolchain is required or available. This is therefore a
//! **FUNCTIONAL** proof of the Rust orchestration, not a verified retail game build.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use launcher_core::setup::{
    AdapterCommand, CommandOutput, CommandRunner, GameInput, NativeLinuxSetup, SetupMode,
    SetupRequest, SetupRunOptions, SetupRunState, SetupSession, SetupSessionConfig, StepRunState,
    SystemRunner, TranslationHook,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

const MODULES: &[&str] = &[
    "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
];

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "xc2-setup-integration-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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

fn reference_engine() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../runtime-native/vendor/xc2/setup")
        .join("xc2_setup.py")
}

fn native_python() -> PathBuf {
    let candidate = PathBuf::from("/usr/bin/python3");
    assert!(
        candidate.is_file(),
        "these tests need a native Linux /usr/bin/python3 fixture"
    );
    candidate
}

fn elf(path: &Path) {
    fs::write(path, b"\x7fELF\x02\x01\x01\x00").unwrap();
}

fn write_fake_engine(root: &Path) -> PathBuf {
    let path = root.join("fake-engine.py");
    let script = r#"import json, pathlib, sys, time
args = sys.argv[1:]
def value(flag):
    return args[args.index(flag) + 1] if flag in args else None
install = pathlib.Path(value("--install"))
repo = pathlib.Path(value("--repo"))
skip = set((value("--skip") or "").split(","))
if (repo / ".checkout").exists():
    steps = ["doctor", "sources", "runtime", "ingest", "lift", "done"]
else:
    steps = ["doctor", "ingest", "lift", "shaders", "done"]
step = next(s for s in steps if s not in skip)
visible = [s for s in steps if s not in ("doctor", "link")]
index = visible.index(step) + 1 if step in visible else len(visible)
print(f"@progress setup {index} {len(visible)}")
print(f"fake-engine begin {step}")

def manifest():
    path = install / "build" / "install-manifest.json"
    try:
        data = json.loads(path.read_text())
    except Exception:
        data = {}
    return path, data

def save(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2) + "\n")

if step == "sources":
    (repo / "third_party" / "nxrecomp").mkdir(parents=True, exist_ok=True)
elif step == "runtime":
    (repo / "third_party" / "fefw-recomp" / "build" / "runtime-gfx").mkdir(parents=True, exist_ok=True)
elif step == "ingest":
    (install / "exefs").mkdir(parents=True, exist_ok=True)
    nso = bytearray(0x60)
    nso[:4] = b"NSO0"
    (install / "exefs" / "main").write_bytes(bytes(nso))
    (install / "romfs").mkdir(parents=True, exist_ok=True)
    (install / "romfs" / ".keep").write_text("fixture\n")
elif step == "lift":
    if (install / ".fail-lift").exists():
        print("controlled engine: lift failure requested")
        sys.exit(3)
    if (install / ".slow-lift").exists():
        time.sleep(30)
    modules = ["main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld"]
    for module in modules:
        directory = install / "build" / "lift" / module
        directory.mkdir(parents=True, exist_ok=True)
        (directory / f"module_{module}.cpp").write_text("// controlled lift\n")
        print(f"@progress lift {modules.index(module) + 1} {len(modules)}")
    path, data = manifest()
    data["lift"] = {"main": "controlled", "modules": modules}
    save(path, data)
elif step == "shaders":
    (install / "shader_cache" / "spirv").mkdir(parents=True, exist_ok=True)
    (install / "shader_cache" / "spirv" / ".keep").write_text("fixture\n")
elif step == "done":
    (install / "nxrt.ini").write_text("[xc2]\n")
    (install / "launch.env").write_text("NXRT_FS_ROMFS=game/romfs-301\n")
print(f"fake-engine end {step}")
"#;
    fs::write(&path, script).unwrap();
    path
}

/// Copy the read-only reference base so `prepare_adapter` verifies its pinned SHA-256 and applies
/// the embedded diff. The upstream *invocations* are redirected to the controlled script.
fn install_fixture(root: &Path, with_existing_install: bool) -> PathBuf {
    let app = root.join("app");
    fs::create_dir_all(app.join("engine")).unwrap();
    fs::copy(reference_engine(), app.join("engine").join("xc2_setup.py")).unwrap();

    let dump = root.join("dump");
    fs::create_dir_all(dump.join("exefs")).unwrap();
    fs::create_dir_all(dump.join("romfs")).unwrap();
    let mut nso = vec![0u8; 0x60];
    nso[..4].copy_from_slice(b"NSO0");
    fs::write(dump.join("exefs").join("main"), &nso).unwrap();
    fs::write(dump.join("romfs").join(".keep"), b"fixture\n").unwrap();

    elf(&root.join("zig"));
    write_fake_engine(root);

    if with_existing_install {
        fs::create_dir_all(root.join("exefs")).unwrap();
        fs::write(root.join("exefs").join("main"), &nso).unwrap();
        fs::create_dir_all(root.join("romfs")).unwrap();
        fs::write(root.join("xc2_boot.exe"), b"MZ existing fixture").unwrap();
        for module in MODULES {
            let dir = root.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"// existing\n").unwrap();
        }
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(
            root.join("build").join("install-manifest.json"),
            br#"{"lift":{"main":"existing"},"link":{"main":"existing"},"keep":"upstream"}"#,
        )
        .unwrap();
        fs::write(root.join("nxrt.ini"), b"[xc2]\n").unwrap();
        fs::write(root.join("launch.env"), b"X=1\n").unwrap();
    }
    root.join("fake-engine.py")
}

fn config(root: &Path, translation: bool, resume: bool) -> SetupSessionConfig {
    SetupSessionConfig {
        request: SetupRequest {
            python: native_python(),
            payload_root: root.join("app"),
            install_root: root.to_path_buf(),
            input: GameInput::Dump(root.join("dump")),
            jobs: 1,
            dry_run: false,
            skip: Vec::new(),
            aoc_dir: None,
        },
        options: SetupRunOptions {
            mode: SetupMode::Package,
            translation,
            resume,
            jobs: 1,
            install_root_explicit: true,
            run_upstream_doctor: false,
            free_data_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 2),
            free_cache_bytes_override: Some(launcher_core::setup::MIN_FREE_BYTES * 2),
            available_memory_override: Some(64 * 1024 * 1024 * 1024),
            data_dir: Some(root.to_path_buf()),
            cache_dir: Some(root.to_path_buf()),
            managed_venv: false,
            ..SetupRunOptions::default()
        },
        native: NativeLinuxSetup {
            zig: Some(root.join("zig")),
            host_is_linux: true,
            search_path: false,
        },
        reset_shader_cache: false,
    }
}

/// Production `SystemRunner` for every upstream step. Link is answered by a controlled adapter;
/// it writes the same two facts the orchestrator verifies (`xc2_boot.exe` and a non-empty manifest
/// `link` entry) without invoking Zig or the retail reference linker.
struct ControlledRunner {
    inner: SystemRunner,
    fake_engine: PathBuf,
    upstream_calls: AtomicUsize,
    link_calls: AtomicUsize,
    seen: Arc<Mutex<Vec<String>>>,
}

impl ControlledRunner {
    fn new(fake_engine: PathBuf) -> Self {
        Self {
            inner: SystemRunner,
            fake_engine,
            upstream_calls: AtomicUsize::new(0),
            link_calls: AtomicUsize::new(0),
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn rewrite(&self, command: &AdapterCommand) -> AdapterCommand {
        let mut args = command.args.clone();
        if let Some(position) = args.iter().position(|arg| arg.ends_with(".py")) {
            args[position] = self.fake_engine.to_string_lossy().into_owned();
        }
        AdapterCommand {
            program: command.program.clone(),
            args,
            cwd: command.cwd.clone(),
            env: command.env.clone(),
        }
    }

    fn link(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
        self.link_calls.fetch_add(1, Ordering::Relaxed);
        self.seen.lock().unwrap().push("link".into());
        let install = &command.cwd;
        fs::write(install.join("xc2_boot.exe"), b"MZ controlled link")
            .map_err(|e| e.to_string())?;
        let manifest = install.join("build").join("install-manifest.json");
        let mut value = fs::read(&manifest)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        value["link"] = serde_json::json!({"main": "controlled"});
        if let Some(parent) = manifest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&manifest, serde_json::to_vec_pretty(&value).unwrap())
            .map_err(|e| e.to_string())?;
        Ok(CommandOutput {
            status: 0,
            stdout: "native compile 1/1 controlled\n".into(),
            stderr: String::new(),
        })
    }
}

impl CommandRunner for ControlledRunner {
    fn run(&self, command: &AdapterCommand) -> Result<CommandOutput, String> {
        if command.args.iter().any(|arg| arg == "--linux-link") {
            return self.link(command);
        }
        self.upstream_calls.fetch_add(1, Ordering::Relaxed);
        self.seen
            .lock()
            .unwrap()
            .push(command.args.join(" ").to_string());
        self.inner.run(&self.rewrite(command))
    }

    fn run_cancellable(
        &self,
        command: &AdapterCommand,
        cancel: &launcher_core::setup::CancelToken,
        log: &mut dyn Write,
    ) -> Result<CommandOutput, String> {
        if command.args.iter().any(|arg| arg == "--linux-link") {
            let output = self.link(command)?;
            let _ = writeln!(log, "{}", output.stdout.trim_end());
            return Ok(output);
        }
        self.upstream_calls.fetch_add(1, Ordering::Relaxed);
        self.seen
            .lock()
            .unwrap()
            .push(command.args.join(" ").to_string());
        self.inner
            .run_cancellable(&self.rewrite(command), cancel, log)
    }
}

fn run_session(
    root: &Path,
    translation: bool,
    resume: bool,
    hook: Option<Arc<dyn TranslationHook>>,
    runner: Arc<ControlledRunner>,
) -> (launcher_core::setup::SetupSnapshot, Arc<ControlledRunner>) {
    let session =
        SetupSession::start_with_runner(config(root, translation, resume), hook, runner.clone());
    (session.join(), runner)
}

fn read_status(root: &Path) -> serde_json::Value {
    let text = fs::read_to_string(root.join("setup").join("status.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn read_manifest(root: &Path) -> serde_json::Value {
    let text = fs::read_to_string(root.join("build").join("install-manifest.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn controlled_engine_runs_the_whole_pipeline_through_the_production_runner() {
    let temp = TempDir::new("complete");
    let fake = install_fixture(temp.path(), false);
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, runner) = run_session(temp.path(), false, false, None, runner);
    assert_eq!(
        snapshot.state,
        SetupRunState::Complete,
        "{:?}",
        snapshot.error
    );
    assert_eq!(snapshot.overall.done, snapshot.overall.total);
    assert_eq!(snapshot.steps.len(), 6);
    assert!(snapshot
        .steps
        .iter()
        .all(|step| step.state == StepRunState::Done));
    assert!(temp.path().join("exefs").join("main").is_file());
    assert!(temp.path().join("romfs").is_dir());
    assert!(temp.path().join("xc2_boot.exe").is_file());
    assert!(temp.path().join("shader_cache").join("spirv").is_dir());
    assert!(temp.path().join("nxrt.ini").is_file());
    assert!(temp.path().join("launch.env").is_file());
    assert!(runner.upstream_calls.load(Ordering::Relaxed) >= 4);
    assert_eq!(runner.link_calls.load(Ordering::Relaxed), 1);
    let manifest = read_manifest(temp.path());
    assert_eq!(manifest["launcher_setup"]["schema"], 1);
    for step in ["ingest", "lift", "link", "shaders", "done"] {
        assert_eq!(manifest["launcher_setup"]["steps"][step]["state"], "done");
    }
    assert_eq!(read_status(temp.path())["state"], "done");
}

#[test]
fn progress_lines_fill_step_counters_and_checkpoints_in_the_snapshot() {
    let temp = TempDir::new("progress");
    let fake = install_fixture(temp.path(), false);
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, _) = run_session(temp.path(), false, false, None, runner);
    let lift = snapshot
        .steps
        .iter()
        .find(|step| step.id == "lift")
        .unwrap();
    assert_eq!(lift.progress.map(|p| (p.done, p.total)), Some((7, 7)));
    assert!(lift.checkpoints.iter().any(|p| p.done == 1));
    assert!(lift.checkpoints.iter().any(|p| p.done == 7));
    let link = snapshot
        .steps
        .iter()
        .find(|step| step.id == "link")
        .unwrap();
    assert!(link.checkpoints.iter().any(|p| p.done == 1 && p.total == 1));
    assert!(snapshot.fraction() >= 0.999, "{}", snapshot.fraction());
}

#[test]
fn translation_hook_is_inserted_between_ingest_and_lift_and_its_artifact_is_recorded() {
    struct Hook;
    impl TranslationHook for Hook {
        fn prepare_before_lift(
            &self,
            request: &SetupRequest,
            log: &mut dyn Write,
        ) -> Result<(), String> {
            writeln!(log, "controlled translation hook").unwrap();
            let dir = request.install_root.join("build").join("exefs-patched");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("m3_state.json"), b"{}").unwrap();
            Ok(())
        }
    }
    let temp = TempDir::new("translation");
    let fake = install_fixture(temp.path(), false);
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, _) = run_session(temp.path(), true, false, Some(Arc::new(Hook)), runner);
    assert_eq!(
        snapshot.state,
        SetupRunState::Complete,
        "{:?}",
        snapshot.error
    );
    let ids: Vec<&str> = snapshot.steps.iter().map(|step| step.id).collect();
    assert_eq!(
        ids,
        [
            "doctor",
            "ingest",
            "translation",
            "lift",
            "link",
            "shaders",
            "done"
        ]
    );
    assert!(temp
        .path()
        .join("build")
        .join("exefs-patched")
        .join("m3_state.json")
        .is_file());
    assert!(snapshot
        .log_tail
        .iter()
        .any(|line| line.contains("controlled translation hook")));
}

#[test]
fn resume_reuses_verified_imported_steps_without_rerunning_them() {
    let temp = TempDir::new("resume-import");
    let fake = install_fixture(temp.path(), true);
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, runner) = run_session(temp.path(), false, true, None, runner);
    assert_eq!(
        snapshot.state,
        SetupRunState::Complete,
        "{:?}",
        snapshot.error
    );
    for id in ["ingest", "lift", "link"] {
        let step = snapshot.steps.iter().find(|step| step.id == id).unwrap();
        assert_eq!(step.state, StepRunState::Skipped, "{id}: {:?}", step.detail);
    }
    let _ = runner;
    let log = fs::read_to_string(temp.path().join("work").join("setup.log")).unwrap();
    assert!(
        !log.contains("fake-engine begin ingest"),
        "ingest must not be invoked again:\n{log}"
    );
}

#[test]
fn resume_keeps_upstream_manifest_keys_and_updates_launcher_setup() {
    let temp = TempDir::new("manifest");
    let fake = install_fixture(temp.path(), true);
    let runner = Arc::new(ControlledRunner::new(fake));
    let _ = run_session(temp.path(), false, true, None, runner);
    let manifest = read_manifest(temp.path());
    assert_eq!(manifest["keep"], "upstream");
    assert!(manifest["lift"].as_object().is_some_and(|m| !m.is_empty()));
    assert!(manifest["link"].as_object().is_some_and(|m| !m.is_empty()));
    assert_eq!(manifest["launcher_setup"]["steps"]["done"]["state"], "done");
}

#[test]
fn a_failed_engine_step_reports_the_step_and_reason() {
    let temp = TempDir::new("failure");
    let fake = install_fixture(temp.path(), false);
    fs::write(temp.path().join(".fail-lift"), b"1").unwrap();
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, _) = run_session(temp.path(), false, false, None, runner);
    assert_eq!(snapshot.state, SetupRunState::Failed);
    let lift = snapshot
        .steps
        .iter()
        .find(|step| step.id == "lift")
        .unwrap();
    assert_eq!(lift.state, StepRunState::Failed);
    let error = snapshot.error.expect("an error");
    assert!(error.contains("lift"), "{error}");
    assert!(error.contains("IncompleteLift"), "{error}");
    assert_eq!(read_status(temp.path())["state"], "error");
}

#[test]
fn a_successful_ingest_without_artifacts_is_rejected() {
    let temp = TempDir::new("ingest-artifact");
    let fake = install_fixture(temp.path(), false);
    // Remove the dump's real contents but keep the directory, so the doctor passes the input
    // shape while the controlled engine intentionally does not write exefs/romfs.
    fs::remove_dir_all(temp.path().join("dump").join("exefs")).unwrap();
    fs::create_dir_all(temp.path().join("dump").join("exefs")).unwrap();
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, _) = run_session(temp.path(), false, false, None, runner);
    // The doctor rejects the empty fixture before the engine runs; either way Setup must not lie.
    assert_ne!(snapshot.state, SetupRunState::Complete);
    assert!(snapshot.error.is_some());
}

#[test]
fn cancel_during_a_running_step_is_reported_as_cancelled_and_keeps_earlier_artifacts() {
    let temp = TempDir::new("cancel");
    let fake = install_fixture(temp.path(), false);
    fs::write(temp.path().join(".slow-lift"), b"1").unwrap();
    let runner = Arc::new(ControlledRunner::new(fake));
    let session = SetupSession::start_with_runner(config(temp.path(), false, false), None, runner);
    // Wait until the sleeping lift step is actually running. Cancelling between ingest and lift
    // would leave the lift pending, which is a different state from the interrupted step this
    // test covers.
    let mut lift_running = false;
    for _ in 0..500 {
        let snapshot = session.snapshot();
        if snapshot
            .steps
            .iter()
            .any(|step| step.id == "lift" && step.state == StepRunState::Running)
        {
            lift_running = true;
            break;
        }
        if !snapshot.running {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        lift_running,
        "the lift step must be running before cancellation"
    );
    session.cancel();
    let snapshot = session.wait();
    assert_eq!(
        snapshot.state,
        SetupRunState::Cancelled,
        "{:?}",
        snapshot.error
    );
    assert!(temp.path().join("exefs").join("main").is_file());
    let lift = snapshot
        .steps
        .iter()
        .find(|step| step.id == "lift")
        .unwrap();
    assert_eq!(lift.state, StepRunState::Cancelled);

    // A fresh session resumes from the ingest artifact and reaches completion.
    fs::remove_file(temp.path().join(".slow-lift")).unwrap();
    let runner = Arc::new(ControlledRunner::new(temp.path().join("fake-engine.py")));
    let resumed =
        SetupSession::start_with_runner(config(temp.path(), false, true), None, runner).join();
    assert_eq!(
        resumed.state,
        SetupRunState::Complete,
        "{:?}",
        resumed.error
    );
    let ingest = resumed
        .steps
        .iter()
        .find(|step| step.id == "ingest")
        .unwrap();
    assert_eq!(ingest.state, StepRunState::Skipped);
}

#[test]
fn cancel_before_the_first_step_never_claims_success() {
    let temp = TempDir::new("cancel-before");
    let fake = install_fixture(temp.path(), false);
    let runner = Arc::new(ControlledRunner::new(fake));
    let session = SetupSession::start_with_runner(config(temp.path(), false, false), None, runner);
    session.cancel();
    let snapshot = session.wait();
    assert_ne!(snapshot.state, SetupRunState::Complete);
    assert!(matches!(
        snapshot.state,
        SetupRunState::Cancelled | SetupRunState::Failed
    ));
    assert!(!temp.path().join("xc2_boot.exe").exists());
}

#[test]
fn log_tail_contains_the_controlled_engine_output_and_never_a_secret() {
    let temp = TempDir::new("log");
    let fake = install_fixture(temp.path(), false);
    let runner = Arc::new(ControlledRunner::new(fake));
    let (snapshot, _) = run_session(temp.path(), false, false, None, runner);
    let log = fs::read_to_string(temp.path().join("work").join("setup.log")).unwrap();
    assert!(log.contains("fake-engine begin ingest"));
    assert!(log.contains("fake-engine end done"));
    assert!(snapshot
        .log_tail
        .iter()
        .any(|line| line.contains("fake-engine")));
    assert!(!log.contains("token"));
    assert!(!log.contains("password"));
}

#[test]
fn initial_snapshot_is_pending_and_fraction_is_bounded() {
    let temp = TempDir::new("initial");
    let fake = install_fixture(temp.path(), false);
    fs::write(temp.path().join(".slow-lift"), b"1").unwrap();
    let runner = Arc::new(ControlledRunner::new(fake));
    let session = SetupSession::start_with_runner(config(temp.path(), false, false), None, runner);
    let first = session.snapshot();
    assert!(first.running);
    assert_eq!(first.overall.total, 6);
    assert!((0.0..=1.0).contains(&first.fraction()));
    session.cancel();
    let _ = session.wait();
}

#[test]
fn checkout_mode_runs_sources_and_runtime_before_ingest() {
    let temp = TempDir::new("checkout");
    let fake = install_fixture(temp.path(), false);
    let runner = Arc::new(ControlledRunner::new(fake));
    let mut cfg = config(temp.path(), false, false);
    cfg.options.mode = SetupMode::Checkout;
    // Checkout payload lives under the checkout root, not <install>/app/engine.
    let payload = temp.path().join("checkout");
    fs::create_dir_all(payload.join("tools").join("setup")).unwrap();
    fs::create_dir_all(payload.join("engine")).unwrap();
    fs::copy(
        reference_engine(),
        payload.join("tools").join("setup").join("xc2_setup.py"),
    )
    .unwrap();
    fs::copy(
        reference_engine(),
        payload.join("engine").join("xc2_setup.py"),
    )
    .unwrap();
    fs::write(payload.join(".checkout"), b"1").unwrap();
    cfg.request.payload_root = payload;
    let session = SetupSession::start_with_runner(cfg, None, runner);
    let snapshot = session.join();
    assert_eq!(
        snapshot.state,
        SetupRunState::Complete,
        "{:?}",
        snapshot.error
    );
    let ids: Vec<&str> = snapshot.steps.iter().map(|step| step.id).collect();
    assert_eq!(
        ids,
        ["doctor", "sources", "runtime", "ingest", "lift", "link", "done"]
    );
    assert!(temp
        .path()
        .join("checkout")
        .join("third_party")
        .join("nxrecomp")
        .is_dir());
}
