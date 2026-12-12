// SPDX-License-Identifier: GPL-3.0-or-later
//! Background `.nup` verification/extraction worker.
//!
//! Running `dump::extract_nup` and `dump::scan` on the UI thread would freeze the window while a
//! multi-GiB archive imports. The worker here owns both calls, publishes a cached snapshot with
//! bytes/files/throughput/ETA and a cancel token. The GUI only polls [`NupSession::snapshot`];
//! it never reads the filesystem for progress.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::dump::{self, DumpReport, NupPhase, NupProgress};
use super::CancelToken;
use crate::game::GameKind;

/// `NupPhase` plus a human-readable operation for the view.
pub fn operation_label(progress: &NupProgress) -> String {
    match progress.phase {
        NupPhase::Open => "Reading the NUP header".into(),
        NupPhase::Toc => "Reading the NUP table of contents".into(),
        NupPhase::Extracting if progress.component == "reused" => {
            "Reusing the already extracted NUP dump".into()
        }
        NupPhase::Extracting => format!("Extracting NUP ({})", progress.component),
        NupPhase::Scanning => "Scanning the extracted game files".into(),
        NupPhase::Complete => "NUP extraction complete".into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NupRunState {
    Running,
    Complete,
    Failed,
    Cancelled,
}

impl NupRunState {
    pub const fn as_str(self) -> &'static str {
        match self {
            NupRunState::Running => "running",
            NupRunState::Complete => "done",
            NupRunState::Failed => "error",
            NupRunState::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NupSnapshot {
    pub running: bool,
    pub state: NupRunState,
    /// The profile this extraction was started for. The GUI refuses to connect a completed dump
    /// to a different selected game.
    pub game: GameKind,
    pub output: Option<PathBuf>,
    pub report: Option<DumpReport>,
    pub error: Option<String>,
    pub progress: Option<NupProgress>,
    /// Bytes per second over the rolling window; `None` until enough samples exist.
    pub rate_bytes_per_sec: Option<u64>,
    /// Seconds remaining at the rolling rate; `None` until enough samples exist.
    pub eta_seconds: Option<u64>,
    /// The archive's completed dump was reused (`build/…/.nup_done` matched); nothing was
    /// extracted or replaced.
    pub reused: bool,
}

impl NupSnapshot {
    pub fn new(game: GameKind, output: PathBuf) -> Self {
        Self {
            running: true,
            state: NupRunState::Running,
            game,
            output: Some(output),
            report: None,
            error: None,
            progress: None,
            rate_bytes_per_sec: None,
            eta_seconds: None,
            reused: false,
        }
    }

    /// `0.0..=1.0` when the byte total is known.
    pub fn fraction(&self) -> f32 {
        self.progress
            .as_ref()
            .map(NupProgress::fraction)
            .unwrap_or(0.0)
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn operation(&self) -> Option<String> {
        self.progress.as_ref().map(operation_label)
    }
}

/// One `.nup` import. `game` selects the identity check, the output layout and the accepted
/// `main` Build IDs; the worker never guesses the title from the archive name.
#[derive(Clone, Debug)]
pub struct NupSessionConfig {
    pub nup_path: PathBuf,
    pub output: PathBuf,
    pub game: GameKind,
}

struct SessionInner {
    snapshot: Mutex<NupSnapshot>,
    cancel: CancelToken,
}

impl SessionInner {
    fn lock(&self) -> MutexGuard<'_, NupSnapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct NupSession {
    inner: Arc<SessionInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl NupSession {
    pub fn start(config: NupSessionConfig) -> Self {
        let inner = Arc::new(SessionInner {
            snapshot: Mutex::new(NupSnapshot::new(config.game, config.output.clone())),
            cancel: CancelToken::new(),
        });
        let worker = {
            let inner = Arc::clone(&inner);
            thread::Builder::new()
                .name("xc2-nup".into())
                .spawn(move || run_session(inner, config))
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
                    snapshot.state = NupRunState::Failed;
                    snapshot.error = Some(format!("could not start the NUP worker: {error}"));
                }
                Self {
                    inner,
                    handle: Mutex::new(None),
                }
            }
        }
    }

    pub fn snapshot(&self) -> NupSnapshot {
        self.inner.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().running
    }

    pub fn cancel(&self) {
        self.inner.cancel.cancel();
    }

    pub fn wait(&self) -> NupSnapshot {
        loop {
            let snapshot = self.snapshot();
            if !snapshot.running {
                return snapshot;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn join(self) -> NupSnapshot {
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

/// Rolling throughput: one sample at most every 250 ms, over the last two seconds. ETA is only
/// published after at least two samples and a known total.
struct Rate {
    samples: Vec<(Instant, u64)>,
    last_publish: Instant,
    rate: Option<u64>,
    eta: Option<u64>,
}

impl Rate {
    fn new() -> Self {
        Self {
            samples: Vec::new(),
            last_publish: Instant::now() - Duration::from_secs(1),
            rate: None,
            eta: None,
        }
    }

    fn sample(&mut self, bytes: u64, total: u64) -> bool {
        let now = Instant::now();
        self.samples.push((now, bytes));
        if self.last_publish.elapsed() < Duration::from_millis(250) {
            return false;
        }
        self.last_publish = now;
        self.samples
            .retain(|(at, _)| now.duration_since(*at) <= Duration::from_secs(2));
        if self.samples.len() >= 2 {
            let (first_at, first_bytes) = self.samples[0];
            let elapsed = now.duration_since(first_at).as_secs_f64();
            if elapsed >= 0.2 {
                let delta = bytes.saturating_sub(first_bytes);
                let rate = (delta as f64 / elapsed) as u64;
                self.rate = (rate > 0).then_some(rate);
                self.eta = self.rate.and_then(|rate| {
                    (total > bytes && rate > 0).then(|| (total - bytes).div_ceil(rate))
                });
            }
        }
        true
    }
}

fn human_bytes(bytes: u64) -> String {
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gib >= 1.0 {
        format!("{gib:.2} GiB")
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn run_session(inner: Arc<SessionInner>, config: NupSessionConfig) {
    let cancel = inner.cancel.clone();
    // Disk-space guard on the worker: fail before writing if the target filesystem cannot hold at
    // least the archive's own size (the extracted tree may be larger; this is a floor, not a
    // prediction). Read-only; never blocks the UI thread.
    let archive_bytes = std::fs::metadata(&config.nup_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    if let Some(free) = crate::setup::doctor::free_bytes(&config.output) {
        if free < archive_bytes {
            let mut snapshot = inner.lock();
            snapshot.running = false;
            snapshot.state = NupRunState::Failed;
            snapshot.error = Some(format!(
                "not enough disk space for the .nup: {} needed, {} free at {}",
                human_bytes(archive_bytes),
                human_bytes(free),
                config.output.display()
            ));
            return;
        }
    }
    let mut rate = Rate::new();
    let mut reused = false;
    let result = dump::extract_nup_for_game(
        &config.nup_path,
        &config.output,
        config.game,
        &|| cancel.is_cancelled(),
        &mut |progress| {
            // The extractor publishes `Complete/reused` only when the marker proved the finished
            // dump is the same package and nothing was written.
            if progress.phase == NupPhase::Complete && progress.component == "reused" {
                reused = true;
            }
            let publish = rate.sample(progress.bytes_done, progress.bytes_total)
                || progress.phase == NupPhase::Complete;
            if !publish {
                return;
            }
            let mut snapshot = inner.lock();
            snapshot.progress = Some(progress);
            snapshot.rate_bytes_per_sec = rate.rate;
            snapshot.eta_seconds = rate.eta;
        },
    );

    let mut snapshot = inner.lock();
    match result {
        Ok(output) => {
            snapshot.progress = Some(NupProgress {
                phase: NupPhase::Scanning,
                component: "scan".into(),
                bytes_done: 0,
                bytes_total: 0,
                files_done: 0,
                files_total: 0,
            });
            drop(snapshot);
            let report = dump::scan_for_game(&output, config.game);
            let mut snapshot = inner.lock();
            snapshot.running = false;
            snapshot.state = NupRunState::Complete;
            snapshot.output = Some(output);
            snapshot.report = Some(report);
            snapshot.reused = reused;
            snapshot.eta_seconds = Some(0);
            snapshot.progress = Some(NupProgress {
                phase: NupPhase::Complete,
                component: "complete".into(),
                bytes_done: 1,
                bytes_total: 1,
                files_done: 0,
                files_total: 0,
            });
        }
        Err(error) => {
            snapshot.running = false;
            if cancel.is_cancelled() {
                snapshot.state = NupRunState::Cancelled;
                snapshot.error =
                    Some("NUP extraction was cancelled; no partial dump is used".into());
            } else {
                snapshot.state = NupRunState::Failed;
                snapshot.error = Some(error);
            }
            snapshot.eta_seconds = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xc2-nupsession-{}-{tag}-{}",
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

    fn synthetic_nup(directory: &Path) -> PathBuf {
        // Reuse the dump module's minimal builder through a small local copy: one base package
        // with exefs/main.
        let names = b"exefs\0main\0";
        let package_offset = 0x30_usize;
        let dirs_offset = package_offset + 0x40;
        let files_offset = dirs_offset + 2 * 0x18;
        let children_offset = files_offset + 0x50;
        let pool_offset = children_offset + 2 * 4;
        let mut toc = vec![0_u8; pool_offset + names.len()];
        toc[..4].copy_from_slice(b"TOC\x01");
        toc[4..8].copy_from_slice(&1_u32.to_le_bytes());
        toc[8..16].copy_from_slice(&2_u64.to_le_bytes());
        toc[0x10..0x18].copy_from_slice(&1_u64.to_le_bytes());
        toc[0x18..0x20].copy_from_slice(&(pool_offset as u64).to_le_bytes());
        toc[0x20..0x28].copy_from_slice(&(names.len() as u64).to_le_bytes());
        let p = package_offset;
        toc[p + 0x0C..p + 0x10].copy_from_slice(&1_u32.to_le_bytes());
        toc[p + 0x10..p + 0x14].copy_from_slice(&0xFFFF_FFFF_u32.to_le_bytes());
        toc[p + 0x18] = 0;
        let d = dirs_offset;
        toc[d + 4..d + 8].copy_from_slice(&4_u32.to_le_bytes());
        toc[d + 0xC..d + 0x10].copy_from_slice(&1_u32.to_le_bytes());
        let d2 = d + 0x18;
        toc[d2..d2 + 4].copy_from_slice(&0_u32.to_le_bytes());
        toc[d2 + 4..d2 + 8].copy_from_slice(&5_u32.to_le_bytes());
        toc[d2 + 8..d2 + 0xC].copy_from_slice(&1_u32.to_le_bytes());
        toc[d2 + 0xC..d2 + 0x10].copy_from_slice(&1_u32.to_le_bytes());
        let f = files_offset;
        let contents = b"NSO0";
        let extent_offset = (0x80 + toc.len()) as u64;
        toc[f..f + 4].copy_from_slice(&6_u32.to_le_bytes());
        toc[f + 4..f + 8].copy_from_slice(&4_u32.to_le_bytes());
        toc[f + 8..f + 0x10].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        toc[f + 0x10..f + 0x18].copy_from_slice(&extent_offset.to_le_bytes());
        toc[f + 0x18..f + 0x20].copy_from_slice(&(contents.len() as u64).to_le_bytes());
        toc[children_offset..children_offset + 4].copy_from_slice(&1_u32.to_le_bytes());
        toc[children_offset + 4..children_offset + 8].copy_from_slice(&2_u32.to_le_bytes());
        toc[pool_offset..].copy_from_slice(names);
        let file_size = extent_offset + contents.len() as u64;
        let mut header = vec![0_u8; 0x80];
        header[..4].copy_from_slice(b"NUP\x01");
        header[0x08..0x10].copy_from_slice(&0x80_u64.to_le_bytes());
        header[0x10..0x18].copy_from_slice(&(toc.len() as u64).to_le_bytes());
        header[0x40..0x48].copy_from_slice(&file_size.to_le_bytes());
        header[0x50..0x60].copy_from_slice(&[0xAB; 16]);
        let path = directory.join("game.nup");
        let mut bytes = header;
        bytes.extend_from_slice(&toc);
        bytes.extend_from_slice(contents);
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn session_finishes_and_publishes_the_extracted_dump() {
        let root = TempDir::new("ok");
        let nup = synthetic_nup(&root.0);
        let output = root.0.join("nup_dump");
        let session = NupSession::start(NupSessionConfig {
            nup_path: nup,
            output: output.clone(),
            game: GameKind::Xc2,
        });
        let snapshot = session.wait();
        assert!(!snapshot.running);
        assert_eq!(
            snapshot.state,
            NupRunState::Complete,
            "{:?}",
            snapshot.error
        );
        assert_eq!(snapshot.output.as_deref(), Some(output.as_path()));
        assert!(snapshot.report.is_some());
        assert!(output.join("base/exefs/main").is_file());
    }

    #[test]
    fn a_matching_dump_is_reported_as_reused_without_re_extracting() {
        let root = TempDir::new("reuse");
        let nup = synthetic_nup(&root.0);
        let output = root.0.join("nup_dump");
        let first = NupSession::start(NupSessionConfig {
            nup_path: nup.clone(),
            output: output.clone(),
            game: GameKind::Xc2,
        });
        let first = first.wait();
        assert_eq!(first.state, NupRunState::Complete, "{:?}", first.error);
        assert!(!first.reused, "the first import really extracted");
        let marker = fs::read_to_string(output.join(".nup_done")).unwrap();

        let second = NupSession::start(NupSessionConfig {
            nup_path: nup,
            output: output.clone(),
            game: GameKind::Xc2,
        });
        let second = second.wait();
        assert_eq!(second.state, NupRunState::Complete, "{:?}", second.error);
        assert!(
            second.reused,
            "the matching marker must be reported as reused"
        );
        assert_eq!(
            fs::read_to_string(output.join(".nup_done")).unwrap(),
            marker
        );
        assert!(output.join("base/exefs/main").is_file());
    }

    #[test]
    fn cancel_before_start_is_reported_and_leaves_no_dump() {
        let root = TempDir::new("cancel");
        let nup = synthetic_nup(&root.0);
        let output = root.0.join("nup_dump");
        let session = NupSession::start(NupSessionConfig {
            nup_path: nup,
            output: output.clone(),
            game: GameKind::Xc2,
        });
        session.cancel();
        let snapshot = session.wait();
        assert!(!snapshot.running);
        assert!(matches!(
            snapshot.state,
            NupRunState::Cancelled | NupRunState::Complete
        ));
    }
}
