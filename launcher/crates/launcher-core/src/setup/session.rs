// SPDX-License-Identifier: GPL-3.0-or-later
//! Background Setup session.
//!
//! The GUI never starts a process: it asks `launcher-core` for a [`SetupSession`], which owns the
//! worker thread, the [`SetupOrchestrator`] and the [`SystemRunner`]. Snapshots are published
//! after every step and expose exactly what the page renders: per-step state, overall progress,
//! the `work/setup.log` tail and the failure reason.
//!
//! Pause and cancel both set the same [`CancelToken`]. Upstream's "Pause setup" is a
//! cancellation of the in-flight step; resuming starts a new session whose orchestrator skips the
//! steps whose artifacts already exist. They stay separate methods so the UI can word the action
//! differently so the UI never describes a cancelled step as a suspended process.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::native_link::{CommandRunner, NativeLinuxSetup, SystemRunner};
use super::orchestrator::{
    read_log_tail, SetupObserver, SetupOrchestrator, SetupRunOptions, SetupRunState, StepProgress,
    StepRun, StepRunState, TranslationHook,
};
use super::{pipeline_steps, setup_log_path, CancelToken, SetupRequest};

/// Everything the worker needs. The request is the same one the orchestrator already takes; the
/// native toolchain is explicit so the GUI cannot silently search a different Zig.
#[derive(Clone, Debug)]
pub struct SetupSessionConfig {
    pub request: SetupRequest,
    pub options: SetupRunOptions,
    pub native: NativeLinuxSetup,
    /// Clear the translated shader cache on the worker thread before starting the orchestrator so
    /// slow filesystems (such as exFAT) cannot block the UI thread while removing thousands of
    /// `.spv` files.
    pub reset_shader_cache: bool,
}

/// One immutable view of the session. Cloned by the GUI on every poll; never contains a process
/// handle or a live file handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupSnapshot {
    pub running: bool,
    pub state: SetupRunState,
    pub steps: Vec<StepRun>,
    pub overall: StepProgress,
    pub log_tail: Vec<String>,
    pub error: Option<String>,
    pub log_path: PathBuf,
    pub jobs: u32,
}

impl SetupSnapshot {
    /// `0.0..=1.0` for a progress bar. A step-level counter is used when the overall counter has
    /// not advanced yet (the engine reports those separately).
    pub fn fraction(&self) -> f32 {
        if self.overall.total == 0 {
            return 0.0;
        }
        let mut done = self.overall.done.min(self.overall.total) as f32;
        if let Some(step) = self
            .steps
            .iter()
            .find(|step| step.state == StepRunState::Running)
        {
            if let Some(progress) = step.progress {
                if progress.total > 0 {
                    let within = progress.done.min(progress.total) as f32 / progress.total as f32;
                    done = (done + within).min(self.overall.total as f32);
                }
            }
        }
        (done / self.overall.total as f32).clamp(0.0, 1.0)
    }

    pub fn is_running(&self) -> bool {
        self.running
    }
}

struct SessionInner {
    snapshot: Mutex<SetupSnapshot>,
    cancel: CancelToken,
}

impl SessionInner {
    fn lock(&self) -> MutexGuard<'_, SetupSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A running (or finished) setup. Dropping the session detaches the worker; `pause`/`cancel`
/// remain the explicit way to stop it.
pub struct SetupSession {
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SetupSession {
    /// Start with the production [`SystemRunner`].
    pub fn start(
        config: SetupSessionConfig,
        translation: Option<Arc<dyn TranslationHook>>,
    ) -> Self {
        Self::start_with_runner(config, translation, Arc::new(SystemRunner))
    }

    /// Start with an injected runner. Used by tests; the GUI uses [`Self::start`].
    pub fn start_with_runner(
        config: SetupSessionConfig,
        translation: Option<Arc<dyn TranslationHook>>,
        runner: Arc<dyn CommandRunner + Send + Sync>,
    ) -> Self {
        let log_path = setup_log_path(&config.request.install_root);
        let steps = pipeline_steps(config.options.mode, config.options.translation)
            .into_iter()
            .map(|spec| StepRun {
                id: spec.id,
                title: spec.title,
                state: StepRunState::Pending,
                progress: None,
                checkpoints: Vec::new(),
                detail: String::new(),
            })
            .collect::<Vec<_>>();
        let total = steps.len();
        let inner = Arc::new(SessionInner {
            snapshot: Mutex::new(SetupSnapshot {
                running: true,
                state: SetupRunState::Running,
                steps,
                overall: StepProgress { done: 0, total },
                log_tail: read_log_tail(&log_path, 40),
                error: None,
                log_path,
                jobs: config.options.jobs,
            }),
            cancel: CancelToken::new(),
        });

        let worker = {
            let inner = Arc::clone(&inner);
            thread::Builder::new()
                .name("xc2-setup".into())
                .spawn(move || run_session(inner, config, translation, runner))
        };

        match worker {
            Ok(handle) => Self {
                inner,
                handle: Mutex::new(Some(handle)),
            },
            Err(error) => {
                {
                    let mut snapshot = inner.lock();
                    snapshot.running = false;
                    snapshot.state = SetupRunState::Failed;
                    snapshot.error = Some(format!("could not start the setup worker: {error}"));
                }
                Self {
                    inner,
                    handle: Mutex::new(None),
                }
            }
        }
    }

    pub fn snapshot(&self) -> SetupSnapshot {
        self.inner.lock().clone()
    }

    /// Ask the in-flight step to stop. Completed steps remain reusable, so a later Start can
    /// resume. Idempotent.
    pub fn pause(&self) {
        self.stop_with_note(
            "pause requested: the running step is being interrupted; completed steps stay reusable",
        );
    }

    /// Stop the run. Idempotent.
    pub fn cancel(&self) {
        self.stop_with_note("cancel requested: the running step is being interrupted");
    }

    fn stop_with_note(&self, note: &str) {
        self.inner.cancel.cancel();
        let mut snapshot = self.inner.lock();
        if snapshot.running {
            snapshot.error = Some(note.to_string());
        }
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    /// Block until the worker publishes its final snapshot. Intended for tests and orderly
    /// shutdown; the GUI polls [`Self::snapshot`] instead.
    pub fn wait(&self) -> SetupSnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Join the worker if it is still running and return the final snapshot.
    pub fn join(self) -> SetupSnapshot {
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.snapshot()
    }
}

fn run_session(
    inner: Arc<SessionInner>,
    config: SetupSessionConfig,
    translation: Option<Arc<dyn TranslationHook>>,
    runner: Arc<dyn CommandRunner + Send + Sync>,
) {
    if config.reset_shader_cache {
        {
            let mut snapshot = inner.lock();
            if let Some(step) = snapshot.steps.iter_mut().find(|step| step.id == "shaders") {
                step.state = StepRunState::Running;
                step.detail = "clearing translated shader cache".into();
            }
            snapshot
                .log_tail
                .push("Clearing translated shader cache before starting Setup...".into());
        }
        let inner_for_progress = Arc::clone(&inner);
        let reset_result = super::archive_shaders::reset_translated_cache_for_target_with_cancel(
            config.options.game,
            &config.request.install_root,
            config.options.build_target,
            &inner.cancel,
            &mut |removed| {
                if removed == 1 || removed % 50 == 0 {
                    let mut snapshot = inner_for_progress.lock();
                    if let Some(step) = snapshot.steps.iter_mut().find(|step| step.id == "shaders") {
                        step.detail = format!("clearing translated shader cache ({removed} removed)");
                    }
                }
            },
        );
        if let Err(detail) = reset_result {
            let mut snapshot = inner.lock();
            snapshot.running = false;
            if inner.cancel.is_cancelled() || detail == "cancelled" {
                snapshot.state = SetupRunState::Cancelled;
                snapshot.error = Some("setup cancelled while clearing the shader cache".into());
            } else {
                snapshot.state = SetupRunState::Failed;
                snapshot.error = Some(format!("Could not rebuild the shader cache: {detail}"));
            }
            return;
        }
        if inner.cancel.is_cancelled() {
            let mut snapshot = inner.lock();
            snapshot.running = false;
            snapshot.state = SetupRunState::Cancelled;
            snapshot.error = Some("setup cancelled after clearing the shader cache".into());
            return;
        }
    }
    let observer = SessionObserver {
        inner: Arc::clone(&inner),
    };
    let orchestrator = SetupOrchestrator {
        runner: runner.as_ref(),
        native: config.native,
        translation: translation.as_deref(),
        observer: Some(&observer),
        bootstrap_http: None,
    };
    let transport;
    let orchestrator = if matches!(config.options.bootstrap, super::BootstrapSource::Official) {
        transport = crate::proton_manager::UreqTransport;
        SetupOrchestrator {
            bootstrap_http: Some(&transport),
            ..orchestrator
        }
    } else {
        orchestrator
    };
    let report = orchestrator.run(&config.request, &config.options, &inner.cancel);
    let mut snapshot = inner.lock();
    snapshot.running = false;
    snapshot.state = report.state;
    snapshot.steps = report.steps;
    snapshot.overall = report.overall;
    snapshot.log_tail = read_log_tail(&report.log_path, 200);
    snapshot.error = report.error.map(|error| error.to_string());
    snapshot.log_path = report.log_path;
    snapshot.jobs = report.jobs;
}

struct SessionObserver {
    inner: Arc<SessionInner>,
}

impl SetupObserver for SessionObserver {
    fn publish(&self, snapshot: super::orchestrator::SetupSnapshot) {
        let mut current = self.inner.lock();
        current.running = true;
        current.state = snapshot.state;
        current.steps = snapshot.steps;
        current.overall = snapshot.overall;
        current.log_tail = snapshot.log_tail;
        current.error = snapshot.error;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::{GameInput, SetupMode};
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-session-{}-{tag}-{}",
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

    fn elf(path: &Path) {
        fs::write(path, b"\x7fELF\x02\x01\x01\x00").unwrap();
    }

    fn reference_base() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../runtime-native/vendor/xc2/setup")
            .join("xc2_setup.py")
    }

    fn install(root: &Path) {
        let engine = root.join("app").join("engine");
        fs::create_dir_all(&engine).unwrap();
        fs::copy(reference_base(), engine.join("xc2_setup.py")).unwrap();
        for module in crate::setup::native_link::EXPECTED_MODULES {
            let dir = root.join("build").join("lift").join(module);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("module_{module}.cpp")), b"//").unwrap();
        }
        fs::write(
            root.join("build").join("install-manifest.json"),
            br#"{"lift":{"main":"h"},"link":{"main":"h"}}"#,
        )
        .unwrap();
        fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
        fs::create_dir_all(root.join("shader_cache").join("spirv")).unwrap();
        fs::write(root.join("nxrt.ini"), b"[xc2]").unwrap();
        fs::write(root.join("launch.env"), b"X=1").unwrap();
        let exefs = root.join("exefs");
        fs::create_dir_all(&exefs).unwrap();
        let mut nso = vec![0u8; 0x60];
        nso[..4].copy_from_slice(b"NSO0");
        fs::write(exefs.join("main"), &nso).unwrap();
        fs::create_dir_all(root.join("romfs")).unwrap();
        let dump = root.join("dump");
        fs::create_dir_all(dump.join("exefs")).unwrap();
        fs::create_dir_all(dump.join("romfs")).unwrap();
        fs::write(dump.join("exefs").join("main"), &nso).unwrap();
        let zig = root.join("zig");
        elf(&zig);
    }

    struct Fake {
        calls: AtomicUsize,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl CommandRunner for Fake {
        fn run(
            &self,
            command: &super::super::native_link::AdapterCommand,
        ) -> Result<super::super::native_link::CommandOutput, String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let _ = command;
            Ok(super::super::native_link::CommandOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn config(root: &Path) -> SetupSessionConfig {
        SetupSessionConfig {
            request: SetupRequest {
                python: root.join("python3"),
                payload_root: root.join("app"),
                install_root: root.to_path_buf(),
                input: GameInput::Dump(root.join("dump")),
                jobs: 0,
                dry_run: false,
                skip: Vec::new(),
                aoc_dir: None,
            },
            options: SetupRunOptions {
                mode: SetupMode::Package,
                translation: false,
                resume: false,
                jobs: 2,
                install_root_explicit: true,
                run_upstream_doctor: false,
                free_data_bytes_override: Some(crate::setup::MIN_FREE_BYTES * 2),
                free_cache_bytes_override: Some(crate::setup::MIN_FREE_BYTES * 2),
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

    struct Hook;

    impl TranslationHook for Hook {
        fn prepare_before_lift(
            &self,
            request: &SetupRequest,
            log: &mut dyn Write,
        ) -> Result<(), String> {
            let _ = writeln!(log, "hook");
            let dir = request.install_root.join("build").join("exefs-patched");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("m3_state.json"), b"{}").unwrap();
            Ok(())
        }
    }

    #[test]
    fn session_runs_to_completion_and_publishes_a_final_snapshot() {
        let root = TempDir::new("complete");
        install(&root.0);
        elf(&root.0.join("python3"));
        let session = SetupSession::start_with_runner(config(&root.0), None, Arc::new(Fake::new()));
        let snapshot = session.wait();
        assert!(!snapshot.running);
        assert_eq!(snapshot.state, SetupRunState::Complete);
        assert_eq!(snapshot.overall.done, snapshot.overall.total);
        assert_eq!(snapshot.steps.len(), 6);
        assert!(snapshot.log_path.ends_with("work/setup.log"));
    }

    #[test]
    fn cancel_before_start_finishes_as_cancelled() {
        let root = TempDir::new("cancel");
        install(&root.0);
        elf(&root.0.join("python3"));
        let session = SetupSession::start_with_runner(config(&root.0), None, Arc::new(Fake::new()));
        session.cancel();
        let snapshot = session.wait();
        assert!(!snapshot.running);
        assert!(matches!(
            snapshot.state,
            SetupRunState::Cancelled | SetupRunState::Complete
        ));
    }

    #[test]
    fn translation_hook_runs_before_lift() {
        let root = TempDir::new("translation");
        install(&root.0);
        elf(&root.0.join("python3"));
        let mut cfg = config(&root.0);
        cfg.options.translation = true;
        let session =
            SetupSession::start_with_runner(cfg, Some(Arc::new(Hook)), Arc::new(Fake::new()));
        let snapshot = session.join();
        assert_eq!(
            snapshot.state,
            SetupRunState::Complete,
            "{:?}",
            snapshot.error
        );
        let names: Vec<&str> = snapshot.steps.iter().map(|step| step.id).collect();
        assert_eq!(
            names,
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
    }

    #[test]
    fn fraction_is_bounded_and_uses_the_running_step_counter() {
        let snapshot = SetupSnapshot {
            running: true,
            state: SetupRunState::Running,
            steps: vec![StepRun {
                id: "link",
                title: "Link",
                state: StepRunState::Running,
                progress: Some(StepProgress {
                    done: 50,
                    total: 100,
                }),
                checkpoints: Vec::new(),
                detail: String::new(),
            }],
            overall: StepProgress { done: 2, total: 4 },
            log_tail: Vec::new(),
            error: None,
            log_path: PathBuf::from("/g/work/setup.log"),
            jobs: 1,
        };
        assert!((snapshot.fraction() - 0.625).abs() < f32::EPSILON);
    }
}
