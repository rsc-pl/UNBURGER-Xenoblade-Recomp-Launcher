// SPDX-License-Identifier: GPL-3.0-or-later
//! Background GE-Proton catalog and install session.
//!
//! The GUI never opens a socket. It asks this session to `fetch` the official release list and
//! then to `install` one release; the worker owns the [`ProtonManager`] and publishes an
//! immutable [`ProtonInstallSnapshot`] that the page renders. Progress is published from the
//! manager's download callback, which is also where cancel is observed.
//!
//! Cancellation is only promised during the download phase. Extraction, SHA-512 verification and
//! the atomic rename are short and transactional; letting them finish is safer than leaving a
//! half-installed runner behind. The manifest is written only after the SHA-512 matches, so a
//! cancelled or failed download leaves the installed tree and manifest untouched.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use super::http::{DownloadControl, DownloadOutcome, DownloadProgress, HttpTransport};
use super::manager::{InstallOptions, ManagedVersion, ProtonManager, ProtonManifest, ProtonPaths};
use super::release::{ProtonRelease, ReleaseCatalog};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtonRunState {
    Idle,
    Fetching,
    Downloading,
    Verifying,
    Installing,
    Done,
    Failed,
    Cancelled,
}

impl ProtonRunState {
    pub fn is_busy(self) -> bool {
        matches!(
            self,
            ProtonRunState::Fetching
                | ProtonRunState::Downloading
                | ProtonRunState::Verifying
                | ProtonRunState::Installing
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProtonRunState::Idle => "idle",
            ProtonRunState::Fetching => "fetching",
            ProtonRunState::Downloading => "downloading",
            ProtonRunState::Verifying => "verifying",
            ProtonRunState::Installing => "installing",
            ProtonRunState::Done => "done",
            ProtonRunState::Failed => "failed",
            ProtonRunState::Cancelled => "cancelled",
        }
    }
}

/// One immutable view of the Proton worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtonInstallSnapshot {
    pub running: bool,
    pub state: ProtonRunState,
    pub message: String,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Stable releases with a complete official asset pair, newest first.
    pub releases: Vec<ProtonRelease>,
    pub selected_version: Option<String>,
    pub installed: Option<ManagedVersion>,
    pub manifest: ProtonManifest,
    pub error: Option<String>,
}

impl ProtonInstallSnapshot {
    pub fn new(paths: &ProtonPaths) -> Self {
        let manifest = ProtonManager::new(paths.clone())
            .load_manifest()
            .unwrap_or_default();
        Self {
            running: false,
            state: ProtonRunState::Idle,
            message: "No GE-Proton catalog has been fetched in this session.".into(),
            downloaded: 0,
            total: None,
            releases: Vec::new(),
            selected_version: None,
            installed: None,
            manifest,
            error: None,
        }
    }

    pub fn fraction(&self) -> f32 {
        match self.total {
            Some(total) if total > 0 => {
                (self.downloaded.min(total) as f32 / total as f32).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn selected_release(&self) -> Option<&ProtonRelease> {
        let selected = self.selected_version.as_deref()?;
        self.releases
            .iter()
            .find(|release| release.version() == selected)
    }

    pub fn progress_label(&self) -> String {
        match self.total {
            Some(total) => format!(
                "{} · {} / {} bytes",
                self.state.as_str(),
                self.downloaded,
                total
            ),
            None => format!("{} · {} bytes", self.state.as_str(), self.downloaded),
        }
    }
}

struct SessionInner {
    snapshot: Mutex<ProtonInstallSnapshot>,
    cancel: Arc<AtomicBool>,
}

impl SessionInner {
    fn lock(&self) -> MutexGuard<'_, ProtonInstallSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

enum Task {
    Fetch,
    Install(Box<ProtonRelease>),
}

/// Where the worker gets its transport: the production ureq transport or an injected fake.
/// `None` means production so the worker calls [`ProtonManager::new`].
#[derive(Clone)]
enum Transport {
    Production,
    Injected(Arc<dyn HttpTransport>),
}

/// A background GE-Proton worker. Dropping the session detaches the thread; the GUI polls
/// [`ProtonInstallSession::snapshot`].
pub struct ProtonInstallSession {
    paths: ProtonPaths,
    transport: Transport,
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl ProtonInstallSession {
    /// Production session: the worker constructs `ProtonManager::new` (ureq + rustls).
    pub fn new(paths: ProtonPaths) -> Self {
        Self::with_transport(paths, Transport::Production)
    }

    /// Test seam. The injected transport is shared with the worker thread.
    pub fn with_injected_transport(paths: ProtonPaths, http: Box<dyn HttpTransport>) -> Self {
        Self::with_transport(paths, Transport::Injected(Arc::from(http)))
    }

    fn with_transport(paths: ProtonPaths, transport: Transport) -> Self {
        let snapshot = ProtonInstallSnapshot::new(&paths);
        Self {
            paths,
            transport,
            inner: Arc::new(SessionInner {
                snapshot: Mutex::new(snapshot),
                cancel: Arc::new(AtomicBool::new(false)),
            }),
            handle: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> ProtonInstallSnapshot {
        self.inner.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    pub fn select(&self, version: &str) -> bool {
        let mut snapshot = self.inner.lock();
        if snapshot.releases.iter().any(|r| r.version() == version) {
            snapshot.selected_version = Some(version.to_string());
            true
        } else {
            false
        }
    }

    /// Ask the download to stop. A no-op outside the download phase.
    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
        let mut snapshot = self.inner.lock();
        if snapshot.running {
            snapshot.message = "cancel requested; the partial download is kept for resume".into();
        }
    }

    /// Fetch the official GE-Proton release list. This is the only read-only network call.
    pub fn fetch(&mut self) -> bool {
        self.spawn(Task::Fetch)
    }

    /// Install one release from the fetched catalog. Explicit consent is required.
    pub fn install_with_consent(&mut self, version: &str, consent: ProtonConsent) -> bool {
        if !consent.is_granted() || consent.game_running {
            let mut snapshot = self.inner.lock();
            snapshot.state = ProtonRunState::Failed;
            snapshot.error = Some(if consent.game_running {
                "a Proton install is blocked while a game is running".into()
            } else {
                "installing a managed Proton version requires explicit consent".into()
            });
            return false;
        }
        let release = self
            .inner
            .lock()
            .releases
            .iter()
            .find(|release| release.version() == version)
            .cloned();
        let Some(release) = release else {
            let mut snapshot = self.inner.lock();
            snapshot.state = ProtonRunState::Failed;
            snapshot.error = Some(format!(
                "release {version:?} is not in the fetched catalog; fetch the catalog again"
            ));
            return false;
        };
        self.spawn(Task::Install(Box::new(release)))
    }

    fn spawn(&mut self, task: Task) -> bool {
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
            snapshot.installed = None;
            snapshot.downloaded = 0;
            snapshot.total = None;
            snapshot.state = match &task {
                Task::Fetch => ProtonRunState::Fetching,
                Task::Install(_) => ProtonRunState::Downloading,
            };
            snapshot.message = match &task {
                Task::Fetch => "Fetching the GE-Proton release list".into(),
                Task::Install(release) => format!("Installing GE-Proton {}", release.version()),
            };
        }
        let inner = Arc::clone(&self.inner);
        let paths = self.paths.clone();
        let transport = self.transport.clone();
        let worker = thread::Builder::new()
            .name("xc2-proton".into())
            .spawn(move || run_task(inner, paths, transport, task));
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
                snapshot.state = ProtonRunState::Failed;
                snapshot.error = Some(format!("could not start the Proton worker: {error}"));
                false
            }
        }
    }

    /// Block until the worker finishes. Tests use this; the GUI polls instead.
    pub fn wait(&self) -> ProtonInstallSnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// Re-share an `Arc<dyn HttpTransport>` as the manager's owned box without cloning the transport
/// state. Both the session and the worker only need `&self`, so this is a thin forwarding shim.
struct SharedTransport(Arc<dyn HttpTransport>);

impl HttpTransport for SharedTransport {
    fn get_text(&self, url: &str) -> Result<String, String> {
        self.0.get_text(url)
    }

    fn download(
        &self,
        url: &str,
        resume_from: u64,
        destination: &Path,
        progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<DownloadOutcome, String> {
        self.0.download(url, resume_from, destination, progress)
    }
}

fn run_task(inner: Arc<SessionInner>, paths: ProtonPaths, transport: Transport, task: Task) {
    let manager = match transport {
        Transport::Production => ProtonManager::new(paths),
        Transport::Injected(http) => {
            ProtonManager::with_transport(paths, Box::new(SharedTransport(http)))
        }
    };
    match task {
        Task::Fetch => {
            match manager.catalog() {
                Ok(catalog) => {
                    let mut snapshot = inner.lock();
                    snapshot.releases = stable_releases(&catalog);
                    snapshot.selected_version = snapshot
                        .releases
                        .first()
                        .map(|release| release.version().to_string());
                    snapshot.manifest = manager.load_manifest().unwrap_or_default();
                    snapshot.state = ProtonRunState::Done;
                    snapshot.running = false;
                    snapshot.message = match snapshot.releases.len() {
                    0 => "The GE-Proton API returned no stable release with an official asset pair."
                        .into(),
                    count => format!(
                        "Fetched {count} stable GE-Proton release(s); choose one and install it."
                    ),
                };
                }
                Err(error) => finish_error(&inner, error.to_string()),
            }
        }
        Task::Install(release) => {
            let cancel = Arc::clone(&inner.cancel);
            let progress_inner = Arc::clone(&inner);
            let mut progress = move |update: DownloadProgress| -> DownloadControl {
                let mut snapshot = progress_inner.lock();
                snapshot.state = ProtonRunState::Downloading;
                snapshot.downloaded = update.downloaded;
                snapshot.total = update.total;
                snapshot.message = match update.total {
                    Some(total) => format!("Downloading {} of {} bytes", update.downloaded, total),
                    None => format!("Downloading {} bytes", update.downloaded),
                };
                if cancel.load(Ordering::SeqCst) {
                    DownloadControl::Cancel
                } else {
                    DownloadControl::Continue
                }
            };
            match manager.install_release(&release, &InstallOptions::default(), &mut progress) {
                Ok(installed) => {
                    let mut snapshot = inner.lock();
                    snapshot.selected_version = Some(installed.version.clone());
                    snapshot.installed = Some(installed.clone());
                    snapshot.manifest = manager.load_manifest().unwrap_or_default();
                    snapshot.message = format!(
                        "GE-Proton {} is installed and SHA-512 verified. Manifest updated.",
                        installed.version
                    );
                    snapshot.state = ProtonRunState::Done;
                    snapshot.running = false;
                }
                Err(super::ManagerError::Cancelled) => {
                    let mut snapshot = inner.lock();
                    snapshot.state = ProtonRunState::Cancelled;
                    snapshot.running = false;
                    snapshot.message = "Proton download cancelled. The installed tree and manifest were not changed."
                        .into();
                }
                Err(error) => finish_error(&inner, error.to_string()),
            }
        }
    }
}

fn stable_releases(catalog: &ReleaseCatalog) -> Vec<ProtonRelease> {
    catalog.stable().into_iter().cloned().collect()
}

fn finish_error(inner: &SessionInner, error: String) {
    let mut snapshot = inner.lock();
    snapshot.state = ProtonRunState::Failed;
    snapshot.running = false;
    snapshot.message = format!("Proton operation failed: {error}");
    snapshot.error = Some(error);
}

/// Explicit consent for a managed Proton install. A running game blocks the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtonConsent {
    granted: bool,
    pub game_running: bool,
}

impl ProtonConsent {
    pub fn granted() -> Self {
        Self {
            granted: true,
            game_running: false,
        }
    }

    pub fn denied() -> Self {
        Self {
            granted: false,
            game_running: false,
        }
    }

    pub fn with_game_running(mut self, running: bool) -> Self {
        self.game_running = running;
        self
    }

    pub fn is_granted(self) -> bool {
        self.granted
    }
}

/// The manifest path for a set of Proton paths, so a page can display it without constructing a
/// transport.
pub fn manifest_path(paths: &ProtonPaths) -> PathBuf {
    paths.manifest.clone()
}
