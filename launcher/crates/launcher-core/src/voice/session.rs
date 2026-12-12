// SPDX-License-Identifier: GPL-3.0-or-later
//! Background downloader for the official standalone voice-subtitle JSON.
//!
//! Network access and file writes stay in `launcher-core`. The view starts one session and polls
//! an immutable snapshot; it never opens a socket or blocks the UI thread.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::proton_manager::http::{
    DownloadControl, DownloadOutcome, DownloadProgress, HttpTransport, UreqTransport,
};

use super::import::{install_json_bytes, UNBURGER_VOICE_STEM, UNBURGER_VOICE_URL};
use super::VoiceError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceDownloadState {
    Running,
    Complete,
    Cancelled,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceDownloadSnapshot {
    pub running: bool,
    pub state: VoiceDownloadState,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub message: String,
    pub error: Option<String>,
    /// SHA-256 of the validated document once installation completes.
    pub sha256: Option<String>,
    pub source: String,
    pub installed: bool,
}

impl VoiceDownloadSnapshot {
    pub fn fraction(&self) -> f32 {
        match self.total.filter(|total| *total > 0) {
            Some(total) => (self.downloaded as f32 / total as f32).clamp(0.0, 1.0),
            None => 0.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceDownloadConfig {
    pub root: PathBuf,
    pub url: String,
    pub replace: bool,
}

struct Inner {
    snapshot: Mutex<VoiceDownloadSnapshot>,
    cancel: AtomicBool,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, VoiceDownloadSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct VoiceDownloadSession {
    inner: Arc<Inner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl VoiceDownloadSession {
    pub fn start(config: VoiceDownloadConfig) -> Self {
        Self::start_with_transport(config, Box::new(UreqTransport))
    }

    pub fn start_with_transport(
        config: VoiceDownloadConfig,
        transport: Box<dyn HttpTransport>,
    ) -> Self {
        let inner = Arc::new(Inner {
            snapshot: Mutex::new(VoiceDownloadSnapshot {
                running: true,
                state: VoiceDownloadState::Running,
                downloaded: 0,
                total: None,
                message: "downloading the official voice pack".into(),
                error: None,
                sha256: None,
                source: config.url.clone(),
                installed: false,
            }),
            cancel: AtomicBool::new(false),
        });
        let worker_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("xc2-voice-download".into())
            .spawn(move || run(worker_inner, config, transport.as_ref()));
        Self {
            inner,
            handle: Mutex::new(handle.ok()),
        }
    }

    pub fn snapshot(&self) -> VoiceDownloadSnapshot {
        self.inner.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    pub fn cancel(&self) {
        self.inner.cancel.store(true, Ordering::SeqCst);
        self.inner.lock().message =
            "cancel requested; the transfer stops as soon as possible".into();
    }

    pub fn wait(&self) -> VoiceDownloadSnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for VoiceDownloadSession {
    fn drop(&mut self) {
        if self.inner.lock().running {
            self.inner.cancel.store(true, Ordering::SeqCst);
        }
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn run(inner: Arc<Inner>, config: VoiceDownloadConfig, transport: &dyn HttpTransport) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = std::env::temp_dir().join(format!("xc2-voice-{}-{stamp}.json", std::process::id()));
    let _ = fs::remove_file(&temp);
    let mut last_bytes = 0_u64;
    let mut last_total = None;
    let download = transport.download(&config.url, 0, &temp, &mut |progress: DownloadProgress| {
        last_bytes = progress.downloaded;
        last_total = progress.total;
        if let Ok(mut snapshot) = inner.snapshot.try_lock() {
            snapshot.downloaded = progress.downloaded;
            snapshot.total = progress.total;
        }
        if inner.cancel.load(Ordering::SeqCst) {
            DownloadControl::Cancel
        } else {
            DownloadControl::Continue
        }
    });

    let mut snapshot = inner.lock();
    snapshot.running = false;
    snapshot.downloaded = last_bytes;
    snapshot.total = last_total;
    match download {
        Ok(DownloadOutcome::Cancelled(_)) => {
            let _ = fs::remove_file(&temp);
            snapshot.state = VoiceDownloadState::Cancelled;
            snapshot.message = "voice download cancelled; nothing was installed".into();
        }
        Ok(DownloadOutcome::Complete(_)) => {
            let installed = fs::read(&temp)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    let sha256 = crate::setup::native_link::sha256_hex(&bytes);
                    install_json_bytes(
                        &config.root,
                        &config.url,
                        UNBURGER_VOICE_STEM,
                        bytes,
                        config.replace,
                    )
                    .map(|outcome| (sha256, outcome))
                    .map_err(|error| error.to_string())
                });
            let _ = fs::remove_file(&temp);
            match installed {
                Ok((sha256, _)) => {
                    snapshot.state = VoiceDownloadState::Complete;
                    snapshot.installed = true;
                    snapshot.sha256 = Some(sha256);
                    snapshot.message =
                        "official English voice subtitles installed atomically".into();
                }
                Err(error) => {
                    snapshot.state = VoiceDownloadState::Failed;
                    snapshot.error = Some(error);
                }
            }
        }
        Err(error) => {
            let _ = fs::remove_file(&temp);
            snapshot.state = VoiceDownloadState::Failed;
            snapshot.error = Some(format!("voice download failed: {error}"));
        }
    }
}

/// Download, validate and install in one blocking call. Used by tests and by callers that own a
/// worker; the GUI uses [`VoiceDownloadSession`].
pub fn fetch_and_install(
    config: &VoiceDownloadConfig,
    transport: &dyn HttpTransport,
) -> Result<super::import::RemoteImport, VoiceError> {
    let text = transport
        .get_text(&config.url)
        .map_err(|error| VoiceError::Io(format!("could not download {}: {error}", config.url)))?;
    let bytes = text.into_bytes();
    let sha256 = crate::setup::native_link::sha256_hex(&bytes);
    let outcome = install_json_bytes(
        &config.root,
        &config.url,
        UNBURGER_VOICE_STEM,
        bytes,
        config.replace,
    )?;
    Ok(super::import::RemoteImport {
        outcome,
        sha256,
        source: config.url.clone(),
    })
}

pub const OFFICIAL_URL: &str = UNBURGER_VOICE_URL;

/// Exported under the crate-level name used by the GUI.
pub use OFFICIAL_URL as OFFICIAL_VOICE_URL;
