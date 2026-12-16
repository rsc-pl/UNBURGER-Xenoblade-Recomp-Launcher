// SPDX-License-Identifier: GPL-3.0-or-later
//! Restart application service.
//!
//! The GUI never constructs or spawns a process. Restarting is the same shape as Play: the view
//! layer asks this service to act and only shows the result. The service:
//!
//! 1. snapshots the current process (`program`, `argv`, `cwd`, environment) or accepts an
//!    explicit launch description for tests;
//! 2. refuses while the game, Setup or an update owns the install;
//! 3. requires explicit consent;
//! 4. spawns the successor in its own process group with the same working directory and
//!    environment, including `XC2_INSTALL_ROOT`, and returns its PID.
//!
//! It never kills the caller. The shell asks Iced to exit once the successor exists; if the
//! spawn fails the current window stays open and the error is reported.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::platform::process::{
    KillPolicy, ProcessHost, ProcessSpec, StdioMode, SystemProcessHost,
};

/// The exact process description a restart re-executes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartLaunch {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Environment inherited by the successor. `XC2_INSTALL_ROOT` is preserved/inserted here.
    pub env: Vec<(OsString, OsString)>,
    pub env_remove: Vec<OsString>,
}

impl RestartLaunch {
    /// Snapshot the running launcher. `explicit_root`, when supplied, is written to
    /// `XC2_INSTALL_ROOT` so the successor starts with the same explicit consent.
    pub fn current_process(explicit_root: Option<&Path>) -> Result<Self, RestartError> {
        let program = std::env::current_exe().map_err(|error| {
            RestartError::Unavailable(format!("cannot resolve the launcher: {error}"))
        })?;
        let cwd = std::env::current_dir().map_err(|error| {
            RestartError::Unavailable(format!("cannot resolve the working directory: {error}"))
        })?;
        let args = std::env::args_os().skip(1).collect();
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        if let Some(root) = explicit_root {
            let key = OsString::from("XC2_INSTALL_ROOT");
            env.retain(|(name, _)| name != &key);
            env.push((key, root.as_os_str().to_os_string()));
        }
        Ok(Self {
            program,
            args,
            cwd,
            env,
            env_remove: Vec::new(),
        })
    }

    /// Test/embedding constructor. Empty args and the current directory are valid.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            env: Vec::new(),
            env_remove: Vec::new(),
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = cwd.into();
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_remove.push(key.into());
        self
    }
}

/// What currently owns the installation. The service refuses to restart while any is active.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestartBlockers {
    pub game_running: bool,
    pub setup_running: bool,
    pub update_running: bool,
}

impl RestartBlockers {
    pub fn idle() -> Self {
        Self::default()
    }

    pub fn game() -> Self {
        Self {
            game_running: true,
            ..Self::default()
        }
    }

    pub fn setup() -> Self {
        Self {
            setup_running: true,
            ..Self::default()
        }
    }

    pub fn update() -> Self {
        Self {
            update_running: true,
            ..Self::default()
        }
    }

    /// The first blocking reason, in a stable user-visible order.
    pub fn reason(&self) -> Option<&'static str> {
        if self.game_running {
            Some("the game is running; stop it before restarting the launcher")
        } else if self.setup_running {
            Some("Setup is running; wait for it to finish before restarting the launcher")
        } else if self.update_running {
            Some("an update is running; wait for it to finish before restarting the launcher")
        } else {
            None
        }
    }

    pub fn is_idle(&self) -> bool {
        self.reason().is_none()
    }
}

/// Explicit consent. Like updates, the boolean cannot be constructed accidentally by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartConsent(bool);

impl RestartConsent {
    pub fn granted() -> Self {
        Self(true)
    }

    pub fn refused() -> Self {
        Self(false)
    }

    pub fn is_granted(self) -> bool {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartError {
    /// The game, Setup or an update still owns the install.
    Blocked(String),
    /// No explicit user consent.
    NotConfirmed,
    /// The current process could not be described.
    Unavailable(String),
    /// A restart was already requested by this manager.
    AlreadyRequested,
    /// The successor could not be spawned.
    Spawn(String),
}

impl fmt::Display for RestartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RestartError::Blocked(reason)
            | RestartError::Unavailable(reason)
            | RestartError::Spawn(reason) => f.write_str(reason),
            RestartError::NotConfirmed => f.write_str("restarting needs explicit confirmation"),
            RestartError::AlreadyRequested => f.write_str(
                "a restart was already requested; close this window if it is still open",
            ),
        }
    }
}

impl std::error::Error for RestartError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartOutcome {
    pub pid: u32,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
}

/// Owns the one restart spawn. Cheap to construct; the caller keeps it in the application state
/// so a double press cannot start two successors.
#[derive(Debug)]
pub struct RestartManager {
    launch: RestartLaunch,
    started: AtomicBool,
}

impl RestartManager {
    pub fn new(launch: RestartLaunch) -> Self {
        Self {
            launch,
            started: AtomicBool::new(false),
        }
    }

    pub fn from_current_process(explicit_root: Option<&Path>) -> Result<Self, RestartError> {
        Ok(Self::new(RestartLaunch::current_process(explicit_root)?))
    }

    pub fn launch(&self) -> &RestartLaunch {
        &self.launch
    }

    /// Check without spawning. The GUI uses this to disable the control and explain why.
    pub fn preflight(&self, blockers: &RestartBlockers) -> Result<(), RestartError> {
        if let Some(reason) = blockers.reason() {
            return Err(RestartError::Blocked(reason.into()));
        }
        if self.started.load(Ordering::SeqCst) {
            return Err(RestartError::AlreadyRequested);
        }
        Ok(())
    }

    /// Spawn the successor and return its PID. The current process is never waited on or killed.
    pub fn restart(
        &self,
        consent: RestartConsent,
        blockers: &RestartBlockers,
    ) -> Result<RestartOutcome, RestartError> {
        if !consent.is_granted() {
            return Err(RestartError::NotConfirmed);
        }
        self.preflight(blockers)?;
        if self
            .started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(RestartError::AlreadyRequested);
        }
        match spawn(&self.launch) {
            Ok(pid) => Ok(RestartOutcome {
                pid,
                program: self.launch.program.clone(),
                args: self.launch.args.clone(),
                cwd: self.launch.cwd.clone(),
            }),
            Err(error) => {
                // A failed spawn must not poison the manager for a later, corrected attempt.
                self.started.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }
}

fn spawn(launch: &RestartLaunch) -> Result<u32, RestartError> {
    let mut spec = ProcessSpec::new(
        launch.program.as_os_str().to_os_string(),
        launch.cwd.clone(),
    );
    spec.args = launch.args.clone();
    spec.env = launch
        .env
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    spec.env_remove = launch.env_remove.clone();
    spec.stdin = StdioMode::Null;
    spec.stdout = StdioMode::Null;
    spec.stderr = StdioMode::Null;
    spec.kill_policy = KillPolicy::DetachedSuccessor;
    let child = SystemProcessHost.spawn(&spec).map_err(|error| {
        RestartError::Spawn(format!(
            "could not restart {}: {error}",
            launch.program.display()
        ))
    })?;
    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::{Duration, Instant};

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "xc2-restart-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn any_active_owner_blocks_a_restart_with_a_specific_reason() {
        let manager = RestartManager::new(RestartLaunch::new("/bin/true"));
        for (blockers, needle) in [
            (RestartBlockers::game(), "game is running"),
            (RestartBlockers::setup(), "Setup is running"),
            (RestartBlockers::update(), "update is running"),
        ] {
            let error = manager
                .restart(RestartConsent::granted(), &blockers)
                .unwrap_err();
            assert!(matches!(error, RestartError::Blocked(_)));
            assert!(error.to_string().contains(needle));
        }
        assert!(RestartBlockers::idle().is_idle());
        manager
            .preflight(&RestartBlockers::idle())
            .expect("an idle install may restart");
    }

    #[test]
    fn restart_requires_explicit_consent() {
        let manager = RestartManager::new(RestartLaunch::new("/bin/true"));
        let error = manager
            .restart(RestartConsent::refused(), &RestartBlockers::idle())
            .unwrap_err();
        assert_eq!(error, RestartError::NotConfirmed);
        // A refused attempt did not mark the manager as started.
        assert!(manager.preflight(&RestartBlockers::idle()).is_ok());
    }

    #[test]
    fn successor_keeps_program_arguments_cwd_and_environment() {
        let root = temp_dir("launch");
        let output = root.join("observed.txt");
        let script = format!(
            "printf '%s\\n' \"$0\" \"$1\" \"$PWD\" \"$XC2_INSTALL_ROOT\" \"$XC2_SENTINEL\" > {}",
            shell_quote(&output.display().to_string())
        );
        let launch = RestartLaunch::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .arg("xc2-argv0")
            .arg("arg with spaces")
            .cwd(root.clone())
            .env("XC2_INSTALL_ROOT", root.as_os_str())
            .env("XC2_SENTINEL", "kept");
        let manager = RestartManager::new(launch);
        let outcome = manager
            .restart(RestartConsent::granted(), &RestartBlockers::idle())
            .expect("spawn the controlled successor");
        assert!(outcome.pid > 0);
        assert_eq!(outcome.program, PathBuf::from("/bin/sh"));
        assert_eq!(outcome.cwd, root);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !output.is_file() {
            assert!(Instant::now() < deadline, "successor did not run");
            thread::sleep(Duration::from_millis(20));
        }
        // Wait for the redirection to be flushed before reading.
        thread::sleep(Duration::from_millis(50));
        let text = fs::read_to_string(&output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "xc2-argv0");
        assert_eq!(lines[1], "arg with spaces");
        assert_eq!(PathBuf::from(lines[2]), root);
        assert_eq!(PathBuf::from(lines[3]), root);
        assert_eq!(lines[4], "kept");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_request_is_refused_but_a_failed_spawn_can_be_retried() {
        let root = temp_dir("retry");
        let manager = RestartManager::new(RestartLaunch::new("/bin/true"));
        manager
            .restart(RestartConsent::granted(), &RestartBlockers::idle())
            .expect("first restart");
        assert_eq!(
            manager
                .restart(RestartConsent::granted(), &RestartBlockers::idle())
                .unwrap_err(),
            RestartError::AlreadyRequested
        );

        let missing = RestartManager::new(RestartLaunch::new(root.join("does-not-exist")));
        assert!(matches!(
            missing
                .restart(RestartConsent::granted(), &RestartBlockers::idle())
                .unwrap_err(),
            RestartError::Spawn(_)
        ));
        assert!(missing.preflight(&RestartBlockers::idle()).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn current_process_carries_argv_cwd_and_an_explicit_install_root() {
        let launch = RestartLaunch::current_process(Some(Path::new("/tmp/xc2-explicit"))).unwrap();
        assert_eq!(launch.program, std::env::current_exe().unwrap());
        assert_eq!(
            launch.args,
            std::env::args_os().skip(1).collect::<Vec<OsString>>()
        );
        assert_eq!(launch.cwd, std::env::current_dir().unwrap());
        assert!(launch
            .env
            .iter()
            .any(|(key, value)| key == "XC2_INSTALL_ROOT"
                && value == std::ffi::OsStr::new("/tmp/xc2-explicit")));
    }

    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}
