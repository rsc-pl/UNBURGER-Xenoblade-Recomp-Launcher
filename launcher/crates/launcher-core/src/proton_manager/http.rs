// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal HTTP boundary for the Proton Manager.
//!
//! Tests inject a fake transport. Production uses `ureq` with rustls, so the manager does not need
//! OpenSSL. Downloads are streamed to a file, support `Range` resume and call a progress
//! callback that can cancel the transfer without discarding the partial file.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;

pub const USER_AGENT: &str = "XC2-Native-Launcher/0.1 (Proton Manager)";
const CHUNK: usize = 64 * 1024;

/// Returned by the progress callback. `Cancel` keeps the partial file for a later resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadControl {
    Continue,
    Cancel,
}

/// Progress after each chunk. `total` is the full asset size when the server provides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub resumed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadReport {
    pub bytes_written: u64,
    pub total: Option<u64>,
    pub resumed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadOutcome {
    Complete(DownloadReport),
    Cancelled(DownloadReport),
}

/// HTTP operations the manager needs. Everything else (checksums, extraction, atomic rename) is
/// local and testable without this trait.
pub trait HttpTransport: Send + Sync {
    fn get_text(&self, url: &str) -> Result<String, String>;

    /// Append the response body to `destination`, starting at `resume_from`.
    ///
    /// Implementations must handle a server that ignores `Range` by truncating the file and
    /// starting from zero. `resumed` in the report is true only when the server honoured the
    /// offset and `resume_from > 0`.
    fn download(
        &self,
        url: &str,
        resume_from: u64,
        destination: &Path,
        progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<DownloadOutcome, String>;
}

/// Production transport (`ureq` + rustls).
#[derive(Clone, Copy, Debug, Default)]
pub struct UreqTransport;

impl HttpTransport for UreqTransport {
    fn get_text(&self, url: &str) -> Result<String, String> {
        let mut response = ureq::get(url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", USER_AGENT)
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;
        response
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("reading {url} failed: {e}"))
    }

    fn download(
        &self,
        url: &str,
        resume_from: u64,
        destination: &Path,
        progress: &mut dyn FnMut(DownloadProgress) -> DownloadControl,
    ) -> Result<DownloadOutcome, String> {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }

        let mut request = ureq::get(url)
            .header("Accept", "application/octet-stream")
            .header("User-Agent", USER_AGENT);
        if resume_from > 0 {
            request = request.header("Range", &format!("bytes={resume_from}-"));
        }
        let mut response = request
            .call()
            .map_err(|e| format!("GET {url} failed: {e}"))?;
        let status = response.status().as_u16();
        let resumed = resume_from > 0 && status == 206;

        // A server that ignores Range returns 200. Start over rather than appending a duplicate.
        if resume_from > 0 && !resumed {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(destination)
                .map_err(|e| format!("could not truncate {}: {e}", destination.display()))?;
            drop(file);
        }

        let content_length = response.body().content_length();
        let total = parse_content_range_total(
            response
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok()),
        )
        .or_else(|| content_length.map(|length| length + if resumed { resume_from } else { 0 }));

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(destination)
            .map_err(|e| format!("could not open {}: {e}", destination.display()))?;
        if resumed {
            let len = file
                .metadata()
                .map_err(|e| format!("could not stat {}: {e}", destination.display()))?
                .len();
            if len < resume_from {
                return Err(format!(
                    "partial file {} is shorter than the requested resume offset",
                    destination.display()
                ));
            }
            if len > resume_from {
                file.set_len(resume_from)
                    .map_err(|e| format!("could not truncate {}: {e}", destination.display()))?;
            }
        }
        let mut written = 0_u64;
        let mut downloaded = if resumed { resume_from } else { 0 };
        let mut reader = response.body_mut().as_reader();
        let mut buffer = vec![0_u8; CHUNK];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|e| format!("downloading {url} failed: {e}"))?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])
                .map_err(|e| format!("writing {} failed: {e}", destination.display()))?;
            written += read as u64;
            downloaded += read as u64;
            if progress(DownloadProgress {
                downloaded,
                total,
                resumed,
            }) == DownloadControl::Cancel
            {
                let report = DownloadReport {
                    bytes_written: written,
                    total,
                    resumed,
                };
                return Ok(DownloadOutcome::Cancelled(report));
            }
        }
        let _ = file.flush();
        let report = DownloadReport {
            bytes_written: written,
            total,
            resumed,
        };
        Ok(DownloadOutcome::Complete(report))
    }
}

/// `bytes 100-199/1000` → `1000`. Used for the total when resuming.
fn parse_content_range_total(value: Option<&str>) -> Option<u64> {
    let value = value?;
    let (_, total) = value.rsplit_once('/')?;
    total.trim().parse().ok()
}
