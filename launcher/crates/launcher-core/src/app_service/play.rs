// SPDX-License-Identifier: GPL-3.0-or-later
//! Play session application service.
//!
//! The GUI never constructs a process. This module owns the one allowed spawn for a game run:
//!
//! 1. the caller (the GUI composition root) must have an explicit install root and an existing
//!    executable, and supplies an [`ExecutionBackend`];
//! 2. the backend resolves a [`LaunchPlan`] (`program`, `args`, `cwd`, `env`);
//! 3. the service starts exactly that plan, in its own process group, with piped stdout/stderr;
//! 4. both streams are written to `work/logs/play-<stamp>.log` (the session log, also the
//!    runtime's `NXRT_LOG`) and `work/logs/play-<stamp>.err.txt`, and their last lines are
//!    published in an immutable [`PlaySnapshot`] for the view layer to poll;
//! 5. the service reports `Running` / `Complete` / `Failed` / `Cancelled` and the exit code.
//!
//! Stop is narrow: only the PID/process group created by this session is signalled. There is no
//! `killall`, no `wineserver -k` and no discovery of unrelated processes.

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::backend::{
    BackendId, ExecutionBackend, InstallKind, LaunchPlan, LaunchRequest, LaunchTarget,
};

/// Lines kept in memory for the GUI tail. The full log stays on disk.
pub const PLAY_TAIL_LINES: usize = 200;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const TERM_GRACE: Duration = Duration::from_millis(500);

/// Everything the service needs to start a session. Consent is an explicit boolean because the
/// current directory is never treated as consent.
#[derive(Clone)]
pub struct PlaySessionConfig {
    pub target: LaunchTarget,
    pub request: LaunchRequest,
    pub backend: Arc<dyn ExecutionBackend>,
    /// Human-readable install root; used only for error messages.
    pub install_root: PathBuf,
    /// True when `XC2_INSTALL_ROOT` (or an explicit picker) chose the root.
    pub install_root_explicit: bool,
}

/// Why a play session could not be started. These are returned synchronously; a process that
/// starts and then fails is reported through [`PlaySnapshot`] instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayStartError {
    /// No explicitly chosen install root. The current directory is not consent.
    NoConsent(String),
    /// The executable (package) or developer script (checkout) does not exist.
    ExecutableMissing(String),
    /// Another session owns the same run directory.
    AlreadyRunning(String),
    /// The backend reports it cannot run this target.
    BackendUnavailable(String),
    /// `ExecutionBackend::plan` failed.
    Plan(String),
    /// The process could not be spawned or the log files could not be created.
    Spawn(String),
    /// Log directory/file creation failed.
    Io(String),
}

impl fmt::Display for PlayStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlayStartError::NoConsent(s)
            | PlayStartError::ExecutableMissing(s)
            | PlayStartError::AlreadyRunning(s)
            | PlayStartError::BackendUnavailable(s)
            | PlayStartError::Plan(s)
            | PlayStartError::Spawn(s)
            | PlayStartError::Io(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for PlayStartError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayRunState {
    Running,
    Complete,
    Failed,
    Cancelled,
}

impl PlayRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            PlayRunState::Running => "running",
            PlayRunState::Complete => "complete",
            PlayRunState::Failed => "failed",
            PlayRunState::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, PlayRunState::Running)
    }
}

/// One immutable view of a play session. Cloned by the GUI on every poll; it never contains a
/// process handle or an open file handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaySnapshot {
    pub running: bool,
    pub state: PlayRunState,
    pub backend: Option<BackendId>,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    /// `work/logs/play-<stamp>.log` (session/runtime log) and `.err.txt` (stderr).
    pub log_path: PathBuf,
    pub stderr_path: PathBuf,
    pub log_tail: Vec<String>,
    pub stderr_tail: Vec<String>,
    pub error: Option<String>,
    /// Unix seconds when the process was started, or `None` before the session exists.
    pub started_at: Option<u64>,
}

impl PlaySnapshot {
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Short chip label for the Play page.
    pub fn state_label(&self) -> String {
        match self.state {
            PlayRunState::Running => match self.pid {
                Some(pid) => format!("Running (pid {pid})"),
                None => "Running".into(),
            },
            PlayRunState::Complete => "Complete".into(),
            PlayRunState::Failed => match self.exit_code {
                Some(code) => format!("Failed (exit {code})"),
                None => "Failed".into(),
            },
            PlayRunState::Cancelled => "Cancelled".into(),
        }
    }
}

struct SessionInner {
    snapshot: Mutex<PlaySnapshot>,
    cancel: AtomicBool,
}

impl SessionInner {
    fn lock(&self) -> MutexGuard<'_, PlaySnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A running (or finished) play session. Dropping it detaches the worker; `cancel`/`wait` remain
/// the explicit way to stop or observe it.
pub struct PlaySession {
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for PlaySession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot();
        f.debug_struct("PlaySession")
            .field("running", &snapshot.running)
            .field("state", &snapshot.state)
            .field("pid", &snapshot.pid)
            .finish()
    }
}

impl PlaySession {
    /// Start the process described by `config`. All validation (consent, executable, backend
    /// capability, plan, spawn) happens before this returns, so a rejected start leaves no
    /// child process behind.
    pub fn start(config: PlaySessionConfig) -> Result<Self, PlayStartError> {
        if !config.install_root_explicit {
            return Err(PlayStartError::NoConsent(format!(
                "Play needs an explicitly chosen install root (XC2_INSTALL_ROOT or a folder picker); {} is not consent",
                config.install_root.display()
            )));
        }
        ensure_executable(&config.target)?;

        let key = claim_key(&config.target.run_dir);
        let claim = ActiveClaim::acquire(key.clone())?;

        let stamp = next_stamp();
        let mut request = config.request.clone();
        request.session_stamp = Some(stamp);

        let capability = config.backend.capability(&config.target);
        if !capability.available {
            return Err(PlayStartError::BackendUnavailable(
                capability
                    .reason
                    .unwrap_or_else(|| "the execution backend is unavailable".into()),
            ));
        }
        // Create the per-install prefix (and copy a legacy `<install>/prefix` once) before the
        // process starts. This is the only place Play can create host state; `plan` stays pure.
        let prefix_state = config
            .backend
            .prepare(&config.target)
            .map_err(|error| PlayStartError::Plan(error.to_string()))?;
        let mut plan = config
            .backend
            .plan(&config.target, &request)
            .map_err(|error| PlayStartError::Plan(error.to_string()))?;

        // CPU scheduling is part of the authoritative launch plan: the launcher-owned policy is
        // resolved here, against the live topology and the runtime's own overrides, and never
        // written into the player's nxrt.ini. An unsupported selection leaves the runtime defaults
        // in place and is reported in the session header.
        crate::sched::apply_to_plan(
            &mut plan.env,
            &mut plan.notes,
            &config.target.nxrt_ini,
            request.sched,
        );

        // [nvn] ondemand: the native runtime translates a missing block in-process. The pinned
        // translator lives in the shared tools root as a directory bundle (the ELF needs the .NET
        // files beside it), which a backend plan cannot know; the service resolves that root here
        // once and hands the executable to the child. A value in the player's `launch.env` wins.
        // The Proton backend starts a Windows PE and cannot spawn this Linux ELF, so its plan keeps
        // the service off and a miss still goes to the dump folder for Setup.
        if plan.backend == BackendId::NativeLinux
            && !plan.env.contains_key("NXRT_NVN_SHADER_HARNESS")
        {
            let tools = crate::toolchain::ToolchainLayout::resolve(
                None,
                std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
                std::env::var_os("HOME").map(PathBuf::from),
            );
            if let Some(harness) = crate::setup::shader::play_ondemand_harness(
                Some(&tools.root),
                &config.target.launcher_dir,
            ) {
                plan.env.insert(
                    "NXRT_NVN_SHADER_HARNESS".into(),
                    harness.to_string_lossy().into_owned(),
                );
            }
        }

        let logs_dir = config.target.logs_dir.clone();
        fs::create_dir_all(&logs_dir).map_err(|error| {
            PlayStartError::Io(format!("could not create {}: {error}", logs_dir.display()))
        })?;
        let log_path = logs_dir.join(format!("play-{stamp}.log"));
        let stderr_path = logs_dir.join(format!("play-{stamp}.err.txt"));
        // Open both files once, before the child exists, and hand the handles to the worker. This
        // avoids re-opening (and truncating) a log the runtime may already be writing through its
        // own `NXRT_LOG` handle.
        let mut log_file = File::create(&log_path).map_err(|error| {
            PlayStartError::Io(format!("could not create {}: {error}", log_path.display()))
        })?;
        let stderr_file = File::create(&stderr_path).map_err(|error| {
            PlayStartError::Io(format!(
                "could not create {}: {error}",
                stderr_path.display()
            ))
        })?;
        {
            // Write the session header before the child starts so runtime log lines always follow
            // it. The handles stay open and are handed to the worker without re-truncating.
            let _ = writeln!(log_file, "# xc2 launcher play session");
            let _ = writeln!(log_file, "# command: {}", command_line(&plan));
            let _ = writeln!(log_file, "# backend: {}", plan.backend);
            let _ = writeln!(log_file, "# cwd: {}", plan.cwd.display());
            for note in &plan.notes {
                let _ = writeln!(log_file, "# {note}");
            }
            for (key, value) in &plan.env {
                let _ = writeln!(log_file, "# launch-env {key}={value}");
            }
            if let Some(state) = &prefix_state {
                let _ = writeln!(
                    log_file,
                    "# prefix: {} (compat {}, created={}, initialised={}, migration={:?})",
                    state.prefix.display(),
                    state.compat_data_path.display(),
                    state.created,
                    state.initialised,
                    state.migration
                );
            }
            let _ = log_file.flush();
        }

        let child = spawn_child(&plan)?;
        let pid = child.id();
        let inner = Arc::new(SessionInner {
            snapshot: Mutex::new(PlaySnapshot {
                running: true,
                state: PlayRunState::Running,
                backend: Some(plan.backend),
                pid: Some(pid),
                exit_code: None,
                log_path: log_path.clone(),
                stderr_path: stderr_path.clone(),
                log_tail: Vec::new(),
                stderr_tail: Vec::new(),
                error: None,
                started_at: Some(unix_now()),
            }),
            cancel: AtomicBool::new(false),
        });

        let child_slot = Arc::new(Mutex::new(Some(child)));
        let worker_child = Arc::clone(&child_slot);
        let worker_inner = Arc::clone(&inner);
        let worker = thread::Builder::new()
            .name("xc2-play".into())
            .spawn(move || run_session(worker_inner, worker_child, claim, log_file, stderr_file));

        match worker {
            Ok(handle) => Ok(Self {
                inner,
                handle: Mutex::new(Some(handle)),
            }),
            Err(error) => {
                // The closure (and the claim) were dropped. Kill the child that never got a worker.
                if let Some(mut child) = child_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                {
                    let mut snapshot = inner.lock();
                    snapshot.running = false;
                    snapshot.state = PlayRunState::Failed;
                    snapshot.error = Some(format!("could not start the play worker: {error}"));
                }
                Err(PlayStartError::Io(format!(
                    "could not start the play worker: {error}"
                )))
            }
        }
    }

    pub fn snapshot(&self) -> PlaySnapshot {
        self.inner.lock().clone()
    }

    /// Ask the worker to stop only this session's process group. Idempotent.
    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
        let mut snapshot = self.inner.lock();
        if snapshot.running {
            snapshot.error = Some("stop requested: the game process is being terminated".into());
        }
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    /// Block until the worker publishes its final snapshot. Intended for tests and orderly
    /// shutdown; the GUI polls [`Self::snapshot`] instead.
    pub fn wait(&self) -> PlaySnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Join the worker and return the final snapshot.
    pub fn join(self) -> PlaySnapshot {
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

impl Drop for PlaySession {
    fn drop(&mut self) {
        // Never leave a child running when the session object is dropped. `cancel` is still the
        // explicit path; this is a safety net for an accidental drop.
        if self.inner.lock().running {
            self.inner.cancel.store(true, Ordering::SeqCst);
        }
    }
}

fn ensure_executable(target: &LaunchTarget) -> Result<(), PlayStartError> {
    match target.kind {
        InstallKind::Package => {
            if target.executable.is_file() {
                Ok(())
            } else {
                Err(PlayStartError::ExecutableMissing(format!(
                    "the game executable was not found at {}; run Setup first",
                    target.executable.display()
                )))
            }
        }
        InstallKind::Checkout => match &target.checkout_script {
            Some(script) if script.is_file() => Ok(()),
            Some(script) => Err(PlayStartError::ExecutableMissing(format!(
                "the checkout launch script was not found at {}",
                script.display()
            ))),
            None => Err(PlayStartError::ExecutableMissing(
                "checkout mode requires the developer launch script".into(),
            )),
        },
    }
}

fn claim_key(run_dir: &std::path::Path) -> PathBuf {
    fs::canonicalize(run_dir).unwrap_or_else(|_| run_dir.to_path_buf())
}

fn active_roots() -> &'static Mutex<BTreeSet<PathBuf>> {
    static ACTIVE: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Process-wide guard keyed by run directory. It prevents a second Play session from starting
/// while the first still owns the same install, without blocking sessions in other tests/sessions.
struct ActiveClaim {
    key: PathBuf,
}

impl ActiveClaim {
    fn acquire(key: PathBuf) -> Result<Self, PlayStartError> {
        let mut roots = active_roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if roots.contains(&key) {
            return Err(PlayStartError::AlreadyRunning(format!(
                "the game is already running from {}",
                key.display()
            )));
        }
        roots.insert(key.clone());
        Ok(Self { key })
    }
}

impl Drop for ActiveClaim {
    fn drop(&mut self) {
        let mut roots = active_roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        roots.remove(&self.key);
    }
}

fn next_stamp() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = unix_now();
    loop {
        let last = LAST.load(Ordering::Relaxed);
        let next = now.max(last.saturating_add(1));
        if LAST
            .compare_exchange(last, next, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            return next;
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn spawn_child(plan: &LaunchPlan) -> Result<Child, PlayStartError> {
    let mut command = Command::new(&plan.program);
    command
        .args(&plan.args)
        .current_dir(&plan.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in &plan.env {
        command.env(key, value);
    }
    for key in &plan.env_remove {
        command.env_remove(key);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group: stop can signal the whole tree created by this session and nothing
        // else on the host.
        command.process_group(0);
    }
    command.spawn().map_err(|error| {
        PlayStartError::Spawn(format!("could not start {}: {error}", plan.program))
    })
}

fn command_line(plan: &LaunchPlan) -> String {
    let mut out = plan.program.clone();
    for arg in &plan.args {
        out.push(' ');
        if arg.contains(char::is_whitespace) {
            out.push('"');
            out.push_str(arg);
            out.push('"');
        } else {
            out.push_str(arg);
        }
    }
    out
}

#[derive(Clone, Copy)]
enum StreamKind {
    Out,
    Err,
}

fn spawn_reader(
    reader: Box<dyn Read + Send>,
    kind: StreamKind,
    sender: std::sync::mpsc::Sender<(StreamKind, String)>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
                        buffer.pop();
                    }
                    let line = String::from_utf8_lossy(&buffer).into_owned();
                    if sender.send((kind, line)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
}

fn run_session(
    inner: Arc<SessionInner>,
    child_slot: Arc<Mutex<Option<Child>>>,
    claim: ActiveClaim,
    mut log: File,
    mut errors: File,
) {
    let mut child = match child_slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        Some(child) => child,
        None => {
            drop(claim);
            finalize(
                &inner,
                PlayRunState::Failed,
                None,
                Vec::new(),
                Vec::new(),
                Some("the play worker did not receive a process".into()),
            );
            return;
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (sender, receiver) = std::sync::mpsc::channel::<(StreamKind, String)>();
    let out_reader =
        stdout.map(|reader| spawn_reader(Box::new(reader), StreamKind::Out, sender.clone()));
    let err_reader =
        stderr.map(|reader| spawn_reader(Box::new(reader), StreamKind::Err, sender.clone()));
    drop(sender);

    let mut out_tail: VecDeque<String> = VecDeque::new();
    let mut err_tail: VecDeque<String> = VecDeque::new();

    loop {
        while let Ok((kind, line)) = receiver.try_recv() {
            match kind {
                StreamKind::Out => record(&mut log, &mut out_tail, line),
                StreamKind::Err => record(&mut errors, &mut err_tail, line),
            }
        }
        publish_tails(&inner, &out_tail, &err_tail);

        if inner.cancel.load(Ordering::SeqCst) {
            terminate(&mut child);
            let status = child.wait().ok();
            let _ = out_reader.map(JoinHandle::join);
            let _ = err_reader.map(JoinHandle::join);
            drain(
                &receiver,
                &mut log,
                &mut errors,
                &mut out_tail,
                &mut err_tail,
            );
            drop(claim);
            finalize(
                &inner,
                PlayRunState::Cancelled,
                status.and_then(|status| status.code()),
                out_tail.iter().cloned().collect(),
                err_tail.iter().cloned().collect(),
                Some("the run was stopped by the launcher; only this session's process group was signalled".into()),
            );
            return;
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = out_reader.map(JoinHandle::join);
                let _ = err_reader.map(JoinHandle::join);
                drain(
                    &receiver,
                    &mut log,
                    &mut errors,
                    &mut out_tail,
                    &mut err_tail,
                );
                let code = status.code().unwrap_or(-1);
                let (state, error) = if code == 0 {
                    (PlayRunState::Complete, None)
                } else {
                    (
                        PlayRunState::Failed,
                        Some(format!("the game exited with code {code}")),
                    )
                };
                drop(claim);
                finalize(
                    &inner,
                    state,
                    Some(code),
                    out_tail.iter().cloned().collect(),
                    err_tail.iter().cloned().collect(),
                    error,
                );
                return;
            }
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(error) => {
                terminate(&mut child);
                let _ = out_reader.map(JoinHandle::join);
                let _ = err_reader.map(JoinHandle::join);
                drain(
                    &receiver,
                    &mut log,
                    &mut errors,
                    &mut out_tail,
                    &mut err_tail,
                );
                drop(claim);
                finalize(
                    &inner,
                    PlayRunState::Failed,
                    None,
                    out_tail.iter().cloned().collect(),
                    err_tail.iter().cloned().collect(),
                    Some(format!("lost track of the game process: {error}")),
                );
                return;
            }
        }
    }
}

fn record(file: &mut File, tail: &mut VecDeque<String>, line: String) {
    let _ = writeln!(file, "{line}");
    let _ = file.flush();
    if tail.len() == PLAY_TAIL_LINES {
        tail.pop_front();
    }
    tail.push_back(line);
}

fn drain(
    receiver: &std::sync::mpsc::Receiver<(StreamKind, String)>,
    log: &mut File,
    errors: &mut File,
    out_tail: &mut VecDeque<String>,
    err_tail: &mut VecDeque<String>,
) {
    for (kind, line) in receiver.try_iter() {
        match kind {
            StreamKind::Out => record(log, out_tail, line),
            StreamKind::Err => record(errors, err_tail, line),
        }
    }
}

fn publish_tails(inner: &SessionInner, out_tail: &VecDeque<String>, err_tail: &VecDeque<String>) {
    let mut snapshot = inner.lock();
    if snapshot.running {
        snapshot.log_tail = out_tail.iter().cloned().collect();
        snapshot.stderr_tail = err_tail.iter().cloned().collect();
    }
}

fn finalize(
    inner: &SessionInner,
    state: PlayRunState,
    exit_code: Option<i32>,
    log_tail: Vec<String>,
    stderr_tail: Vec<String>,
    error: Option<String>,
) {
    let mut snapshot = inner.lock();
    snapshot.running = false;
    snapshot.state = state;
    snapshot.exit_code = exit_code;
    snapshot.log_tail = log_tail;
    snapshot.stderr_tail = stderr_tail;
    snapshot.error = error;
}

fn terminate(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    signal_group(pid, libc::SIGTERM);
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    // Always escalate to the whole group: even after the direct child exits, descendants in the
    // same group may ignore SIGTERM. The group id cannot be reused while members remain, so this
    // still addresses only the tree this session created.
    #[cfg(unix)]
    signal_group(pid, libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: i32) {
    if pid == 0 {
        return;
    }
    // The child was spawned as its own group leader (`process_group(0)`), so a negative pid
    // addresses only this session's tree. No process discovery and no global kill.
    unsafe {
        libc::kill(-(pid as i32), signal);
    }
}

#[cfg(not(unix))]
fn signal_group(_pid: u32, _signal: i32) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, CapabilityReport};
    use std::collections::BTreeMap;
    use std::path::Path;

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-play-{}-{tag}-{}",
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

    fn target(root: &Path) -> LaunchTarget {
        LaunchTarget {
            kind: InstallKind::Package,
            executable: root.join("xc2_boot.exe"),
            run_dir: root.to_path_buf(),
            launcher_dir: root.to_path_buf(),
            exefs: root.join("exefs"),
            romfs: root.join("romfs"),
            save_dir: root.join("save"),
            shader_cache: root.join("shader_cache/spirv"),
            missing_shaders: root.join("work/missing"),
            logs_dir: root.join("work/logs"),
            nxrt_ini: root.join("nxrt.ini"),
            launch_env: None,
            aoc_dir: None,
            checkout_script: None,
            platform_root: root.join("state/proton"),
        }
    }

    fn write_exe(root: &Path) {
        fs::write(root.join("xc2_boot.exe"), b"MZ").unwrap();
    }

    struct FixedBackend {
        plan: LaunchPlan,
        available: bool,
        plan_error: Option<String>,
    }

    impl FixedBackend {
        fn new(plan: LaunchPlan) -> Self {
            Self {
                plan,
                available: true,
                plan_error: None,
            }
        }
    }

    impl ExecutionBackend for FixedBackend {
        fn id(&self) -> BackendId {
            BackendId::Proton
        }

        fn capability(&self, _target: &LaunchTarget) -> CapabilityReport {
            if self.available {
                CapabilityReport::available(BackendId::Proton, vec!["test runner".into()])
            } else {
                CapabilityReport::unavailable(BackendId::Proton, "test runner is missing")
            }
        }

        fn plan(
            &self,
            _target: &LaunchTarget,
            _request: &LaunchRequest,
        ) -> Result<LaunchPlan, BackendError> {
            if let Some(error) = &self.plan_error {
                return Err(BackendError::Unavailable(error.clone()));
            }
            Ok(self.plan.clone())
        }
    }

    fn plan(program: &str, args: &[&str], cwd: &Path) -> LaunchPlan {
        LaunchPlan {
            backend: BackendId::Proton,
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: cwd.to_path_buf(),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            notes: vec!["controlled test plan".into()],
        }
    }

    fn config(root: &Path, plan: LaunchPlan) -> PlaySessionConfig {
        PlaySessionConfig {
            target: target(root),
            request: LaunchRequest::default(),
            backend: Arc::new(FixedBackend::new(plan)),
            install_root: root.to_path_buf(),
            install_root_explicit: true,
        }
    }

    #[test]
    fn start_requires_explicit_consent() {
        let dir = TempDir::new("consent");
        write_exe(&dir.0);
        let mut cfg = config(&dir.0, plan("/bin/true", &[], &dir.0));
        cfg.install_root_explicit = false;
        let error = PlaySession::start(cfg).unwrap_err();
        assert!(matches!(error, PlayStartError::NoConsent(_)));
        assert!(error.to_string().contains("explicitly chosen install root"));
    }

    #[test]
    fn start_requires_an_existing_executable() {
        let dir = TempDir::new("missing-exe");
        // No xc2_boot.exe written.
        let error = PlaySession::start(config(&dir.0, plan("/bin/true", &[], &dir.0))).unwrap_err();
        assert!(matches!(error, PlayStartError::ExecutableMissing(_)));
        assert!(error.to_string().contains("xc2_boot.exe"));
    }

    #[test]
    fn backend_capability_is_checked_before_planning() {
        let dir = TempDir::new("capability");
        write_exe(&dir.0);
        let mut cfg = config(&dir.0, plan("/bin/true", &[], &dir.0));
        cfg.backend = Arc::new(FixedBackend {
            plan: plan("/bin/true", &[], &dir.0),
            available: false,
            plan_error: None,
        });
        let error = PlaySession::start(cfg).unwrap_err();
        assert!(matches!(error, PlayStartError::BackendUnavailable(_)));
        assert!(error.to_string().contains("test runner is missing"));
    }

    #[test]
    fn plan_errors_are_reported() {
        let dir = TempDir::new("plan-error");
        write_exe(&dir.0);
        let mut cfg = config(&dir.0, plan("/bin/true", &[], &dir.0));
        cfg.backend = Arc::new(FixedBackend {
            plan: plan("/bin/true", &[], &dir.0),
            available: true,
            plan_error: Some("no runner".into()),
        });
        let error = PlaySession::start(cfg).unwrap_err();
        assert!(matches!(error, PlayStartError::Plan(_)));
        assert!(error.to_string().contains("no runner"));
    }

    #[test]
    fn echo_stdout_is_streamed_to_the_session_log_and_tail() {
        let dir = TempDir::new("echo");
        write_exe(&dir.0);
        let session =
            PlaySession::start(config(&dir.0, plan("/bin/echo", &["hello", "xc2"], &dir.0)))
                .unwrap();
        let snapshot = session.join();
        assert_eq!(snapshot.state, PlayRunState::Complete);
        assert_eq!(snapshot.exit_code, Some(0));
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(log.contains("hello xc2"), "{log:?}");
        assert!(snapshot.log_tail.iter().any(|line| line == "hello xc2"));
        assert!(snapshot.error.is_none());
        assert!(snapshot.log_path.starts_with(dir.0.join("work/logs")));
        assert!(snapshot
            .stderr_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".err.txt"));
    }

    #[test]
    fn session_header_repeats_the_plan_notes_including_the_effective_exefs() {
        let dir = TempDir::new("header-exefs");
        write_exe(&dir.0);
        let mut launch_plan = plan("/bin/true", &[], &dir.0);
        launch_plan.notes.push(format!(
            "exefs: {} (patched)",
            dir.0.join("build/exefs-patched").display()
        ));
        let session = PlaySession::start(config(&dir.0, launch_plan)).unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(log.contains("# exefs: "), "{log:?}");
        assert!(log.contains("(patched)"), "{log:?}");
    }

    #[test]
    fn stderr_is_captured_separately_from_stdout() {
        let dir = TempDir::new("stderr");
        write_exe(&dir.0);
        let session = PlaySession::start(config(
            &dir.0,
            plan(
                "/bin/sh",
                &["-c", "echo out-line; echo err-line >&2"],
                &dir.0,
            ),
        ))
        .unwrap();
        let snapshot = session.join();
        assert_eq!(snapshot.state, PlayRunState::Complete);
        let stdout = fs::read_to_string(&snapshot.log_path).unwrap();
        let stderr = fs::read_to_string(&snapshot.stderr_path).unwrap();
        assert!(stdout.contains("out-line"));
        // The header quotes the command, so compare the captured tails rather than the raw file.
        assert!(!snapshot.log_tail.iter().any(|line| line == "err-line"));
        assert!(stderr.contains("err-line"));
        assert!(snapshot.stderr_tail.iter().any(|line| line == "err-line"));
    }

    #[test]
    fn arguments_from_the_plan_are_passed_verbatim() {
        let dir = TempDir::new("args");
        write_exe(&dir.0);
        let session = PlaySession::start(config(
            &dir.0,
            plan(
                "/bin/sh",
                &[
                    "-c",
                    "printf '%s\\n' \"$1\" \"$2\"",
                    "sh",
                    "alpha",
                    "beta gamma",
                ],
                &dir.0,
            ),
        ))
        .unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(log.contains("alpha"));
        assert!(log.contains("beta gamma"));
        assert_eq!(snapshot.state, PlayRunState::Complete);
    }

    #[test]
    fn working_directory_comes_from_the_plan() {
        let dir = TempDir::new("cwd");
        write_exe(&dir.0);
        let run_dir = dir.0.join("custom-run");
        fs::create_dir_all(&run_dir).unwrap();
        let session =
            PlaySession::start(config(&dir.0, plan("/bin/sh", &["-c", "pwd"], &run_dir))).unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(log.contains(&run_dir.display().to_string()), "{log:?}");
    }

    #[test]
    fn environment_from_the_plan_is_applied() {
        let dir = TempDir::new("env");
        write_exe(&dir.0);
        let mut launch_plan = plan(
            "/bin/sh",
            &["-c", "printf '%s\\n' \"$XC2_PLAY_TEST\""],
            &dir.0,
        );
        launch_plan
            .env
            .insert("XC2_PLAY_TEST".into(), "from-plan".into());
        let session = PlaySession::start(config(&dir.0, launch_plan)).unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(log.contains("from-plan"), "{log:?}");
    }

    #[test]
    fn nonzero_exit_is_failed_with_the_exit_code() {
        let dir = TempDir::new("exit");
        write_exe(&dir.0);
        let session =
            PlaySession::start(config(&dir.0, plan("/bin/sh", &["-c", "exit 7"], &dir.0))).unwrap();
        let snapshot = session.join();
        assert_eq!(snapshot.state, PlayRunState::Failed);
        assert_eq!(snapshot.exit_code, Some(7));
        assert!(snapshot.error.as_deref().unwrap_or("").contains("7"));
        assert!(!snapshot.running);
    }

    #[test]
    fn spawn_failure_is_reported_without_a_session() {
        let dir = TempDir::new("spawn");
        write_exe(&dir.0);
        let error = PlaySession::start(config(
            &dir.0,
            plan("/nonexistent/xc2-no-such-runner", &[], &dir.0),
        ))
        .unwrap_err();
        assert!(matches!(error, PlayStartError::Spawn(_)));
        assert!(error.to_string().contains("could not start"));
    }

    #[test]
    fn cancel_stops_only_this_sessions_process_group() {
        let dir = TempDir::new("cancel");
        write_exe(&dir.0);
        // A sentinel the service did NOT start; it must survive the stop.
        let mut sentinel = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let session =
            PlaySession::start(config(&dir.0, plan("/bin/sleep", &["30"], &dir.0))).unwrap();
        let pid = session.snapshot().pid.expect("pid is published");
        session.cancel();
        let snapshot = session.join();
        assert_eq!(snapshot.state, PlayRunState::Cancelled);
        assert!(!snapshot.running);
        // The sentinel is unrelated to the child's process group and must still be running.
        assert!(
            sentinel.try_wait().unwrap().is_none(),
            "cancel must not kill unrelated processes"
        );
        let _ = sentinel.kill();
        let _ = sentinel.wait();
        // The direct child is gone (ESRCH == 3); it must not linger as a runner.
        let alive = unsafe { libc::kill(pid as i32, 0) };
        assert!(
            alive != 0,
            "the cancelled game process must not survive (pid {pid})"
        );
    }

    #[test]
    fn default_scheduling_logs_the_policy_and_writes_no_mask() {
        let dir = TempDir::new("sched-default");
        write_exe(&dir.0);
        fs::write(dir.0.join("nxrt.ini"), "[sched]\naffinity = soft\n").unwrap();
        let session = PlaySession::start(config(&dir.0, plan("/bin/true", &[], &dir.0))).unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(
            log.contains("# sched: policy default (Default scheduling)"),
            "{log:?}"
        );
        assert!(
            !log.contains("launch-env NXRT_SCHED_HOST_CPUS"),
            "default scheduling must not inject a host_cpus mask: {log:?}"
        );
    }

    #[test]
    fn an_explicit_nxrt_host_cpus_override_wins_over_the_launcher_policy() {
        let dir = TempDir::new("sched-override");
        write_exe(&dir.0);
        fs::write(
            dir.0.join("nxrt.ini"),
            "[sched]\nhost_cpus = 5\naffinity = soft\n",
        )
        .unwrap();
        let mut cfg = config(&dir.0, plan("/bin/true", &[], &dir.0));
        cfg.request.sched = crate::sched::SchedPolicy::CacheRich;
        let session = PlaySession::start(cfg).unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(
            log.contains("launcher policy not applied; nxrt.ini [sched] host_cpus = 5 is an advanced override"),
            "{log:?}"
        );
        assert!(
            !log.contains("launch-env NXRT_SCHED_HOST_CPUS"),
            "an advanced override must not be replaced by the launcher mask: {log:?}"
        );
    }

    #[test]
    fn a_launch_env_host_cpus_override_wins_over_the_launcher_policy() {
        let dir = TempDir::new("sched-env-override");
        write_exe(&dir.0);
        let mut launch_plan = plan("/bin/true", &[], &dir.0);
        launch_plan
            .env
            .insert("NXRT_SCHED_HOST_CPUS".into(), "ff".into());
        let mut cfg = config(&dir.0, launch_plan);
        cfg.request.sched = crate::sched::SchedPolicy::Standard;
        let session = PlaySession::start(cfg).unwrap();
        let snapshot = session.join();
        let log = fs::read_to_string(&snapshot.log_path).unwrap();
        assert!(
            log.contains("NXRT_SCHED_HOST_CPUS is set by launch.env or a runner override"),
            "{log:?}"
        );
        assert!(
            log.contains("launch-env NXRT_SCHED_HOST_CPUS=ff"),
            "the advanced value is preserved: {log:?}"
        );
    }

    #[test]
    fn double_launch_is_rejected_until_the_first_session_finishes() {
        let dir = TempDir::new("double");
        write_exe(&dir.0);
        let first =
            PlaySession::start(config(&dir.0, plan("/bin/sleep", &["30"], &dir.0))).unwrap();
        let second = PlaySession::start(config(&dir.0, plan("/bin/sleep", &["30"], &dir.0)));
        assert!(matches!(second, Err(PlayStartError::AlreadyRunning(_))));
        first.cancel();
        let snapshot = first.join();
        assert_eq!(snapshot.state, PlayRunState::Cancelled);
        // The claim is released when the worker ends, so a new session may start.
        let third = PlaySession::start(config(&dir.0, plan("/bin/true", &[], &dir.0))).unwrap();
        assert_eq!(third.join().state, PlayRunState::Complete);
    }

    #[test]
    fn a_finished_session_reports_a_complete_snapshot_shape() {
        let dir = TempDir::new("shape");
        write_exe(&dir.0);
        let session = PlaySession::start(config(&dir.0, plan("/bin/true", &[], &dir.0))).unwrap();
        let initial = session.snapshot();
        assert!(initial.running);
        assert_eq!(initial.state, PlayRunState::Running);
        assert!(initial.pid.is_some());
        assert_eq!(initial.backend, Some(BackendId::Proton));
        let snapshot = session.join();
        assert!(!snapshot.running);
        assert!(snapshot.state.is_terminal());
        assert!(snapshot.started_at.is_some());
        assert!(snapshot
            .log_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("play-"));
        assert!(snapshot
            .log_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".log"));
        assert!(snapshot
            .stderr_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".err.txt"));
    }

    #[test]
    fn session_stamp_is_forwarded_to_the_backend_plan() {
        // The plan gets the same stamp the service uses for its log names, so `NXRT_LOG` and the
        // session log address the same file. The fake backend records the stamp it observed.
        let dir = TempDir::new("stamp");
        write_exe(&dir.0);
        let seen = Arc::new(Mutex::new(None::<u64>));
        struct StampBackend {
            seen: Arc<Mutex<Option<u64>>>,
        }
        impl ExecutionBackend for StampBackend {
            fn id(&self) -> BackendId {
                BackendId::Proton
            }
            fn capability(&self, _target: &LaunchTarget) -> CapabilityReport {
                CapabilityReport::available(BackendId::Proton, vec![])
            }
            fn plan(
                &self,
                target: &LaunchTarget,
                request: &LaunchRequest,
            ) -> Result<LaunchPlan, BackendError> {
                let stamp = request.session_stamp.expect("session stamp must be set");
                *self
                    .seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stamp);
                let log = target.logs_dir.join(format!("play-{stamp}.log"));
                let mut plan = LaunchPlan {
                    backend: BackendId::Proton,
                    program: "/bin/true".into(),
                    args: Vec::new(),
                    cwd: target.run_dir.clone(),
                    env: BTreeMap::new(),
                    env_remove: Vec::new(),
                    notes: Vec::new(),
                };
                plan.env
                    .insert("NXRT_LOG".into(), log.to_string_lossy().into_owned());
                Ok(plan)
            }
        }
        let cfg = PlaySessionConfig {
            target: target(&dir.0),
            request: LaunchRequest::default(),
            backend: Arc::new(StampBackend {
                seen: Arc::clone(&seen),
            }),
            install_root: dir.0.clone(),
            install_root_explicit: true,
        };
        let session = PlaySession::start(cfg).unwrap();
        let snapshot = session.join();
        assert_eq!(snapshot.state, PlayRunState::Complete);
        let stamp = seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .expect("the backend must observe the session stamp");
        assert_eq!(
            snapshot.log_path,
            dir.0.join("work/logs").join(format!("play-{stamp}.log"))
        );
    }
}
