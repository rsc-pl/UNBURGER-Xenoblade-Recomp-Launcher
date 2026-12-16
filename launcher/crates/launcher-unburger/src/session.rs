// SPDX-License-Identifier: GPL-3.0-or-later
//! Background UNBURGER release selection and install session.
//!
//! The GUI never opens a socket or executes the upstream patcher. It asks this session to
//! `install` a [`TranslationChoice`]; the worker owns an [`UnburgerProvider`] and publishes an
//! immutable [`UnburgerInstallSnapshot`] that the page renders.
//!
//! Cancellation is checkpoint-based: the provider's archive download has no per-chunk callback,
//! so cancel is observed before selection, between selection and install, and before the
//! transactional install starts. Once the provider begins swapping `mods/` the operation is short
//! and transactional; letting it finish is safer than leaving a half-installed mod.
//!
//! Every write is performed by the provider, which validates the official archive, caches it and
//! updates `<install>/build/install-manifest.json`. The session only observes the phase.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::manager::{
    InstallOutcome, SelectedPackage, TranslationChoice, UnburgerPaths, UnburgerProvider,
};
use crate::profile::CompatibilityContext;
use crate::update::{now_secs, UpdateCheck};
use crate::xb1::{Xb1Paths, Xb1Provider, Xb1TranslationChoice};
use crate::xb3::{
    Xb3CompatibilityContext, Xb3Paths, Xb3Provider, Xb3SelectedPackage, Xb3TranslationChoice,
};
use crate::xcx::{XcxPaths, XcxProvider, XcxSelectedPackage, XcxTranslationChoice};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnburgerRunState {
    Idle,
    Selecting,
    Downloading,
    Validating,
    Installing,
    Done,
    Failed,
    Cancelled,
}

impl UnburgerRunState {
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            UnburgerRunState::Selecting
                | UnburgerRunState::Downloading
                | UnburgerRunState::Validating
                | UnburgerRunState::Installing
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            UnburgerRunState::Idle => "idle",
            UnburgerRunState::Selecting => "selecting",
            UnburgerRunState::Downloading => "downloading",
            UnburgerRunState::Validating => "validating",
            UnburgerRunState::Installing => "installing",
            UnburgerRunState::Done => "done",
            UnburgerRunState::Failed => "failed",
            UnburgerRunState::Cancelled => "cancelled",
        }
    }
}

/// A light summary of a completed install, safe to clone into the GUI state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnburgerInstallSummary {
    pub version: String,
    pub changed_modules: Vec<String>,
    pub enabled: bool,
}

/// One immutable view of the UNBURGER worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnburgerInstallSnapshot {
    pub running: bool,
    pub state: UnburgerRunState,
    pub message: String,
    /// Release tag or local archive name that was selected, when known.
    pub selected: Option<String>,
    pub outcome: Option<UnburgerInstallSummary>,
    pub error: Option<String>,
}

impl UnburgerInstallSnapshot {
    pub fn new() -> Self {
        Self {
            running: false,
            state: UnburgerRunState::Idle,
            message: "No UNBURGER install has run in this session.".into(),
            selected: None,
            outcome: None,
            error: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }
}

impl Default for UnburgerInstallSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

struct SessionInner {
    snapshot: Mutex<UnburgerInstallSnapshot>,
    cancel: Arc<AtomicBool>,
}

impl SessionInner {
    fn lock(&self) -> MutexGuard<'_, UnburgerInstallSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The subset of the provider the worker needs. Implemented by [`UnburgerProvider`] and by
/// controlled test doubles; keeping it explicit means the session never reaches into the
/// provider's filesystem or transport directly.
pub trait UnburgerInstaller {
    fn select(
        &self,
        choice: &TranslationChoice,
        ctx: &CompatibilityContext,
    ) -> Result<SelectedPackage, String>;

    fn install(&self, package: &SelectedPackage, enable: bool) -> Result<InstallOutcome, String>;

    /// Apply an incremental update. The default is a full install, which is always correct; the
    /// real provider overrides it with the content comparison.
    fn update(&self, package: &SelectedPackage, enable: bool) -> Result<InstallOutcome, String> {
        self.install(package, enable)
    }
}

impl UnburgerInstaller for UnburgerProvider {
    fn select(
        &self,
        choice: &TranslationChoice,
        ctx: &CompatibilityContext,
    ) -> Result<SelectedPackage, String> {
        UnburgerProvider::select(self, choice, ctx)
    }

    fn install(&self, package: &SelectedPackage, enable: bool) -> Result<InstallOutcome, String> {
        UnburgerProvider::install(self, package, enable)
    }

    fn update(&self, package: &SelectedPackage, enable: bool) -> Result<InstallOutcome, String> {
        UnburgerProvider::update(self, package, enable, false)
    }
}

/// A background UNBURGER worker. Dropping the session detaches the thread; the GUI polls
/// [`UnburgerInstallSession::snapshot`].
pub struct UnburgerInstallSession {
    paths: UnburgerPaths,
    python: PathBuf,
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl UnburgerInstallSession {
    /// Production session: the worker constructs `UnburgerProvider::new` (ureq + rustls).
    pub fn new(paths: UnburgerPaths, python: impl Into<PathBuf>) -> Self {
        Self {
            paths,
            python: python.into(),
            inner: Arc::new(SessionInner {
                snapshot: Mutex::new(UnburgerInstallSnapshot::new()),
                cancel: Arc::new(AtomicBool::new(false)),
            }),
            handle: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> UnburgerInstallSnapshot {
        self.inner.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    /// Ask the worker to stop at the next safe checkpoint. A no-op once the provider is swapping
    /// `mods/`.
    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
        let mut snapshot = self.inner.lock();
        if snapshot.running {
            snapshot.message =
                "cancel requested; the worker stops before the next write checkpoint".into();
        }
    }

    /// Select and install a package. Explicit consent is required. `enable` mirrors the
    /// provider's install flag and defaults to enabling the mod.
    pub fn install_with_consent(
        &mut self,
        choice: TranslationChoice,
        ctx: CompatibilityContext,
        consent: UnburgerConsent,
    ) -> bool {
        if !consent.is_granted() || consent.game_running {
            let mut snapshot = self.inner.lock();
            snapshot.state = UnburgerRunState::Failed;
            snapshot.error = Some(if consent.game_running {
                "a UNBURGER install is blocked while a game is running".into()
            } else {
                "installing UNBURGER requires explicit consent".into()
            });
            return false;
        }
        self.spawn(choice, ctx, consent.enable, false)
    }

    /// Select and apply an incremental update. It uses the same consent and running-game guard as
    /// [`Self::install_with_consent`], then runs the provider's content comparison.
    pub fn update_with_consent(
        &mut self,
        choice: TranslationChoice,
        ctx: CompatibilityContext,
        consent: UnburgerConsent,
    ) -> bool {
        if !consent.is_granted() || consent.game_running {
            let mut snapshot = self.inner.lock();
            snapshot.state = UnburgerRunState::Failed;
            snapshot.error = Some(if consent.game_running {
                "a UNBURGER update is blocked while a game is running".into()
            } else {
                "updating UNBURGER requires explicit consent".into()
            });
            return false;
        }
        self.spawn(choice, ctx, consent.enable, true)
    }

    fn spawn(
        &mut self,
        choice: TranslationChoice,
        ctx: CompatibilityContext,
        enable: bool,
        update: bool,
    ) -> bool {
        if self.is_running() {
            return false;
        }
        if let Some(handle) = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        self.inner.cancel.store(false, Ordering::SeqCst);
        {
            let mut snapshot = self.inner.lock();
            snapshot.running = true;
            snapshot.error = None;
            snapshot.outcome = None;
            snapshot.selected = None;
            snapshot.state = match &choice {
                TranslationChoice::LocalArchive(_) => UnburgerRunState::Validating,
                _ => UnburgerRunState::Selecting,
            };
            snapshot.message = match &choice {
                TranslationChoice::Original => {
                    "The original translation has no UNBURGER package to install.".into()
                }
                TranslationChoice::LocalArchive(path) => {
                    format!("Validating the local archive {}", path.display())
                }
                TranslationChoice::LatestCompatible => {
                    if update {
                        "Selecting the newest compatible Switch 2 UNBURGER release for the update"
                            .into()
                    } else {
                        "Selecting the newest compatible Switch 2 UNBURGER release".into()
                    }
                }
                TranslationChoice::ForceLatest => {
                    "Selecting the newest compatible Switch 2 UNBURGER release for a force update"
                        .into()
                }
                TranslationChoice::Release(tag) => {
                    if update {
                        format!("Selecting UNBURGER release {tag} for the update")
                    } else {
                        format!("Selecting UNBURGER release {tag}")
                    }
                }
            };
        }
        if matches!(choice, TranslationChoice::Original) {
            let mut snapshot = self.inner.lock();
            snapshot.running = false;
            snapshot.state = UnburgerRunState::Failed;
            snapshot.error = Some(
                "the original translation has no UNBURGER package; choose a release or a local archive"
                    .into(),
            );
            return false;
        }
        let inner = Arc::clone(&self.inner);
        let paths = self.paths.clone();
        let python = self.python.clone();
        let worker = thread::Builder::new()
            .name("xc2-unburger".into())
            .spawn(move || {
                let provider = UnburgerProvider::new(paths, python);
                run_install(inner, &provider, &choice, &ctx, enable, update);
            });
        match worker {
            Ok(handle) => {
                *self
                    .handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
                true
            }
            Err(error) => {
                let mut snapshot = self.inner.lock();
                snapshot.running = false;
                snapshot.state = UnburgerRunState::Failed;
                snapshot.error = Some(format!("could not start the UNBURGER worker: {error}"));
                false
            }
        }
    }

    /// Block until the worker finishes. Tests use this; the GUI polls instead.
    pub fn wait(&self) -> UnburgerInstallSnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// The state machine, separated from thread construction so a controlled installer can be tested
/// without a provider, network or subprocess.
fn run_install(
    inner: Arc<SessionInner>,
    installer: &dyn UnburgerInstaller,
    choice: &TranslationChoice,
    ctx: &CompatibilityContext,
    enable: bool,
    update: bool,
) {
    let package = match installer.select(choice, ctx) {
        Ok(package) => package,
        Err(error) => {
            finish_error(&inner, error);
            return;
        }
    };
    {
        let mut snapshot = inner.lock();
        snapshot.selected = package
            .release
            .as_ref()
            .map(|release| release.tag_name.clone())
            .or_else(|| {
                package
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            });
        if inner.cancel.load(Ordering::SeqCst) {
            snapshot.running = false;
            snapshot.state = UnburgerRunState::Cancelled;
            snapshot.message = if update {
                "UNBURGER update cancelled after selection; nothing was written.".into()
            } else {
                "UNBURGER install cancelled after selection; nothing was written.".into()
            };
            return;
        }
        snapshot.state = UnburgerRunState::Installing;
        snapshot.message = if update {
            format!("Applying the UNBURGER update from {}", package.source)
        } else {
            format!("Installing UNBURGER from {}", package.source)
        };
    }
    let result = if update {
        installer.update(&package, enable)
    } else {
        installer.install(&package, enable)
    };
    match result {
        Ok(outcome) => {
            let mut snapshot = inner.lock();
            snapshot.message = if update {
                format!(
                    "UNBURGER updated; {} module(s) changed. Manifest updated.",
                    outcome.changed_modules.len()
                )
            } else {
                format!(
                    "UNBURGER installed; {} module(s) changed. Manifest updated.",
                    outcome.changed_modules.len()
                )
            };
            snapshot.state = UnburgerRunState::Done;
            snapshot.running = false;
            snapshot.outcome = Some(UnburgerInstallSummary {
                version: outcome.installed.version.clone(),
                changed_modules: outcome.changed_modules.clone(),
                enabled: outcome.installed.enabled,
            });
        }
        Err(error) => finish_error(&inner, error),
    }
}

fn finish_error(inner: &SessionInner, error: String) {
    let mut snapshot = inner.lock();
    snapshot.state = UnburgerRunState::Failed;
    snapshot.running = false;
    snapshot.message = format!("UNBURGER install failed: {error}");
    snapshot.error = Some(error);
}

/// Which provider owns an update. The providers share the update contract; their package format
/// and Build ID differ, so the session never guesses.
#[derive(Clone, Debug)]
pub enum UpdateTarget {
    Xc2 {
        paths: UnburgerPaths,
        python: PathBuf,
    },
    Xc3 {
        paths: Xb3Paths,
        python: PathBuf,
        payload_root: PathBuf,
    },
    Xc1 {
        paths: Xb1Paths,
    },
    Xcx {
        paths: XcxPaths,
    },
}

/// The concrete selection and context for one update run.
#[derive(Clone, Debug)]
pub enum UpdateRequest {
    Xc2 {
        choice: TranslationChoice,
        context: CompatibilityContext,
        force_update: bool,
    },
    Xc3 {
        choice: Xb3TranslationChoice,
        context: Xb3CompatibilityContext,
        force_update: bool,
    },
    Xc1 {
        choice: Xb1TranslationChoice,
        expected_build_id: Option<String>,
        force_update: bool,
    },
    Xcx {
        choice: XcxTranslationChoice,
        expected_build_id: Option<String>,
        force_update: bool,
    },
}

/// A background update worker shared by Overview and Mods. It runs the provider's metadata-only
/// check synchronously when asked, and applies an update on its own thread using the same
/// transactional provider path as an install.
pub struct UnburgerUpdateSession {
    target: UpdateTarget,
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl UnburgerUpdateSession {
    pub fn new(target: UpdateTarget) -> Self {
        Self {
            target,
            inner: Arc::new(SessionInner {
                snapshot: Mutex::new(UnburgerInstallSnapshot::new()),
                cancel: Arc::new(AtomicBool::new(false)),
            }),
            handle: Mutex::new(None),
        }
    }

    pub fn target(&self) -> &UpdateTarget {
        &self.target
    }

    pub fn snapshot(&self) -> UnburgerInstallSnapshot {
        self.inner.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
        let mut snapshot = self.inner.lock();
        if snapshot.running {
            snapshot.message =
                "cancel requested; the worker stops before the next write checkpoint".into();
        }
    }

    /// Run the metadata-only check. A manual check bypasses the one-hour cache.
    pub fn check(&self, manual: bool) -> UpdateCheck {
        let now = now_secs();
        match &self.target {
            UpdateTarget::Xc2 { paths, python } => {
                let provider = UnburgerProvider::new(paths.clone(), python.clone());
                provider.check_update(manual, now)
            }
            UpdateTarget::Xc3 {
                paths,
                python,
                payload_root,
            } => {
                let provider =
                    Xb3Provider::new(paths.clone(), python.clone(), payload_root.clone());
                provider.check_update(manual, now)
            }
            UpdateTarget::Xc1 { paths } => {
                let provider = Xb1Provider::new(paths.clone());
                provider.check_update(manual, now)
            }
            UpdateTarget::Xcx { paths } => {
                let provider = XcxProvider::new(paths.clone());
                provider.check_update(manual, now)
            }
        }
    }

    /// Apply a selected update. Explicit consent is required and a running game blocks it.
    pub fn apply_with_consent(&mut self, request: UpdateRequest, consent: UnburgerConsent) -> bool {
        if !consent.is_granted() || consent.game_running {
            let mut snapshot = self.inner.lock();
            snapshot.state = UnburgerRunState::Failed;
            snapshot.error = Some(if consent.game_running {
                "a UNBURGER update is blocked while a game is running".into()
            } else {
                "updating UNBURGER requires explicit consent".into()
            });
            return false;
        }
        if self.is_running() {
            return false;
        }
        let mismatch = !matches!(
            (&self.target, &request),
            (UpdateTarget::Xc2 { .. }, UpdateRequest::Xc2 { .. })
                | (UpdateTarget::Xc3 { .. }, UpdateRequest::Xc3 { .. })
                | (UpdateTarget::Xc1 { .. }, UpdateRequest::Xc1 { .. })
                | (UpdateTarget::Xcx { .. }, UpdateRequest::Xcx { .. })
        );
        if mismatch {
            let mut snapshot = self.inner.lock();
            snapshot.state = UnburgerRunState::Failed;
            snapshot.error =
                Some("the update selection does not belong to the active game profile".into());
            return false;
        }
        if let Some(handle) = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        self.inner.cancel.store(false, Ordering::SeqCst);
        {
            let mut snapshot = self.inner.lock();
            snapshot.running = true;
            snapshot.error = None;
            snapshot.outcome = None;
            snapshot.selected = None;
            snapshot.state = UnburgerRunState::Selecting;
            snapshot.message = "Selecting the compatible UNBURGER package for the update".into();
        }
        let inner = Arc::clone(&self.inner);
        let target = self.target.clone();
        let enable = consent.enable;
        let worker = thread::Builder::new()
            .name("xc2-unburger-update".into())
            .spawn(move || match (target, request) {
                (
                    UpdateTarget::Xc2 { paths, python },
                    UpdateRequest::Xc2 {
                        choice,
                        context,
                        force_update,
                    },
                ) => {
                    let provider = UnburgerProvider::new(paths, python);
                    run_update_xc2(inner, &provider, &choice, &context, enable, force_update);
                }
                (
                    UpdateTarget::Xc3 {
                        paths,
                        python,
                        payload_root,
                    },
                    UpdateRequest::Xc3 {
                        choice,
                        context,
                        force_update,
                    },
                ) => {
                    let provider = Xb3Provider::new(paths, python, payload_root);
                    run_update_xc3(inner, &provider, &choice, &context, enable, force_update);
                }
                (
                    UpdateTarget::Xc1 { paths },
                    UpdateRequest::Xc1 {
                        choice,
                        expected_build_id,
                        force_update,
                    },
                ) => {
                    let provider = Xb1Provider::new(paths);
                    run_update_xc1(
                        inner,
                        &provider,
                        &choice,
                        expected_build_id.as_deref(),
                        enable,
                        force_update,
                    );
                }
                (
                    UpdateTarget::Xcx { paths },
                    UpdateRequest::Xcx {
                        choice,
                        expected_build_id,
                        force_update,
                    },
                ) => {
                    let provider = XcxProvider::new(paths);
                    run_update_xcx(
                        inner,
                        &provider,
                        &choice,
                        expected_build_id.as_deref(),
                        enable,
                        force_update,
                    );
                }
                _ => finish_error(
                    &inner,
                    "the update selection does not belong to the active game profile".into(),
                ),
            });
        match worker {
            Ok(handle) => {
                *self
                    .handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
                true
            }
            Err(error) => {
                let mut snapshot = self.inner.lock();
                snapshot.running = false;
                snapshot.state = UnburgerRunState::Failed;
                snapshot.error = Some(format!("could not start the UNBURGER worker: {error}"));
                false
            }
        }
    }

    /// Block until the worker finishes. Tests use this; the GUI polls instead.
    pub fn wait(&self) -> UnburgerInstallSnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

fn begin_update_apply(inner: &SessionInner, selected: String, source: &str) -> bool {
    let mut snapshot = inner.lock();
    snapshot.selected = Some(selected);
    if inner.cancel.load(Ordering::SeqCst) {
        snapshot.running = false;
        snapshot.state = UnburgerRunState::Cancelled;
        snapshot.message = "UNBURGER update cancelled after selection; nothing was written.".into();
        return false;
    }
    snapshot.state = UnburgerRunState::Installing;
    snapshot.message = format!("Applying the UNBURGER update from {source}");
    true
}

fn run_update_xc2(
    inner: Arc<SessionInner>,
    provider: &UnburgerProvider,
    choice: &TranslationChoice,
    context: &CompatibilityContext,
    enable: bool,
    force: bool,
) {
    let package = match provider.select(choice, context) {
        Ok(package) => package,
        Err(error) => {
            finish_error(&inner, error);
            return;
        }
    };
    let selected = package
        .release
        .as_ref()
        .map(|release| release.tag_name.clone())
        .or_else(|| {
            package
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    if !begin_update_apply(&inner, selected, &package.source) {
        return;
    }
    match provider.update(&package, enable, force) {
        Ok(outcome) => finish_update(
            &inner,
            outcome.installed.version,
            outcome.installed.enabled,
            outcome.changed_modules,
        ),
        Err(error) => finish_error(&inner, error),
    }
}

fn run_update_xc3(
    inner: Arc<SessionInner>,
    provider: &Xb3Provider,
    choice: &Xb3TranslationChoice,
    context: &Xb3CompatibilityContext,
    enable: bool,
    force: bool,
) {
    let package: Xb3SelectedPackage = match provider.select(choice, context) {
        Ok(package) => package,
        Err(error) => {
            finish_error(&inner, error);
            return;
        }
    };
    let selected = package
        .release
        .as_ref()
        .map(|release| release.tag_name.clone())
        .or_else(|| {
            package
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    if !begin_update_apply(&inner, selected, &package.source) {
        return;
    }
    match provider.update(&package, enable, force) {
        Ok(outcome) => finish_update(
            &inner,
            outcome.installed.version,
            outcome.installed.enabled,
            Vec::new(),
        ),
        Err(error) => finish_error(&inner, error),
    }
}

fn run_update_xc1(
    inner: Arc<SessionInner>,
    provider: &Xb1Provider,
    choice: &Xb1TranslationChoice,
    expected_build_id: Option<&str>,
    enable: bool,
    force: bool,
) {
    let package = match provider.select(choice, expected_build_id) {
        Ok(package) => package,
        Err(error) => {
            finish_error(&inner, error);
            return;
        }
    };
    let selected = package
        .release
        .as_ref()
        .map(|release| release.tag_name.clone())
        .or_else(|| {
            package
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    if !begin_update_apply(&inner, selected, &package.source) {
        return;
    }
    match provider.update(&package, enable, force) {
        Ok(outcome) => finish_update(
            &inner,
            outcome.installed.version,
            outcome.installed.enabled,
            outcome.changed_modules,
        ),
        Err(error) => finish_error(&inner, error),
    }
}

fn run_update_xcx(
    inner: Arc<SessionInner>,
    provider: &XcxProvider,
    choice: &XcxTranslationChoice,
    expected_build_id: Option<&str>,
    enable: bool,
    force: bool,
) {
    let package: XcxSelectedPackage = match provider.select(choice, expected_build_id) {
        Ok(package) => package,
        Err(error) => {
            finish_error(&inner, error);
            return;
        }
    };
    let selected = package
        .release
        .as_ref()
        .map(|release| release.tag_name.clone())
        .or_else(|| {
            package
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    if !begin_update_apply(&inner, selected, &package.source) {
        return;
    }
    match provider.update(&package, enable, force) {
        Ok(outcome) => finish_update(
            &inner,
            outcome.installed.version,
            outcome.installed.enabled,
            outcome.changed_modules,
        ),
        Err(error) => finish_error(&inner, error),
    }
}

fn finish_update(
    inner: &SessionInner,
    version: String,
    enabled: bool,
    changed_modules: Vec<String>,
) {
    let mut snapshot = inner.lock();
    snapshot.message = if changed_modules.is_empty() {
        format!("UNBURGER {version} applied; no module content changed. Manifest updated.")
    } else {
        format!(
            "UNBURGER {version} updated; {} module(s) changed. Run Setup to rebuild them before Play.",
            changed_modules.len()
        )
    };
    snapshot.state = UnburgerRunState::Done;
    snapshot.running = false;
    snapshot.outcome = Some(UnburgerInstallSummary {
        version,
        changed_modules,
        enabled,
    });
}

/// Explicit consent for a UNBURGER install. A running game blocks the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnburgerConsent {
    granted: bool,
    pub game_running: bool,
    pub enable: bool,
}

impl UnburgerConsent {
    pub fn granted() -> Self {
        Self {
            granted: true,
            game_running: false,
            enable: true,
        }
    }

    pub fn denied() -> Self {
        Self {
            granted: false,
            game_running: false,
            enable: false,
        }
    }

    pub fn without_enabling(mut self) -> Self {
        self.enable = false;
        self
    }

    pub fn with_game_running(mut self, running: bool) -> Self {
        self.game_running = running;
        self
    }

    pub fn is_granted(self) -> bool {
        self.granted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::{PackageStructure, ValidatedPackage};
    use crate::manifest::{CompileState, InstalledUnburger, LinkState};
    use crate::mods_ini::LanguageRestore;
    use crate::patch::PatchState;
    use crate::update::UpdatePolicy;
    use std::sync::atomic::AtomicUsize;

    fn context() -> CompatibilityContext {
        CompatibilityContext {
            game_version: "3.0.1".into(),
            main_build_id: "0123456789abcdef0123456789abcdef".into(),
            patched_exefs_sha256: None,
        }
    }

    fn package(tag: &str) -> SelectedPackage {
        SelectedPackage {
            path: PathBuf::from(format!("/tmp/{tag}.zip")),
            release: None,
            asset: None,
            validated: ValidatedPackage {
                archive_sha256: "a".repeat(64),
                archive_bytes: 1,
                structure: PackageStructure {
                    outer_root: Some("Xenoblade 2 Unburger SW2".into()),
                    romfs_ub_files: 1,
                    romfs_bdat_jp_files: 0,
                    ips: Vec::new(),
                    additional_files: Vec::new(),
                    executable_entries: Vec::new(),
                    total_uncompressed: 1,
                },
                ips_build_ids: vec!["0123456789abcdef0123456789abcdef".into()],
                build_id_compatible: true,
                reason: None,
            },
            source: "test".into(),
            skipped_newer: false,
            update_policy: UpdatePolicy::LatestCompatible,
        }
    }

    fn outcome(version: &str) -> InstallOutcome {
        InstallOutcome {
            installed: InstalledUnburger {
                version: version.into(),
                release_tag: version.into(),
                asset_name: "asset.zip".into(),
                asset_url: "https://example.invalid/asset.zip".into(),
                source: "github-release".into(),
                archive_sha256: "a".repeat(64),
                archive_bytes: 1,
                payload_sha256: "b".repeat(64),
                romfs_sha256: "c".repeat(64),
                ips: Vec::new(),
                target_build_id: "0123456789abcdef0123456789abcdef".into(),
                game_version: "3.0.1".into(),
                mod_name: "Xenoblade 2 Unburger".into(),
                enabled: true,
                required_language: "Japanese".into(),
                installed_at: "2026-01-01T00:00:00Z".into(),
                patched_exefs: None,
                compile_state: CompileState::Pending,
                link_state: LinkState::Pending,
                compile_source: "test".into(),
                update_policy: UpdatePolicy::LatestCompatible,
            },
            changed_modules: vec!["main".into()],
            patch_state: PatchState::default(),
            language_restore: LanguageRestore::Keep,
            warnings: Vec::new(),
        }
    }

    struct FakeInstaller {
        select: Mutex<Result<SelectedPackage, String>>,
        install: Mutex<Result<InstallOutcome, String>>,
        selects: AtomicUsize,
        installs: AtomicUsize,
    }

    impl FakeInstaller {
        fn new(
            select: Result<SelectedPackage, String>,
            install: Result<InstallOutcome, String>,
        ) -> Self {
            Self {
                select: Mutex::new(select),
                install: Mutex::new(install),
                selects: AtomicUsize::new(0),
                installs: AtomicUsize::new(0),
            }
        }
    }

    impl UnburgerInstaller for FakeInstaller {
        fn select(
            &self,
            _choice: &TranslationChoice,
            _ctx: &CompatibilityContext,
        ) -> Result<SelectedPackage, String> {
            self.selects.fetch_add(1, Ordering::Relaxed);
            std::mem::replace(
                &mut *self.select.lock().unwrap(),
                Err("already used".into()),
            )
        }

        fn install(
            &self,
            _package: &SelectedPackage,
            _enable: bool,
        ) -> Result<InstallOutcome, String> {
            self.installs.fetch_add(1, Ordering::Relaxed);
            std::mem::replace(
                &mut *self.install.lock().unwrap(),
                Err("already used".into()),
            )
        }
    }

    fn inner() -> Arc<SessionInner> {
        Arc::new(SessionInner {
            snapshot: Mutex::new(UnburgerInstallSnapshot::new()),
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    #[test]
    fn successful_install_records_the_summary_and_manifest_update() {
        let installer = FakeInstaller::new(
            Ok(package("Xenoblade-2-Unburger-Switch2-1.0.zip")),
            Ok(outcome("1.0")),
        );
        let inner = inner();
        run_install(
            inner.clone(),
            &installer,
            &TranslationChoice::LatestCompatible,
            &context(),
            true,
            false,
        );
        let snapshot = inner.lock().clone();
        assert_eq!(snapshot.state, UnburgerRunState::Done);
        assert!(!snapshot.running);
        let summary = snapshot.outcome.expect("an outcome");
        assert_eq!(summary.version, "1.0");
        assert_eq!(summary.changed_modules, ["main"]);
        assert!(summary.enabled);
        assert_eq!(installer.selects.load(Ordering::Relaxed), 1);
        assert_eq!(installer.installs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn selection_error_is_reported_without_calling_install() {
        let installer = FakeInstaller::new(Err("no compatible asset".into()), Ok(outcome("1.0")));
        let inner = inner();
        run_install(
            inner.clone(),
            &installer,
            &TranslationChoice::LatestCompatible,
            &context(),
            true,
            false,
        );
        let snapshot = inner.lock().clone();
        assert_eq!(snapshot.state, UnburgerRunState::Failed);
        assert!(snapshot.error.unwrap().contains("no compatible asset"));
        assert_eq!(installer.installs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn cancel_after_selection_prevents_the_install_write() {
        let installer = FakeInstaller::new(
            Ok(package("Xenoblade-2-Unburger-Switch2-1.0.zip")),
            Ok(outcome("1.0")),
        );
        let inner = inner();
        inner.cancel.store(true, Ordering::SeqCst);
        run_install(
            inner.clone(),
            &installer,
            &TranslationChoice::LatestCompatible,
            &context(),
            true,
            false,
        );
        let snapshot = inner.lock().clone();
        assert_eq!(snapshot.state, UnburgerRunState::Cancelled);
        assert!(snapshot.message.contains("nothing was written"));
        assert_eq!(installer.installs.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn install_error_is_reported_and_leaves_no_success_summary() {
        let installer = FakeInstaller::new(
            Ok(package("Xenoblade-2-Unburger-Switch2-1.0.zip")),
            Err("patch bridge failed".into()),
        );
        let inner = inner();
        run_install(
            inner.clone(),
            &installer,
            &TranslationChoice::LatestCompatible,
            &context(),
            true,
            false,
        );
        let snapshot = inner.lock().clone();
        assert_eq!(snapshot.state, UnburgerRunState::Failed);
        assert!(snapshot.error.unwrap().contains("patch bridge failed"));
        assert!(snapshot.outcome.is_none());
    }

    #[test]
    fn denied_consent_never_spawns_a_worker() {
        let paths = UnburgerPaths::new("/tmp/xc2-unburger-consent", "/tmp/xc2-unburger-consent");
        let mut session = UnburgerInstallSession::new(paths, "/usr/bin/python3");
        assert!(!session.install_with_consent(
            TranslationChoice::LatestCompatible,
            context(),
            UnburgerConsent::denied()
        ));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.state, UnburgerRunState::Failed);
        assert!(snapshot
            .error
            .unwrap()
            .contains("requires explicit consent"));
        assert!(!session.is_running());
    }

    #[test]
    fn a_running_game_blocks_the_install() {
        let paths = UnburgerPaths::new("/tmp/xc2-unburger-running", "/tmp/xc2-unburger-running");
        let mut session = UnburgerInstallSession::new(paths, "/usr/bin/python3");
        let consent = UnburgerConsent::granted().with_game_running(true);
        assert!(!session.install_with_consent(
            TranslationChoice::LatestCompatible,
            context(),
            consent
        ));
        let snapshot = session.snapshot();
        assert!(snapshot.error.unwrap().contains("game is running"));
    }

    #[test]
    fn the_original_translation_is_refused_without_a_package() {
        let paths = UnburgerPaths::new("/tmp/xc2-unburger-original", "/tmp/xc2-unburger-original");
        let mut session = UnburgerInstallSession::new(paths, "/usr/bin/python3");
        assert!(!session.install_with_consent(
            TranslationChoice::Original,
            context(),
            UnburgerConsent::granted()
        ));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.state, UnburgerRunState::Failed);
        assert!(snapshot.error.unwrap().contains("no UNBURGER package"));
    }

    #[test]
    fn the_session_update_mode_reports_an_update_not_a_fresh_install() {
        let installer = FakeInstaller::new(
            Ok(package("Xenoblade-2-Unburger-Switch2-1.1.zip")),
            Ok(outcome("1.1")),
        );
        let inner = inner();
        run_install(
            inner.clone(),
            &installer,
            &TranslationChoice::LatestCompatible,
            &context(),
            true,
            true,
        );
        let snapshot = inner.lock().clone();
        assert_eq!(snapshot.state, UnburgerRunState::Done);
        assert!(snapshot.message.contains("updated"), "{}", snapshot.message);
        assert_eq!(installer.installs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn an_update_denied_consent_never_spawns_a_worker() {
        let paths = UnburgerPaths::new("/tmp/xc2-unburger-update", "/tmp/xc2-unburger-update");
        let mut session = UnburgerInstallSession::new(paths, "/usr/bin/python3");
        assert!(!session.update_with_consent(
            TranslationChoice::LatestCompatible,
            context(),
            UnburgerConsent::denied()
        ));
        let snapshot = session.snapshot();
        assert_eq!(snapshot.state, UnburgerRunState::Failed);
        assert!(snapshot
            .error
            .unwrap()
            .contains("requires explicit consent"));
    }
}
